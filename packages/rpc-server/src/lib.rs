//! Production-grade strict WebSocket JSON-RPC 2.0 server for the PLANA
//! service profile.
//!
//! This crate turns the minimal [`plana::jsonrpc::rpc_router`] skeleton into
//! the server shape the celestia fleet has converged on (evernight host
//! agent `/ws`, shittim-chest WS bridge hardening):
//!
//! - **Strict request/response semantics** — one JSON-RPC object per text
//!   frame, `id` correlated by the caller. Notifications are honored for the
//!   heartbeat service only; client-initiated notification handlers and
//!   batch inputs are rejected by the profile (see `docs/en/rpc/service-profile.md`).
//! - **Three-lane writer** — responses ride a bounded reply lane, events and op
//!   frames ride a bounded push lane that drops and counts on overflow (it can
//!   never block the reply path), and heartbeat acks ride an unbounded control
//!   lane drained first by a biased `select!`.
//! - **Wire negotiation** — a peer declares its capabilities with
//!   `rpc.negotiate` (feature names, never a version bump); `dual` emits `kind`
//!   frames only to peers that declared the `kind` feature, `strict` requires
//!   `kind`, `legacy` always answers the old shape. Inbound `event` / `op`
//!   frames are gated on the declared `client-events` / `op` features.
//! - **Dispatch stall watchdog** — a handler that exceeds
//!   [`RpcServerConfig::dispatch_stall_limit`] is cancelled and answered
//!   with a structured stall error instead of holding the connection
//!   hostage. Handlers MUST therefore be cancellation-safe.
//! - **Deferred operations** — a first-class primitive for handlers whose
//!   upstream cannot be bounded in seconds: answer immediately with an
//!   opaque op ref plus its validity window, settle later, and talk to the
//!   client over the op channel. The built-in `op.status` / `op.cancel` /
//!   `op.attach` / `op.detach` methods are backed by the authoritative
//!   [`PendingOps`] registry ([`DeferredOps`] owns the outcome payload);
//!   `ops.result` / `ops.cancel` remain as the legacy aliases.
//! - **Connection admission** — a semaphore caps concurrent connections;
//!   upgrades beyond the cap are refused before the WebSocket handshake.
//! - **Broadcast event hub** (`.event_fanout(true)`, off by default) —
//!   `event.subscribe` / `event.unsubscribe` join named topics, and
//!   [`BroadcastHub::publish`] fans a frame out to every subscriber on its push
//!   lane: a full lane drops and counts, so a publisher is never blocked. The
//!   handshake advertises `event-fanout` only when the hub is mounted, and a
//!   connection's subscriptions are released when it closes.
//! - **Per-connection auth + per-request guard** — the auth hook runs once
//!   at upgrade time (HTTP 401 on failure), the guard runs before every
//!   dispatch (JSON-RPC `-32005`-style error on failure).
//! - **HTTP POST fallback** — the same method map is mounted for plain
//!   HTTP POST on the same path, matching `@celestia-island/plana-rpc-client`'s
//!   degraded transport. Handler-initiated notifications are dropped on
//!   this transport.
//!
//! The profile this crate implements is the open protocol surface: any
//! party can build a compatible server on top of it, and hosted celestia
//! services (e.g. gateway.celestia.world) are reference deployments.
//!
//! # Latency policy: the dispatch stall limit is a liveness guard, never an
//! # upstream budget
//!
//! [`RpcServerConfig::dispatch_stall_limit`] (default 8s) exists to kill a
//! wedged or runaway dispatch and keep a connection responsive. It is **not**
//! a statement about how long an upstream may take, and it is not the knob to
//! turn when an upstream is slower than it:
//!
//! - **Any handler whose upstream can exceed the stall limit must answer with
//!   a deferred operation** — an op ref plus `expires_in`, returned
//!   immediately — and settle the real outcome later through [`DeferredOps`]
//!   (`RpcRequestCtx::defer` for the whole pattern in one call). Answering a
//!   caller with a stall error while its request was actually in flight is a
//!   protocol failure, not backpressure. (A request that stalls **after**
//!   deferring answers `-32051` + `data.stalled=true` + the op handle it can
//!   still collect; a request that stalls without deferring keeps `-32603` +
//!   `data.stalled=true`, the negative control.)
//! - **Canonical cases**: payment / settlement requests, provider callbacks,
//!   and LLM calls. Anything metered, billed or otherwise state-changing on
//!   the upstream is a canonical case *even if it usually returns fast* —
//!   because a stall during a state-changing call means the upstream can
//!   complete **after** the dispatch was cancelled: money or quota spent with
//!   nothing returned to the caller. Deferring removes that class of loss.
//! - **Client-facing ids are valid for 10–30 minutes** (default 30, the band
//!   published in `plana::jsonrpc::deferred`), measured from creation so a
//!   client that reconnects inside the window still collects.
//! - **Do not raise the stall limit to accommodate a slow upstream.** It is
//!   per-dispatch liveness; a larger value just makes a wedged handler hold a
//!   connection (and the client's ack window) hostage for longer.
//!
//! Anything that fits comfortably inside the stall limit — a database read, a
//! cache lookup, an in-process computation — stays on the normal dispatch
//! path; deferring is for latency you do not own.

pub mod auth;
pub mod close_codes;
pub mod config;
pub mod connection;
pub mod deferred;
pub mod hub;
pub mod server;
pub mod wire;

