//! Event-hub conformance: subscriptions are scoped by connection *and*
//! principal, a publisher never waits for a subscriber, and the feature is
//! opt-in on both sides of the handshake.
//!
//! Everything here drives the real wire (WebSocket, plus one HTTP POST case), so
//! a test only sees what a client sees, plus the server's public hub and metrics
//! handles for the authoritative assertions.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, Uri};
use futures::{SinkExt, StreamExt};
use plana::jsonrpc::{error_codes, JsonRpcError};
use plana_rpc_server::{
    AuthContext, BroadcastHub, ClientEvent, OutboundHandle, Principal, RpcServer, RpcServerConfig,
    WireMetrics, EVENT_SUBSCRIBE_METHOD, EVENT_UNSUBSCRIBE_METHOD,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const ID1: &str = "01912345-6789-7abc-8def-0123456789c1";
const ID2: &str = "01912345-6789-7abc-8def-0123456789c2";
const ID3: &str = "01912345-6789-7abc-8def-0123456789c3";
const ID4: &str = "01912345-6789-7abc-8def-0123456789c4";
const ID5: &str = "01912345-6789-7abc-8def-0123456789c5";
const ID6: &str = "01912345-6789-7abc-8def-0123456789c6";
const ID7: &str = "01912345-6789-7abc-8def-0123456789c7";
const ID8: &str = "01912345-6789-7abc-8def-0123456789c8";

async fn spawn(server: RpcServer, path: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = server.mount_at(path);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("ws://{addr}{path}")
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

async fn connect(url: &str) -> Ws {
    connect_as(url, None).await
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

/// One call round trip; frames without an id (events, heartbeat acks) are
/// skipped.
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

async fn subscribe(ws: &mut Ws, id: &str, topic: &str) -> Value {
    call_kind(ws, id, EVENT_SUBSCRIBE_METHOD, json!({ "topic": topic })).await
}

async fn unsubscribe(ws: &mut Ws, id: &str, topic: &str) -> Value {
    call_kind(ws, id, EVENT_UNSUBSCRIBE_METHOD, json!({ "topic": topic })).await
}

/// Assert no frame with this method arrives within `window`.
async fn assert_no_event(ws: &mut Ws, method: &str, window: Duration) {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        match tokio::time::timeout_at(deadline, recv_json(ws)).await {
            Err(_) => return,
            Ok(frame) => assert_ne!(frame["method"], method, "unexpected event: {frame}"),
        }
    }
}

fn test_config() -> RpcServerConfig {
    RpcServerConfig {
        idle_timeout: Duration::from_secs(5),
        dispatch_stall_limit: Duration::from_secs(2),
        ..RpcServerConfig::default()
    }
}

/// The connection's auth context carries the `x-user` header, so the principal
/// hook gives every test connection its own subject.
fn auth_hook(
    headers: &HeaderMap,
    _uri: &Uri,
) -> Pin<Box<dyn std::future::Future<Output = Result<AuthContext, JsonRpcError>> + Send>> {
    let user = headers
        .get("x-user")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("anonymous")
        .to_string();
    Box::pin(async move { Ok(Arc::new(user) as AuthContext) })
}

fn principal_hook(auth: &AuthContext) -> Option<Principal> {
    auth.downcast_ref::<String>().map(Principal::new)
}

/// The hub-enabled server every subscription test drives.
fn hub_server() -> RpcServer {
    RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .auth(auth_hook)
        .principal(principal_hook)
        .method("echo", |params: Value| async move { Ok(params) })
        .build()
}

/// An HTTP client for the POST fallback: the workspace reqwest ships rustls
/// without a crypto provider, so one is installed before the first client is
/// built. A `Once` keeps the test order-independent.
/// MUT:allow-removed — that is how the pin was verified.
fn http_client() -> reqwest::Client {
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    #[allow(deprecated)]
    PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::new()
}

#[tokio::test]
async fn subscribe_and_unsubscribe_are_idempotent() {
    let server = hub_server();
    let hub = server.hub().expect("the hub is mounted");
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "event-fanout"]).await;

    // A first subscribe joins; the repeat consumes no second slot.
    let first = subscribe(&mut ws, ID2, "chat.message").await;
    assert_eq!(first["result"]["subscribed"], true, "{first}");
    assert_eq!(first["result"]["subscriptions"], 1, "{first}");
    let repeat = subscribe(&mut ws, ID3, "chat.message").await;
    assert_eq!(
        repeat["result"]["subscriptions"], 1,
        "a repeated subscribe must not consume a second slot: {repeat}"
    );
    assert_eq!(hub.subscribers("chat.message"), 1);
    assert_eq!(hub.topic_count(), 1);

    // A publish reaches the subscriber as an event frame named by the topic.
    let report = hub.publish("chat.message", json!({"text": "hello"}));
    assert_eq!(
        (report.subscribers, report.delivered, report.dropped),
        (1, 1, 0)
    );
    let event = recv_matching(&mut ws, |frame| frame["method"] == "chat.message").await;
    assert_eq!(event["kind"], "event", "{event}");
    assert_eq!(event["params"]["text"], "hello");

    // Leaving is a cleanup: the first call removes, the repeat reports false.
    let left = unsubscribe(&mut ws, ID4, "chat.message").await;
    assert_eq!(left["result"]["removed"], true, "{left}");
    assert_eq!(left["result"]["subscriptions"], 0);
    let repeat = unsubscribe(&mut ws, ID5, "chat.message").await;
    assert_eq!(
        repeat["result"]["removed"], false,
        "a repeated unsubscribe is a cleanup, not an error: {repeat}"
    );
    assert_eq!(hub.subscribers("chat.message"), 0);
    assert_eq!(hub.topic_count(), 0, "an empty topic is not retained");

    // Nothing is delivered (or dropped) after leaving.
    let report = hub.publish("chat.message", json!({"text": "late"}));
    assert_eq!((report.subscribers, report.delivered), (0, 0));
    assert_no_event(&mut ws, "chat.message", Duration::from_millis(200)).await;
    assert_eq!(metrics.snapshot().subscription_dropped, 0);
}

