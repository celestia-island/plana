//! Wire-v1 dual-mode conformance for the server: frame classification, the
//! three lanes, op acceptance, and the HTTP call-only boundary.
//!
//! The executable form of the profile section on negotiated capabilities:
//! every test drives the real wire (WebSocket, plus the HTTP POST fallback)
//! and asserts on frames and on the counters a deployment would monitor.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use plana::jsonrpc::{error_codes, WireMode};
use plana_rpc_server::{AcceptedOp, PendingOps, RpcRequestCtx, RpcServer, RpcServerConfig};

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Canonical UUIDv7 ids: the only id shape a kind frame accepts.
const ID1: &str = "01912345-6789-7abc-8def-0123456789ab";
const ID2: &str = "01912345-6789-7abc-8def-0123456789ac";
const ID3: &str = "01912345-6789-7abc-8def-0123456789ad";

/// Op handles are UUIDs too; these name one op and one stale op.
const OP_ID: &str = "01912345-6789-7abc-8def-0123456789ae";
const STALE_OP_ID: &str = "01912345-6789-7abc-8def-0123456789af";

/// Bind a server on a random loopback port and return its ws/http base URL.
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
    let (stream, _resp) = tokio_tungstenite::connect_async(url).await.unwrap();
    stream
}

async fn send_json(ws: &mut Ws, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn send_raw(ws: &mut Ws, text: &str) {
    ws.send(Message::Text(text.to_string().into()))
        .await
        .unwrap();
}

/// Read the next JSON object frame off the wire (notifications included).
async fn recv_json(ws: &mut Ws) -> Value {
    loop {
        let msg = ws.next().await.expect("a frame").unwrap();
        if let Message::Text(text) = msg {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

/// Read frames until one matches, bounded by a deadline.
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

/// One request/response round trip; id-less frames (events, heartbeat acks)
/// are skipped.
async fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    send_json(
        ws,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
    recv_matching(ws, |frame| frame.get("id").is_some()).await
}

/// A kind call with a canonical UUID id.
async fn call_kind(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    send_json(
        ws,
        json!({"jsonrpc": "2.0", "kind": "call", "id": id, "method": method, "params": params}),
    )
    .await;
    recv_matching(ws, |frame| frame.get("id").is_some()).await
}

/// Declare capabilities with a kind call and return the handshake answer.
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

fn base_server() -> RpcServer {
    RpcServer::builder()
        .config(RpcServerConfig {
            idle_timeout: Duration::from_secs(5),
            dispatch_stall_limit: Duration::from_secs(2),
            ..RpcServerConfig::default()
        })
        .method("echo", |params: Value| async move { Ok(params) })
        .build()
}

#[tokio::test]
async fn negotiated_peer_gets_kind_frames_and_a_legacy_peer_does_not() {
    let server = base_server();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;

    // A peer that negotiated `kind` gets kind replies.
    let mut kind_ws = connect(&url).await;
    let handshake = negotiate(&mut kind_ws, ID1, &["kind", "op"]).await;
    assert_eq!(handshake["protocol_version"], 1);
    assert_eq!(handshake["wire_mode"], "dual");
    let answer = call_kind(&mut kind_ws, ID2, "echo", json!({"hello": "wire"})).await;
    assert_eq!(answer["kind"], "reply", "{answer}");
    assert_eq!(answer["id"], ID2);
    assert_eq!(answer["result"]["hello"], "wire");

    // A peer that did not negotiate keeps the legacy shape, id echo included.
    let mut legacy_ws = connect(&url).await;
    let legacy = call(&mut legacy_ws, "legacy-1", "echo", json!({"x": 1})).await;
    assert!(legacy.get("kind").is_none(), "{legacy}");
    assert_eq!(legacy["id"], "legacy-1");
    assert_eq!(legacy["result"]["x"], 1);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.legacy_frames, 1, "dual mode counts legacy frames");
    assert!(snapshot.reply_frames >= 2);
}

#[tokio::test]
async fn strict_refuses_legacy_and_answers_kind() {
    let server = RpcServer::builder()
        .wire_mode(WireMode::Strict)
        .method("echo", |params: Value| async move { Ok(params) })
        .build();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    // A legacy request is refused as a missing kind, not answered as if it
    // were a wire call.
    let refused = call(&mut ws, "legacy-2", "echo", json!({})).await;
    assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
    assert_eq!(refused["error"]["data"]["reason"], "missing_kind");
    assert_eq!(refused["id"], Value::Null);
    assert_eq!(refused["kind"], "reply", "strict answers in kind frames");

    // A kind call is served normally.
    let answer = call_kind(&mut ws, ID1, "echo", json!({"ok": true})).await;
    assert_eq!(answer["kind"], "reply");
    assert_eq!(answer["result"]["ok"], true);
    assert_eq!(
        metrics.snapshot().legacy_frames,
        0,
        "a strict server never classifies a legacy frame"
    );
}

#[tokio::test]
async fn legacy_mode_always_answers_the_legacy_shape() {
    let server = RpcServer::builder()
        .wire_mode(WireMode::Legacy)
        .method("echo", |params: Value| async move { Ok(params) })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    // Even a peer that says it speaks kind gets the legacy shape: a `legacy`
    // instance is the pre-wire server by definition.
    let handshake = negotiate(&mut ws, ID1, &["kind"]).await;
    let answer = call_kind(&mut ws, ID2, "echo", json!({"ok": true})).await;
    assert!(answer.get("kind").is_none(), "{answer}");
    assert_eq!(answer["result"]["ok"], true);
    assert_eq!(handshake["wire_mode"], "legacy");
}

#[tokio::test]
async fn parse_and_shape_failures_are_layered() {
    let server = base_server();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    // Syntax: -32700, id null.
    send_raw(&mut ws, "{not json").await;
    let parse = recv_json(&mut ws).await;
    assert_eq!(parse["error"]["code"], error_codes::PARSE_ERROR);
    assert_eq!(parse["id"], Value::Null);

    // A legacy frame carrying a method AND a result would be read twice.
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 42, "method": "echo", "result": {}}),
    )
    .await;
    let ambiguous = recv_json(&mut ws).await;
    assert_eq!(ambiguous["error"]["code"], error_codes::INVALID_REQUEST);
    assert_eq!(ambiguous["error"]["data"]["reason"], "invalid_shape");

    // An unknown kind is a frame-shape error, not a parse error.
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "task", "id": 7, "method": "echo"}),
    )
    .await;
    let unknown = recv_json(&mut ws).await;
    assert_eq!(unknown["error"]["code"], error_codes::INVALID_REQUEST);
    assert_eq!(unknown["error"]["data"]["reason"], "unknown_kind");

    // A known kind with an unknown phase.
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "op", "op_id": ID1, "phase": "cancelled", "seq": 1, "method": "m"}),
    )
    .await;
    let phase = recv_json(&mut ws).await;
    assert_eq!(phase["error"]["data"]["reason"], "phase_unknown");

    // The connection survives every refusal.
    let alive = call(&mut ws, "after-errors", "echo", json!({"ok": 1})).await;
    assert_eq!(alive["result"]["ok"], 1);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.ambiguous_frames, 1);
    assert!(snapshot.invalid_frames >= 3, "{snapshot:?}");
}

