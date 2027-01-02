//! The Streamable HTTP leg end to end: a real axum listener on a random
//! loopback port, driven by a real HTTP client (the production path, no
//! mocks), with the ordered guard chain exercised in both directions.

use std::sync::{Arc, Once};

use async_trait::async_trait;
use axum::Router;
use plana_mcp_server::{
    Bearer, CallToolResult, DEFAULT_MAX_BODY_BYTES, HttpLeg, McpHandler, McpServer, ServerInfo,
    ToolError, ToolSpec, VersionSet,
};
use reqwest::StatusCode;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::net::TcpListener;

const TOKEN: &str = "test-bearer-7f3a";

/// The workspace's reqwest is `rustls-no-provider`: a crypto provider must
/// be installed process-wide before the first client is built. Ring is the
/// family's only TLS backend (`aws-lc-rs` is denied in `deny.toml`); the
/// constructor is deprecated since rustls 0.23.48 (no post-quantum) and kept
/// deliberately, as in `plana-identity-relay::ensure_rustls_crypto_provider`.
static PROVIDER: Once = Once::new();

fn client() -> reqwest::Client {
    PROVIDER.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::new()
}

struct Echo;

#[async_trait]
impl McpHandler for Echo {
    fn list_tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new("echo", "Echo.", json!({"type": "object"}))]
    }

    async fn call_tool(&self, _name: &str, arguments: Value) -> Result<CallToolResult, ToolError> {
        Ok(CallToolResult::json(arguments))
    }
}

fn server() -> Arc<McpServer<Echo>> {
    Arc::new(McpServer::new(ServerInfo::new("leg", "0.0.1"), Echo))
}

