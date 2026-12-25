//! One handler, two legs: the same [`McpServer`] on stdio by default, or on
//! Streamable HTTP when `ECHO_MCP_HTTP_BIND` is set (e.g. `127.0.0.1:8093`).
//!
//! The HTTP leg stays closed (`503`) until `ECHO_MCP_HTTP_TOKEN` names a
//! bearer token; the stdio leg needs none (the harness owns the pipe).
//!
//! ```sh
//! cargo run -p plana-mcp-server --example echo_server            # stdio
//! ECHO_MCP_HTTP_BIND=127.0.0.1:8093 ECHO_MCP_HTTP_TOKEN=secret \
//!   cargo run -p plana-mcp-server --example echo_server            # http
//! ```

use std::sync::Arc;

use async_trait::async_trait;
use plana_mcp_server::{
    Bearer, CallToolResult, HttpLeg, McpHandler, McpServer, ServerInfo, ToolError, ToolSpec,
    run_stdio,
};
use secrecy::SecretString;
use serde_json::{Value, json};

/// Answers every call with its own arguments as JSON text.
struct Echo;

#[async_trait]
impl McpHandler for Echo {
    fn list_tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new(
            "echo",
            "Echo the arguments back as JSON text. Useful for probing the connection.",
            json!({"type": "object", "additionalProperties": true}),
        )]
    }

    async fn call_tool(&self, _name: &str, arguments: Value) -> Result<CallToolResult, ToolError> {
        Ok(CallToolResult::json(arguments))
    }
}

#[tokio::main]
async fn main() {
    let server = Arc::new(
        McpServer::new(ServerInfo::new("echo", env!("CARGO_PKG_VERSION")), Echo).with_instructions(
            "Echo server. Call `echo` with any JSON object; it answers the object back as text.",
        ),
    );
    let Ok(bind) = std::env::var("ECHO_MCP_HTTP_BIND") else {
        run_stdio(server).await.unwrap();
        return;
    };
    let bearer = match std::env::var("ECHO_MCP_HTTP_TOKEN") {
        Ok(token) => Bearer::Open(SecretString::new(token)),
        Err(_) => Bearer::Closed,
    };
    let app = HttpLeg::new(server, bearer.clone()).mount_at("/mcp");
    let state = if matches!(bearer, Bearer::Open(_)) {
        "bearer required"
    } else {
        "CLOSED: set ECHO_MCP_HTTP_TOKEN to open it"
    };
    eprintln!("echo MCP server on http://{bind}/mcp ({state})");
    let listener = tokio::net::TcpListener::bind(&bind).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
