//! The edge-channel contract: how ANY adjacent pair in a relay chain
//! exchanges frames — independent of the surrounding framework.
//!
//! One trait ([`EdgeTransport`]) with three operations mirrors the fixed
//! functions of the profile: a request/response [`EdgeTransport::call`], a
//! one-way [`EdgeTransport::send`] (events and op frames), and an inbound
//! [`EdgeTransport::listen`]. Every message is a whole wire frame
//! ([`plana::jsonrpc::Frame`]) — `kind`, `id`, `op_id`, `phase`, `seq`,
//! `ref`, `params`, `result`, `error`, `expires_*` — carried in
//! [`EdgeFrame`] beside the relay extension member, so a frame crosses a
//! hop unchanged and an op frame keeps its handle end to end. Tauri
//! (invoke + event), egui channels, stdio or an in-process direct
//! connection are all just adapters; [`MemoryTransport`] is the canonical
//! in-process adapter and the test vehicle.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use plana::jsonrpc::{Frame, FrameError, FrameReason, WireKind, WireMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::hops::{HopGuard, RelayContext};
use super::host::BridgeError;

/// The lane a request/response pair (`call` → `reply`) travels.
const REQUEST_LANE: &str = "request/response";
/// The lane a one-way frame (`event`, and `op`) travels.
/// Exported for adapters that hand a bridge refusal straight to a client.
pub const ONE_WAY_LANE: &str = "one-way";

/// One frame as it crosses an edge channel: the whole wire frame plus the
/// relay extension member.
///
/// [`Frame`] stays the single source of truth for the wire members — this
/// type adds exactly one thing (the `relay` member a forwarding hop
/// attaches) and no second copy of anything. A relay is therefore
/// structurally unable to alter a frame in transit: [`Self::forwarded`]
/// clones the frame and steps only the relay context.
///
/// The JSON shape is flat — the frame's own members with `relay` beside
/// them, which is where the profile puts the extension:
/// `{"jsonrpc":"2.0","kind":"op","op_id":…,"phase":"progress",…,"relay":{"hops":1}}`.
/// Parsing runs the wire rules ([`Frame::parse_value`] in
/// [`WireMode::Strict`]), so a frame that breaks them is refused at the
/// channel boundary rather than by whichever far end happens to look.
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeFrame {
    /// The wire frame, verbatim.
    pub frame: Frame,
    /// The relay extension member (`relay: {hops, via}`), absent on a
    /// frame an edge originates.
    pub relay: Option<RelayContext>,
}

impl EdgeFrame {
    /// A frame an edge originates: no relay context yet.
    pub fn new(frame: Frame) -> Self {
        Self { frame, relay: None }
    }

    /// Read the edge shape: the frame's own members plus the optional
    /// `relay` member (an explicit `null` reads as absent). The frame goes
    /// through the wire rules here, so nothing invalid enters the channel.
    pub fn from_value(mut value: Value) -> Result<Self, FrameError> {
        let relay = value
            .as_object_mut()
            .and_then(|object| object.remove("relay"));
        let relay = match relay {
            None | Some(Value::Null) => None,
            Some(raw) => Some(
                serde_json::from_value::<RelayContext>(raw).map_err(|error| {
                    FrameError::new(FrameReason::InvalidShape, format!("relay member: {error}"))
                })?,
            ),
        };
        let parsed = Frame::parse_value(value, WireMode::Strict)?;
        Ok(Self {
            frame: parsed.frame,
            relay,
        })
    }

    /// The edge shape as JSON: the frame's members with `relay` as a
    /// sibling member, omitted when the frame carries no relay context.
    pub fn to_value(&self) -> Result<Value, serde_json::Error> {
        let mut value = serde_json::to_value(&self.frame)?;
        if let (Value::Object(object), Some(relay)) = (&mut value, &self.relay) {
            object.insert("relay".to_string(), serde_json::to_value(relay)?);
        }
        Ok(value)
    }

