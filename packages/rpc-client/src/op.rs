//! The client side of the op channel: one [`OpSession`] per accepted long
//! task.
//!
//! A handler that answers with an op handle (`op_id` + `expires_in`) has
//! accepted the work; the answer itself carries no result. From then on the
//! client either reads the channel the connection pushes (kind `op` frames:
//! `progress`, `ask`, `done`, `error`) or — authoritative, always available —
//! asks `op.status`.
//!
//! Two properties shape this module:
//!
//! 1. **The push lane is at most once.** A terminal frame can be dropped on a
//!    slow connection, so [`OpSession::await_done`] falls back to
//!    `op.status` whenever the channel cannot answer, and a lagged local
//!    buffer is reported instead of being papered over.
//! 2. **`seq` is the channel's own clock.** Server frames carry a strictly
//!    increasing `seq`; a repeat or a skip is a protocol defect the session
//!    reports (once) rather than silently reordering or deduplicating. Client
//!    frames carry their own strictly increasing `seq`, assigned by the
//!    session, because the server refuses a replay with `-32056`
//!    `seq_replayed` — and a wire refusal ends the channel.
//!
//! A connection that settled on the legacy dialect has no op channel at all.
//! Such a session still collects its outcome (`ops.result` polling behind
//! [`OpSession::await_done`]) and answers a typed
//! [`OpError::Unsupported`] for every channel operation instead of dropping
//! the request.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex};

use plana::jsonrpc::deferred::{
    DeferredOpOutcome, DeferredOpRef, OpsCancelResult, OPS_CANCEL_METHOD, OPS_RESULT_METHOD,
};
use plana::jsonrpc::wire::{Frame, OpPhase};
use plana::jsonrpc::{error_codes, JsonRpcError};

use crate::client::PollCadence;
use crate::dialect::{
    ClientFeatures, OP_ATTACH_METHOD, OP_CANCEL_METHOD, OP_DETACH_METHOD, OP_STATUS_METHOD,
};
use crate::{DeferredOpError, RpcClient, RpcError};

/// One accepted long task: the handle a deferred-capable call answered with.
///
/// The two wire shapes collapse into this one value:
///
/// - kind reply — `{"kind":"reply","id":…,"op_id":…,"expires_in":…}`, no
///   result at all;
/// - legacy response — `{"result":{"op_id":…,"expires_in":…}}`, which is what
///   a pre-wire server answered and what a legacy connection still receives.
///
/// [`RpcClient::call`] normalizes both to the object shape, so
/// [`OpAccepted::parse`] is all a caller needs to get the handle out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpAccepted {
    /// The opaque client-facing handle.
    pub op_id: DeferredOpRef,
    /// The method whose handler deferred the work. The op channel echoes it
    /// on every frame, and the server refuses a frame that names another one.
    pub method: String,
    /// Remaining validity in seconds, measured from the acceptance.
    pub expires_in: u64,
    /// Absolute expiry, in Unix epoch milliseconds, when the server sent one.
    pub expires_at: Option<i64>,
}

impl OpAccepted {
    /// Read an accepted op out of either wire shape.
    ///
    /// Both require an `op_id` and a positive `expires_in`: a result object
    /// that merely happens to carry an `op_id` key is not an acceptance, and
    /// guessing would turn a normal answer into a phantom long task.
    pub fn parse(value: &Value, method: impl Into<String>) -> Option<Self> {
        let object = value.as_object()?;
        let op_id = object.get("op_id")?.as_str()?;
        if op_id.is_empty() {
            return None;
        }
        let expires_in = object.get("expires_in")?.as_u64()?;
        if expires_in == 0 {
            return None;
        }
        Some(Self {
            op_id: DeferredOpRef::from_wire(op_id),
            method: method.into(),
            expires_in,
            expires_at: object.get("expires_at").and_then(Value::as_i64),
        })
    }

    /// The normalized object shape [`RpcClient::call`] answers an acceptance
    /// with, whichever dialect produced it.
    pub fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("op_id".into(), json!(self.op_id.as_str()));
        object.insert("expires_in".into(), json!(self.expires_in));
        if let Some(expires_at) = self.expires_at {
            object.insert("expires_at".into(), json!(expires_at));
        }
        Value::Object(object)
    }
}

