//! Persistent WebSocket JSON-RPC client with id correlation, call
//! timeouts, heartbeat keepalive, and exponential-backoff reconnect.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicU64;
// Only the `Endpoint::Unix` machinery touches paths; keeping the import
// unix-gated avoids an unused-import warning (an error under -D warnings)
// on targets where ipc:// dials compile out to the runtime Unusable arm.
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use plana::jsonrpc::deferred::{
    DeferredOpOutcome, DeferredOpRef, DeferredOpSettledParams, OpsResultParams, OPS_CANCEL_METHOD,
    OPS_RESULT_METHOD, OPS_SETTLED_METHOD,
};
use plana::jsonrpc::wire::{Frame, WireKind, WireMode};
use plana::jsonrpc::{
    error_codes, Id, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JSONRPC_VERSION,
};

use crate::close_codes::HEARTBEAT_METHOD;
use crate::dialect::{
    ClientFeatures, Dialect, NegotiateAnswer, Negotiated, EVENT_SUBSCRIBE_METHOD,
    EVENT_UNSUBSCRIBE_METHOD, NEGOTIATE_METHOD, PROTOCOL_VERSION,
};
use crate::events::{Event, EventSubscribed, EventSubscription, EventUnsubscribed};
use crate::op::{OpAccepted, OpSession};
use crate::{ConnectionState, DeferredOpError, RpcError};

/// Tuning knobs; defaults mirror the TS client (15s heartbeat, 30s call
/// timeout, 1.5x reconnect backoff capped at 30s).
#[derive(Debug, Clone)]
pub struct RpcClientConfig {
    /// Bound on a single dial attempt.
    pub connect_timeout: Duration,
    /// Bound on every [`RpcClient::call`], independent of transport state.
    pub call_timeout: Duration,
    /// Cadence of `Base.Heartbeat` notifications.
    pub heartbeat_interval: Duration,
    /// No inbound frame (ack or otherwise) within this window ⇒ the
    /// connection is declared dead and cycles. Only armed while the
    /// heartbeat service is enabled — see [`Self::heartbeat`].
    pub heartbeat_timeout: Duration,
    /// Serve the built-in heartbeat service. Disabling it also disarms the
    /// silence watchdog: with no heartbeat traffic being generated, inbound
    /// silence is not evidence of a dead connection, so a quiet connection
    /// is only ever cycled by transport-level failures (close frame, TCP
    /// error, EOF).
    pub heartbeat: bool,
    /// First reconnect delay; grows by `reconnect_factor` per failure.
    pub reconnect_initial: Duration,
    pub reconnect_factor: f64,
    pub reconnect_max: Duration,
    /// None ⇒ reconnect forever. Some(n) ⇒ after n consecutive failed
    /// attempts the client enters [`ConnectionState::Failed`] and calls
    /// fail fast until a new client is built.
    pub max_reconnect_attempts: Option<u32>,
    /// First delay between `ops.result` polls in [`RpcClient::await_op`]
    /// (default 500ms); grows by `op_poll_factor` up to `op_poll_max`.
    ///
    /// The cadence only bounds the **fallback** path: the helper wakes
    /// immediately on the advisory `ops.settled` notification, so polling is
    /// what happens when a notification was missed (connection cycled,
    /// op begun on another connection, HTTP transport).
    ///
    /// [`RpcClient::await_op`] normalizes these knobs before use: the delays
    /// are floored at 10ms **and capped at one hour** (a larger value is
    /// ignored, not honoured), the factor is clamped into `[1, 100]`, and the
    /// ceiling is raised to at least the initial delay — so a degenerate
    /// configuration can neither turn collection into a busy loop nor make the
    /// cadence arithmetic overflow.
    pub op_poll_initial: Duration,
    pub op_poll_factor: f64,
    pub op_poll_max: Duration,

    /// Wire capabilities this client declares in the `rpc.negotiate`
    /// handshake (defaults to `kind` + `op` + `client-events`).
    ///
    /// `event-fanout` is deliberately **not** in the default: declaring it
    /// changes what the server may push, and a client that does not subscribe
    /// should not ask for it. Enable it with
    /// [`RpcClientBuilder::event_fanout`] before calling
    /// [`RpcClient::subscribe`].
    pub features: ClientFeatures,

    /// Send `rpc.negotiate` on every (re)connect.
    ///
    /// Disabling it pins the connection to the legacy dialect: calls keep
    /// working (a dual server answers in the legacy shape), while the op
    /// channel and the event hub answer typed errors instead of being used.
    pub negotiate: bool,

    /// Bound on one handshake round trip.
    ///
    /// A server that does not answer in time, answers an error (`-32601`
    /// from a pre-wire release), or answers another protocol revision leaves
    /// the connection in the legacy dialect — the handshake never fails the
    /// connection itself.
    pub negotiate_timeout: Duration,

    /// Local frame buffer of one op channel or event topic.
    ///
    /// Both lanes are at-most-once end to end; an overflowing local buffer
    /// reports the drop (`OpError::Lagged` / `EventError::Lagged`) instead of
    /// blocking the connection's reader.
    pub session_capacity: usize,
}

impl Default for RpcClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            call_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(15),
            heartbeat_timeout: Duration::from_secs(10),
            heartbeat: true,
            reconnect_initial: Duration::from_millis(500),
            reconnect_factor: 1.5,
            reconnect_max: Duration::from_secs(30),
            max_reconnect_attempts: None,
            op_poll_initial: Duration::from_millis(500),
            op_poll_factor: 1.5,
            op_poll_max: Duration::from_secs(5),
            features: ClientFeatures::default_declared(),
            negotiate: true,
            negotiate_timeout: Duration::from_secs(5),
            session_capacity: 256,
        }
    }
}

/// What one call answered with, before it is folded into a JSON value.
enum ResponseBody {
    /// A plain result.
    Result(serde_json::Value),
    /// The call was accepted as a long task, in either dialect.
    Accepted(OpAccepted),
}

impl ResponseBody {
    /// The normalized value the caller sees: a result verbatim, an acceptance
    /// as `{op_id, expires_in, expires_at?}` — the shape a pre-wire server
    /// already answered, whichever dialect produced it.
    fn into_value(self) -> serde_json::Value {
        match self {
            Self::Result(value) => value,
            Self::Accepted(accepted) => accepted.to_value(),
        }
    }
}

type PendingResult = Result<ResponseBody, PendingFail>;

#[derive(Debug)]
enum PendingFail {
    Closed,
    Rpc(JsonRpcError),
}

/// One in-flight call, remembered with the method it named.
struct PendingEntry {
    /// The method is kept so an acceptance can be recorded with it: every op
    /// frame the client sends later must echo the accepted method.
    method: String,
    tx: oneshot::Sender<PendingResult>,
}

enum Cmd {
    /// Admission-checked frame send: the supervisor serializes the frame in
    /// the dialect this connection negotiated, and answers before the frame is
    /// considered accepted (Ok) or refused (Err).
    SendFrame {
        frame: Outbound,
        ack: oneshot::Sender<Result<(), RpcError>>,
    },
    ForceReconnect,
}

/// One outbound frame, before the dialect is applied.
///
/// The supervisor owns the dialect: it is the only place that knows which
/// handshake the *current* connection completed, so a caller builds the frame
/// semantically and the supervisor renders it. That is also what keeps a
/// reconnect to a different server from reusing the previous connection's
/// frame shape.
#[derive(Debug)]
enum Outbound {
    /// A request/response call.
    Call {
        /// The correlating UUID id.
        id: String,
        method: String,
        params: Option<serde_json::Value>,
    },
    /// A one-way client event (the wire-v1 spelling of a notification).
    Event {
        method: String,
        params: Option<serde_json::Value>,
    },
    /// One op-channel frame (`input` / `answer`).
    Op(Box<Frame>),
}