#[tokio::test]
async fn fan_out_reaches_every_subscriber_of_its_topic_only() {
    let server = hub_server();
    let hub = server.hub().expect("the hub is mounted");
    let url = spawn(server, "/api/ws").await;

    let mut alice = connect_as(&url, Some("alice")).await;
    negotiate(&mut alice, ID1, &["kind", "event-fanout"]).await;
    let mut bob = connect_as(&url, Some("bob")).await;
    negotiate(&mut bob, ID2, &["kind", "event-fanout"]).await;
    let mut carol = connect_as(&url, Some("carol")).await;
    negotiate(&mut carol, ID3, &["kind", "event-fanout"]).await;

    for (ws, id) in [(&mut alice, ID4), (&mut bob, ID5)] {
        let joined = subscribe(ws, id, "chat.message").await;
        assert_eq!(joined["result"]["subscribed"], true, "{joined}");
    }
    let joined = subscribe(&mut carol, ID6, "ops.alert").await;
    assert_eq!(joined["result"]["subscribed"], true, "{joined}");

    // One publish, two deliveries: every subscriber of the topic, nobody else.
    let report = hub.publish("chat.message", json!({"seq": 1}));
    assert_eq!((report.subscribers, report.delivered), (2, 2));
    for ws in [&mut alice, &mut bob] {
        let event = recv_matching(ws, |frame| frame["method"] == "chat.message").await;
        assert_eq!(event["params"]["seq"], 1);
    }
    assert_no_event(&mut carol, "chat.message", Duration::from_millis(200)).await;

    // The other topic reaches only its own subscriber.
    hub.publish("ops.alert", json!({"level": "warn"}));
    let alert = recv_matching(&mut carol, |frame| frame["method"] == "ops.alert").await;
    assert_eq!(alert["params"]["level"], "warn");
    assert_no_event(&mut alice, "ops.alert", Duration::from_millis(200)).await;
}

