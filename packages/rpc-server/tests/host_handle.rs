//! A host that embeds the op registry behind its own WebSocket loop — no
//! `RpcServer` — gets a live push lane through `OutboundHandle::bounded`.
//!
//! Everything here drives the public surface only, the way such a host
//! would: the "client" is the bounded receiver the host drains, so a test
//! sees exactly the frames a client sees. The harness mirrors
//! `op_channel.rs` (`recv_json` / `recv_matching` / an idle check) with the
//! WebSocket replaced by that receiver.

use std::time::Duration;

use plana::jsonrpc::deferred::{DeferredOpOutcome, DeferredOpStatus, OPS_SETTLED_METHOD};
use plana::jsonrpc::wire::{Frame, OpPhase, WireMode};
use plana_rpc_server::{
    ConnectionCaps, DeferredOps, DeferredOpsError, Features, OpFrameError, OpLookup, OpOwner,
    OutboundHandle, PendingOps, Principal, WireMetrics,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

const OP: &str = "01912345-6789-7abc-8def-0123456789aa";

/// One host connection: the handle the registries push through, the lane
/// the host's writer task drains, and the metrics the host exposes.
struct HostLane {
    handle: OutboundHandle,
    rx: mpsc::Receiver<String>,
    metrics: WireMetrics,
    caps: ConnectionCaps,
}

fn host(capacity: usize, mode: WireMode, features: Features) -> HostLane {
    let (tx, rx) = mpsc::channel(capacity);
    let metrics = WireMetrics::default();
    let caps = ConnectionCaps::default();
    caps.merge(features);
    let handle = OutboundHandle::bounded(tx, mode, caps.clone(), metrics.clone());
    HostLane {
        handle,
        rx,
        metrics,
        caps,
    }
}

/// One frame off the lane, parsed (the `op_channel.rs` `recv_json`, over
/// the host's receiver instead of a socket).
async fn recv_json(rx: &mut mpsc::Receiver<String>) -> Value {
    let text = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("a frame within the window")
        .expect("the lane is open");
    serde_json::from_str(&text).expect("one JSON object per frame")
}

/// The first frame matching `predicate` (the `op_channel.rs` twin).
async fn recv_matching(
    rx: &mut mpsc::Receiver<String>,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let frame = tokio::time::timeout_at(deadline, recv_json(rx))
            .await
            .expect("a matching frame within the window");
        if predicate(&frame) {
            return frame;
        }
    }
}

/// Nothing is queued: `try_recv` answers `Empty`, not a frame.
fn assert_idle(rx: &mut mpsc::Receiver<String>) {
    assert!(
        matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "no frame is queued"
    );
}

/// ① Frames leave a host handle in push order, as the canonical kind frames
/// of the dialect the host declared — each one re-parses as a legal strict
/// frame, which is what the host's peer would do with it.
#[tokio::test]
async fn host_handle_delivers_frames_in_push_order() {
    let mut lane = host(8, WireMode::Strict, Features::OP);
    let frame = Frame::op(OP, OpPhase::Progress, 1, "work.run").with_params(json!({"n": 1}));

    lane.handle
        .push_event("chat.message", json!({"text": "first"}))
        .expect("enqueued");
    lane.handle.push_op_frame(&frame).expect("enqueued");
    lane.handle
        .push_event("chat.message", json!({"text": "third"}))
        .expect("enqueued");

    let first = recv_json(&mut lane.rx).await;
    assert_eq!(
        first,
        serde_json::to_value(Frame::event("chat.message", Some(json!({"text": "first"}))))
            .expect("serializes")
    );
    let second = recv_json(&mut lane.rx).await;
    assert_eq!(second, serde_json::to_value(&frame).expect("serializes"));
    let third = recv_json(&mut lane.rx).await;
    assert_eq!(third["params"]["text"], "third");
    assert_idle(&mut lane.rx);

    for frame in [first, second, third] {
        let parsed = Frame::parse_value(frame, WireMode::Strict).expect("a legal strict frame");
        assert!(!parsed.legacy && !parsed.ambiguous);
    }
    let snapshot = lane.metrics.snapshot();
    assert_eq!((snapshot.push_frames, snapshot.push_dropped), (3, 0));
}