impl Outbound {
    /// Render the frame in `dialect`.
    ///
    /// A frame the dialect cannot carry is refused to the caller rather than
    /// silently dropped: op frames exist only in the kind dialect, so a legacy
    /// connection answers [`RpcError::Unsupported`].
    fn encode(&self, dialect: Dialect) -> Result<String, RpcError> {
        let encoded = match (self, dialect) {
            (Self::Call { id, method, params }, Dialect::Kind) => {
                serde_json::to_string(&Frame::call(id.clone(), method.clone(), params.clone()))
            }
            (Self::Call { id, method, params }, Dialect::Legacy) => {
                serde_json::to_string(&JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_string(),
                    id: Some(Id::String(id.clone())),
                    method: method.clone(),
                    params: params.clone(),
                })
            }
            (Self::Event { method, params }, Dialect::Kind) => {
                serde_json::to_string(&Frame::event(method.clone(), params.clone()))
            }
            (Self::Event { method, params }, Dialect::Legacy) => {
                serde_json::to_string(&JsonRpcNotification {
                    jsonrpc: JSONRPC_VERSION.to_string(),
                    method: method.clone(),
                    params: params.clone(),
                })
            }
            (Self::Op(_), Dialect::Legacy) => {
                return Err(RpcError::Unsupported {
                    method: "op".to_string(),
                    detail: "the connection negotiated the legacy dialect; op frames require the `op` feature"
                        .to_string(),
                })
            }
            (Self::Op(frame), Dialect::Kind) => serde_json::to_string(frame),
        };
        encoded.map_err(|error| RpcError::Transport(error.to_string()))
    }
}

/// Op handles this client accepted, oldest first.
///
/// Bounded on purpose: a long-lived client accepts an unbounded number of ops,
/// and the handle → method pairing is only needed until the session for that
/// handle is built.
/// How many ops keep a client sequence counter.
const KNOWN_OP_SEQ_CAP: usize = 256;

/// How many handles may remember frames for a session that does not exist yet.
const EARLY_OP_OPS: usize = 64;
/// How many frames per handle are kept for such a session.
const EARLY_OP_FRAMES: usize = 16;

/// One op's inbound fan-out.
///
/// The client sequence counter is deliberately *not* here: this entry is
/// pruned once nobody listens, and the counter must outlive its sessions (see
/// [`Self::op_client_seq`]).
#[derive(Clone)]
struct OpChannel {
    frames: broadcast::Sender<Frame>,
}

#[derive(Default)]
struct KnownOps {
    order: VecDeque<String>,
    entries: HashMap<String, OpAccepted>,
}

impl KnownOps {
    const CAP: usize = 256;

    fn insert(&mut self, accepted: OpAccepted) {
        let op_id = accepted.op_id.as_str().to_string();
        if self.entries.insert(op_id.clone(), accepted).is_none() {
            self.order.push_back(op_id);
        }
        while self.order.len() > Self::CAP {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }

    fn method(&self, op_id: &str) -> Option<String> {
        self.entries
            .get(op_id)
            .map(|accepted| accepted.method.clone())
    }
}

struct Inner {
    config: RpcClientConfig,
    cmd_tx: mpsc::Sender<Cmd>,
    state: watch::Sender<ConnectionState>,
    notifications: broadcast::Sender<serde_json::Value>,
    pending: StdMutex<HashMap<Id, PendingEntry>>,
    /// What the current connection settled on; `None` while disconnected.
    negotiated: StdMutex<Option<Negotiated>>,
    /// Op handles accepted on this client, for [`RpcClient::op`].
    accepted: StdMutex<KnownOps>,
    /// Live op channels, by handle (inbound fan-out only).
    ///
    /// The counter lives here, not on `OpSession`, because the sequence the
    /// server enforces is per op: two sessions built for the same handle
    /// (one task streaming `next`, another sending input) must continue one
    /// sequence, or the second frame replays a seq and the server settles the
    /// live op as failed.
    ops: StdMutex<HashMap<String, OpChannel>>,
    /// Live topic subscriptions, by topic.
    topics: StdMutex<HashMap<String, broadcast::Sender<Event>>>,
    /// Op frames that arrived before a session existed for their handle.
    ///
    /// A fast op can push `progress` and its terminal frame before the caller
    /// has parsed the acceptance and built a session; dropping those frames
    /// strands `next()` on a channel that will never speak again. They are
    /// replayed into the channel the moment a session subscribes.
    early_op_frames: StdMutex<HashMap<String, VecDeque<Frame>>>,
    /// Client sequence counters, by op, kept apart from the frame channel.
    ///
    /// The channel entry is pruned when nobody listens; the sequence must not
    /// be: dropping every session and rebuilding one (the documented
    /// `op_with_method` path for a restored handle) would otherwise restart at
    /// seq 1, and the server settles a live op as failed on a replayed seq.
    op_client_seqs: StdMutex<HashMap<String, Arc<AtomicU64>>>,
    /// Insertion order for [`Self::op_client_seqs`], so the table is bounded.
    op_client_seq_order: StdMutex<VecDeque<String>>,
    /// The last op frame the server refused on this connection's sender lane.
    last_refusal: StdMutex<Option<JsonRpcError>>,
}

impl Inner {
    fn new(
        config: RpcClientConfig,
        cmd_tx: mpsc::Sender<Cmd>,
        state: watch::Sender<ConnectionState>,
        notifications: broadcast::Sender<serde_json::Value>,
    ) -> Self {
        Self {
            config,
            cmd_tx,
            state,
            notifications,
            pending: StdMutex::new(HashMap::new()),
            negotiated: StdMutex::new(None),
            accepted: StdMutex::new(KnownOps::default()),
            ops: StdMutex::new(HashMap::new()),
            topics: StdMutex::new(HashMap::new()),
            early_op_frames: StdMutex::new(HashMap::new()),
            op_client_seqs: StdMutex::new(HashMap::new()),
            op_client_seq_order: StdMutex::new(VecDeque::new()),
            last_refusal: StdMutex::new(None),
        }
    }

    fn remember_op(&self, accepted: OpAccepted) {
        self.accepted.lock().unwrap().insert(accepted);
    }

    fn known_method(&self, op_id: &str) -> Option<String> {
        self.accepted.lock().unwrap().method(op_id)
    }

    fn set_negotiated(&self, negotiated: Option<Negotiated>) {
        *self.negotiated.lock().unwrap() = negotiated;
    }

    /// The frame channel of one op, creating it on first use.
    ///
    /// Channels with no live receiver are pruned first: an op that settled
    /// long ago must not pin a buffer forever.
    fn op_channel(&self, op_id: &str) -> broadcast::Receiver<Frame> {
        let capacity = self.config.session_capacity.max(1);
        let mut ops = self.ops.lock().unwrap();
        ops.retain(|_, channel| channel.frames.receiver_count() > 0);
        let channel = ops.entry(op_id.to_string()).or_insert_with(|| OpChannel {
            frames: broadcast::channel(capacity).0,
        });
        // Subscribe first, then replay: a broadcast sender drops what nobody
        // is listening for, and the whole point of the buffer is that this
        // session hears frames that arrived before it existed.
        let receiver = channel.frames.subscribe();
        if let Some(early) = self.early_op_frames.lock().unwrap().remove(op_id) {
            for frame in early {
                let _ = channel.frames.send(frame);
            }
        }
        receiver
    }

