//! Wire v1 frame types - the explicit kind discriminator plus the long-task
//! op channel.
//!
//! This module is additive: the legacy envelope types stay in super::types and
//! remain the dual-read source for connections that have not negotiated the
//! kind feature yet. Every frame on the wire is one JSON object; kind selects
//! one of four shapes:
//!
//! - call  - a request carrying a UUID id; exactly one reply.
//! - reply - the answer to a call (or an op acceptance carrying op_id).
//! - event - a one-way message with no UUID.
//! - op    - one frame of a long-task channel bound by op_id, with a phase and
//!   a monotonically increasing seq.
//!
//! The wire version stays 1; feature negotiation happens in the handshake
//! (features), never by bumping WIRE_VERSION.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ts_rs::TS;
use uuid::Uuid;

use super::types::{
    error_codes, Id, JsonRpcError, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, JSONRPC_VERSION,
};

/// Handshake feature names. A peer advertises the set it understands; the
/// server stores it per connection and never sends a frame the peer did not
/// declare.
pub const FEATURE_KIND: &str = "kind";
pub const FEATURE_OP: &str = "op";
pub const FEATURE_EVENT_FANOUT: &str = "event-fanout";
pub const FEATURE_CLIENT_EVENTS: &str = "client-events";
pub const FEATURE_REVERSE_CALL: &str = "reverse-call";

/// Wire version. Stays 1: this revision is folded into v1 while the fleet is
/// pre-GA; the first public GA freezes it.
pub const WIRE_VERSION: u32 = 1;

fn default_jsonrpc() -> String {
    JSONRPC_VERSION.to_string()
}

/// The frame discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "wire.ts")]
pub enum WireKind {
    Call,
    Reply,
    Event,
    Op,
}

impl WireKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Reply => "reply",
            Self::Event => "event",
            Self::Op => "op",
        }
    }
}

impl fmt::Display for WireKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The op frame lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "wire.ts")]
pub enum OpPhase {
    /// Server to client: incremental progress.
    Progress,
    /// Client to server: additional input for the running task.
    Input,
    /// Server to client: a question; the client answers with Answer.
    Ask,
    /// Client to server: the answer to an Ask; ref names the ask seq.
    Answer,
    /// Server to client: terminal success.
    Done,
    /// Server to client: terminal failure.
    Error,
}

impl OpPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Input => "input",
            Self::Ask => "ask",
            Self::Answer => "answer",
            Self::Done => "done",
            Self::Error => "error",
        }
    }

    /// True for the two terminal phases. Exactly one terminal frame ends an op.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Error)
    }

    /// True for phases a client is allowed to originate.
    pub const fn is_client_phase(self) -> bool {
        matches!(self, Self::Input | Self::Answer)
    }

    /// True for phases a server is allowed to originate.
    pub const fn is_server_phase(self) -> bool {
        matches!(self, Self::Progress | Self::Ask | Self::Done | Self::Error)
    }
}

impl fmt::Display for OpPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Machine-readable reason attached to a -32600 invalid-frame answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "wire.ts")]
pub enum FrameReason {
    Parse,
    InvalidShape,
    MissingKind,
    UnknownKind,
    JsonrpcVersion,
    IdMissing,
    IdNotUuid,
    IdForbidden,
    MethodMissing,
    MethodForbidden,
    ParamsForbidden,
    ResultAndError,
    ResultMissing,
    ResultForbidden,
    ErrorRequired,
    ErrorForbidden,
    OpIdMissing,
    OpIdInvalid,
    OpIdForbidden,
    PhaseMissing,
    PhaseUnknown,
    PhaseForbidden,
    SeqMissing,
    SeqInvalid,
    SeqForbidden,
    RefRequired,
    RefForbidden,
    ExpiresRequired,
    ExpiresForbidden,
    TerminalViolation,
    KindMethodMismatch,
    DirectionViolation,
}

