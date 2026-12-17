//! Per-connection machinery: the read loop, the three-lane writer, and the
//! outbound handles handlers push frames through.
//!
//! Every connection drains three lanes in a fixed priority order:
//!
//! | lane | carries | bound | overflow |
//! |---|---|---|---|
//! | control | heartbeat acks, close frames | unbounded | — (always overtakes) |
//! | reply | call responses | `data_lane_capacity` | send budget, then the
//!   connection is declared wedged and torn down |
//! | push | events, op frames, server-initiated calls | `push_lane_capacity` |
//!   drop + count, never block |
//!
//! The split exists so a client that stops reading (or that subscribes to a
//! chatty event stream) can never stall the authoritative request/response
//! path, and so the liveness signal can never queue behind either. The
//! authoritative path for a long task is `op.status`; the push lane is
//! advisory by construction.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use plana::jsonrpc::deferred::DeferredOpRef;
use plana::jsonrpc::wire::{
    Frame, FrameError, FrameId, FrameReason, ParsedFrame, WireKind, WireMode,
};
use plana::jsonrpc::{Id, JsonRpcError, JsonRpcNotification, JsonRpcResponse, JSONRPC_VERSION};
use serde_json::{json, Value};

use crate::auth::{AuthContext, Principal};
use crate::close_codes;
use crate::deferred::DeferredOpsError;
use crate::server::{
    deferred_stalled_reply, op_acceptance_reply, stalled_reply, ClientEvent, RpcRequestCtx,
    RpcServer,
};
use crate::wire::{
    ClientOpFrame, ConnectionCaps, Counter, DeferralCell, Features, OpFrameError, WireMetrics,
    NEGOTIATE_METHOD,
};

/// One serialized frame or a close request bound for the socket.
pub(crate) enum Wire {
    Text(String),
    Close(u16, &'static str),
}

/// The frame could not be delivered: the lane was full (and dropped it) or the
/// writer is gone.
#[derive(Debug)]
pub struct LaneClosed;

/// Where a handle's push lane drains.
///
/// The server's own connections feed one writer task that drains all three
/// lanes as [`Wire`] values; a host that owns its socket hands plana a bounded
/// text lane it drains itself ([`OutboundHandle::bounded`]). Both go through
/// the same `try_send` + count path ([`OutboundHandle::offer`]), so the
/// overflow semantics cannot drift between them.
#[derive(Clone)]
enum PushLane {
    Server(mpsc::Sender<Wire>),
    Host(mpsc::Sender<String>),
}

/// How a bounded lane refused a frame. Both lane shapes answer the same two
/// ways, so one match serves both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushRefusal {
    Full,
    Closed,
}

impl<T> From<mpsc::error::TrySendError<T>> for PushRefusal {
    fn from(error: mpsc::error::TrySendError<T>) -> Self {
        match error {
            mpsc::error::TrySendError::Full(_) => Self::Full,
            mpsc::error::TrySendError::Closed(_) => Self::Closed,
        }
    }
}

/// The outcome a peer delivers for one server-initiated call. Dropping it
/// before the reply arrives abandons the pairing, so the pending table never
/// keeps an entry nobody is waiting on.
pub struct CallReply {
    receiver: Option<oneshot::Receiver<Result<Value, JsonRpcError>>>,
    abandon: PendingReplies,
    key: String,
}

impl CallReply {
    /// The reply outcome, or `None` when the connection ended first.
    pub async fn resolved(mut self) -> Option<Result<Value, JsonRpcError>> {
        // Taking the receiver leaves an empty slot; the drop guard then
        // unregisters a pairing nobody waits on (a completed reply has already
        // left the table, so the cancel is a no-op).
        self.receiver.take()?.await.ok()
    }
}