#[tokio::test]
async fn events_require_the_client_events_feature() {
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .method("echo", |params: Value| async move { Ok(params) })
        .on_client_event(move |event: plana_rpc_server::ClientEvent<'_>| {
            let _ = event_tx.send((
                event.method.to_string(),
                event.params.clone(),
                event.connection_id,
                event.principal.as_str().to_string(),
            ));
        })
        .build();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    // Without the feature, a kind event is a direction violation.
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "event", "method": "watch.event", "params": {"a": 1}}),
    )
    .await;
    let refused = recv_json(&mut ws).await;
    assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
    assert_eq!(refused["error"]["data"]["reason"], "direction_violation");
    assert_eq!(metrics.snapshot().rejected_client_events, 1);

    // After declaring it, the event is accepted (one-way: no reply).
    negotiate(&mut ws, ID1, &["kind", "client-events"]).await;
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "event", "method": "watch.event", "params": {"a": 2}}),
    )
    .await;
    let (method, params, connection_id, principal) =
        tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("the hook must observe the event")
            .expect("hook payload");
    assert_eq!(method, "watch.event");
    assert_eq!(params["a"], 2);
    assert_ne!(connection_id, 0, "a socket connection has a real id");
    assert_eq!(principal, "anonymous");
    assert_eq!(metrics.snapshot().client_events, 1);

    // No error reply was queued: the next reply is the echo answer.
    let alive = call_kind(&mut ws, ID2, "echo", json!({"ok": 2})).await;
    assert_eq!(alive["id"], ID2);
    assert_eq!(alive["result"]["ok"], 2);
}