    /// The next client-originated seq for `op_id`, shared by every session
    /// built for that op.
    fn op_client_seq(&self, op_id: &str) -> Arc<AtomicU64> {
        let mut seqs = self.op_client_seqs.lock().unwrap();
        if let Some(existing) = seqs.get(op_id) {
            return existing.clone();
        }
        let fresh = Arc::new(AtomicU64::new(0));
        seqs.insert(op_id.to_string(), fresh.clone());
        let mut order = self.op_client_seq_order.lock().unwrap();
        order.push_back(op_id.to_string());
        while order.len() > KNOWN_OP_SEQ_CAP {
            if let Some(oldest) = order.pop_front() {
                seqs.remove(&oldest);
            }
        }
        fresh
    }
}

/// Builder for [`RpcClient`].
pub struct RpcClientBuilder {
    url: String,
    config: RpcClientConfig,
    #[cfg(feature = "tls")]
    danger_accept_invalid_certs: bool,
}

impl RpcClientBuilder {
    /// Endpoint URL: `ws://127.0.0.1:8092/api/ws`, `wss://…` (under the
    /// `tls` feature), or `ipc:///path/to/socket` for a Unix domain socket
    /// — everything after `ipc://` is the socket file path. Credentials may
    /// ride the fleet-canonical `?token=` query parameter on `ws://` and
    /// `wss://` URLs.
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// Install the ring CryptoProvider as the process-wide rustls default
    /// (`tls` feature). Idempotent; call once before the first `wss://`
    /// connection — rustls refuses to build a ClientConfig without a
    /// provider.
    #[cfg(feature = "tls")]
    pub fn install_ring_tls_provider() {
        // Deprecated since rustls 0.23.48 (no post-quantum). Kept deliberately:
        // the workspace enables only the `ring` feature, and `aws-lc-rs` needs a
        // C/CMake toolchain the sandbox image lacks. The ring provider's own
        // items are private, so it cannot be built explicitly. Scoped allow.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    }

    /// Test hook (`tls` feature): accept server certificates that do not
    /// chain to a trusted root — self-signed certificates above all.
    ///
    /// Defaults to `false`: `wss://` connections are verified against the
    /// webpki root store, and an untrusted certificate fails the dial (the
    /// supervisor treats it like any other transport failure). Only enable
    /// this in tests that stand up their own throwaway certificate; doing
    /// so in production strips the confidentiality and authenticity
    /// guarantees TLS exists to provide.
    #[cfg(feature = "tls")]
    pub fn danger_accept_invalid_certs(mut self, accept: bool) -> Self {
        self.danger_accept_invalid_certs = accept;
        self
    }

    pub fn config(mut self, config: RpcClientConfig) -> Self {
        self.config = config;
        self
    }

    /// Declare the wire capabilities this client speaks.
    ///
    /// Defaults to [`ClientFeatures::default_declared`] (`kind` + `op` +
    /// `client-events`). Use it to opt into `event-fanout`, or to pin the
    /// connection to the legacy dialect by declaring nothing.
    pub fn features(mut self, features: ClientFeatures) -> Self {
        self.config.features = features;
        self
    }

    /// Declare the `event-fanout` capability (shorthand for the one feature a
    /// caller usually opts into). Required before [`RpcClient::subscribe`]
    /// can succeed.
    pub fn event_fanout(mut self, declared: bool) -> Self {
        if declared {
            self.config.features = self.config.features.union(ClientFeatures::EVENT_FANOUT);
        }
        self
    }

    /// Spawn the supervisor task and return the client handle. Requires a
    /// running tokio runtime. Dropping every handle shuts the connection
    /// down.
    pub fn build(self) -> RpcClient {
        assert!(!self.url.is_empty(), "rpc client url must be set");

        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(64);
        let (state_tx, _state_rx) = watch::channel(ConnectionState::Connecting);
        let (notify_tx, _notify_rx) = broadcast::channel::<serde_json::Value>(64);

        let inner = Arc::new(Inner::new(self.config, cmd_tx.clone(), state_tx, notify_tx));

        let plan = DialPlan {
            endpoint: Endpoint::parse(&self.url),
            #[cfg(feature = "tls")]
            danger_accept_invalid_certs: self.danger_accept_invalid_certs,
        };
        let supervisor = supervise(plan, inner.clone(), cmd_rx);
        tokio::spawn(supervisor);

        RpcClient { inner }
    }
}

/// A persistent-profile JSON-RPC client. Clone cheaply; the connection
/// lives until every clone (and thus the supervisor) is dropped.
#[derive(Clone)]
pub struct RpcClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcClient")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl RpcClient {
    pub fn builder() -> RpcClientBuilder {
        RpcClientBuilder {
            url: String::new(),
            config: RpcClientConfig::default(),
            #[cfg(feature = "tls")]
            danger_accept_invalid_certs: false,
        }
    }

    /// Current connection state snapshot.
    pub fn state(&self) -> ConnectionState {
        *self.inner.state.borrow()
    }

    /// Subscribe to connection-state transitions.
    pub fn subscribe_state(&self) -> watch::Receiver<ConnectionState> {
        self.inner.state.subscribe()
    }

    /// Subscribe to the connection's whole event lane, in the legacy
    /// notification shape (the full JSON-RPC object as a
    /// [`serde_json::Value`]).
    ///
    /// Every pushed event — a topic fan-out, an `ops.settled` announcement, a
    /// service notification — reaches this lane whichever dialect carried it,
    /// so a subscriber written before wire v1 keeps working. Heartbeat acks are
    /// consumed internally and not forwarded. Use [`Self::subscribe`] when the
    /// topic is known: it routes per topic and drops other traffic.
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<serde_json::Value> {
        self.inner.notifications.subscribe()
    }

    /// Issue a request/response call. Fails with [`RpcError::Timeout`] if
    /// no answer arrives within `call_timeout`, and with
    /// [`RpcError::Closed`] if no connection admits the frame.
    ///
    /// The frame shape follows the connection: a kind `call` with a UUID id on
    /// a kind connection, a bare JSON-RPC request on a legacy one. The answer
    /// is read in either dialect, so one call site works against both.
    ///
    /// A call whose handler deferred answers the **normalized acceptance**
    /// object — `{op_id, expires_in, expires_at?}` — whichever dialect carried
    /// it, so [`OpAccepted::parse`] extracts the handle from either shape:
    ///
    /// ```no_run
    /// # use serde_json::json;
    /// # use plana_rpc_client::{OpAccepted, RpcClient};
    /// # async fn example(client: &RpcClient) -> Result<(), plana_rpc_client::RpcError> {
    /// let answer = client.call("payment.submit", json!({})).await?;
    /// if let Some(accepted) = OpAccepted::parse(&answer, "payment.submit") {
    ///     let session = client.op(accepted.op_id.as_str());
    ///     let outcome = session.await_done(std::time::Duration::from_secs(60)).await;
    ///     let _ = outcome;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        self.call_with_id(new_call_id(), method, params).await
    }

    /// Push a one-way `event` frame to the server (`client-events`).
    ///
    /// The frame is an `event` on a kind connection and a notification on a
    /// legacy one. The server only dispatches it when this client declared
    /// `client-events` — which is in the default set, because this client has
    /// always sent them.
    pub async fn send_event(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), RpcError> {
        // The server drops an event from a peer that never declared the
        // capability (silently on a legacy connection, with a -32600 refusal on
        // a kind one). Saying so here keeps the caller from reporting success
        // for a frame nobody will read.
        if let Some(negotiated) = self.negotiated() {
            if !negotiated.client.contains(ClientFeatures::CLIENT_EVENTS) {
                return Err(RpcError::Unsupported {
                    method: method.to_string(),
                    detail: "the connection did not declare the `client-events` capability"
                        .to_string(),
                });
            }
        }
        self.admit(Outbound::Event {
            method: method.to_string(),
            params: Some(params),
        })
        .await
    }