/// The channel bookkeeping `op.status` adds to the outcome.
///
/// Absent on the legacy `ops.result` fallback: that method answers the
/// outcome only, because a pre-wire server has no channel to report on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpChannelStatus {
    /// True when a connection is bound to the channel — the client has to
    /// `attach` after reconnecting before it can send input or answers.
    pub attached: bool,
    /// Ask seqs the server issued and the client has not answered yet.
    pub pending_asks: Vec<u64>,
    /// The seq the next server-originated frame will carry.
    pub next_seq: u64,
    /// Input / answer payload bytes accepted for this op so far.
    pub input_bytes: usize,
}

/// The authoritative answer of `op.status`.
#[derive(Debug, Clone, PartialEq)]
pub struct OpStatus {
    /// The acceptance, its lifecycle state and — once settled — the result
    /// or the error.
    pub outcome: DeferredOpOutcome,
    /// Channel bookkeeping; `None` when the answer came from `ops.result`.
    pub channel: Option<OpChannelStatus>,
}

impl OpStatus {
    /// True once the operation can no longer change state.
    pub fn is_settled(&self) -> bool {
        self.outcome.is_settled()
    }

    /// True when this connection is currently bound to the op channel.
    pub fn attached(&self) -> bool {
        self.channel
            .as_ref()
            .is_some_and(|channel| channel.attached)
    }

    fn from_value(value: Value) -> Option<Self> {
        let outcome: DeferredOpOutcome = serde_json::from_value(value.clone()).ok()?;
        let channel = value.as_object().and_then(|object| {
            Some(OpChannelStatus {
                attached: object.get("attached")?.as_bool()?,
                pending_asks: serde_json::from_value(object.get("pending_asks")?.clone()).ok()?,
                next_seq: object.get("next_seq")?.as_u64()?,
                input_bytes: usize::try_from(object.get("input_bytes")?.as_u64()?).ok()?,
            })
        });
        Some(Self { outcome, channel })
    }
}

/// One server-originated frame of the op channel.
///
/// The terminal variants ([`Self::Done`], [`Self::Error`]) arrive exactly
/// once — unless the push lane dropped them, which is why the outcome is read
/// from `op.status` rather than from the frame.
#[derive(Debug, Clone, PartialEq)]
pub enum OpEvent {
    /// Incremental progress; advisory.
    Progress {
        /// The server-assigned sequence number.
        seq: u64,
        /// The worker's payload.
        params: Option<Value>,
    },
    /// A question the client answers with [`OpSession::answer`], naming this
    /// `seq` as the answer's `ref`.
    Ask {
        /// The server-assigned sequence number — the `ref` of the answer.
        seq: u64,
        /// The question payload.
        params: Option<Value>,
    },
    /// The task finished successfully.
    Done {
        /// The server-assigned sequence number.
        seq: u64,
        /// The worker's result.
        result: Option<Value>,
    },
    /// The task failed, or the channel was ended by a protocol violation.
    Error {
        /// The server-assigned sequence number.
        seq: u64,
        /// Why the op failed.
        error: JsonRpcError,
    },
}

impl OpEvent {
    /// The server-assigned sequence number.
    pub fn seq(&self) -> u64 {
        match self {
            Self::Progress { seq, .. } | Self::Ask { seq, .. } => *seq,
            Self::Done { seq, .. } | Self::Error { seq, .. } => *seq,
        }
    }

    /// The phase this event carries.
    pub fn phase(&self) -> OpPhase {
        match self {
            Self::Progress { .. } => OpPhase::Progress,
            Self::Ask { .. } => OpPhase::Ask,
            Self::Done { .. } => OpPhase::Done,
            Self::Error { .. } => OpPhase::Error,
        }
    }

    /// True for the two terminal phases.
    pub fn is_terminal(&self) -> bool {
        self.phase().is_terminal()
    }

    /// The payload of a progress or ask frame.
    pub fn params(&self) -> Option<&Value> {
        match self {
            Self::Progress { params, .. } | Self::Ask { params, .. } => params.as_ref(),
            Self::Done { .. } | Self::Error { .. } => None,
        }
    }

    /// The result of a successful terminal frame.
    pub fn result(&self) -> Option<&Value> {
        match self {
            Self::Done { result, .. } => result.as_ref(),
            _ => None,
        }
    }

    /// The error of a failed terminal frame.
    pub fn error(&self) -> Option<&JsonRpcError> {
        match self {
            Self::Error { error, .. } => Some(error),
            _ => None,
        }
    }