    /// True for the two one-way kinds (`event`, `op`): they travel
    /// [`EdgeTransport::send`] and never produce a reply. `call` and
    /// `reply` are the request/response pair and travel
    /// [`EdgeTransport::call`].
    pub fn is_one_way(&self) -> bool {
        matches!(self.frame.kind, WireKind::Event | WireKind::Op)
    }

    /// The relay context, whether or not the frame carries one: a frame an
    /// edge originated counts as zero hops.
    pub fn relay_context(&self) -> RelayContext {
        self.relay.clone().unwrap_or_default()
    }

    /// Attach the relay context (a hop that originates a chain stamps its
    /// own name here).
    pub fn with_relay(mut self, relay: RelayContext) -> Self {
        self.relay = Some(relay);
        self
    }

    /// Accept `reply` as the answer to this request: a `reply` frame
    /// carrying the request's `id`. Adapters route every answer through
    /// this so correlation is one rule rather than one per framework — a
    /// relay that rewrites an id per hop has to restore it before answering.
    pub fn correlate(&self, reply: Frame) -> Result<Frame, BridgeError> {
        if reply.kind != WireKind::Reply {
            return Err(BridgeError::Uncorrelated {
                detail: format!("answer kind is '{}', not 'reply'", reply.kind),
            });
        }
        if reply.id != self.frame.id {
            return Err(BridgeError::Uncorrelated {
                detail: "answer id does not match the call id".to_string(),
            });
        }
        Ok(reply)
    }

    /// The frame the next hop must receive: the same wire frame, member for
    /// member, with the relay context stepped. This is the only place a
    /// relay may touch a frame — everything else about it rides along.
    pub fn forwarded(&self, hop: &str) -> Self {
        Self {
            frame: self.frame.clone(),
            relay: Some(HopGuard::step(&self.relay_context(), hop)),
        }
    }
}

impl From<Frame> for EdgeFrame {
    fn from(frame: Frame) -> Self {
        Self::new(frame)
    }
}

