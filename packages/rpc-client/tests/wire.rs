//! The client half of wire v1: capability negotiation and the dialect it
//! settles, op sessions, the event hub, and the HTTP boundary.
//!
//! Every test drives the real wire. The kind side is a real
//! `plana-rpc-server`; the legacy side is a hand-rolled WebSocket peer, because
//! the whole point of the section is what happens when the server does *not*
//! speak the handshake.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use plana::jsonrpc::deferred::DeferredOpStatus;
use plana::jsonrpc::error_codes;
use plana::jsonrpc::wire::OpPhase;
use plana::jsonrpc::JsonRpcError;
use plana_rpc_client::{
    post_rpc, ClientFeatures, ConnectionState, Dialect, OpAccepted, OpError, OpEvent, RpcClient,
    RpcClientConfig, RpcError,
};
use plana_rpc_server::{RpcRequestCtx, RpcServer, RpcServerConfig};

const ECHO: &str = "echo";
const ACCEPT: &str = "slow.upstream";
const RECAP: &str = "recap";
const HOLD: &str = "hold";

/// Bind a server on a random loopback port and return its ws URL.
async fn spawn(server: RpcServer) -> String {
    let app = server.mount_at("/api/ws");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("ws://{addr}/api/ws")
}

fn test_config() -> RpcServerConfig {
    RpcServerConfig {
        idle_timeout: Duration::from_secs(5),
        dispatch_stall_limit: Duration::from_secs(2),
        ..RpcServerConfig::default()
    }
}

/// The shortest server that can answer a call and accept a long task.
fn basic_server() -> RpcServer {
    RpcServer::builder()
        .config(test_config())
        .method(ECHO, |params: Value| async move { Ok(params) })
        .method_ctx(ACCEPT, |ctx: RpcRequestCtx| async move {
            ctx.defer(|_handle| async move { Ok(json!({ "completed": true })) })
        })
        .build()
}

/// A peer that predates wire v1: it knows no `rpc.negotiate`, and every answer
/// it sends is the legacy response shape.
async fn spawn_legacy_peer() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(message)) = ws.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let Some(method) = frame.get("method").and_then(Value::as_str) else {
                        continue;
                    };
                    let id = frame.get("id").cloned().unwrap_or(Value::Null);
                    let reply = if method == "rpc.negotiate" {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "Method not found: rpc.negotiate"}
                        })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": frame.get("params").cloned().unwrap_or(Value::Null)
                        })
                    };
                    if ws
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    format!("ws://{addr}/legacy")
}

async fn wait_connected(client: &RpcClient) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if client.state() == ConnectionState::Connected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never connected"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait out one forced reconnect: leaves `Connected` and comes back.
async fn reconnect(client: &RpcClient) {
    let mut states = client.subscribe_state();
    client.force_reconnect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut left = false;
    loop {
        let state = *states.borrow_and_update();
        if state != ConnectionState::Connected {
            left = true;
        }
        if left && state == ConnectionState::Connected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never reconnected"
        );
        let _ = tokio::time::timeout(Duration::from_millis(50), states.changed()).await;
    }
}

fn accepted(answer: &Value, method: &str) -> OpAccepted {
    OpAccepted::parse(answer, method).expect("the call was accepted as a long task")
}

#[tokio::test]
async fn a_kind_client_negotiates_the_kind_dialect() {
    let url = spawn(basic_server()).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;

    let negotiated = client.negotiated().expect("a negotiated connection");
    assert_eq!(negotiated.protocol_version, 1);
    assert_eq!(negotiated.dialect(), Dialect::Kind);
    assert_eq!(client.dialect(), Dialect::Kind);
    assert!(negotiated.server.contains(ClientFeatures::KIND));
    assert!(negotiated.server.contains(ClientFeatures::OP));
    // The default declaration never asks for fan-out.
    assert!(!negotiated.server.contains(ClientFeatures::EVENT_FANOUT));
    assert!(!negotiated.client.contains(ClientFeatures::EVENT_FANOUT));

    assert_eq!(client.call(ECHO, json!({"n": 1})).await.unwrap()["n"], 1);

    // A kind acceptance carries no result at all; `call` normalizes it to the
    // handle object both dialects share.
    let answer = client.call(ACCEPT, json!({})).await.expect("an acceptance");
    assert!(answer.get("result").is_none(), "{answer}");
    let accepted = accepted(&answer, ACCEPT);
    assert!(accepted.expires_in > 0);
    assert!(accepted.expires_at.is_some(), "{answer}");
    let outcome = client
        .op(accepted.op_id.as_str())
        .await_done(Duration::from_secs(5))
        .await
        .expect("the outcome");
    assert_eq!(outcome.status, DeferredOpStatus::Completed);
}

