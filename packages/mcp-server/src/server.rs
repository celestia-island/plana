//! The stateless dispatcher: one JSON-RPC message in, zero or one out (a
//! batch array answers with one array while the negotiated revision allows
//! batching; see [`Self::handle_message`]).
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

/// Default cap on items in one JSON-RPC batch array.
///
/// A batch is answered as one array, so its answers are materialised together
/// (peak memory = items × one answer). 64 keeps that product small for any
/// tool table while leaving room for every real harness batch (none of the
/// harnesses tried sends more than a handful of items).
pub const DEFAULT_MAX_BATCH_ITEMS: usize = 64;

/// Caps on one JSON-RPC batch array. `max_batch_items` bounds every item (a
/// dispatched batch materialises all its answers at once, so peak memory is
/// at most `max_batch_items` × one answer); `max_batch_calls` bounds the
/// `tools/call` items, each of which holds an in-flight permit on stdio.
/// Both default to [`DEFAULT_MAX_BATCH_ITEMS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchLimits {
    /// Maximum items in one batch, whatever their method.
    pub max_batch_items: usize,
    /// Maximum `tools/call` items in one batch.
    pub max_batch_calls: usize,
}

impl Default for BatchLimits {
    fn default() -> Self {
        Self {
            max_batch_items: DEFAULT_MAX_BATCH_ITEMS,
            max_batch_calls: DEFAULT_MAX_BATCH_ITEMS,
        }
    }
}

