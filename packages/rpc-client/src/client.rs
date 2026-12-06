//! Persistent WebSocket JSON-RPC client with id correlation, call
//! timeouts, heartbeat keepalive, and exponential-backoff reconnect.

use std::collections::HashMap;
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
    DeferredOpOutcome, DeferredOpRef, DeferredOpSettledParams, OpsResultParams, OPS_RESULT_METHOD,
    OPS_SETTLED_METHOD,
};
use plana::jsonrpc::{
    error_codes, Id, JsonRpcError, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JSONRPC_VERSION,
};

use crate::close_codes::HEARTBEAT_METHOD;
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
        }
    }
}

type PendingResult = Result<serde_json::Value, PendingFail>;

#[derive(Debug)]
enum PendingFail {
    Closed,
    Rpc(JsonRpcError),
}

enum Cmd {
    /// Admission-checked frame send: the supervisor answers before the
    /// frame is considered accepted (Ok) or refused (Err).
    SendFrame {
        frame: String,
        ack: oneshot::Sender<Result<(), RpcError>>,
    },
    ForceReconnect,
}

struct Inner {
    config: RpcClientConfig,
    cmd_tx: mpsc::Sender<Cmd>,
    state: watch::Sender<ConnectionState>,
    notifications: broadcast::Sender<serde_json::Value>,
    pending: StdMutex<HashMap<Id, oneshot::Sender<PendingResult>>>,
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

    /// Spawn the supervisor task and return the client handle. Requires a
    /// running tokio runtime. Dropping every handle shuts the connection
    /// down.
    pub fn build(self) -> RpcClient {
        assert!(!self.url.is_empty(), "rpc client url must be set");

        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(64);
        let (state_tx, _state_rx) = watch::channel(ConnectionState::Connecting);
        let (notify_tx, _notify_rx) = broadcast::channel::<serde_json::Value>(64);

        let inner = Arc::new(Inner {
            config: self.config,
            cmd_tx: cmd_tx.clone(),
            state: state_tx,
            notifications: notify_tx,
            pending: StdMutex::new(HashMap::new()),
        });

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

    /// Subscribe to server-initiated notifications (the full JSON-RPC
    /// notification object as a [`serde_json::Value`]). Heartbeat acks are
    /// consumed internally and not forwarded.
    pub fn subscribe(&self) -> broadcast::Receiver<serde_json::Value> {
        self.inner.notifications.subscribe()
    }

    /// Issue a request/response call. Fails with [`RpcError::Timeout`] if
    /// no answer arrives within `call_timeout`, and with
    /// [`RpcError::Closed`] if no connection admits the frame.
    pub async fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        let id = Id::new_uuid();
        let request = JsonRpcRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id.clone()),
            method: method.to_string(),
            params: Some(params),
        };
        let frame =
            serde_json::to_string(&request).map_err(|e| RpcError::Transport(e.to_string()))?;

        self.send_and_wait(frame, id).await
    }

    /// Fire-and-forget notification to the server.
    pub async fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), RpcError> {
        let notification = JsonRpcNotification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.to_string(),
            params: Some(params),
        };
        let frame =
            serde_json::to_string(&notification).map_err(|e| RpcError::Transport(e.to_string()))?;
        self.admit(frame).await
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
        let mut notifications = self.subscribe();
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

    async fn send_and_wait(&self, frame: String, id: Id) -> Result<serde_json::Value, RpcError> {
        let (tx, rx) = oneshot::channel::<PendingResult>();
        self.inner.pending.lock().unwrap().insert(id.clone(), tx);
        // Every exit path — including a dropped future — releases the slot.
        let _guard = PendingGuard {
            inner: &self.inner,
            id: id.clone(),
        };

        self.admit(frame).await?;

        let timeout = self.inner.config.call_timeout;
        match tokio::time::timeout(timeout, rx).await {
            Err(_) => Err(RpcError::Timeout(timeout)),
            Ok(Ok(result)) => result.map_err(|fail| match fail {
                PendingFail::Closed => RpcError::Closed,
                PendingFail::Rpc(err) => err.into(),
            }),
            // The supervisor dropped the completer without answering
            // (teardown raced us); treat as a dead connection.
            Ok(Err(_cancelled)) => Err(RpcError::Closed),
        }
    }

    async fn admit(&self, frame: String) -> Result<(), RpcError> {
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
                set_state(&inner, ConnectionState::Connected);
                backoff = config.reconnect_initial;
                attempts = 0;
                connected_phase(socket, &inner, &mut cmd_rx).await
            }
            None => Outcome::Lost,
        };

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

    let mut heartbeat = tokio::time::interval(config.heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut watchdog = tokio::time::interval(config.heartbeat_timeout);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_inbound = std::time::Instant::now();

    let outcome = loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None => break Outcome::Shutdown,
                Some(Cmd::SendFrame { frame, ack }) => {
                    let admitted = out_tx
                        .send(frame)
                        .await
                        .map_err(|_| RpcError::Closed);
                    let failed = admitted.is_err();
                    let _ = ack.send(admitted);
                    if failed {
                        break Outcome::Lost;
                    }
                }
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
                let frame = JsonRpcNotification {
                    jsonrpc: JSONRPC_VERSION.to_string(),
                    method: HEARTBEAT_METHOD.to_string(),
                    params: None,
                };
                if let Ok(text) = serde_json::to_string(&frame) {
                    if out_tx.send(text).await.is_err() {
                        break Outcome::Lost;
                    }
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

fn handle_inbound(inner: &Arc<Inner>, text: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let Ok(message) = serde_json::from_value::<JsonRpcMessage>(value) else {
        tracing::warn!("rpc client received an unclassifiable frame");
        return;
    };
    match message {
        JsonRpcMessage::Response(response) => {
            let completer = inner.pending.lock().unwrap().remove(&response.id);
            if let Some(tx) = completer {
                let result = match response.error {
                    Some(err) => Err(PendingFail::Rpc(err)),
                    None => Ok(response.result.unwrap_or(serde_json::Value::Null)),
                };
                let _ = tx.send(result);
            } else {
                tracing::debug!(id = ?response.id, "unsolicited response ignored");
            }
        }
        JsonRpcMessage::Notification(notification) => {
            // Heartbeat acks are liveness, not content: consumed by the
            // watchdog, never forwarded to subscribers.
            if notification.method == crate::close_codes::HEARTBEAT_ACK_METHOD {
                return;
            }
            let _ = inner
                .notifications
                .send(serde_json::to_value(&notification).unwrap_or_default());
        }
        JsonRpcMessage::Request(_) => {
            tracing::warn!("server sent a request frame; not supported by this client");
        }
    }
}

fn reject_all_pending(inner: &Arc<Inner>) {
    let mut pending = inner.pending.lock().unwrap();
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(PendingFail::Closed));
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
struct PollCadence {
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

    fn from_config(config: &RpcClientConfig) -> Self {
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

    fn grow(&self, current: Duration) -> Duration {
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

        let inner = Arc::new(Inner {
            config: RpcClientConfig::default(),
            cmd_tx,
            state,
            notifications,
            pending: StdMutex::new(HashMap::new()),
        });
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