#[tokio::test]
async fn a_legacy_client_still_works_against_a_kind_server() {
    let url = spawn(basic_server()).await;
    // Declaring nothing is exactly what the pre-wire client was: no kind, no
    // op channel. The dual server answers in the legacy shape.
    let client = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            features: ClientFeatures::empty(),
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&client).await;
    assert_eq!(client.dialect(), Dialect::Legacy);
    assert_eq!(client.call(ECHO, json!({"n": 2})).await.unwrap()["n"], 2);

    // The legacy acceptance is `result: {op_id, expires_in}` — the same handle,
    // reached through the other shape.
    let answer = client.call(ACCEPT, json!({})).await.expect("an acceptance");
    let accepted = accepted(&answer, ACCEPT);
    assert!(accepted.expires_in > 0);

    // Collection falls back to `ops.result` polling.
    let outcome = client
        .op(accepted.op_id.as_str())
        .await_done(Duration::from_secs(5))
        .await
        .expect("the outcome");
    assert_eq!(outcome.status, DeferredOpStatus::Completed);

    // A client that declared nothing may not push events either: the server
    // would drop them, so the refusal is local and explicit.
    let error = client
        .send_event("watch.tick", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(error, RpcError::Unsupported { .. }), "{error:?}");

    // The op channel does not exist on this connection, and says so.
    let error = client
        .op(accepted.op_id.as_str())
        .send_input(json!({"more": true}))
        .await
        .unwrap_err();
    assert!(matches!(error, OpError::Unsupported { .. }), "{error:?}");
}

#[tokio::test]
async fn the_handshake_can_be_disabled() {
    let url = spawn(basic_server()).await;
    let client = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            negotiate: false,
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&client).await;
    assert_eq!(client.dialect(), Dialect::Legacy);
    assert_eq!(client.call(ECHO, json!({"n": 3})).await.unwrap()["n"], 3);
}

#[tokio::test]
async fn a_kind_client_downgrades_to_a_peer_without_the_handshake() {
    let url = spawn_legacy_peer().await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;

    let negotiated = client.negotiated().expect("a connection");
    assert_eq!(negotiated.dialect(), Dialect::Legacy);
    assert!(!negotiated.server.contains(ClientFeatures::KIND));
    // What this client asked for is still visible, so a caller can tell a
    // downgrade from a plainly legacy configuration.
    assert!(negotiated.client.contains(ClientFeatures::KIND));

    assert_eq!(client.call(ECHO, json!({"n": 4})).await.unwrap()["n"], 4);

    // The fourth quadrant of the matrix: a client that declares nothing at all
    // against the same peer. Nothing can be downgraded, and calls still work.
    let legacy = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            features: ClientFeatures::empty(),
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&legacy).await;
    assert_eq!(legacy.dialect(), Dialect::Legacy);
    assert!(!legacy
        .negotiated()
        .expect("a connection")
        .client
        .contains(ClientFeatures::KIND));
    assert_eq!(legacy.call(ECHO, json!({"n": 5})).await.unwrap()["n"], 5);
}

/// A server whose worker asks one question and settles with the answer.
fn ask_server() -> RpcServer {
    RpcServer::builder()
        .config(test_config())
        .method_ctx(RECAP, |ctx: RpcRequestCtx| async move {
            ctx.defer(|handle| async move {
                let Some(mut inputs) = handle.take_inputs() else {
                    return Err(JsonRpcError::internal_error("the op has no channel"));
                };
                while let Some(input) = inputs.recv().await {
                    match input.phase {
                        OpPhase::Input => {
                            handle.progress(Some(json!({"step": 1}))).map_err(|error| {
                                JsonRpcError::internal_error(&error.to_string())
                            })?;
                            handle
                                .ask(Some(json!({"question": "name?"})))
                                .map_err(|error| {
                                    JsonRpcError::internal_error(&error.to_string())
                                })?;
                        }
                        OpPhase::Answer => {
                            return Ok(json!({
                                "ref": input.ask_ref,
                                "answer": input.params,
                            }));
                        }
                        _ => {}
                    }
                }
                Err(JsonRpcError::internal_error("the client never answered"))
            })
        })
        .build()
}

