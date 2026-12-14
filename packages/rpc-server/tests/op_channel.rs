//! Op-channel conformance: the registry is authoritative for ownership,
//! phase, `seq` and outstanding `ask`s, and the op frame channel is how a
//! long task talks to its client.
//!
//! Everything here drives the real wire (WebSocket, plus one HTTP POST
//! case): a test only sees frames a client sees, plus the server's public
//! registry handle for the authoritative assertions.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, Uri};
use futures::{SinkExt, StreamExt};
use plana::jsonrpc::deferred::{OPS_CANCEL_METHOD, OPS_RESULT_METHOD, OPS_SETTLED_METHOD};
use plana::jsonrpc::error_codes;
use plana::jsonrpc::wire::OpPhase;
use plana::jsonrpc::JsonRpcError;
use plana_rpc_server::{
    AuthContext, OpInput, Principal, RpcRequestCtx, RpcServer, RpcServerConfig,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const ID1: &str = "01912345-6789-7abc-8def-0123456789aa";
const ID2: &str = "01912345-6789-7abc-8def-0123456789ab";
const ID3: &str = "01912345-6789-7abc-8def-0123456789ac";
const ID4: &str = "01912345-6789-7abc-8def-0123456789ad";
const ID5: &str = "01912345-6789-7abc-8def-0123456789ae";
const ID6: &str = "01912345-6789-7abc-8def-0123456789af";
const UNKNOWN_OP: &str = "01912345-6789-7abc-8def-0123456789b0";

async fn spawn(server: RpcServer, path: &str) -> String {
    let app = server.mount_at(path);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("ws://{addr}{path}")
}

async fn connect(url: &str) -> Ws {
    connect_as(url, None).await
}

async fn connect_as(url: &str, user: Option<&str>) -> Ws {
    let mut request = url.into_client_request().unwrap();
    if let Some(user) = user {
        request
            .headers_mut()
            .insert("x-user", HeaderValue::from_str(user).unwrap());
    }
    let (stream, _response) = tokio_tungstenite::connect_async(request).await.unwrap();
    stream
}

async fn send_json(ws: &mut Ws, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn recv_json(ws: &mut Ws) -> Value {
    loop {
        let message = ws.next().await.expect("a frame").unwrap();
        if let Message::Text(text) = message {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn recv_matching(ws: &mut Ws, mut predicate: impl FnMut(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let frame = tokio::time::timeout_at(deadline, recv_json(ws))
            .await
            .expect("a matching frame within the window");
        if predicate(&frame) {
            return frame;
        }
    }
}

/// One call round trip; frames without an id (op frames, events) are skipped.
async fn call_kind(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    send_json(
        ws,
        json!({"jsonrpc": "2.0", "kind": "call", "id": id, "method": method, "params": params}),
    )
    .await;
    recv_matching(ws, |frame| frame.get("id").is_some()).await
}

async fn negotiate(ws: &mut Ws, id: &str, features: &[&str]) -> Value {
    let answer = call_kind(
        ws,
        id,
        "rpc.negotiate",
        json!({"protocol_version": 1, "features": features}),
    )
    .await;
    assert!(answer.get("error").is_none(), "handshake failed: {answer}");
    answer["result"].clone()
}

fn test_config() -> RpcServerConfig {
    RpcServerConfig {
        idle_timeout: Duration::from_secs(5),
        dispatch_stall_limit: Duration::from_secs(2),
        ..RpcServerConfig::default()
    }
}

/// A refused op frame is answered on the sender's own lane as a null-id
/// -32600 reply (the only null-id shape the wire allows) carrying the
/// registry's code and detail in data; never as an op frame.
fn assert_op_frame_refusal(frame: &Value, code: i64, detail: Option<&str>) {
    assert!(
        frame.get("phase").is_none(),
        "a refusal is not an op frame: {frame}"
    );
    // A kind peer must receive a kind reply: a legacy response would be
    // refused by a strict client and flagged ambiguous by a dual one.
    assert_eq!(
        frame["kind"], "reply",
        "the refusal is a kind reply: {frame}"
    );
    plana::jsonrpc::Frame::parse_str(&frame.to_string(), plana::jsonrpc::WireMode::Strict)
        .expect("the refusal is a valid strict kind frame");
    assert_eq!(
        frame["error"]["code"],
        plana::jsonrpc::error_codes::INVALID_REQUEST,
        "{frame}"
    );
    assert_eq!(frame["error"]["data"]["code"], code, "{frame}");
    match detail {
        Some(detail) => assert_eq!(frame["error"]["data"]["detail"], detail, "{frame}"),
        None => assert!(
            frame["error"]["data"]["registry_reason"].is_string(),
            "{frame}"
        ),
    }
}

/// The principal hook reads the `x-user` header the test auth hook stored.
fn principal_hook(auth: &AuthContext) -> Option<Principal> {
    auth.downcast_ref::<String>().map(Principal::new)
}

/// Assert no `op` frame arrives for a while. Advisory traffic (`ops.settled`,
/// heartbeats) is allowed: those are events, not op-channel frames.
async fn assert_no_op_frame(ws: &mut Ws) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    loop {
        match tokio::time::timeout_at(deadline, recv_json(ws)).await {
            Err(_) => return,
            Ok(frame) => assert_ne!(frame["kind"], "op", "unexpected op frame: {frame}"),
        }
    }
}

fn op_frame(op_id: &str, phase: &str, seq: u64, method: &str) -> Value {
    json!({"jsonrpc": "2.0", "kind": "op", "op_id": op_id, "phase": phase, "seq": seq, "method": method})
}

/// The deferring handler used by most tests: it accepts an op, hands the
/// worker channel out, and lets `drive` own the rest.
fn defer_handler(
    drive: impl Fn(plana_rpc_server::OpHandle) + Send + Sync + 'static,
) -> impl Fn(
    RpcRequestCtx,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Value, JsonRpcError>> + Send>,
> + Send
       + Sync
       + 'static {
    move |ctx: RpcRequestCtx| {
        let (created, handle) = match ctx.begin_deferred() {
            Ok(parts) => parts,
            Err(error) => return Box::pin(async move { Err(error.into()) }),
        };
        drive(handle);
        Box::pin(async move {
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
    }
}

#[tokio::test]
async fn op_lifecycle_delivers_input_ask_answer_and_done() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx(
            "recap",
            defer_handler(|handle| {
                tokio::spawn(async move {
                    let mut inputs = handle.take_inputs().expect("an op channel");
                    let first = inputs.recv().await.expect("the client input");
                    assert_eq!(first.phase, OpPhase::Input);
                    assert_eq!(first.params.expect("input payload")["want"], "ask");
                    handle
                        .progress(Some(json!({"seen": first.seq})))
                        .expect("progress delivered");
                    let ask = handle
                        .ask(Some(json!({"question": "name?"})))
                        .expect("ask delivered");
                    while let Some(input) = inputs.recv().await {
                        if input.phase == OpPhase::Answer {
                            let _ = handle
                                .complete(json!({
                                    "asked": ask,
                                    "ref": input.ask_ref,
                                    "answer": input.params,
                                }))
                                .await;
                            return;
                        }
                    }
                });
            }),
        )
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;

    // Accept -> the reply carries the op handle, no result.
    let answer = call_kind(&mut ws, ID2, "recap", json!({})).await;
    let op_id = answer["op_id"]
        .as_str()
        .expect("the acceptance carries op_id")
        .to_string();
    assert!(answer.get("result").is_none(), "{answer}");

    // Input -> really delivered to the worker.
    let mut input = op_frame(&op_id, "input", 1, "recap");
    input["params"] = json!({"want": "ask"});
    send_json(&mut ws, input).await;

    // The worker answers with progress then an ask; the client sees both in
    // server-seq order.
    let progress = recv_matching(&mut ws, |frame| frame["phase"] == "progress").await;
    assert_eq!(progress["op_id"], op_id);
    assert_eq!(progress["seq"], 1);
    assert_eq!(progress["params"]["seen"], 1);
    let ask = recv_matching(&mut ws, |frame| frame["phase"] == "ask").await;
    assert_eq!(ask["seq"], 2);
    assert_eq!(ask["params"]["question"], "name?");

    // The answer names the ask seq, and carries its own client seq.
    let mut reply = op_frame(&op_id, "answer", 2, "recap");
    reply["ref"] = json!(2);
    reply["params"] = json!({"name": "celestia"});
    send_json(&mut ws, reply).await;

    // Terminal done: real server seq, the worker's result.
    let done = recv_matching(&mut ws, |frame| frame["phase"] == "done").await;
    assert_eq!(done["kind"], "op");
    assert_eq!(done["seq"], 3);
    assert_eq!(done["result"]["asked"], 2);
    assert_eq!(done["result"]["ref"], 2);
    assert_eq!(done["result"]["answer"]["name"], "celestia");

    // op.status is authoritative after the terminal frame: no push needed.
    let status = call_kind(&mut ws, ID3, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "completed", "{status}");
    assert_eq!(status["result"]["attached"], false);
    assert_eq!(status["result"]["pending_asks"], json!([]));
    assert_eq!(status["result"]["next_seq"], 4);
    assert_eq!(status["result"]["result"]["answer"]["name"], "celestia");
    assert!(status["result"]["input_bytes"].as_u64().expect("bytes") > 0);
}

/// The deferring worker that only accepts an op and forwards each client
/// frame into a test channel; it never settles on its own.
fn hold_handler(
    seen: tokio::sync::mpsc::UnboundedSender<OpInput>,
) -> impl Fn(
    RpcRequestCtx,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Value, JsonRpcError>> + Send>,
> + Send
       + Sync
       + 'static {
    let seen = Arc::new(seen);
    move |ctx: RpcRequestCtx| {
        let (created, handle) = match ctx.begin_deferred() {
            Ok(parts) => parts,
            Err(error) => return Box::pin(async move { Err(error.into()) }),
        };
        let mut inputs = handle.take_inputs().expect("an op channel");
        let seen = seen.clone();
        tokio::spawn(async move {
            while let Some(input) = inputs.recv().await {
                let _ = seen.send(input);
            }
        });
        Box::pin(async move {
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
    }
}

#[tokio::test]
async fn an_answer_without_an_ask_ends_the_channel_with_32056() {
    let (seen_tx, _seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("hold", hold_handler(seen_tx))
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let mut frame = op_frame(&op_id, "answer", 1, "hold");
    frame["ref"] = json!(1);
    send_json(&mut ws, frame).await;
    let terminal = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(terminal["op_id"], op_id);
    assert_eq!(terminal["seq"], 1, "the real server seq");
    assert_eq!(terminal["error"]["code"], error_codes::PHASE_VIOLATION);
    assert_eq!(terminal["error"]["data"]["detail"], "no_outstanding_ask");

    // The failed outcome is retained: op.status keeps answering.
    let status = call_kind(&mut ws, ID3, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "failed");
    assert_eq!(
        status["result"]["error"]["code"],
        error_codes::PHASE_VIOLATION
    );
}

#[tokio::test]
async fn a_replayed_client_seq_ends_the_channel() {
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("hold", hold_handler(seen_tx))
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    send_json(&mut ws, op_frame(&op_id, "input", 1, "hold")).await;
    let delivered = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("first input delivered")
        .expect("payload");
    assert_eq!(delivered.seq, 1);

    // Same seq again: a replay is a phase violation, not a redelivery.
    send_json(&mut ws, op_frame(&op_id, "input", 1, "hold")).await;
    let terminal = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(terminal["seq"], 1);
    assert_eq!(terminal["error"]["code"], error_codes::PHASE_VIOLATION);
    assert_eq!(terminal["error"]["data"]["detail"], "seq_replayed");
}

#[tokio::test]
async fn a_server_phase_sent_by_the_client_ends_the_channel() {
    let (seen_tx, _seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("hold", hold_handler(seen_tx))
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let mut frame = op_frame(&op_id, "progress", 1, "hold");
    frame["params"] = json!({"x": 1});
    send_json(&mut ws, frame).await;
    let terminal = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(terminal["error"]["code"], error_codes::PHASE_VIOLATION);
    assert_eq!(terminal["error"]["data"]["detail"], "server_phase");
    assert_eq!(terminal["seq"], 1);
}

#[tokio::test]
async fn unknown_and_unattached_op_frames_do_not_touch_a_live_op() {
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("hold", hold_handler(seen_tx))
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut owner = connect(&url).await;
    negotiate(&mut owner, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut owner, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    // An id this server never issued: answered on the sender's own lane as a
    // plain reply, never as an op frame (the sender owns no channel).
    let mut stranger = connect(&url).await;
    negotiate(&mut stranger, ID3, &["kind", "op"]).await;
    send_json(&mut stranger, op_frame(UNKNOWN_OP, "input", 1, "hold")).await;
    let unknown = recv_matching(&mut stranger, |frame| frame.get("error").is_some()).await;
    assert_op_frame_refusal(&unknown, error_codes::OPS_UNKNOWN, None);
    assert_eq!(unknown["error"]["data"]["registry_reason"], "unknown_op_id");

    // A same-principal connection that is not attached may not drive the op,
    // and the refusal does not end it — whatever method or phase it names.
    send_json(&mut stranger, op_frame(&op_id, "input", 1, "hold")).await;
    let unattached = recv_matching(&mut stranger, |frame| frame.get("error").is_some()).await;
    assert_op_frame_refusal(
        &unattached,
        error_codes::PHASE_VIOLATION,
        Some("not_attached"),
    );

    // A stranger naming a wrong method is still only a stranger: it must not
    // be judged a phase violation, or one frame would end someone else's op.
    send_json(&mut stranger, op_frame(&op_id, "input", 2, "other.method")).await;
    let stranger_wrong_method =
        recv_matching(&mut stranger, |frame| frame.get("error").is_some()).await;
    assert_op_frame_refusal(
        &stranger_wrong_method,
        error_codes::PHASE_VIOLATION,
        Some("not_attached"),
    );
    assert_eq!(
        stranger_wrong_method["error"]["data"]["detail"], "not_attached",
        "ownership is judged before any content rule"
    );

    // The owner still drives it.
    send_json(&mut owner, op_frame(&op_id, "input", 1, "hold")).await;
    let delivered = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("the owner input is delivered");
    assert!(delivered.is_some());
    let status = call_kind(&mut owner, ID4, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "pending");
}

#[tokio::test]
async fn attach_moves_the_channel_to_a_reconnected_same_principal() {
    let server = principal_server_with(|ctx: RpcRequestCtx| {
        Box::pin(async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let mut inputs = handle.take_inputs().expect("an op channel");
                if let Some(input) = inputs.recv().await {
                    let _ = handle.complete(json!({"input_seq": input.seq})).await;
                }
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
    });
    let url = spawn(server, "/api/ws").await;

    let mut first = connect_as(&url, Some("alice")).await;
    negotiate(&mut first, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut first, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    // The same subject reconnects and takes the channel over.
    let mut second = connect_as(&url, Some("alice")).await;
    negotiate(&mut second, ID3, &["kind", "op"]).await;
    let attached = call_kind(&mut second, ID4, "op.attach", json!({"op_id": op_id})).await;
    assert_eq!(attached["result"]["attached"], true, "{attached}");

    // The old connection is no longer attached: its frame is refused on its
    // own lane as a plain reply, without ending the channel.
    send_json(&mut first, op_frame(&op_id, "input", 1, "hold")).await;
    let refused = recv_matching(&mut first, |frame| frame.get("error").is_some()).await;
    assert_op_frame_refusal(&refused, error_codes::PHASE_VIOLATION, Some("not_attached"));

    // The attached connection drives it and receives the terminal frame.
    send_json(&mut second, op_frame(&op_id, "input", 1, "hold")).await;
    let done = recv_matching(&mut second, |frame| frame["phase"] == "done").await;
    assert_eq!(done["result"]["input_seq"], 1);

    // A different subject cannot attach or read the op at all.
    let mut intruder = connect_as(&url, Some("bob")).await;
    negotiate(&mut intruder, ID5, &["kind", "op"]).await;
    let denied = call_kind(&mut intruder, ID6, "op.attach", json!({"op_id": op_id})).await;
    assert_eq!(denied["error"]["code"], error_codes::OPS_UNKNOWN);
}

/// A different principal is refused everywhere the registry judges
/// ownership: the op frame, `ops.result` and `ops.cancel`. Each refusal
/// answers as though the op did not exist, so an id outside the caller's
/// tenant is indistinguishable from one that never was.
#[tokio::test]
async fn another_principal_cannot_frame_collect_or_cancel_an_op() {
    let server = principal_server_with(|ctx: RpcRequestCtx| {
        Box::pin(async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let inputs = handle.take_inputs().expect("an op channel");
                tokio::pin!(inputs);
                let _ = inputs.recv().await;
                let _ = handle.complete(json!({"done": true})).await;
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
    });
    let url = spawn(server, "/api/ws").await;
    let mut alice = connect_as(&url, Some("alice")).await;
    negotiate(&mut alice, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut alice, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let mut bob = connect_as(&url, Some("bob")).await;
    negotiate(&mut bob, ID3, &["kind", "op"]).await;

    // Bob's op frame names a different principal: answered, never delivered.
    send_json(&mut bob, op_frame(&op_id, "input", 1, "hold")).await;
    let frame_refused = recv_matching(&mut bob, |frame| frame.get("error").is_some()).await;
    assert_op_frame_refusal(&frame_refused, error_codes::OPS_UNKNOWN, None);

    // Bob cannot collect or cancel Alice's op.
    let collected = call_kind(&mut bob, ID4, OPS_RESULT_METHOD, json!({"op_id": op_id})).await;
    assert_eq!(collected["error"]["code"], error_codes::OPS_UNKNOWN);
    let cancelled = call_kind(&mut bob, ID5, OPS_CANCEL_METHOD, json!({"op_id": op_id})).await;
    assert_eq!(cancelled["error"]["code"], error_codes::OPS_UNKNOWN);

    // Alice still owns a live op and drives it to completion.
    let status = call_kind(&mut alice, ID6, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "pending");
    send_json(&mut alice, op_frame(&op_id, "input", 1, "hold")).await;
    let done = recv_matching(&mut alice, |frame| frame["phase"] == "done").await;
    assert_eq!(done["result"]["done"], true);
}

/// The HTTP transport has no attachment of its own: `op.detach` over HTTP
/// is refused exactly like `op.attach`, so an HTTP caller can never unbind
/// a live WebSocket channel.
#[tokio::test]
async fn http_cannot_detach_a_live_channel() {
    let (seen_tx, _seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("hold", hold_handler(seen_tx))
        .build();
    let url = spawn(server, "/api/ws").await;
    let http_url = url.replace("ws://", "http://");
    let client = http_client();

    let mut owner = connect(&url).await;
    negotiate(&mut owner, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut owner, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let detach = client
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "kind": "call", "id": ID3, "method": "op.detach", "params": {"op_id": op_id}}))
        .send()
        .await
        .expect("http call");
    assert_eq!(detach.status().as_u16(), 200);
    let body: Value = detach.json().await.expect("json body");
    assert_eq!(
        body["error"]["code"],
        plana::jsonrpc::error_codes::INVALID_REQUEST
    );
    assert_eq!(body["error"]["data"]["reason"], "transport_unsupported");

    // The WebSocket owner is still attached.
    let status = call_kind(&mut owner, ID4, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["attached"], true);
}

/// An op begun through the raw registry (`DeferredOps::begin`) has no
/// dispatch acceptance and so cannot be collected through the built-in
/// `ops.result`: the registry is the only source of collectable ops.
#[tokio::test]
async fn an_op_begun_outside_dispatch_is_not_collectable() {
    let server = RpcServer::builder().config(test_config()).build();
    let (_created, handle) = server
        .deferred_ops()
        .begin("raw.work", plana_rpc_server::OutboundHandle::closed())
        .expect("the raw registry accepts the op");
    let op_id = handle.op_id().to_string();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let collected = call_kind(&mut ws, ID2, OPS_RESULT_METHOD, json!({"op_id": op_id})).await;
    assert_eq!(collected["error"]["code"], error_codes::OPS_UNKNOWN);
}

/// The registry is bounded in count as well as in time: once more than
/// `max_entries` ops are retained, the terminal ones go first and a live
/// op is never evicted to make room.
#[test]
fn the_registry_evicts_terminal_entries_first() {
    let ops = plana_rpc_server::PendingOps::with_max_entries(2);
    let owner = plana_rpc_server::OutboundHandle::closed();
    let entry = |op_id: &str, expires_at_ms: i64| {
        plana_rpc_server::AcceptedOp::new(
            op_id.to_string(),
            "m".to_string(),
            1,
            Principal::anonymous(),
            60,
            expires_at_ms,
        )
    };
    ops.register(entry("op-live", i64::MAX), Some(owner.clone()), 1024);
    ops.register(entry("op-done", i64::MAX), Some(owner.clone()), 1024);
    let done = plana::jsonrpc::deferred::DeferredOpOutcome {
        op_id: plana::jsonrpc::deferred::DeferredOpRef::from_wire("op-done"),
        status: plana::jsonrpc::deferred::DeferredOpStatus::Completed,
        method: "m".into(),
        expires_in: 60,
        cancel_requested: false,
        result: Some(json!({})),
        error: None,
    };
    ops.terminal("op-done", &done);
    ops.register(entry("op-new", i64::MAX), Some(owner), 1024);
    assert_eq!(ops.len(), 2, "the bound holds");
    assert!(ops.contains("op-live"), "a live op is never evicted");
    assert!(ops.contains("op-new"));
    assert!(!ops.contains("op-done"), "the terminal op went first");
}

/// An HTTP client for the POST fallback. Installs the rustls provider once
/// so this file's HTTP cases may run first, alone or in any order.
fn http_client() -> reqwest::Client {
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    #[allow(deprecated)]
    PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::new()
}

/// A terminal frame closes the input queue: a worker blocked on
/// `inputs.recv()` wakes at once with `None` instead of waiting for the op
/// window to expire.
#[tokio::test]
async fn a_terminal_frame_releases_a_blocked_worker() {
    let (woke_tx, mut woke_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("blocking", move |ctx: RpcRequestCtx| {
            let woke_tx = woke_tx.clone();
            Box::pin(async move {
                let (created, handle) = ctx.begin_deferred()?;
                tokio::spawn(async move {
                    let mut inputs = handle.take_inputs().expect("an op channel");
                    // Take the one valid frame, then block on the next: a
                    // worker waiting for more input is the one a terminal
                    // frame has to release.
                    let _first = inputs.recv().await;
                    let outcome = inputs.recv().await;
                    let _ = woke_tx.send(outcome.is_none());
                });
                serde_json::to_value(created)
                    .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
            })
        })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "blocking", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    // A valid frame is delivered; the worker now waits for the next one.
    send_json(&mut ws, op_frame(&op_id, "input", 5, "blocking")).await;
    // A replayed seq is a phase violation: the channel ends here and the
    // blocked worker must wake.
    send_json(&mut ws, op_frame(&op_id, "input", 5, "blocking")).await;
    let terminal = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(terminal["error"]["code"], error_codes::PHASE_VIOLATION);

    let woke = tokio::time::timeout(Duration::from_secs(2), woke_rx.recv())
        .await
        .expect("the blocked worker is released when the channel ends");
    assert_eq!(woke, Some(true), "recv() answered None, not a frame");
}

/// The op registry's bound is the deferred registry's NORMALIZED retention:
/// when `max_retained` is configured below `max_pending` the deferred
/// registry raises it, and the op registry must follow, or a live op would be
/// evicted while its outcome is still collectable.
#[tokio::test]
async fn the_registry_bound_follows_the_normalized_retention() {
    let mut config = test_config();
    config.deferred_ops.max_pending = 4;
    config.deferred_ops.max_retained = 2;
    let server = RpcServer::builder()
        .config(config)
        .method_ctx("hold", |ctx: RpcRequestCtx| {
            Box::pin(async move {
                let (created, _handle) = ctx.begin_deferred()?;
                serde_json::to_value(created)
                    .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
            })
        })
        .build();
    assert_eq!(server.pending_ops().max_entries(), 4, "normalized, not raw");
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;

    // Three live ops fit: none is evicted to make room for the next.
    let mut ids = Vec::new();
    for id in [ID2, ID3, ID4] {
        let answer = call_kind(&mut ws, id, "hold", json!({})).await;
        ids.push(answer["op_id"].as_str().expect("op_id").to_string());
    }
    for (index, op_id) in ids.iter().enumerate() {
        let status = call_kind(&mut ws, ID5, "op.status", json!({"op_id": op_id})).await;
        assert_eq!(
            status["result"]["status"], "pending",
            "op {index} is live: {status}"
        );
    }
}

/// The registry never evicts a live op: once every retained entry is live
/// and the bound is reached, a further registration is refused outright
/// (and nothing is inserted), and a dispatch that would need that slot
/// answers `OpRegistryFull` before the deferred entry exists — an explicit
/// refusal the pending cap gives, never a silently dropped op.
#[tokio::test]
async fn a_full_registry_refuses_instead_of_evicting_a_live_op() {
    let registry = plana_rpc_server::PendingOps::with_max_entries(1);
    let live = || {
        plana_rpc_server::AcceptedOp::new(
            plana::jsonrpc::deferred::DeferredOpRef::new_random()
                .as_str()
                .to_string(),
            "m".to_string(),
            1,
            Principal::anonymous(),
            1800,
            i64::MAX,
        )
    };
    let first = live();
    assert!(registry.register(first.clone(), None, 1024));
    // The one slot is taken by a live op: the next registration is refused,
    // and the live op is still there.
    let refused = live();
    assert!(!registry.register(refused.clone(), None, 1024));
    assert!(!registry.contains(&refused.op_id));
    assert!(registry.contains(&first.op_id));
    assert_eq!(registry.len(), 1);

    // Through the dispatch path the same refusal is explicit: the registry
    // is full of a live op, so no deferred entry is created and the caller
    // learns the op registry (not the pending cap) is what filled up.
    let deferred = plana_rpc_server::DeferredOps::new(Default::default());
    let before = deferred.pending_len();
    match deferred.begin_with(
        "m",
        plana_rpc_server::OutboundHandle::closed(),
        plana_rpc_server::OpOwner::new(Principal::anonymous(), 1),
        Some(registry.clone()),
    ) {
        Err(plana_rpc_server::DeferredOpsError::OpRegistryFull { max_entries }) => {
            assert_eq!(max_entries, 1);
        }
        other => panic!("a full registry answers OpRegistryFull, got {other:?}"),
    }
    assert_eq!(deferred.pending_len(), before, "nothing was inserted");
    assert!(registry.contains(&first.op_id), "the live op survives");
}
/// Reservations never exceed the bound: once every slot is either taken or
/// promised, a further reservation is refused. A saturating arithmetic would
/// keep handing out promises past `max_entries` once the promises alone
/// filled it.
#[test]
fn reservations_never_exceed_the_bound() {
    let ops = plana_rpc_server::PendingOps::with_max_entries(2);
    assert!(ops.reserve(), "slot 1");
    assert!(ops.reserve(), "slot 2");
    assert!(!ops.reserve(), "both slots are promised; no third");
    assert!(!ops.reserve(), "and still none");
}

/// The registry is consulted before the deferred entry exists: a refused
/// dispatch leaves no trace in the deferred table either, which is what
/// tells "refused up front" apart from "inserted, then rolled back".
#[tokio::test]
async fn a_refused_dispatch_leaves_no_deferred_entry() {
    let registry = plana_rpc_server::PendingOps::with_max_entries(1);
    let live = || {
        plana_rpc_server::AcceptedOp::new(
            plana::jsonrpc::deferred::DeferredOpRef::new_random()
                .as_str()
                .to_string(),
            "m".to_string(),
            1,
            Principal::anonymous(),
            1800,
            i64::MAX,
        )
    };
    assert!(registry.register(live(), None, 1024));
    let deferred = plana_rpc_server::DeferredOps::new(Default::default());
    let retained = deferred.retained_len();
    let pending = deferred.pending_len();
    assert!(matches!(
        deferred.begin_with(
            "m",
            plana_rpc_server::OutboundHandle::closed(),
            plana_rpc_server::OpOwner::new(Principal::anonymous(), 1),
            Some(registry.clone()),
        ),
        Err(plana_rpc_server::DeferredOpsError::OpRegistryFull { max_entries: 1 })
    ));
    assert_eq!(
        deferred.retained_len(),
        retained,
        "no entry was ever created"
    );
    assert_eq!(deferred.pending_len(), pending);
}
/// A reservation is a claim on a slot: an instrumentation record that
/// arrives while a dispatch holds one is dropped rather than taking the
/// promised slot and letting the dispatch overshoot the bound.
#[test]
fn a_record_cannot_occupy_a_promised_slot() {
    let ops = plana_rpc_server::PendingOps::with_max_entries(2);
    let live = || {
        plana_rpc_server::AcceptedOp::new(
            plana::jsonrpc::deferred::DeferredOpRef::new_random()
                .as_str()
                .to_string(),
            "m".to_string(),
            1,
            Principal::anonymous(),
            1800,
            i64::MAX,
        )
    };
    ops.record(live());
    assert_eq!(ops.len(), 1, "the first record takes the free slot");
    assert!(
        ops.reserve(),
        "the remaining slot is promised to a dispatch"
    );
    ops.record(live());
    assert_eq!(ops.len(), 1, "the record is dropped, not the promise");
    assert!(ops.register(live(), None, 1024), "the dispatch still lands");
    assert_eq!(ops.len(), 2, "the bound holds");
    assert!(!ops.reserve(), "and nothing is left to promise");

    // Every slot promised: a record that arrives now has nothing to take and
    // must be dropped, or the promises that follow would overshoot.
    let ops = plana_rpc_server::PendingOps::with_max_entries(1);
    assert!(ops.reserve(), "the only slot is promised");
    ops.record(live());
    assert_eq!(ops.len(), 0, "a record takes no promised slot");
    assert!(ops.register(live(), None, 1024));
    assert_eq!(ops.len(), 1, "and the bound still holds");
}

/// A dispatch refused for want of a registry slot must not collect a victim
/// on its way out: retention eviction runs only once the registry admitted
/// the op, so a refused dispatch leaves settled results collectable.
#[tokio::test]
async fn a_refused_dispatch_keeps_the_settled_results() {
    let registry = plana_rpc_server::PendingOps::with_max_entries(1);
    let live = plana_rpc_server::AcceptedOp::new(
        plana::jsonrpc::deferred::DeferredOpRef::new_random()
            .as_str()
            .to_string(),
        "m".to_string(),
        1,
        Principal::anonymous(),
        1800,
        i64::MAX,
    );
    assert!(registry.register(live, None, 1024), "the registry is full");

    let config = plana_rpc_server::DeferredOpsConfig {
        max_pending: 1,
        max_retained: 1,
        ..Default::default()
    };
    let deferred = plana_rpc_server::DeferredOps::new(config);
    let (created, handle) = deferred
        .begin("m", plana_rpc_server::OutboundHandle::closed())
        .expect("the first op fits");
    handle
        .complete(json!({"kept": true}))
        .await
        .expect("settled");
    assert!(
        deferred.status(&created.op_id).is_ok(),
        "the result is collectable before the refused dispatch"
    );

    assert!(matches!(
        deferred.begin_with(
            "m",
            plana_rpc_server::OutboundHandle::closed(),
            plana_rpc_server::OpOwner::new(Principal::anonymous(), 1),
            Some(registry),
        ),
        Err(plana_rpc_server::DeferredOpsError::OpRegistryFull { max_entries: 1 })
    ));
    assert!(
        deferred.status(&created.op_id).is_ok(),
        "a refused dispatch leaves the settled result alone"
    );
}
/// A server with the principal hook plus one extra deferring method.
fn principal_server_with(
    handler: impl Fn(
            RpcRequestCtx,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Value, JsonRpcError>> + Send>,
        > + Send
        + Sync
        + 'static,
) -> RpcServer {
    RpcServer::builder()
        .config(test_config())
        .auth(|headers: &HeaderMap, _uri: &Uri| {
            let user = headers
                .get("x-user")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("anonymous")
                .to_string();
            async move { Ok(Arc::new(user) as AuthContext) }
        })
        .principal(principal_hook)
        .method_ctx("hold", handler)
        .build()
}

#[tokio::test]
async fn cancel_settles_the_op_and_the_alias_keeps_its_shape() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("cancellable", |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let mut inputs = handle.take_inputs().expect("an op channel");
                loop {
                    if handle.cancel_requested() {
                        let _ = handle
                            .fail(JsonRpcError::new(
                                error_codes::OPS_CANCELLED,
                                "operation cancelled",
                            ))
                            .await;
                        return;
                    }
                    tokio::select! {
                        input = inputs.recv() => { if input.is_none() { return; } }
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "cancellable", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    // The legacy alias answers the old `OpsCancelResult` shape.
    let cancelled = call_kind(&mut ws, ID3, OPS_CANCEL_METHOD, json!({"op_id": op_id})).await;
    assert_eq!(cancelled["result"]["op_id"], op_id);
    assert_eq!(cancelled["result"]["status"], "pending");
    assert_eq!(cancelled["result"]["cancel_requested"], true);

    let terminal = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(terminal["seq"], 1);
    assert_eq!(terminal["error"]["code"], error_codes::OPS_CANCELLED);

    // `op.cancel` is the same handler under the new name.
    let again = call_kind(&mut ws, ID4, "op.cancel", json!({"op_id": op_id})).await;
    assert_eq!(again["result"]["status"], "failed");
    assert_eq!(again["result"]["cancel_requested"], false);
}

#[tokio::test]
async fn detach_stops_pushes_but_the_op_stays_authoritative() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("detachable", |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                loop {
                    if handle.cancel_requested() {
                        let _ = handle
                            .fail(JsonRpcError::new(
                                error_codes::OPS_CANCELLED,
                                "operation cancelled",
                            ))
                            .await;
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "detachable", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let detached = call_kind(&mut ws, ID3, "op.detach", json!({"op_id": op_id})).await;
    assert_eq!(detached["result"]["attached"], false);

    // No attached connection: an input frame is refused, not delivered.
    send_json(&mut ws, op_frame(&op_id, "input", 1, "detachable")).await;
    let refused = recv_matching(&mut ws, |frame| frame.get("error").is_some()).await;
    assert_op_frame_refusal(&refused, error_codes::PHASE_VIOLATION, Some("not_attached"));

    // The authoritative status still answers, and cancel still reaches the
    // worker even though no frame is pushed back.
    let cancelled = call_kind(&mut ws, ID4, "op.cancel", json!({"op_id": op_id})).await;
    assert_eq!(cancelled["result"]["cancel_requested"], true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let status = call_kind(&mut ws, ID5, "op.status", json!({"op_id": op_id})).await;
        if status["result"]["status"] == "failed" {
            assert_eq!(
                status["result"]["error"]["code"],
                error_codes::OPS_CANCELLED
            );
            assert_eq!(status["result"]["attached"], false);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cancel never settled: {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_input_budget_ends_the_channel_with_32054() {
    let (seen_tx, _seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .config(RpcServerConfig {
            deferred_ops: plana_rpc_server::DeferredOpsConfig {
                max_op_input_bytes: 8,
                ..plana_rpc_server::DeferredOpsConfig::default()
            },
            ..test_config()
        })
        .method_ctx("hold", hold_handler(seen_tx))
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let mut frame = op_frame(&op_id, "input", 1, "hold");
    frame["params"] = json!({"payload": "far too many bytes"});
    send_json(&mut ws, frame).await;
    let terminal = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(terminal["error"]["code"], error_codes::OPS_CAPACITY);
    assert_eq!(terminal["error"]["data"]["detail"], "op_input_bytes");
}

#[tokio::test]
async fn op_status_and_ops_result_answers_keep_their_shapes() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("finish", |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let _ = handle.complete(json!({"done": true})).await;
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "finish", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();
    recv_matching(&mut ws, |frame| frame["phase"] == "done").await;

    let alias = call_kind(&mut ws, ID3, OPS_RESULT_METHOD, json!({"op_id": op_id})).await;
    assert_eq!(alias["result"]["status"], "completed");
    assert_eq!(alias["result"]["result"]["done"], true);
    assert!(
        alias["result"].get("attached").is_none(),
        "the legacy alias keeps the outcome shape: {alias}"
    );

    let status = call_kind(&mut ws, ID4, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "completed");
    assert_eq!(status["result"]["attached"], false);

    // An unknown id is unknown through the authoritative registry, and the
    // answer is the published -32052.
    let unknown = call_kind(&mut ws, ID5, "op.status", json!({"op_id": UNKNOWN_OP})).await;
    assert_eq!(unknown["error"]["code"], error_codes::OPS_UNKNOWN);
}

#[tokio::test]
async fn http_collects_status_but_cannot_attach() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("finish", |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let _ = handle.complete(json!({"done": true})).await;
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let ws_url = spawn(server, "/api/ws").await;
    let http_url = ws_url.replace("ws://", "http://");
    let mut ws = connect(&ws_url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "finish", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();
    recv_matching(&mut ws, |frame| frame["phase"] == "done").await;

    let client = http_client();
    let status = client
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "kind": "call", "id": ID3, "method": "op.status", "params": {"op_id": op_id}}))
        .send()
        .await
        .expect("http call");
    let body: Value = status.json().await.expect("json body");
    assert_eq!(body["kind"], "reply", "{body}");
    assert_eq!(body["result"]["status"], "completed");

    let attach = client
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "kind": "call", "id": ID4, "method": "op.attach", "params": {"op_id": op_id}}))
        .send()
        .await
        .expect("http call");
    let body: Value = attach.json().await.expect("json body");
    assert_eq!(
        body["error"]["code"],
        plana::jsonrpc::error_codes::INVALID_REQUEST
    );
    assert_eq!(body["error"]["data"]["reason"], "transport_unsupported");
}
#[tokio::test]
async fn a_terminal_op_drops_later_client_frames() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx("once", |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let mut inputs = handle.take_inputs().expect("an op channel");
                let first = inputs.recv().await.expect("one input");
                let _ = handle.complete(json!({"seq": first.seq})).await;
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "once", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    send_json(&mut ws, op_frame(&op_id, "input", 1, "once")).await;
    recv_matching(&mut ws, |frame| frame["phase"] == "done").await;
    let before = metrics.snapshot().rejected_op_frames;

    // The channel already emitted its terminal frame: a later frame must not
    // produce a second one.
    send_json(&mut ws, op_frame(&op_id, "input", 2, "once")).await;
    assert_no_op_frame(&mut ws).await;
    assert_eq!(metrics.snapshot().rejected_op_frames, before + 1);
    let status = call_kind(&mut ws, ID6, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "completed");
}

/// Assert no event with this method arrives within `window`. The advisory
/// settlement announcement is the one this file watches for: it must follow the
/// connection the op is attached to, never an old or a stranger connection.
/// Neither a terminal op frame nor an `ops.settled` announcement arrives for
/// `window`. Both conditions share one window on purpose: draining the stream
/// for one of them would leave the other reading an empty socket and passing
/// without ever seeing the frame it is supposed to reject.
async fn assert_no_op_frame_and_no_settlement(ws: &mut Ws, window: Duration) {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        match tokio::time::timeout_at(deadline, recv_json(ws)).await {
            Err(_) => return,
            Ok(frame) => {
                assert_ne!(frame["kind"], "op", "unexpected op frame: {frame}");
                assert_ne!(
                    frame["method"], OPS_SETTLED_METHOD,
                    "unexpected settlement: {frame}"
                );
            }
        }
    }
}

async fn assert_no_event(ws: &mut Ws, method: &str, window: Duration) {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        match tokio::time::timeout_at(deadline, recv_json(ws)).await {
            Err(_) => return,
            Ok(frame) => assert_ne!(frame["method"], method, "unexpected event: {frame}"),
        }
    }
}

/// A handler whose worker holds the op open until the test lets it settle, so a
/// test can rebind or detach the channel while it is still live.
fn hold_until_settled(
    gate: Arc<tokio::sync::Notify>,
) -> impl Fn(
    RpcRequestCtx,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Value, JsonRpcError>> + Send>,
> + Send
       + Sync
       + 'static {
    defer_handler(move |handle| {
        let gate = gate.clone();
        tokio::spawn(async move {
            gate.notified().await;
            let _ = handle.complete(json!({ "settled": true })).await;
        });
    })
}

/// `op.attach` rebinds the advisory `ops.settled` announcement as well as the
/// authoritative channel: the reconnected connection is the one that hears the
/// op settled, and the connection it took over hears nothing.
#[tokio::test]
async fn attach_moves_the_settlement_announcement_to_the_reconnected_connection() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let server = principal_server_with(hold_until_settled(gate.clone()));
    let url = spawn(server, "/api/ws").await;

    let mut first = connect_as(&url, Some("alice")).await;
    negotiate(&mut first, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut first, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    // The same subject reconnects and takes the channel over.
    let mut second = connect_as(&url, Some("alice")).await;
    negotiate(&mut second, ID3, &["kind", "op"]).await;
    let attached = call_kind(&mut second, ID4, "op.attach", json!({"op_id": op_id})).await;
    assert_eq!(attached["result"]["attached"], true, "{attached}");

    // The worker settles after the rebind: both the terminal frame and the
    // advisory announcement follow the attached connection.
    gate.notify_one();
    let done = recv_matching(&mut second, |frame| frame["kind"] == "op").await;
    assert_eq!(done["phase"], "done", "{done}");
    let settled = recv_matching(&mut second, |frame| frame["method"] == OPS_SETTLED_METHOD).await;
    assert_eq!(settled["params"]["op_id"], op_id, "{settled}");
    assert_eq!(settled["params"]["status"], "completed");
    assert_no_event(&mut first, OPS_SETTLED_METHOD, Duration::from_millis(300)).await;
    assert_no_op_frame(&mut first).await;
}

/// `op.detach` moves the advisory announcement to a closed lane: no terminal
/// frame and no `ops.settled` go anywhere, while `op.status` keeps answering
/// authoritatively for the retained outcome.
#[tokio::test]
async fn detach_silences_the_announcement_and_keeps_the_status_authoritative() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let server = principal_server_with(hold_until_settled(gate.clone()));
    let url = spawn(server, "/api/ws").await;

    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut ws, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    let detached = call_kind(&mut ws, ID3, "op.detach", json!({"op_id": op_id})).await;
    assert_eq!(detached["result"]["attached"], false, "{detached}");

    // The worker settles with nobody attached: neither the terminal frame nor
    // the advisory announcement is pushed.
    gate.notify_one();
    assert_no_op_frame_and_no_settlement(&mut ws, Duration::from_millis(300)).await;

    // The outcome is still collectable: the authoritative path never depended
    // on the push lane.
    let status = call_kind(&mut ws, ID4, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "completed", "{status}");
    assert_eq!(status["result"]["result"]["settled"], true);
}

/// A stranger cannot move or silence the owner's announcement: ownership is
/// proven before anything is rebound, so a refused `op.detach` leaves the
/// channel (and its announcement target) exactly where it was.
#[tokio::test]
async fn a_stranger_cannot_move_the_settlement_announcement() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let server = principal_server_with(hold_until_settled(gate.clone()));
    let url = spawn(server, "/api/ws").await;

    let mut alice = connect_as(&url, Some("alice")).await;
    negotiate(&mut alice, ID1, &["kind", "op"]).await;
    let answer = call_kind(&mut alice, ID2, "hold", json!({})).await;
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();

    // Bob may not detach or attach an op he does not own.
    let mut bob = connect_as(&url, Some("bob")).await;
    negotiate(&mut bob, ID3, &["kind", "op"]).await;
    let denied = call_kind(&mut bob, ID4, "op.detach", json!({"op_id": op_id})).await;
    assert_eq!(
        denied["error"]["code"],
        error_codes::OPS_UNKNOWN,
        "{denied}"
    );
    let denied = call_kind(&mut bob, ID5, "op.attach", json!({"op_id": op_id})).await;
    assert_eq!(
        denied["error"]["code"],
        error_codes::OPS_UNKNOWN,
        "{denied}"
    );
    let status = call_kind(&mut alice, ID6, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(
        status["result"]["attached"], true,
        "the owner is still attached: {status}"
    );

    // The settlement still reaches the owner, never the stranger.
    gate.notify_one();
    let settled = recv_matching(&mut alice, |frame| frame["method"] == OPS_SETTLED_METHOD).await;
    assert_eq!(settled["params"]["op_id"], op_id, "{settled}");
    assert_no_event(&mut bob, OPS_SETTLED_METHOD, Duration::from_millis(300)).await;
}