#[tokio::test]
async fn legacy_notifications_keep_their_silent_behaviour() {
    let server = base_server();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    // Pre-wire clients sent non-heartbeat notifications into the void; the
    // dual server keeps that instead of turning them into an error loop.
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "method": "watch.event", "params": {}}),
    )
    .await;
    let alive = call(&mut ws, "after-notify", "echo", json!({"ok": 3})).await;
    assert_eq!(alive["id"], "after-notify");
    assert_eq!(metrics.snapshot().rejected_client_events, 1);

    // Heartbeat is the documented exception: acked on the control lane in the
    // dialect the peer used (legacy notification here).
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "method": "Base.Heartbeat"}),
    )
    .await;
    let ack = recv_json(&mut ws).await;
    assert_eq!(ack["method"], "Base.HeartbeatAck");
    assert!(ack.get("kind").is_none());
}

#[tokio::test]
async fn heartbeat_is_acked_in_both_dialects() {
    let server = base_server();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind"]).await;

    // A kind event heartbeat (no client-events needed: it is a control frame).
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "event", "method": "Base.Heartbeat"}),
    )
    .await;
    let ack = recv_json(&mut ws).await;
    assert_eq!(ack["kind"], "event");
    assert_eq!(ack["method"], "Base.HeartbeatAck");
}