    /// Pre-wire name of [`Self::send_event`], kept so existing callers do not
    /// have to move.
    pub async fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), RpcError> {
        self.send_event(method, params).await
    }

    /// What the current connection settled on, or `None` while it is down.
    ///
    /// `Some` with no server features is a legacy connection: the handshake did
    /// not complete (a pre-wire server, a disabled handshake, or a protocol
    /// revision this client does not speak).
    pub fn negotiated(&self) -> Option<Negotiated> {
        self.inner.negotiated.lock().unwrap().clone()
    }

    /// The dialect the current connection speaks.
    ///
    /// A connection that is down — or has not finished its handshake — answers
    /// [`Dialect::Legacy`], the safe assumption: every server understands a
    /// legacy frame, no pre-wire server understands a kind one.
    pub fn dialect(&self) -> Dialect {
        self.negotiated().map_or(Dialect::Legacy, |n| n.dialect())
    }

    /// The last op frame the server refused on this connection's sender lane.
    ///
    /// An op frame carries no id, so a refusal that does not end the channel —
    /// an `input` from a connection that is not attached to the op — cannot be
    /// correlated with its call. [`OpSession::status`] stays authoritative;
    /// this is the diagnostic breadcrumb.
    pub fn last_refusal(&self) -> Option<JsonRpcError> {
        self.inner.last_refusal.lock().unwrap().clone()
    }

    /// A session on an accepted op, using the method this client recorded when
    /// the call was accepted.
    ///
    /// `op_id` comes from either acceptance shape: the kind reply carries it
    /// as a frame member, the legacy response as `result.op_id`, and
    /// [`RpcClient::call`] normalizes both. Use [`Self::op_with_method`] when
    /// this client did not accept the op itself (a handle restored from
    /// persisted state): the server refuses an op frame whose `method` differs
    /// from the accepted one.
    pub fn op(&self, op_id: impl Into<String>) -> OpSession {
        let op_id = op_id.into();
        let method = self.inner.known_method(&op_id);
        self.op_session(op_id, method)
    }

    /// A session on an op accepted elsewhere, with the method stated
    /// explicitly.
    pub fn op_with_method(&self, op_id: impl Into<String>, method: impl Into<String>) -> OpSession {
        let op_id = op_id.into();
        self.op_session(op_id, Some(method.into()))
    }

    fn op_session(&self, op_id: String, method: Option<String>) -> OpSession {
        let frames = self.inner.op_channel(&op_id);
        let client_seq = self.inner.op_client_seq(&op_id);
        OpSession::new(
            self.clone(),
            DeferredOpRef::from_wire(op_id),
            method,
            frames,
            client_seq,
        )
    }

    /// Join a broadcast topic (`event.subscribe`).
    ///
    /// The peer must have declared `event-fanout` (see
    /// [`RpcClientBuilder::event_fanout`]) and the server must mount the hub;
    /// either refusal surfaces as a [`RpcError::Rpc`] with
    /// `data.reason = "feature_required"` and a `data.detail` naming the
    /// missing half (`client_not_declared` / `server_disabled`), or
    /// `transport_unsupported` on the HTTP fallback.
    ///
    /// The subscription receives this topic's fan-out frames until it is
    /// dropped **and** unsubscribed: dropping it only drops the local receiver.
    pub async fn subscribe(&self, topic: &str) -> Result<EventSubscription, RpcError> {
        let answer: EventSubscribed = serde_json::from_value(
            self.call(
                EVENT_SUBSCRIBE_METHOD,
                serde_json::json!({ "topic": topic }),
            )
            .await?,
        )
        .map_err(|error| {
            RpcError::Protocol(format!(
                "event.subscribe answered an unreadable result: {error}"
            ))
        })?;
        let capacity = self.inner.config.session_capacity.max(1);
        let receiver = {
            let mut topics = self.inner.topics.lock().unwrap();
            topics
                .entry(answer.topic.clone())
                .or_insert_with(|| broadcast::channel(capacity).0)
                .subscribe()
        };
        Ok(EventSubscription::new(
            self.clone(),
            answer.topic,
            answer.subscriptions,
            receiver,
        ))
    }

    /// Leave a broadcast topic (`event.unsubscribe`).
    ///
    /// Idempotent on the server: a repeat answers `removed: false` instead of
    /// failing. The local receiver is dropped here too, so a later event for
    /// the topic is no longer buffered.
    pub async fn unsubscribe(&self, topic: &str) -> Result<EventUnsubscribed, RpcError> {
        let answer: EventUnsubscribed = serde_json::from_value(
            self.call(
                EVENT_UNSUBSCRIBE_METHOD,
                serde_json::json!({ "topic": topic }),
            )
            .await?,
        )
        .map_err(|error| {
            RpcError::Protocol(format!(
                "event.unsubscribe answered an unreadable result: {error}"
            ))
        })?;
        self.inner.topics.lock().unwrap().remove(topic);
        Ok(answer)
    }

    /// Replay every locally tracked subscription on the current connection.
    ///
    /// The hub keys subscriptions by `(connection, principal)`, so a reconnect
    /// starts with **none** — nothing is inherited. The client does not replay
    /// them by itself (a supervisor may want to restore state or re-authenticate
    /// first), and the local receivers survive the reconnect, so an
    /// [`EventSubscription`] keeps working once its topic is replayed. Answers
    /// how many topics were re-established; the first failure aborts, leaving
    /// the remaining topics tracked for a later retry.
    pub async fn resubscribe(&self) -> Result<usize, RpcError> {
        let topics: Vec<String> = self.inner.topics.lock().unwrap().keys().cloned().collect();
        let mut restored = 0;
        for topic in topics {
            self.call(
                EVENT_SUBSCRIBE_METHOD,
                serde_json::json!({ "topic": topic }),
            )
            .await?;
            restored += 1;
        }
        Ok(restored)
    }

    /// Enqueue one op frame (the transport behind [`OpSession`]).
    pub(crate) async fn send_op_frame(&self, frame: Frame) -> Result<(), RpcError> {
        self.admit(Outbound::Op(Box::new(frame))).await
    }

    /// The configuration this client was built with (read-only).
    pub(crate) fn config(&self) -> &RpcClientConfig {
        &self.inner.config
    }

    /// Drop the current connection and dial again immediately (next call
    /// observes the reconnect cycle).
    pub fn force_reconnect(&self) {
        let _ = self.inner.cmd_tx.try_send(Cmd::ForceReconnect);
    }

    /// Await the outcome of a deferred operation (`op_id` from a
    /// deferred-capable handler's immediate answer).
    ///
    /// Collection is notification-first with a polling fallback: the helper
    /// subscribes to `ops.settled` and wakes as soon as the server announces
    /// this id, and otherwise polls `ops.result` on the configured cadence
    /// (never a busy loop). Every poll is the **authoritative** read — the
    /// notification only says an operation settled, never what it produced.
    ///
    /// - `deadline` bounds the whole wait; exceeding it answers
    ///   [`DeferredOpError::Deadline`]. A poll that would overrun the
    ///   deadline is cut short (its late response, if any, is discarded by
    ///   the client), so the caller is never kept waiting past it.
    /// - Transport failures (a reconnect cycling the connection, a dropped
    ///   call) are retried until the deadline: a client that reconnects
    ///   inside the op's validity window still collects the outcome, which is
    ///   the whole point of a deferred operation.
    /// - `-32052`/`-32053` (unknown / expired id) are terminal and answer
    ///   [`DeferredOpError::Unknown`] / [`DeferredOpError::Expired`].
    /// - A pending operation is never returned: the call resolves only with
    ///   an outcome that has settled (or fails). A **settled failure is a
    ///   value, not an error**: `Ok(outcome)` with
    ///   [`DeferredOpStatus::Failed`] carries the worker's error, while `Err`
    ///   means collection itself failed.
    /// - `Duration::ZERO` answers [`DeferredOpError::Deadline`] without
    ///   issuing a read; an absurdly large deadline is clamped instead of
    ///   panicking. A client that has exhausted its reconnect budget
    ///   ([`ConnectionState::Failed`]) fails immediately instead of polling
    ///   until the deadline.
    pub async fn await_op(
        &self,
        op_id: &DeferredOpRef,
        deadline: Duration,
    ) -> Result<DeferredOpOutcome, DeferredOpError> {
        // `checked_add`, not `+`: `Duration::MAX` (the idiomatic "no timeout")
        // or any deadline past the platform instant bound must not panic the
        // caller's task.
        let cadence = PollCadence::from_config(&self.inner.config);
        let end = tokio::time::Instant::now()
            .checked_add(deadline)
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(86_400));
        let mut notifications = self.subscribe_notifications();
        let mut delay = cadence.initial;

        loop {
            let remaining = end.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(DeferredOpError::Deadline(deadline));
            }

            match tokio::time::timeout(remaining, self.collect_op(op_id)).await {
                // The deadline elapsed while the call was in flight.
                Err(_) => return Err(DeferredOpError::Deadline(deadline)),
                Ok(Ok(outcome)) if outcome.is_settled() => return Ok(outcome),
                // Still pending: wait out the poll cadence (or wake on the
                // advisory notification for this id).
                Ok(Ok(_pending)) => {}
                Ok(Err(err)) => match err {
                    DeferredOpError::Unknown | DeferredOpError::Expired => return Err(err),
                    // A client that has given up reconnecting will not answer
                    // this id, so waiting out a 30-minute deadline only delays
                    // the news.
                    DeferredOpError::Rpc(RpcError::Closed)
                        if self.state() == ConnectionState::Failed =>
                    {
                        return Err(err);
                    }
                    // Transport trouble: keep trying until the deadline, the
                    // op itself is still alive on the server.
                    DeferredOpError::Rpc(RpcError::Closed)
                    | DeferredOpError::Rpc(RpcError::Timeout(_))
                    | DeferredOpError::Rpc(RpcError::Transport(_)) => {}
                    // The server answered a real error (guard denial, method
                    // gone, …) or answered a shape this client cannot read
                    // (version skew, an overridden `ops.result`): retrying the
                    // same call cannot help.
                    other => return Err(other),
                },
            }

            let remaining = end.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(DeferredOpError::Deadline(deadline));
            }
            let wait = delay.min(remaining);
            let _ = tokio::time::timeout(wait, async {
                loop {
                    match notifications.recv().await {
                        Ok(value) if announces_settlement(&value, op_id) => break,
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            // Every sender is gone (the client itself is being
                            // torn down). Sleep out the cadence instead of
                            // spinning on an instantly-closed channel: the
                            // "no busy loop" promise must not rest on the
                            // sender's ownership.
                            tokio::time::sleep(wait).await;
                            break;
                        }
                    }
                }
            })
            .await;

            delay = cadence.grow(delay);
        }
    }

    /// One authoritative `ops.result` read.
    async fn collect_op(
        &self,
        op_id: &DeferredOpRef,
    ) -> Result<DeferredOpOutcome, DeferredOpError> {
        let params = serde_json::to_value(OpsResultParams {
            op_id: op_id.clone(),
        })
        .map_err(|e| DeferredOpError::Rpc(RpcError::Transport(e.to_string())))?;

        match self.call(OPS_RESULT_METHOD, params).await {
            // A payload this client cannot read is permanent: version skew, or
            // a service that overrode `ops.result`. Retrying would burn the
            // caller's whole deadline and then report the wrong reason.
            Ok(value) => serde_json::from_value(value).map_err(|e| {
                DeferredOpError::Protocol(format!("ops.result answered an unreadable outcome: {e}"))
            }),
            Err(RpcError::Rpc { code, .. }) if code == error_codes::OPS_UNKNOWN => {
                Err(DeferredOpError::Unknown)
            }
            Err(RpcError::Rpc { code, .. }) if code == error_codes::OPS_EXPIRED => {
                Err(DeferredOpError::Expired)
            }
            Err(err) => Err(DeferredOpError::Rpc(err)),
        }
    }

    async fn call_with_id(
        &self,
        id: String,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        let (tx, rx) = oneshot::channel::<PendingResult>();
        self.inner.pending.lock().unwrap().insert(
            Id::String(id.clone()),
            PendingEntry {
                method: method.to_string(),
                tx,
            },
        );
        // Every exit path — including a dropped future — releases the slot.
        let _guard = PendingGuard {
            inner: &self.inner,
            id: Id::String(id.clone()),
        };

        self.admit(Outbound::Call {
            id,
            method: method.to_string(),
            params: Some(params),
        })
        .await?;

        let timeout = self.inner.config.call_timeout;
        match tokio::time::timeout(timeout, rx).await {
            Err(_) => Err(RpcError::Timeout(timeout)),
            Ok(Ok(Ok(body))) => Ok(body.into_value()),
            Ok(Ok(Err(PendingFail::Closed))) => Err(RpcError::Closed),
            Ok(Ok(Err(PendingFail::Rpc(error)))) => Err(error.into()),
            // The supervisor dropped the completer without answering
            // (teardown raced us); treat as a dead connection.
            Ok(Err(_cancelled)) => Err(RpcError::Closed),
        }
    }

    async fn admit(&self, frame: Outbound) -> Result<(), RpcError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(Cmd::SendFrame { frame, ack: ack_tx })
            .await
            .map_err(|_| RpcError::Closed)?;
        match ack_rx.await {
            Ok(result) => result,
            Err(_) => Err(RpcError::Closed),
        }
    }
}