#[tokio::test]
async fn an_op_session_drives_input_ask_answer_and_done() {
    let url = spawn(ask_server()).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;

    let answer = client.call(RECAP, json!({})).await.expect("an acceptance");
    let accepted = accepted(&answer, RECAP);
    let session = client.op(accepted.op_id.as_str());
    // The handle → method pairing came from the acceptance itself: an op frame
    // that named another method would end the channel.
    assert_eq!(session.method(), Some(RECAP));

    let seq = session
        .send_input(json!({"want": "ask"}))
        .await
        .expect("input admitted");
    assert_eq!(seq, 1);

    match session.next().await.expect("progress") {
        OpEvent::Progress { seq, params } => {
            assert_eq!(seq, 1);
            assert_eq!(params.expect("payload")["step"], 1);
        }
        other => panic!("expected progress, got {other:?}"),
    }
    let ask_seq = match session.next().await.expect("ask") {
        OpEvent::Ask { seq, params } => {
            assert_eq!(params.expect("payload")["question"], "name?");
            seq
        }
        other => panic!("expected an ask, got {other:?}"),
    };
    assert_eq!(ask_seq, 2);

    let answer_seq = session
        .answer(ask_seq, json!({"name": "celestia"}))
        .await
        .expect("answer admitted");
    assert_eq!(answer_seq, 2);

    match session.next().await.expect("done") {
        OpEvent::Done { seq, result } => {
            assert_eq!(seq, 3);
            let result = result.expect("result");
            assert_eq!(result["ref"], 2);
            assert_eq!(result["answer"]["name"], "celestia");
        }
        other => panic!("expected done, got {other:?}"),
    }

    // The terminal frame is delivered once; the outcome is the authoritative
    // read and the channel bookkeeping comes with it.
    assert!(matches!(session.next().await, Err(OpError::Ended)));
    let status = session.status().await.expect("status");
    assert_eq!(status.outcome.status, DeferredOpStatus::Completed);
    assert!(status.is_settled());
    assert_eq!(status.outcome.method, RECAP);
    assert!(status.channel.is_some());

    // Cancelling a settled op is a no-op the server records honestly.
    let cancel = session.cancel().await.expect("cancel answer");
    assert!(!cancel.cancel_requested);
}

/// A server whose worker acknowledges input with progress and never settles.
fn hold_server() -> RpcServer {
    RpcServer::builder()
        .config(test_config())
        .method_ctx(HOLD, |ctx: RpcRequestCtx| async move {
            ctx.defer(|handle| async move {
                let Some(mut inputs) = handle.take_inputs() else {
                    return Err(JsonRpcError::internal_error("the op has no channel"));
                };
                while let Some(input) = inputs.recv().await {
                    if input.phase == OpPhase::Input {
                        let _ = handle.progress(Some(json!({"echo": input.seq})));
                    }
                }
                std::future::pending::<()>().await;
                Ok(json!({}))
            })
        })
        .build()
}

#[tokio::test]
async fn op_frames_route_to_their_own_session_and_status_is_authoritative() {
    let url = spawn(hold_server()).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;

    let first = accepted(&client.call(HOLD, json!({})).await.unwrap(), HOLD);
    let second = accepted(&client.call(HOLD, json!({})).await.unwrap(), HOLD);
    assert_ne!(first.op_id, second.op_id);
    let first_session = client.op(first.op_id.as_str());
    let second_session = client.op(second.op_id.as_str());

    first_session
        .send_input(json!({"go": 1}))
        .await
        .expect("input admitted");
    match first_session.next().await.expect("progress") {
        OpEvent::Progress { params, .. } => assert_eq!(params.expect("payload")["echo"], 1),
        other => panic!("expected progress, got {other:?}"),
    }
    // The other op's channel saw nothing: frames are routed by `op_id`.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), second_session.next())
            .await
            .is_err(),
        "a frame for another op leaked into this session"
    );

    // The task never settles: the wait reports the deadline instead of
    // hanging, and the authoritative read still answers.
    let error = first_session
        .await_done(Duration::from_millis(120))
        .await
        .unwrap_err();
    assert!(matches!(error, OpError::Deadline(_)), "{error:?}");
    let status = first_session.status().await.expect("status");
    assert_eq!(status.outcome.status, DeferredOpStatus::Pending);
    assert!(status.attached());
    assert_eq!(status.outcome.result, None);

    // A zero deadline never waits.
    assert!(matches!(
        first_session.await_done(Duration::ZERO).await,
        Err(OpError::Deadline(_))
    ));
}

