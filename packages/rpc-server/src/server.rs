//! Server builder, axum mounting, and the request context handed to
//! handlers.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::FutureExt;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use plana::jsonrpc::deferred::{
    DeferredOpCreated, OpsCancelParams, OpsResultParams, OPS_CANCEL_METHOD, OPS_RESULT_METHOD,
};
use plana::jsonrpc::wire::{Frame, FrameError, FrameId, FrameReason, WireKind, WireMode};
use plana::jsonrpc::{Id, JsonRpcError, JsonRpcResponse};

use crate::auth::{AuthContext, ConnectionAuthFn, RequestGuardFn};
use crate::config::RpcServerConfig;
use crate::connection::{self, encode_reply, OutReply, OutboundHandle};
use crate::deferred::{DeferredOps, DeferredOpsError, OpHandle};
use crate::wire::{
    AcceptedOp, Counter, DeferralCell, Features, PendingOps, WireMetrics, NEGOTIATE_METHOD,
};

/// Extension error codes of the service profile (beyond JSON-RPC standard
/// and the plana fleet codes in `plana::jsonrpc::error_codes`).
pub mod ext_error_codes {
    /// Admission refused: connection cap reached (HTTP 429 body).
    pub const SERVICE_BUSY: i64 = -32050;
    /// A dispatch that declared a deferred op and then outlived the stall
    /// limit. The answer carries `data.stalled = true` plus the op handle the
    /// caller can still collect (`data.op_id` / `data.expires_in`): the work is
    /// registered, so the caller is never left with only "it stalled". A
    /// request that stalls **without** deferring keeps `-32603` +
    /// `data.stalled = true`.
    pub const DISPATCH_STALLED: i64 = -32051;
    /// An op frame does not match the op channel state (an answer that names
    /// no outstanding ask).
    ///
    /// TODO(P0b2): fold this into `plana::jsonrpc::error_codes` once the op
    /// registry owns the phase state machine; the constant lives here for now
    /// so the wire crate keeps its published error set unchanged.
    pub const PHASE_VIOLATION: i64 = -32056;
}

/// Hook invoked for every accepted client `event` frame (a peer that declared
/// the `client-events` feature). Runs on the connection's read loop, so it
/// must not block; the broadcast hub slice consumes it.
pub type ClientEventFn = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// Full-context handler signature. Handlers receive the method name, the
/// request params, the connection's auth context, and a notification handle
/// bound to the calling client.
pub type ServerHandlerFn = Arc<
    dyn Fn(RpcRequestCtx) -> Pin<Box<dyn Future<Output = Result<Value, JsonRpcError>> + Send>>
        + Send
        + Sync,
>;

/// Everything a handler sees about one incoming request.
pub struct RpcRequestCtx {
    /// The dispatched method name.
    pub method: Arc<str>,
    /// The request params (`null` when absent).
    pub params: Value,
    pub(crate) auth: AuthContext,
    /// Push notifications to this client on the push lane. Always fails on
    /// the HTTP POST fallback transport.
    pub outbound: OutboundHandle,
    /// The server-global deferred-operation registry. Use
    /// [`RpcRequestCtx::defer`] (or [`RpcRequestCtx::begin_deferred`]) when
    /// this method's upstream can outlive the dispatch stall limit; collect
    /// paths are served by the built-in `ops.result` / `ops.cancel` methods.
    pub deferred: DeferredOps,
    /// Records the op acceptance this dispatch produced, so the reply carries
    /// the op handle (and a stalled-after-deferring dispatch can still tell
    /// the caller what to collect).
    pub(crate) acceptance: DeferralCell,
}

