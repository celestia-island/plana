//! The three fixed transport functions as Tauri commands/events.
//!
//! `bridge_call` is THE request/response function; `bridge_send` is the
//! one-way lane (events and op frames); `bridge_event` is the
//! backend→webview notification lane (emitted on the app handle with
//! that name, payload `{method, params}`). The webview side ships in
//! `@celestia-island/plana-rpc-client` (TS) as a matching client over
//! Tauri v2's global bridge — apps never invent another transport
//! surface.

use std::sync::Arc;

use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State};

use plana::jsonrpc::Frame;
use plana_rpc_client::relay::Route;
use plana_rpc_client::relay::edge::{
    EdgeFarEnd, EdgeFrame, EdgeTransport, MemoryTransport, ONE_WAY_LANE,
};
use plana_rpc_client::relay::hops::{HopGuard, RelayContext};
use plana_rpc_client::relay::host::{BridgeError, BridgeOutcome, RelayHost, RpcSink};
use plana_rpc_client::relay::proxy::{self, ProxyConfig, ProxyDecision};

use crate::battery::BatteryHooks;

/// Managed state every relay Tauri app installs once at setup.
pub struct RelayState {
    pub host: std::sync::RwLock<RelayHost>,
    pub sink: Arc<dyn RpcSink>,
    pub guard: HopGuard,
    /// The far end `bridge_send` hands one-way frames to. The default
    /// adapter accepts them; an app that forwards events and op frames
    /// upstream installs its own with [`RelayState::with_edge_far_end`].
    edge: Arc<dyn EdgeFarEnd>,
}

impl RelayState {
    pub fn new(host: RelayHost, sink: Arc<dyn RpcSink>) -> Self {
        Self {
            host: std::sync::RwLock::new(host),
            sink,
            guard: HopGuard::default(),
            edge: Arc::new(RelayEdge),
        }
    }

    /// Install the far end the one-way lane delivers to.
    pub fn with_edge_far_end(mut self, far_end: Arc<dyn EdgeFarEnd>) -> Self {
        self.edge = far_end;
        self
    }

    /// The edge channel of this host: the profile's own transport, so
    /// `bridge_send` runs the lane check the contract defines rather than
    /// a copy that could drift.
    fn edge_channel(&self) -> MemoryTransport {
        MemoryTransport::new(Arc::clone(&self.edge))
    }
}

/// Tauri-backed battery hooks: window controls ride the app handle's
/// main webview window; proxy persistence delegates to closures so the
/// app keeps its own storage layer.
/// Persistence closure for the proxy override (the app's storage layer).
pub type ProxyStore = Arc<dyn Fn(Option<&ProxyConfig>) -> Result<(), String> + Send + Sync>;
/// Load closure returning the persisted proxy override, if any.
pub type ProxyLoad = Arc<dyn Fn() -> Option<ProxyConfig> + Send + Sync>;

pub struct TauriHooks {
    pub app: AppHandle,
    pub proxy_store: ProxyStore,
    pub proxy_load: ProxyLoad,
}

impl BatteryHooks for TauriHooks {
    fn persist_proxy(&self, config: Option<&ProxyConfig>) -> Result<(), String> {
        (self.proxy_store)(config)
    }

    fn proxy_decision(&self) -> ProxyDecision {
        proxy::resolve((self.proxy_load)().as_ref())
    }

    fn window_minimize(&self) -> Result<(), String> {
        self.main_window(|w| w.minimize().map_err(|e| e.to_string()))
    }

    fn window_maximize_toggle(&self) -> Result<(), String> {
        self.main_window(|w| {
            if w.is_maximized().unwrap_or(false) {
                w.unmaximize()
            } else {
                w.maximize()
            }
            .map_err(|e| e.to_string())
        })
    }

    fn window_close(&self) -> Result<(), String> {
        self.main_window(|w| w.close().map_err(|e| e.to_string()))
    }