#[tokio::test]
async fn op_acceptance_is_recorded_and_resolved() {
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = RpcServer::builder()
        .method_ctx("slow.upstream", move |ctx: RpcRequestCtx| {
            let input_tx = input_tx.clone();
            async move {
                let (created, handle) = ctx.begin_deferred()?;
                let mut inputs = handle.take_inputs().expect("a fresh op channel");
                tokio::spawn(async move {
                    while let Some(input) = inputs.recv().await {
                        let _ = input_tx.send(input);
                    }
                });
                serde_json::to_value(created)
                    .map_err(|e| plana::jsonrpc::JsonRpcError::internal_error(&e.to_string()))
            }
        })
        .method("echo", |params: Value| async move { Ok(params) })
        .build();
    let metrics = server.wire_metrics();
    let pending = server.pending_ops();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;

    // The acceptance reply carries the op handle and its window, never a
    // result; the server records it as pending before answering.
    let answer = call_kind(&mut ws, ID2, "slow.upstream", json!({})).await;
    assert_eq!(answer["kind"], "reply", "{answer}");
    assert!(answer.get("result").is_none(), "{answer}");
    let op_id = answer["op_id"].as_str().expect("op_id").to_string();
    assert_eq!(op_id.len(), 36, "op ids are UUIDs: {op_id}");
    assert_eq!(answer["expires_in"], 1800);
    assert!(
        answer["expires_at"].as_i64().expect("expires_at") > 1_600_000_000_000,
        "the acceptance also carries an absolute expiry"
    );
    let accepted = pending.get(&op_id).expect("the op is recorded");
    assert_eq!(accepted.method, "slow.upstream");
    assert_eq!(accepted.expires_in, 1800);

    // A client input frame is delivered to the worker (not merely counted).
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "op", "op_id": op_id, "phase": "input", "seq": 1, "method": "slow.upstream", "params": {"answer": "x"}}),
    )
    .await;
    let delivered = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
        .await
        .expect("the worker must receive the input")
        .expect("input payload");
    assert_eq!(delivered.seq, 1);
    assert_eq!(delivered.params.expect("params")["answer"], "x");
    assert_eq!(metrics.snapshot().op_frames, 1);

    // This build never issued an ask: the channel answers with a terminal
    // error frame carrying -32056 and the op's real server seq (1 here).
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "op", "op_id": op_id, "phase": "answer", "seq": 2, "ref": 1, "method": "slow.upstream", "params": {"answer": "y"}}),
    )
    .await;
    let terminal = recv_matching(&mut ws, |frame| frame["kind"] == "op").await;
    assert_eq!(terminal["phase"], "error");
    assert_eq!(terminal["op_id"], op_id);
    assert_eq!(
        terminal["seq"], 1,
        "the terminal frame carries the real seq"
    );
    assert_eq!(terminal["error"]["code"], -32056);
    assert_eq!(terminal["error"]["data"]["reason"], "phase_violation");
    assert_eq!(terminal["error"]["data"]["detail"], "no_outstanding_ask");

    // The terminal frame does not delete the op: `op.status` stays
    // authoritative until the window closes.
    let status = call_kind(&mut ws, ID3, "op.status", json!({"op_id": op_id})).await;
    assert_eq!(status["result"]["status"], "failed", "{status}");
    assert_eq!(status["result"]["error"]["code"], -32056);
    assert_eq!(status["result"]["attached"], false);
    assert_eq!(status["result"]["next_seq"], 2);
    assert!(pending.contains(&op_id), "a settled op stays queryable");
}

#[tokio::test]
async fn op_frames_require_the_op_feature() {
    let server = base_server();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind"]).await;

    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "op", "op_id": ID2, "phase": "input", "seq": 1, "method": "echo"}),
    )
    .await;
    let refused = recv_json(&mut ws).await;
    assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
    assert_eq!(refused["error"]["data"]["reason"], "direction_violation");
}

#[tokio::test]
async fn client_replies_are_ignored_without_a_pairing() {
    let server = base_server();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    // A reply frame this server never asked for is ignored with a warning,
    // never answered (a reply cannot be answered).
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "reply", "id": ID1, "result": {"unsolicited": true}}),
    )
    .await;
    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 9, "result": {"legacy": true}}),
    )
    .await;
    let alive = call(&mut ws, "after-replies", "echo", json!({"ok": 5})).await;
    assert_eq!(alive["id"], "after-replies");
    assert_eq!(metrics.snapshot().unmatched_replies, 2);
}

/// An HTTP client for the POST fallback.
///
/// The workspace reqwest ships rustls without a crypto provider, so one is
/// installed before the first client is built. A `Once` makes every HTTP
/// test safe to run first, alone or in any order: no test may depend on a
/// sibling having already installed the process-wide provider.
/// Deprecated since rustls 0.23.48 (no post-quantum); see the sibling call
/// sites. MUT:allow-removed — that is how the pin was verified.
fn http_client() -> reqwest::Client {
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    #[allow(deprecated)]
    PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::new()
}