/// ② A full host lane drops and counts instead of waiting: the first frame
/// fills a capacity-1 lane, the next is refused promptly, an advisory notice
/// is dropped yet answers `Ok`, every drop lands in the host's own
/// `push_dropped` (never in the hub's fan-out counter), and a writer that
/// went away is an error — never a hang, never a panic.
#[tokio::test]
async fn a_full_host_lane_drops_counts_and_never_blocks() {
    let mut lane = host(1, WireMode::Strict, Features::empty());
    lane.handle
        .push_event("chat.message", json!(1))
        .expect("the one slot");

    // MUT:b2-drop (drop-on-full): `try_send` → `blocking_send` in the host arm
    // of `offer` panics here ("cannot block the current thread from within a
    // runtime") — the lane must never wait for room.
    let reported = tokio::time::timeout(Duration::from_secs(5), async {
        assert!(
            lane.handle.push_event("chat.message", json!(2)).is_err(),
            "a full lane refuses the frame"
        );
        lane.handle
            .notify("chat.message", json!(3))
            .await
            .expect("advisory: a full lane still answers Ok");
        lane.handle
            .try_notify(OPS_SETTLED_METHOD, json!({"op_id": OP}))
            .expect("advisory: a full lane still answers Ok");
    })
    .await;
    assert!(reported.is_ok(), "a full host lane must not block");
    assert!(lane.rx.try_recv().is_ok(), "only the first frame was kept");
    assert_idle(&mut lane.rx);

    // MUT:b2-count (counting): dropping the `PushDropped` bump in `offer` reads
    // zero here; MUT:b2-metrics (constructor): a fresh `WireMetrics::default()`
    // inside `bounded` instead of the host's clone reads zero here too.
    let snapshot = lane.metrics.snapshot();
    assert_eq!((snapshot.push_frames, snapshot.push_dropped), (1, 3));
    assert_eq!(
        snapshot.subscription_dropped, 0,
        "the hub's fan-out counter is not a host lane's"
    );

    // The writer goes away: every push is an error, still counted, still
    // prompt. Only a full lane is advisory; a gone writer is not.
    let HostLane {
        handle,
        rx,
        metrics,
        ..
    } = lane;
    drop(rx);
    let reported = tokio::time::timeout(Duration::from_secs(5), async {
        assert!(handle.push_event("chat.message", json!(4)).is_err());
        assert!(
            handle.try_notify(OPS_SETTLED_METHOD, json!({})).is_err(),
            "a gone writer is an error, not an advisory drop"
        );
    })
    .await;
    assert!(reported.is_ok(), "a gone writer must not hang");
    let snapshot = metrics.snapshot();
    assert_eq!((snapshot.push_frames, snapshot.push_dropped), (1, 5));
}

/// What the registry and the deferred table answer once an op has been
/// settled through the dispatch path's `begin_with`.
struct Settled {
    op_id: String,
    first: Result<(), DeferredOpsError>,
    again: Result<(), DeferredOpsError>,
    outcome: Result<DeferredOpOutcome, DeferredOpsError>,
    lookup: Result<OpLookup, OpFrameError>,
}

async fn settle_once(
    deferred: &DeferredOps,
    registry: &PendingOps,
    origin: OutboundHandle,
    principal: &Principal,
) -> Settled {
    let (created, handle) = deferred
        .begin_with(
            "work.run",
            origin,
            OpOwner::new(principal.clone(), 7),
            Some(registry.clone()),
        )
        .expect("begun");
    let op_id = created.op_id.as_str().to_string();
    let first = handle.complete(json!({"done": true})).await;
    let again = handle.complete(json!({"twice": true})).await;
    let outcome = deferred.status(&created.op_id);
    let lookup = registry.lookup(&op_id, principal);
    Settled {
        op_id,
        first,
        again,
        outcome,
        lookup,
    }
}