enum Outcome {
    /// The connection was lost or declared dead; cycle with backoff.
    Lost,
    /// The client asked for an immediate redial.
    Forced,
    /// Every client handle was dropped; shut down.
    Shutdown,
}

/// Where a client dials, parsed once from the builder URL.
///
/// - `ws://…` / `wss://…` — TCP, the latter requiring the `tls` feature;
/// - `ipc:///path/to/socket` — Unix domain socket: everything after
///   `ipc://` is the socket file path.
enum Endpoint {
    Tcp(String),
    #[cfg(unix)]
    Unix(PathBuf),
    /// The URL matched no supported scheme (or this build lacks the
    /// feature for it). Dialing fails with the carried reason, and the
    /// supervisor keeps its normal backoff semantics — identical to an
    /// unreachable TCP endpoint, which is what an unparseable URL already
    /// was.
    Unusable(String),
}

impl Endpoint {
    fn parse(url: &str) -> Self {
        let Some((scheme, rest)) = url.split_once("://") else {
            return Self::Unusable(format!("not a transport url (no scheme): {url:?}"));
        };
        match scheme.to_ascii_lowercase().as_str() {
            "ws" => Self::Tcp(url.to_owned()),
            "wss" => wss_endpoint(url),
            "ipc" if rest.is_empty() => {
                Self::Unusable(format!("ipc:// url has no socket path: {url:?}"))
            }
            "ipc" => ipc_endpoint(rest),
            other => Self::Unusable(format!(
                "unsupported transport scheme {other:?} (expected ws, wss, or ipc)"
            )),
        }
    }
}

#[cfg(feature = "tls")]
fn wss_endpoint(url: &str) -> Endpoint {
    Endpoint::Tcp(url.to_owned())
}

#[cfg(not(feature = "tls"))]
fn wss_endpoint(url: &str) -> Endpoint {
    Endpoint::Unusable(format!(
        "wss:// requires the `tls` feature of plana-rpc-client: {url:?}"
    ))
}

#[cfg(unix)]
fn ipc_endpoint(path: &str) -> Endpoint {
    Endpoint::Unix(PathBuf::from(path))
}

#[cfg(not(unix))]
fn ipc_endpoint(path: &str) -> Endpoint {
    let _ = path;
    Endpoint::Unusable("ipc:// requires a unix platform".to_owned())
}

/// Everything the supervisor needs in order to redial: the parsed endpoint
/// plus the TLS verification knob that only affects `wss://` dials.
struct DialPlan {
    endpoint: Endpoint,
    #[cfg(feature = "tls")]
    danger_accept_invalid_certs: bool,
}

/// A dialed connection, uniform across the supported transports.
///
/// The supervisor's state machine below is transport-agnostic — it only
/// needs a WebSocket frame stream and sink. TCP dials wrap
/// [`MaybeTlsStream<TcpStream>`] (plain or rustls, per the `tls` feature);
/// `ipc://` dials handshake a [`UnixStream`] directly, with no TLS layer —
/// filesystem permissions on the socket file are that transport's
/// confidentiality boundary.
enum ClientSocket {
    Tcp(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    #[cfg(unix)]
    Unix(Box<WebSocketStream<UnixStream>>),
}

impl Stream for ClientSocket {
    type Item = tungstenite::Result<Message>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.get_mut() {
            ClientSocket::Tcp(socket) => socket.poll_next_unpin(cx),
            #[cfg(unix)]
            ClientSocket::Unix(socket) => socket.poll_next_unpin(cx),
        }
    }
}