impl Serialize for EdgeFrame {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.to_value()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EdgeFrame {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Self::from_value(Value::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// The dispatcher an edge channel's far end runs (the relay host).
pub trait EdgeFarEnd: Send + Sync {
    /// Answer one request/response frame with its reply (same `id`).
    fn call(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>>;
    /// Accept one one-way frame (an event, or an op progress/ask/input/
    /// answer/done/error). No reply is ever produced for it.
    fn send(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>>;
}

/// Inbound handler handed to [`EdgeTransport::listen`]. It receives the
/// whole frame, so a subscriber tells an `event` from an `op` (and reads
/// the op's `op_id` / `phase` / `seq`) without a second lookup.
pub type EdgeListener = Arc<dyn Fn(EdgeFrame) + Send + Sync>;

/// A transport connecting one edge (the caller side) to its far end.
/// Cloning yields another handle to the SAME channel.
pub trait EdgeTransport: Send + Sync {
    /// Request/response: hand `frame` (a `call`, or a `reply` answering a
    /// reverse call) to the far end and resolve with the reply frame.
    fn call(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>>;
    /// One-way: hand `frame` (an `event` or an `op`) to the far end and
    /// resolve once it accepted it. Nothing comes back.
    fn send(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>>;
    /// Subscribe to the inbound frames of this channel; returns an
    /// unsubscribe.
    fn listen(&self, handler: EdgeListener) -> BoxFuture<'_, Box<dyn FnOnce() + Send>>;
}

/// The far end's push side of a [`MemoryTransport`]: frames emitted here
/// reach every subscriber registered through [`EdgeTransport::listen`],
/// which is what makes the in-process adapter a faithful test vehicle for
/// the inbound lane.
#[derive(Clone, Default)]
pub struct MemoryEmitter {
    handlers: Arc<Mutex<Vec<EdgeListener>>>,
}

impl MemoryEmitter {
    /// A fresh push handle with no subscribers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one subscriber; the returned closure unsubscribes it.
    ///
    /// Registering the same handler twice keeps one registration, matching the
    /// TypeScript mirror (a `Set`): one frame, one delivery. A second
    /// registration is therefore not a second subscription, and the first
    /// unsubscribe removes it.
    pub fn subscribe(&self, handler: EdgeListener) -> Box<dyn FnOnce() + Send> {
        {
            let mut handlers = self.handlers.lock().unwrap();
            if !handlers.iter().any(|held| Arc::ptr_eq(held, &handler)) {
                handlers.push(Arc::clone(&handler));
            }
        }
        let handlers = Arc::clone(&self.handlers);
        Box::new(move || {
            handlers
                .lock()
                .unwrap()
                .retain(|held| !Arc::ptr_eq(held, &handler));
        })
    }

    /// Push one frame to every subscriber. Handlers run outside the lock,
    /// so a subscriber may emit from its own callback.
    pub fn emit(&self, frame: EdgeFrame) {
        let handlers = self.handlers.lock().unwrap().clone();
        for handler in &handlers {
            handler(frame.clone());
        }
    }

    /// How many subscribers are registered (0 after every unsubscribe).
    pub fn subscribers(&self) -> usize {
        self.handlers.lock().unwrap().len()
    }
}

/// In-process edge channel: the far end is dispatched inline. The test
/// vehicle and the reference adapter shape.
#[derive(Clone)]
pub struct MemoryTransport {
    far: Arc<dyn EdgeFarEnd>,
    emitter: MemoryEmitter,
}

impl MemoryTransport {
    pub fn new(far: Arc<dyn EdgeFarEnd>) -> Self {
        Self::with_emitter(far, MemoryEmitter::new())
    }

    /// Wire a far end that already holds a push handle
    /// ([`Self::emitter`]) into the same channel.
    pub fn with_emitter(far: Arc<dyn EdgeFarEnd>, emitter: MemoryEmitter) -> Self {
        Self { far, emitter }
    }

    /// The handle the far end emits inbound frames through.
    pub fn emitter(&self) -> MemoryEmitter {
        self.emitter.clone()
    }
}

impl EdgeTransport for MemoryTransport {
    fn call(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>> {
        Box::pin(async move {
            if frame.is_one_way() {
                return Err(BridgeError::WrongLane {
                    kind: frame.frame.kind.to_string(),
                    lane: REQUEST_LANE,
                });
            }
            // Keep the request so the answer can be correlated after the
            // await; edge frames are small and this adapter is the
            // in-process vehicle.
            let request = frame.clone();
            let reply = self.far.call(frame).await?;
            request.correlate(reply)
        })
    }

    fn send(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            if !frame.is_one_way() {
                return Err(BridgeError::WrongLane {
                    kind: frame.frame.kind.to_string(),
                    lane: ONE_WAY_LANE,
                });
            }
            self.far.send(frame).await
        })
    }

    fn listen(&self, handler: EdgeListener) -> BoxFuture<'_, Box<dyn FnOnce() + Send>> {
        let unsubscribe = self.emitter.subscribe(handler);
        Box::pin(async move { unsubscribe })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::hops::DEFAULT_MAX_HOPS;
    use crate::relay::router::{ForwardingTable, Route};
    use plana::jsonrpc::wire::FrameReason;
    use plana::jsonrpc::{error_codes, FrameId, JsonRpcError, OpPhase};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CALL_ID: &str = "0193f0c2-1111-7abc-8def-0123456789ab";
    const OP_ID: &str = "b4e1c2d3-4567-4abc-8def-012345678901";

    fn relay(hops: u8, via: &[&str]) -> RelayContext {
        RelayContext {
            hops,
            via: via.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    /// One frame per kind, plus the op phases and reply shapes that carry
    /// the extra members (`ref`, `result`, `error`, `expires_*`). Every
    /// entry is asserted legal before it is sent, so this table cannot
    /// drift into illegal frames.
    fn every_kind() -> Vec<Frame> {
        vec![
            Frame::call(CALL_ID, "enrollment.mint", Some(json!({ "ttl": 30 }))),
            Frame::reply(CALL_ID, json!({ "ok": true })),
            Frame::reply_op(CALL_ID, OP_ID, 1800, Some(1_700_000_000_000)),
            Frame::reply_error(
                CALL_ID,
                JsonRpcError::new(error_codes::METHOD_NOT_FOUND, "no such method"),
            ),
            Frame::event("Sync.AgentPatch", Some(json!({ "a": 1 }))),
            Frame::op(OP_ID, OpPhase::Progress, 1, "rescue.diagnose")
                .with_params(json!({ "step": 1 })),
            Frame::op(OP_ID, OpPhase::Input, 3, "rescue.diagnose")
                .with_params(json!({ "go": true })),
            Frame::op(OP_ID, OpPhase::Ask, 2, "rescue.diagnose")
                .with_params(json!({ "question": "ok?" })),
            Frame::op(OP_ID, OpPhase::Answer, 1, "rescue.diagnose")
                .with_params(json!({ "answer": "yes" }))
                .with_ref(2),
            Frame::op(OP_ID, OpPhase::Done, 3, "rescue.diagnose")
                .with_result(json!({ "ok": true })),
            Frame::op(OP_ID, OpPhase::Error, 3, "rescue.diagnose")
                .with_error(JsonRpcError::new(-32055, "cancelled")),
        ]
    }

    /// The canonical far end of the round-trip tests: records every frame it
    /// is handed and answers each call with a correlated reply.
    #[derive(Default)]
    struct RecordingFarEnd {
        seen: Mutex<Vec<EdgeFrame>>,
        answered: AtomicUsize,
    }

    impl RecordingFarEnd {
        fn seen(&self) -> Vec<EdgeFrame> {
            self.seen.lock().unwrap().clone()
        }

        fn last(&self) -> EdgeFrame {
            self.seen
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("a frame crossed the channel")
        }
    }

    impl EdgeFarEnd for RecordingFarEnd {
        fn call(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>> {
            self.answered.fetch_add(1, Ordering::SeqCst);
            let id = frame.frame.id.clone().expect("a request carries an id");
            self.seen.lock().unwrap().push(frame);
            Box::pin(async move { Ok(Frame::reply_with_id(id, json!({ "answered": true }))) })
        }

        fn send(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>> {
            self.seen.lock().unwrap().push(frame);
            Box::pin(async { Ok(()) })
        }
    }

    /// The kind and lane a lane refusal named.
    fn wrong_lane<T: std::fmt::Debug>(result: Result<T, BridgeError>) -> (String, &'static str) {
        match result {
            Err(BridgeError::WrongLane { kind, lane }) => (kind, lane),
            other => panic!("expected a lane refusal, got {other:?}"),
        }
    }

    /// ① Every kind crosses the channel member for member — the four kinds
    /// plus the op phases and reply shapes that carry `ref`, `result`,
    /// `error` and `expires_*`. A transport that carries only
    /// `(method, params)` fails on the first op frame.
    /// The edge parses with the wire rules, so a frame that names no kind is
    /// refused here rather than travelling on as if it were a call.
    /// The refusal text is what a Tauri host hands back to the webview: it must
    /// name the lane the frame arrived on, not the one it belongs on.
    #[test]
    fn a_wrong_lane_refusal_names_the_lane_it_arrived_on() {
        let received = BridgeError::WrongLane {
            kind: "call".to_string(),
            lane: ONE_WAY_LANE,
        };
        assert_eq!(
            received.to_string(),
            "a frame of kind call arrived on the one-way lane but belongs on the other one"
        );
        let received = BridgeError::WrongLane {
            kind: "event".to_string(),
            lane: REQUEST_LANE,
        };
        assert_eq!(
            received.to_string(),
            "a frame of kind event arrived on the request/response lane but belongs on the other one"
        );
    }

    /// Registering the same handler twice is one subscription, not two: the
    /// mirror in TypeScript is a `Set`, and one frame must reach a handler once.
    #[tokio::test]
    async fn registering_the_same_handler_twice_still_delivers_once() {
        let emitter = MemoryEmitter::new();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = {
            let seen = Arc::clone(&seen);
            Arc::new(move |frame: EdgeFrame| {
                let method = frame.frame.method.clone().unwrap_or_default();
                seen.lock().unwrap().push(method);
            }) as EdgeListener
        };
        let first = emitter.subscribe(Arc::clone(&record));
        let _second = emitter.subscribe(Arc::clone(&record));
        assert_eq!(emitter.subscribers(), 1, "one handler is one subscription");

        emitter.emit(EdgeFrame::new(Frame::event("Sync.AgentPatch", None)));
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &["Sync.AgentPatch".to_string()],
            "one frame reaches the handler once"
        );

        first();
        assert_eq!(
            emitter.subscribers(),
            0,
            "one unsubscribe clears that handler"
        );
        emitter.emit(EdgeFrame::new(Frame::event("Sync.AgentPatch", None)));
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "and nothing arrives afterwards"
        );
    }

    /// The frame table must carry a client-originated phase: an `op` channel is
    /// two-way, and the edge has to prove it can send one, not only read it.
    #[test]
    fn the_frame_table_carries_a_client_phase() {
        let frames = every_kind();
        assert!(
            frames
                .iter()
                .any(|frame| frame.phase == Some(OpPhase::Input)),
            "the table exercises a client-originated phase"
        );
        assert!(
            frames.iter().any(|frame| frame.phase == Some(OpPhase::Ask)),
            "and a server-originated one"
        );
    }

    #[test]
    fn a_frame_without_a_kind_is_refused_at_the_edge() {
        let legacy = json!({ "jsonrpc": "2.0", "id": CALL_ID, "method": "enrollment.mint" });
        let error = EdgeFrame::from_value(legacy).expect_err("no kind is not a frame");
        assert_eq!(error.reason, FrameReason::MissingKind);
    }

    #[tokio::test]
    async fn every_kind_crosses_the_edge_verbatim() {
        let far = Arc::new(RecordingFarEnd::default());
        let transport = MemoryTransport::new(Arc::clone(&far) as Arc<dyn EdgeFarEnd>);
        let context = relay(1, &["edge"]);
        let frames = every_kind();

        for frame in &frames {
            frame.validate().expect("the table stays legal");
            let sent = EdgeFrame::new(frame.clone()).with_relay(context.clone());
            if sent.is_one_way() {
                transport
                    .send(sent.clone())
                    .await
                    .expect("one-way frame accepted");
            } else {
                let reply = transport.call(sent.clone()).await.expect("call answered");
                assert_eq!(reply.kind, WireKind::Reply);
                assert_eq!(reply.id, sent.frame.id);
            }
            assert_eq!(far.last(), sent, "the frame crossed unchanged");
        }
        assert_eq!(far.seen().len(), frames.len());
    }

    /// ② The edge shape stays flat: the frame's own members with `relay`
    /// beside them, which is where the profile puts the extension. A nested
    /// `{frame, relay}` envelope or a hand-copied member shows up here.
    #[test]
    fn the_relay_member_rides_beside_the_frame() {
        let frame = Frame::op(OP_ID, OpPhase::Progress, 1, "rescue.diagnose")
            .with_params(json!({ "step": 1 }));
        let edge = EdgeFrame::new(frame.clone()).with_relay(relay(1, &["edge"]));
        let value = edge.to_value().expect("serializes");
        assert_eq!(value["kind"], json!("op"));
        assert_eq!(value["op_id"], json!(OP_ID));
        assert_eq!(value["phase"], json!("progress"));
        assert_eq!(value["seq"], json!(1));
        assert_eq!(value["relay"]["hops"], json!(1));
        assert_eq!(value["relay"]["via"], json!(["edge"]));
        assert!(
            value.get("frame").is_none(),
            "the frame is not nested under a member of its own"
        );
        assert_eq!(EdgeFrame::from_value(value).expect("parses back"), edge);

        // An absent relay member and an explicit null are the same thing: an
        // adapter that fills the slot with null invents no hop.
        let mut bare = edge.to_value().unwrap();
        bare.as_object_mut().unwrap().remove("relay");
        assert_eq!(
            EdgeFrame::from_value(bare.clone()).unwrap(),
            EdgeFrame::new(frame.clone())
        );
        let mut nulled = bare;
        nulled["relay"] = Value::Null;
        assert_eq!(
            EdgeFrame::from_value(nulled).unwrap(),
            EdgeFrame::new(frame)
        );

        // Parsing runs the wire rules: a call without an id never enters the
        // channel, whoever would have looked at it later.
        let invalid =
            EdgeFrame::from_value(json!({ "jsonrpc": "2.0", "kind": "call", "method": "m" }))
                .expect_err("a call without an id is not a frame");
        assert_eq!(invalid.reason, FrameReason::IdMissing);
    }

    /// ③ `send` carries the one-way frames and produces no reply, and each
    /// lane refuses the other's frames before the far end sees them.
    #[tokio::test]
    async fn send_carries_one_way_frames_without_a_reply() {
        let far = Arc::new(RecordingFarEnd::default());
        let transport = MemoryTransport::new(Arc::clone(&far) as Arc<dyn EdgeFarEnd>);

        let event = EdgeFrame::new(Frame::event("Sync.AgentPatch", Some(json!({ "a": 1 }))));
        let op = EdgeFrame::new(Frame::op(OP_ID, OpPhase::Progress, 1, "rescue.diagnose"));
        transport.send(event.clone()).await.unwrap();
        transport.send(op.clone()).await.unwrap();
        assert_eq!(
            far.answered.load(Ordering::SeqCst),
            0,
            "a one-way frame never produces a reply"
        );
        assert_eq!(far.seen(), vec![event, op]);

        assert_eq!(
            wrong_lane(
                transport
                    .send(EdgeFrame::new(Frame::call(CALL_ID, "m", None)))
                    .await
            ),
            ("call".to_string(), ONE_WAY_LANE)
        );
        assert_eq!(
            wrong_lane(
                transport
                    .call(EdgeFrame::new(Frame::event("Sync.AgentPatch", None)))
                    .await
            ),
            ("event".to_string(), REQUEST_LANE)
        );
        assert_eq!(
            far.seen().len(),
            2,
            "a refused frame never reaches the far end"
        );
    }

    /// ④ `listen` delivers whole frames, so a subscriber tells an event from
    /// an op — and reads the op's handle — without a second lookup.
    #[tokio::test]
    async fn listen_delivers_whole_frames() {
        let far = Arc::new(RecordingFarEnd::default());
        let transport = MemoryTransport::new(Arc::clone(&far) as Arc<dyn EdgeFarEnd>);
        let emitter = transport.emitter();
        assert_eq!(emitter.subscribers(), 0);

        let first: Arc<Mutex<Vec<EdgeFrame>>> = Arc::default();
        let second: Arc<Mutex<Vec<EdgeFrame>>> = Arc::default();
        let unsubscribe = transport
            .listen(Arc::new({
                let sink = Arc::clone(&first);
                move |frame: EdgeFrame| sink.lock().unwrap().push(frame)
            }))
            .await;
        let _keep = transport
            .listen(Arc::new({
                let sink = Arc::clone(&second);
                move |frame: EdgeFrame| sink.lock().unwrap().push(frame)
            }))
            .await;
        assert_eq!(emitter.subscribers(), 2);

        emitter.emit(EdgeFrame::new(Frame::event(
            "Sync.AgentPatch",
            Some(json!({ "a": 1 })),
        )));
        emitter.emit(EdgeFrame::new(
            Frame::op(OP_ID, OpPhase::Ask, 2, "rescue.diagnose")
                .with_params(json!({ "question": "ok?" })),
        ));

        for sink in [&first, &second] {
            let received = sink.lock().unwrap();
            assert_eq!(received.len(), 2);
            assert_eq!(received[0].frame.kind, WireKind::Event);
            assert_eq!(received[0].frame.method.as_deref(), Some("Sync.AgentPatch"));
            assert_eq!(received[1].frame.kind, WireKind::Op);
            assert_eq!(received[1].frame.op_id.as_deref(), Some(OP_ID));
            assert_eq!(received[1].frame.phase, Some(OpPhase::Ask));
            assert_eq!(received[1].frame.seq, Some(2));
            assert_eq!(received[1].frame.params, Some(json!({ "question": "ok?" })));
        }

        unsubscribe();
        assert_eq!(emitter.subscribers(), 1);
        emitter.emit(EdgeFrame::new(Frame::event("Sync.AgentPatch", None)));
        assert_eq!(
            first.lock().unwrap().len(),
            2,
            "an unsubscribed listener stops receiving"
        );
        assert_eq!(second.lock().unwrap().len(), 3);
    }

    /// A relay hop: whitelisted namespaces forward upstream with a stepped
    /// hop (one-way frames included); everything else answers `-32601`
    /// locally, which is what the profile promises the edge.
    struct RelayEdge {
        table: ForwardingTable,
        upstream: MemoryTransport,
        guard: HopGuard,
        name: &'static str,
    }

    impl RelayEdge {
        fn new(name: &'static str, namespace: &str, upstream: MemoryTransport) -> Self {
            let mut table = ForwardingTable::new();
            table.allow(namespace, "upstream").unwrap();
            Self {
                table,
                upstream,
                guard: HopGuard::default(),
                name,
            }
        }

        fn forwards(&self, frame: &EdgeFrame) -> bool {
            let method = frame.frame.method.as_deref().unwrap_or_default();
            matches!(self.table.route(method), Route::Forward(_))
        }

        fn admit(&self, frame: &EdgeFrame) -> Result<(), BridgeError> {
            self.guard
                .admit(&frame.relay_context())
                .map_err(|detail| BridgeError::Forward {
                    endpoint: String::new(),
                    detail,
                })
        }
    }

    impl EdgeFarEnd for RelayEdge {
        fn call(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>> {
            if self.forwards(&frame) {
                let admit = self.admit(&frame);
                let stepped = frame.forwarded(self.name);
                return Box::pin(async move {
                    admit?;
                    self.upstream.call(stepped).await
                });
            }
            let id = frame.frame.id.clone();
            Box::pin(async move {
                let id = id.unwrap_or(FrameId::Null);
                Ok(Frame::reply_error_with_id(
                    id,
                    JsonRpcError::new(error_codes::METHOD_NOT_FOUND, "method not found"),
                ))
            })
        }

        fn send(&self, frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>> {
            if self.forwards(&frame) {
                let admit = self.admit(&frame);
                let stepped = frame.forwarded(self.name);
                return Box::pin(async move {
                    admit?;
                    self.upstream.send(stepped).await
                });
            }
            Box::pin(async { Ok(()) })
        }
    }

    /// ⑤ A chain keeps the hop accounting and the `via` trace, and forwards
    /// the frame itself untouched — including an op frame, whose handle must
    /// survive every hop.
    #[tokio::test]
    async fn a_chain_steps_hops_and_via_without_rewriting_the_frame() {
        let service = Arc::new(RecordingFarEnd::default());
        let transport_c = MemoryTransport::new(Arc::clone(&service) as Arc<dyn EdgeFarEnd>);
        let far_b2 = Arc::new(RelayEdge::new("b2", "enrollment", transport_c));
        let transport_b = MemoryTransport::new(Arc::clone(&far_b2) as Arc<dyn EdgeFarEnd>);
        let far_b = Arc::new(RelayEdge::new("b", "enrollment", transport_b));
        let transport_a = MemoryTransport::new(far_b as Arc<dyn EdgeFarEnd>);

        let call = EdgeFrame::new(Frame::call(
            CALL_ID,
            "enrollment.mint",
            Some(json!({ "ttl": 30 })),
        ));
        let reply = transport_a
            .call(call.clone())
            .await
            .expect("the chain answers");
        assert_eq!(reply.result, Some(json!({ "answered": true })));
        let delivered = service.last();
        assert_eq!(delivered.frame, call.frame, "no hop rewrote the frame");
        assert_eq!(delivered.relay, Some(relay(2, &["b", "b2"])));

        let op = EdgeFrame::new(
            Frame::op(OP_ID, OpPhase::Progress, 1, "enrollment.mint")
                .with_params(json!({ "step": 1 })),
        );
        transport_a
            .send(op.clone())
            .await
            .expect("the chain accepts a one-way frame");
        let delivered = service.last();
        assert_eq!(delivered.frame, op.frame);
        assert_eq!(delivered.relay, Some(relay(2, &["b", "b2"])));
    }

    /// ⑥ The loop guard still refuses a frame at the hop limit — before any
    /// forward, so the upstream never sees it — and a deny stays local.
    #[tokio::test]
    async fn the_hop_guard_still_refuses_a_looping_frame() {
        let service = Arc::new(RecordingFarEnd::default());
        let transport_c = MemoryTransport::new(Arc::clone(&service) as Arc<dyn EdgeFarEnd>);
        let far_b = Arc::new(RelayEdge::new("b", "enrollment", transport_c));
        let transport = MemoryTransport::new(far_b as Arc<dyn EdgeFarEnd>);

        let looping = EdgeFrame::new(Frame::call(CALL_ID, "enrollment.mint", None))
            .with_relay(relay(DEFAULT_MAX_HOPS, &["b"]));
        match transport.call(looping).await {
            Err(BridgeError::Forward { detail, .. }) => {
                assert!(detail.contains("hop limit"), "unexpected detail: {detail}")
            }
            other => panic!("expected the hop guard to refuse, got {other:?}"),
        }
        assert!(
            service.seen().is_empty(),
            "a refused frame never reaches the upstream"
        );

        let denied = transport
            .call(EdgeFrame::new(Frame::call(
                CALL_ID,
                "rescue.open_session",
                None,
            )))
            .await
            .expect("a deny is an ordinary error reply");
        assert_eq!(
            denied.error.as_ref().map(|error| error.code),
            Some(error_codes::METHOD_NOT_FOUND)
        );
    }

    /// A far end that answers with whatever it was built with — the shape a
    /// relay produces when it forgets to restore the id or the kind.
    struct Answers {
        reply: Frame,
    }

    impl EdgeFarEnd for Answers {
        fn call(&self, _frame: EdgeFrame) -> BoxFuture<'_, Result<Frame, BridgeError>> {
            let reply = self.reply.clone();
            Box::pin(async move { Ok(reply) })
        }

        fn send(&self, _frame: EdgeFrame) -> BoxFuture<'_, Result<(), BridgeError>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// ⑦ An answer that is not the request's reply is refused at the
    /// transport, so a relay that rewrites an id per hop has to restore it.
    #[tokio::test]
    async fn an_uncorrelated_answer_is_refused() {
        let wrong_id = MemoryTransport::new(Arc::new(Answers {
            reply: Frame::reply("0193f0c2-2222-7abc-8def-0123456789ab", json!({})),
        }) as Arc<dyn EdgeFarEnd>);
        assert_uncorrelated(wrong_id, "id does not match").await;

        let wrong_kind = MemoryTransport::new(Arc::new(Answers {
            reply: Frame::event("not.a.reply", None),
        }) as Arc<dyn EdgeFarEnd>);
        assert_uncorrelated(wrong_kind, "not 'reply'").await;
    }

    async fn assert_uncorrelated(transport: MemoryTransport, expected: &str) {
        match transport
            .call(EdgeFrame::new(Frame::call(CALL_ID, "m", None)))
            .await
        {
            Err(BridgeError::Uncorrelated { detail }) => {
                assert!(detail.contains(expected), "unexpected detail: {detail}")
            }
            other => panic!("expected an uncorrelated answer to be refused, got {other:?}"),
        }
    }
}