impl RpcRequestCtx {
    /// Downcast the connection auth context to the concrete type the
    /// server's auth hook produced.
    pub fn auth<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.auth.downcast_ref::<T>()
    }

    /// The wire capabilities this connection negotiated.
    pub fn features(&self) -> Features {
        self.outbound.features()
    }

    /// Adopt a deferred operation for this request, bound to this
    /// connection for the best-effort settlement notification.
    ///
    /// Returns the immediate answer (op id + remaining validity) together
    /// with the worker's settle handle. The acceptance is recorded on the
    /// request, which is what makes the call's reply carry the op handle as a
    /// wire `reply {op_id, expires_in, expires_at}` (or the legacy
    /// `result: {op_id, expires_in}` shape for an old peer). Prefer
    /// [`RpcRequestCtx::defer`] when the work is a single future: it enforces
    /// that every started operation is settled.
    pub fn begin_deferred(&self) -> Result<(DeferredOpCreated, OpHandle), DeferredOpsError> {
        let (created, handle) = self.deferred.begin(&self.method, self.outbound.clone())?;
        self.acceptance.record(created.clone());
        Ok((created, handle))
    }

    /// Run `work` off the dispatch path and answer this request immediately
    /// with the deferred op reference.
    ///
    /// The dispatch returns as soon as the operation is registered — the
    /// stall watchdog can no longer cancel the upstream call, so a
    /// state-changing operation cannot complete after its caller was told
    /// the request stalled. When `work` resolves, the framework settles the
    /// operation with its `Ok`/`Err` and notifies the originating connection
    /// best-effort.
    ///
    /// A worker that returns `Err` settles the operation as `failed` (the
    /// error is carried in the outcome), and a worker that panics settles it
    /// as a `-32603` whose fixed message states that the worker panicked (the
    /// panic payload is deliberately not echoed to the caller) — an operation
    /// never lingers `pending` because its worker died. **The first settlement wins**: a worker that
    /// settles its own handle has already answered the caller, so the
    /// framework's returned value is discarded (logged at debug level). A worker that *hangs* does hold its registry
    /// slot until the window elapses (there is no scheduler to kill it),
    /// which is why the pending cap exists.
    ///
    /// Requires a tokio runtime (dispatch always runs inside one).
    ///
    /// ```
    /// # use plana_rpc_server::{RpcRequestCtx, RpcServer};
    /// # use serde_json::json;
    /// let server = RpcServer::builder()
    ///     .method_ctx("payment.submit", |ctx: RpcRequestCtx| async move {
    ///         ctx.defer(|handle| async move {
    ///             // Minutes of upstream work, including cancellations the
    ///             // caller may request through `ops.cancel`.
    ///             assert!(!handle.cancel_requested());
    ///             Ok(json!({"settled": true}))
    ///         })
    ///     })
    ///     .build();
    /// # let _ = server;
    /// ```
    pub fn defer<F, Fut>(&self, work: F) -> Result<Value, JsonRpcError>
    where
        F: FnOnce(OpHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value, JsonRpcError>> + Send + 'static,
    {
        let (created, handle) = self.begin_deferred()?;
        let settle = handle.clone();
        tokio::spawn(async move {
            // A panicking worker must still leave the client an answer to
            // collect: without this, a deferred operation whose upstream
            // panicked would sit pending until its window elapsed and the
            // caller would never learn why (the upstream may already have
            // been paid for). The panic is caught, reported as the op's
            // error, and never propagates into the runtime's task failure.
            let outcome = std::panic::AssertUnwindSafe(work(handle))
                .catch_unwind()
                .await;
            let settled = match outcome {
                Ok(Ok(value)) => settle.complete(value).await,
                Ok(Err(err)) => settle.fail(err).await,
                Err(_panic) => {
                    settle
                        .fail(JsonRpcError::internal_error(
                            "deferred worker panicked; the operation was abandoned",
                        ))
                        .await
                }
            };
            if let Err(err) = settled {
                // The window elapsed, or the op was already settled; either
                // way the client has an authoritative answer to collect (or
                // none, because the window is over). Never a panic, never a
                // blocked dispatch.
                tracing::debug!(
                    op_id = settle.op_id(),
                    error = %err,
                    "deferred settlement was not retained"
                );
            }
        });
        serde_json::to_value(created)
            .map_err(|e| JsonRpcError::internal_error(&format!("deferred op answer: {e}")))
    }
}

/// Builder for [`RpcServer`].
pub struct RpcServerBuilder {
    config: RpcServerConfig,
    auth: Option<ConnectionAuthFn>,
    guard: Option<RequestGuardFn>,
    client_events: Option<ClientEventFn>,
    methods: HashMap<String, ServerHandlerFn>,
}

