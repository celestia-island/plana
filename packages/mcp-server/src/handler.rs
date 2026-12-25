//! The tool-handler contract an embedding service implements.
//!
//! The crate owns protocol and transports; a service plugs its verbs in
//! through [`McpHandler`] — the tool list it advertises and the
//! implementation behind each name. Nothing here knows what a tool does.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One tool as advertised by `tools/list`: its name, the description a
/// harness shows the model, and a JSON Schema for the `arguments` object
/// (`inputSchema` on the wire).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// The `name` a `tools/call` names; unique within a server.
    pub name: String,
    /// What the tool does, shown to the model.
    pub description: String,
    /// JSON Schema (an `object` schema) for the call arguments.
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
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
        }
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
        assert_eq!(serde_json::from_value::<ToolSpec>(wire).unwrap(), spec);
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
