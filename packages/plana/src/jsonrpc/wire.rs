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

/// Machine-readable reason attached to a -32600 invalid-frame answer
/// (Parse keeps the spec-mandated -32700).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "wire.ts")]
pub enum FrameReason {
    Parse,
    InvalidShape,
    BatchNotSupported,
    TransportUnsupported,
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
    RefInvalid,
    RefForbidden,
    ExpiresRequired,
    ExpiresInvalid,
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

    /// The JSON-RPC error object a server answers with. Parse failures keep
    /// the spec-mandated -32700; every other invalid-frame reason is -32600.
    pub fn to_jsonrpc_error(&self) -> JsonRpcError {
        let code = match self.reason {
            FrameReason::Parse => error_codes::PARSE_ERROR,
            _ => error_codes::INVALID_REQUEST,
        };
        JsonRpcError::new(code, "invalid frame").with_data(json!({ "reason": self.reason }))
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
    /// Accept both shapes (an old peer ignores the extra kind member);
    /// callers in this mode emit legacy frames. This is what a pre-v1 server
    /// behaves like.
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
    /// True when a legacy frame carried contradictory JSON-RPC members: both
    /// result and error, a method together with result/error, a null id
    /// together with a method or a result, a null id with an error that is not
    /// a parse / invalid-request error, or a member the legacy projection
    /// would drop (op_id/phase/seq/ref/expires_*, and params on a response).
    /// Dual mode should reject or at least log those instead of silently
    /// dropping a member. Always false for kind frames.
    pub ambiguous: bool,
}

impl ParsedFrame {
    /// Validate a parsed frame: kind frames go through the per-kind rules;
    /// legacy frames are already classified and keep their old id shapes.
    pub fn validate(&self) -> Result<(), FrameError> {
        if self.legacy {
            Ok(())
        } else {
            self.frame.validate()
        }
    }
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

/// Keep an explicit JSON null distinct from an absent field: serde's Option
/// would otherwise fold both into None and a legal result: null would be
/// rejected as a missing result.
fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// One wire frame. A flat struct (rather than an enum) keeps the serde and
/// TypeScript bindings simple; Frame::validate enforces the per-kind rules.
#[derive(Debug, Clone, PartialEq, Serialize, TS, JsonSchema)]
#[ts(export, export_to = "wire.ts")]
pub struct Frame {
    pub jsonrpc: String,
    pub kind: WireKind,
    /// call/reply request correlation. UUID string for new frames; the legacy
    /// shape may carry a number or null (only for parse / invalid-request
    /// error replies).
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
    #[serde(
        default,
        deserialize_with = "deserialize_present_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub params: Option<Value>,
    #[serde(
        default,
        deserialize_with = "deserialize_present_value",
        skip_serializing_if = "Option::is_none"
    )]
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

/// The unchecked field mirror. `Frame`'s public `Deserialize` runs
/// [`Frame::parse_value`] instead, so a direct serde round trip cannot skip
/// the raw-key rules (`validate()` alone cannot see an explicit `null`).
#[derive(Deserialize)]
struct FrameRepr {
    #[serde(default = "default_jsonrpc")]
    jsonrpc: String,
    kind: WireKind,
    #[serde(default, deserialize_with = "deserialize_optional_frame_id")]
    id: Option<FrameId>,
    #[serde(default)]
    op_id: Option<String>,
    #[serde(default)]
    phase: Option<OpPhase>,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default, rename = "ref")]
    r#ref: Option<u64>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    params: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    result: Option<Value>,
    #[serde(default)]
    error: Option<crate::jsonrpc::JsonRpcError>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    expires_at: Option<i64>,
}

impl From<FrameRepr> for Frame {
    fn from(repr: FrameRepr) -> Self {
        Self {
            jsonrpc: repr.jsonrpc,
            kind: repr.kind,
            id: repr.id,
            op_id: repr.op_id,
            phase: repr.phase,
            seq: repr.seq,
            r#ref: repr.r#ref,
            method: repr.method,
            params: repr.params,
            result: repr.result,
            error: repr.error,
            expires_in: repr.expires_in,
            expires_at: repr.expires_at,
        }
    }
}