#[tokio::test]
async fn an_op_channel_is_reattached_after_a_reconnect() {
    let url = spawn(hold_server()).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;

    let accepted = accepted(&client.call(HOLD, json!({})).await.unwrap(), HOLD);
    let session = client.op(accepted.op_id.as_str());
    assert!(session.attach().await.expect("attached").attached());

    reconnect(&client).await;

    // `input` from the new connection is refused: the channel still belongs to
    // the connection that accepted it. An op frame carries no id, so the
    // refusal lands on the diagnostic breadcrumb instead of a call error.
    session
        .send_input(json!({"go": 1}))
        .await
        .expect("the frame is admitted");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while client.last_refusal().is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the server never refused the stranded input"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let refusal = client.last_refusal().expect("a refusal");
    let data = refusal.data.clone().expect("refusal data");
    assert_eq!(data["reason"], "op_frame_refused");
    assert_eq!(data["detail"], "not_attached");

    // Re-attaching rebinds the channel to this connection; input flows again.
    assert!(session.attach().await.expect("re-attached").attached());
    let seq = session
        .send_input(json!({"go": 2}))
        .await
        .expect("input after the re-attach");
    assert_eq!(seq, 2);
    match session.next().await.expect("progress") {
        OpEvent::Progress {
            seq: progress,
            params,
        } => {
            assert_eq!(progress, 1);
            assert_eq!(params.expect("payload")["echo"], 2);
        }
        other => panic!("expected progress, got {other:?}"),
    }

    // Detached pushes stop, the outcome stays collectable.
    assert!(!session.detach().await.expect("detached").attached());
    assert!(session.status().await.expect("status").channel.is_some());
}

#[tokio::test]
async fn events_fan_out_to_the_subscription_and_the_notification_lane() {
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .method(ECHO, |params: Value| async move { Ok(params) })
        .build();
    let hub = server.hub().expect("a hub");
    let url = spawn(server).await;
    let client = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            features: ClientFeatures::default_declared().union(ClientFeatures::EVENT_FANOUT),
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&client).await;
    assert!(client
        .negotiated()
        .expect("negotiated")
        .supports(ClientFeatures::EVENT_FANOUT));

    let mut notifications = client.subscribe_notifications();
    let mut subscription = client.subscribe("chat.message").await.expect("subscribed");
    assert_eq!(subscription.topic(), "chat.message");
    assert_eq!(subscription.subscriptions(), 1);

    let report = hub.publish("chat.message", json!({"text": "hi"}));
    assert_eq!(report.delivered, 1);

    let event = tokio::time::timeout(Duration::from_secs(3), subscription.recv())
        .await
        .expect("an event")
        .expect("delivered");
    assert_eq!(event.topic, "chat.message");
    assert_eq!(event.params.expect("payload")["text"], "hi");

    // The pre-wire notification lane still sees the same push, in the shape a
    // subscriber written before wire v1 already reads.
    let notification = tokio::time::timeout(Duration::from_secs(3), notifications.recv())
        .await
        .expect("a notification")
        .expect("delivered");
    assert_eq!(notification["method"], "chat.message");
    assert_eq!(notification["params"]["text"], "hi");

    // Leaving the topic drops the local receiver with it.
    let answer = subscription.unsubscribe().await.expect("unsubscribed");
    assert_eq!(answer, 0);
}

#[tokio::test]
async fn resubscribe_replays_the_topics_a_reconnect_forgot() {
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .build();
    let hub = server.hub().expect("a hub");
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).event_fanout(true).build();
    wait_connected(&client).await;

    let mut subscription = client
        .subscribe("build.progress")
        .await
        .expect("subscribed");
    hub.publish("build.progress", json!({"n": 1}));
    let event = tokio::time::timeout(Duration::from_secs(3), subscription.recv())
        .await
        .expect("an event")
        .expect("delivered");
    assert_eq!(event.params.expect("payload")["n"], 1);
    assert_eq!(hub.subscribers("build.progress"), 1);

    reconnect(&client).await;
    // Nothing is inherited: the hub keys subscriptions by connection.
    assert_eq!(hub.subscribers("build.progress"), 0);
    assert_eq!(hub.publish("build.progress", json!({"n": 2})).delivered, 0);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), subscription.recv())
            .await
            .is_err(),
        "a subscription must not survive the reconnect by itself"
    );

    assert_eq!(client.resubscribe().await.expect("replayed"), 1);
    assert_eq!(hub.subscribers("build.progress"), 1);
    hub.publish("build.progress", json!({"n": 3}));
    let event = tokio::time::timeout(Duration::from_secs(3), subscription.recv())
        .await
        .expect("an event after the replay")
        .expect("delivered");
    assert_eq!(event.params.expect("payload")["n"], 3);
}