    fn from_frame(frame: &Frame) -> Result<Self, OpError> {
        let seq = frame.seq.unwrap_or(0);
        match frame.phase {
            Some(OpPhase::Progress) => Ok(Self::Progress {
                seq,
                params: frame.params.clone(),
            }),
            Some(OpPhase::Ask) => Ok(Self::Ask {
                seq,
                params: frame.params.clone(),
            }),
            Some(OpPhase::Done) => Ok(Self::Done {
                seq,
                result: frame.result.clone(),
            }),
            Some(OpPhase::Error) => Ok(Self::Error {
                seq,
                error: frame.error.clone().unwrap_or_else(|| {
                    JsonRpcError::internal_error("op error frame carried no error object")
                }),
            }),
            Some(phase) => Err(OpError::Protocol(format!(
                "the server sent a client-originated phase {phase:?} on the op channel"
            ))),
            None => Err(OpError::Protocol(
                "an op frame arrived without a phase".to_string(),
            )),
        }
    }
}

/// Everything that can go wrong while driving an op channel.
#[derive(Debug, thiserror::Error)]
pub enum OpError {
    /// The terminal frame was already delivered (or the session was created
    /// after the channel ended). The authoritative state is [`OpSession::status`].
    #[error("the op channel already ended")]
    Ended,
    /// A frame repeated a seq the session already delivered: the channel's
    /// clock went backwards.
    #[error("the op channel replayed seq {got} after seq {expected}")]
    SeqReplayed {
        /// The seq the session expected next.
        expected: u64,
        /// The seq that arrived instead.
        got: u64,
    },
    /// A frame skipped one or more seqs: frames were lost on the way.
    #[error("the op channel delivered seq {got} where seq {expected} was due")]
    SeqGap {
        /// The seq the session expected next.
        expected: u64,
        /// The seq that arrived instead.
        got: u64,
    },
    /// The local frame buffer overflowed and dropped frames. Delivery is at
    /// most once; resynchronize through [`OpSession::status`].
    #[error("the local op buffer dropped {skipped} frames")]
    Lagged {
        /// How many frames the buffer dropped.
        skipped: u64,
    },
    /// The capability this call needs is not available on this connection.
    #[error("the {feature} capability is unavailable: {detail}")]
    Unsupported {
        /// The capability name as it appears on the wire.
        feature: &'static str,
        /// Why it is unavailable.
        detail: String,
    },
    /// The session does not know which method created this op, so it cannot
    /// build a frame the server would accept.
    #[error("no accepted method is known for op {op_id}")]
    UnknownMethod {
        /// The op handle.
        op_id: String,
    },
    /// The server does not know this id (`-32052`): never issued, issued to
    /// another principal, or evicted before its window elapsed.
    #[error("unknown deferred operation")]
    Unknown,
    /// The id was issued and its validity window elapsed (`-32053`).
    #[error("deferred operation expired")]
    Expired,
    /// The server ended the channel on a phase / seq / ref violation
    /// (`-32056`); `detail` is the registry's stable sub-reason
    /// (`seq_replayed`, `no_outstanding_ask`, `method_mismatch`, …).
    #[error("op phase violation: {detail}")]
    PhaseViolation {
        /// The registry sub-reason.
        detail: String,
    },
    /// A frame or answer this client cannot read (version skew, or a service
    /// that overrode a built-in method). Permanent.
    #[error("unreadable op answer: {0}")]
    Protocol(String),
    /// No terminal frame — and no settled `op.status` — within the deadline.
    /// The op may still settle; the same handle stays collectable.
    #[error("the op did not settle within {0:?}")]
    Deadline(Duration),
    /// Transport or protocol failure on the underlying call.
    #[error(transparent)]
    Rpc(RpcError),
}

impl From<RpcError> for OpError {
    fn from(error: RpcError) -> Self {
        Self::from_rpc(error)
    }
}