impl std::future::Future for CallReply {
    type Output = Option<Result<Value, JsonRpcError>>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // A taken receiver means the reply already arrived (or the pairing
        // was dropped): polling again answers None, the way a finished
        // oneshot does.
        let Some(receiver) = self.receiver.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        // A oneshot receiver is Unpin; polling in place leaves it registered
        // until the reply arrives, and the drop guard still abandons it.
        match std::pin::Pin::new(receiver).poll(cx) {
            std::task::Poll::Ready(outcome) => {
                let _ = self.receiver.take();
                std::task::Poll::Ready(outcome.ok())
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Drop for CallReply {
    fn drop(&mut self) {
        self.abandon.cancel(&self.key);
    }
}

type ReplySender = oneshot::Sender<Result<Value, JsonRpcError>>;

/// Server-initiated call ids awaiting their reply frame.
#[derive(Clone, Default)]
struct PendingReplies(Arc<Mutex<HashMap<String, ReplySender>>>);

impl PendingReplies {
    fn register(&self, key: String) -> CallReply {
        let (sender, receiver) = oneshot::channel();
        self.0.lock().unwrap().insert(key.clone(), sender);
        CallReply {
            receiver: Some(receiver),
            abandon: self.clone(),
            key,
        }
    }

    fn cancel(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }

    fn complete(&self, key: &str, outcome: Result<Value, JsonRpcError>) -> bool {
        let Some(sender) = self.0.lock().unwrap().remove(key) else {
            return false;
        };
        let _ = sender.send(outcome);
        true
    }
}

/// A handler that began a deferred op and then answered with an error has
/// no caller for that op: abandon it in the registry (the slot is freed, not
/// flagged) and retire it from the acceptance table, so a failing handler
/// cannot fill the pending window with work nobody will collect.
pub(crate) fn abandon_acceptance(server: &RpcServer, acceptance: &DeferralCell) {
    if let Some(created) = acceptance.take() {
        // Free the registry slot now; a mere cancel flag would keep the
        // entry reserved until its window closed.
        server.deferred.abandon(&created.op_id);
        server.pending_ops().remove(created.op_id.as_str());
    }
}

/// The correlation key of a frame id, so a numeric legacy id and a string id
/// that happen to spell the same digits never collide.
fn reply_key(id: &str) -> String {
    format!("s:{id}")
}

/// Handler-facing handle for frames this connection sends outside the
/// request/response path.
///
/// The reply lane is used by the dispatch path only; handlers get the push
/// lane (events, op frames, server-initiated calls), which drops and counts
/// instead of applying backpressure.
#[derive(Clone)]
pub struct OutboundHandle {
    control: mpsc::UnboundedSender<Wire>,
    reply: mpsc::Sender<Wire>,
    push: PushLane,
    caps: ConnectionCaps,
    wire_mode: WireMode,
    metrics: WireMetrics,
    replies: PendingReplies,
}

impl OutboundHandle {
    /// A handle whose frames always fail. Used for the HTTP POST fallback
    /// transport, which has no server-initiated direction.
    pub fn closed() -> Self {
        // Every receiver is dropped at once: each lane refuses, which is what
        // the HTTP POST fallback and `op.detach` rely on.
        let (control, reply) = undrained_lanes();
        let (push, _push_rx) = mpsc::channel(1);
        Self::with_lanes(
            control,
            reply,
            PushLane::Server(push),
            ConnectionCaps::default(),
            // Never sends; the dialect is irrelevant.
            WireMode::Legacy,
            WireMetrics::default(),
        )
    }

    /// A handle over a bounded push lane the **host** drains itself.
    ///
    /// For a service that embeds the op registry ([`crate::PendingOps`],
    /// [`crate::DeferredOps`]) behind its own WebSocket loop instead of
    /// hosting [`RpcServer`]: create a bounded channel, keep the receiver in
    /// the writer task and hand the sender here. The handle then has exactly
    /// the server's own push semantics, because it is the same code path —
    /// frames are offered with `try_send`, a full lane **drops the frame and
    /// counts it** in `metrics` (`push_dropped`, the counter the server's own
    /// lane uses) and never waits, and a writer that is gone answers
    /// [`LaneClosed`].
    ///
    /// - `wire_mode` is the dialect the host speaks to its peer; `caps` is
    ///   the feature set that peer declared. The caps are shared between
    ///   handle and host, so a handshake that completes after the handle
    ///   exists still widens it ([`ConnectionCaps::merge`]).
    /// - `metrics` is the host's own [`WireMetrics`] clone: keep one for a
    ///   health or metrics endpoint, the way a server mounts
    ///   [`RpcServer::wire_metrics`].
    /// - The bound is the host's, and the type enforces it: `mpsc::Sender` is
    ///   the bounded sender (an unbounded lane is a different type), and a
    ///   zero capacity panics at the host's own `mpsc::channel(0)` call,
    ///   before plana sees the lane.
    /// - The control and reply lanes belong to the server's read loop and are
    ///   closed here. A server-initiated call can be sent with
    ///   [`OutboundHandle::call`], but its reply is matched by the read loop,
    ///   so a host handle never resolves one.
    pub fn bounded(
        push: mpsc::Sender<String>,
        wire_mode: WireMode,
        caps: ConnectionCaps,
        metrics: WireMetrics,
    ) -> Self {
        let (control, reply) = undrained_lanes();
        Self::with_lanes(
            control,
            reply,
            PushLane::Host(push),
            caps,
            wire_mode,
            metrics,
        )
    }

    /// Assemble a handle over its three lanes. Crate-private: the control and
    /// reply lanes are the read loop's ([`run`]); a host supplies only the
    /// push lane.
    fn with_lanes(
        control: mpsc::UnboundedSender<Wire>,
        reply: mpsc::Sender<Wire>,
        push: PushLane,
        caps: ConnectionCaps,
        wire_mode: WireMode,
        metrics: WireMetrics,
    ) -> Self {
        Self {
            control,
            reply,
            push,
            caps,
            wire_mode,
            metrics,
            replies: PendingReplies::default(),
        }
    }

    /// The capabilities this connection negotiated.
    pub fn features(&self) -> Features {
        self.caps.features()
    }

    /// True when the peer declared `feature` in the handshake.
    pub fn declares(&self, feature: Features) -> bool {
        self.caps.declares(feature)
    }

    pub(crate) fn caps(&self) -> &ConnectionCaps {
        &self.caps
    }

    /// True when this connection emits `kind` frames: `strict` always does,
    /// `dual` does only for a peer that negotiated the `kind` feature, and
    /// `legacy` never does.
    pub(crate) fn emit_kind(&self) -> bool {
        match self.wire_mode {
            WireMode::Legacy => false,
            WireMode::Strict => true,
            WireMode::Dual => self.caps.declares(Features::KIND),
        }
    }

    /// Enqueue an event frame for this client (push lane).
    ///
    /// `Err` means the frame was dropped: the lane is full, or the writer is
    /// gone. Never waits, so a slow client cannot stall the caller.
    pub fn push_event(&self, method: &str, params: Value) -> Result<(), LaneClosed> {
        let text = self.encode_event(method, params).ok_or(LaneClosed)?;
        self.push_text(text)
    }

    fn encode_event(&self, method: &str, params: Value) -> Option<String> {
        let text = if self.emit_kind() {
            serde_json::to_string(&Frame::event(method, Some(params)))
        } else {
            serde_json::to_string(&JsonRpcNotification {
                jsonrpc: JSONRPC_VERSION.to_string(),
                method: method.to_string(),
                params: Some(params),
            })
        };
        text.ok()
    }

    /// Enqueue one `op` frame for this client (push lane). Op frames exist only
    /// in the kind dialect, so this always serializes a `kind` frame.
    pub fn push_op_frame(&self, frame: &Frame) -> Result<(), LaneClosed> {
        let text = serde_json::to_string(frame).map_err(|_| LaneClosed)?;
        self.push_text(text)
    }

    /// Send a server-initiated call and await the peer's reply.
    ///
    /// The peer must have declared the `reverse-call` feature (the server never
    /// sends a frame a peer did not declare). The returned future resolves when
    /// the matching `reply` frame arrives (or the peer sends an error reply);
    /// dropping it abandons the pairing.
    pub fn call(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(String, CallReply), LaneClosed> {
        if !self.declares(Features::REVERSE_CALL) {
            return Err(LaneClosed);
        }
        let Id::String(call_id) = Id::new_uuid() else {
            return Err(LaneClosed);
        };
        let text = serde_json::to_string(&Frame::call(call_id.clone(), method, params))
            .map_err(|_| LaneClosed)?;
        let key = reply_key(&call_id);
        let receiver = self.replies.register(key.clone());
        if let Err(error) = self.push_text(text) {
            self.replies.cancel(&key);
            return Err(error);
        }
        Ok((call_id, receiver))
    }

    /// Enqueue a notification frame for this client.
    ///
    /// Kept as an `async` method for the handler API that already awaits it;
    /// the frame is enqueued without waiting (push lane semantics). A full
    /// lane drops the frame, counts it and still answers `Ok` — a notification
    /// is advisory, so a slow client must not turn a handler's call into an
    /// error. `Err` means the connection is gone.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), LaneClosed> {
        let text = self.encode_event(method, params).ok_or(LaneClosed)?;
        self.push_text_advisory(text)
    }

    /// Best-effort alias of [`OutboundHandle::notify`], retained for the
    /// deferred registry's advisory settlement announcement.
    pub fn try_notify(&self, method: &str, params: Value) -> Result<(), LaneClosed> {
        let text = self.encode_event(method, params).ok_or(LaneClosed)?;
        self.push_text_advisory(text)
    }

    fn push_text(&self, text: String) -> Result<(), LaneClosed> {
        self.offer(text).map_err(|_| LaneClosed)
    }

    /// Advisory variant: a saturated lane drops the frame (counted) and still
    /// answers `Ok`; only a closed writer is an error.
    fn push_text_advisory(&self, text: String) -> Result<(), LaneClosed> {
        match self.offer(text) {
            Err(PushRefusal::Full) => Ok(()),
            other => other.map_err(|_| LaneClosed),
        }
    }

    /// Offer one text frame to the push lane without waiting — the one
    /// overflow path both lane shapes share. `Ok` is enqueued; a full lane
    /// drops the frame and counts it; a writer that is gone is an error.
    /// Every enqueue lands in `push_frames`, every drop in `push_dropped`.
    fn offer(&self, text: String) -> Result<(), PushRefusal> {
        let refused = match &self.push {
            PushLane::Server(lane) => lane.try_send(Wire::Text(text)).err().map(PushRefusal::from),
            PushLane::Host(lane) => lane.try_send(text).err().map(PushRefusal::from),
        };
        match refused {
            None => {
                self.metrics.bump(Counter::PushFrame);
                Ok(())
            }
            Some(refusal) => {
                self.metrics.bump(Counter::PushDropped);
                Err(refusal)
            }
        }
    }

    /// Write one control-lane frame (heartbeat ack, close). Unbounded, so it
    /// overtakes any backlog on the other lanes.
    pub(crate) fn control(&self, wire: Wire) {
        let _ = self.control.send(wire);
    }

    /// Queue one response frame on the reply lane. Returns `false` when the
    /// frame could NOT be queued — the writer is gone, or the lane stayed full
    /// past `budget` (a client that stopped reading). The caller treats `false`
    /// as "this connection can no longer be served" and stops reading, which
    /// ends the connection instead of pinning its slot forever (audit R1-JR-3).
    pub(crate) async fn send_reply(&self, budget: Duration, reply: OutReply) -> bool {
        let Some(text) = encode_reply(self.emit_kind(), &reply) else {
            // Nothing to send is not a wedge.
            return true;
        };
        self.metrics.bump(Counter::ReplyFrame);
        match tokio::time::timeout(budget, self.reply.send(Wire::Text(text))).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                tracing::debug!("reply lane closed while responding");
                false
            }
            Err(_) => {
                tracing::warn!("reply lane stayed full past the send budget; connection is wedged");
                false
            }
        }
    }

    /// Complete the pending server-initiated call `key` with `outcome`. False
    /// when no such call is pending (an unsolicited or already-answered reply).
    pub(crate) fn complete_reply(&self, key: &str, outcome: Result<Value, JsonRpcError>) -> bool {
        self.replies.complete(key, outcome)
    }
}

/// Control and reply senders whose receivers are already gone: nothing the
/// server's read loop does with them can succeed, which is the point for a
/// handle that is closed or drained by a host.
fn undrained_lanes() -> (mpsc::UnboundedSender<Wire>, mpsc::Sender<Wire>) {
    let (control, _control_rx) = mpsc::unbounded_channel();
    let (reply, _reply_rx) = mpsc::channel(1);
    (control, reply)
}

/// One frame the server sends in response to a call, in the dialect the
/// connection negotiated.
pub(crate) enum OutReply {
    Result(FrameId, Value),
    Error(FrameId, JsonRpcError),
    OpAccept {
        id: FrameId,
        op_id: String,
        expires_in: u64,
        expires_at_ms: Option<i64>,
    },
}

/// Serialize a reply, falling back to the legacy shape whenever the kind frame
/// would not be a legal wire frame (a legacy id, a null id on a non-parse
/// error): the validator is the single gate, so no caller has to remember the
/// per-kind id rules.
pub(crate) fn encode_reply(emit_kind: bool, reply: &OutReply) -> Option<String> {
    if emit_kind {
        let frame = match reply {
            OutReply::Result(id, result) => Frame::reply_with_id(id.clone(), result.clone()),
            OutReply::Error(id, error) => Frame::reply_error_with_id(id.clone(), error.clone()),
            OutReply::OpAccept {
                id,
                op_id,
                expires_in,
                expires_at_ms,
            } => Frame::reply_op_with_id(id.clone(), op_id.clone(), *expires_in, *expires_at_ms),
        };
        if frame.validate().is_ok() {
            if let Ok(text) = serde_json::to_string(&frame) {
                return Some(text);
            }
        }
    }
    let response = match reply {
        OutReply::Result(id, result) => JsonRpcResponse::success(id.clone().into(), result.clone()),
        OutReply::Error(id, error) => JsonRpcResponse::error(id.clone().into(), error.clone()),
        OutReply::OpAccept {
            id,
            op_id,
            expires_in,
            expires_at_ms,
        } => Frame::reply_op_with_id(id.clone(), op_id.clone(), *expires_in, *expires_at_ms)
            .to_legacy_projection()
            .unwrap_or_else(|| {
                JsonRpcResponse::success(
                    id.clone().into(),
                    json!({
                        "op_id": op_id,
                        "expires_in": expires_in,
                        "expires_at": expires_at_ms,
                    }),
                )
            }),
    };
    serde_json::to_string(&response).ok()
}

/// Drive one accepted WebSocket connection to completion.
///
/// The read loop owns frame classification and dispatch, a dedicated writer
/// task owns the sink and drains control → reply → push with a biased
/// `select!`, and a close oneshot wakes the writer when the read loop exits so
/// idle connections cannot leak the receiver.
pub(crate) async fn run(
    socket: WebSocket,
    server: Arc<RpcServer>,
    conn_auth: AuthContext,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (sink, mut stream) = socket.split();

    let (control_tx, control_rx) = mpsc::unbounded_channel::<Wire>();
    let (reply_tx, reply_rx) = mpsc::channel::<Wire>(server.config.data_lane_capacity.max(1));
    let (push_tx, push_rx) = mpsc::channel::<Wire>(server.config.push_lane_capacity.max(1));
    let (close_tx, close_rx) = oneshot::channel::<()>();

    let writer = tokio::spawn(run_writer(sink, control_rx, reply_rx, push_rx, close_rx));

    let metrics = server.wire_metrics();
    let principal = server.principal_for(&conn_auth);
    let outbound = OutboundHandle::with_lanes(
        control_tx,
        reply_tx,
        PushLane::Server(push_tx),
        ConnectionCaps::default(),
        server.config.wire_mode,
        metrics.clone(),
    );
    let connection = Connection {
        server: &server,
        auth: &conn_auth,
        outbound: &outbound,
        connection_id: server.next_connection_id(),
        principal,
        metrics,
    };

    while let Some(frame) = read_frame(&mut stream, server.config.idle_timeout).await {
        match frame {
            ReadFrame::Message(msg) => match msg {
                Message::Text(text) => {
                    if !connection.handle_text(&text).await {
                        // Audit R1-JR-3: the reply lane stayed full past the
                        // send budget — the client stopped reading and the
                        // connection is wedged. Abort the writer (its select
                        // cannot observe close_rx while it is parked inside a
                        // blocked socket write) and end this connection: the
                        // slot is released and the client reconnects fresh.
                        tracing::warn!(
                            "reply lane wedged past the send budget; closing the connection"
                        );
                        writer.abort();
                        break;
                    }
                }
                Message::Binary(_) => {
                    // The profile is text-only; binary frames are a protocol
                    // violation, not a transient quirk.
                    connection.outbound.control(Wire::Close(
                        close_codes::UNSUPPORTED_DATA,
                        "binary frames are not part of this profile",
                    ));
                    break;
                }
                Message::Close(_) => break,
                // Ping/Pong are answered by the WebSocket layer itself;
                // receiving either still reset the idle window in
                // `read_frame`.
                Message::Ping(_) | Message::Pong(_) => {}
            },
            ReadFrame::Idle => {
                outbound.control(Wire::Close(
                    close_codes::IDLE_TIMEOUT,
                    "no inbound frame within the idle window",
                ));
                break;
            }
            ReadFrame::Gone => break,
        }
    }

    // Every subscription of this connection goes away with it, whichever
    // principal made it: a closed socket must leave nothing in the hub. Done
    // before the handle is dropped so a publish racing with this teardown
    // either finds the subscription (and drops the frame into a lane nobody
    // drains) or does not find it — never a live entry for a dead connection.
    if let Some(hub) = server.hub.as_ref() {
        let removed = hub.unsubscribe_connection(connection.connection_id);
        if removed > 0 {
            tracing::debug!(
                connection_id = connection.connection_id,
                subscriptions = removed,
                "connection closed; its event subscriptions are released"
            );
        }
    }

    drop(outbound);
    let _ = close_tx.send(());
}

enum ReadFrame {
    Message(Message),
    Idle,
    Gone,
}

async fn read_frame<S>(stream: &mut S, idle: std::time::Duration) -> Option<ReadFrame>
where
    S: futures::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    match tokio::time::timeout(idle, stream.next()).await {
        // Elapsed without any inbound frame: heartbeat starvation.
        Err(_) => Some(ReadFrame::Idle),
        Ok(Some(Ok(msg))) => Some(ReadFrame::Message(msg)),
        Ok(Some(Err(_))) | Ok(None) => Some(ReadFrame::Gone),
    }
}