pub use auth::{AuthContext, ConnectionAuthFn, Principal, PrincipalFn, RequestGuardFn};
pub use close_codes::{
    HEARTBEAT_ACK_METHOD, HEARTBEAT_METHOD, IDLE_TIMEOUT, INTERNAL_ERROR, NORMAL, POLICY_VIOLATION,
    UNSUPPORTED_DATA,
};
pub use config::{
    parse_wire_mode, ConfigError, RpcServerConfig, PUSH_LANE_CAPACITY_DEFAULT,
    PUSH_LANE_CAPACITY_ENV, WIRE_MODE_ENV,
};
pub use connection::{CallReply, LaneClosed, OutboundHandle};
pub use deferred::{
    DeferredOps, DeferredOpsConfig, DeferredOpsError, OpHandle, OpInput, DEFAULT_MAX_OP_INPUT_BYTES,
};
pub use hub::{
    BroadcastHub, EventTopicParams, HubError, PublishReport, DEFAULT_MAX_TOPICS_PER_CONNECTION,
    EVENT_SUBSCRIBE_METHOD, EVENT_UNSUBSCRIBE_METHOD, MAX_TOPIC_LEN,
};
pub use server::{
    ext_error_codes, ClientEvent, ClientEventFn, RpcRequestCtx, RpcServer, RpcServerBuilder,
    ServerHandlerFn,
};
pub use wire::{
    AcceptedOp, ConnectionCaps, Features, OpChannelState, OpFrameError, OpLookup, OpOwner,
    PendingOps, WireMetrics, WireMetricsSnapshot, NEGOTIATE_METHOD, OP_ATTACH_METHOD,
    OP_CANCEL_METHOD, OP_DETACH_METHOD, OP_STATUS_METHOD, PROTOCOL_VERSION, SERVER_FEATURES,
};

/// Protocol constants shared by servers built on this crate.
pub mod protocol {
    pub use crate::close_codes::{
        HEARTBEAT_ACK_METHOD, HEARTBEAT_METHOD, IDLE_TIMEOUT, INTERNAL_ERROR, NORMAL,
        POLICY_VIOLATION, UNSUPPORTED_DATA,
    };
    pub use crate::server::ext_error_codes;

    /// The authoritative op methods of the service profile.
    pub use crate::wire::{OP_ATTACH_METHOD, OP_CANCEL_METHOD, OP_DETACH_METHOD, OP_STATUS_METHOD};
    pub use plana::jsonrpc::deferred::{
        DeferredOpCreated, DeferredOpOutcome, DeferredOpRef, DeferredOpSettledParams,
        DeferredOpStatus, OpsCancelResult,
    };
    /// Deferred-operation methods served by this crate, re-exported so a
    /// client-side consumer can name them without depending on the wire
    /// crate directly.
    pub use plana::jsonrpc::deferred::{
        DEFAULT_CLIENT_TTL_SECS, MAX_CLIENT_TTL_SECS, MIN_CLIENT_TTL_SECS, OPS_CANCEL_METHOD,
        OPS_RESULT_METHOD, OPS_SETTLED_METHOD,
    };
    /// The wire types the methods above take and return, and the error type
    /// every handler answers with — re-exported so a consumer names the SAME
    /// Rust type this crate was built against instead of deserialising across
    /// a second copy of the wire crate (entelecheia's `bridge<T>` ask).
    pub use plana::jsonrpc::{error_codes, JsonRpcError};
}

/// Every re-exported type is proven to be the SAME Rust type this crate was
/// built against, not a look-alike that serialises identically. Where a public
/// signature takes or returns the type, it is driven through that signature.
/// `DeferredOpSettledParams` has no such signature (it is built inside
/// `apply_settlement` and serialised into the `ops.settled` notice), so it is
/// pinned by CONSTRUCTION instead: the literal is typed by the re-export and
/// then assigned to plana's own type, which a look-alike cannot satisfy.
///
/// Do not simplify any of these to a bare `let _: Option<T> = None;` — that
/// compiles for ANY `T`, so it asserts nothing and passes against a twin.
#[test]
fn protocol_re_exports_are_the_handler_types() {
    // The error flows out of a handler: the signature types it, so a twin
    // would fail to compile at `Err(error)`.
    let handler: ServerHandlerFn = std::sync::Arc::new(|_ctx| {
        Box::pin(async {
            let error: protocol::JsonRpcError =
                protocol::JsonRpcError::new(protocol::error_codes::INTERNAL_ERROR, "probe");
            Err(error)
        })
    });
    let _: &ServerHandlerFn = &handler;

    // The deferred types flow through the registry's own signatures.
    let ops = DeferredOps::new(DeferredOpsConfig::default());
    let (created, handle): (protocol::DeferredOpCreated, _) = ops
        .begin("pin.probe", OutboundHandle::closed())
        .expect("begin");
    let op: protocol::DeferredOpRef = created.op_id.clone();
    // The handle's own accessor returns the same reference type.
    let _: &protocol::DeferredOpRef = handle.op_ref();
    let outcome: protocol::DeferredOpOutcome = ops.status(&op).expect("status");
    // `status` is a field of the outcome, so a twin would not typecheck here.
    let _: protocol::DeferredOpStatus = outcome.status;
    let _: Result<protocol::OpsCancelResult, _> = ops.cancel(&op);

    // No public signature takes or returns it, so prove it by construction:
    // the literal is typed by the re-export, then assigned to plana's own type
    // — a look-alike fails on both the field shapes and the type itself.
    let notice = protocol::DeferredOpSettledParams {
        op_id: protocol::DeferredOpRef::new_random(),
        status: protocol::DeferredOpStatus::Pending,
    };
    let _: plana::jsonrpc::deferred::DeferredOpSettledParams = notice;
}