    fn window_state(&self) -> Result<Value, String> {
        self.main_window(|w| {
            Ok(serde_json::json!({
                "label": w.label(),
                "maximized": w.is_maximized().unwrap_or(false),
            }))
        })
    }
}

impl TauriHooks {
    fn main_window<T>(
        &self,
        f: impl FnOnce(&tauri::WebviewWindow) -> Result<T, String>,
    ) -> Result<T, String> {
        let window = self
            .app
            .get_webview_window("main")
            .ok_or("main webview window not found")?;
        f(&window)
    }
}

/// The one request/response bridge function. Everything the webview can
/// ask of the backend — system control AND forwarded service calls —
/// rides this single Tauri command.
#[tauri::command]
pub async fn bridge_call(
    state: State<'_, RelayState>,
    method: String,
    params: Option<Value>,
    relay: Option<RelayContext>,
) -> Result<Value, String> {
    let context = relay.unwrap_or_default();
    // Snapshot the host (cheap: Arc handlers) so no lock is held across
    // the await — a concurrently-running relay.fwd.map write would
    // otherwise deadlock against a held read guard.
    let host = state.host.read().expect("relay host poisoned").clone();
    admit_hop(&state.guard, &host, Some(&method), &context)?;
    dispatch_dyn(&host, state.sink.as_ref(), &method, params)
        .await
        .map(|outcome| match outcome {
            BridgeOutcome::Local(v) | BridgeOutcome::Forwarded { result: v, .. } => v,
        })
        .map_err(|e| e.to_string())
}

/// Dispatch through the trait object (the generic host API wants `Sized`;
/// one monomorphization over the dyn adapter closes the gap).
async fn dispatch_dyn(
    host: &RelayHost,
    sink: &dyn RpcSink,
    method: &str,
    params: Option<Value>,
) -> Result<BridgeOutcome, BridgeError> {
    host.dispatch(&DynSink(sink), method, params).await
}

struct DynSink<'a>(&'a dyn RpcSink);

impl RpcSink for DynSink<'_> {
    fn call(
        &self,
        endpoint: &str,
        method: &str,
        params: Option<Value>,
    ) -> futures::future::BoxFuture<'_, Result<Value, BridgeError>> {
        self.0.call(endpoint, method, params)
    }
}

/// The one-way bridge function: hand a whole wire frame — an `event`, or
/// an `op` frame in any phase that is not a reply — to the far end.
/// Request/response traffic (`call` / `reply`) belongs on `bridge_call`
/// and is refused here, exactly as `EdgeTransport::send` refuses it.
///
/// The payload is `{ frame: <whole wire frame> }`: the same argument shape
/// `bridge_call` takes, so the webview adapter never reshapes a frame to
/// cross the bridge. A refusal rejects with the JSON-RPC error shape
/// ([`error_payload`], [`frame_error_payload`]) rather than a bare string,
/// so the webview client can tell a lane mistake from a malformed frame.
#[tauri::command]
pub async fn bridge_send(state: State<'_, RelayState>, frame: Value) -> Result<Value, Value> {
    deliver_one_way(&state, frame).await
}

/// The body of [`bridge_send`], separate from the Tauri argument plumbing so
/// a test drives the same parse, admission and delivery the command runs —
/// not a second copy of them.
async fn deliver_one_way(state: &RelayState, frame: Value) -> Result<Value, Value> {
    let edge = EdgeFrame::from_value(frame).map_err(|error| frame_error_payload(&error))?;
    // The lane verdict is the contract's, never a copy of it: a hand-written
    // check here is what drifted from the contract's wording before. The
    // lane is settled BEFORE the hop guard so that one programming mistake —
    // handing a `call` to the one-way function — always answers with the
    // same code, whatever hops the frame carries: `-32600` says "wrong
    // lane, fix the caller", `-32603` says "loop, look at the network", and
    // the caller must not be sent to look at the network for its own bug.
    refuse_other_lane(&edge).await?;
    admit_hop_only(&edge, state)?;
    state
        .edge_channel()
        .send(edge)
        .await
        .map_err(|error| error_payload(&error))?;
    Ok(Value::Null)
}