#[tokio::test]
async fn a_subscription_needs_the_declaration_and_the_hub() {
    // The server mounts the hub, the client never declared fan-out.
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;
    let error = client.subscribe("chat.message").await.unwrap_err();
    assert_eq!(error.code(), Some(error_codes::INVALID_REQUEST));
    assert_eq!(error.reason(), Some("feature_required"));
    assert_eq!(error.detail(), Some("client_not_declared"));
    assert_eq!(error.feature(), Some("event-fanout"));

    // The client declared fan-out, the instance mounts no hub.
    let url = spawn(RpcServer::builder().config(test_config()).build()).await;
    let client = RpcClient::builder().url(&url).event_fanout(true).build();
    wait_connected(&client).await;
    assert!(!client
        .negotiated()
        .expect("negotiated")
        .supports(ClientFeatures::EVENT_FANOUT));
    let error = client.subscribe("chat.message").await.unwrap_err();
    assert_eq!(error.reason(), Some("feature_required"));
    assert_eq!(error.detail(), Some("server_disabled"));
}

#[tokio::test]
async fn topic_refusals_surface_with_their_reasons() {
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).event_fanout(true).build();
    wait_connected(&client).await;

    let error = client.subscribe("   ").await.unwrap_err();
    assert_eq!(error.code(), Some(error_codes::INVALID_PARAMS));
    assert_eq!(error.reason(), Some("topic_empty"));

    let error = client.subscribe(&"x".repeat(200)).await.unwrap_err();
    assert_eq!(error.reason(), Some("topic_too_long"));
}

#[tokio::test]
async fn the_http_transport_refuses_websocket_only_methods() {
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .method(ECHO, |params: Value| async move { Ok(params) })
        .build();
    let url = spawn(server).await;
    let http = url.replacen("ws://", "http://", 1);

    // A plain call still works over the one-shot POST transport.
    let answered = post_rpc(&http, ECHO, json!({"n": 9}), Duration::from_secs(5))
        .await
        .expect("echo over HTTP");
    assert_eq!(answered["n"], 9);

    for method in [
        "event.subscribe",
        "event.unsubscribe",
        "op.attach",
        "op.detach",
    ] {
        let error = post_rpc(&http, method, json!({"topic": "t"}), Duration::from_secs(5))
            .await
            .unwrap_err();
        match error {
            RpcError::Unsupported {
                method: named,
                detail,
            } => {
                assert_eq!(named, method);
                assert!(detail.contains("WebSocket"), "{detail}");
            }
            other => panic!("expected a local refusal for {method}, got {other:?}"),
        }
    }
}

/// The client-side method names are duplicated from `plana-rpc-server` (the
/// client crate does not depend on it); this pins the duplication so a rename
/// on either side fails here instead of on the wire.
#[test]
fn the_method_names_match_the_server() {
    assert_eq!(
        plana_rpc_client::NEGOTIATE_METHOD,
        plana_rpc_server::NEGOTIATE_METHOD
    );
    assert_eq!(
        plana_rpc_client::OP_STATUS_METHOD,
        plana_rpc_server::OP_STATUS_METHOD
    );
    assert_eq!(
        plana_rpc_client::OP_CANCEL_METHOD,
        plana_rpc_server::OP_CANCEL_METHOD
    );
    assert_eq!(
        plana_rpc_client::OP_ATTACH_METHOD,
        plana_rpc_server::OP_ATTACH_METHOD
    );
    assert_eq!(
        plana_rpc_client::OP_DETACH_METHOD,
        plana_rpc_server::OP_DETACH_METHOD
    );
    assert_eq!(
        plana_rpc_client::EVENT_SUBSCRIBE_METHOD,
        plana_rpc_server::EVENT_SUBSCRIBE_METHOD
    );
    assert_eq!(
        plana_rpc_client::EVENT_UNSUBSCRIBE_METHOD,
        plana_rpc_server::EVENT_UNSUBSCRIBE_METHOD
    );
    assert_eq!(
        plana_rpc_client::PROTOCOL_VERSION,
        plana_rpc_server::PROTOCOL_VERSION
    );
    // The legacy aliases the client falls back to are the plana ones.
    assert_eq!(plana_rpc_client::OP_CANCEL_METHOD, "op.cancel",);
}