/// A frame validation / classification failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError {
    /// The machine-readable reason (serialized into error.data.reason).
    pub reason: FrameReason,
    /// Human-readable detail; never carries credentials.
    pub detail: String,
}

impl FrameError {
    pub fn new(reason: FrameReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }

    /// The JSON-RPC error object a server answers with.
    pub fn to_jsonrpc_error(&self) -> JsonRpcError {
        JsonRpcError::new(
            error_codes::INVALID_REQUEST,
            format!("invalid frame: {}", self.detail),
        )
        .with_data(json!({ "reason": self.reason }))
    }
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.reason, self.detail)
    }
}

impl std::error::Error for FrameError {}

impl From<serde_json::Error> for FrameError {
    fn from(value: serde_json::Error) -> Self {
        Self::new(FrameReason::Parse, value.to_string())
    }
}

/// Server wire mode during the dual-read migration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "wire.ts")]
pub enum WireMode {
    /// Old frames only, old emission shape (the pre-v1 behaviour).
    Legacy,
    /// Accept both, emit kind frames; the migration default.
    #[default]
    Dual,
    /// Require kind; no legacy fallback.
    Strict,
}

/// A parsed frame plus whether it came from the legacy shape.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFrame {
    /// The canonical frame.
    pub frame: Frame,
    /// True when the input omitted kind and was classified structurally.
    pub legacy: bool,
}

/// A request/reply id: a UUID string for new frames, or the legacy number /
/// null shapes. A dedicated type (rather than Option<Value>) is what keeps an
/// explicit JSON null distinct from an absent field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameId {
    Null,
    String(String),
    Number(i64),
}

impl Serialize for FrameId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Null => serializer.serialize_none(),
            Self::String(value) => serializer.serialize_str(value),
            Self::Number(value) => serializer.serialize_i64(*value),
        }
    }
}

impl<'de> Deserialize<'de> for FrameId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Null => Ok(Self::Null),
            Value::String(value) => Ok(Self::String(value)),
            Value::Number(number) => number
                .as_i64()
                .map(Self::Number)
                .ok_or_else(|| serde::de::Error::custom("id number must fit i64")),
            _ => Err(serde::de::Error::custom(
                "id must be a string, number or null",
            )),
        }
    }
}

fn deserialize_optional_frame_id<'de, D>(deserializer: D) -> Result<Option<FrameId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    FrameId::deserialize(deserializer).map(Some)
}

/// One wire frame. A flat struct (rather than an enum) keeps the serde and
/// TypeScript bindings simple; Frame::validate enforces the per-kind rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(export, export_to = "wire.ts")]
pub struct Frame {
    #[serde(default = "default_jsonrpc")]
    pub jsonrpc: String,
    pub kind: WireKind,
    /// call/reply request correlation. UUID string for new frames; the legacy
    /// shape may carry a number or null (only for parse-error replies).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_frame_id",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    #[ts(type = "string | number | null")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub id: Option<FrameId>,
    /// Long-task handle; op frames and op-accepting reply frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub op_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub phase: Option<OpPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub seq: Option<u64>,
    /// The ask seq an answer refers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub r#ref: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<JsonRpcError>,
    /// Remaining validity of an op, in seconds, measured from creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub expires_in: Option<u64>,
    /// Absolute expiry (Unix epoch milliseconds); avoids client clock math.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub expires_at: Option<i64>,
}

impl Frame {
    fn empty(kind: WireKind) -> Self {
        Self {
            jsonrpc: default_jsonrpc(),
            kind,
            id: None,
            op_id: None,
            phase: None,
            seq: None,
            r#ref: None,
            method: None,
            params: None,
            result: None,
            error: None,
            expires_in: None,
            expires_at: None,
        }
    }