/// Subscriptions are scoped by `(connection_id, principal)`: two subjects never
/// share one even on the same connection, and a fan-out to a lane that refuses
/// the frame is counted instead of retried or waited on.
#[tokio::test]
async fn subscriptions_are_scoped_by_principal_and_drops_are_counted() {
    let metrics = WireMetrics::default();
    let hub = BroadcastHub::with_metrics(4, metrics.clone());
    let alice = Principal::new("alice");
    let bob = Principal::new("bob");

    for principal in [&alice, &bob] {
        assert_eq!(
            hub.subscribe("chat", 7, principal.clone(), OutboundHandle::closed()),
            Ok(1),
            "each principal has its own subscription and budget"
        );
    }
    assert_eq!(
        hub.subscribers("chat"),
        2,
        "a shared connection id does not share a subscription"
    );
    assert!(
        !hub.unsubscribe("chat", 7, &Principal::new("carol")),
        "only the principal that joined can leave"
    );

    // Both lanes refuse the frame (a closed handle stands in for a full one:
    // the drop branch is the same): counted, never retried.
    let report = hub.publish("chat", json!({"n": 1}));
    assert_eq!(
        (report.subscribers, report.delivered, report.dropped),
        (2, 0, 2)
    );
    assert_eq!(metrics.snapshot().subscription_dropped, 2);

    // Releasing one identity leaves the other's alone; ending the connection
    // releases the rest.
    assert!(hub.unsubscribe("chat", 7, &alice));
    assert_eq!(hub.subscribers("chat"), 1);
    assert_eq!(hub.subscription_count(7), 1);
    assert_eq!(
        hub.subscriptions_of(7, &bob),
        1,
        "bob keeps his subscription"
    );
    assert_eq!(hub.subscriptions_of(7, &alice), 0, "alice left hers");
    assert_eq!(hub.unsubscribe_connection(7), 1);
    assert!(
        hub.is_empty(),
        "the topic is not retained without subscribers"
    );
}

#[tokio::test]
async fn the_topic_budget_is_per_connection_and_refuses_with_32054() {
    let server = RpcServer::builder()
        .config(RpcServerConfig {
            hub_max_topics_per_connection: 2,
            ..test_config()
        })
        .event_fanout(true)
        .auth(auth_hook)
        .principal(principal_hook)
        .build();
    let hub = server.hub().expect("the hub is mounted");
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "event-fanout"]).await;

    for (id, topic) in [(ID2, "a.topic"), (ID3, "b.topic")] {
        let joined = subscribe(&mut ws, id, topic).await;
        assert_eq!(joined["result"]["subscribed"], true, "{joined}");
    }
    // A held topic still fits: the repeat consumes no slot.
    let repeat = subscribe(&mut ws, ID4, "a.topic").await;
    assert_eq!(repeat["result"]["subscriptions"], 2, "{repeat}");

    // The third topic is over the budget: -32054 with the documented reason.
    let refused = subscribe(&mut ws, ID5, "c.topic").await;
    assert_eq!(
        refused["error"]["code"],
        error_codes::OPS_CAPACITY,
        "{refused}"
    );
    assert_eq!(refused["error"]["code"], -32054);
    assert_eq!(refused["error"]["data"]["reason"], "hub_capacity");
    assert_eq!(refused["error"]["data"]["max_topics"], 2);
    assert_eq!(
        hub.subscribers("c.topic"),
        0,
        "a refusal adds no subscription"
    );

    // The budget belongs to the connection, not to the server.
    let mut other = connect_as(&url, Some("bob")).await;
    negotiate(&mut other, ID6, &["kind", "event-fanout"]).await;
    let joined = subscribe(&mut other, ID7, "c.topic").await;
    assert_eq!(joined["result"]["subscriptions"], 1, "{joined}");
    assert_eq!(hub.subscribers("c.topic"), 1);
}