#[tokio::test]
async fn http_serves_calls_only() {
    let server = base_server();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let http_url = url.replace("ws://", "http://");
    let client = http_client();

    // A kind call is served with a kind reply.
    let resp = client
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "kind": "call", "id": ID1, "method": "echo", "params": {"x": 1}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["kind"], "reply");
    assert_eq!(body["result"]["x"], 1);

    // A legacy request keeps the legacy answer.
    let resp = client
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "id": "http-legacy", "method": "echo", "params": {"x": 2}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert!(body.get("kind").is_none(), "{body}");
    assert_eq!(body["result"]["x"], 2);

    // event / op / negotiate cannot ride this transport.
    for frame in [
        json!({"jsonrpc": "2.0", "kind": "event", "method": "watch.event"}),
        json!({"jsonrpc": "2.0", "kind": "op", "op_id": ID2, "phase": "input", "seq": 1, "method": "m"}),
        json!({"jsonrpc": "2.0", "kind": "call", "id": ID3, "method": "rpc.negotiate", "params": {"features": ["kind"]}}),
    ] {
        let resp = client.post(&http_url).json(&frame).send().await.unwrap();
        assert_eq!(
            resp.status(),
            200,
            "semantic refusal is an app error: {frame}"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], error_codes::INVALID_REQUEST);
        assert_eq!(body["error"]["data"]["reason"], "transport_unsupported");
    }

    // An unparseable body stays HTTP 400.
    let resp = client
        .post(&http_url)
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(metrics.snapshot().legacy_frames, 1);
}

#[tokio::test]
async fn a_deferred_dispatch_that_stalls_answers_32051() {
    let server = RpcServer::builder()
        .config(RpcServerConfig {
            idle_timeout: Duration::from_secs(5),
            dispatch_stall_limit: Duration::from_millis(120),
            ..RpcServerConfig::default()
        })
        .method_ctx("slow.stall", |ctx: RpcRequestCtx| async move {
            ctx.defer(|_handle| async move { Ok(json!({"settled": true})) })?;
            // The upstream was handed off, but this handler keeps the dispatch
            // busy past the liveness guard: the caller must still learn the op
            // it can collect.
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(json!({"never": "reached"}))
        })
        .method("echo", |params: Value| async move { Ok(params) })
        .build();
    let pending = server.pending_ops();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    let started = Instant::now();
    let answer = call(&mut ws, "stall-1", "slow.stall", json!({})).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(answer["error"]["code"], -32051, "{answer}");
    assert_eq!(answer["error"]["data"]["stalled"], true);
    assert_eq!(answer["error"]["data"]["limit_ms"], 120);
    let op_id = answer["error"]["data"]["op_id"]
        .as_str()
        .expect("the stalled answer still carries the op handle")
        .to_string();
    assert_eq!(answer["error"]["data"]["expires_in"], 1800);
    assert!(pending.contains(&op_id));

    // The worker kept running and settled: the op is collectable.
    let outcome = call(&mut ws, "collect-1", "ops.result", json!({"op_id": op_id})).await;
    assert_eq!(outcome["result"]["status"], "completed");
    assert_eq!(outcome["result"]["result"]["settled"], true);

    // The connection stayed healthy after the stall.
    let alive = call(&mut ws, "after-stall", "echo", json!({"ok": 6})).await;
    assert_eq!(alive["result"]["ok"], 6);
}

#[tokio::test]
async fn push_lane_drops_never_block_the_reply_lane() {
    const BURST: usize = 500;
    let server = RpcServer::builder()
        .config(RpcServerConfig {
            idle_timeout: Duration::from_secs(5),
            dispatch_stall_limit: Duration::from_secs(2),
            push_lane_capacity: 2,
            ..RpcServerConfig::default()
        })
        .method_ctx("spam", |ctx: RpcRequestCtx| async move {
            let mut dropped = 0;
            for index in 0..BURST {
                if ctx
                    .outbound
                    .push_event("tick", json!({ "i": index }))
                    .is_err()
                {
                    dropped += 1;
                }
            }
            Ok(json!({ "dropped": dropped }))
        })
        .build();
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;

    let started = Instant::now();
    let answer = call(&mut ws, "spam-1", "spam", json!({})).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a saturated push lane must never delay the reply"
    );
    let dropped = answer["result"]["dropped"].as_u64().expect("drop count") as usize;
    assert!(
        dropped >= BURST - 2,
        "the burst cannot fit in a two-frame push lane: dropped={dropped}"
    );
    assert!(metrics.snapshot().push_dropped >= (BURST - 2) as u64);
    assert_eq!(metrics.snapshot().push_frames, 2);

    // The two queued events are still delivered (advisory, best-effort).
    let first = recv_matching(&mut ws, |frame| frame["method"] == "tick").await;
    assert!(first["params"]["i"].as_u64().is_some());
}