/// ③ The same op flow answers identically whether the origin is the closed
/// handle or a host handle: one settlement, a second one refused, the
/// terminal frame emitted exactly once at seq 1, the outcome collectable.
/// Only the delivery differs — the closed handle has nowhere to put the
/// notice (nothing to observe, no hang), the host handle delivers the
/// terminal frame and then `ops.settled` to the lane, in that order.
#[tokio::test]
async fn settlement_on_a_host_lane_matches_the_closed_handle_flow() {
    let principal = Principal::anonymous();
    // MUT:b2-closed (closed()): keeping `closed()`'s receivers alive turns the
    // closed origin into a live one; the unit test
    // `a_closed_handle_reports_drops_instead_of_hanging` goes red there.
    let closed = settle_once(
        &DeferredOps::new(Default::default()),
        &PendingOps::with_max_entries(8),
        OutboundHandle::closed(),
        &principal,
    )
    .await;

    let deferred = DeferredOps::new(Default::default());
    let registry = PendingOps::with_max_entries(8);
    let mut lane = host(8, WireMode::Strict, Features::OP);
    let host = settle_once(&deferred, &registry, lane.handle.clone(), &principal).await;

    assert_eq!(host.first, Ok(()), "settled once");
    assert_eq!(host.first, closed.first);
    assert_eq!(
        host.again,
        Err(DeferredOpsError::Settled),
        "a second settlement is refused"
    );
    assert_eq!(host.again, closed.again);
    let outcome = host.outcome.expect("collectable");
    assert_eq!(outcome.status, DeferredOpStatus::Completed);
    assert_eq!(outcome.result, Some(json!({"done": true})));
    let closed_outcome = closed.outcome.expect("collectable");
    assert_eq!(closed_outcome.status, outcome.status);
    assert_eq!(closed_outcome.result, outcome.result);
    // The registry's channel state is the same on both; only the ids differ
    // (random per op). The terminal frame released the attachment and took
    // the one terminal seq.
    let lookup = host.lookup.expect("still queryable");
    let closed_lookup = closed.lookup.expect("still queryable");
    assert_eq!(lookup.state, closed_lookup.state, "the same channel state");
    assert_eq!(lookup.accepted.method, closed_lookup.accepted.method);
    assert_eq!(
        lookup.accepted.connection_id,
        closed_lookup.accepted.connection_id
    );
    assert!(!lookup.state.attached && lookup.state.terminal);
    assert_eq!(lookup.state.next_seq, 2, "one terminal frame, at seq 1");

    // Terminal frame first (authoritative), then the advisory notice.
    let done = recv_json(&mut lane.rx).await;
    assert_eq!(done["kind"], "op");
    assert_eq!(done["op_id"], host.op_id);
    assert_eq!(done["phase"], "done");
    assert_eq!(done["seq"], 1);
    assert_eq!(done["result"], json!({"done": true}));
    let settled = recv_json(&mut lane.rx).await;
    assert_eq!(settled["kind"], "event");
    assert_eq!(settled["method"], OPS_SETTLED_METHOD);
    assert_eq!(
        settled["params"],
        json!({"op_id": host.op_id, "status": "completed"})
    );
    assert_idle(&mut lane.rx);
}

/// ④ Attach and detach are registry operations that need no server. A host
/// handle attaches to an op begun without a connection (connection id 0 is
/// the not-yet-attached shape), its frames then arrive with the seq the
/// registry assigned, a stranger is refused as unknown, and detach stops
/// delivery while the op stays collectable.
#[tokio::test]
async fn attach_and_detach_work_on_a_host_handle() {
    let deferred = DeferredOps::new(Default::default());
    let registry = PendingOps::with_max_entries(8);
    let owner = Principal::anonymous();
    let stranger = Principal::new("someone-else");
    let mut lane = host(8, WireMode::Strict, Features::OP);

    // Begun without a connection: nothing is attached, so nothing is pushed.
    let (created, handle) = deferred
        .begin_with(
            "work.run",
            lane.handle.clone(),
            OpOwner::new(owner.clone(), 0),
            Some(registry.clone()),
        )
        .expect("begun");
    let op_id = created.op_id.as_str().to_string();
    assert!(matches!(
        handle.progress(None),
        Err(DeferredOpsError::Unavailable)
    ));

    // Ownership is proven by the registry before anything moves (the
    // `op.attach` order: lookup, rebind, attach).
    assert_eq!(
        registry.attach(&op_id, &stranger, 9, lane.handle.clone()),
        Err(OpFrameError::Unknown)
    );
    assert!(
        !registry
            .lookup(&op_id, &owner)
            .expect("live")
            .state
            .attached
    );

    let attached = registry
        .attach(&op_id, &owner, 42, lane.handle.clone())
        .expect("attached");
    assert_eq!(attached.accepted.connection_id, 42);
    assert!(attached.state.attached);
    deferred
        .rebind(&created.op_id, lane.handle.clone())
        .expect("the notice follows the attachment");
    assert_eq!(handle.progress(Some(json!({"n": 1}))).expect("pushed"), 1);
    let progress = recv_matching(&mut lane.rx, |frame| frame["phase"] == "progress").await;
    assert_eq!(progress["kind"], "op");
    assert_eq!(progress["op_id"], op_id);
    assert_eq!(progress["seq"], 1);

    // Settled on the attached lane: the terminal frame, then `ops.settled`.
    handle.complete(json!({"ok": true})).await.expect("settled");
    let done = recv_matching(&mut lane.rx, |frame| frame["phase"] == "done").await;
    assert_eq!(done["seq"], 2);
    assert_eq!(done["result"], json!({"ok": true}));
    let settled = recv_matching(&mut lane.rx, |frame| frame["method"] == OPS_SETTLED_METHOD).await;
    assert_eq!(settled["params"]["op_id"], op_id);
    assert_idle(&mut lane.rx);

    // Detach: delivery stops, the op stays collectable.
    let (created, handle) = deferred
        .begin_with(
            "work.run",
            lane.handle.clone(),
            OpOwner::new(owner.clone(), 42),
            Some(registry.clone()),
        )
        .expect("begun");
    let op_id = created.op_id.as_str().to_string();
    assert_eq!(handle.progress(None).expect("attached at begin"), 1);
    let _ = recv_json(&mut lane.rx).await;
    let detached = registry.detach(&op_id, &owner).expect("detached");
    assert!(!detached.state.attached);
    assert!(matches!(
        handle.progress(None),
        Err(DeferredOpsError::Unavailable)
    ));
    assert_idle(&mut lane.rx);
    assert!(
        deferred.status(&created.op_id).is_ok(),
        "collectable after detach"
    );
}