impl Default for RpcServerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcServerBuilder {
    pub fn new() -> Self {
        Self {
            config: RpcServerConfig::default(),
            auth: None,
            guard: None,
            client_events: None,
            methods: HashMap::new(),
        }
    }

    /// Replace the whole config.
    pub fn config(mut self, config: RpcServerConfig) -> Self {
        self.config = config;
        self
    }

    /// Set the wire dialect (see [`RpcServerConfig::wire_mode`]).
    pub fn wire_mode(mut self, mode: WireMode) -> Self {
        self.config.wire_mode = mode;
        self
    }

    /// Set the push-lane capacity (see
    /// [`RpcServerConfig::push_lane_capacity`]).
    pub fn push_lane_capacity(mut self, capacity: usize) -> Self {
        self.config.push_lane_capacity = capacity.max(1);
        self
    }

    /// Set the per-connection auth hook. Runs on every WebSocket upgrade
    /// and every HTTP POST request; denial aborts with HTTP 401 carrying
    /// the returned JSON-RPC error. The returned future must be `'static`
    /// — extract owned data from the arguments before awaiting.
    pub fn auth<F, Fut>(mut self, check: F) -> Self
    where
        F: Fn(&HeaderMap, &Uri) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<AuthContext, JsonRpcError>> + Send + 'static,
    {
        self.auth = Some(Arc::new(move |h, u| Box::pin(check(h, u))));
        self
    }