impl OpError {
    /// Map a call-level error onto the op vocabulary, recognizing the
    /// registry codes both bare (`-32052` / `-32056` on a status or cancel
    /// call) and wrapped in the sender-lane refusal a stranded op frame gets
    /// (`-32600` + `data.reason = "op_frame_refused"` + `data.code`).
    fn from_rpc(error: RpcError) -> Self {
        if let RpcError::Rpc { code, data, .. } = &error {
            let reason = data
                .as_ref()
                .and_then(|data| data.get("reason"))
                .and_then(Value::as_str);
            let detail = data
                .as_ref()
                .and_then(|data| data.get("detail"))
                .and_then(Value::as_str)
                .map(str::to_string);
            // A refused op frame has no call id, so the server answers -32600
            // and keeps the registry code in `data.code`.
            let registry = data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_i64);
            let effective = match reason {
                Some("op_frame_refused") => registry.unwrap_or(*code),
                _ => *code,
            };
            match effective {
                error_codes::OPS_UNKNOWN => return Self::Unknown,
                error_codes::OPS_EXPIRED => return Self::Expired,
                error_codes::PHASE_VIOLATION => {
                    return Self::PhaseViolation {
                        detail: detail
                            .or_else(|| reason.map(str::to_string))
                            .unwrap_or_else(|| "phase_violation".to_string()),
                    }
                }
                _ => {}
            }
        }
        Self::Rpc(error)
    }

    /// Map the collection helpers' error vocabulary onto the op vocabulary.
    fn from_deferred(error: DeferredOpError) -> Self {
        match error {
            DeferredOpError::Unknown => Self::Unknown,
            DeferredOpError::Expired => Self::Expired,
            DeferredOpError::Deadline(deadline) => Self::Deadline(deadline),
            DeferredOpError::Protocol(message) => Self::Protocol(message),
            DeferredOpError::Rpc(error) => Self::from_rpc(error),
        }
    }
}

/// The reader half of one op channel: seq bookkeeping over a broadcast of
/// server op frames.
///
/// Split out from [`OpSession`] so the ordering rules are testable without a
/// connection: the sequence checks are the part that must not depend on a
/// socket behaving.
pub(crate) struct OpReader {
    frames: Mutex<broadcast::Receiver<Frame>>,
    state: StdMutex<ReaderState>,
}

#[derive(Debug)]
struct ReaderState {
    /// The seq the next server frame must carry; `0` means "unknown, accept
    /// whatever arrives next" (after a replay, a gap or a local overflow).
    expected: u64,
    /// True once a terminal frame was delivered. The channel is over; nothing
    /// else may be read from it.
    terminal: bool,
}

impl OpReader {
    pub(crate) fn new(frames: broadcast::Receiver<Frame>) -> Self {
        Self {
            frames: Mutex::new(frames),
            // The first frame is accepted whatever seq it carries:
            // `op_with_method` exists to rebuild a session for a handle the
            // caller restored from persisted state, and that handle's channel
            // may already be past seq 1 (or past its terminal frame). Demanding
            // seq 1 there reports a protocol violation for a healthy op and
            // drops the terminal frame with it; every later frame is still
            // checked against the chain this reader has seen.
            state: StdMutex::new(ReaderState {
                expected: 0,
                terminal: false,
            }),
        }
    }

    pub(crate) async fn next(&self) -> Result<OpEvent, OpError> {
        if self.state.lock().unwrap().terminal {
            return Err(OpError::Ended);
        }
        let mut frames = self.frames.lock().await;
        match frames.recv().await {
            Ok(frame) => self.accept(&frame),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                // Frames are gone: the seq chain cannot be checked any more,
                // so it restarts from whatever arrives next.
                self.resynchronize();
                Err(OpError::Lagged { skipped })
            }
            Err(broadcast::error::RecvError::Closed) => Err(OpError::Ended),
        }
    }

    fn accept(&self, frame: &Frame) -> Result<OpEvent, OpError> {
        let seq = frame.seq.unwrap_or(0);
        let mut state = self.state.lock().unwrap();
        if state.expected != 0 && seq != state.expected {
            let expected = state.expected;
            // Report the violation once, then accept the next frame whatever
            // its seq: a caller that needs the truth has `op.status`.
            state.expected = 0;
            return Err(if seq < expected {
                OpError::SeqReplayed { expected, got: seq }
            } else {
                OpError::SeqGap { expected, got: seq }
            });
        }
        let event = OpEvent::from_frame(frame)?;
        state.expected = seq.saturating_add(1);
        if event.is_terminal() {
            state.terminal = true;
        }
        Ok(event)
    }

    fn resynchronize(&self) {
        self.state.lock().unwrap().expected = 0;
    }
}

/// A live handle on one accepted op.
///
/// Created by [`RpcClient::op`]; cheap to clone in the sense that every clone
/// shares one frame reader (there is exactly one logical consumer per
/// channel — `next` serializes callers), one outbound seq counter and one
/// `op_id`.
pub struct OpSession {
    client: RpcClient,
    op_id: DeferredOpRef,
    method: Option<String>,
    reader: Arc<OpReader>,
    /// Shared with every other session for the same op: the server enforces
    /// one client sequence per op, not per session.
    next_client_seq: Arc<AtomicU64>,
}

