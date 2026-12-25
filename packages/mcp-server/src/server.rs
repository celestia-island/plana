//! The stateless dispatcher: one JSON-RPC message in, zero or one out.
//!
//! [`McpServer`] binds identity, protocol revisions, instructions and the
//! handler; [`McpServer::handle_message`] is the whole protocol surface. It
//! keeps nothing between calls — `initialize` is answered from the server's
//! own configuration — so a harness may repeat it, skip it, or interleave it
//! with calls, and both transports call the very same method.

use std::sync::Arc;

use plana::jsonrpc::{JSONRPC_VERSION, error_codes};
use serde_json::{Value, json};

use crate::handler::{CallToolResult, McpHandler};
use crate::protocol::{ServerInfo, VersionSet};

/// An MCP server: identity, protocol revisions, instructions and the handler.
///
/// Stateless by construction — no session, no per-connection state — so one
/// value serves the stdio loop and every HTTP request concurrently. Build
/// it, wrap it in an [`Arc`], and hand it to [`crate::run_stdio`] or
/// [`crate::HttpLeg`].
pub struct McpServer<H> {
    info: ServerInfo,
    instructions: Option<String>,
    versions: VersionSet,
    handler: Arc<H>,
}

impl<H> McpServer<H> {
    /// A server with the given identity and handler, the default protocol
    /// revisions and no instructions.
    #[must_use]
    pub fn new(info: ServerInfo, handler: H) -> Self {
        Self {
            info,
            instructions: None,
            versions: VersionSet::default(),
            handler: Arc::new(handler),
        }
    }

    /// The `instructions` the `initialize` result carries: the text a
    /// harness places in its system prompt for this server. The crate does
    /// not write it; the embedding service does.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Replace the protocol revisions the server answers with.
    #[must_use]
    pub fn with_versions(mut self, versions: VersionSet) -> Self {
        self.versions = versions;
        self
    }

    /// The identity answered as `serverInfo`.
    #[must_use]
    pub fn server_info(&self) -> &ServerInfo {
        &self.info
    }

    /// The configured `instructions`, if any.
    #[must_use]
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    /// The protocol revisions in force.
    #[must_use]
    pub fn versions(&self) -> &VersionSet {
        &self.versions
    }

    /// The handler behind the tools.
    #[must_use]
    pub fn handler(&self) -> &H {
        &self.handler
    }
}