/// A subscriber that stops reading cannot delay the publisher: the frame is
/// dropped (and counted) on the bounded push lane. The bound on the loop is a
/// generous semantic one ("the publish returned"), never a tight wall clock.
#[tokio::test]
async fn a_missed_subscriber_never_delays_the_publisher() {
    const BURST: u64 = 512;
    let server = RpcServer::builder()
        .config(RpcServerConfig {
            push_lane_capacity: 2,
            ..test_config()
        })
        .event_fanout(true)
        .auth(auth_hook)
        .principal(principal_hook)
        .method("echo", |params: Value| async move { Ok(params) })
        .build();
    let hub = server.hub().expect("the hub is mounted");
    let metrics = server.wire_metrics();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "event-fanout"]).await;
    subscribe(&mut ws, ID2, "tick").await;

    let (delivered, dropped) = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut delivered, mut dropped) = (0, 0);
        for index in 0..BURST {
            let report = hub.publish("tick", json!({ "i": index }));
            delivered += report.delivered;
            dropped += report.dropped;
        }
        (delivered as u64, dropped as u64)
    })
    .await
    .expect("a missed subscriber must not block the publisher");
    assert_eq!(delivered + dropped, BURST);
    assert!(
        dropped >= BURST - 2,
        "a two-frame lane cannot absorb a burst: delivered={delivered} dropped={dropped}"
    );
    assert_eq!(metrics.snapshot().subscription_dropped, dropped);

    // The queued frames still arrive and the connection stays healthy: a
    // dropped push never touches the reply lane.
    let first = recv_matching(&mut ws, |frame| frame["method"] == "tick").await;
    assert!(first["params"]["i"].as_u64().is_some());
    let alive = call_kind(&mut ws, ID3, "echo", json!({"ok": true})).await;
    assert_eq!(alive["result"]["ok"], true, "{alive}");
}

#[tokio::test]
async fn a_closed_connection_leaves_no_subscription_behind() {
    let server = hub_server();
    let hub = server.hub().expect("the hub is mounted");
    let url = spawn(server, "/api/ws").await;

    let mut ws = connect(&url).await;
    negotiate(&mut ws, ID1, &["kind", "event-fanout"]).await;
    subscribe(&mut ws, ID2, "chat.message").await;
    assert_eq!(hub.subscribers("chat.message"), 1);
    assert_eq!(hub.publish("chat.message", json!({})).delivered, 1);

    // The connection goes away: the read loop must release its subscriptions.
    ws.close(None).await.expect("close frame");
    drop(ws);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while hub.subscribers("chat.message") > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the closed connection's subscription leaked"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hub.topic_count(), 0, "the empty topic is dropped with it");
    let report = hub.publish("chat.message", json!({"late": true}));
    assert_eq!((report.subscribers, report.dropped), (0, 0));
}