impl std::fmt::Debug for OpSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpSession")
            .field("op_id", &self.op_id.as_str())
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

impl OpSession {
    pub(crate) fn new(
        client: RpcClient,
        op_id: DeferredOpRef,
        method: Option<String>,
        frames: broadcast::Receiver<Frame>,
        next_client_seq: Arc<AtomicU64>,
    ) -> Self {
        Self {
            client,
            op_id,
            method,
            reader: Arc::new(OpReader::new(frames)),
            next_client_seq,
        }
    }

    /// The op handle.
    pub fn op_id(&self) -> &DeferredOpRef {
        &self.op_id
    }

    /// The method whose handler deferred the work, when known.
    ///
    /// `op.attach` / `op.status` only need the handle, but every op frame the
    /// client sends must name the accepted method, so a session built for an
    /// id this client did not accept carries `None` and refuses to send input
    /// until it is rebuilt with [`RpcClient::op_with_method`].
    pub fn method(&self) -> Option<&str> {
        self.method.as_deref()
    }

    /// Read the next channel frame.
    ///
    /// `seq` is validated strictly against the channel's own ordering: a
    /// repeat answers [`OpError::SeqReplayed`], a skip [`OpError::SeqGap`], and
    /// both report the violation once and let the session resynchronize on the
    /// following frame. A terminal frame is delivered once; afterwards this
    /// answers [`OpError::Ended`] — the authoritative state is
    /// [`Self::status`].
    pub async fn next(&self) -> Result<OpEvent, OpError> {
        self.reader.next().await
    }

    /// The authoritative status read (`op.status`, or `ops.result` on a legacy
    /// connection).
    pub async fn status(&self) -> Result<OpStatus, OpError> {
        let method = if self.op_channel_usable() {
            OP_STATUS_METHOD
        } else {
            OPS_RESULT_METHOD
        };
        let value = self
            .client
            .call(method, self.op_params())
            .await
            .map_err(OpError::from_rpc)?;
        OpStatus::from_value(value)
            .ok_or_else(|| OpError::Protocol(format!("{method} answered an unreadable status")))
    }

    /// Request best-effort cancellation (`op.cancel`, or the `ops.cancel`
    /// alias on a legacy connection).
    ///
    /// The flag is advisory: the worker may finish anyway. A cancelled op that
    /// honors the request settles as `failed` with `-32055`.
    pub async fn cancel(&self) -> Result<OpsCancelResult, OpError> {
        let method = if self.op_channel_usable() {
            OP_CANCEL_METHOD
        } else {
            OPS_CANCEL_METHOD
        };
        let value = self
            .client
            .call(method, self.op_params())
            .await
            .map_err(OpError::from_rpc)?;
        serde_json::from_value(value).map_err(|error| {
            OpError::Protocol(format!("{method} answered an unreadable result: {error}"))
        })
    }

    /// Bind this connection to the op (WebSocket only, same principal).
    ///
    /// Required after a reconnect before [`Self::send_input`] or
    /// [`Self::answer`] can work: the op channel belongs to a connection, and
    /// a fresh one starts detached. Answers the status that proves it,
    /// including whether anything is already attached.
    pub async fn attach(&self) -> Result<OpStatus, OpError> {
        self.channel_call(OP_ATTACH_METHOD, "op").await
    }

    /// Release this connection from the op. The worker keeps running and the
    /// outcome stays collectable through [`Self::status`].
    pub async fn detach(&self) -> Result<OpStatus, OpError> {
        self.channel_call(OP_DETACH_METHOD, "op").await
    }

    /// Send additional input (`input` frame) and return its client seq.
    ///
    /// The seq is assigned here, strictly increasing per op — the counter
    /// outlives the sessions, so a second session for the same handle continues
    /// where the first stopped — because the server refuses a replay with
    /// `-32056` and a refused frame ends the channel. The method must be known — it is echoed on every op frame and
    /// the server rejects a mismatch.
    ///
    /// An op frame has no correlating id, so this resolves once the frame is
    /// on the wire, not when the server has acted on it: a refused frame is
    /// recorded by [`RpcClient::last_refusal`] (and, when the refusal ends the
    /// channel, arrives as a terminal [`OpEvent::Error`]).
    pub async fn send_input(&self, params: Value) -> Result<u64, OpError> {
        self.send_frame(OpPhase::Input, None, params).await
    }