impl Sink<Message> for ClientSocket {
    type Error = tungstenite::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            ClientSocket::Tcp(socket) => socket.poll_ready_unpin(cx),
            #[cfg(unix)]
            ClientSocket::Unix(socket) => socket.poll_ready_unpin(cx),
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        match self.get_mut() {
            ClientSocket::Tcp(socket) => socket.start_send_unpin(item),
            #[cfg(unix)]
            ClientSocket::Unix(socket) => socket.start_send_unpin(item),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            ClientSocket::Tcp(socket) => socket.poll_flush_unpin(cx),
            #[cfg(unix)]
            ClientSocket::Unix(socket) => socket.poll_flush_unpin(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            ClientSocket::Tcp(socket) => socket.poll_close_unpin(cx),
            #[cfg(unix)]
            ClientSocket::Unix(socket) => socket.poll_close_unpin(cx),
        }
    }
}

/// Dial one connection, whichever transport the plan names.
async fn dial(plan: &DialPlan) -> Result<ClientSocket, tungstenite::Error> {
    match &plan.endpoint {
        Endpoint::Tcp(url) => {
            #[cfg(feature = "tls")]
            {
                let connector = crate::tls::connector(plan.danger_accept_invalid_certs);
                let (socket, _response) = tokio_tungstenite::connect_async_tls_with_config(
                    url.clone(),
                    None,
                    false,
                    connector,
                )
                .await?;
                Ok(ClientSocket::Tcp(Box::new(socket)))
            }
            #[cfg(not(feature = "tls"))]
            {
                let (socket, _response) = tokio_tungstenite::connect_async(url.clone()).await?;
                Ok(ClientSocket::Tcp(Box::new(socket)))
            }
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let stream = UnixStream::connect(path).await?;
            // The handshake request still needs a Host; the socket file is
            // the real addressing, so `localhost` is the conventional
            // stand-in and the request path stays `/`. ipc:// endpoints must
            // therefore serve their WebSocket regardless of request path.
            let (socket, _response) =
                tokio_tungstenite::client_async_with_config("ws://localhost/", stream, None)
                    .await?;
            Ok(ClientSocket::Unix(Box::new(socket)))
        }
        Endpoint::Unusable(reason) => {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason.clone()).into())
        }
    }
}

async fn supervise(plan: DialPlan, inner: Arc<Inner>, mut cmd_rx: mpsc::Receiver<Cmd>) {
    let config = inner.config.clone();
    let mut backoff = config.reconnect_initial;
    let mut attempts: u32 = 0;

    loop {
        set_state(&inner, ConnectionState::Connecting);

        let dialed = tokio::time::timeout(config.connect_timeout, dial(&plan)).await;

        let socket = match dialed {
            Ok(Ok(socket)) => Some(socket),
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "rpc client dial failed");
                None
            }
            Err(_) => {
                tracing::debug!("rpc client dial timed out");
                None
            }
        };

        let outcome = match socket {
            Some(socket) => {
                backoff = config.reconnect_initial;
                attempts = 0;
                // The connection is only announced once its handshake settled
                // the dialect: a caller that sees `Connected` may rely on
                // `negotiated()`.
                connected_phase(socket, &inner, &mut cmd_rx).await
            }
            None => Outcome::Lost,
        };

        // Whatever the connection settled on died with it.
        inner.set_negotiated(None);

        match outcome {
            Outcome::Shutdown => {
                reject_all_pending(&inner);
                return;
            }
            Outcome::Lost | Outcome::Forced => {
                reject_all_pending(&inner);
                set_state(&inner, ConnectionState::Reconnecting);
            }
        }

        attempts += 1;
        if let Some(max) = config.max_reconnect_attempts {
            if attempts >= max {
                tracing::warn!(attempts, "rpc client reconnect budget exhausted");
                set_state(&inner, ConnectionState::Failed);
                // Serve (and refuse) further calls until the last handle
                // drops, so queued callers fail fast instead of timing out.
                while let Some(cmd) = cmd_rx.recv().await {
                    if let Cmd::SendFrame { ack, .. } = cmd {
                        let _ = ack.send(Err(RpcError::Closed));
                    }
                }
                return;
            }
        }

        // Backoff window: refuse new frames but stay responsive to
        // shutdown and to force-reconnect.
        let deadline = tokio::time::Instant::now() + backoff;
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    None => {
                        reject_all_pending(&inner);
                        return;
                    }
                    Some(Cmd::SendFrame { ack, .. }) => {
                        let _ = ack.send(Err(RpcError::Closed));
                    }
                    Some(Cmd::ForceReconnect) => break,
                },
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }

        backoff = scale_backoff(backoff, config.reconnect_factor, config.reconnect_max);
    }
}

async fn connected_phase(
    socket: ClientSocket,
    inner: &Arc<Inner>,
    cmd_rx: &mut mpsc::Receiver<Cmd>,
) -> Outcome {
    let config = &inner.config;
    let (sink, mut stream) = futures::StreamExt::split(socket);
    let (out_tx, out_rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(write_pump(sink, out_rx));

    // Settle the dialect before admitting a single caller frame: every
    // outbound frame is rendered for the dialect, and a caller that observes
    // `Connected` must be able to read `negotiated()`.
    let negotiated = match handshake(&mut stream, &out_tx, inner).await {
        Handshake::Negotiated(negotiated) => negotiated,
        Handshake::Legacy => Negotiated::legacy(config.features),
        Handshake::Lost => {
            drop(out_tx);
            writer.abort();
            return Outcome::Lost;
        }
    };
    let dialect = negotiated.dialect();
    inner.set_negotiated(Some(negotiated));
    set_state(inner, ConnectionState::Connected);

    let mut heartbeat = tokio::time::interval(config.heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut watchdog = tokio::time::interval(config.heartbeat_timeout);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_inbound = std::time::Instant::now();

    let outcome = loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None => break Outcome::Shutdown,
                Some(Cmd::SendFrame { frame, ack }) => match frame.encode(dialect) {
                    // A frame this dialect cannot carry is refused to the
                    // caller; the connection itself is fine.
                    Err(error) => {
                        let _ = ack.send(Err(error));
                    }
                    Ok(text) => {
                        let admitted = out_tx.send(text).await.map_err(|_| RpcError::Closed);
                        let lost = admitted.is_err();
                        let _ = ack.send(admitted);
                        if lost {
                            break Outcome::Lost;
                        }
                    }
                },
                Some(Cmd::ForceReconnect) => break Outcome::Forced,
            },

            msg = stream.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    last_inbound = std::time::Instant::now();
                    handle_inbound(inner, &text);
                }
                Some(Ok(Message::Close(_))) => break Outcome::Lost,
                // Ping/Pong are answered by the WebSocket layer itself;
                // they still prove liveness.
                Some(Ok(_)) => last_inbound = std::time::Instant::now(),
                Some(Err(_)) | None => break Outcome::Lost,
            },

            _ = heartbeat.tick(), if config.heartbeat => {
                // The heartbeat is an outbound frame like any other: it is
                // rendered by the dialect, not hand-built. A hand-built
                // notification on a kind connection is a legacy frame the
                // server counts as one (and a strict server rejects with
                // `missing_kind`), which would keep the migration metric from
                // ever reaching zero and bury the op-frame refusal breadcrumb.
                let frame = Outbound::Event {
                    method: HEARTBEAT_METHOD.to_string(),
                    params: None,
                };
                match frame.encode(dialect) {
                    Ok(text) => {
                        if out_tx.send(text).await.is_err() {
                            break Outcome::Lost;
                        }
                    }
                    Err(error) => tracing::debug!(%error, "heartbeat not sent"),
                }
            },

            // The watchdog is the other half of the heartbeat service: it
            // interprets inbound silence as death only while this client
            // generates heartbeat traffic the server should be acking. With
            // heartbeats disabled the branch stays closed, so an idle
            // connection survives until the transport itself fails.
            _ = watchdog.tick(), if config.heartbeat => {
                if last_inbound.elapsed() >= config.heartbeat_timeout {
                    tracing::debug!("rpc client heartbeat watchdog fired");
                    break Outcome::Lost;
                }
            }
        }
    };

    drop(out_tx);
    // The writer may be blocked on a dead socket; do not wait for it.
    writer.abort();
    outcome
}

