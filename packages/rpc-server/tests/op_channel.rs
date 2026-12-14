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
use plana::jsonrpc::deferred::{OPS_CANCEL_METHOD, OPS_RESULT_METHOD};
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

    // An id this server never issued: answered on the sender's lane.
    let mut stranger = connect(&url).await;
    negotiate(&mut stranger, ID3, &["kind", "op"]).await;
    send_json(&mut stranger, op_frame(UNKNOWN_OP, "input", 1, "hold")).await;
    let unknown = recv_matching(&mut stranger, |frame| frame["phase"] == "error").await;
    assert_eq!(unknown["op_id"], UNKNOWN_OP);
    assert_eq!(unknown["error"]["code"], error_codes::OPS_UNKNOWN);

    // A same-principal connection that is not attached may not drive the op,
    // and the refusal does not end it.
    send_json(&mut stranger, op_frame(&op_id, "input", 1, "hold")).await;
    let unattached = recv_matching(&mut stranger, |frame| frame["phase"] == "error").await;
    assert_eq!(unattached["op_id"], op_id);
    assert_eq!(unattached["error"]["code"], error_codes::PHASE_VIOLATION);
    assert_eq!(unattached["error"]["data"]["detail"], "not_attached");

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

    // The old connection is no longer attached: its frame is refused without
    // ending the channel.
    send_json(&mut first, op_frame(&op_id, "input", 1, "hold")).await;
    let refused = recv_matching(&mut first, |frame| frame["phase"] == "error").await;
    assert_eq!(refused["error"]["data"]["detail"], "not_attached");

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
    let refused = recv_matching(&mut ws, |frame| frame["phase"] == "error").await;
    assert_eq!(refused["error"]["data"]["detail"], "not_attached");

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
    assert_eq!(body["error"]["code"], error_codes::INVALID_REQUEST);
    assert_eq!(body["error"]["data"]["reason"], "transport_unsupported");
}

/// An HTTP client for the POST fallback (the workspace reqwest ships rustls
/// without a crypto provider; install one once, order-independently).
fn http_client() -> reqwest::Client {
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    #[allow(deprecated)]
    PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::new()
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