    /// Answer the `ask` that carried `ask_seq`, and return the frame's client
    /// seq.
    ///
    /// `ask_seq` is the `ref` of the answer: the server refuses an answer that
    /// names no outstanding ask (or one already answered) with `-32056`
    /// `no_outstanding_ask`.
    pub async fn answer(&self, ask_seq: u64, params: Value) -> Result<u64, OpError> {
        self.send_frame(OpPhase::Answer, Some(ask_seq), params)
            .await
    }

    /// Wait for the op to settle and return its outcome.
    ///
    /// The terminal frame is notification, not proof: delivery on the push
    /// lane is at most once, so this also polls [`Self::status`] on the client's
    /// op-poll cadence and answers as soon as either says the op is settled.
    /// The outcome itself always comes from the authoritative read.
    ///
    /// - `Duration::ZERO` (or a deadline already past) answers
    ///   [`OpError::Deadline`] without a read; an absurdly large deadline is
    ///   clamped instead of panicking.
    /// - A legacy connection collects through `ops.result` / `ops.settled`
    ///   exactly like [`RpcClient::await_op`].
    /// - A **settled failure is a value, not an error**: `Ok(outcome)` with
    ///   [`DeferredOpStatus::Failed`] carries the worker's error, while `Err`
    ///   means collection itself failed.
    pub async fn await_done(&self, deadline: Duration) -> Result<DeferredOpOutcome, OpError> {
        if !self.op_channel_usable() {
            return self
                .client
                .await_op(&self.op_id, deadline)
                .await
                .map_err(OpError::from_deferred);
        }
        let cadence = PollCadence::from_config(self.client.config());
        let end = tokio::time::Instant::now()
            .checked_add(deadline)
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(86_400));
        let mut delay = cadence.initial();
        // Poll immediately: an op that settled before this session existed has
        // no frames left to deliver.
        let mut next_poll = tokio::time::Instant::now();
        loop {
            let remaining = end.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(OpError::Deadline(deadline));
            }
            tokio::select! {
                biased;
                event = self.next() => match event {
                    Ok(event) if event.is_terminal() => return self.settled_outcome().await,
                    // Progress and asks are advisory: the terminal frame (or
                    // the status read below) is what ends the wait.
                    Ok(_) => continue,
                    // The channel cannot answer (a gap, a dropped frame, a
                    // terminal frame already consumed): fall through to the
                    // authoritative read.
                    Err(OpError::Ended)
                    | Err(OpError::Lagged { .. })
                    | Err(OpError::SeqReplayed { .. })
                    | Err(OpError::SeqGap { .. }) => {}
                    Err(error) => return Err(error),
                },
                _ = tokio::time::sleep_until(next_poll) => {}
            }
            let remaining = end.saturating_duration_since(tokio::time::Instant::now());
            let read = tokio::time::timeout(remaining, self.status()).await;
            match read {
                Err(_) => return Err(OpError::Deadline(deadline)),
                Ok(Ok(status)) if status.outcome.is_settled() => return Ok(status.outcome),
                Ok(Ok(_)) => {}
                // Transport trouble: the op is still alive on the server, so
                // keep trying until the deadline.
                Ok(Err(OpError::Rpc(
                    RpcError::Closed | RpcError::Timeout(_) | RpcError::Transport(_),
                ))) => {}
                Ok(Err(error)) => return Err(error),
            }
            delay = cadence.grow(delay);
            next_poll = (tokio::time::Instant::now() + delay).min(end);
        }
    }

    async fn settled_outcome(&self) -> Result<DeferredOpOutcome, OpError> {
        Ok(self.status().await?.outcome)
    }

    async fn channel_call(
        &self,
        method: &'static str,
        feature: &'static str,
    ) -> Result<OpStatus, OpError> {
        self.require_op_channel(feature)?;
        let value = self
            .client
            .call(method, self.op_params())
            .await
            .map_err(OpError::from_rpc)?;
        OpStatus::from_value(value)
            .ok_or_else(|| OpError::Protocol(format!("{method} answered an unreadable status")))
    }

    async fn send_frame(
        &self,
        phase: OpPhase,
        ask_ref: Option<u64>,
        params: Value,
    ) -> Result<u64, OpError> {
        self.require_op_channel("op")?;
        let method = self.method.clone().ok_or_else(|| OpError::UnknownMethod {
            op_id: self.op_id.to_string(),
        })?;
        let seq = self.next_client_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut frame = Frame::op(self.op_id.as_str(), phase, seq, method).with_params(params);
        if let Some(ask_ref) = ask_ref {
            frame = frame.with_ref(ask_ref);
        }
        // Validate before the frame reaches the socket: a shape the wire would
        // refuse must not end a live channel.
        frame
            .validate()
            .map_err(|error| OpError::Protocol(error.to_string()))?;
        self.client.send_op_frame(frame).await?;
        Ok(seq)
    }

    fn op_params(&self) -> Value {
        json!({ "op_id": self.op_id.as_str() })
    }

    /// True when this connection serves the op channel: the kind dialect (op
    /// frames are always kind frames) plus both ends' `op` declaration.
    fn op_channel_usable(&self) -> bool {
        self.client.negotiated().is_some_and(|negotiated| {
            negotiated.dialect().is_kind() && negotiated.supports(ClientFeatures::OP)
        })
    }

    fn require_op_channel(&self, feature: &'static str) -> Result<(), OpError> {
        if self.op_channel_usable() {
            return Ok(());
        }
        Err(OpError::Unsupported {
            feature,
            detail: match self.client.negotiated() {
                Some(negotiated) => format!(
                    "the connection settled on the {:?} dialect (server features: {:?})",
                    negotiated.dialect(),
                    negotiated.server
                ),
                None => "no connection has completed a handshake yet".to_string(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plana::jsonrpc::deferred::DeferredOpStatus;

    fn op_frame(seq: u64, phase: OpPhase) -> Frame {
        let mut frame = Frame::op("op", phase, seq, "m");
        if phase == OpPhase::Error {
            frame = frame.with_error(JsonRpcError::internal_error("boom"));
        }
        frame
    }

    fn reader(capacity: usize) -> (broadcast::Sender<Frame>, OpReader) {
        let (tx, rx) = broadcast::channel(capacity);
        (tx, OpReader::new(rx))
    }

    #[tokio::test]
    async fn a_replayed_seq_is_reported_once_and_the_reader_resynchronizes() {
        let (tx, reader) = reader(8);
        tx.send(op_frame(1, OpPhase::Progress)).expect("open");
        tx.send(op_frame(1, OpPhase::Progress)).expect("open");
        tx.send(op_frame(2, OpPhase::Progress)).expect("open");
        let first = reader.next().await.expect("seq 1 is due");
        assert_eq!(first.seq(), 1);
        match reader.next().await {
            Err(OpError::SeqReplayed { expected, got }) => {
                assert_eq!((expected, got), (2, 1));
            }
            other => panic!("expected a replay report, got {other:?}"),
        }
        // The violation is reported once: the next frame is accepted so a
        // caller that reads on is not wedged on a dead channel.
        assert_eq!(reader.next().await.expect("resynchronized").seq(), 2);
    }

    #[tokio::test]
    async fn a_skipped_seq_is_a_gap() {
        let (tx, reader) = reader(8);
        tx.send(op_frame(1, OpPhase::Progress)).expect("open");
        tx.send(op_frame(3, OpPhase::Progress)).expect("open");
        assert_eq!(reader.next().await.expect("seq 1").seq(), 1);
        match reader.next().await {
            Err(OpError::SeqGap { expected, got }) => assert_eq!((expected, got), (2, 3)),
            other => panic!("expected a gap report, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_terminal_frame_is_delivered_once_and_then_the_channel_is_over() {
        let (tx, reader) = reader(8);
        tx.send(op_frame(1, OpPhase::Done)).expect("open");
        let done = reader.next().await.expect("the terminal frame");
        assert!(done.is_terminal());
        assert!(matches!(done, OpEvent::Done { .. }));
        assert!(matches!(reader.next().await, Err(OpError::Ended)));
    }

    #[tokio::test]
    async fn a_lagged_buffer_is_reported_and_the_reader_resynchronizes() {
        let (tx, reader) = reader(2);
        for seq in 1..=6 {
            tx.send(op_frame(seq, OpPhase::Progress)).expect("open");
        }
        assert!(matches!(
            reader.next().await,
            Err(OpError::Lagged { skipped }) if skipped >= 1
        ));
        // Whatever survived the overflow is accepted, whatever its seq: the
        // chain restarts.
        let event = reader.next().await.expect("a survivor");
        assert!(event.seq() >= 5);
    }

    #[tokio::test]
    async fn a_server_phase_frame_a_client_never_sends_still_maps_to_an_event() {
        let frame = Frame::op("op", OpPhase::Ask, 4, "m").with_params(json!({"q": 1}));
        let event = OpEvent::from_frame(&frame).expect("ask");
        assert_eq!(event.phase(), OpPhase::Ask);
        assert_eq!(event.params().expect("params")["q"], 1);

        // A client-originated phase on the server's lane is a protocol defect.
        let wrong = Frame::op("op", OpPhase::Input, 5, "m").with_params(json!({}));
        assert!(matches!(
            OpEvent::from_frame(&wrong),
            Err(OpError::Protocol(_))
        ));
    }

    #[test]
    fn both_acceptance_shapes_yield_the_same_handle() {
        let legacy = json!({"op_id": "01912345-6789-7abc-8def-0123456789ae", "expires_in": 600});
        let accepted = OpAccepted::parse(&legacy, "slow.upstream").expect("legacy shape");
        assert_eq!(accepted.expires_in, 600);
        assert_eq!(accepted.expires_at, None);
        assert_eq!(
            accepted.op_id.as_str(),
            "01912345-6789-7abc-8def-0123456789ae"
        );
        // The normalized object is itself a parseable acceptance.
        assert_eq!(
            OpAccepted::parse(&accepted.to_value(), "slow.upstream"),
            Some(accepted.clone())
        );
        // A result that merely carries an `op_id` is not an acceptance.
        assert_eq!(OpAccepted::parse(&json!({"op_id": "x"}), "m"), None);
        assert_eq!(
            OpAccepted::parse(&json!({"op_id": "x", "expires_in": 0}), "m"),
            None
        );
        assert_eq!(OpAccepted::parse(&json!({"result": 1}), "m"), None);
    }

    #[test]
    fn a_status_answer_separates_the_outcome_from_the_channel() {
        let value = json!({
            "op_id": "01912345-6789-7abc-8def-0123456789ae",
            "status": "pending",
            "method": "slow.upstream",
            "expires_in": 300,
            "cancel_requested": false,
            "attached": true,
            "pending_asks": [2],
            "next_seq": 4,
            "input_bytes": 17
        });
        let status = OpStatus::from_value(value).expect("status");
        assert_eq!(status.outcome.status, DeferredOpStatus::Pending);
        assert!(status.attached());
        let channel = status.channel.expect("channel bookkeeping");
        assert_eq!(channel.pending_asks, vec![2]);
        assert_eq!(channel.next_seq, 4);
        assert_eq!(channel.input_bytes, 17);

        // The legacy `ops.result` answer carries no channel fields.
        let legacy = json!({
            "op_id": "01912345-6789-7abc-8def-0123456789ae",
            "status": "completed",
            "method": "slow.upstream",
            "expires_in": 300,
            "cancel_requested": false,
            "result": {"done": true}
        });
        let status = OpStatus::from_value(legacy).expect("outcome only");
        assert!(status.channel.is_none());
        assert!(status.is_settled());
        assert!(!status.attached());
    }

    #[test]
    fn registry_codes_map_onto_the_op_error_vocabulary() {
        let unknown = OpError::from_rpc(RpcError::Rpc {
            code: error_codes::OPS_UNKNOWN,
            message: "unknown".into(),
            data: None,
        });
        assert!(matches!(unknown, OpError::Unknown));

        let violation = OpError::from_rpc(RpcError::Rpc {
            code: error_codes::PHASE_VIOLATION,
            message: "violation".into(),
            data: Some(json!({"reason": "phase_violation", "detail": "seq_replayed"})),
        });
        match violation {
            OpError::PhaseViolation { detail } => assert_eq!(detail, "seq_replayed"),
            other => panic!("expected a phase violation, got {other:?}"),
        }

        // A stranded op frame is refused as -32600 with the registry code kept
        // in `data.code`; the client still learns what happened.
        let refused = OpError::from_rpc(RpcError::Rpc {
            code: error_codes::INVALID_REQUEST,
            message: "refused".into(),
            data: Some(json!({
                "reason": "op_frame_refused",
                "code": error_codes::PHASE_VIOLATION,
                "detail": "not_attached",
                "registry_reason": "phase_violation"
            })),
        });
        match refused {
            OpError::PhaseViolation { detail } => assert_eq!(detail, "not_attached"),
            other => panic!("expected a phase violation, got {other:?}"),
        }

        // An unrelated server error stays a transport-level failure.
        let other = OpError::from_rpc(RpcError::Rpc {
            code: error_codes::INTERNAL_ERROR,
            message: "boom".into(),
            data: None,
        });
        assert!(matches!(other, OpError::Rpc(_)));
    }
}