/// A handler that began a deferred op and then answered with an error has
/// no caller for that op: its registry slot is freed at once (abandoned, not
/// merely flagged) and it never enters the acceptance table, so a failing
/// handler cannot fill the pending window.
#[tokio::test]
async fn an_errored_handler_abandons_its_deferred_op_on_both_planes() {
    let server = RpcServer::builder()
        .method_ctx("flaky.upstream", |ctx: RpcRequestCtx| async move {
            let (_created, _handle) = ctx.begin_deferred()?;
            Err::<Value, _>(plana::jsonrpc::JsonRpcError::internal_error(
                "upstream refused",
            ))
        })
        .build();
    let registry = server.deferred_ops().clone();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "op"]).await;

    let answer = call_kind(&mut ws, ID2, "flaky.upstream", json!({})).await;
    assert_eq!(answer["kind"], "reply");
    assert_eq!(answer["error"]["code"], -32603);
    assert!(answer.get("op_id").is_none(), "no handle is promised");
    // The registry slot is what a bare cancel flag would have kept reserved
    // until the window closed.
    assert_eq!(registry.pending_len(), 0, "the WS slot is freed at once");

    // The HTTP plane abandons the same way.
    let http_url = url.replace("ws://", "http://");
    let response = http_client()
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "id": "http-1", "method": "flaky.upstream", "params": {}}))
        .send()
        .await
        .expect("http call");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("json body");
    assert_eq!(body["error"]["code"], -32603);
    assert_eq!(registry.pending_len(), 0, "the HTTP slot is freed too");
}

/// An op-acceptance reply is a legal answer to a reverse call: the handler
/// learns the op handle instead of being left with a pairing that never
/// resolves.
#[tokio::test]
async fn an_op_acceptance_reply_completes_a_reverse_call() {
    let slot: Arc<Mutex<Option<Value>>> = Arc::default();
    let arm_slot = slot.clone();
    let check_slot = slot.clone();
    let server = RpcServer::builder()
        .method_ctx("reverse.arm", move |ctx: RpcRequestCtx| {
            let slot = arm_slot.clone();
            async move {
                let (call_id, receiver) = ctx
                    .outbound
                    .call("client.slow", Some(json!({})))
                    .map_err(|_| {
                        plana::jsonrpc::JsonRpcError::internal_error("reverse call unavailable")
                    })?;
                tokio::spawn(async move {
                    let outcome = receiver.resolved().await.and_then(Result::ok);
                    *slot.lock().unwrap() = outcome;
                });
                Ok(json!({ "call_id": call_id }))
            }
        })
        .method_ctx("reverse.check", move |_ctx: RpcRequestCtx| {
            let check_slot = check_slot.clone();
            async move { Ok(json!({ "reply": check_slot.lock().unwrap().clone() })) }
        })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "reverse-call"]).await;

    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "call", "id": ID2, "method": "reverse.arm", "params": {}}),
    )
    .await;
    let armed = recv_matching(&mut ws, |frame| {
        frame["kind"] == "reply" && frame["id"] == ID2
    })
    .await;
    let call_id = armed["result"]["call_id"]
        .as_str()
        .expect("the armed call carries its id")
        .to_string();
    let _outbound = recv_matching(&mut ws, |frame| frame["kind"] == "call").await;

    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "reply", "id": call_id, "op_id": OP_ID, "expires_in": 1800}),
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let checked = call_kind(&mut ws, ID3, "reverse.check", json!({})).await;
        let reply = &checked["result"]["reply"];
        if !reply.is_null() {
            assert_eq!(reply["op_id"], OP_ID);
            assert_eq!(reply["expires_in"], 1800);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the op-acceptance reply never completed the call"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An acceptance whose window has closed is no longer live: the pending
/// table forgets it and a late op frame for it is refused, so the table is
/// bounded by the live window and never by history.
#[tokio::test]
async fn an_expired_acceptance_retires_itself() {
    let pending = PendingOps::default();
    let fresh = AcceptedOp::new(
        OP_ID,
        "slow.upstream",
        1,
        plana_rpc_server::Principal::anonymous(),
        1800,
        i64::MAX,
    );
    let mut stale = fresh.clone();
    stale.op_id = STALE_OP_ID.to_string();
    stale.expires_at_ms = 0;
    pending.record(fresh.clone());
    pending.record(stale.clone());
    assert!(pending.contains(&fresh.op_id));
    assert!(
        !pending.contains(&stale.op_id),
        "a closed window is not live"
    );
    assert!(pending.get(&stale.op_id).is_none());

    // The next recording sweeps the stale entry out of the table entirely.
    pending.record(fresh.clone());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.retire_expired(), 0);
    assert!(pending.remove(&fresh.op_id).is_some());
}

