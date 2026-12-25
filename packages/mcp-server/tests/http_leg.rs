//! The Streamable HTTP leg end to end: a real axum listener on a random
//! loopback port, driven by a real HTTP client (the production path, no
//! mocks), with the bearer guard exercised in both directions.

use std::sync::{Arc, Once};

use async_trait::async_trait;
use axum::Router;
use plana_mcp_server::{
    Bearer, CallToolResult, HttpLeg, McpHandler, McpServer, ServerInfo, ToolError, ToolSpec,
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
async fn spawn(bearer: Bearer) -> String {
    let app = Router::new().merge(HttpLeg::new(server(), bearer).mount_at("/mcp"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/mcp")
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

/// A presented token that does not match the configured one is refused with
/// `401`, whatever the body carries.
/// MUT:auth-wrong-bearer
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
    assert_eq!(
        client()
            .get(&url)
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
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