    /// Set the per-request guard. Runs before every dispatch; denial
    /// answers the request with the returned error. The returned future
    /// must be `'static`.
    pub fn guard<F, Fut>(mut self, check: F) -> Self
    where
        F: Fn(AuthContext, &str, &Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JsonRpcError>> + Send + 'static,
    {
        self.guard = Some(Arc::new(move |ctx, m, p| Box::pin(check(ctx, m, p))));
        self
    }

    /// Observe accepted client `event` frames (see [`ClientEventFn`]).
    ///
    /// Only peers that negotiated the `client-events` feature reach the hook;
    /// legacy notifications from peers that did not declare it keep the
    /// pre-wire behaviour (dropped, heartbeat acked).
    pub fn on_client_event<F>(mut self, hook: F) -> Self
    where
        F: Fn(&str, &Value) + Send + Sync + 'static,
    {
        self.client_events = Some(Arc::new(hook));
        self
    }

    /// Register a simple handler that only sees the params.
    pub fn method<F, Fut>(self, name: &str, handler: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, JsonRpcError>> + Send + 'static,
    {
        self.method_ctx(name, move |ctx: RpcRequestCtx| handler(ctx.params))
    }

    /// Register a full-context handler.
    ///
    /// A handler registered under [`OPS_RESULT_METHOD`] or
    /// [`OPS_CANCEL_METHOD`] replaces the framework's built-in collection
    /// handler of that name (the deferred registry itself is unaffected).
    pub fn method_ctx<F, Fut>(mut self, name: &str, handler: F) -> Self
    where
        F: Fn(RpcRequestCtx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, JsonRpcError>> + Send + 'static,
    {
        self.methods.insert(
            name.to_string(),
            Arc::new(move |ctx| Box::pin(handler(ctx))),
        );
        self
    }

    pub fn build(self) -> RpcServer {
        let max = self.config.max_connections.max(1);
        let deferred = DeferredOps::new(self.config.deferred_ops.clone());
        let mut methods = self.methods;
        // Built-in collection surface: every server speaks it, so no service
        // hand-rolls its own collection method (a service may still override
        // either name with `method_ctx`, or deny it in the request guard).
        methods
            .entry(OPS_RESULT_METHOD.to_string())
            .or_insert_with(|| -> ServerHandlerFn { Arc::new(ops_result_handler) });
        methods
            .entry(OPS_CANCEL_METHOD.to_string())
            .or_insert_with(|| -> ServerHandlerFn { Arc::new(ops_cancel_handler) });
        RpcServer {
            methods: Arc::new(methods),
            auth: self.auth,
            guard: self.guard,
            config: self.config,
            deferred,
            conn_permits: Arc::new(Semaphore::new(max)),
            wire_metrics: WireMetrics::default(),
            pending_ops: PendingOps::default(),
            client_events: self.client_events,
            // 0 is reserved for the HTTP transport, which has no connection
            // state; a socket connection therefore never shares its id.
            conn_seq: AtomicU64::new(1),
        }
    }
}

/// Parse a built-in ops method's params, answering `-32602` on a bad shape.
fn parse_ops_params<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, JsonRpcError> {
    serde_json::from_value(params.clone())
        .map_err(|e| JsonRpcError::invalid_params(&format!("ops params: {e}")))
}

/// `ops.result {op_id}` — collect a deferred outcome (non-destructively: the
/// entry stays collectable until its window elapses, or until the retention
/// cap evicts it — the id then answers `-32052`).
fn ops_result_handler(
    ctx: RpcRequestCtx,
) -> Pin<Box<dyn Future<Output = Result<Value, JsonRpcError>> + Send>> {
    Box::pin(async move {
        let params: OpsResultParams = parse_ops_params(&ctx.params)?;
        let outcome = ctx.deferred.status(&params.op_id)?;
        serde_json::to_value(outcome)
            .map_err(|e| JsonRpcError::internal_error(&format!("deferred outcome: {e}")))
    })
}

/// `ops.cancel {op_id}` — record a best-effort cancellation request.
fn ops_cancel_handler(
    ctx: RpcRequestCtx,
) -> Pin<Box<dyn Future<Output = Result<Value, JsonRpcError>> + Send>> {
    Box::pin(async move {
        let params: OpsCancelParams = parse_ops_params(&ctx.params)?;
        let result = ctx.deferred.cancel(&params.op_id)?;
        serde_json::to_value(result)
            .map_err(|e| JsonRpcError::internal_error(&format!("deferred cancel: {e}")))
    })
}

/// A configured strict WS JSON-RPC server. Cheap to clone behind an `Arc`;
/// mount with [`RpcServer::mount_at`] or [`RpcServer::into_router`].
pub struct RpcServer {
    pub(crate) methods: Arc<HashMap<String, ServerHandlerFn>>,
    pub(crate) auth: Option<ConnectionAuthFn>,
    pub(crate) guard: Option<RequestGuardFn>,
    pub(crate) config: RpcServerConfig,
    /// Server-global: shared by every connection, which is what lets a
    /// client collect an outcome from a different connection than the one
    /// that began it.
    pub(crate) deferred: DeferredOps,
    pub(crate) conn_permits: Arc<Semaphore>,
    pub(crate) wire_metrics: WireMetrics,
    /// The op acceptances this server handed out (see [`PendingOps`]).
    pub(crate) pending_ops: PendingOps,
    pub(crate) client_events: Option<ClientEventFn>,
    conn_seq: AtomicU64,
}

impl RpcServer {
    pub fn builder() -> RpcServerBuilder {
        RpcServerBuilder::new()
    }

    /// The server-global deferred-operation registry, for instrumentation or
    /// for settling operations begun outside a dispatch (a supervisor task,
    /// a provider webhook).
    pub fn deferred_ops(&self) -> &DeferredOps {
        &self.deferred
    }

    /// The dual-read counters (`legacy_frames` is the strict-mode gate).
    pub fn wire_metrics(&self) -> WireMetrics {
        self.wire_metrics.clone()
    }

    /// The op acceptances currently held, for the op registry slice and for
    /// instrumentation.
    pub fn pending_ops(&self) -> PendingOps {
        self.pending_ops.clone()
    }

    /// Mint the next connection id (monotonic; used by the op ownership rule).
    pub(crate) fn next_connection_id(&self) -> u64 {
        self.conn_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Mount the WS upgrade and HTTP POST fallback at `path` (e.g.
    /// `"/api/ws"`).
    pub fn mount_at(self, path: &str) -> Router {
        Router::new()
            .route(path, get(ws_endpoint).post(post_endpoint))
            .with_state(Arc::new(self))
    }

    /// Mount at `/` — nest the result under the desired prefix.
    pub fn into_router(self) -> Router {
        self.mount_at("/")
    }
}

fn error_response(status: StatusCode, err: JsonRpcError) -> Response {
    // Always a JSON-RPC error envelope: the HTTP fallback is a transport for
    // JSON-RPC, so a consumer parses one shape on both transports.
    let body = JsonRpcResponse::error(Id::Null, err);
    (status, Json(serde_json::to_value(body).unwrap_or_default())).into_response()
}

async fn ws_endpoint(
    State(server): State<Arc<RpcServer>>,
    ws: axum::extract::WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let permit = match server.conn_permits.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                JsonRpcError::new(ext_error_codes::SERVICE_BUSY, "connection cap reached"),
            );
        }
    };

    let conn_auth = match &server.auth {
        Some(check) => match check(&headers, &uri).await {
            Ok(ctx) => ctx,
            Err(err) => return error_response(StatusCode::UNAUTHORIZED, err),
        },
        None => Arc::new(()),
    };

    let config = server.config.clone();
    ws.max_message_size(config.max_message_bytes)
        .max_frame_size(config.max_frame_bytes)
        .on_upgrade(move |socket| connection::run(socket, server, conn_auth, permit))
}

/// HTTP POST fallback on the same method map. Parity with
/// `plana::jsonrpc::rpc_router`: app-level failures are HTTP 200 with a
/// JSON-RPC error body; only a body that is not a valid frame yields HTTP 400.
///
/// The transport carries **calls only** (kind `call` or the legacy request
/// shape). A well-formed `event` / `op` / `reply` frame is answered with
/// `-32600` + `data.reason = "transport_unsupported"`, because a push or a
/// long-task channel has no connection state to live on. `rpc.negotiate` is
/// connection-scoped as well and is refused for the same reason.
async fn post_endpoint(
    State(server): State<Arc<RpcServer>>,
    headers: HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            server.wire_metrics().bump(Counter::InvalidFrame);
            return error_response(
                StatusCode::BAD_REQUEST,
                JsonRpcError::parse_error().with_data(Value::String(e.to_string())),
            );
        }
    };