/// The reverse-call hook end to end: a handler sends a server-initiated call,
/// the peer answers with a `reply` frame, and the pairing delivers the value
/// back to the handler side. Dispatch stays on the read loop, so the handler
/// *arms* the call and a worker awaits it (waiting inline would deadlock the
/// reader that has to deliver the reply).
#[tokio::test]
async fn a_client_reply_completes_a_reverse_call() {
    let slot: Arc<Mutex<Option<Value>>> = Arc::default();
    let arm_slot = slot.clone();
    let check_slot = slot.clone();
    let server = RpcServer::builder()
        .method_ctx("reverse.arm", move |ctx: RpcRequestCtx| {
            let slot = arm_slot.clone();
            async move {
                let (call_id, receiver) = ctx
                    .outbound
                    .call("client.pong", Some(json!({"n": 1})))
                    .map_err(|_| {
                    plana::jsonrpc::JsonRpcError::internal_error("reverse call unavailable")
                })?;
                tokio::spawn(async move {
                    let outcome = receiver.resolved().await.and_then(Result::ok);
                    *slot.lock().unwrap() = outcome;
                });
                Ok(json!({ "call_id": call_id }))
            }
        })
        .method_ctx("reverse.check", move |_ctx: RpcRequestCtx| {
            let slot = check_slot.clone();
            async move { Ok(json!({ "reply": slot.lock().unwrap().clone() })) }
        })
        .build();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "reverse-call"]).await;

    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "call", "id": ID2, "method": "reverse.arm", "params": {}}),
    )
    .await;
    let armed = recv_matching(&mut ws, |frame| {
        frame["kind"] == "reply" && frame["id"] == ID2
    })
    .await;
    let call_id = armed["result"]["call_id"]
        .as_str()
        .expect("the armed call carries its id")
        .to_string();

    // The server-initiated call rides the push lane as a kind call.
    let outbound = recv_matching(&mut ws, |frame| {
        frame["kind"] == "call" && frame["id"] == call_id.as_str()
    })
    .await;
    assert_eq!(outbound["method"], "client.pong");
    assert_eq!(outbound["params"]["n"], 1);

    send_json(
        &mut ws,
        json!({"jsonrpc": "2.0", "kind": "reply", "id": call_id, "result": {"pong": true}}),
    )
    .await;

    // The pairing hands the reply to the worker; poll until it lands.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let checked = call_kind(&mut ws, ID3, "reverse.check", json!({})).await;
        let reply = &checked["result"]["reply"];
        if !reply.is_null() {
            assert_eq!(reply["pong"], true);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the reply never completed the call"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