async fn write_pump<S>(mut sink: S, mut out_rx: mpsc::Receiver<String>)
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Debug,
{
    while let Some(text) = out_rx.recv().await {
        if sink.send(Message::Text(text.into())).await.is_err() {
            break;
        }
    }
}

/// A canonical lowercase hyphenated UUID, the only id shape a kind `call`
/// accepts.
fn new_call_id() -> String {
    match Id::new_uuid() {
        Id::String(id) => id,
        // `Id::new_uuid` always yields a UUID string; this arm keeps the
        // function total rather than panicking on an invariant the type cannot
        // express.
        other => format!("{other:?}"),
    }
}

/// How one connection's handshake ended.
enum Handshake {
    /// The server answered with the capabilities it speaks.
    Negotiated(Negotiated),
    /// No usable answer (silence, an error, another protocol revision): the
    /// connection speaks the legacy dialect.
    Legacy,
    /// The connection died while the handshake was in flight.
    Lost,
}

/// Run `rpc.negotiate` on the freshly dialed connection.
///
/// Frames the server sends before its answer are routed as usual instead of
/// being dropped, so an early push is not lost to the handshake. The handshake
/// never fails the connection: a server that does not speak it (no handler, a
/// different protocol revision, a timeout) leaves the connection in the legacy
/// dialect, which every server understands.
async fn handshake<S>(
    stream: &mut S,
    out_tx: &mpsc::Sender<String>,
    inner: &Arc<Inner>,
) -> Handshake
where
    S: Stream<Item = tungstenite::Result<Message>> + Unpin,
{
    let config = &inner.config;
    if !config.negotiate {
        return Handshake::Legacy;
    }
    let id = new_call_id();
    let params = serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "features": config.features.normalize().names(),
    });
    let Ok(text) = serde_json::to_string(&Frame::call(id.clone(), NEGOTIATE_METHOD, Some(params)))
    else {
        return Handshake::Legacy;
    };
    if out_tx.send(text).await.is_err() {
        return Handshake::Lost;
    }
    let deadline = tokio::time::Instant::now() + config.negotiate_timeout;
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Err(_) => {
                tracing::debug!("rpc.negotiate timed out; using the legacy dialect");
                return Handshake::Legacy;
            }
            Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => {
                return Handshake::Lost
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Some(answer) = negotiate_answer(&text, &id) {
                    return match answer {
                        Some(negotiated) => Handshake::Negotiated(negotiated),
                        None => Handshake::Legacy,
                    };
                }
                handle_inbound(inner, &text);
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// Recognize the `rpc.negotiate` answer.
///
/// `None` means "not this answer"; `Some(None)` means the server answered the
/// handshake itself with something unusable (an error, an unreadable result, or
/// another protocol revision).
fn negotiate_answer(text: &str, id: &str) -> Option<Option<Negotiated>> {
    let frame = Frame::parse_str(text, WireMode::Dual).ok()?.frame;
    if frame.kind != WireKind::Reply {
        return None;
    }
    let answer_id: Id = frame.id.clone()?.into();
    if answer_id != Id::String(id.to_string()) {
        return None;
    }
    if frame.error.is_some() {
        tracing::debug!("rpc.negotiate was refused; using the legacy dialect");
        return Some(None);
    }
    let answer: NegotiateAnswer = match serde_json::from_value(frame.result.unwrap_or_default()) {
        Ok(answer) => answer,
        Err(error) => {
            tracing::warn!(%error, "rpc.negotiate answered an unreadable result");
            return Some(None);
        }
    };
    if answer.protocol_version != PROTOCOL_VERSION {
        tracing::warn!(
            protocol_version = answer.protocol_version,
            "the server speaks another protocol revision; using the legacy dialect"
        );
        return Some(None);
    }
    Some(Some(answer.negotiated()))
}

/// Route one inbound frame in either dialect.
///
/// The client reads through the same dual parser the server writes with, so a
/// kind frame and its legacy equivalent land in the same place: replies
/// complete calls, events reach subscribers, op frames reach their session.
fn handle_inbound(inner: &Arc<Inner>, text: &str) {
    let parsed = match Frame::parse_str(text, WireMode::Dual) {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::warn!(%error, "rpc client received an unparseable frame");
            return;
        }
    };
    if parsed.ambiguous {
        // A legacy frame carrying contradictory members would be read twice;
        // the server refuses to produce one, so this is a peer defect.
        tracing::warn!("rpc client received a contradictory legacy frame; dropped");
        return;
    }
    match parsed.frame.kind {
        WireKind::Reply => handle_reply(inner, parsed.frame),
        WireKind::Event => handle_event(inner, parsed.frame),
        WireKind::Op => handle_op_frame(inner, parsed.frame),
        WireKind::Call => {
            tracing::warn!(
                "server sent a call frame; reverse calls are not supported by this client"
            );
        }
    }
}

/// Complete the pending call a reply answers, in either dialect.
fn handle_reply(inner: &Arc<Inner>, frame: Frame) {
    let Some(id) = frame.id.clone() else {
        tracing::warn!("rpc client received a reply without an id");
        return;
    };
    let key: Id = id.into();
    let entry = inner.pending.lock().unwrap().remove(&key);
    let Some(entry) = entry else {
        // A null id is the frame-level refusal shape: an op frame refused on
        // this lane, or a frame the server could not correlate. It has no
        // call to complete, so it is recorded as the diagnostic breadcrumb an
        // op session cannot otherwise see.
        if matches!(key, Id::Null) {
            if let Some(error) = frame.error {
                let reason = error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                tracing::warn!(code = error.code, reason, "the server refused a frame");
                *inner.last_refusal.lock().unwrap() = Some(error);
                return;
            }
        }
        tracing::debug!(?key, "unsolicited response ignored");
        return;
    };
    let result = match frame.error {
        Some(error) => Err(PendingFail::Rpc(error)),
        None => Ok(response_body(&frame, &entry.method, inner)),
    };
    let _ = entry.tx.send(result);
}

/// The built-in methods whose answers carry `op_id` + `expires_in` without
/// being an acceptance.
fn is_op_control_method(method: &str) -> bool {
    matches!(
        method,
        OPS_RESULT_METHOD
            | OPS_CANCEL_METHOD
            | crate::dialect::OP_STATUS_METHOD
            | crate::dialect::OP_CANCEL_METHOD
            | crate::dialect::OP_ATTACH_METHOD
            | crate::dialect::OP_DETACH_METHOD
    )
}

/// Read one successful reply: a result, or an op acceptance.
///
/// Only the **kind** shape needs rewriting: it carries the handle as frame
/// members (`op_id` + `expires_in`, no result at all), while a legacy
/// acceptance already *is* its `result.{op_id, expires_in}` object — so the
/// value passes through untouched and only the handle → method pairing is
/// recorded.
///
/// That distinction also keeps `ops.result` / `op.status` answers readable: they
/// carry `op_id` and `expires_in` too, so a shape test would misread them as a
/// fresh acceptance.
fn response_body(frame: &Frame, method: &str, inner: &Arc<Inner>) -> ResponseBody {
    if let Some(op_id) = frame.op_id.clone() {
        let accepted = OpAccepted {
            op_id: DeferredOpRef::from_wire(op_id),
            method: method.to_string(),
            expires_in: frame.expires_in.unwrap_or(0),
            expires_at: frame.expires_at,
        };
        inner.remember_op(accepted.clone());
        return ResponseBody::Accepted(accepted);
    }
    let result = frame.result.clone().unwrap_or(serde_json::Value::Null);
    if !is_op_control_method(method) {
        if let Some(accepted) = OpAccepted::parse(&result, method) {
            inner.remember_op(accepted);
        }
    }
    ResponseBody::Result(result)
}