/// One live connection as the read loop sees it.
struct Connection<'a> {
    server: &'a Arc<RpcServer>,
    auth: &'a AuthContext,
    outbound: &'a OutboundHandle,
    connection_id: u64,
    /// The principal this connection authenticated as; the owner of every op
    /// begun here and the only subject allowed to act on those ops.
    principal: Principal,
    metrics: WireMetrics,
}

impl Connection<'_> {
    /// Classify and dispatch one text frame. Returns `false` when the
    /// connection is wedged (the reply lane refused a response past the send
    /// budget) and the read loop must stop serving it (audit R1-JR-3).
    async fn handle_text(&self, text: &str) -> bool {
        let mode = self.server.config.wire_mode;
        let value: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(error) => {
                self.metrics.bump(Counter::InvalidFrame);
                let error =
                    FrameError::new(FrameReason::Parse, error.to_string()).to_jsonrpc_error();
                return self.reply(OutReply::Error(FrameId::Null, error)).await;
            }
        };
        if value.is_array() {
            let error = FrameError::new(
                FrameReason::BatchNotSupported,
                "batch input is not supported",
            )
            .to_jsonrpc_error();
            return self.reply(OutReply::Error(FrameId::Null, error)).await;
        }
        let parsed = match Frame::parse_value(value.clone(), mode) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.metrics.bump(Counter::InvalidFrame);
                let id = raw_frame_id(&value).unwrap_or(FrameId::Null);
                let error = error.to_jsonrpc_error();
                let id = self.error_reply_id(id, &error);
                return self.reply(OutReply::Error(id, error)).await;
            }
        };
        if parsed.legacy {
            self.metrics.bump(Counter::LegacyFrame);
        }
        if parsed.ambiguous {
            // A frame that pairs contradictory JSON-RPC members would be read
            // twice (once as a request, once as its own result): refuse it
            // instead of silently dropping a member.
            self.metrics.bump(Counter::AmbiguousFrame);
            let id = parsed.frame.id.clone().unwrap_or(FrameId::Null);
            let error = FrameError::new(
                FrameReason::InvalidShape,
                "legacy frame carries contradictory JSON-RPC members",
            )
            .to_jsonrpc_error();
            let id = self.error_reply_id(id, &error);
            return self.reply(OutReply::Error(id, error)).await;
        }
        match parsed.frame.kind {
            WireKind::Call => self.dispatch_call(parsed).await,
            WireKind::Reply => self.accept_reply(parsed.frame),
            WireKind::Event => self.accept_event(parsed).await,
            WireKind::Op => self.accept_op(parsed).await,
        }
    }

    async fn reply(&self, reply: OutReply) -> bool {
        self.outbound
            .send_reply(self.server.config.data_lane_send_timeout, reply)
            .await
    }

    /// Normalize the id of a frame-level error reply. `strict` must never
    /// emit a legacy frame, so an id that cannot appear on a kind reply (a
    /// legacy string / number) is replaced with the `null` the invalid-request
    /// rules allow; every other mode echoes the id so the caller can
    /// correlate.
    fn error_reply_id(&self, id: FrameId, error: &JsonRpcError) -> FrameId {
        if self.server.config.wire_mode != WireMode::Strict {
            return id;
        }
        if Frame::reply_error_with_id(id.clone(), error.clone())
            .validate()
            .is_ok()
        {
            id
        } else {
            FrameId::Null
        }
    }

    /// The ordinary request path: handshake interception, guard, handler,
    /// stall watchdog, and the op-accepting reply when the handler deferred.
    async fn dispatch_call(&self, parsed: ParsedFrame) -> bool {
        let frame = parsed.frame;
        let id = frame.id.clone().unwrap_or(FrameId::Null);
        let method = frame.method.clone().unwrap_or_default();
        let params = frame.params.unwrap_or(Value::Null);

        if method == NEGOTIATE_METHOD {
            return self.negotiate(id, params).await;
        }

        if let Some(guard) = &self.server.guard {
            if let Err(error) = guard(self.auth.clone(), &method, &params).await {
                return self.reply(OutReply::Error(id, error)).await;
            }
        }

        let Some(handler) = self.server.methods.get(&method).cloned() else {
            return self
                .reply(OutReply::Error(id, JsonRpcError::method_not_found(&method)))
                .await;
        };

        let acceptance = DeferralCell::default();
        let ctx = RpcRequestCtx {
            method: Arc::from(method.as_str()),
            params,
            auth: self.auth.clone(),
            outbound: self.outbound.clone(),
            deferred: self.server.deferred.clone(),
            acceptance: acceptance.clone(),
            ops: self.server.pending_ops(),
            principal: self.principal.clone(),
            connection_id: self.connection_id,
            hub: self.server.hub.clone(),
        };

        match tokio::time::timeout(self.server.config.dispatch_stall_limit, handler(ctx)).await {
            Ok(Ok(result)) => self.finish_acceptance(id, result, &acceptance).await,
            Ok(Err(error)) => {
                abandon_acceptance(self.server, &acceptance);
                self.reply(OutReply::Error(id, error)).await
            }
            Err(_) => {
                // The handler future is dropped by the timeout; the
                // cancelled result never reaches the wire.
                if let Some(created) = acceptance.take() {
                    tracing::warn!(
                        method = %method,
                        "dispatch stalled after deferring; the op handle is still delivered"
                    );
                    let reply = deferred_stalled_reply(self.server, id, created);
                    return self.reply(reply).await;
                }
                tracing::warn!(method = %method, "dispatch stalled; frame dropped");
                self.reply(stalled_reply(self.server, id)).await
            }
        }
    }

    async fn finish_acceptance(
        &self,
        id: FrameId,
        result: Value,
        acceptance: &DeferralCell,
    ) -> bool {
        if let Some(created) = acceptance.take() {
            let reply = op_acceptance_reply(self.server, id, created);
            return self.reply(reply).await;
        }
        self.reply(OutReply::Result(id, result)).await
    }

    /// `rpc.negotiate`: record the peer's feature set on this connection and
    /// answer with the server set and the configured dialect.
    async fn negotiate(&self, id: FrameId, params: Value) -> bool {
        let declared = match crate::wire::parse_negotiation(&params) {
            Ok(declared) => declared,
            Err(error) => return self.reply(OutReply::Error(id, error)).await,
        };
        self.outbound.caps().merge(declared);
        let result = crate::wire::negotiation_result(
            declared,
            self.server.config.wire_mode,
            self.server.server_features(),
        );
        self.reply(OutReply::Result(id, result)).await
    }

    /// Inbound `event` (kind) and legacy notification.
    fn ack_heartbeat(&self) -> bool {
        if self.outbound.emit_kind() {
            if let Ok(text) =
                serde_json::to_string(&Frame::event(close_codes::HEARTBEAT_ACK_METHOD, None))
            {
                self.outbound.control(Wire::Text(text));
            }
        } else if let Ok(text) = serde_json::to_string(&JsonRpcNotification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: close_codes::HEARTBEAT_ACK_METHOD.to_string(),
            params: None,
        }) {
            self.outbound.control(Wire::Text(text));
        }
        true
    }

    async fn accept_event(&self, parsed: ParsedFrame) -> bool {
        let frame = parsed.frame;
        let legacy = parsed.legacy;
        let method = frame.method.clone().unwrap_or_default();
        let params = frame.params.unwrap_or(Value::Null);

        // The keepalive is a control frame, not application traffic: it is
        // accepted in either dialect without the client-events feature, because
        // refusing a heartbeat is how a healthy connection reads as dead.
        if method == close_codes::HEARTBEAT_METHOD {
            if self.server.config.heartbeat {
                return self.ack_heartbeat();
            }
            // The service is disabled for this deployment; a heartbeat is then
            // as silent as any other dropped notification.
            tracing::debug!("heartbeat service disabled; dropping heartbeat");
            return true;
        }

        if !self.outbound.declares(Features::CLIENT_EVENTS) {
            self.metrics.bump(Counter::RejectedClientEvent);
            if legacy {
                // Pre-wire clients always had their non-heartbeat
                // notifications dropped; keep that shape instead of turning a
                // working old client into an error loop.
                tracing::debug!(
                    method = %method,
                    "dropping client notification (client-events not declared)"
                );
                return true;
            }
            let error = FrameError::new(
                FrameReason::DirectionViolation,
                "an event frame requires the client-events feature",
            )
            .to_jsonrpc_error();
            return self.reply(OutReply::Error(FrameId::Null, error)).await;
        }

        self.metrics.bump(Counter::ClientEvent);
        if let Some(hook) = &self.server.client_events {
            hook(ClientEvent {
                method: &method,
                params: &params,
                connection_id: self.connection_id,
                principal: &self.principal,
                outbound: self.outbound,
                // The hub is how a hook fans a client event out to the
                // subscribers of a topic; `None` when this instance does not
                // mount one.
                hub: self.server.hub.as_ref(),
            });
        }
        true
    }

    /// Inbound `op` frame (client input / answer).
    ///
    /// The wire parser already validated the frame *shape*; this is the
    /// authoritative state check. The op registry owns the channel: it decides
    /// ownership (principal + attached connection), phase direction, strict
    /// client `seq` ordering, that an `answer` names an outstanding `ask`, and
    /// the input budget. A frame that passes is queued to the worker; a
    /// violation is answered with the terminal `error` frame the channel will
    /// actually carry (real server `seq`, built through `Frame::validate`), and
    /// the op is settled as failed so `op.status` stays authoritative even if
    /// the push lane dropped that frame.
    ///
    /// An op frame has no correlating call id, so an op the sender may not act
    /// on is answered on the sender's own lane (`-32052` for unknown / wrong
    /// principal, `-32056` for a same-principal connection that is not
    /// attached) without touching the real channel. A frame for an op whose
    /// terminal frame already went out is dropped: a second terminal frame
    /// would itself be a wire violation.
    async fn accept_op(&self, parsed: ParsedFrame) -> bool {
        let frame = parsed.frame;
        let op_id = frame.op_id.clone().unwrap_or_default();
        let method = frame.method.clone().unwrap_or_default();
        let Some(phase) = frame.phase else {
            // parse_value requires a phase; unreachable, but never panic on a
            // malformed frame.
            return true;
        };
        let seq = frame.seq.unwrap_or(0);

        if !self.outbound.declares(Features::OP) {
            self.metrics.bump(Counter::RejectedOpFrame);
            let error = FrameError::new(
                FrameReason::DirectionViolation,
                "an op frame requires the op feature",
            )
            .to_jsonrpc_error();
            return self.reply(OutReply::Error(FrameId::Null, error)).await;
        }

        let input = self
            .server
            .pending_ops()
            .accept_client_frame(ClientOpFrame {
                op_id: &op_id,
                principal: &self.principal,
                connection_id: self.connection_id,
                method: &method,
                phase,
                seq,
                ask_ref: frame.r#ref,
                params: frame.params.clone(),
            });
        match input {
            Ok(()) => {
                self.metrics.bump(Counter::OpFrame);
                tracing::debug!(op_id = %op_id, %phase, seq, "client op frame delivered");
            }
            Err(error) => return self.refuse_op(&op_id, &method, error).await,
        }
        true
    }

    /// Answer one refused client op frame.
    ///
    /// Two policies, by whether the sender owns the channel: a violation by
    /// the attached owner ends the channel — it is settled as failed and the
    /// registry emits the authoritative terminal frame with its real seq. A
    /// frame from a connection that is not attached (unknown, expired or
    /// not-attached op) is a stranger's frame: it is answered with a plain
    /// -32600 reply on the sender's own lane and the real channel is left
    /// untouched — never an op frame, which would be a terminal frame on a
    /// channel the sender does not own.
    async fn refuse_op(&self, op_id: &str, _method: &str, error: OpFrameError) -> bool {
        self.metrics.bump(Counter::RejectedOpFrame);
        if error.is_silent() {
            tracing::debug!(op_id, "op frame dropped: the channel already ended");
            return true;
        }
        if !error.ends_the_channel() {
            // An op frame carries no id, so the refusal can only be a null-id
            // reply — and the wire allows a null id only on a parse /
            // invalid-request answer. The refusal is therefore shaped as
            // -32600 and carries the registry's own code and reason in
            // `data`, so the sender learns why without the frame falling
            // back to a legacy shape.
            let wire: JsonRpcError = error.into();
            let refusal = JsonRpcError::invalid_request().with_data(json!({
                "reason": "op_frame_refused",
                "code": wire.code,
                "detail": wire.data.as_ref().and_then(|data| data.get("detail")).cloned(),
                "registry_reason": wire.data.as_ref().and_then(|data| data.get("reason")).cloned(),
            }));
            return self.reply(OutReply::Error(FrameId::Null, refusal)).await;
        }
        if matches!(error, OpFrameError::PhaseViolation { .. }) {
            self.metrics.bump(Counter::PhaseViolation);
        }
        let op = DeferredOpRef::from_wire(op_id);
        let wire: JsonRpcError = error.clone().into();
        // The worker sees the client is gone before the channel closes.
        let _ = self.server.deferred.cancel(&op);
        match self.server.deferred.settle_external(&op, Err(wire)) {
            Ok(()) => true,
            Err(DeferredOpsError::Settled) => {
                tracing::debug!(op_id, "op channel already settled; refusal frame dropped");
                true
            }
            Err(_) => true,
        }
    }

    /// Inbound `reply` (and legacy response): complete the pairing of a
    /// server-initiated call, or warn and drop it.
    fn accept_reply(&self, frame: Frame) -> bool {
        // An op-acceptance reply is a legal answer to a reverse call: the
        // caller learns the op handle it can collect later, the same way a
        // request/response caller does.
        let op_acceptance = frame.op_id.as_ref().map(|op_id| {
            let mut result = json!({ "op_id": op_id });
            if let Some(expires_in) = frame.expires_in {
                result["expires_in"] = json!(expires_in);
            }
            if let Some(expires_at) = frame.expires_at {
                result["expires_at"] = json!(expires_at);
            }
            result
        });
        let outcome = match (frame.result, frame.error, op_acceptance) {
            (Some(result), None, _) => Ok(result),
            (None, Some(error), _) => Err(error),
            (None, None, Some(acceptance)) => Ok(acceptance),
            // parse_value refuses result and error together; unreachable
            // through the read loop, but never complete a pairing with an
            // answer that carries both.
            (Some(_), Some(_), _) | (None, None, None) => {
                self.metrics.bump(Counter::UnmatchedReply);
                tracing::warn!("client reply carries neither result nor error; ignored");
                return true;
            }
        };
        let matched = frame
            .id
            .as_ref()
            .and_then(frame_id_key)
            .is_some_and(|key| self.outbound.complete_reply(&key, outcome));
        if !matched {
            self.metrics.bump(Counter::UnmatchedReply);
            tracing::warn!(
                "client sent a reply frame that matches no pending server call; ignored"
            );
        }
        true
    }
}