/// The heartbeat is rendered by the dialect like every other outbound frame.
/// A hand-built notification would be a legacy frame on a kind connection: it
/// keeps the migration metric above zero (the entry condition for `strict`),
/// and a `strict` server rejects it as `missing_kind`, so the heartbeat could
/// never be acked again.
#[tokio::test]
async fn the_heartbeat_is_rendered_in_the_negotiated_dialect() {
    let server = basic_server();
    let metrics = server.wire_metrics();
    let url = spawn(server).await;
    let client = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            heartbeat_interval: Duration::from_millis(40),
            heartbeat_timeout: Duration::from_secs(2),
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&client).await;
    assert_eq!(client.dialect(), Dialect::Kind, "the peer speaks v1");

    // Let several heartbeats go out.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let snapshot = metrics.snapshot();
    assert_eq!(
        snapshot.legacy_frames, 0,
        "a kind connection must not emit legacy frames: {snapshot:?}"
    );
    assert_eq!(
        snapshot.invalid_frames, 0,
        "the heartbeat is a frame the peer accepts: {snapshot:?}"
    );
    assert!(
        client.last_refusal().is_none(),
        "the heartbeat is not refused"
    );
}

/// A `strict` instance is the destination of this migration: the client must
/// be able to talk to one, including with the heartbeat running.
#[tokio::test]
async fn a_strict_server_serves_a_call_and_acks_the_heartbeat() {
    let mut config = test_config();
    config.wire_mode = plana::jsonrpc::wire::WireMode::Strict;
    let server = RpcServer::builder()
        .config(config)
        .method(ECHO, |params: Value| async move { Ok(params) })
        .build();
    let metrics = server.wire_metrics();
    let url = spawn(server).await;
    let client = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            heartbeat_interval: Duration::from_millis(40),
            heartbeat_timeout: Duration::from_secs(2),
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&client).await;
    assert_eq!(client.dialect(), Dialect::Kind);

    let answered: Value = client
        .call(ECHO, json!({ "n": 1 }))
        .await
        .expect("a strict server answers a kind call");
    assert_eq!(answered["n"], 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snapshot = metrics.snapshot();
    assert_eq!(
        snapshot.invalid_frames, 0,
        "nothing was refused: {snapshot:?}"
    );
    assert_eq!(
        snapshot.legacy_frames, 0,
        "nothing was legacy: {snapshot:?}"
    );
}

/// The one-shot POST transport has no handshake, so it sends the wire-v1
/// shape: a `strict` server requires `kind`, and the looser modes parse it
/// too. Before this, a POST could not reach a strict instance at all (400).
#[tokio::test]
async fn the_post_transport_reaches_a_strict_server() {
    let mut config = test_config();
    config.wire_mode = plana::jsonrpc::wire::WireMode::Strict;
    let server = RpcServer::builder()
        .config(config)
        .method(ECHO, |params: Value| async move { Ok(params) })
        .build();
    let url = spawn(server).await.replace("ws://", "http://");
    let answered = post_rpc(&url, ECHO, json!({ "n": 7 }), Duration::from_secs(5))
        .await
        .expect("a strict server answers a kind POST");
    assert_eq!(answered["n"], 7);
}

/// Two sessions for one op share one client sequence: the server enforces the
/// sequence per op, so a second session starting over at 1 would replay a seq
/// and settle a live op as failed.
#[tokio::test]
async fn two_sessions_for_one_op_share_the_client_sequence() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx(HOLD, |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let mut inputs = handle.take_inputs().expect("an op channel");
                let mut seen = 0u64;
                while let Some(input) = inputs.recv().await {
                    if input.phase == OpPhase::Input {
                        seen += 1;
                        if seen == 2 {
                            let _ = handle.complete(json!({ "inputs": seen })).await;
                            return;
                        }
                    }
                }
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;
    let answer: Value = client.call(HOLD, json!({})).await.expect("accepted");
    let accepted = OpAccepted::parse(&answer, HOLD).expect("an op handle");

    // Both sessions stay alive: one task streams, another sends. They must
    // continue one sequence, because the server enforces it per op.
    let first = client.op_with_method(accepted.op_id.as_str(), HOLD);
    let second = client.op_with_method(accepted.op_id.as_str(), HOLD);
    let one = first
        .send_input(json!({ "from": "first" }))
        .await
        .expect("first frame");
    let two = second
        .send_input(json!({ "from": "second" }))
        .await
        .expect("second frame continues the sequence");
    assert_eq!((one, two), (1, 2), "one sequence per op, not per session");

    // A replay would have settled the op as failed with -32056.
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        second.await_done(Duration::from_secs(2)),
    )
    .await
    .expect("the op settled")
    .expect("collected");
    assert!(
        outcome.error.is_none(),
        "the op was not killed by a replay: {outcome:?}"
    );
    assert_eq!(outcome.result.unwrap()["inputs"], 2);
}