/// Route one event: to its topic subscribers, and to the generic notification
/// lane in the legacy shape every existing subscriber already reads.
fn handle_event(inner: &Arc<Inner>, frame: Frame) {
    let Some(method) = frame.method.clone() else {
        tracing::warn!("rpc client received an event without a method");
        return;
    };
    // Heartbeat acks are liveness, not content: consumed by the watchdog,
    // never forwarded to subscribers.
    if method == crate::close_codes::HEARTBEAT_ACK_METHOD {
        return;
    }
    if let Some(topic) = inner.topics.lock().unwrap().get(&method).cloned() {
        // At most once: a full local buffer drops the event (and reports the
        // lag to the reader) instead of stalling the connection.
        let _ = topic.send(Event {
            topic: method.clone(),
            params: frame.params.clone(),
        });
    }
    if let Some(notification) = frame.to_legacy_notification() {
        if let Ok(value) = serde_json::to_value(&notification) {
            let _ = inner.notifications.send(value);
        }
    }
}

/// Route one op frame to the session that owns its handle.
fn handle_op_frame(inner: &Arc<Inner>, frame: Frame) {
    let Some(op_id) = frame.op_id.clone() else {
        tracing::warn!("rpc client received an op frame without an op_id");
        return;
    };
    let channel = inner.ops.lock().unwrap().get(&op_id).cloned();
    match channel {
        // An entry with no receiver is the same situation as no entry at all:
        // a `send` into a sender nobody listens to drops the frame silently, so
        // a session rebuilt after its predecessor was dropped would see a hole
        // where the frames were.
        Some(channel) if channel.frames.receiver_count() == 0 => record_early(inner, op_id, frame),
        Some(channel) => {
            // At most once, like every push-lane frame.
            let _ = channel.frames.send(frame);
        }
        None => record_early(inner, op_id, frame),
    }
}

/// Remember a frame until a session for its handle subscribes.
fn record_early(inner: &Arc<Inner>, op_id: String, frame: Frame) {
    // A session built a moment from now must still see this frame: keep a
    // bounded tail so a fast op does not strand its reader.
    let mut early = inner.early_op_frames.lock().unwrap();
    if early.len() >= EARLY_OP_OPS && !early.contains_key(&op_id) {
        // Bounded, not FIFO: any handle may go when the table is full, and the
        // oldest is not tracked because the cost of evicting a live handle is
        // one lost advisory frame, not a stuck reader.
        if let Some(victim) = early.keys().next().cloned() {
            early.remove(&victim);
        }
    }
    let buffer = early.entry(op_id).or_default();
    if buffer.len() >= EARLY_OP_FRAMES {
        buffer.pop_front();
    }
    buffer.push_back(frame);
}

fn reject_all_pending(inner: &Arc<Inner>) {
    let mut pending = inner.pending.lock().unwrap();
    for (_, entry) in pending.drain() {
        let _ = entry.tx.send(Err(PendingFail::Closed));
    }
}

fn set_state(inner: &Arc<Inner>, state: ConnectionState) {
    inner.state.send_replace(state);
}

fn scale_backoff(current: Duration, factor: f64, max: Duration) -> Duration {
    let next = current.mul_f64(factor);
    if next > max {
        max
    } else {
        next
    }
}

/// The poll cadence [`RpcClient::await_op`] actually uses.
///
/// The public knobs are caller-supplied, so they are normalized once: a zero
/// initial/max delay or a shrinking/NaN factor would otherwise collapse the
/// wait to nothing and turn the helper into the busy loop its contract
/// forbids. The floor is ten milliseconds (two orders below the 500ms default,
/// yet far above any transport round trip) and the factor is clamped into
/// `[1.0, 100.0]`, so the cadence can only ever grow.
pub(crate) struct PollCadence {
    initial: Duration,
    factor: f64,
    max: Duration,
}

impl PollCadence {
    const FLOOR: Duration = Duration::from_millis(10);
    /// Ceiling on any delay, so `Duration::mul_f64` in [`scale_backoff`]
    /// cannot overflow however absurd the caller's knobs are (an hour is
    /// already three orders of magnitude past the 5s default).
    const CEILING: Duration = Duration::from_secs(60 * 60);
    const DEFAULT_FACTOR: f64 = 1.5;
    const MAX_FACTOR: f64 = 100.0;

    pub(crate) fn from_config(config: &RpcClientConfig) -> Self {
        let initial = config.op_poll_initial.clamp(Self::FLOOR, Self::CEILING);
        Self {
            initial,
            factor: if config.op_poll_factor.is_finite() && config.op_poll_factor >= 1.0 {
                config.op_poll_factor.min(Self::MAX_FACTOR)
            } else {
                Self::DEFAULT_FACTOR
            },
            max: config.op_poll_max.clamp(initial, Self::CEILING),
        }
    }

    pub(crate) fn initial(&self) -> Duration {
        self.initial
    }

    pub(crate) fn grow(&self, current: Duration) -> Duration {
        scale_backoff(current, self.factor, self.max).max(Self::FLOOR)
    }
}

/// Removes a pending-call slot when the awaiting future is dropped.
///
/// A call that is cut short — the deadline in [`RpcClient::await_op`], a
/// cancelled caller — must not leave its entry in the pending map until a
/// response that may never come. The response handler removes the entry too;
/// both removals are idempotent.
struct PendingGuard<'a> {
    inner: &'a Arc<Inner>,
    id: Id,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        // Poison-tolerant: a panic while the lock was held must not turn into a
        // panic inside `drop` (double panic ⇒ abort).
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

/// Whether a server-initiated notification is the advisory `ops.settled`
/// announcement for `op_id`.
fn announces_settlement(value: &serde_json::Value, op_id: &DeferredOpRef) -> bool {
    let Ok(notification) = serde_json::from_value::<JsonRpcNotification>(value.clone()) else {
        return false;
    };
    if notification.method != OPS_SETTLED_METHOD {
        return false;
    }
    notification
        .params
        .and_then(|params| serde_json::from_value::<DeferredOpSettledParams>(params).ok())
        .is_some_and(|params| params.op_id == *op_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call cut short by a deadline must release its pending slot: otherwise
    /// every abandoned poll would leave an entry in the map until a response
    /// that may never arrive.
    #[tokio::test]
    async fn a_dropped_call_releases_its_pending_slot() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<Cmd>(8);
        let (state, _state_rx) = watch::channel(ConnectionState::Connected);
        let (notifications, _notify_rx) = broadcast::channel::<serde_json::Value>(4);
        // The supervisor admits frames and never answers them: exactly the
        // "server never answers" case a deadline must cut short.
        tokio::spawn(async move {
            while let Some(Cmd::SendFrame { ack, .. }) = cmd_rx.recv().await {
                let _ = ack.send(Ok(()));
            }
        });

        let inner = Arc::new(Inner::new(
            RpcClientConfig::default(),
            cmd_tx,
            state,
            notifications,
        ));
        let client = RpcClient {
            inner: inner.clone(),
        };

        for _ in 0..2 {
            let cut = tokio::time::timeout(
                Duration::from_millis(40),
                client.call("never.answers", serde_json::json!({})),
            )
            .await;
            assert!(cut.is_err(), "the call must still be in flight when cut");
            assert!(
                inner.pending.lock().unwrap().is_empty(),
                "a cancelled call must not leave a pending entry behind"
            );
        }
    }
}