    if value.is_array() {
        return error_response(
            StatusCode::BAD_REQUEST,
            JsonRpcError::invalid_request().with_data(json!({ "reason": "batch_not_supported" })),
        );
    }

    let parsed = match Frame::parse_value(value, server.config.wire_mode) {
        Ok(parsed) => parsed,
        Err(error) => {
            server.wire_metrics().bump(Counter::InvalidFrame);
            return error_response(StatusCode::BAD_REQUEST, error.to_jsonrpc_error());
        }
    };
    if parsed.legacy {
        server.wire_metrics().bump(Counter::LegacyFrame);
    }
    if parsed.ambiguous {
        server.wire_metrics().bump(Counter::AmbiguousFrame);
        return error_response(
            StatusCode::BAD_REQUEST,
            FrameError::new(
                FrameReason::InvalidShape,
                "legacy frame carries contradictory JSON-RPC members",
            )
            .to_jsonrpc_error(),
        );
    }
    if parsed.frame.kind != WireKind::Call {
        return unsupported_transport();
    }
    if parsed.frame.method.as_deref() == Some(NEGOTIATE_METHOD) {
        return unsupported_transport();
    }

    let id = parsed.frame.id.clone().unwrap_or(FrameId::Null);
    let params = parsed.frame.params.unwrap_or(Value::Null);
    let method = parsed.frame.method.unwrap_or_default();

    let conn_auth = match &server.auth {
        Some(check) => match check(&headers, &uri).await {
            Ok(ctx) => ctx,
            Err(err) => return error_response(StatusCode::UNAUTHORIZED, err),
        },
        None => Arc::new(()),
    };

    let reply = dispatch_http(&server, conn_auth, &method, params, id).await;
    // Mirror the inbound dialect: a legacy request gets a legacy response (the
    // only shape an old HTTP client can read), a kind call gets a kind reply.
    // `strict` always answers kind; it never parsed a legacy frame anyway.
    let emit_kind = server.config.wire_mode != WireMode::Legacy && !parsed.legacy;
    let Some(text) = encode_reply(emit_kind, &reply) else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            JsonRpcError::internal_error("could not encode the reply"),
        );
    };
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Json(body).into_response()
}

