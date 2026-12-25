//! The tool-handler contract an embedding service implements.
//!
//! The crate owns protocol and transports; a service plugs its verbs in
//! through [`McpHandler`] — the tool list it advertises and the
//! implementation behind each name. Nothing here knows what a tool does.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Behavioural hints for one tool (MCP `ToolAnnotations`, `2025-03-26`):
/// optional, advisory, serialized camelCase. Clients use them to place a
/// confirmation prompt or to treat a tool as safe to retry; they are hints,
/// not a security boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// A human-readable title for the tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The tool does not modify its environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// The tool may perform destructive updates (meaningful only when not
    /// read-only; MCP default is `true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// Repeated calls with the same arguments have no additional effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    /// The tool interacts with entities outside the local process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotations {
    /// Annotations with every hint unset.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the human-readable title.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Mark the tool as read-only (it does not modify its environment).
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only_hint = Some(true);
        self
    }

    /// Set whether the tool may destroy data.
    #[must_use]
    pub fn destructive(mut self, destructive: bool) -> Self {
        self.destructive_hint = Some(destructive);
        self
    }

    /// Set whether repeated identical calls are idempotent.
    #[must_use]
    pub fn idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent_hint = Some(idempotent);
        self
    }

    /// Set whether the tool reaches outside the local process.
    #[must_use]
    pub fn open_world(mut self, open_world: bool) -> Self {
        self.open_world_hint = Some(open_world);
        self
    }
}

/// One tool as advertised by `tools/list`: its name, the description a
/// harness shows the model, a JSON Schema for the `arguments` object
/// (`inputSchema` on the wire), and optional [`ToolAnnotations`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// The `name` a `tools/call` names; unique within a server.
    pub name: String,
    /// What the tool does, shown to the model.
    pub description: String,
    /// JSON Schema (an `object` schema) for the call arguments.
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    /// Optional behavioural hints; omitted from the wire when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

impl ToolSpec {
    /// Describe a tool.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            annotations: None,
        }
    }

    /// Attach behavioural hints to the tool.
    #[must_use]
    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }
}

/// The result of one `tools/call`: MCP content blocks plus the `isError`
/// flag.
///
/// A tool that fails reports it here with `is_error = true` — a
/// **successful** JSON-RPC response — because the call itself was
/// well-formed; only protocol-level problems (unknown tool, malformed
/// arguments) are JSON-RPC errors. The two channels stay distinguishable to
/// the client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallToolResult {
    /// MCP content blocks, e.g. `{"type": "text", "text": "…"}`.
    pub content: Vec<Value>,
    /// Whether the tool reported a failure. Omitted from the wire when false.
    #[serde(
        default,
        rename = "isError",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub is_error: bool,
}

impl CallToolResult {
    /// One text block.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![json!({ "type": "text", "text": text.into() })],
            is_error: false,
        }
    }

    /// One text block carrying the compact JSON of `value`.
    #[must_use]
    pub fn json(value: Value) -> Self {
        Self::text(value.to_string())
    }

    /// A failed call: `isError: true` with the message as its text.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(message)
        }
    }
}

impl From<ToolError> for CallToolResult {
    fn from(error: ToolError) -> Self {
        Self::error(error.message)
    }
}

/// A tool-level failure, reported inside the `tools/call` result with
/// `isError: true` rather than as a JSON-RPC protocol error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    /// What went wrong, for the model to read.
    pub message: String,
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
        }
    }
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self { message }
    }
}

/// What a service provides to the leg: its tool list and the implementations.
///
/// `list_tools` is consulted on every `tools/list` **and** as the existence
/// check before every `tools/call`, so it must be cheap — a static table or
/// a cached registry. `call_tool` runs concurrently with other calls on
/// both transports and must be cancellation-safe.
#[async_trait]
pub trait McpHandler: Send + Sync + 'static {
    /// The tools this server advertises, in listing order.
    fn list_tools(&self) -> Vec<ToolSpec>;

    /// Run the tool named `name` (one of [`Self::list_tools`]) on
    /// `arguments`, which is always a JSON object.
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<CallToolResult, ToolError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_spec_serializes_the_schema_under_input_schema() {
        let spec = ToolSpec::new("echo", "Echo.", json!({"type": "object"}));
        let wire = serde_json::to_value(&spec).unwrap();
        assert_eq!(wire["inputSchema"], json!({"type": "object"}));
        assert!(
            wire.get("input_schema").is_none(),
            "the snake_case field must not leak: {wire}"
        );
        assert_eq!(
            serde_json::from_value::<ToolSpec>(wire.clone()).unwrap(),
            spec
        );
        assert!(
            wire.get("annotations").is_none(),
            "an unannotated tool omits the field: {wire}"
        );
    }

    /// Annotations serialise camelCase under `annotations`, and only the set
    /// hints appear. MUT:annotations
    #[test]
    fn tool_annotations_serialize_camel_case_under_annotations() {
        let spec = ToolSpec::new("turn_run", "Run one turn.", json!({"type": "object"}))
            .with_annotations(
                ToolAnnotations::new()
                    .title("Run a turn")
                    .destructive(false)
                    .idempotent(false)
                    .open_world(true),
            );
        let wire = serde_json::to_value(&spec).unwrap();
        assert_eq!(
            wire["annotations"],
            json!({
                "title": "Run a turn",
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            }),
            "camelCase keys, unset hints omitted: {wire}"
        );
        assert!(wire["annotations"].get("readOnlyHint").is_none());
        assert!(wire["annotations"].get("read_only_hint").is_none());
        let back: ToolSpec = serde_json::from_value(wire).unwrap();
        assert_eq!(back, spec);
        let read_only = ToolAnnotations::new().read_only();
        let wire = serde_json::to_value(&read_only).unwrap();
        assert_eq!(wire, json!({"readOnlyHint": true}));
    }

    #[test]
    fn call_tool_result_shapes() {
        let text = serde_json::to_value(CallToolResult::text("hi")).unwrap();
        assert_eq!(text, json!({"content": [{"type": "text", "text": "hi"}]}));
        assert!(text.get("isError").is_none(), "false is omitted: {text}");

        let json_result = serde_json::to_value(CallToolResult::json(json!({"a": 1}))).unwrap();
        assert_eq!(json_result["content"][0]["text"], r#"{"a":1}"#);

        let failed = serde_json::to_value(CallToolResult::from(ToolError::from("nope"))).unwrap();
        assert_eq!(
            failed,
            json!({"content": [{"type": "text", "text": "nope"}], "isError": true})
        );
        assert_eq!(ToolError::from("x".to_owned()), ToolError::from("x"));
    }
}