impl<H: McpHandler> McpServer<H> {
    /// Dispatch one parsed JSON-RPC message.
    ///
    /// `Some(response)` for every request — success or protocol error —
    /// with the request's `id` echoed verbatim (a response to an
    /// unidentifiable request carries `id: null`). `None` for notifications
    /// and for anything the server must not answer (a null `id` is a
    /// notification by the plana convention).
    pub async fn handle_message(&self, message: &Value) -> Option<Value> {
        let Some(object) = message.as_object() else {
            // A batch array or a scalar: no single request can be identified.
            return Some(error(
                Value::Null,
                error_codes::INVALID_REQUEST,
                "Invalid Request: expected one JSON-RPC object (batching is not supported)",
            ));
        };
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        let is_request = object.get("id").is_some_and(|id| !id.is_null());
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return is_request.then(|| {
                error(
                    id,
                    error_codes::INVALID_REQUEST,
                    "Invalid Request: missing method",
                )
            });
        };
        if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return is_request.then(|| {
                error(
                    id,
                    error_codes::INVALID_REQUEST,
                    "Invalid Request: jsonrpc must be \"2.0\"",
                )
            });
        }
        if !is_request {
            // notifications/initialized, notifications/cancelled, …: no reply.
            return None;
        }
        let params = object.get("params");
        match method {
            "initialize" => Some(self.initialize(id, params)),
            "ping" => Some(ok(id, json!({}))),
            "tools/list" => Some(ok(id, json!({ "tools": self.handler.list_tools() }))),
            "tools/call" => Some(self.tools_call(id, params).await),
            // Answered empty rather than "method not found": some harnesses
            // (OpenCode) call these unconditionally after initializing.
            "prompts/list" => Some(ok(id, json!({ "prompts": [] }))),
            "resources/list" => Some(ok(id, json!({ "resources": [] }))),
            "resources/templates/list" => Some(ok(id, json!({ "resourceTemplates": [] }))),
            _ => Some(error(
                id,
                error_codes::METHOD_NOT_FOUND,
                &format!("Method not found: {method}"),
            )),
        }
    }

    /// Parse one line and dispatch it: the stdio framing unit.
    ///
    /// Blank lines are silent; a line that is not JSON answers a `-32700`
    /// parse error with `id: null`; everything else is [`Self::handle_message`].
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(message) => self
                .handle_message(&message)
                .await
                .map(|response| response.to_string()),
            Err(e) => Some(
                error(
                    Value::Null,
                    error_codes::PARSE_ERROR,
                    &format!("Parse error: {e}"),
                )
                .to_string(),
            ),
        }
    }

    fn initialize(&self, id: Value, params: Option<&Value>) -> Value {
        let requested = params
            .and_then(|params| params.get("protocolVersion"))
            .and_then(Value::as_str);
        let mut result = json!({
            "protocolVersion": self.versions.negotiate(requested),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": self.info.name, "version": self.info.version },
        });
        if let Some(instructions) = &self.instructions {
            result["instructions"] = json!(instructions);
        }
        ok(id, result)
    }

    async fn tools_call(&self, id: Value, params: Option<&Value>) -> Value {
        let invalid = |message: &str| {
            error(
                id.clone(),
                error_codes::INVALID_PARAMS,
                &format!("Invalid params: {message}"),
            )
        };
        let Some(params) = params.and_then(Value::as_object) else {
            return invalid("tools/call params must be an object");
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return invalid("tools/call requires a string `name`");
        };
        // The advertised list is the source of truth for what exists; an
        // unknown tool is a protocol error, not a tool failure.
        let Some(tool) = self
            .handler
            .list_tools()
            .into_iter()
            .find(|tool| tool.name == name)
        else {
            return invalid(&format!("unknown tool: {name}"));
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(arguments) => arguments.clone(),
        };
        if !arguments.is_object() {
            return invalid("tools/call arguments must be an object");
        }
        let result = match self.handler.call_tool(&tool.name, arguments).await {
            Ok(result) => result,
            // A tool failure is a result with isError, never a JSON-RPC error.
            Err(tool_error) => CallToolResult::from(tool_error),
        };
        ok(
            id,
            serde_json::to_value(result).expect("CallToolResult always serializes"),
        )
    }
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "result": result })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::{ToolError, ToolSpec};
    use crate::{LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
    use async_trait::async_trait;

    /// Two tools: one answers, one fails at the tool level.
    struct Fixture;

    #[async_trait]
    impl McpHandler for Fixture {
        fn list_tools(&self) -> Vec<ToolSpec> {
            vec![
                ToolSpec::new("echo", "Echo.", json!({"type": "object"})),
                ToolSpec::new("fail", "Always fails.", json!({"type": "object"})),
            ]
        }

        async fn call_tool(
            &self,
            name: &str,
            arguments: Value,
        ) -> Result<CallToolResult, ToolError> {
            match name {
                "echo" => Ok(CallToolResult::json(arguments)),
                _ => Err(ToolError::from("tool not implemented yet")),
            }
        }
    }

    fn server() -> McpServer<Fixture> {
        McpServer::new(ServerInfo::new("fixture", "0.0.1"), Fixture)
            .with_instructions("Call echo first.")
    }

    fn request(id: Value, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    async fn dispatch(server: &McpServer<Fixture>, message: Value) -> Value {
        server
            .handle_message(&message)
            .await
            .expect("a request is answered")
    }

    #[test]
    fn builders_expose_what_they_set() {
        let server = server();
        assert_eq!(server.server_info(), &ServerInfo::new("fixture", "0.0.1"));
        assert_eq!(server.instructions(), Some("Call echo first."));
        assert_eq!(server.versions(), &VersionSet::default());
        let custom = McpServer::new(ServerInfo::new("x", "1"), Fixture)
            .with_versions(VersionSet::new(["2025-11-25"]).unwrap());
        assert_eq!(custom.instructions(), None);
        assert_eq!(custom.versions().latest(), "2025-11-25");
    }

    #[tokio::test]
    async fn initialize_negotiates_a_supported_revision_verbatim() {
        for revision in SUPPORTED_PROTOCOL_VERSIONS {
            let response = dispatch(
                &server(),
                request(json!(1), "initialize", json!({"protocolVersion": revision})),
            )
            .await;
            assert_eq!(response["result"]["protocolVersion"], revision);
        }
    }

    /// The DSH / OpenCode shape: a revision this leg has never heard of is
    /// answered with the newest supported one, not with an error.
    /// MUT:version-fallback
    #[tokio::test]
    async fn initialize_falls_back_to_the_newest_for_a_newer_unknown_revision() {
        let response = dispatch(
            &server(),
            request(
                json!("c-1"),
                "initialize",
                json!({"protocolVersion": "2025-11-25"}),
            ),
        )
        .await;
        assert_eq!(response["id"], "c-1");
        assert_eq!(
            response["result"]["protocolVersion"],
            LATEST_PROTOCOL_VERSION
        );
        assert!(response.get("error").is_none(), "{response}");
    }

    #[tokio::test]
    async fn initialize_without_a_requested_revision_answers_the_newest() {
        let response = dispatch(&server(), request(json!(1), "initialize", json!({}))).await;
        assert_eq!(
            response["result"]["protocolVersion"],
            LATEST_PROTOCOL_VERSION
        );
    }

    /// `initialize` carries the operator-written instructions verbatim, the
    /// identity and the tools capability. MUT:instructions
    #[tokio::test]
    async fn initialize_carries_instructions_identity_and_tools_capability() {
        let response = dispatch(
            &server(),
            request(
                json!(1),
                "initialize",
                json!({"protocolVersion": "2025-11-25"}),
            ),
        )
        .await;
        assert_eq!(response["result"]["instructions"], "Call echo first.");
        assert_eq!(
            response["result"]["serverInfo"],
            json!({"name": "fixture", "version": "0.0.1"})
        );
        assert_eq!(
            response["result"]["capabilities"],
            json!({"tools": {"listChanged": false}})
        );
        let bare = dispatch(
            &McpServer::new(ServerInfo::new("bare", "0"), Fixture),
            request(json!(1), "initialize", json!({})),
        )
        .await;
        assert!(bare["result"].get("instructions").is_none(), "{bare}");
    }

    #[tokio::test]
    async fn ping_answers_an_empty_object() {
        let response = dispatch(&server(), request(json!(7), "ping", json!({}))).await;
        assert_eq!(response, json!({"jsonrpc": "2.0", "id": 7, "result": {}}));
    }

    #[tokio::test]
    async fn tools_list_advertises_the_handler_tools() {
        let response = dispatch(&server(), request(json!(2), "tools/list", json!({}))).await;
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "echo");
        assert_eq!(tools[0]["inputSchema"], json!({"type": "object"}));
        assert_eq!(tools[1]["name"], "fail");
    }

    #[tokio::test]
    async fn tools_call_wraps_the_result_in_a_content_envelope() {
        let response = dispatch(
            &server(),
            request(
                json!(3),
                "tools/call",
                json!({"name": "echo", "arguments": {"a": 1}}),
            ),
        )
        .await;
        assert_eq!(response["id"], 3);
        assert_eq!(
            response["result"],
            json!({"content": [{"type": "text", "text": r#"{"a":1}"#}]})
        );
        assert!(response.get("error").is_none());
    }

    #[tokio::test]
    async fn tools_call_defaults_absent_or_null_arguments_to_an_empty_object() {
        for params in [
            json!({"name": "echo"}),
            json!({"name": "echo", "arguments": null}),
        ] {
            let response = dispatch(&server(), request(json!(1), "tools/call", params)).await;
            assert_eq!(response["result"]["content"][0]["text"], "{}");
        }
    }

    #[tokio::test]
    async fn tools_call_unknown_tool_is_invalid_params() {
        let response = dispatch(
            &server(),
            request(json!(4), "tools/call", json!({"name": "nope"})),
        )
        .await;
        assert_eq!(response["id"], 4);
        assert_eq!(response["error"]["code"], error_codes::INVALID_PARAMS);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("nope")
        );
        assert!(response.get("result").is_none());
    }

    #[tokio::test]
    async fn tools_call_rejects_malformed_params_before_calling_the_handler() {
        for (params, fragment) in [
            (json!(["echo"]), "must be an object"),
            (json!({"arguments": {}}), "string `name`"),
            (
                json!({"name": "echo", "arguments": [1]}),
                "must be an object",
            ),
        ] {
            let response =
                dispatch(&server(), request(json!(1), "tools/call", params.clone())).await;
            assert_eq!(
                response["error"]["code"],
                error_codes::INVALID_PARAMS,
                "{params}"
            );
            assert!(
                response["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(fragment)
            );
        }
        let response = dispatch(&server(), request(json!(1), "tools/call", Value::Null)).await;
        assert_eq!(response["error"]["code"], error_codes::INVALID_PARAMS);
    }

    /// A failing handler is a *result* with `isError: true`, not a JSON-RPC
    /// error: the call was well-formed, the tool failed. The two channels
    /// stay distinguishable to the client. MUT:tool-error-distinction
    #[tokio::test]
    async fn tool_handler_error_is_a_result_with_is_error_not_a_jsonrpc_error() {
        let response = dispatch(
            &server(),
            request(json!(9), "tools/call", json!({"name": "fail"})),
        )
        .await;
        assert_eq!(response["id"], 9);
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(
            response["result"],
            json!({"content": [{"type": "text", "text": "tool not implemented yet"}], "isError": true})
        );
    }

    /// OpenCode calls these unconditionally after `initialize`; they answer
    /// empty, not "method not found". MUT:list-shape
    #[tokio::test]
    async fn the_three_optional_lists_answer_empty() {
        for (method, key) in [
            ("prompts/list", "prompts"),
            ("resources/list", "resources"),
            ("resources/templates/list", "resourceTemplates"),
        ] {
            let response = dispatch(&server(), request(json!(1), method, json!({}))).await;
            assert_eq!(response["result"], json!({key: []}), "{method}");
        }
    }

    #[tokio::test]
    async fn notifications_answer_nothing() {
        let server = server();
        for method in [
            "notifications/initialized",
            "notifications/cancelled",
            "ping",
        ] {
            let notification = json!({"jsonrpc": "2.0", "method": method, "params": {}});
            assert!(
                server.handle_message(&notification).await.is_none(),
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let response = dispatch(&server(), request(json!(5), "frobnicate", json!({}))).await;
        assert_eq!(response["id"], 5);
        assert_eq!(response["error"]["code"], error_codes::METHOD_NOT_FOUND);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("frobnicate")
        );
    }

    #[tokio::test]
    async fn wrong_or_missing_jsonrpc_version_is_invalid_request() {
        for wire in [
            r#"{"jsonrpc": "1.0", "id": 1, "method": "ping"}"#,
            r#"{"id": 1, "method": "ping"}"#,
            r#"{"jsonrpc": "2.0", "id": 1}"#,
        ] {
            let message: Value = serde_json::from_str(wire).unwrap();
            let response = dispatch(&server(), message).await;
            assert_eq!(
                response["error"]["code"],
                error_codes::INVALID_REQUEST,
                "{wire}"
            );
            assert_eq!(response["id"], 1);
        }
    }

    /// A null `id` is "no id" by the plana convention: a notification, and
    /// a notification is never answered. MUT:null-id
    #[tokio::test]
    async fn null_id_is_a_notification() {
        let message = json!({"jsonrpc": "2.0", "id": null, "method": "ping"});
        assert!(server().handle_message(&message).await.is_none());
    }

    #[tokio::test]
    async fn batch_and_scalar_messages_are_invalid_request_with_null_id() {
        for message in [
            json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
            json!("x"),
            json!(42),
        ] {
            let response = dispatch(&server(), message.clone()).await;
            assert_eq!(response["error"]["code"], error_codes::INVALID_REQUEST);
            assert_eq!(response["id"], Value::Null, "{message}");
        }
    }

    #[tokio::test]
    async fn ids_are_echoed_verbatim() {
        for id in [json!("s-1"), json!(0), json!(-42), json!(1.5)] {
            let response = dispatch(&server(), request(id.clone(), "ping", json!({}))).await;
            assert_eq!(response["id"], id);
        }
    }

    #[tokio::test]
    async fn handle_line_is_silent_on_blank_and_answers_garbage_with_a_parse_error() {
        let server = server();
        assert!(server.handle_line("").await.is_none());
        assert!(server.handle_line("   \n ").await.is_none());
        let line = server.handle_line("{ not json").await.unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["error"]["code"], error_codes::PARSE_ERROR);
        assert_eq!(response["id"], Value::Null);
        let line = server
            .handle_line("\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        assert!(
            line.ends_with('}') && !line.contains('\n'),
            "one line, no newline inside: {line}"
        );
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
    }
}