/// The feature is gated on three sides: the instance (mounted or not, which is
/// what the handshake advertises), the peer (declared or not), and the transport
/// (a subscription needs a connection to fan out to).
#[tokio::test]
async fn the_feature_is_gated_on_the_instance_the_peer_and_the_transport() {
    // A server without the hub neither advertises nor serves it.
    let server = RpcServer::builder()
        .config(test_config())
        .method("echo", |params: Value| async move { Ok(params) })
        .build();
    assert!(server.hub().is_none(), "fan-out is off unless enabled");
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    let handshake = negotiate(&mut ws, ID1, &["kind", "event-fanout"]).await;
    let advertised = handshake["features"].as_array().expect("features");
    assert!(
        !advertised
            .iter()
            .any(|feature| feature.as_str() == Some("event-fanout")),
        "the handshake must not promise fan-out: {handshake}"
    );
    let refused = subscribe(&mut ws, ID2, "chat.message").await;
    assert_eq!(
        refused["error"]["code"],
        error_codes::INVALID_REQUEST,
        "{refused}"
    );
    assert_eq!(refused["error"]["data"]["reason"], "feature_required");
    assert_eq!(refused["error"]["data"]["detail"], "server_disabled");
    assert_eq!(refused["error"]["data"]["feature"], "event-fanout");

    // A hub-enabled instance still requires the peer to declare the feature.
    let server = hub_server();
    let url = spawn(server, "/api/ws").await;
    let mut ws = connect(&url).await;
    let handshake = negotiate(&mut ws, ID3, &["kind"]).await;
    assert!(
        handshake["features"]
            .as_array()
            .expect("features")
            .iter()
            .any(|feature| feature.as_str() == Some("event-fanout")),
        "the enabled instance advertises it: {handshake}"
    );
    let refused = subscribe(&mut ws, ID4, "chat.message").await;
    assert_eq!(refused["error"]["data"]["reason"], "feature_required");
    assert_eq!(refused["error"]["data"]["detail"], "client_not_declared");
    // The handshake merges additively: declaring it is enough.
    negotiate(&mut ws, ID5, &["kind", "event-fanout"]).await;
    let joined = subscribe(&mut ws, ID6, "chat.message").await;
    assert_eq!(joined["result"]["subscribed"], true, "{joined}");

    // The HTTP transport carries calls only: no connection, no subscription.
    let http_url = url.replace("ws://", "http://");
    let body: Value = http_client()
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "kind": "call", "id": ID7, "method": EVENT_SUBSCRIBE_METHOD, "params": {"topic": "chat.message"}}))
        .send()
        .await
        .expect("http call")
        .json()
        .await
        .expect("json body");
    assert_eq!(
        body["error"]["code"],
        error_codes::INVALID_REQUEST,
        "{body}"
    );
    assert_eq!(body["error"]["data"]["reason"], "transport_unsupported");

    // The instance gate outranks the transport gate: an instance that never
    // mounted the hub answers server_disabled even over HTTP, where a mounted
    // hub answers transport_unsupported. Swapping the two checks turns this
    // assertion red.
    let server = RpcServer::builder().build();
    let url = spawn(server, "/api/ws").await;
    let http_url = url.replace("ws://", "http://");
    let body: Value = http_client()
        .post(&http_url)
        .json(&json!({"jsonrpc": "2.0", "kind": "call", "id": ID8, "method": EVENT_SUBSCRIBE_METHOD, "params": {"topic": "chat.message"}}))
        .send()
        .await
        .expect("http call")
        .json()
        .await
        .expect("json body");
    assert_eq!(
        body["error"]["data"]["reason"], "feature_required",
        "{body}"
    );
    assert_eq!(body["error"]["data"]["detail"], "server_disabled", "{body}");
}

/// The observation hook is a publisher, not a dead end: it gets the hub (to fan
/// the client's event out) and the publisher's own push lane (to answer on).
#[tokio::test]
async fn a_client_event_hook_reaches_the_hub_and_its_own_lane() {
    let server = RpcServer::builder()
        .config(test_config())
        .event_fanout(true)
        .auth(auth_hook)
        .principal(principal_hook)
        .method("echo", |params: Value| async move { Ok(params) })
        .on_client_event(|event: ClientEvent<'_>| {
            // The handle is live: acknowledge on the publishing connection.
            let _ = event
                .outbound
                .push_event("hook.ack", json!({ "method": event.method }));
            // And the hub fans the event out to everyone subscribed.
            if let Some(hub) = event.hub {
                hub.publish(event.method, event.params.clone());
            }
        })
        .build();
    let metrics = server.wire_metrics();
    let hub = server.hub().expect("the hub is mounted");
    let url = spawn(server, "/api/ws").await;

    let mut subscriber = connect_as(&url, Some("alice")).await;
    negotiate(&mut subscriber, ID1, &["kind", "event-fanout"]).await;
    subscribe(&mut subscriber, ID2, "chat.message").await;

    let mut publisher = connect_as(&url, Some("bob")).await;
    negotiate(&mut publisher, ID3, &["kind", "client-events"]).await;
    send_json(
        &mut publisher,
        json!({"jsonrpc": "2.0", "kind": "event", "method": "chat.message", "params": {"text": "hi"}}),
    )
    .await;

    let fanned = recv_matching(&mut subscriber, |frame| frame["method"] == "chat.message").await;
    assert_eq!(fanned["kind"], "event", "{fanned}");
    assert_eq!(fanned["params"]["text"], "hi");
    let ack = recv_matching(&mut publisher, |frame| frame["method"] == "hook.ack").await;
    assert_eq!(ack["params"]["method"], "chat.message");
    assert_eq!(hub.subscribers("chat.message"), 1);
    assert_eq!(metrics.snapshot().client_events, 1);
}