impl<'de> Deserialize<'de> for Frame {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let parsed =
            Frame::parse_value(value, WireMode::Strict).map_err(serde::de::Error::custom)?;
        if parsed.legacy || parsed.ambiguous {
            return Err(serde::de::Error::custom(
                "Frame requires a kind frame; use ParsedFrame for legacy shapes",
            ));
        }
        Ok(parsed.frame)
    }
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

    /// A successful reply to a UUID id.
    pub fn reply(id: impl Into<String>, result: Value) -> Self {
        Self::reply_with_id(FrameId::String(id.into()), result)
    }

    /// A successful reply preserving any id shape (legacy numbers / null).
    pub fn reply_with_id(id: FrameId, result: Value) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.id = Some(id);
        frame.result = Some(result);
        frame
    }

    /// An error reply to a UUID id.
    pub fn reply_error(id: impl Into<String>, error: JsonRpcError) -> Self {
        Self::reply_error_with_id(FrameId::String(id.into()), error)
    }

    /// An error reply preserving any id shape.
    pub fn reply_error_with_id(id: FrameId, error: JsonRpcError) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.id = Some(id);
        frame.error = Some(error);
        frame
    }

    /// The JSON-RPC 2.0 parse / invalid-request error reply: id null.
    pub fn reply_error_null(error: JsonRpcError) -> Self {
        Self::reply_error_with_id(FrameId::Null, error)
    }

    /// An op-accepting reply to a UUID id: the call was accepted as a long
    /// task; the terminal outcome arrives as op frames, never as a second
    /// reply.
    pub fn reply_op(
        id: impl Into<String>,
        op_id: impl Into<String>,
        expires_in: u64,
        expires_at: Option<i64>,
    ) -> Self {
        Self::reply_op_with_id(FrameId::String(id.into()), op_id, expires_in, expires_at)
    }

    /// An op-accepting reply preserving any id shape.
    pub fn reply_op_with_id(
        id: FrameId,
        op_id: impl Into<String>,
        expires_in: u64,
        expires_at: Option<i64>,
    ) -> Self {
        let mut frame = Self::empty(WireKind::Reply);
        frame.id = Some(id);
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
                    self.result.is_some(),
                    "result",
                    FrameReason::ResultForbidden,
                )?;
                forbid(self.error.is_some(), "error", FrameReason::ErrorForbidden)?;
                let expires_in = self.expires_in.ok_or_else(|| {
                    FrameError::new(
                        FrameReason::ExpiresRequired,
                        "an op-accepting reply carries expires_in",
                    )
                })?;
                if !(1..=MAX_EXPIRES_IN_SECS).contains(&expires_in) {
                    return Err(FrameError::new(
                        FrameReason::ExpiresInvalid,
                        "expires_in must be in 1..=86400 seconds",
                    ));
                }
                if let Some(expires_at) = self.expires_at {
                    if expires_at <= 0 || expires_at as u64 > MAX_JS_SAFE_INTEGER {
                        return Err(FrameError::new(
                            FrameReason::ExpiresInvalid,
                            "expires_at must be a positive safe integer",
                        ));
                    }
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
        if seq == 0 || seq > MAX_JS_SAFE_INTEGER {
            return Err(FrameError::new(
                FrameReason::SeqInvalid,
                "seq starts at 1 and stays within 2^53-1",
            ));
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
                match self.r#ref {
                    None => {
                        return Err(FrameError::new(
                            FrameReason::RefRequired,
                            "answer requires ref",
                        ));
                    }
                    Some(0) => {
                        return Err(FrameError::new(
                            FrameReason::RefInvalid,
                            "ref must name an ask seq (>= 1)",
                        ));
                    }
                    Some(value) if value > MAX_JS_SAFE_INTEGER => {
                        return Err(FrameError::new(
                            FrameReason::RefInvalid,
                            "ref must stay within 2^53-1",
                        ));
                    }
                    Some(_) => {}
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
        if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Err(FrameError::new(
                FrameReason::JsonrpcVersion,
                "kind frames require jsonrpc=\"2.0\"",
            ));
        }
        if let Some(id) = object.get("id") {
            match id {
                Value::Null | Value::String(_) => {}
                Value::Number(number) if number.as_i64().is_some() => {}
                _ => {
                    return Err(FrameError::new(
                        FrameReason::IdNotUuid,
                        "id must be a UUID string, a legacy integer id or null",
                    ));
                }
            }
        }
        if kind != "op" && object.contains_key("phase") {
            return Err(FrameError::new(
                FrameReason::PhaseForbidden,
                "phase is not allowed on this frame",
            ));
        }
        let phase = match object.get("phase") {
            None => None,
            Some(Value::String(phase))
                if matches!(
                    phase.as_str(),
                    "progress" | "input" | "ask" | "answer" | "done" | "error"
                ) =>
            {
                Some(phase.as_str())
            }
            Some(_) => {
                return Err(FrameError::new(
                    FrameReason::PhaseUnknown,
                    "phase must be a known string",
                ));
            }
        };
        forbid_present_fields(object, kind, phase)?;
        for (field, reason) in [
            ("seq", FrameReason::SeqInvalid),
            ("ref", FrameReason::RefInvalid),
        ] {
            if let Some(value) = object.get(field) {
                match value.as_u64() {
                    Some(number) if number <= MAX_JS_SAFE_INTEGER => {}
                    _ => {
                        return Err(FrameError::new(
                            reason,
                            format!("{field} must be an integer in 0..=2^53-1"),
                        ));
                    }
                }
            }
        }
        let repr: FrameRepr = serde_json::from_value(value)
            .map_err(|error| FrameError::new(FrameReason::InvalidShape, error.to_string()))?;
        let frame: Frame = repr.into();
        frame.validate()?;
        Ok(ParsedFrame {
            frame,
            legacy: false,
            ambiguous: false,
        })
    }

    /// Parse one text frame.
    pub fn parse_str(text: &str, mode: WireMode) -> Result<ParsedFrame, FrameError> {
        let value: Value = serde_json::from_str(text)
            .map_err(|error| FrameError::new(FrameReason::Parse, error.to_string()))?;
        Self::parse_value(value, mode)
    }

    fn parse_legacy(value: Value) -> Result<ParsedFrame, FrameError> {
        if value.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Err(FrameError::new(
                FrameReason::JsonrpcVersion,
                "legacy frames require jsonrpc=\"2.0\"",
            ));
        }
        let result_null = value.get("result").is_some_and(Value::is_null);
        let params_present = value.get("params").is_some();
        let params_null = value.get("params").is_some_and(Value::is_null);
        let ambiguous = {
            let has_method = value.get("method").is_some();
            let has_result = value.get("result").is_some();
            let has_error = value.get("error").is_some();
            let id_null = value.get("id").is_some_and(Value::is_null);
            let null_id_error_is_legal = value
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_i64)
                .is_some_and(|code| {
                    code == error_codes::PARSE_ERROR || code == error_codes::INVALID_REQUEST
                });
            let carries_wire_only = ["op_id", "phase", "seq", "ref", "expires_in", "expires_at"]
                .iter()
                .any(|key| value.get(*key).is_some());
            (has_method && (has_result || has_error))
                || (has_method && id_null)
                || (has_result && has_error)
                || (id_null && has_result)
                || (id_null && has_error && !null_id_error_is_legal)
                || carries_wire_only
        };
        let message: JsonRpcMessage = serde_json::from_value(value)
            .map_err(|error| FrameError::new(FrameReason::InvalidShape, error.to_string()))?;
        let mut frame = match message {
            JsonRpcMessage::Request(request) => Self::from_legacy_request(request),
            JsonRpcMessage::Notification(notification) => {
                Self::from_legacy_notification(notification)
            }
            JsonRpcMessage::Response(response) => Self::from_legacy_response(response),
        };
        if result_null {
            frame.result = Some(Value::Null);
        }
        if params_null {
            frame.params = Some(Value::Null);
        }
        // A legacy RESPONSE has no params slot at all; any spelling (null or
        // an object) would be dropped by the projection.
        let ambiguous = ambiguous || (frame.kind == WireKind::Reply && params_present);
        Ok(ParsedFrame {
            frame,
            legacy: true,
            ambiguous,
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

    /// The legacy response shape for this frame, when representable. An
    /// op-accepting reply is not representable as a plain response (it has no
    /// result/error); use [Self::to_legacy_op_accept] for the documented
    /// result:{op_id,expires_in} shape.
    pub fn to_legacy_response(&self) -> Option<JsonRpcResponse> {
        if self.kind != WireKind::Reply || self.op_id.is_some() {
            return None;
        }
        if self.result.is_none() && self.error.is_none() {
            return None;
        }
        Some(JsonRpcResponse {
            jsonrpc: self.jsonrpc.clone(),
            id: frame_id_to_id(self.id.as_ref()?),
            result: self.result.clone(),
            error: self.error.clone(),
        })
    }

    /// Whether an op-accepting reply may be shown to a legacy peer: the op
    /// handle and its validity window must be well formed, and the frame must
    /// not smuggle a result/error beside the handle. The id must be a legacy
    /// representable number or string; a null id belongs only to parse /
    /// invalid-request error replies and would not be a valid acceptance.
    fn op_acceptance_is_projectable(&self) -> bool {
        if !matches!(self.id, Some(FrameId::Number(_)) | Some(FrameId::String(_))) {
            return false;
        }
        let Some(op_id) = self.op_id.as_deref() else {
            return false;
        };
        if !is_uuid_v4_or_v7(op_id) {
            return false;
        }
        let Some(expires_in) = self.expires_in else {
            return false;
        };
        if expires_in == 0 || expires_in > MAX_EXPIRES_IN_SECS {
            return false;
        }
        if self
            .expires_at
            .is_some_and(|at| at <= 0 || at as u64 > MAX_JS_SAFE_INTEGER)
        {
            return false;
        }
        self.result.is_none() && self.error.is_none()
    }

    /// Project to a legacy response, choosing the op-acceptance form when the
    /// frame is an op acceptance. None when no legacy shape exists or the
    /// op acceptance is not one a legacy peer should act on.
    pub fn to_legacy_projection(&self) -> Option<JsonRpcResponse> {
        if self.op_id.is_some() && !self.op_acceptance_is_projectable() {
            return None;
        }
        self.to_legacy_op_accept()
            .or_else(|| self.to_legacy_response())
    }

    /// The legacy op-acceptance shape: a response whose result carries the
    /// op handle, which is what a pre-v1 client already understands.
    pub fn to_legacy_op_accept(&self) -> Option<JsonRpcResponse> {
        if self.kind != WireKind::Reply {
            return None;
        }
        let op_id = self.op_id.as_ref()?;
        let expires_in = self.expires_in?;
        let mut result = serde_json::Map::new();
        result.insert("op_id".into(), json!(op_id));
        result.insert("expires_in".into(), json!(expires_in));
        if let Some(expires_at) = self.expires_at {
            result.insert("expires_at".into(), json!(expires_at));
        }
        Some(JsonRpcResponse::success(
            frame_id_to_id(self.id.as_ref()?),
            Value::Object(result),
        ))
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

/// Reject forbidden members by raw key presence, so an explicit JSON null is
/// not silently folded into "absent" by Option before validation runs.
fn forbid_present_fields(
    object: &serde_json::Map<String, Value>,
    kind: &str,
    phase: Option<&str>,
) -> Result<(), FrameError> {
    let check = |key: &str, reason: FrameReason| -> Result<(), FrameError> {
        if object.contains_key(key) {
            Err(FrameError::new(
                reason,
                format!("{key} is not allowed on this frame"),
            ))
        } else {
            Ok(())
        }
    };
    if kind == "reply" && object.get("op_id").is_some_and(Value::is_null) {
        return Err(FrameError::new(
            FrameReason::OpIdInvalid,
            "op_id must be a UUID string",
        ));
    }
    match kind {
        "call" => {
            check("op_id", FrameReason::OpIdForbidden)?;
            check("phase", FrameReason::PhaseForbidden)?;
            check("seq", FrameReason::SeqForbidden)?;
            check("ref", FrameReason::RefForbidden)?;
            check("result", FrameReason::ResultForbidden)?;
            check("error", FrameReason::ErrorForbidden)?;
            check("expires_in", FrameReason::ExpiresForbidden)?;
            check("expires_at", FrameReason::ExpiresForbidden)?;
        }
        "event" => {
            check("id", FrameReason::IdForbidden)?;
            check("op_id", FrameReason::OpIdForbidden)?;
            check("phase", FrameReason::PhaseForbidden)?;
            check("seq", FrameReason::SeqForbidden)?;
            check("ref", FrameReason::RefForbidden)?;
            check("result", FrameReason::ResultForbidden)?;
            check("error", FrameReason::ErrorForbidden)?;
            check("expires_in", FrameReason::ExpiresForbidden)?;
            check("expires_at", FrameReason::ExpiresForbidden)?;
        }
        "reply" => {
            check("method", FrameReason::MethodForbidden)?;
            check("params", FrameReason::ParamsForbidden)?;
            check("phase", FrameReason::PhaseForbidden)?;
            check("seq", FrameReason::SeqForbidden)?;
            check("ref", FrameReason::RefForbidden)?;
            if object.contains_key("op_id") {
                check("result", FrameReason::ResultForbidden)?;
                check("error", FrameReason::ErrorForbidden)?;
            } else {
                check("expires_in", FrameReason::ExpiresForbidden)?;
                check("expires_at", FrameReason::ExpiresForbidden)?;
            }
        }
        "op" => {
            check("id", FrameReason::IdForbidden)?;
            check("expires_in", FrameReason::ExpiresForbidden)?;
            check("expires_at", FrameReason::ExpiresForbidden)?;
            match phase {
                Some("progress" | "ask" | "input") => {
                    check("result", FrameReason::ResultForbidden)?;
                    check("error", FrameReason::ErrorForbidden)?;
                    check("ref", FrameReason::RefForbidden)?;
                }
                Some("answer") => {
                    check("result", FrameReason::ResultForbidden)?;
                    check("error", FrameReason::ErrorForbidden)?;
                }
                Some("done") => {
                    check("error", FrameReason::ErrorForbidden)?;
                    check("params", FrameReason::ParamsForbidden)?;
                    check("ref", FrameReason::RefForbidden)?;
                }
                Some("error") => {
                    check("result", FrameReason::ResultForbidden)?;
                    check("params", FrameReason::ParamsForbidden)?;
                    check("ref", FrameReason::RefForbidden)?;
                }
                _ => {}
            }
        }
        _ => {}
    }
    if object.get("error").is_some_and(Value::is_null) {
        return Err(FrameError::new(
            FrameReason::InvalidShape,
            "error must be an object",
        ));
    }
    Ok(())
}

fn is_uuid_v4_or_v7(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|uuid| {
        matches!(uuid.get_version_num(), 4 | 7) && uuid.hyphenated().to_string() == value
    })
}

/// The largest integer a JavaScript consumer can round-trip through
/// JSON.parse/JSON.stringify without silent precision loss.
const MAX_JS_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The wire-level ceiling for an op validity window (24h); the registry
/// clamps to the published 10-30 minute band. The ceiling must never be
/// tighter than the registry's published maximum, or the server would reject
/// its own op-acceptance replies.
const MAX_EXPIRES_IN_SECS: u64 = 86_400;
const _: () = assert!(MAX_EXPIRES_IN_SECS >= super::deferred::MAX_CLIENT_TTL_SECS);

impl From<Id> for FrameId {
    fn from(id: Id) -> Self {
        id_to_frame_id(id)
    }
}

impl From<FrameId> for Id {
    fn from(id: FrameId) -> Self {
        frame_id_to_id(&id)
    }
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

    #[test]
    fn explicit_null_result_survives_round_trip() {
        let frame = Frame::reply(uuid(), Value::Null);
        frame.validate().expect("null result is legal");
        let wire = serde_json::to_value(&frame).expect("serialize");
        assert_eq!(wire["result"], Value::Null);
        let parsed = Frame::parse_value(wire, WireMode::Strict).expect("parse");
        assert_eq!(parsed.frame.result, Some(Value::Null));

        let error = Frame::reply_error_null(JsonRpcError::parse_error());
        error.validate().expect("null-id parse error is legal");
        let wire = serde_json::to_value(&error).expect("serialize");
        assert_eq!(wire["id"], Value::Null);
        let parsed = Frame::parse_value(wire, WireMode::Strict).expect("parse");
        assert_eq!(parsed.frame.id, Some(FrameId::Null));
    }

    #[test]
    fn explicit_null_params_survive_round_trip() {
        let frame = Frame::call(uuid(), "m", Some(Value::Null));
        let wire = serde_json::to_value(&frame).expect("serialize");
        assert_eq!(wire["params"], Value::Null);
        let parsed = Frame::parse_value(wire, WireMode::Strict).expect("parse");
        assert_eq!(parsed.frame.params, Some(Value::Null));
    }

    #[test]
    fn wire_version_and_features_are_pinned() {
        assert_eq!(WIRE_VERSION, 1);
        assert_eq!(FEATURE_KIND, "kind");
        assert_eq!(FEATURE_OP, "op");
        assert_eq!(FEATURE_EVENT_FANOUT, "event-fanout");
        assert_eq!(FEATURE_CLIENT_EVENTS, "client-events");
        assert_eq!(FEATURE_REVERSE_CALL, "reverse-call");
    }

    #[test]
    fn jsonrpc_error_mapping_keeps_parse_at_minus_32700() {
        let parse = FrameError::new(FrameReason::Parse, "bad json");
        assert_eq!(parse.to_jsonrpc_error().code, error_codes::PARSE_ERROR);
        let invalid = FrameError::new(FrameReason::MissingKind, "no kind");
        let mapped = invalid.to_jsonrpc_error();
        assert_eq!(mapped.code, error_codes::INVALID_REQUEST);
        assert_eq!(mapped.data.expect("reason data")["reason"], "missing_kind");
    }

    #[test]
    fn legacy_projection_handles_op_acceptance() {
        let id = uuid();
        let op = uuid();
        let frame = Frame::reply_op(&id, &op, 1800, Some(1_700_000_000_000));
        assert!(frame.to_legacy_response().is_none());
        let legacy = frame.to_legacy_op_accept().expect("op acceptance shape");
        assert_eq!(legacy.id, Id::String(id));
        let result = legacy.result.expect("result");
        assert_eq!(result["op_id"], op);
        assert_eq!(result["expires_in"], 1800);
        assert_eq!(result["expires_at"], 1_700_000_000_000i64);
    }

    #[test]
    fn uuid_version_predicate_is_pinned() {
        for id in [
            "00000000-0000-1000-8000-000000000000",
            "00000000-0000-5000-8000-000000000000",
        ] {
            let frame = json!({ "jsonrpc": "2.0", "kind": "call", "id": id, "method": "m" });
            assert_eq!(
                Frame::parse_value(frame, WireMode::Strict)
                    .unwrap_err()
                    .reason,
                FrameReason::IdNotUuid
            );
        }
    }

    #[test]
    fn op_error_rejects_params() {
        let mut frame =
            Frame::op(uuid(), OpPhase::Error, 1, "m").with_error(JsonRpcError::internal_error("x"));
        frame.params = Some(json!({}));
        assert_eq!(
            frame.validate().unwrap_err().reason,
            FrameReason::ParamsForbidden
        );
    }

    #[test]
    fn ambiguous_legacy_frames_are_flagged() {
        let parsed = Frame::parse_value(
            json!({ "jsonrpc": "2.0", "id": 42, "method": "m", "result": {} }),
            WireMode::Dual,
        )
        .expect("legacy parse");
        assert!(parsed.legacy);
        assert!(parsed.ambiguous);
        assert!(
            parsed.validate().is_ok(),
            "legacy frames are classified, not kind-validated"
        );
    }

    #[test]
    fn legacy_mode_accepts_kind_frames_but_marks_them_new() {
        let frame = json!({
            "jsonrpc": "2.0",
            "kind": "call",
            "id": uuid(),
            "method": "m"
        });
        let parsed = Frame::parse_value(frame, WireMode::Legacy).expect("kind frame");
        assert!(!parsed.legacy);
    }

    #[test]
    fn missing_jsonrpc_is_rejected_for_kind_frames() {
        let frame = json!({ "kind": "call", "id": uuid(), "method": "m" });
        assert_eq!(
            Frame::parse_value(frame, WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::JsonrpcVersion
        );
    }

    #[test]
    fn answer_ref_zero_is_rejected() {
        let mut frame = Frame::op(uuid(), OpPhase::Answer, 1, "m");
        frame.r#ref = Some(0);
        assert_eq!(
            frame.validate().unwrap_err().reason,
            FrameReason::RefInvalid
        );
    }

    #[test]
    fn explicit_null_forbidden_members_are_rejected() {
        let id = uuid();
        let op = uuid();
        let cases = [
            (
                "call op_id",
                json!({"jsonrpc":"2.0","kind":"call","id":id.clone(),"method":"m","op_id":null}),
                FrameReason::OpIdForbidden,
            ),
            (
                "reply method",
                json!({"jsonrpc":"2.0","kind":"reply","id":id.clone(),"method":null,"result":{}}),
                FrameReason::MethodForbidden,
            ),
            (
                "event op_id",
                json!({"jsonrpc":"2.0","kind":"event","method":"m","op_id":null}),
                FrameReason::OpIdForbidden,
            ),
            (
                "op progress error",
                json!({"jsonrpc":"2.0","kind":"op","op_id":op.clone(),"phase":"progress","seq":1,"method":"m","error":null}),
                FrameReason::ErrorForbidden,
            ),
        ];
        for (name, frame, reason) in cases {
            assert_eq!(
                Frame::parse_value(frame, WireMode::Strict)
                    .unwrap_err()
                    .reason,
                reason,
                "{name}"
            );
        }
    }

    #[test]
    fn explicit_null_error_in_reply_is_invalid_shape() {
        let frame = json!({"jsonrpc":"2.0","kind":"reply","id":uuid(),"result":{},"error":null});
        assert_eq!(
            Frame::parse_value(frame, WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::InvalidShape
        );
    }

    #[test]
    fn wrong_field_types_are_invalid_frames_not_parse_errors() {
        let frame = json!({"jsonrpc":"2.0","kind":"call","id":uuid(),"method":5});
        let error = Frame::parse_value(frame, WireMode::Strict).unwrap_err();
        assert_eq!(error.reason, FrameReason::InvalidShape);
        assert_eq!(error.to_jsonrpc_error().code, error_codes::INVALID_REQUEST);
        let syntax = Frame::parse_str("{not json", WireMode::Strict).unwrap_err();
        assert_eq!(syntax.reason, FrameReason::Parse);
        assert_eq!(syntax.to_jsonrpc_error().code, error_codes::PARSE_ERROR);
    }

    #[test]
    fn legacy_null_result_is_preserved_and_projected() {
        let parsed = Frame::parse_value(
            json!({"jsonrpc":"2.0","id":42,"result":null}),
            WireMode::Dual,
        )
        .expect("legacy reply");
        assert!(parsed.legacy);
        assert_eq!(parsed.frame.result, Some(Value::Null));
        let legacy = parsed.frame.to_legacy_response().expect("representable");
        assert_eq!(legacy.result, Some(Value::Null));
    }

    #[test]
    fn null_id_method_frame_is_ambiguous() {
        let parsed = Frame::parse_value(
            json!({"jsonrpc":"2.0","id":null,"method":"m"}),
            WireMode::Dual,
        )
        .expect("legacy frame");
        assert!(parsed.legacy);
        assert!(parsed.ambiguous);
        assert_eq!(parsed.frame.kind, WireKind::Event);
        assert!(parsed.frame.to_legacy_request().is_none());
    }

    #[test]
    fn jsonrpc_is_required_when_deserializing_frame_directly() {
        let missing = json!({"kind":"call","id":uuid(),"method":"m"});
        assert!(serde_json::from_value::<Frame>(missing).is_err());
        let present = json!({"jsonrpc":"2.0","kind":"call","id":uuid(),"method":"m"});
        assert!(serde_json::from_value::<Frame>(present).is_ok());
        assert_eq!(WIRE_VERSION, crate::HANDSHAKE_VERSION);
    }

    #[test]
    fn non_canonical_uuid_spellings_are_rejected() {
        for id in [
            "0193f0c211117abc8def0123456789ab",
            "0193F0C2-1111-7ABC-8DEF-0123456789AB",
            "urn:uuid:0193f0c2-1111-7abc-8def-0123456789ab",
        ] {
            let frame = json!({"jsonrpc":"2.0","kind":"call","id":id,"method":"m"});
            assert_eq!(
                Frame::parse_value(frame, WireMode::Strict)
                    .unwrap_err()
                    .reason,
                FrameReason::IdNotUuid,
                "{id}"
            );
        }
    }

    #[test]
    fn expiry_and_sequence_bounds() {
        let id = uuid();
        let op = uuid();
        for expires_in in [0, 86_401] {
            let frame =
                json!({"jsonrpc":"2.0","kind":"reply","id":id,"op_id":op,"expires_in":expires_in});
            assert_eq!(
                Frame::parse_value(frame, WireMode::Strict)
                    .unwrap_err()
                    .reason,
                FrameReason::ExpiresInvalid
            );
        }
        let huge = 9_007_199_254_740_992u64;
        let frame = json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"progress","seq":huge,"method":"m"});
        assert_eq!(
            Frame::parse_value(frame, WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::SeqInvalid
        );
    }

    #[test]
    fn wire_error_message_does_not_leak_internal_types() {
        let error = FrameError::new(
            FrameReason::InvalidShape,
            "invalid type: integer -1, expected u64",
        );
        let mapped = error.to_jsonrpc_error();
        assert_eq!(mapped.message, "invalid frame");
        assert!(!mapped.message.contains("u64"));
    }

    #[test]
    fn ambiguous_legacy_shapes_are_flagged() {
        for (name, frame) in [
            (
                "result+error",
                json!({"jsonrpc":"2.0","id":42,"result":{},"error":{"code":-32603,"message":"x"}}),
            ),
            (
                "null id + result",
                json!({"jsonrpc":"2.0","id":null,"result":{}}),
            ),
            (
                "null id + non-parse error",
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32052,"message":"x"}}),
            ),
            (
                "method + error",
                json!({"jsonrpc":"2.0","id":42,"method":"m","error":{"code":-32603,"message":"x"}}),
            ),
        ] {
            let parsed = Frame::parse_value(frame, WireMode::Dual).expect(name);
            assert!(parsed.legacy, "{name}");
            assert!(parsed.ambiguous, "{name}");
        }
        let legal = Frame::parse_value(
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse"}}),
            WireMode::Dual,
        )
        .expect("legal parse error");
        assert!(!legal.ambiguous);
    }

    #[test]
    fn forbidden_null_seq_reports_seq_forbidden() {
        let frame = json!({"jsonrpc":"2.0","kind":"call","id":uuid(),"seq":null,"method":"m"});
        assert_eq!(
            Frame::parse_value(frame, WireMode::Strict)
                .unwrap_err()
                .reason,
            FrameReason::SeqForbidden
        );
    }

    #[test]
    fn null_id_invalid_request_reply_is_legal_in_kind_and_legacy() {
        let kind = json!({
            "jsonrpc":"2.0","kind":"reply","id":null,
            "error":{"code":-32600,"message":"invalid request"}
        });
        let parsed = Frame::parse_value(kind, WireMode::Strict).expect("legal reply");
        assert_eq!(parsed.frame.id, Some(FrameId::Null));
        assert!(parsed.validate().is_ok());

        let legacy = json!({
            "jsonrpc":"2.0","id":null,
            "error":{"code":-32600,"message":"invalid request"}
        });
        let parsed = Frame::parse_value(legacy, WireMode::Dual).expect("legal legacy reply");
        assert!(parsed.legacy);
        assert!(!parsed.ambiguous);
    }

    #[test]
    fn every_forbidden_member_rejects_an_explicit_null() {
        let id = uuid();
        let op = uuid();
        let base = |value: Value, key: &str| -> Value {
            let mut object = value.as_object().cloned().expect("object");
            object.insert(key.to_string(), Value::Null);
            Value::Object(object)
        };
        let call = json!({"jsonrpc":"2.0","kind":"call","id":id,"method":"m"});
        let event = json!({"jsonrpc":"2.0","kind":"event","method":"m"});
        let reply = json!({"jsonrpc":"2.0","kind":"reply","id":id,"result":{}});
        let reply_op = json!({"jsonrpc":"2.0","kind":"reply","id":id,"op_id":op,"expires_in":1800});
        let progress =
            json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"progress","seq":1,"method":"m"});
        let input =
            json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"input","seq":1,"method":"m"});
        let ask =
            json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"ask","seq":1,"method":"m"});
        let answer = json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"answer","seq":1,"ref":1,"method":"m"});
        let done =
            json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"done","seq":2,"method":"m"});
        let failed = json!({"jsonrpc":"2.0","kind":"op","op_id":op,"phase":"error","seq":2,"method":"m","error":{"code":-32603,"message":"x"}});
        let cases = [
            (
                "call op_id",
                base(call.clone(), "op_id"),
                FrameReason::OpIdForbidden,
            ),
            (
                "call phase",
                base(call.clone(), "phase"),
                FrameReason::PhaseForbidden,
            ),
            (
                "call seq",
                base(call.clone(), "seq"),
                FrameReason::SeqForbidden,
            ),
            (
                "call ref",
                base(call.clone(), "ref"),
                FrameReason::RefForbidden,
            ),
            (
                "call result",
                base(call.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "call error",
                base(call.clone(), "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "call expires_in",
                base(call.clone(), "expires_in"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "call expires_at",
                base(call, "expires_at"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "event id",
                base(event.clone(), "id"),
                FrameReason::IdForbidden,
            ),
            (
                "event op_id",
                base(event.clone(), "op_id"),
                FrameReason::OpIdForbidden,
            ),
            (
                "event phase",
                base(event.clone(), "phase"),
                FrameReason::PhaseForbidden,
            ),
            (
                "event seq",
                base(event.clone(), "seq"),
                FrameReason::SeqForbidden,
            ),
            (
                "event ref",
                base(event.clone(), "ref"),
                FrameReason::RefForbidden,
            ),
            (
                "event result",
                base(event.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "event error",
                base(event.clone(), "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "event expires_in",
                base(event.clone(), "expires_in"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "event expires_at",
                base(event, "expires_at"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "reply method",
                base(reply.clone(), "method"),
                FrameReason::MethodForbidden,
            ),
            (
                "reply params",
                base(reply.clone(), "params"),
                FrameReason::ParamsForbidden,
            ),
            (
                "reply phase",
                base(reply.clone(), "phase"),
                FrameReason::PhaseForbidden,
            ),
            (
                "reply seq",
                base(reply.clone(), "seq"),
                FrameReason::SeqForbidden,
            ),
            (
                "reply ref",
                base(reply.clone(), "ref"),
                FrameReason::RefForbidden,
            ),
            (
                "reply expires_in",
                base(reply.clone(), "expires_in"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "reply expires_at",
                base(reply, "expires_at"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "reply_op result",
                base(reply_op.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "reply_op error",
                base(reply_op, "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "op id",
                base(progress.clone(), "id"),
                FrameReason::IdForbidden,
            ),
            (
                "op expires_in",
                base(progress.clone(), "expires_in"),
                FrameReason::ExpiresForbidden,
            ),
            (
                "op expires_at",
                base(progress.clone(), "expires_at"),
                FrameReason::ExpiresForbidden,
            ),
            // progress, input and ask share the no-result/no-error/no-ref arm.
            // error/ref are pinned on the raw-key layer; result is also caught
            // by validate_op, so its row holds under either layer.
            (
                "op progress result",
                base(progress.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "op progress error",
                base(progress.clone(), "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "op progress ref",
                base(progress.clone(), "ref"),
                FrameReason::RefForbidden,
            ),
            (
                "op input result",
                base(input.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "op input error",
                base(input.clone(), "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "op input ref",
                base(input.clone(), "ref"),
                FrameReason::RefForbidden,
            ),
            (
                "op ask result",
                base(ask.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "op ask error",
                base(ask.clone(), "error"),
                FrameReason::ErrorForbidden,
            ),
            ("op ask ref", base(ask, "ref"), FrameReason::RefForbidden),
            (
                "op answer result",
                base(answer.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "op answer error",
                base(answer, "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "op done error",
                base(done.clone(), "error"),
                FrameReason::ErrorForbidden,
            ),
            (
                "op done params",
                base(done.clone(), "params"),
                FrameReason::ParamsForbidden,
            ),
            ("op done ref", base(done, "ref"), FrameReason::RefForbidden),
            (
                "op error result",
                base(failed.clone(), "result"),
                FrameReason::ResultForbidden,
            ),
            (
                "op error params",
                base(failed.clone(), "params"),
                FrameReason::ParamsForbidden,
            ),
            (
                "op error ref",
                base(failed, "ref"),
                FrameReason::RefForbidden,
            ),
        ];
        for (name, frame, reason) in cases {
            let error = Frame::parse_value(frame, WireMode::Strict).expect_err(name);
            assert_eq!(error.reason, reason, "{name}");
        }
    }

    #[test]
    fn legacy_params_null_is_preserved() {
        let parsed = Frame::parse_value(
            json!({"jsonrpc":"2.0","id":42,"method":"m","params":null}),
            WireMode::Dual,
        )
        .expect("legacy request");
        assert!(parsed.legacy);
        assert_eq!(parsed.frame.params, Some(Value::Null));
    }

    #[test]
    fn legacy_projection_rejects_incomplete_replies() {
        let id = Uuid::new_v4().to_string();
        // op acceptance is caught by the op_id guard …
        let op = Frame::reply_op(&id, Uuid::new_v4().to_string(), 60, None);
        assert!(op.to_legacy_response().is_none());
        // The op_id guard must stand on its own: give the frame a result so
        // the double-absent guard cannot hide a removed op_id check.
        let mut op_with_result = op.clone();
        op_with_result.result = Some(json!({"unexpected": true}));
        assert!(op_with_result.to_legacy_response().is_none());
        // … and a reply with neither result nor error by the double-absent guard.
        let mut empty = Frame::empty(WireKind::Reply);
        empty.id = Some(FrameId::String(id));
        assert!(empty.to_legacy_response().is_none());
    }

    #[test]
    fn ref_and_expires_at_bounds_are_pinned() {
        let op = Uuid::new_v4().to_string();
        let huge = 9_007_199_254_740_992u64;
        let frame = Frame::op(op.clone(), OpPhase::Answer, 1, "m").with_ref(huge);
        assert_eq!(
            frame.validate().unwrap_err().reason,
            FrameReason::RefInvalid
        );
        for expires_at in [0i64, -1, 9_007_199_254_740_992] {
            let frame =
                Frame::reply_op(Uuid::new_v4().to_string(), op.clone(), 60, Some(expires_at));
            assert_eq!(
                frame.validate().unwrap_err().reason,
                FrameReason::ExpiresInvalid
            );
        }
    }

    #[test]
    fn op_acceptance_validate_rejects_error_with_error_forbidden() {
        let mut frame = Frame::reply_op(
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
            60,
            None,
        );
        frame.error = Some(JsonRpcError::internal_error("x"));
        assert_eq!(
            frame.validate().unwrap_err().reason,
            FrameReason::ErrorForbidden
        );
    }

    #[test]
    fn every_legacy_wire_only_member_is_ambiguous() {
        for (key, value) in [
            ("op_id", Value::Null),
            ("phase", Value::Null),
            ("seq", Value::Null),
            ("ref", Value::Null),
            ("expires_in", Value::Null),
            ("expires_at", Value::Null),
        ] {
            let mut frame = json!({"jsonrpc":"2.0","id":42,"method":"m"});
            frame
                .as_object_mut()
                .expect("object")
                .insert(key.to_string(), value);
            let parsed = Frame::parse_value(frame, WireMode::Dual)
                .unwrap_or_else(|error| panic!("{key}: {error}"));
            assert!(parsed.legacy, "{key}");
            assert!(parsed.ambiguous, "{key}");
        }
    }

    #[test]
    fn direct_deserialize_enforces_the_raw_null_rules() {
        // The predecessor `Deserialize` folded explicit nulls into None and
        // then validated the folded frame, accepting forbidden-null cells.
        for frame in [
            json!({"jsonrpc":"2.0","kind":"call","id":uuid(),"seq":null,"method":"m"}),
            json!({"jsonrpc":"2.0","kind":"call","id":uuid(),"ref":null,"method":"m"}),
            json!({"jsonrpc":"2.0","kind":"reply","id":uuid(),"result":{},"params":null}),
            json!({"jsonrpc":"2.0","kind":"event","method":"m","expires_in":null}),
        ] {
            assert!(
                serde_json::from_value::<Frame>(frame.clone()).is_err(),
                "{frame}: serde Deserialize must not accept an explicit null"
            );
            assert!(Frame::parse_value(frame, WireMode::Strict).is_err());
        }
    }

    #[test]
    fn invalid_op_acceptance_does_not_project() {
        let id = Uuid::new_v4().to_string();
        let op = Uuid::new_v4().to_string();
        let mut with_result = Frame::reply_op(&id, op.clone(), 1800, None);
        with_result.result = Some(json!({}));
        assert!(with_result.to_legacy_projection().is_none());
        let mut with_error = Frame::reply_op(&id, op.clone(), 1800, None);
        with_error.error = Some(JsonRpcError::internal_error("x"));
        assert!(with_error.to_legacy_projection().is_none());
        assert!(Frame::reply_op(&id, op.clone(), 0, None)
            .to_legacy_projection()
            .is_none());
        for expires_at in [0, 9_007_199_254_740_992] {
            assert!(
                Frame::reply_op(&id, op.clone(), 1800, Some(expires_at))
                    .to_legacy_projection()
                    .is_none(),
                "expires_at {expires_at}"
            );
        }
        assert!(Frame::reply_op(&id, op.clone(), 86_401, None)
            .to_legacy_projection()
            .is_none());
        let mut bad_handle = Frame::reply_op(&id, op.clone(), 1800, None);
        bad_handle.id = Some(FrameId::Null);
        assert!(bad_handle.to_legacy_projection().is_none());
        let mut bad_handle = Frame::reply_op(&id, op.clone(), 1800, None);
        bad_handle.op_id = Some("not-a-uuid".into());
        assert!(bad_handle.to_legacy_projection().is_none());
    }

    #[test]
    fn legacy_id_shapes_still_project_a_valid_op_acceptance() {
        let op = Uuid::new_v4().to_string();
        // The projection guard judges the op acceptance, never a UUID id
        // shape: a legacy peer may carry a numeric or string id. A null id is
        // reserved for error replies and must not project an acceptance.
        let numeric = Frame::reply_op_with_id(FrameId::Number(42), &op, 1800, None);
        let projected = numeric.to_legacy_projection().expect("numeric id projects");
        assert_eq!(projected.id, Id::Number(42));
        assert_eq!(projected.result.expect("result")["op_id"], json!(op));
        let text = Frame::reply_op_with_id(
            FrameId::String("legacy-correlation".into()),
            &op,
            1800,
            None,
        );
        assert_eq!(
            text.to_legacy_projection().expect("string id projects").id,
            Id::String("legacy-correlation".into())
        );
    }

    #[test]
    fn input_and_ask_forbid_result_error_and_ref() {
        let op = Uuid::new_v4().to_string();
        for phase in [OpPhase::Input, OpPhase::Ask] {
            let mut with_result = Frame::op(op.clone(), phase, 1, "m");
            with_result.result = Some(json!({}));
            assert_eq!(
                with_result.validate().unwrap_err().reason,
                FrameReason::ResultForbidden,
                "{phase:?} result"
            );

            let mut with_error = Frame::op(op.clone(), phase, 1, "m");
            with_error.error = Some(JsonRpcError::internal_error("x"));
            assert_eq!(
                with_error.validate().unwrap_err().reason,
                FrameReason::ErrorForbidden,
                "{phase:?} error"
            );

            let mut with_ref = Frame::op(op.clone(), phase, 1, "m");
            with_ref.r#ref = Some(1);
            assert_eq!(
                with_ref.validate().unwrap_err().reason,
                FrameReason::RefForbidden,
                "{phase:?} ref"
            );
        }
    }

    #[test]
    fn bounds_accept_the_valid_edges() {
        let op = Uuid::new_v4().to_string();
        let frame = Frame::op(op.clone(), OpPhase::Answer, 1, "m").with_ref(9_007_199_254_740_991);
        frame.validate().expect("max safe ref is valid");
        let frame = Frame::reply_op(Uuid::new_v4().to_string(), op, 86_400, Some(1));
        frame
            .validate()
            .expect("max expires_in and positive expires_at are valid");
    }

    #[test]
    fn frame_id_conversions_and_projection() {
        let id = Uuid::new_v4();
        let frame = Frame::reply(id.to_string(), json!({"ok": true}));
        let legacy = frame.to_legacy_projection().expect("reply projection");
        assert_eq!(legacy.id, Id::String(id.to_string()));
        let op_frame = Frame::reply_op(id.to_string(), Uuid::new_v4().to_string(), 60, None);
        let projected = op_frame.to_legacy_projection().expect("op projection");
        assert!(projected.result.expect("result")["op_id"].is_string());
        let as_id: Id = FrameId::Number(7).into();
        assert_eq!(as_id, Id::Number(7));
        let as_frame_id: FrameId = Id::String("x".into()).into();
        assert_eq!(as_frame_id, FrameId::String("x".into()));
    }
}