/// `supports` answers for the capability the peer actually gates on:
/// `client-events` is the client's half alone, because the server never
/// announces it back.
#[tokio::test]
async fn client_events_support_reads_the_client_half() {
    let server = basic_server();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).event_fanout(false).build();
    wait_connected(&client).await;
    let negotiated = client.negotiated().expect("negotiated");
    assert!(
        negotiated
            .client
            .contains(plana_rpc_client::ClientFeatures::CLIENT_EVENTS),
        "the default declaration includes client-events"
    );
    assert!(
        negotiated.supports(plana_rpc_client::ClientFeatures::CLIENT_EVENTS),
        "the client half is what this capability reads: {negotiated:?}"
    );
}

/// A session rebuilt for a handle the caller restored from persisted state
/// joins a channel that may already be past seq 1. Its first frame must be
/// accepted, not reported as a gap — and a terminal frame must not be swallowed
/// by that check.
#[tokio::test]
async fn a_rebuilt_session_accepts_a_first_frame_past_seq_one() {
    // The worker pushes a burst, so the handle's early buffer overflows and the
    // replay a rebuilt session sees starts at a seq well above 1. That first
    // frame must be accepted: the server's chain is the authority, not this
    // reader's assumption.
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx(RECAP, |ctx: RpcRequestCtx| async move {
            ctx.defer(|handle| async move {
                for step in 0..24 {
                    handle.progress(Some(json!({ "step": step })))?;
                }
                Ok(json!({ "completed": true }))
            })
        })
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;
    let answer: Value = client.call(RECAP, json!({})).await.expect("accepted");
    let accepted = OpAccepted::parse(&answer, RECAP).expect("an op handle");

    // Nobody subscribes while the burst goes out.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let rebuilt = client.op_with_method(accepted.op_id.as_str(), RECAP);
    let first = tokio::time::timeout(Duration::from_secs(2), rebuilt.next())
        .await
        .expect("the buffer replayed something");
    let event = match first {
        Ok(event) => event,
        Err(OpError::Ended) => {
            // The terminal frame alone survived; the status is authoritative.
            let status = rebuilt.status().await.expect("status");
            assert!(status.is_settled(), "the op settled: {status:?}");
            return;
        }
        Err(error) => panic!("a rebuilt session must accept its first frame: {error:?}"),
    };
    assert!(
        event.seq() > 1,
        "the burst overflowed the buffer, so the replay starts past seq 1: {}",
        event.seq()
    );
}

/// Topic routing is exact: subscribing to `chat` must never receive
/// `chat.message` frames.
#[tokio::test]
async fn topic_routing_is_exact_and_not_a_prefix_match() {
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .build();
    let hub = server.hub().expect("the hub is mounted");
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).event_fanout(true).build();
    wait_connected(&client).await;

    let mut short = client.subscribe("chat").await.expect("subscribed");
    let mut long = client.subscribe("chat.message").await.expect("subscribed");
    tokio::time::sleep(Duration::from_millis(100)).await;
    hub.publish("chat.message", json!({ "text": "hi" }));

    let received = tokio::time::timeout(Duration::from_secs(2), long.recv())
        .await
        .expect("the exact topic hears its frame")
        .expect("a frame");
    assert_eq!(
        received
            .params
            .as_ref()
            .and_then(|params| params.get("text")),
        Some(&json!("hi"))
    );
    let leaked = tokio::time::timeout(Duration::from_millis(200), short.recv()).await;
    assert!(
        leaked.is_err(),
        "a prefix subscription must not hear it: {leaked:?}"
    );
}

/// `await_done` survives a missed terminal frame: when the advisory frame never
/// reaches the session, the authoritative `op.status` is what still answers.
#[tokio::test]
async fn await_done_falls_back_to_the_authoritative_status() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx(RECAP, |ctx: RpcRequestCtx| async move {
            ctx.defer(|_handle| async move { Ok(json!({ "completed": true })) })
        })
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder()
        .url(&url)
        .config(RpcClientConfig {
            op_poll_initial: Duration::from_millis(20),
            op_poll_max: Duration::from_millis(50),
            ..RpcClientConfig::default()
        })
        .build();
    wait_connected(&client).await;
    let answer: Value = client.call(RECAP, json!({})).await.expect("accepted");
    let accepted = OpAccepted::parse(&answer, RECAP).expect("an op handle");

    // Hold a session while the op settles, then drop it without reading: the
    // terminal frame went to a receiver that is gone, and a broadcast sender
    // never replays for a later subscriber. Nothing is left to replay, so the
    // wait can only answer through the authoritative status.
    let doomed = client.op_with_method(accepted.op_id.as_str(), RECAP);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(doomed);

    let rebuilt = client.op_with_method(accepted.op_id.as_str(), RECAP);
    let outcome = tokio::time::timeout(
        Duration::from_secs(4),
        rebuilt.await_done(Duration::from_secs(2)),
    )
    .await
    .expect("await_done answered")
    .expect("the status fallback collected it");
    assert_eq!(outcome.result.unwrap()["completed"], true);
}