/// Settle the lane with the contract itself: a `MemoryTransport` over the
/// default one-way far end answers `send` with exactly the refusal
/// `EdgeTransport::send` prescribes, so the wording and the code come from
/// one place. Nothing is delivered here: a refused frame never reaches the
/// far end, and an admitted one is only checked — delivery comes after the
/// hop guard.
async fn refuse_other_lane(frame: &EdgeFrame) -> Result<(), Value> {
    let channel = MemoryTransport::new(Arc::new(RelayEdge));
    channel
        .send(frame.clone())
        .await
        .map_err(|error| error_payload(&error))
}

/// The hop guard, which the channel cannot decide for us.
fn admit_hop_only(frame: &EdgeFrame, state: &RelayState) -> Result<(), Value> {
    let host = state.host.read().expect("relay host poisoned").clone();
    admit_hop(
        &state.guard,
        &host,
        frame.frame.method.as_deref(),
        &frame.relay_context(),
    )
    .map_err(|detail| {
        serde_json::json!({
            "code": -32603,
            "message": detail,
        })
    })
}

/// The loop guard as both bridge functions apply it: it fires before any
/// forward, and a frame the edge itself originated (no matching route) is
/// always admissible. The error is the guard's own message, unwrapped, so
/// the request/response lane keeps handing the webview exactly the wording
/// it always has.
fn admit_hop(
    guard: &HopGuard,
    host: &RelayHost,
    method: Option<&str>,
    context: &RelayContext,
) -> Result<(), String> {
    let forwarded =
        method.is_some_and(|m| matches!(host.forwarding_table().route(m), Route::Forward(_)));
    if !forwarded {
        return Ok(());
    }
    guard.admit(context)
}

/// A far end with no upstream wired: it accepts the one-way frames the lane
/// admits and does nothing further with them. An app that forwards events
/// and op frames upstream installs its own
/// ([`RelayState::with_edge_far_end`]); leaving this one in place is the
/// honest description of a host whose relay has no one-way route yet.
pub struct RelayEdge;

impl EdgeFarEnd for RelayEdge {
    fn call(&self, frame: EdgeFrame) -> futures::future::BoxFuture<'_, Result<Frame, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::WrongLane {
                kind: frame.frame.kind.to_string(),
                lane: ONE_WAY_LANE,
            })
        })
    }

    fn send(&self, _frame: EdgeFrame) -> futures::future::BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Emit one notification onto the `bridge_event` lane.
pub fn emit_event(app: &AppHandle, method: &str, params: Option<Value>) {
    let _ = app.emit(
        "bridge_event",
        serde_json::json!({ "method": method, "params": params }),
    );
}

/// Map a dispatch failure to the standard JSON-RPC error shape the
/// webview client expects (kept public for adapters that answer over a
/// different edge transport).
///
/// A frame the bridge refused does not fit `-32601`: the method was found
/// fine, so the code follows the wire rules' invalid-frame family
/// (`-32600`), while a failure the host reported as local or forwarded
/// traffic is `-32603`. A frame that never parsed does not come through
/// here at all: [`frame_error_payload`] carries the code and the
/// machine-readable reason `FrameError` prescribes.
pub fn error_payload(error: &BridgeError) -> Value {
    let code = match error {
        BridgeError::MethodNotFound(_) | BridgeError::NoConnection(_) => -32601,
        BridgeError::WrongLane { .. } | BridgeError::Uncorrelated { .. } => -32600,
        BridgeError::Local(..) | BridgeError::Forward { .. } => -32603,
    };
    serde_json::json!({
        "code": code,
        "message": error.to_string(),
    })
}