/// The correlation key of a received frame id. Null ids cannot correlate.
fn frame_id_key(id: &FrameId) -> Option<String> {
    match id {
        FrameId::String(value) => Some(reply_key(value)),
        FrameId::Number(value) => Some(format!("n:{value}")),
        FrameId::Null => None,
    }
}

/// Best-effort id echo for a frame that failed validation: the wire parser
/// never returns the id alongside the error, but a caller that can prove it
/// sent a request wants its own id back.
fn raw_frame_id(value: &Value) -> Option<FrameId> {
    match value.get("id")? {
        Value::Null => Some(FrameId::Null),
        Value::String(id) => Some(FrameId::String(id.clone())),
        Value::Number(number) => number.as_i64().map(FrameId::Number),
        _ => None,
    }
}

/// Drain control (biased) before reply, and reply before push, then write
/// frames to the socket. Exits when the read loop signals completion, any
/// channel closes, or the socket rejects a write.
async fn run_writer<S>(
    mut sink: S,
    mut control_rx: mpsc::UnboundedReceiver<Wire>,
    mut reply_rx: mpsc::Receiver<Wire>,
    mut push_rx: mpsc::Receiver<Wire>,
    mut close_rx: oneshot::Receiver<()>,
) where
    S: futures::Sink<Message> + Unpin,
{
    loop {
        let wire = tokio::select! {
            biased;

            wire = control_rx.recv() => match wire {
                Some(w) => w,
                None => break,
            },
            wire = reply_rx.recv() => match wire {
                Some(w) => w,
                // All reply producers are gone; nothing left to write.
                None => break,
            },
            wire = push_rx.recv() => match wire {
                Some(w) => w,
                None => break,
            },
            _ = &mut close_rx => break,
        };

        match wire {
            Wire::Text(text) => {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            Wire::Close(code, reason) => {
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plana::jsonrpc::error_codes;
    use plana::jsonrpc::wire::FrameReason;

    fn handle_for(
        mode: WireMode,
        caps: ConnectionCaps,
    ) -> (
        OutboundHandle,
        mpsc::UnboundedReceiver<Wire>,
        mpsc::Receiver<Wire>,
        mpsc::Receiver<Wire>,
        WireMetrics,
    ) {
        let (control, control_rx) = mpsc::unbounded_channel();
        let (reply, reply_rx) = mpsc::channel(1);
        let (push, push_rx) = mpsc::channel(1);
        let metrics = WireMetrics::default();
        let handle = OutboundHandle::with_lanes(
            control,
            reply,
            PushLane::Server(push),
            caps,
            mode,
            metrics.clone(),
        );
        (handle, control_rx, reply_rx, push_rx, metrics)
    }

    /// A canonical UUIDv7, the only id shape a kind frame accepts.
    fn uuid() -> String {
        "01912345-6789-7abc-8def-0123456789ab".to_string()
    }

    /// Dropping a reverse-call reply abandons its pairing: the pending
    /// table forgets it, so a reply that arrives later is unmatched instead
    /// of being delivered to a channel nobody reads.
    #[tokio::test]
    async fn dropping_a_call_reply_abandons_its_pairing() {
        let caps = ConnectionCaps::default();
        caps.merge(Features::REVERSE_CALL);
        let (handle, _control, _reply, _push, metrics) = handle_for(WireMode::Strict, caps);
        let (call_id, reply) = handle.call("client.pong", None).expect("the call is sent");
        assert!(handle.declares(Features::REVERSE_CALL));
        drop(reply);
        assert!(
            !handle.complete_reply(&reply_key(&call_id), Ok(json!({"late": true}))),
            "a dropped pairing must not complete"
        );
        assert_eq!(metrics.snapshot().unmatched_replies, 0);
    }

    #[tokio::test]
    async fn a_full_push_lane_drops_and_never_blocks_the_reply_lane() {
        let (handle, _control, mut reply_rx, _push_rx, metrics) =
            handle_for(WireMode::Dual, ConnectionCaps::default());

        // Fill the push lane (nobody drains it here), then prove the
        // overflow path returns instead of waiting on the writer. The bound
        // is a generous semantic one ("it returned"), never a tight
        // wall-clock window: under a loaded gate a tight bound goes red
        // without saying anything about the behaviour (same family as the
        // closed-handle test below).
        assert!(handle.push_event("event.one", json!({})).is_ok());
        let reported = tokio::time::timeout(Duration::from_secs(5), async {
            let overflow = handle.push_event("event.two", json!({}));
            // The advisory notification form reports the drop only in the
            // counters: a slow client must not turn a handler's call into an
            // error.
            let notified = handle.notify("event.three", json!({})).await;
            (overflow, notified)
        })
        .await
        .expect("a full push lane must never block");
        assert!(reported.0.is_err(), "a full push lane must report the drop");
        assert!(reported.1.is_ok(), "the advisory form absorbs the drop");
        assert_eq!(metrics.snapshot().push_dropped, 2);
        assert_eq!(metrics.snapshot().push_frames, 1);

        // The reply lane is independent: a response queues immediately.
        let sent = tokio::time::timeout(
            Duration::from_millis(100),
            handle.send_reply(
                Duration::from_secs(1),
                OutReply::Result(FrameId::Number(7), json!({"ok": true})),
            ),
        )
        .await;
        assert!(
            matches!(sent, Ok(true)),
            "reply must not wait on the push lane"
        );
        let Some(Wire::Text(text)) = reply_rx.recv().await else {
            panic!("the reply frame must be queued");
        };
        assert!(text.contains("\"result\""));
        assert!(
            !text.contains("\"kind\""),
            "a peer that negotiated nothing gets the legacy shape: {text}"
        );
    }

    #[tokio::test]
    async fn writer_drains_control_then_reply_then_push() {
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (reply_tx, reply_rx) = mpsc::channel::<Wire>(4);
        let (push_tx, push_rx) = mpsc::channel::<Wire>(4);
        let (_close_tx, close_rx) = oneshot::channel();
        // Queue one frame per lane before the writer is first polled, so the
        // biased select sees all three ready and its priority is what the
        // assertions observe.
        push_tx.send(Wire::Text("push".into())).await.unwrap();
        reply_tx.send(Wire::Text("reply".into())).await.unwrap();
        control_tx.send(Wire::Text("control".into())).unwrap();

        let (sink_tx, mut sink_rx) = futures::channel::mpsc::unbounded::<Message>();
        let writer = tokio::spawn(run_writer(sink_tx, control_rx, reply_rx, push_rx, close_rx));

        for expected in ["control", "reply", "push"] {
            let message = sink_rx.next().await.expect("a frame");
            match message {
                Message::Text(text) => assert_eq!(text.as_str(), expected),
                other => panic!("expected a text frame, got {other:?}"),
            }
        }

        drop(control_tx);
        drop(reply_tx);
        drop(push_tx);
        writer.await.expect("writer exits cleanly");
    }

    #[test]
    fn reply_dialect_follows_the_mode_and_the_declared_kind() {
        let id = uuid();
        let result = OutReply::Result(FrameId::String(id.clone()), json!({"ok": true}));

        let kind = encode_reply(true, &result).expect("kind reply");
        let parsed: Value = serde_json::from_str(&kind).unwrap();
        assert_eq!(parsed["kind"], "reply");
        assert_eq!(parsed["id"], id);
        assert_eq!(parsed["result"]["ok"], true);

        let legacy = encode_reply(false, &result).expect("legacy reply");
        let parsed: Value = serde_json::from_str(&legacy).unwrap();
        assert!(parsed.get("kind").is_none());
        assert_eq!(parsed["result"]["ok"], true);

        // A legacy id cannot make a legal kind reply: the encoder falls back
        // instead of putting an invalid frame on the wire.
        let numeric = OutReply::Result(FrameId::Number(42), json!({}));
        let encoded = encode_reply(true, &numeric).expect("fallback reply");
        let parsed: Value = serde_json::from_str(&encoded).unwrap();
        assert!(parsed.get("kind").is_none());
        assert_eq!(parsed["id"], 42);
    }

    #[test]
    fn op_acceptance_encodes_both_dialects() {
        let id = uuid();
        let op_id = uuid();
        let reply = OutReply::OpAccept {
            id: FrameId::String(id.clone()),
            op_id: op_id.clone(),
            expires_in: 1800,
            expires_at_ms: Some(1_800_000_000_000),
        };
        let parsed: Value = serde_json::from_str(&encode_reply(true, &reply).unwrap()).unwrap();
        assert_eq!(parsed["kind"], "reply");
        assert_eq!(parsed["op_id"], op_id);
        assert_eq!(parsed["expires_in"], 1800);
        assert!(parsed.get("result").is_none());

        let parsed: Value = serde_json::from_str(&encode_reply(false, &reply).unwrap()).unwrap();
        assert!(parsed.get("kind").is_none());
        assert_eq!(parsed["result"]["op_id"], op_id);
        assert_eq!(parsed["result"]["expires_in"], 1800);
    }

    #[test]
    fn error_replies_keep_the_parse_code_and_reason_data() {
        let error = FrameError::new(FrameReason::Parse, "bad json").to_jsonrpc_error();
        let reply = OutReply::Error(FrameId::Null, error);
        let parsed: Value = serde_json::from_str(&encode_reply(true, &reply).unwrap()).unwrap();
        assert_eq!(parsed["kind"], "reply");
        assert_eq!(parsed["error"]["code"], error_codes::PARSE_ERROR);
        assert_eq!(parsed["id"], Value::Null);
    }

    #[tokio::test]
    async fn a_client_reply_completes_a_registered_call() {
        let caps = ConnectionCaps::default();
        caps.merge(Features::REVERSE_CALL);
        let (handle, _control, _reply, mut push, metrics) = handle_for(WireMode::Dual, caps);

        let (call_id, receiver) = handle
            .call("client.probe", Some(json!({"x": 1})))
            .expect("armed");
        let Some(Wire::Text(text)) = push.recv().await else {
            panic!("the call frame must be queued");
        };
        let frame: Value = serde_json::from_str(&text).expect("call frame");
        assert_eq!(frame["kind"], "call");
        assert_eq!(frame["id"], call_id);
        assert_eq!(frame["method"], "client.probe");
        let key = reply_key(&call_id);
        assert!(handle.complete_reply(&key, Ok(json!({"pong": true}))));
        assert_eq!(receiver.await.expect("reply"), Ok(json!({"pong": true})));

        // A second completion has nothing to deliver.
        assert!(!handle.complete_reply(&key, Ok(json!({}))));
        // An error reply is an outcome too.
        let (second_id, receiver) = handle.call("client.probe", None).expect("armed");
        let Some(Wire::Text(_)) = push.recv().await else {
            panic!("the second call frame must be queued");
        };
        let key = reply_key(&second_id);
        assert!(handle.complete_reply(&key, Err(JsonRpcError::internal_error("nope"))));
        assert!(receiver.await.expect("reply").is_err());
        assert_eq!(metrics.snapshot().push_frames, 2);
    }

    #[tokio::test]
    async fn a_call_requires_the_reverse_call_feature() {
        let (handle, _control, _reply, _push, _metrics) =
            handle_for(WireMode::Dual, ConnectionCaps::default());
        assert!(handle.call("client.probe", None).is_err());
    }

    #[tokio::test]
    async fn a_closed_handle_reports_drops_instead_of_hanging() {
        let handle = OutboundHandle::closed();
        // A closed handle reports the drop instead of waiting on a lane
        // nobody drains. The point is the absence of a hang, so the bound is
        // generous: a tight wall-clock limit turns scheduler jitter under a
        // loaded gate into a red test without saying anything about the
        // behaviour.
        let reported = tokio::time::timeout(Duration::from_secs(5), async {
            assert!(handle.try_notify("ops.settled", json!({})).is_err());
            assert!(handle.notify("ops.settled", json!({})).await.is_err());
        })
        .await;
        assert!(reported.is_ok(), "a closed handle must not hang");
        assert_eq!(handle.features(), Features::empty());
    }

    #[tokio::test]
    async fn kind_frames_are_emitted_only_to_peers_that_negotiated_them() {
        let caps = ConnectionCaps::default();
        let (dual, _control, _reply, _push, _metrics) = handle_for(WireMode::Dual, caps);
        assert!(!dual.emit_kind());
        let (strict, _control, _reply, _push, _metrics) =
            handle_for(WireMode::Strict, ConnectionCaps::default());
        assert!(strict.emit_kind());
        let (legacy, _control, _reply, _push, _metrics) =
            handle_for(WireMode::Legacy, ConnectionCaps::default());
        legacy.caps().merge(Features::KIND);
        assert!(!legacy.emit_kind(), "legacy mode never emits kind frames");
        let (dual_kind, _control, _reply, _push, _metrics) =
            handle_for(WireMode::Dual, ConnectionCaps::default());
        dual_kind.caps().merge(Features::KIND);
        assert!(dual_kind.emit_kind());
    }
}