/// The handle speaks the dialect and the features the host passed in: legacy
/// emits notifications without `kind`, strict emits kind frames, and dual
/// emits `kind` only once the peer declared it — including a declaration
/// merged after the handle was built, because the caps are shared. A
/// server-initiated call needs `reverse-call` the same way.
#[tokio::test]
async fn a_host_handle_follows_its_wire_mode_and_declared_features() {
    let mut legacy = host(4, WireMode::Legacy, Features::empty());
    legacy
        .handle
        .push_event("chat.message", json!(1))
        .expect("enqueued");
    assert_eq!(
        recv_json(&mut legacy.rx).await,
        json!({"jsonrpc": "2.0", "method": "chat.message", "params": 1}),
        "the legacy shape carries no kind"
    );

    // MUT:b2-mode (wire_mode): `bounded` falling back to `WireMode::Legacy`
    // strips the kind from this strict frame.
    let mut strict = host(4, WireMode::Strict, Features::empty());
    strict
        .handle
        .push_event("chat.message", json!(1))
        .expect("enqueued");
    assert_eq!(
        recv_json(&mut strict.rx).await,
        serde_json::to_value(Frame::event("chat.message", Some(json!(1)))).expect("serializes")
    );

    // MUT:b2-caps (caps): `bounded` keeping a fresh `ConnectionCaps::default()`
    // instead of the host's leaves both pushes below in the legacy shape.
    let mut dual = host(4, WireMode::Dual, Features::empty());
    dual.handle
        .push_event("chat.message", json!(1))
        .expect("enqueued");
    assert_eq!(
        recv_json(&mut dual.rx).await,
        json!({"jsonrpc": "2.0", "method": "chat.message", "params": 1}),
        "dual without a declared kind speaks the legacy shape"
    );
    assert!(dual.handle.call("client.pong", None).is_err());

    // The host's own handshake completes after the handle exists.
    dual.caps
        .merge(Features::KIND.union(Features::REVERSE_CALL));
    dual.handle
        .push_event("chat.message", json!(2))
        .expect("enqueued");
    let kind = recv_json(&mut dual.rx).await;
    assert_eq!(kind["kind"], "event");
    let (call_id, reply) = dual
        .handle
        .call("client.pong", None)
        .expect("reverse-call declared");
    let call = recv_json(&mut dual.rx).await;
    assert_eq!(call["kind"], "call");
    assert_eq!(call["id"], call_id);
    assert_eq!(call["method"], "client.pong");
    // Nothing on a host resolves the pairing (no read loop): abandon it here.
    drop(reply);
    assert_idle(&mut dual.rx);
}