/// The same shape for a frame the wire rules rejected: the code is the one
/// `FrameError` prescribes and `data.reason` carries the machine-readable
/// reason (`missing_kind`, `id_missing`, …), exactly as a server answers.
pub fn frame_error_payload(error: &plana::jsonrpc::FrameError) -> Value {
    let jsonrpc = error.to_jsonrpc_error();
    serde_json::json!({
        "code": jsonrpc.code,
        "message": error.to_string(),
        "data": jsonrpc.data,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::future::BoxFuture;
    use plana::jsonrpc::{FrameError, FrameReason, OpPhase, WireKind};
    use plana_rpc_client::relay::edge::{EdgeFarEnd, EdgeFrame};
    use serde_json::json;

    use super::*;

    const CALL_ID: &str = "0193f0c2-1111-7abc-8def-0123456789ab";
    const OP_ID: &str = "b4e1c2d3-4567-4abc-8def-012345678901";
    /// What the lane says about a `call` handed to the one-way function: the
    /// lane it ARRIVED on, which is the one-way lane, not the one it wanted.
    const ONE_WAY_REFUSAL: &str =
        "a frame of kind call arrived on the one-way lane but belongs on the other one";

    /// The far end `bridge_send` reaches: it records what arrived. The rules
    /// it enforces are the edge channel's, so this holds exactly the frames
    /// the contract let through.
    #[derive(Default)]
    struct RecordingFarEnd {
        seen: Mutex<Vec<EdgeFrame>>,
    }

    impl RecordingFarEnd {
        fn seen(&self) -> Vec<EdgeFrame> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl EdgeFarEnd for RecordingFarEnd {
        fn call(&self, _frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>> {
            Box::pin(async { Ok(Frame::reply(CALL_ID, json!({}))) })
        }

        fn send(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>> {
            self.seen.lock().unwrap().push(frame);
            Box::pin(async { Ok(()) })
        }
    }

    struct NoSink;

    impl RpcSink for NoSink {
        fn call(
            &self,
            _endpoint: &str,
            _method: &str,
            _params: Option<Value>,
        ) -> BoxFuture<'_, Result<Value, BridgeError>> {
            Box::pin(async { Err(BridgeError::NoConnection("none".into())) })
        }
    }

    fn state_with_far() -> (RelayState, Arc<RecordingFarEnd>) {
        let far = Arc::new(RecordingFarEnd::default());
        let state = RelayState::new(RelayHost::new(), Arc::new(NoSink))
            .with_edge_far_end(Arc::clone(&far) as Arc<dyn EdgeFarEnd>);
        (state, far)
    }

    /// Run the command body — the same parse, admission and delivery the
    /// `bridge_send` command performs.
    fn send_frame(state: &RelayState, frame: Value) -> Result<(), Value> {
        futures::executor::block_on(deliver_one_way(state, frame)).map(|_| ())
    }

    /// The readable half of a refusal (the payload is JSON-RPC shaped).
    fn message(payload: &Value) -> &str {
        payload["message"]
            .as_str()
            .expect("an error carries a message")
    }

    /// ① An `event` frame is one-way traffic: `bridge_send` accepts it and
    /// the far end receives it member for member. A bridge without the
    /// command fails before it reaches the far end at all.
    #[test]
    fn an_event_frame_reaches_the_far_end() {
        let (state, far) = state_with_far();
        let frame = json!({
            "jsonrpc": "2.0",
            "kind": "event",
            "method": "Sync.AgentPatch",
            "params": { "a": 1 }
        });

        send_frame(&state, frame.clone()).expect("an event rides the one-way lane");

        let seen = far.seen();
        assert_eq!(seen.len(), 1, "one frame, one delivery");
        assert_eq!(seen[0].frame.kind, WireKind::Event);
        assert_eq!(seen[0].frame.method.as_deref(), Some("Sync.AgentPatch"));
        assert_eq!(seen[0].frame.params, Some(json!({ "a": 1 })));
        assert_eq!(
            seen[0],
            EdgeFrame::from_value(frame).expect("the frame is legal"),
            "the frame crossed unchanged"
        );
    }

    /// ② Op frames are one-way traffic too, at the phases an edge
    /// originates — the handle (`op_id` / `seq` / `ref`) survives.
    #[test]
    fn op_frames_reach_the_far_end_with_their_handle() {
        let (state, far) = state_with_far();
        let progress = json!({
            "jsonrpc": "2.0",
            "kind": "op",
            "op_id": OP_ID,
            "phase": "progress",
            "seq": 1,
            "method": "rescue.diagnose",
            "params": { "step": 1 }
        });
        let answer = json!({
            "jsonrpc": "2.0",
            "kind": "op",
            "op_id": OP_ID,
            "phase": "answer",
            "seq": 4,
            "ref": 2,
            "method": "rescue.diagnose",
            "params": { "answer": "yes" }
        });

        send_frame(&state, progress).expect("progress is client-originated");
        send_frame(&state, answer).expect("answer is client-originated");

        let seen = far.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].frame.kind, WireKind::Op);
        assert_eq!(seen[0].frame.op_id.as_deref(), Some(OP_ID));
        assert_eq!(seen[0].frame.phase, Some(OpPhase::Progress));
        assert_eq!(seen[0].frame.seq, Some(1));
        assert_eq!(seen[1].frame.phase, Some(OpPhase::Answer));
        assert_eq!(seen[1].frame.seq, Some(4));
        assert_eq!(seen[1].frame.r#ref, Some(2), "the ask handle survives");
    }

    /// ③ A `call` belongs on `bridge_call`: `bridge_send` refuses it and
    /// names the lane it arrived on, exactly as `EdgeTransport::send` does.
    /// A bridge that forwards it anyway hands the far end a request nothing
    /// will ever answer.
    #[test]
    fn a_call_frame_is_refused_and_names_the_lane() {
        let (state, far) = state_with_far();
        let call = json!({
            "jsonrpc": "2.0",
            "kind": "call",
            "id": CALL_ID,
            "method": "enrollment.mint"
        });

        let error = send_frame(&state, call).expect_err("a call is not one-way traffic");
        assert_eq!(
            error["code"],
            json!(-32600),
            "a lane refusal is an invalid request"
        );
        assert_eq!(message(&error), ONE_WAY_REFUSAL);
        assert!(
            message(&error).contains(ONE_WAY_LANE),
            "the lane named is the one it arrived on, not the one it was going to"
        );
        assert!(
            far.seen().is_empty(),
            "a refused frame never reaches the far end"
        );

        let reply = json!({
            "jsonrpc": "2.0",
            "kind": "reply",
            "id": CALL_ID,
            "result": { "ok": true }
        });
        let error = send_frame(&state, reply).expect_err("a reply is not one-way traffic");
        assert!(
            message(&error).contains("kind reply"),
            "unexpected error: {error}"
        );
        assert!(far.seen().is_empty());
    }

    /// ④ The lane rule does not replace the wire rules: a payload that names
    /// no kind is refused by the parser, carrying the reason the wire
    /// vocabulary uses.
    #[test]
    fn a_frame_without_a_kind_is_refused_by_the_wire_rules() {
        let (state, far) = state_with_far();
        let legacy = json!({ "jsonrpc": "2.0", "id": CALL_ID, "method": "enrollment.mint" });

        let error = send_frame(&state, legacy).expect_err("no kind is not a frame");
        let expected = FrameError::new(FrameReason::MissingKind, "strict mode requires kind");
        assert_eq!(error["code"], json!(-32600));
        assert_eq!(message(&error), expected.to_string());
        assert_eq!(error["data"]["reason"], json!("missing_kind")); // the wire vocabulary
        assert!(far.seen().is_empty());
    }

    /// ⑤ The loop guard reaches the one-way lane too: an `op` frame already
    /// at the hop limit is refused before the far end sees it, and any other
    /// frame (no forwarding route) passes no matter how many hops it holds.
    /// A one-way path that skipped the guard would let a frame circulate.
    #[test]
    fn the_hop_guard_refuses_a_looping_op_frame() {
        let far = Arc::new(RecordingFarEnd::default());
        let mut host = RelayHost::new();
        host.forwarding_table_mut()
            .allow("rescue", "gateway")
            .expect("a routable namespace");
        let state = RelayState::new(host, Arc::new(NoSink))
            .with_edge_far_end(Arc::clone(&far) as Arc<dyn EdgeFarEnd>);

        let looping = json!({
            "jsonrpc": "2.0",
            "kind": "op",
            "op_id": OP_ID,
            "phase": "progress",
            "seq": 1,
            "method": "rescue.diagnose",
            "relay": { "hops": state.guard.max_hops }
        });
        let error = send_frame(&state, looping).expect_err("the hop limit refuses it");
        assert!(
            message(&error).contains("hop limit"),
            "unexpected error: {error}"
        );
        assert!(
            far.seen().is_empty(),
            "a refused frame never reaches the far end"
        );

        // Below the limit it travels; an unrouted frame is never guarded.
        let admitted = json!({
            "jsonrpc": "2.0",
            "kind": "op",
            "op_id": OP_ID,
            "phase": "progress",
            "seq": 1,
            "method": "rescue.diagnose",
            "relay": { "hops": 1 }
        });
        send_frame(&state, admitted).expect("one hop is within the limit");
        let local = json!({
            "jsonrpc": "2.0",
            "kind": "event",
            "method": "Sync.AgentPatch",
            "relay": { "hops": state.guard.max_hops }
        });
        send_frame(&state, local).expect("an unrouted frame is not forwarding");
        assert_eq!(far.seen().len(), 2);
    }

    /// ⑥ Sharing the guard between the two bridge functions must not change
    /// what `bridge_call` says: the refusal keeps the exact wording the
    /// request/response lane has always handed the webview.
    #[test]
    fn the_shared_hop_guard_keeps_the_call_lane_wording() {
        let mut host = RelayHost::new();
        host.forwarding_table_mut()
            .allow("enrollment", "gateway")
            .expect("a routable namespace");
        let guard = HopGuard::default();
        let context = RelayContext {
            hops: guard.max_hops,
            via: vec![],
        };

        let error = admit_hop(&guard, &host, Some("enrollment.mint"), &context)
            .expect_err("the hop limit refuses it");
        // Read the limit from the guard rather than writing `4` down: a changed
        // default is a legitimate host tightening, and this wording pin must
        // follow it instead of going red for the wrong reason.
        assert_eq!(
            error,
            format!(
                "relay hop limit reached ({} >= {}); refusing to forward — possible loop",
                guard.max_hops, guard.max_hops
            )
        );

        // A method the table does not forward is never guarded, however many
        // hops the frame already carries.
        admit_hop(&guard, &host, Some("Sync.AgentPatch"), &context)
            .expect("an unrouted method is not forwarding");
    }

    /// ⑦ The default far end accepts what the lane admits: a host that has
    /// not wired an upstream yet runs the same rules and answers the webview
    /// successfully instead of dropping the frame for the wrong reason.
    #[test]
    fn the_default_far_end_accepts_one_way_frames() {
        let state = RelayState::new(RelayHost::new(), Arc::new(NoSink));
        let frame = json!({ "jsonrpc": "2.0", "kind": "event", "method": "Sync.AgentPatch" });
        send_frame(&state, frame).expect("the default adapter accepts an event");
    }
    /// ⑧ A host failure and a forwarded failure are `-32603`: the mapping is
    /// the one `error_payload` documents, and nothing else pins it.
    #[test]
    fn a_host_failure_maps_to_internal_error() {
        let local = error_payload(&BridgeError::Local(
            "enrollment.mint".to_string(),
            "the handler panicked".to_string(),
        ));
        assert_eq!(local["code"], json!(-32603));
        assert!(
            message(&local).contains("the handler panicked"),
            "the detail survives the mapping"
        );

        let forwarded = error_payload(&BridgeError::Forward {
            endpoint: "gateway".to_string(),
            detail: "upstream closed".to_string(),
        });
        assert_eq!(forwarded["code"], json!(-32603));
    }

    /// ⑨ The default far end's request lane refuses a call: a `bridge_call`
    /// that reaches it is a lane mistake, and it must name the one-way lane
    /// the frame arrived on rather than answering as if it had dispatched.
    #[test]
    fn the_default_far_end_refuses_the_request_lane() {
        let edge = EdgeFrame::new(Frame::call(CALL_ID, "enrollment.mint", None));
        let answered = futures::executor::block_on(RelayEdge.call(edge));
        let error = answered.expect_err("a call cannot be delivered by a one-way far end");
        assert!(
            error.to_string().contains(ONE_WAY_LANE),
            "the refusal names the lane it arrived on: {error}"
        );
    }
    /// ⑩ A missing method is `-32601`, not the invalid-frame family: the
    /// mapping's three arms are documented, and this is the last one unpinned.
    #[test]
    fn a_method_refusal_is_method_not_found() {
        let missing = error_payload(&BridgeError::MethodNotFound("enrollment.mint".to_string()));
        assert_eq!(missing["code"], json!(-32601));

        let no_connection = error_payload(&BridgeError::NoConnection("gateway".to_string()));
        assert_eq!(no_connection["code"], json!(-32601));
    }
    /// ⑪ The lane verdict comes before the hop guard: handing a `call` to the
    /// one-way function is ONE mistake and must get ONE answer, whatever hops
    /// the frame carries. Before this pin a looped `call` answered `-32603` —
    /// "look at the network" — for what is the caller's own bug.
    #[test]
    fn a_wrong_lane_frame_is_answered_as_such_even_at_the_hop_limit() {
        let mut host = RelayHost::new();
        host.forwarding_table_mut()
            .allow("rescue", "gateway")
            .expect("a routable namespace");
        let state = RelayState::new(host, Arc::new(NoSink));
        let call = json!({
            "jsonrpc": "2.0", "kind": "call", "id": CALL_ID,
            "method": "rescue.diagnose", "relay": { "hops": state.guard.max_hops, "via": [] },
        });

        let error = send_frame(&state, call).expect_err("a call is not one-way traffic");
        assert_eq!(
            error["code"],
            json!(-32600),
            "the lane mistake outranks the hop limit"
        );
        assert!(
            message(&error).contains(ONE_WAY_LANE),
            "and it is the lane that is named: {}",
            message(&error)
        );
    }

    /// ⑫ An uncorrelated answer is the invalid-frame family too: every arm of
    /// the mapping is pinned, so a future edit cannot renumber one silently.
    #[test]
    fn an_uncorrelated_answer_is_the_invalid_frame_family() {
        let error = error_payload(&BridgeError::Uncorrelated {
            detail: "answered with an event".to_string(),
        });
        assert_eq!(error["code"], json!(-32600));
    }

    /// ⑬ The other half of the contrast: a legal one-way frame past the hop
    /// limit is `-32603` — "a loop, look at the network" — never the lane
    /// code. With pin ⑪ this fixes both answers a `bridge_send` caller can get.
    #[test]
    fn a_looped_one_way_frame_is_the_hop_limit_error() {
        let mut host = RelayHost::new();
        host.forwarding_table_mut()
            .allow("rescue", "gateway")
            .expect("a routable namespace");
        let state = RelayState::new(host, Arc::new(NoSink));
        let op = json!({
            "jsonrpc": "2.0", "kind": "op", "op_id": OP_ID, "phase": "progress", "seq": 1,
            "method": "rescue.diagnose", "relay": { "hops": state.guard.max_hops, "via": [] },
        });

        let error = send_frame(&state, op).expect_err("the hop limit refuses it");
        assert_eq!(error["code"], json!(-32603), "a loop is not a lane mistake");
        assert!(
            message(&error).contains("hop limit"),
            "and it is the loop that is named: {}",
            message(&error)
        );
    }
}