/// Serve the leg at `/mcp` of a fresh listener; return its URL.
async fn spawn_leg(leg: HttpLeg<Echo>) -> String {
    let app = Router::new().merge(leg.mount_at("/mcp"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/mcp")
}

async fn spawn(bearer: Bearer) -> String {
    spawn_leg(HttpLeg::new(server(), bearer)).await
}

fn origin_of(url: &str) -> &str {
    url.strip_suffix("/mcp")
        .expect("the leg is mounted at /mcp")
}

fn open() -> Bearer {
    Bearer::Open(SecretString::new(TOKEN.to_owned()))
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// No token configured: the face is closed for everyone, bearer or not —
/// even for the token that would open it. MUT:auth-unconfigured-503
#[tokio::test]
async fn closed_leg_refuses_every_request_with_503() {
    let url = spawn(Bearer::Closed).await;
    let anonymous = client()
        .post(&url)
        .json(&request(1, "initialize", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::SERVICE_UNAVAILABLE);
    let with_bearer = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(1, "ping", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(with_bearer.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(with_bearer.text().await.unwrap().contains("not configured"));
}

/// Admission runs before every other gate: a closed face answers `503` to
/// `GET`, `DELETE`, an oversized `POST` and a bad-`Origin` `POST` alike (not
/// `405`, `413` or `403`). MUT:auth-unconfigured-503
#[tokio::test]
async fn closed_leg_answers_503_before_method_origin_and_body_gates() {
    let leg = HttpLeg::new(server(), Bearer::Closed).with_max_body_bytes(32);
    let url = spawn_leg(leg).await;
    assert_eq!(
        client().get(&url).send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "GET before the method gate"
    );
    assert_eq!(
        client().delete(&url).send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "DELETE before the method gate"
    );
    let bad_origin = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("origin", "http://evil.example")
        .json(&request(1, "ping", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_origin.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "before the Origin gate"
    );
    let oversized = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body("x".repeat(200))
        .send()
        .await
        .unwrap();
    assert_eq!(
        oversized.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "before the body gate"
    );
}

/// A presented token that does not match the configured one is refused with
/// `401`, whatever the body carries. MUT:auth-wrong-bearer
#[tokio::test]
async fn wrong_bearer_is_refused_with_401() {
    let url = spawn(open()).await;
    let response = client()
        .post(&url)
        .bearer_auth("wrong-token")
        .json(&request(1, "initialize", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get("www-authenticate").unwrap(),
        "Bearer"
    );
    let body = response.text().await.unwrap();
    assert!(
        !body.contains("protocolVersion"),
        "no handshake leaks: {body}"
    );
}

/// The other refusals: no header, a non-bearer scheme, a bare scheme.
#[tokio::test]
async fn missing_or_malformed_authorization_is_refused_with_401() {
    let url = spawn(open()).await;
    for headers in [
        vec![],
        vec![("authorization", "Basic abc")],
        vec![("authorization", "Bearer")],
        vec![("authorization", "Bearer ")],
    ] {
        let mut request = client().post(&url).json(&request(1, "ping", json!({})));
        for (name, value) in &headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{headers:?}");
    }
}

/// A wrong or missing token answers `401` to `GET`, to a bad-`Origin` `POST`
/// and to an oversized `POST` — admission precedes method, Origin and body.
/// MUT:auth-wrong-bearer
#[tokio::test]
async fn wrong_bearer_answers_401_before_method_origin_and_body_gates() {
    let leg = HttpLeg::new(server(), open()).with_max_body_bytes(32);
    let url = spawn_leg(leg).await;
    assert_eq!(
        client().get(&url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED,
        "GET before the method gate"
    );
    assert_eq!(
        client()
            .get(&url)
            .bearer_auth("wrong-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED,
        "GET with a wrong bearer before the method gate"
    );
    let bad_origin = client()
        .post(&url)
        .bearer_auth("wrong-token")
        .header("origin", "http://evil.example")
        .json(&request(1, "ping", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_origin.status(),
        StatusCode::UNAUTHORIZED,
        "before the Origin gate"
    );
    let oversized = client()
        .post(&url)
        .bearer_auth("wrong-token")
        .body("x".repeat(200))
        .send()
        .await
        .unwrap();
    assert_eq!(
        oversized.status(),
        StatusCode::UNAUTHORIZED,
        "before the body gate"
    );
}

/// With the right token (scheme case-insensitive): handshake, list and call
/// over HTTP, each answered as a JSON body. The positive control for both
/// auth mutations above.
#[tokio::test]
async fn right_bearer_serves_initialize_list_and_call_as_json() {
    let url = spawn(open()).await;
    let init = client()
        .post(&url)
        .header("authorization", format!("bearer {TOKEN}"))
        .json(&request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-11-25"}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    assert!(
        init.headers().get("mcp-session-id").is_none(),
        "stateless: no session issued"
    );
    let init: Value = init.json().await.unwrap();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "leg");

    let list = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(2, "tools/list", json!({})))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["result"]["tools"][0]["name"], "echo");

    let call = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(
            3,
            "tools/call",
            json!({"name": "echo", "arguments": {"q": "hi"}}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(call.status(), StatusCode::OK);
    let call: Value = call.json().await.unwrap();
    assert_eq!(call["id"], 3);
    assert_eq!(call["result"]["content"][0]["text"], r#"{"q":"hi"}"#);
}

#[tokio::test]
async fn notifications_answer_202_with_no_body() {
    let url = spawn(open()).await;
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(response.text().await.unwrap().is_empty());
}

#[tokio::test]
async fn malformed_body_answers_a_parse_error_in_json() {
    let url = spawn(open()).await;
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body("{ not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32700);
    assert_eq!(body["id"], Value::Null);
}

#[tokio::test]
async fn get_and_delete_are_refused_with_405() {
    let url = spawn(open()).await;
    let get = client().get(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(get.headers().get("allow").unwrap(), "POST");
    assert_eq!(
        client()
            .delete(&url)
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

/// A request with no `Origin` (DSH / OpenCode) is admitted; one whose
/// `Origin` names the request's own `Host` is admitted too (the same-host
/// default). MUT:origin-policy
#[tokio::test]
async fn absent_and_same_host_origins_are_admitted() {
    let url = spawn(open()).await;
    let no_origin = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(1, "ping", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(no_origin.status(), StatusCode::OK);

    let same_host = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("origin", origin_of(&url))
        .json(&request(2, "ping", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(same_host.status(), StatusCode::OK);
    assert_eq!(same_host.json::<Value>().await.unwrap()["id"], 2);
}

/// A present `Origin` that is not this host and not allow-listed is refused
/// with `403`: another site, sibling hosts, the same host on another port,
/// and `null`.
/// MUT:origin-policy
#[tokio::test]
async fn foreign_port_and_null_origins_are_forbidden() {
    let url = spawn(open()).await;
    let host = origin_of(&url).strip_prefix("http://").unwrap().to_owned();
    for origin in [
        "http://evil.example".to_owned(),
        "http://127.0.0.1:1".to_owned(),
        format!("http://{host}.evil.example"),
        "null".to_owned(),
    ] {
        let response = client()
            .post(&url)
            .bearer_auth(TOKEN)
            .header("origin", &origin)
            .json(&request(1, "ping", json!({})))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "origin {origin}");
    }
}

/// An explicitly allow-listed origin is admitted even when the `Host` names
/// an internal address; another origin or a prefix-extension sibling stays
/// forbidden.
/// MUT:origin-policy
#[tokio::test]
async fn an_allowlisted_origin_is_admitted() {
    let leg = HttpLeg::new(server(), open())
        .allow_origin("https://app.example.com")
        .allow_origin("http://127.0.0.1:9000");
    let url = spawn_leg(leg).await;
    for origin in ["https://app.example.com", "http://127.0.0.1:9000"] {
        let allowed = client()
            .post(&url)
            .bearer_auth(TOKEN)
            .header("origin", origin)
            .json(&request(1, "ping", json!({})))
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK, "origin {origin}");
    }
    for origin in [
        "https://other.example",
        "https://app.example.com.evil.example",
        "https://app.example.co",
        "https://app.example.com:8443",
        "https://app.example.com/path",
        "http://app.example.com",
        "https://app.example.com@evil.example",
        "http://127.0.0.1:9000.evil.example",
        "http://127.0.0.1:90001",
    ] {
        let refused = client()
            .post(&url)
            .bearer_auth(TOKEN)
            .header("origin", origin)
            .json(&request(2, "ping", json!({})))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "origin {origin}");
    }
}

/// A body over the configured cap answers `413`; a body within it is served.
/// MUT:body-limit
#[tokio::test]
async fn a_body_over_the_configured_limit_answers_413() {
    let leg = HttpLeg::new(server(), open()).with_max_body_bytes(64);
    let url = spawn_leg(leg).await;
    let ping = request(1, "ping", json!({}));
    assert!(serde_json::to_vec(&ping).unwrap().len() <= 64);
    let within = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&ping)
        .send()
        .await
        .unwrap();
    assert_eq!(within.status(), StatusCode::OK);
    let over = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body("x".repeat(200))
        .send()
        .await
        .unwrap();
    assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// The default cap is exactly two mebibytes: a body of that size (a padded
/// ping) is served, one byte more answers `413`. MUT:body-limit
#[tokio::test]
async fn the_default_body_limit_is_exactly_two_mebibytes() {
    let url = spawn(open()).await;
    let ping = serde_json::to_string(&request(1, "ping", json!({}))).unwrap();
    let mut exact = " ".repeat(DEFAULT_MAX_BODY_BYTES - ping.len());
    exact.push_str(&ping);
    assert_eq!(exact.len(), DEFAULT_MAX_BODY_BYTES);
    let within = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(exact)
        .send()
        .await
        .unwrap();
    assert_eq!(within.status(), StatusCode::OK);
    let over = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(" ".repeat(DEFAULT_MAX_BODY_BYTES + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// The HTTP leg advertises the Streamable HTTP set by default: a client
/// asking `2024-11-05` (whose HTTP transport was HTTP+SSE, not served here)
/// is answered `2025-03-26`, never `2024-11-05`. The set stays overridable.
/// MUT:http-version-set
#[tokio::test]
async fn http_leg_answers_2025_03_26_to_a_2024_11_05_initialize() {
    let url = spawn(open()).await;
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(
            1,
            "initialize",
            json!({"protocolVersion": "2024-11-05"}),
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
    let bare = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(2, "initialize", json!({})))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(bare["result"]["protocolVersion"], "2025-03-26");
}

#[tokio::test]
async fn http_leg_versions_are_overridable() {
    let leg =
        HttpLeg::new(server(), open()).with_versions(VersionSet::new(["2025-11-25"]).unwrap());
    assert_eq!(leg.versions().as_slice(), ["2025-11-25"]);
    let url = spawn_leg(leg).await;
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&request(
            1,
            "initialize",
            json!({"protocolVersion": "2024-11-05"}),
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
}

/// While the negotiated revision allows batching (`2025-03-26`), a POSTed
/// array answers a JSON array; an all-notification batch answers `202`. A
/// server whose newest revision is `2025-06-18` refuses the array with one
/// `-32600` (batching was removed there). MUT:batch-version-gate
#[tokio::test]
async fn batch_answers_an_array_and_all_notification_batches_answer_202() {
    let url = spawn(open()).await;
    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "ping"},
        {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"}
    ]);
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&batch)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let answers: Value = response.json().await.unwrap();
    let answers = answers.as_array().expect("a batch answers an array");
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["id"], 1);
    assert_eq!(answers[1]["id"], 2);

    let notifications = json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}]);
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&notifications)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(response.text().await.unwrap().is_empty());

    let newer = Arc::new(
        McpServer::new(ServerInfo::new("newer", "0.0.1"), Echo)
            .with_versions(VersionSet::new(["2025-06-18"]).unwrap()),
    );
    let newer_url = spawn_leg(HttpLeg::new(newer, open())).await;
    let refused = client()
        .post(&newer_url)
        .bearer_auth(TOKEN)
        .json(&json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(refused["error"]["code"], -32600);
    assert_eq!(refused["id"], Value::Null);
}

/// A POSTed batch over the item cap is refused whole with one `-32600` object
/// (not an array), and an over-cap batch of only notifications answers `202`
/// with no body — the cap is checked before any item runs. MUT:batch-item-cap
#[tokio::test]
async fn an_over_cap_batch_posted_over_http_is_refused_whole() {
    let leg = HttpLeg::new(server(), open()).with_max_body_bytes(2 * 1024 * 1024);
    let url = spawn_leg(leg).await;
    let pings: Vec<Value> = (0..65).map(|id| request(id, "ping", json!({}))).collect();
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&Value::Array(pings))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let refused: Value = response.json().await.unwrap();
    assert!(
        refused.is_object(),
        "one error object, not an array: {refused}"
    );
    assert_eq!(refused["error"]["code"], -32600);
    assert_eq!(refused["id"], Value::Null);

    let notifications: Vec<Value> = (0..65)
        .map(|_| json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .collect();
    let response = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&Value::Array(notifications))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(response.text().await.unwrap().is_empty());
}