/// The verdict on a batch array before any item is dispatched.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BatchAdmission {
    /// Dispatch item by item.
    Dispatch,
    /// Refuse the whole array with one `-32600` carrying this message;
    /// `None` instead of a message when the array holds only notifications,
    /// which are never answered.
    Refuse(Option<String>),
}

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
    versions_custom: bool,
    batch_limits: BatchLimits,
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
            versions_custom: false,
            batch_limits: BatchLimits::default(),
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
        self.versions_custom = true;
        self
    }

    /// Replace the batch caps (default [`BatchLimits::default`]).
    #[must_use]
    pub fn with_batch_limits(mut self, limits: BatchLimits) -> Self {
        self.batch_limits = limits;
        self
    }

    /// The batch caps in force.
    #[must_use]
    pub fn batch_limits(&self) -> &BatchLimits {
        &self.batch_limits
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

    /// A view of this server for the Streamable HTTP leg: the handler and
    /// instructions are shared, and a server built without
    /// [`Self::with_versions`] advertises
    /// [`VersionSet::streamable_http_default`] instead of the stdio set —
    /// `2024-11-05` has no Streamable HTTP transport and is never answered
    /// there.
    #[must_use]
    pub(crate) fn http_view(&self) -> Self {
        let mut view = Self {
            info: self.info.clone(),
            instructions: self.instructions.clone(),
            versions: self.versions.clone(),
            versions_custom: self.versions_custom,
            batch_limits: self.batch_limits,
            handler: self.handler.clone(),
        };
        if !view.versions_custom {
            view.versions = VersionSet::streamable_http_default();
        }
        view
    }

    /// Override the revisions of this server (marks them custom, so a later
    /// HTTP view keeps them).
    pub(crate) fn set_versions(&mut self, versions: VersionSet) {
        self.versions = versions;
        self.versions_custom = true;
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
    ///
    /// A JSON-RPC **batch array** is dispatched item by item while the newest
    /// revision this server supports still admits batching (below
    /// [`BATCHING_REMOVED_IN`]) and the array fits [`Self::batch_limits`]:
    /// the answers come back as one array, or `None` when every item was a
    /// notification. A server whose newest revision is `2025-06-18` or later,
    /// an empty array, or an array over either cap is refused whole with one
    /// `-32600` (nothing when the array holds only notifications: a
    /// notification is never answered). Peak memory of a dispatched batch is
    /// bounded by `max_batch_items` × one answer.
    pub async fn handle_message(&self, message: &Value) -> Option<Value> {
        let Some(items) = message.as_array() else {
            return self.handle_item(message).await;
        };
        if let Some(refusal) = self.admit_message(message) {
            return Some(refusal);
        }
        let mut responses = Vec::with_capacity(items.len());
        for item in items {
            if let Some(response) = self.handle_item(item).await {
                responses.push(response);
            }
        }
        (!responses.is_empty()).then_some(Value::Array(responses))
    }

    /// Admit a parsed message before any permit is taken or any item runs.
    ///
    /// `None` for a single message (always admitted here; the dispatcher
    /// still validates it) and for an admitted batch. `Some(response)` is the
    /// whole-batch refusal to write instead of dispatching: one `-32600` for
    /// a server without batching, an empty array, or an array over either
    /// [`BatchLimits`] cap — and `None` when the refused array holds only
    /// notifications, which are never answered. The stdio loop calls this
    /// **before** the in-flight permits, so an over-cap batch answers the
    /// same single `-32600` whether the leg is busy or not.
    pub fn admit_message(&self, message: &Value) -> Option<Value> {
        let items = message.as_array()?;
        match self.admit_batch(items) {
            BatchAdmission::Dispatch => None,
            BatchAdmission::Refuse(reason) => {
                reason.map(|reason| error(Value::Null, error_codes::INVALID_REQUEST, &reason))
            }
        }
    }

    /// Admit a batch array before any item runs: batching must be allowed at
    /// the newest revision, and the array must fit both caps. An empty array
    /// is always refused (an empty batch is not allowed, whatever the
    /// revision); any other array of only notifications is never answered.
    /// `is_call` / `is_notification` look at JSON **objects** only: a scalar
    /// or nested array is neither a call nor a notification for these caps
    /// (it is counted as an item and answered its own `-32600` when
    /// dispatched).
    pub(crate) fn admit_batch(&self, items: &[Value]) -> BatchAdmission {
        if items.is_empty() {
            return BatchAdmission::Refuse(Some(
                "Invalid Request: an empty batch is not allowed".to_owned(),
            ));
        }
        let only_notifications = items.iter().all(is_notification);
        if !self.versions.batching_allowed() {
            return BatchAdmission::Refuse((!only_notifications).then(|| {
                "Invalid Request: JSON-RPC batching is not supported at the newest revision"
                    .to_owned()
            }));
        }
        if items.len() > self.batch_limits.max_batch_items {
            return BatchAdmission::Refuse((!only_notifications).then(|| {
                format!(
                    "Invalid Request: the batch has {} items; at most {} are admitted",
                    items.len(),
                    self.batch_limits.max_batch_items
                )
            }));
        }
        let calls = items.iter().filter(|item| is_call(item)).count();
        if calls > self.batch_limits.max_batch_calls {
            return BatchAdmission::Refuse((!only_notifications).then(|| {
                format!(
                    "Invalid Request: the batch has {calls} tools/call items; at most {} are admitted",
                    self.batch_limits.max_batch_calls
                )
            }));
        }
        BatchAdmission::Dispatch
    }

    /// Dispatch one single JSON-RPC message (never an array).
    async fn handle_item(&self, message: &Value) -> Option<Value> {
        let Some(object) = message.as_object() else {
            // A scalar: no single request can be identified.
            return Some(error(
                Value::Null,
                error_codes::INVALID_REQUEST,
                "Invalid Request: expected a JSON-RPC object",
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

/// Whether a single message is a `tools/call` (notification or request).
pub(crate) fn is_call(message: &Value) -> bool {
    message
        .as_object()
        .is_some_and(|object| object.get("method").and_then(Value::as_str) == Some("tools/call"))
}

/// Whether a single message is a notification (no `id`, or `id: null`).
/// Only a JSON object can be one: a scalar or nested array is neither a
/// notification nor a call for the batch caps.
pub(crate) fn is_notification(message: &Value) -> bool {
    message
        .as_object()
        .is_some_and(|object| object.get("id").is_none_or(|id| id.is_null()))
}

/// The `id` of a single message, or `Value::Null` when it has none.
pub(crate) fn id_of(message: &Value) -> Value {
    message.get("id").cloned().unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::{ToolError, ToolSpec};
    use crate::{DEFAULT_MAX_BATCH_ITEMS, LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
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

    /// A batch of only scalars (strings, numbers, nested arrays) over the
    /// item cap answers exactly ONE `-32600` object on the caps path — a
    /// scalar is neither a call nor a notification, so the batch is not
    /// "all notifications" and may not go silent. This pins the caps path of
    /// the object-only `is_notification` rule (the dispatch path is pinned by
    /// the `not-an-object` item in the dispatch test). MUT:scalar-batch-cap
    #[tokio::test]
    async fn a_batch_of_scalars_over_the_cap_answers_one_refusal() {
        let server = server();
        let scalars: Vec<Value> = (0..65)
            .map(|n| match n % 3 {
                0 => json!(format!("s{n}")),
                1 => json!(n),
                _ => json!([n]),
            })
            .collect();
        let batch = Value::Array(scalars);
        let refused = server
            .admit_message(&batch)
            .expect("an all-scalar over-cap batch is answered, not silent");
        assert!(refused.is_object(), "one object: {refused}");
        assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
        assert_eq!(refused["id"], Value::Null);
        // Through the dispatcher the same single object (not an array of 65).
        let again = dispatch(&server, batch).await;
        assert!(again.is_object(), "{again}");
        assert_eq!(again["error"]["code"], error_codes::INVALID_REQUEST);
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

    /// A scalar (non-object) message cannot be identified as a request: one
    /// `-32600` with a null id.
    #[tokio::test]
    async fn scalar_messages_are_invalid_request_with_null_id() {
        for message in [json!("x"), json!(42)] {
            let response = dispatch(&server(), message.clone()).await;
            assert_eq!(response["error"]["code"], error_codes::INVALID_REQUEST);
            assert_eq!(response["id"], Value::Null, "{message}");
        }
    }

    /// While the newest supported revision is below `2025-06-18`, an array is
    /// a JSON-RPC batch: each item is dispatched and the answers come back as
    /// one array; all-notification batches answer nothing; an empty batch is
    /// refused whole and an unidentifiable item answers its own `-32600`.
    /// MUT:batch-version-gate
    #[tokio::test]
    async fn batch_arrays_dispatch_per_item_while_the_revision_allows_batching() {
        let batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "echo", "arguments": {"a": 1}}},
            "not-an-object"
        ]);
        let response = dispatch(&server(), batch).await;
        let answers = response.as_array().expect("a batch answers an array");
        assert_eq!(
            answers.len(),
            3,
            "the notification contributes no entry: {answers:?}"
        );
        assert_eq!(answers[0]["id"], 1);
        assert_eq!(answers[0]["result"], json!({}));
        assert_eq!(answers[1]["id"], 2);
        assert_eq!(answers[1]["result"]["content"][0]["text"], r#"{"a":1}"#);
        assert_eq!(answers[2]["error"]["code"], error_codes::INVALID_REQUEST);
        assert_eq!(answers[2]["id"], Value::Null);

        let notifications_only = json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}]);
        assert!(
            server().handle_message(&notifications_only).await.is_none(),
            "an all-notification batch answers nothing"
        );

        let empty = dispatch(&server(), json!([])).await;
        assert!(
            empty.is_object(),
            "the empty batch is refused whole: {empty}"
        );
        assert_eq!(empty["error"]["code"], error_codes::INVALID_REQUEST);
        assert_eq!(empty["id"], Value::Null);
    }

    /// Once the newest supported revision is `2025-06-18`, every batch array
    /// is refused with one `-32600` (batching was removed in that revision)
    /// while a single object still dispatches. MUT:batch-version-gate
    #[tokio::test]
    async fn batch_arrays_are_refused_once_the_newest_revision_is_2025_06_18() {
        let newer = McpServer::new(ServerInfo::new("newer", "0.0.1"), Fixture)
            .with_versions(VersionSet::new(["2025-06-18"]).unwrap());
        let response = dispatch(
            &newer,
            json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
        )
        .await;
        assert_eq!(response["error"]["code"], error_codes::INVALID_REQUEST);
        assert_eq!(response["id"], Value::Null);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not supported at the newest revision"),
            "{response}"
        );
        let single = dispatch(&newer, request(json!(1), "ping", json!({}))).await;
        assert_eq!(single["result"], json!({}));
    }

    /// A batch over the item cap or the `tools/call` cap is refused whole
    /// with one `-32600` before any item runs; the caps are configurable and
    /// default to 64/64. MUT:batch-item-cap
    #[tokio::test]
    async fn a_batch_over_either_cap_is_refused_whole() {
        let server = server();
        assert_eq!(
            (
                server.batch_limits().max_batch_items,
                server.batch_limits().max_batch_calls
            ),
            (DEFAULT_MAX_BATCH_ITEMS, DEFAULT_MAX_BATCH_ITEMS)
        );
        let pings: Vec<Value> = (0..65)
            .map(|id| request(json!(id), "ping", json!({})))
            .collect();
        let refused = dispatch(&server, Value::Array(pings)).await;
        assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
        assert_eq!(refused["id"], Value::Null);
        assert!(
            refused.is_object(),
            "one error object, not an array: {refused}"
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("65 items"),
            "{refused}"
        );

        let tight = McpServer::new(ServerInfo::new("tight", "0.0.1"), Fixture).with_batch_limits(
            BatchLimits {
                max_batch_items: 10,
                max_batch_calls: 1,
            },
        );
        let two_calls = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "echo"}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "echo"}}
        ]);
        let refused = dispatch(&tight, two_calls).await;
        assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("2 tools/call items"),
            "{refused}"
        );
        // At the cap is admitted: one call plus a ping.
        let at_cap = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "echo"}},
            {"jsonrpc": "2.0", "id": 2, "method": "ping"}
        ]);
        let admitted = dispatch(&tight, at_cap).await;
        let answers = admitted
            .as_array()
            .expect("at the cap the batch is dispatched");
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0]["id"], 1);
        assert_eq!(answers[1]["result"], json!({}));
    }

    /// A refused batch of only notifications answers nothing — a notification
    /// is never replied to, whatever the verdict. MUT:batch-item-cap
    #[tokio::test]
    async fn an_over_cap_batch_of_only_notifications_answers_nothing() {
        let notifications: Vec<Value> = (0..65)
            .map(|_| json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .collect();
        assert!(
            server()
                .handle_message(&Value::Array(notifications))
                .await
                .is_none()
        );
        let newer = McpServer::new(ServerInfo::new("newer", "0.0.1"), Fixture)
            .with_versions(VersionSet::new(["2025-06-18"]).unwrap());
        assert!(
            newer
                .handle_message(&json!([{"jsonrpc": "2.0", "method": "ping"}]))
                .await
                .is_none()
        );
    }

    /// The caps are inclusive: a batch of exactly `max_batch_items` items is
    /// dispatched and one more is refused whole; `admit_message` lets a single
    /// message through. MUT:batch-item-cap
    #[tokio::test]
    async fn a_batch_at_the_item_cap_is_dispatched_and_one_more_is_refused() {
        let server = server();
        let exactly: Vec<Value> = (0..DEFAULT_MAX_BATCH_ITEMS)
            .map(|id| request(json!(id), "ping", json!({})))
            .collect();
        assert!(
            server
                .admit_message(&Value::Array(exactly.clone()))
                .is_none()
        );
        let answers = dispatch(&server, Value::Array(exactly)).await;
        assert_eq!(
            answers.as_array().unwrap().len(),
            DEFAULT_MAX_BATCH_ITEMS,
            "exactly at the cap is dispatched"
        );
        let one_more: Vec<Value> = (0..=DEFAULT_MAX_BATCH_ITEMS)
            .map(|id| request(json!(id), "ping", json!({})))
            .collect();
        let refused = server.admit_message(&Value::Array(one_more)).unwrap();
        assert_eq!(refused["error"]["code"], error_codes::INVALID_REQUEST);
        assert!(
            server
                .admit_message(&request(json!(1), "ping", json!({})))
                .is_none()
        );
    }

    /// An empty batch is always refused with `-32600`, whatever the newest
    /// revision — the empty check precedes the batching check, so a server
    /// without batching answers the same object (not silence). MUT:empty-batch
    #[tokio::test]
    async fn an_empty_batch_is_always_refused_whatever_the_revision() {
        let newer = McpServer::new(ServerInfo::new("newer", "0.0.1"), Fixture)
            .with_versions(VersionSet::new(["2025-06-18"]).unwrap());
        for server in [&server(), &newer] {
            let refused = dispatch(server, json!([])).await;
            assert_eq!(
                refused["error"]["code"],
                error_codes::INVALID_REQUEST,
                "{refused}"
            );
            assert!(refused.is_object(), "{refused}");
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("empty")
            );
        }
    }

    /// A server built without `with_versions` keeps the full set on stdio and
    /// advertises only the Streamable HTTP set on the HTTP view (no
    /// `2024-11-05` there); an explicit `with_versions` wins on both.
    /// MUT:http-version-set
    #[tokio::test]
    async fn http_view_defaults_to_the_streamable_http_version_set() {
        let stdio = server();
        let http = stdio.http_view();
        assert_eq!(
            stdio.versions().as_slice(),
            ["2024-11-05", "2025-03-26"],
            "the stdio leg keeps the full supported set"
        );
        assert_eq!(http.versions().as_slice(), ["2025-03-26"]);
        let response = dispatch(
            &http,
            request(
                json!(1),
                "initialize",
                json!({"protocolVersion": "2024-11-05"}),
            ),
        )
        .await;
        assert_eq!(
            response["result"]["protocolVersion"], "2025-03-26",
            "an HTTP client asking 2024-11-05 is answered the Streamable HTTP revision"
        );

        let custom = server().with_versions(VersionSet::new(["2024-11-05"]).unwrap());
        assert_eq!(custom.http_view().versions().as_slice(), ["2024-11-05"]);
        let mut overridden = server().http_view();
        overridden.set_versions(VersionSet::new(["2025-11-25"]).unwrap());
        assert_eq!(overridden.versions().latest(), "2025-11-25");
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