fn unsupported_transport() -> Response {
    Json(
        serde_json::to_value(JsonRpcResponse::error(
            Id::Null,
            JsonRpcError::invalid_request().with_data(json!({ "reason": "transport_unsupported" })),
        ))
        .unwrap_or_default(),
    )
    .into_response()
}

async fn dispatch_http(
    server: &Arc<RpcServer>,
    conn_auth: AuthContext,
    method: &str,
    params: Value,
    id: FrameId,
) -> OutReply {
    if let Some(guard) = &server.guard {
        if let Err(err) = guard(conn_auth.clone(), method, &params).await {
            return OutReply::Error(id, err);
        }
    }

    let Some(handler) = server.methods.get(method).cloned() else {
        return OutReply::Error(id, JsonRpcError::method_not_found(method));
    };

    let acceptance = DeferralCell::default();
    let ctx = RpcRequestCtx {
        method: Arc::from(method),
        params,
        auth: conn_auth,
        // No server-initiated direction on this transport.
        outbound: OutboundHandle::closed(),
        // The registry is server-global: an op begun over WS is collectable
        // here, and vice versa.
        deferred: server.deferred.clone(),
        acceptance: acceptance.clone(),
    };

    match tokio::time::timeout(server.config.dispatch_stall_limit, handler(ctx)).await {
        Ok(Ok(result)) => match acceptance.take() {
            // HTTP has no connection state: the acceptance is owned by
            // connection id 0, and the client collects with `ops.result`.
            Some(created) => op_acceptance_reply(server, 0, id, method, created),
            None => OutReply::Result(id, result),
        },
        Ok(Err(err)) => {
            crate::connection::abandon_acceptance(server, &acceptance);
            OutReply::Error(id, err)
        }
        Err(_) => match acceptance.take() {
            Some(created) => deferred_stalled_reply(server, 0, id, method, created),
            None => stalled_reply(server, id),
        },
    }
}

/// Unix epoch milliseconds `expires_in` seconds from now. Saturating on every
/// step: a clock before the epoch or an absurd window must never panic the
/// dispatch path.
fn expires_at_ms(expires_in: u64) -> i64 {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    let window_ms = u128::from(expires_in).saturating_mul(1000);
    i64::try_from(now_ms.saturating_add(window_ms)).unwrap_or(i64::MAX)
}

/// Record one op acceptance and return the absolute expiry to advertise.
fn record_acceptance(
    server: &RpcServer,
    connection_id: u64,
    method: &str,
    created: &DeferredOpCreated,
) -> i64 {
    let expires_at_ms = expires_at_ms(created.expires_in);
    server.pending_ops().record(AcceptedOp {
        op_id: created.op_id.as_str().to_string(),
        method: method.to_string(),
        connection_id,
        expires_in: created.expires_in,
        expires_at_ms,
    });
    expires_at_ms
}

/// The reply for a call whose handler deferred: the op handle plus its window,
/// never a result (the outcome arrives through `ops.result` / the op channel).
pub(crate) fn op_acceptance_reply(
    server: &RpcServer,
    connection_id: u64,
    id: FrameId,
    method: &str,
    created: DeferredOpCreated,
) -> OutReply {
    let expires_at_ms = record_acceptance(server, connection_id, method, &created);
    OutReply::OpAccept {
        id,
        op_id: created.op_id.as_str().to_string(),
        expires_in: created.expires_in,
        expires_at_ms: Some(expires_at_ms),
    }
}

/// The answer for a request that declared a deferred op and then outlived the
/// stall limit: `-32051` plus the op handle the caller can still collect.
pub(crate) fn deferred_stalled_reply(
    server: &RpcServer,
    connection_id: u64,
    id: FrameId,
    method: &str,
    created: DeferredOpCreated,
) -> OutReply {
    let expires_at_ms = record_acceptance(server, connection_id, method, &created);
    let error = JsonRpcError::new(
        ext_error_codes::DISPATCH_STALLED,
        "dispatch stalled after the request deferred",
    )
    .with_data(json!({
        "stalled": true,
        "op_id": created.op_id.as_str(),
        "expires_in": created.expires_in,
        "expires_at": expires_at_ms,
        "limit_ms": server.config.dispatch_stall_limit.as_millis() as u64,
    }));
    OutReply::Error(id, error)
}

