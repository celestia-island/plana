//! Stateless Model Context Protocol (MCP) server leg.
//!
//! This crate lets any celestia service expose its verbs as MCP tools so an
//! external agent harness (Claude Code, Codex, OpenCode, DSH, …) can drive it
//! as an execution backend. It owns the protocol and the transports only:
//! JSON-RPC 2.0 dispatch, protocol-version negotiation, one stdio transport
//! and one Streamable HTTP transport, all on a single tool-handler contract
//! ([`McpHandler`]). The tool set itself belongs to the embedding service.
//!
//! - **Stateless** — no session, no per-connection state. The same
//!   [`McpServer`] serves the stdio loop and every HTTP request; a harness
//!   may call `initialize` and `tools/list` as often as it likes.
//! - **Two error channels** — protocol problems (unknown tool, bad
//!   arguments, unknown method) are JSON-RPC `error` objects; a tool that
//!   fails answers a *successful* response whose result carries
//!   `isError: true` ([`ToolError`]). Clients can tell the two apart.
//! - **Version tolerance** — the server holds the revisions it speaks
//!   ([`VersionSet`]) and answers an `initialize` with the highest one not
//!   above the requested revision, falling back to its newest for revisions
//!   it has never heard of instead of refusing them.
//! - **Fail-closed HTTP** — the Streamable HTTP leg serves nothing until a
//!   bearer token is configured ([`Bearer::Closed`] answers `503`), and
//!   compares presented tokens in constant time.
//!
//! # Both legs on one handler
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use async_trait::async_trait;
//! use plana_mcp_server::{Bearer, CallToolResult, HttpLeg, McpHandler, McpServer, ServerInfo, ToolError, ToolSpec, run_stdio};
//! use secrecy::SecretString;
//! use serde_json::{Value, json};
//!
//! struct Echo;
//!
//! #[async_trait]
//! impl McpHandler for Echo {
//!     fn list_tools(&self) -> Vec<ToolSpec> {
//!         vec![ToolSpec::new("echo", "Echo the arguments back.", json!({"type": "object"}))]
//!     }
//!
//!     async fn call_tool(&self, _name: &str, arguments: Value) -> Result<CallToolResult, ToolError> {
//!         Ok(CallToolResult::json(arguments))
//!     }
//! }
//!
//! # #[tokio::main] async fn main() {
//! let server = Arc::new(
//!     McpServer::new(ServerInfo::new("echo", "0.1.0"), Echo)
//!         .with_instructions("Echo server. Call echo with any JSON object."),
//! );
//! // stdio leg: newline-delimited JSON-RPC on the process's stdin/stdout.
//! run_stdio(server.clone()).await.unwrap();
//!
//! // Streamable HTTP leg on a path of an existing axum router.
//! let token = std::env::var("ECHO_MCP_TOKEN").map(SecretString::new).map(Bearer::Open).unwrap_or(Bearer::Closed);
//! let mcp = HttpLeg::new(server, token).mount_at("/mcp");
//! let app = axum::Router::new().merge(mcp);
//! let listener = tokio::net::TcpListener::bind("127.0.0.1:8093").await.unwrap();
//! axum::serve(listener, app).await.unwrap();
//! # }
//! ```
//!
//! The protocol surface and both transports are specified in
//! `docs/en/mcp/server-leg.md`.

#![forbid(unsafe_code)]

pub mod handler;
pub mod http;
pub mod protocol;
pub mod server;
pub mod stdio;

pub use handler::{CallToolResult, McpHandler, ToolError, ToolSpec};
pub use http::{Bearer, HttpLeg, ct_eq};
pub use protocol::{
    LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS, ServerInfo, VersionSet, VersionSetError,
};
pub use server::McpServer;
pub use stdio::{run_stdio, run_stdio_on};