/// Dropping every session must not reset the op's client sequence: the
/// documented `op_with_method` path rebuilds a session for a live handle, and a
/// replayed seq makes the server settle that op as failed.
#[tokio::test]
async fn rebuilding_a_session_continues_the_client_sequence() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx(HOLD, |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let mut inputs = handle.take_inputs().expect("an op channel");
                let mut seen = 0u64;
                while let Some(input) = inputs.recv().await {
                    if input.phase == OpPhase::Input {
                        seen += 1;
                        if seen == 2 {
                            let _ = handle.complete(json!({ "inputs": seen })).await;
                            return;
                        }
                    }
                }
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;
    let answer: Value = client.call(HOLD, json!({})).await.expect("accepted");
    let accepted = OpAccepted::parse(&answer, HOLD).expect("an op handle");

    let one = {
        let first = client.op_with_method(accepted.op_id.as_str(), HOLD);
        let seq = first
            .send_input(json!({ "n": 1 }))
            .await
            .expect("first frame");
        seq
    };
    // Every session is gone; the op is still live.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rebuilt = client.op_with_method(accepted.op_id.as_str(), HOLD);
    let two = rebuilt
        .send_input(json!({ "n": 2 }))
        .await
        .expect("the rebuilt session continues the sequence");
    assert_eq!((one, two), (1, 2), "the counter outlives the sessions");

    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        rebuilt.await_done(Duration::from_secs(2)),
    )
    .await
    .expect("the op settled")
    .expect("collected");
    assert!(
        outcome.error.is_none(),
        "a rebuilt session must not kill the op with a replay: {outcome:?}"
    );
}

/// A frame that arrives after every session for its handle is gone must still
/// reach the next one: the channel entry outlives its receivers, and a `send`
/// into a sender nobody listens to is a silent drop.
#[tokio::test]
async fn frames_that_arrive_between_sessions_are_not_lost() {
    let server = RpcServer::builder()
        .config(test_config())
        .method_ctx(HOLD, |ctx: RpcRequestCtx| async move {
            let (created, handle) = ctx.begin_deferred()?;
            tokio::spawn(async move {
                let mut inputs = handle.take_inputs().expect("an op channel");
                while let Some(input) = inputs.recv().await {
                    if input.phase == OpPhase::Input {
                        // Push after the caller has dropped its session.
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        let _ = handle.progress(Some(json!({ "late": true })));
                        let _ = handle.complete(json!({ "done": true })).await;
                        return;
                    }
                }
            });
            serde_json::to_value(created)
                .map_err(|error| JsonRpcError::internal_error(&error.to_string()))
        })
        .build();
    let url = spawn(server).await;
    let client = RpcClient::builder().url(&url).build();
    wait_connected(&client).await;
    let answer: Value = client.call(HOLD, json!({})).await.expect("accepted");
    let accepted = OpAccepted::parse(&answer, HOLD).expect("an op handle");

    {
        let session = client.op_with_method(accepted.op_id.as_str(), HOLD);
        session
            .send_input(json!({ "go": true }))
            .await
            .expect("input");
        // Dropped before the worker's frames go out: the channel entry exists,
        // but nothing is listening when they arrive.
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let rebuilt = client.op_with_method(accepted.op_id.as_str(), HOLD);
    let mut phases = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(2), rebuilt.next()).await {
            Ok(Ok(event)) => {
                phases.push(event.phase());
                if event.is_terminal() {
                    break;
                }
            }
            Ok(Err(OpError::Ended)) => break,
            Ok(Err(error)) => panic!("the buffered frames were not replayed: {error:?}"),
            Err(_) => panic!("a frame pushed between sessions was lost: {phases:?}"),
        }
    }
    assert!(
        phases.contains(&OpPhase::Progress),
        "the progress frame reached the rebuilt session: {phases:?}"
    );
}