    /// A call frame. id must be a UUID v4/v7 string.
    pub fn call(id: impl Into<String>, method: impl Into<String>, params: Option<Value>) -> Self {
        let mut frame = Self::empty(WireKind::Call);
        frame.id = Some(FrameId::String(id.into()));
        frame.method = Some(method.into());
        frame.params = params;
        frame
    }

    /// A successful reply.
    pub fn reply(id: impl Into<String>, result: Value) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.id = Some(FrameId::String(id.into()));
        frame.result = Some(result);
        frame
    }

    /// An error reply.
    pub fn reply_error(id: impl Into<String>, error: JsonRpcError) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.id = Some(FrameId::String(id.into()));
        frame.error = Some(error);
        frame
    }

    /// An op-accepting reply: the call was accepted as a long task; the
    /// terminal outcome arrives as op frames, never as a second reply.
    pub fn reply_op(
        id: impl Into<String>,
        op_id: impl Into<String>,
        expires_in: u64,
        expires_at: Option<i64>,
    ) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.id = Some(FrameId::String(id.into()));
        frame.op_id = Some(op_id.into());
        frame.expires_in = Some(expires_in);
        frame.expires_at = expires_at;
        frame
    }

    /// A one-way event with no UUID.
    pub fn event(method: impl Into<String>, params: Option<Value>) -> Self {
        let mut frame = Self::empty(WireKind::Event);
        frame.method = Some(method.into());
        frame.params = params;
        frame
    }

    /// An op frame. Build the phase-specific payload with the with_* builders.
    pub fn op(
        op_id: impl Into<String>,
        phase: OpPhase,
        seq: u64,
        method: impl Into<String>,
    ) -> Self {
        let mut frame = Self::empty(WireKind::Op);
        frame.op_id = Some(op_id.into());
        frame.phase = Some(phase);
        frame.seq = Some(seq);
        frame.method = Some(method.into());
        frame
    }

    pub fn with_params(mut self, params: Value) -> Self {
        self.params = Some(params);
        self
    }

    pub fn with_result(mut self, result: Value) -> Self {
        self.result = Some(result);
        self
    }

    pub fn with_error(mut self, error: JsonRpcError) -> Self {
        self.error = Some(error);
        self
    }

    pub fn with_ref(mut self, ask_seq: u64) -> Self {
        self.r#ref = Some(ask_seq);
        self
    }

    /// True when this is an op terminal frame.
    pub fn is_terminal(&self) -> bool {
        self.kind == WireKind::Op && self.phase.is_some_and(OpPhase::is_terminal)
    }

    /// Validation for a newly minted frame. Legacy frames are classified by
    /// Frame::parse_value and are deliberately allowed to carry the old id
    /// shapes (numbers, null), so callers must not validate them here.
    pub fn validate(&self) -> Result<(), FrameError> {
        if self.jsonrpc != JSONRPC_VERSION {
            return Err(FrameError::new(
                FrameReason::JsonrpcVersion,
                format!("jsonrpc must be {JSONRPC_VERSION}"),
            ));
        }
        match self.kind {
            WireKind::Call => self.validate_call(),
            WireKind::Reply => self.validate_reply(),
            WireKind::Event => self.validate_event(),
            WireKind::Op => self.validate_op(),
        }
    }

    fn validate_call(&self) -> Result<(), FrameError> {
        match self.id.as_ref() {
            Some(FrameId::String(id)) if is_uuid_v4_or_v7(id) => {}
            Some(_) => {
                return Err(FrameError::new(
                    FrameReason::IdNotUuid,
                    "call requires a UUID v4/v7 string id",
                ));
            }
            None => {
                return Err(FrameError::new(FrameReason::IdMissing, "call requires id"));
            }
        }
        require_method(self)?;
        forbid(self.op_id.is_some(), "op_id", FrameReason::OpIdForbidden)?;
        forbid(self.phase.is_some(), "phase", FrameReason::PhaseForbidden)?;
        forbid(self.seq.is_some(), "seq", FrameReason::SeqForbidden)?;
        forbid(self.r#ref.is_some(), "ref", FrameReason::RefForbidden)?;
        forbid(
            self.result.is_some(),
            "result",
            FrameReason::ResultForbidden,
        )?;
        forbid(self.error.is_some(), "error", FrameReason::ErrorForbidden)?;
        forbid(
            self.expires_in.is_some() || self.expires_at.is_some(),
            "expires_*",
            FrameReason::ExpiresForbidden,
        )?;
        Ok(())
    }

    fn validate_reply(&self) -> Result<(), FrameError> {
        match self.id.as_ref() {
            Some(FrameId::String(id)) if is_uuid_v4_or_v7(id) => {}
            Some(FrameId::Null) => {
                let allowed = self.error.as_ref().is_some_and(|error| {
                    error.code == error_codes::PARSE_ERROR
                        || error.code == error_codes::INVALID_REQUEST
                });
                if !allowed {
                    return Err(FrameError::new(
                        FrameReason::IdNotUuid,
                        "null id is only valid on a parse/invalid-request error reply",
                    ));
                }
            }
            Some(_) => {
                return Err(FrameError::new(
                    FrameReason::IdNotUuid,
                    "reply requires a UUID v4/v7 string id",
                ));
            }
            None => {
                return Err(FrameError::new(FrameReason::IdMissing, "reply requires id"));
            }
        }
        forbid(
            self.method.is_some(),
            "method",
            FrameReason::MethodForbidden,
        )?;
        forbid(
            self.params.is_some(),
            "params",
            FrameReason::ParamsForbidden,
        )?;
        forbid(self.phase.is_some(), "phase", FrameReason::PhaseForbidden)?;
        forbid(self.seq.is_some(), "seq", FrameReason::SeqForbidden)?;
        forbid(self.r#ref.is_some(), "ref", FrameReason::RefForbidden)?;
        match self.op_id.as_deref() {
            Some(op_id) => {
                if !is_uuid_v4_or_v7(op_id) {
                    return Err(FrameError::new(
                        FrameReason::OpIdInvalid,
                        "op_id must be a UUID v4/v7 string",
                    ));
                }
                forbid(
                    self.result.is_some() || self.error.is_some(),
                    "result/error",
                    FrameReason::ResultForbidden,
                )?;
                if self.expires_in.is_none() {
                    return Err(FrameError::new(
                        FrameReason::ExpiresRequired,
                        "an op-accepting reply carries expires_in",
                    ));
                }
            }
            None => {
                forbid(
                    self.expires_in.is_some() || self.expires_at.is_some(),
                    "expires_*",
                    FrameReason::ExpiresForbidden,
                )?;
                match (self.result.is_some(), self.error.is_some()) {
                    (true, true) => {
                        return Err(FrameError::new(
                            FrameReason::ResultAndError,
                            "a reply carries exactly one of result / error",
                        ));
                    }
                    (false, false) => {
                        return Err(FrameError::new(
                            FrameReason::ResultMissing,
                            "a reply carries exactly one of result / error",
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn validate_event(&self) -> Result<(), FrameError> {
        require_method(self)?;
        forbid(self.id.is_some(), "id", FrameReason::IdForbidden)?;
        forbid(self.op_id.is_some(), "op_id", FrameReason::OpIdForbidden)?;
        forbid(self.phase.is_some(), "phase", FrameReason::PhaseForbidden)?;
        forbid(self.seq.is_some(), "seq", FrameReason::SeqForbidden)?;
        forbid(self.r#ref.is_some(), "ref", FrameReason::RefForbidden)?;
        forbid(
            self.result.is_some(),
            "result",
            FrameReason::ResultForbidden,
        )?;
        forbid(self.error.is_some(), "error", FrameReason::ErrorForbidden)?;
        forbid(
            self.expires_in.is_some() || self.expires_at.is_some(),
            "expires_*",
            FrameReason::ExpiresForbidden,
        )?;
        Ok(())
    }

    fn validate_op(&self) -> Result<(), FrameError> {
        forbid(self.id.is_some(), "id", FrameReason::IdForbidden)?;
        forbid(
            self.expires_in.is_some() || self.expires_at.is_some(),
            "expires_*",
            FrameReason::ExpiresForbidden,
        )?;
        let op_id = self
            .op_id
            .as_deref()
            .ok_or_else(|| FrameError::new(FrameReason::OpIdMissing, "op requires op_id"))?;
        if !is_uuid_v4_or_v7(op_id) {
            return Err(FrameError::new(
                FrameReason::OpIdInvalid,
                "op_id must be a UUID v4/v7 string",
            ));
        }
        let phase = self
            .phase
            .ok_or_else(|| FrameError::new(FrameReason::PhaseMissing, "op requires phase"))?;
        let seq = self
            .seq
            .ok_or_else(|| FrameError::new(FrameReason::SeqMissing, "op requires seq"))?;
        if seq == 0 {
            return Err(FrameError::new(FrameReason::SeqInvalid, "seq starts at 1"));
        }
        require_method(self)?;
        match phase {
            OpPhase::Progress | OpPhase::Ask | OpPhase::Input => {
                forbid(
                    self.result.is_some(),
                    "result",
                    FrameReason::ResultForbidden,
                )?;
                forbid(self.error.is_some(), "error", FrameReason::ErrorForbidden)?;
                forbid(self.r#ref.is_some(), "ref", FrameReason::RefForbidden)?;
            }
            OpPhase::Answer => {
                forbid(
                    self.result.is_some(),
                    "result",
                    FrameReason::ResultForbidden,
                )?;
                forbid(self.error.is_some(), "error", FrameReason::ErrorForbidden)?;
                if self.r#ref.is_none() {
                    return Err(FrameError::new(
                        FrameReason::RefRequired,
                        "answer requires ref",
                    ));
                }
            }
            OpPhase::Done => {
                forbid(self.error.is_some(), "error", FrameReason::ErrorForbidden)?;
                forbid(
                    self.params.is_some(),
                    "params",
                    FrameReason::ParamsForbidden,
                )?;
                forbid(self.r#ref.is_some(), "ref", FrameReason::RefForbidden)?;
            }
            OpPhase::Error => {
                forbid(
                    self.result.is_some(),
                    "result",
                    FrameReason::ResultForbidden,
                )?;
                forbid(
                    self.params.is_some(),
                    "params",
                    FrameReason::ParamsForbidden,
                )?;
                forbid(self.r#ref.is_some(), "ref", FrameReason::RefForbidden)?;
                if self.error.is_none() {
                    return Err(FrameError::new(
                        FrameReason::ErrorRequired,
                        "error phase requires error",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Parse one JSON object. Strict rejects a missing kind; Dual and Legacy
    /// classify the old structural shape instead.
    pub fn parse_value(value: Value, mode: WireMode) -> Result<ParsedFrame, FrameError> {
        let Some(object) = value.as_object() else {
            return Err(FrameError::new(
                FrameReason::InvalidShape,
                "a frame must be a JSON object",
            ));
        };
        let Some(kind) = object.get("kind") else {
            return match mode {
                WireMode::Strict => Err(FrameError::new(
                    FrameReason::MissingKind,
                    "strict mode requires kind",
                )),
                WireMode::Legacy | WireMode::Dual => Self::parse_legacy(value),
            };
        };
        let Some(kind) = kind.as_str() else {
            return Err(FrameError::new(
                FrameReason::UnknownKind,
                "kind must be a string",
            ));
        };
        if !matches!(kind, "call" | "reply" | "event" | "op") {
            return Err(FrameError::new(
                FrameReason::UnknownKind,
                format!("unknown kind {kind:?}"),
            ));
        }
        if let Some(phase) = object.get("phase") {
            let Some(phase) = phase.as_str() else {
                return Err(FrameError::new(
                    FrameReason::PhaseUnknown,
                    "phase must be a string",
                ));
            };
            if !matches!(
                phase,
                "progress" | "input" | "ask" | "answer" | "done" | "error"
            ) {
                return Err(FrameError::new(
                    FrameReason::PhaseUnknown,
                    format!("unknown phase {phase:?}"),
                ));
            }
        }
        let frame: Frame = serde_json::from_value(value)
            .map_err(|error| FrameError::new(FrameReason::Parse, error.to_string()))?;
        frame.validate()?;
        Ok(ParsedFrame {
            frame,
            legacy: false,
        })
    }

    /// Parse one text frame.
    pub fn parse_str(text: &str, mode: WireMode) -> Result<ParsedFrame, FrameError> {
        let value: Value = serde_json::from_str(text)
            .map_err(|error| FrameError::new(FrameReason::Parse, error.to_string()))?;
        Self::parse_value(value, mode)
    }

    fn parse_legacy(value: Value) -> Result<ParsedFrame, FrameError> {
        let message: JsonRpcMessage = serde_json::from_value(value)
            .map_err(|error| FrameError::new(FrameReason::Parse, error.to_string()))?;
        let frame = match message {
            JsonRpcMessage::Request(request) => Self::from_legacy_request(request),
            JsonRpcMessage::Notification(notification) => {
                Self::from_legacy_notification(notification)
            }
            JsonRpcMessage::Response(response) => Self::from_legacy_response(response),
        };
        Ok(ParsedFrame {
            frame,
            legacy: true,
        })
    }

    /// Convert a legacy request into a call frame (no validation; the old id
    /// shapes are preserved).
    pub fn from_legacy_request(request: JsonRpcRequest) -> Self {
        let mut frame = Self::empty(WireKind::Call);
        frame.jsonrpc = request.jsonrpc;
        frame.id = request.id.map(id_to_frame_id);
        frame.method = Some(request.method);
        frame.params = request.params;
        frame
    }

    /// Convert a legacy notification into an event frame.
    pub fn from_legacy_notification(notification: JsonRpcNotification) -> Self {
        let mut frame = Self::empty(WireKind::Event);
        frame.jsonrpc = notification.jsonrpc;
        frame.method = Some(notification.method);
        frame.params = notification.params;
        frame
    }

    /// Convert a legacy response into a reply frame.
    pub fn from_legacy_response(response: JsonRpcResponse) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.jsonrpc = response.jsonrpc;
        frame.id = Some(id_to_frame_id(response.id));
        frame.result = response.result;
        frame.error = response.error;
        frame
    }

    /// The legacy request shape for this frame, when it is representable.
    pub fn to_legacy_request(&self) -> Option<JsonRpcRequest> {
        if self.kind != WireKind::Call {
            return None;
        }
        Some(JsonRpcRequest {
            jsonrpc: self.jsonrpc.clone(),
            id: Some(frame_id_to_id(self.id.as_ref()?)),
            method: self.method.clone()?,
            params: self.params.clone(),
        })
    }

    /// The legacy notification shape for this frame, when representable.
    pub fn to_legacy_notification(&self) -> Option<JsonRpcNotification> {
        if self.kind != WireKind::Event {
            return None;
        }
        Some(JsonRpcNotification {
            jsonrpc: self.jsonrpc.clone(),
            method: self.method.clone()?,
            params: self.params.clone(),
        })
    }

    /// The legacy response shape for this frame, when representable.
    pub fn to_legacy_response(&self) -> Option<JsonRpcResponse> {
        if self.kind != WireKind::Reply {
            return None;
        }
        Some(JsonRpcResponse {
            jsonrpc: self.jsonrpc.clone(),
            id: frame_id_to_id(self.id.as_ref()?),
            result: self.result.clone(),
            error: self.error.clone(),
        })
    }
}

fn require_method(frame: &Frame) -> Result<(), FrameError> {
    match frame.method.as_deref() {
        Some(method) if !method.is_empty() => Ok(()),
        _ => Err(FrameError::new(
            FrameReason::MethodMissing,
            "frame requires a non-empty method",
        )),
    }
}

fn forbid(present: bool, field: &'static str, reason: FrameReason) -> Result<(), FrameError> {
    if present {
        Err(FrameError::new(
            reason,
            format!("{field} is not allowed on this frame"),
        ))
    } else {
        Ok(())
    }
}

fn is_uuid_v4_or_v7(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|uuid| matches!(uuid.get_version_num(), 4 | 7))
}

fn id_to_frame_id(id: Id) -> FrameId {
    match id {
        Id::Null => FrameId::Null,
        Id::String(value) => FrameId::String(value),
        Id::Number(value) => FrameId::Number(value),
    }
}

fn frame_id_to_id(id: &FrameId) -> Id {
    match id {
        FrameId::Null => Id::Null,
        FrameId::String(value) => Id::String(value.clone()),
        FrameId::Number(value) => Id::Number(*value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid() -> String {
        Uuid::new_v4().to_string()
    }

    #[test]
    fn call_round_trip() {
        let frame = Frame::call(uuid(), "rescue.diagnose", Some(json!({ "x": 1 })));
        frame.validate().expect("valid call");
        let wire = serde_json::to_value(&frame).expect("serialize");
        assert_eq!(wire["kind"], "call");
        let parsed = Frame::parse_value(wire, WireMode::Strict).expect("parse");
        assert!(!parsed.legacy);
        assert_eq!(parsed.frame, frame);
    }

    #[test]
    fn reply_op_has_no_result_and_requires_expiry() {
        let id = uuid();
        let op = uuid();
        let frame = Frame::reply_op(&id, &op, 1800, Some(1_700_000_000_000));
        frame.validate().expect("valid op acceptance");
        let mut broken = frame.clone();
        broken.result = Some(json!({ "unexpected": true }));
        assert_eq!(
            broken.validate().unwrap_err().reason,
            FrameReason::ResultForbidden
        );
        let mut broken = frame;
        broken.expires_in = None;
        assert_eq!(
            broken.validate().unwrap_err().reason,
            FrameReason::ExpiresRequired
        );
    }

    #[test]
    fn event_has_no_uuid() {
        let frame = Frame::event("Sync.AgentPatch", Some(json!({ "a": 1 })));
        frame.validate().expect("valid event");
        let wire = serde_json::to_value(&frame).expect("serialize");
        assert!(wire.get("id").is_none());
        assert!(wire.get("op_id").is_none());
    }

    #[test]
    fn op_lifecycle_shapes() {
        let op = uuid();
        let progress = Frame::op(&op, OpPhase::Progress, 1, "rescue.diagnose")
            .with_params(json!({ "step": 1 }));
        progress.validate().expect("valid progress");

        let ask = Frame::op(&op, OpPhase::Ask, 2, "rescue.diagnose")
            .with_params(json!({ "question": "ok?" }));
        ask.validate().expect("valid ask");

        let answer = Frame::op(&op, OpPhase::Answer, 1, "rescue.diagnose")
            .with_params(json!({ "answer": "yes" }))
            .with_ref(2);
        answer.validate().expect("valid answer");

        let done =
            Frame::op(&op, OpPhase::Done, 3, "rescue.diagnose").with_result(json!({ "ok": true }));
        done.validate().expect("valid done");
        assert!(done.is_terminal());

        let failed = Frame::op(&op, OpPhase::Error, 3, "rescue.diagnose")
            .with_error(JsonRpcError::internal_error("boom"));
        failed.validate().expect("valid error");
        assert!(failed.is_terminal());
    }

    #[test]
    fn op_answer_requires_ref() {
        let frame = Frame::op(uuid(), OpPhase::Answer, 1, "m");
        assert_eq!(
            frame.validate().unwrap_err().reason,
            FrameReason::RefRequired
        );
    }

    #[test]
    fn op_done_rejects_error_and_params() {
        let op = uuid();
        let mut done = Frame::op(&op, OpPhase::Done, 1, "m");
        done.error = Some(JsonRpcError::internal_error("boom"));
        assert_eq!(
            done.validate().unwrap_err().reason,
            FrameReason::ErrorForbidden
        );

        let mut done = Frame::op(&op, OpPhase::Done, 1, "m");
        done.params = Some(json!({}));
        assert_eq!(
            done.validate().unwrap_err().reason,
            FrameReason::ParamsForbidden
        );
    }

    #[test]
    fn strict_rejects_missing_kind_while_dual_classifies() {
        let legacy = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tool.call",
            "params": { "tool_name": "x" }
        });
        assert_eq!(
            Frame::parse_value(legacy.clone(), WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::MissingKind
        );
        let parsed = Frame::parse_value(legacy, WireMode::Dual).expect("dual parses legacy");
        assert!(parsed.legacy);
        assert_eq!(parsed.frame.kind, WireKind::Call);
        assert_eq!(parsed.frame.id, Some(FrameId::Number(42)));
    }

    #[test]
    fn legacy_round_trips_preserve_shapes() {
        let request = JsonRpcRequest::new_raw("tool.call", Some(json!({ "tool_name": "x" })));
        let frame = Frame::from_legacy_request(request.clone());
        assert_eq!(frame.to_legacy_request().expect("request shape"), request);

        let notification = JsonRpcNotification::new_raw("Base.Heartbeat", None);
        let frame = Frame::from_legacy_notification(notification.clone());
        assert_eq!(
            frame.to_legacy_notification().expect("notification shape"),
            notification
        );

        let response = JsonRpcResponse::success(Id::String("abc".into()), json!({ "ok": true }));
        let frame = Frame::from_legacy_response(response.clone());
        assert_eq!(
            frame.to_legacy_response().expect("response shape"),
            response
        );
    }

    #[test]
    fn payload_kind_is_not_the_envelope_kind() {
        let frame = Frame::call(
            uuid(),
            "device.connect",
            Some(json!({ "transport": { "kind": "tcp", "host": "h" } })),
        );
        frame
            .validate()
            .expect("nested payload kind must not matter");
        let wire = serde_json::to_value(&frame).expect("serialize");
        assert_eq!(wire["kind"], "call");
        assert_eq!(wire["params"]["transport"]["kind"], "tcp");
    }

    #[test]
    fn unknown_kind_and_phase_are_reported() {
        assert_eq!(
            Frame::parse_value(
                json!({ "jsonrpc": "2.0", "kind": "task" }),
                WireMode::Strict
            )
            .unwrap_err()
            .reason,
            FrameReason::UnknownKind
        );
        let frame = json!({
            "jsonrpc": "2.0",
            "kind": "op",
            "op_id": uuid(),
            "phase": "cancelled",
            "seq": 1,
            "method": "m"
        });
        assert_eq!(
            Frame::parse_value(frame, WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::PhaseUnknown
        );
    }

    #[test]
    fn invalid_shapes() {
        assert_eq!(
            Frame::parse_value(json!([]), WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::InvalidShape
        );
        assert_eq!(
            Frame::parse_value(
                json!({ "jsonrpc": "2.0", "kind": "call", "method": "m" }),
                WireMode::Strict
            )
            .unwrap_err()
            .reason,
            FrameReason::IdMissing
        );
        assert_eq!(
            Frame::parse_value(
                json!({ "jsonrpc": "2.0", "kind": "call", "id": 7, "method": "m" }),
                WireMode::Strict
            )
            .unwrap_err()
            .reason,
            FrameReason::IdNotUuid
        );
    }
}