/// The stall answer for a request that never deferred (the negative control):
/// `-32603` with `data.stalled`, unchanged from the pre-wire profile.
pub(crate) fn stalled_reply(server: &RpcServer, id: FrameId) -> OutReply {
    OutReply::Error(
        id,
        JsonRpcError::internal_error("dispatch stalled").with_data(json!({
            "stalled": true,
            "limit_ms": server.config.dispatch_stall_limit.as_millis() as u64,
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Connection ids start at 1: 0 is the HTTP transport, so the first
    /// socket connection can never pass the same-connection owner check for
    /// an op the HTTP plane accepted.
    #[test]
    fn socket_connections_never_share_the_http_connection_id() {
        let server = RpcServer::builder().build();
        let first = server.next_connection_id();
        let second = server.next_connection_id();
        assert_ne!(first, 0, "0 belongs to the HTTP transport");
        assert_eq!(second, first + 1);
    }

    #[test]
    fn acceptance_records_the_op_with_its_owner_and_window() {
        let server = RpcServer::builder().build();
        let created = DeferredOpCreated {
            op_id: plana::jsonrpc::deferred::DeferredOpRef::new_random(),
            expires_in: 1800,
        };
        let reply = op_acceptance_reply(
            &server,
            3,
            FrameId::Number(1),
            "slow.upstream",
            created.clone(),
        );
        let out = match reply {
            OutReply::OpAccept {
                op_id,
                expires_in,
                expires_at_ms,
                ..
            } => (op_id, expires_in, expires_at_ms),
            _ => panic!("a deferred handler must answer with the op handle"),
        };
        assert_eq!(out.0, created.op_id.as_str());
        assert_eq!(out.1, 1800);
        assert!(out.2.expect("absolute expiry") > 0);
        let accepted = server
            .pending_ops()
            .get(created.op_id.as_str())
            .expect("recorded");
        assert_eq!(accepted.connection_id, 3);
        assert_eq!(accepted.method, "slow.upstream");
        assert_eq!(accepted.expires_in, 1800);
    }

    #[test]
    fn stalled_deferral_keeps_the_handle_and_the_unguarded_stall_does_not() {
        let server = RpcServer::builder()
            .config(RpcServerConfig {
                dispatch_stall_limit: std::time::Duration::from_millis(150),
                ..RpcServerConfig::default()
            })
            .build();
        let created = DeferredOpCreated {
            op_id: plana::jsonrpc::deferred::DeferredOpRef::new_random(),
            expires_in: 60,
        };
        let reply = deferred_stalled_reply(&server, 1, FrameId::Number(2), "slow", created.clone());
        match reply {
            OutReply::Error(_id, error) => {
                assert_eq!(error.code, ext_error_codes::DISPATCH_STALLED);
                let data = error.data.expect("stall data");
                assert_eq!(data["stalled"], true);
                assert_eq!(data["op_id"], created.op_id.as_str());
                assert_eq!(data["limit_ms"], 150);
            }
            _ => panic!("expected an error reply"),
        }
        assert!(server.pending_ops().contains(created.op_id.as_str()));

        let plain = stalled_reply(&server, FrameId::Number(3));
        match plain {
            OutReply::Error(_id, error) => {
                assert_eq!(error.code, plana::jsonrpc::error_codes::INTERNAL_ERROR);
                assert_eq!(error.data.expect("stall data")["stalled"], true);
            }
            _ => panic!("expected an error reply"),
        }
    }

    #[test]
    fn expiry_math_saturates_instead_of_panicking() {
        assert!(expires_at_ms(0) > 0);
        assert!(expires_at_ms(1) > expires_at_ms(0));
        assert_eq!(expires_at_ms(u64::MAX), i64::MAX);
    }

    #[test]
    fn phase_violation_code_is_pinned() {
        assert_eq!(ext_error_codes::PHASE_VIOLATION, -32056);
        assert_eq!(ext_error_codes::DISPATCH_STALLED, -32051);
        assert_eq!(ext_error_codes::SERVICE_BUSY, -32050);
    }
}
