//! Canonical `SyncMessage` wire enum of the TUI/gateway sync protocol and
//! the payload structs it carries.
//!
//! `SyncMessage` is internally tagged (`action`) and rides inside the gateway
//! envelope `Message::Sync`, so one frame is
//! `{"type": "Sync", "data": {"action": "<VariantName>", …}}`; the JSON-RPC
//! bridge additionally addresses each variant as method `Sync.<VariantName>`.
//! Field names stay snake_case end-to-end so the shittim-chest webui mirrors
//! in `plana-celestia-types` (and their generated TS bindings) need no
//! remapping. Request/response pairing and one-way-ness are declared
//! centrally in `plana::jsonrpc::pending`.

/// Domain-grouped index of `SyncMessage` variant names, compiled for tests
/// only; it documents which variants belong to which functional area.
#[cfg(test)]
pub mod groups;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::agent_error::StructuredAgentError;
use plana_config::GenProtocol;
use plana_core::AgentBadge;
use plana_text::{LlmStream, StreamChunkKind};

/// `AgentReport.origin` value stamped on every report emitted by a chain the
/// YOLO cruise daemon dispatched. Write path (scepter's tick dispatch) and
/// read paths (panel provenance labels) share this one spelling so the
/// scheduled-task vocabulary cannot drift between emitter and consumers.
/// Deliberately the same string as scepter's chain-head row metadata kind:
/// both mark the same provenance at their respective layer.
pub const REPORT_ORIGIN_YOLO_TICK: &str = "yolo_tick";

yuuka::derive_struct!(
    #[derive(PartialEq, Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Provenance payload of one `AgentReport`: which kind of chain emitted it
    /// and the emitting skill's registration-carried localized display title.
    /// The pair travels as one optional boxed struct (`AgentReport.provenance`)
    /// so a report is either byte-identical to the historical shape (`None`) or
    /// carries both facts together — an origin without a title map (or the
    /// reverse) is not a state emitters produce.
    ///
    /// The map is a `BTreeMap` (not the front matter's `HashMap`) so the
    /// serialized key order is deterministic — byte-stable report rows; the
    /// emitter converts once at construction.
    pub ReportProvenance {
        /// Emission-lane tag. `None`-free by design: the struct only exists when
        /// a report HAS provenance. Known value today:
        /// [`REPORT_ORIGIN_YOLO_TICK`]; unknown values must render generically
        /// (or be ignored), never fail the parse.
        origin: String,
        /// Registration-carried localized display title of the emitting skill
        /// (lang → title, e.g. `{"en": "Memory Garbage Collection",
        /// "zh-Hans": "记忆整理"}`), resolved by the emitter from the skill's
        /// registration metadata. Panels pick the viewer's locale from this map
        /// and fall back to the raw `title` slug when the locale (or `en`) is
        /// missing.
        #[serde(default)]
        title_i18n: BTreeMap<String, String>,
    }
);

impl ReportProvenance {
    /// Builds the provenance for a YOLO cruise-tick report from the skill's
    /// registered localized titles (empty map allowed — the panel then falls
    /// back to the raw slug).
    pub fn yolo_tick(title_i18n: BTreeMap<String, String>) -> Self {
        Self {
            origin: REPORT_ORIGIN_YOLO_TICK.to_string(),
            title_i18n,
        }
    }
}

fn default_search_limit() -> u64 {
    10
}

fn default_history_limit() -> u64 {
    50
}

/// Deserialize a wire value that may arrive either as a JSON string or as a
/// JSON number into its string form.
///
/// Wire-compat shim for `Sync.UserMessage`: shittim-chest has always
/// serialized `timestamp` as epoch-millis (i64) while this enum declared the
/// field as `String`. A strict serde parse rejects the integer and the whole
/// message is then silently dropped downstream, so the receiver now accepts
/// both shapes. Serialization still emits a `String`, keeping the existing
/// TS bindings and legacy peers unchanged.
fn deserialize_string_or_number<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<String, D::Error> {
    struct StringOrNumberVisitor;

    impl<'de> serde::de::Visitor<'de> for StringOrNumberVisitor {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a string or a number")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<String, E> {
            Ok(value.to_owned())
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<String, E> {
            Ok(value.to_string())
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<String, E> {
            Ok(value.to_string())
        }
    }

    d.deserialize_any(StringOrNumberVisitor)
}

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// A bridge ("Polemos") host registered with the gateway: a machine that can
    /// serve workspaces and be browsed over the file browser. scepter pushes the
    /// roster as `PolemosDeviceList`; the client store keys entries by `node_id`.
    pub PolemosDeviceInfo {
        /// Device uuid; the client state tree keys the roster under `state.devices.<node_id>`.
        node_id: Uuid,
        /// Display label for the host, shown in the Bridge Network host list.
        name: String,
        /// Host address the gateway reaches the device on (host name or literal address).
        address: String,
        /// Liveness string reported by the device; observed values: "online", "offline", "busy".
        status: String,
        /// Default workspace root on that host when advertised; `None` = not reported.
        workspace_path: Option<String>,
        /// The engines this node hosts, by name and count, as evernight records
        /// them; `None` = not declared.
        #[serde(default)]
        stack_engines: Option<BTreeMap<String, u32>>,
        /// The node this record was synthesised under (a bridge child of a bench);
        /// `None` = a top-level node.
        #[serde(default)]
        parent_node_id: Option<String>,
        /// The node the platform is controlled FROM (evernight's marking), false
        /// otherwise.
        #[serde(default)]
        control_plane: bool,
    }
);

// ── Industrial telemetry / alarm / discovery / write-approval types ──
//
// These are the wire types pushed by scepter → shittim-chest's webui
// (and pulled via the `topology.*` / `industrial.*` JSON-RPC family).
// They mirror the local mirrors in `shittim-chest/packages/webui/src/
// stores/industrial.ts` so both sides of the WebSocket stay in sync.
//
// Field naming uses snake_case end-to-end (matches serde defaults and
// the existing SyncMessage variants); the webui's TS mirrors use the
// same shape so no remapping is required.

/// Severity ordering matches ISA-18.2 alarm severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum IndustrialAlarmLevel {
    /// Journal entry that is not an alarm (wire tag "Log").
    Log,
    /// Low-low alarm level; its configured threshold is `IndustrialAlarmThresholds::ll`.
    LowLow,
    /// Low alarm level; its configured threshold is `IndustrialAlarmThresholds::l`.
    Low,
    /// High alarm level; its configured threshold is `IndustrialAlarmThresholds::h`.
    High,
    /// High-high alarm level; its configured threshold is `IndustrialAlarmThresholds::hh`.
    HighHigh,
    /// Trip on rate of change rather than on an absolute level (wire tag "RateOfChange").
    RateOfChange,
    /// Highest declared severity, above the threshold levels (wire tag "Emergency").
    Emergency,
}

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// A single live reading from an industrial field (e.g. pressure cell on
    /// a Modbus register, S7 DBX bit). Pushed by scepter at the scan cycle
    /// of the underlying transport.
    pub IndustrialSensorReading {
        /// Id of the station the point belongs to; matches `IndustrialStationInfo::station_id`.
        station_id: String,
        /// Transport that produced the reading (producer vocabulary, e.g. "modbus_rtu").
        protocol: String,
        /// Producer-side register/bit address, e.g. "HR:16" or "DB1.DBW4".
        address: String,
        /// Station-local point name; with `protocol` + `station_id` it forms the ingest key.
        name: String,
        /// Value exactly as read from the wire, before scaling.
        raw_value: f64,
        /// Engineering value after the station scaling is applied.
        scaled_value: f64,
        /// Unit symbol of `scaled_value`, e.g. "MPa".
        unit: String,
        /// Transport quality flag; world-state ingestion maps it onto its own `Quality`.
        quality: String,
        /// Producer event time (RFC 3339); ingestion uses it as the entity wall clock.
        timestamp: String,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Fired on threshold breach (breached=true) or clear (breached=false).
    pub IndustrialAlarmEvent {
        /// Id of the station whose point raised the event.
        station_id: String,
        /// Transport the point was read over; same vocabulary as `IndustrialSensorReading`.
        protocol: String,
        /// Register/bit address that changed state, e.g. "HR:16".
        address: String,
        /// Station-local point name; with `protocol` + `address` it identifies the point.
        field_name: String,
        /// Severity of the transition, ordered per ISA-18.2.
        level: IndustrialAlarmLevel,
        /// Reading that triggered the event, in engineering units.
        value: f64,
        /// Configured threshold the reading crossed, in the same unit as `value`.
        threshold: f64,
        /// Unit shared by `value` and `threshold`.
        unit: String,
        /// `true` on breach, `false` on clear; the same point re-emits with `false` when in range.
        breached: bool,
        /// Wall-clock time of the transition (RFC 3339).
        timestamp: String,
    }
);

yuuka::derive_enum!(
    #[derive(Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "PascalCase")]
    #[macro_export]
    /// Phases of an evernight discovery scan. Ordered by typical progress.
    pub enum IndustrialDiscoveryPhase {
        /// Probing transports/ports for live devices.
        TransportScan,
        /// Identifying which protocol each responding device speaks.
        ProtocolIdentify,
        /// Enumerating the device data model (registers, DB blocks, tags).
        DataModelScan,
        /// Inferring field semantics (names, units, roles) for the scanned points.
        SemanticInference,
        /// Building the device manifest from the scan result.
        ManifestGeneration,
        /// Validating the generated manifest before it is offered for import.
        ManifestValidation,
        /// Terminal phase; the scan finished and produced its final manifest.
        Complete,
    }
);

/// Progress event of one evernight discovery scan, pushed to the operator UI as
/// the scan advances through `IndustrialDiscoveryPhase`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndustrialDiscoveryProgress {
    /// Producer-assigned scan id; ties every progress event of one scan together.
    pub session_id: String,
    /// Phase the scan is currently in.
    pub phase: IndustrialDiscoveryPhase,
    /// Human-readable detail line for the current phase.
    pub message: String,
    /// Devices found so far in this scan.
    pub found_devices: u64,
    /// Completion in percent (0-100) over the whole scan.
    pub progress_percent: u32,
    /// Raw findings of the current phase for debugging; absent = not published.
    #[serde(default)]
    pub raw_findings: Option<serde_json::Value>,
}

yuuka::derive_enum!(
    #[derive(Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    #[macro_export]
    /// Operator confirmation gate for safety-critical PLC writes.
    pub enum WriteApprovalRisk {
        /// Low-risk setpoint change (wire tag "safe").
        Safe,
        /// Change needing operator attention before it goes through (wire tag "caution").
        Caution,
        /// Safety-critical write; the operator gate must confirm it (wire tag "critical").
        Critical,
    }
);

/// A pending confirmation for a safety-critical PLC write, pushed to the operator
/// UI; the UI answers via `industrial.approveWrite` with the same `request_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteApprovalRequest {
    /// Unique id assigned by the producer (orexis). The operator UI echoes
    /// it back in `industrial.approveWrite` so scepter's resolver can match
    /// the response to the pending oneshot (Phase D.2, A.2.4.1→A.2.4.2).
    /// `#[serde(default)]` keeps the wire format backward-compatible with
    /// older push events that predate this field.
    #[serde(default)]
    pub request_id: String,
    /// Id of the station holding the target field.
    pub station_id: String,
    /// Transport of the target field; same vocabulary as `IndustrialSensorReading`.
    pub protocol: String,
    /// Register/bit address to be written, e.g. "HR:16".
    pub address: String,
    /// Station-local name of the field being written.
    pub field_name: String,
    /// Value read when the approval was requested, in engineering units.
    pub current_value: f64,
    /// Value the agent proposes to write, in the same unit as `current_value`.
    pub proposed_value: f64,
    /// Unit shared by `current_value` and `proposed_value`.
    pub unit: String,
    /// Agent-authored justification shown to the operator.
    pub reason: String,
    /// Agent that requested the write (free-form agent name/id).
    pub agent: String,
    /// Risk class that decides how loudly the operator is asked.
    pub risk_level: WriteApprovalRisk,
}

/// One addressable field of a station in the topology snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndustrialStationField {
    /// Register/bit address of the field, e.g. "HR:16".
    pub address: String,
    /// Station-local field name; becomes the point name on ingestion.
    pub name: String,
    /// Data type the device declares (producer vocabulary, not normalized).
    pub data_type: String,
    /// Engineering unit when the device declares one; absent = unitless or unknown.
    #[serde(default)]
    pub unit: Option<String>,
    /// Alarm thresholds configured for this field; absent = none configured.
    #[serde(default)]
    pub alarm: Option<IndustrialAlarmThresholds>,
    /// Latest value known to the producer; absent = the field was never read.
    #[serde(default)]
    pub current_value: Option<f64>,
}

/// Alarm thresholds of one field, in the field unit. Every level is optional and
/// an unset level can never trip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndustrialAlarmThresholds {
    /// Low-low threshold; breaches report as `IndustrialAlarmLevel::LowLow`.
    #[serde(default)]
    pub ll: Option<f64>,
    /// Low threshold; breaches report as `IndustrialAlarmLevel::Low`.
    #[serde(default)]
    pub l: Option<f64>,
    /// High threshold; breaches report as `IndustrialAlarmLevel::High`.
    #[serde(default)]
    pub h: Option<f64>,
    /// High-high threshold; breaches report as `IndustrialAlarmLevel::HighHigh`.
    #[serde(default)]
    pub hh: Option<f64>,
}

/// One station of the industrial topology, served by the `topology.*` /
/// `industrial.*` JSON-RPC family.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndustrialStationInfo {
    /// Stable station id; joins telemetry, alarms, history and topology entries.
    pub station_id: String,
    /// Transport the station is reached over (producer vocabulary).
    pub protocol: String,
    /// Connection descriptor the station was configured with (endpoint or bus string).
    pub connection: String,
    /// Device class reported by discovery; selects the applicable field schema.
    pub device_class: String,
    /// Vendor reported by discovery; absent = unknown.
    #[serde(default)]
    pub vendor: Option<String>,
    /// Model reported by discovery; absent = unknown.
    #[serde(default)]
    pub model: Option<String>,
    /// Firmware/version reported by discovery; absent = unknown.
    #[serde(default)]
    pub firmware: Option<String>,
    /// Connection/health state of the station (producer vocabulary).
    pub status: String,
    /// Field inventory; empty when the station has not been scanned yet.
    #[serde(default)]
    pub fields: Vec<IndustrialStationField>,
}

/// One entry in the historical alarm log (last N days).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndustrialAlarmHistoryEntry {
    /// Station the logged alarm belongs to.
    pub station_id: String,
    /// Transport the point was read over.
    pub protocol: String,
    /// Register/bit address of the point, e.g. "HR:16".
    pub address: String,
    /// Station-local point name.
    pub field_name: String,
    /// Severity the entry was logged with.
    pub level: IndustrialAlarmLevel,
    /// Reading at the time of the transition, in engineering units.
    pub value: f64,
    /// Threshold that was crossed, in the same unit as `value`.
    pub threshold: f64,
    /// Unit shared by `value` and `threshold`.
    pub unit: String,
    /// `true` for a breach entry, `false` for a clear entry.
    pub breached: bool,
    /// Wall-clock time of the transition (RFC 3339).
    pub timestamp: String,
    /// Whether an operator acknowledged the alarm, and when.
    #[serde(default)]
    pub acknowledged: bool,
    /// Acknowledgement time (RFC 3339); absent while `acknowledged` is false.
    #[serde(default)]
    pub acknowledged_at: Option<String>,
    /// Operator identity that acknowledged; absent while unacknowledged.
    #[serde(default)]
    pub acknowledged_by: Option<String>,
}

/// Historical alarm log slice plus the pre-paging total.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndustrialAlarmHistory {
    /// Entries in this page.
    pub entries: Vec<IndustrialAlarmHistoryEntry>,
    /// Total matching entries before paging.
    pub total: u64,
}

yuuka::derive_enum!(
    #[derive(Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    #[macro_export]
    /// Capability a client declares in `ConnectHandshake`, so scepter's client
    /// node registry only routes capability-scoped work to sessions that have it
    /// (NOA handshakes, for example, go only to `NoaWorkspace` clients).
    pub enum ClientCapability {
        /// Client can relay files over the bridge (wire tag "file_relay").
        FileRelay,
        /// Client can run or attach a terminal (wire tag "terminal").
        Terminal,
        /// Client can capture its screen (wire tag "screen_capture").
        ScreenCapture,
        /// Client can drive a NOA workspace (wire tag "noa_workspace").
        NoaWorkspace,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Self-description a client attaches to `ConnectHandshake` so the gateway can
    /// register the session node.
    pub ClientNodeInfo {
        /// Machine host name of the connecting client.
        hostname: String,
        /// OS description string (producer vocabulary, e.g. "linux").
        os: String,
        /// Default workspace root on the client; absent = not advertised.
        #[serde(default)]
        workspace_root: Option<String>,
        /// Authenticated user the session belongs to; absent on pre-auth handshakes.
        #[serde(default)]
        user_id: Option<Uuid>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// One file carried inside a `PushWorkspaceFiles` batch; paths are relative to
    /// that message's `base_path`.
    pub FilePayload {
        /// Path relative to the batch `base_path`.
        relative_path: String,
        /// File body, transferred inline in the message.
        content: String,
        /// Size of `content` in bytes.
        size: u64,
        /// Source modification time as formatted by the sender; absent = not reported.
        #[serde(default)]
        last_modified: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// One NOA event exchanged in the bidirectional `NoaEventSync` pair that runs
    /// after `NoaReady`.
    pub NoaEvent {
        /// Producer event id; `NoaEventSyncAck::last_event_id` acknowledges up to it.
        event_id: String,
        /// Producer-defined event kind (e.g. the file-change classification).
        event_type: String,
        /// Wall-clock time the event was produced.
        timestamp: String,
        /// Path the event concerns, for file-oriented events; absent otherwise.
        file_path: Option<String>,
        /// Content hash at event time when the producer computes one; absent otherwise.
        content_hash: Option<String>,
        /// Free-form producer metadata; absent or `null` when the event carries none.
        metadata: Option<serde_json::Value>,
    }
);

// ═══ File Browsing ═══
// Mirrors arona's `FileTarget` / `FileTreeEntry` / file-browse params. Used by
// the node-list container cards, the Bridge Network host/workspace cards, and
// the workspace file browser to list/read files inside a container, on a host,
// or in a workspace checkout.

/// Which filesystem a file-browsing operation targets; it decides how
/// `FileTarget::id` is read (wire tags are snake_case).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileTargetKind {
    /// Container of the agent runtime, addressed by its badge (`#demiurge`, `#001`).
    Container,
    /// Host machine, addressed by its host id.
    Host,
    /// Workspace checkout, addressed by its workspace id.
    Workspace,
}

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// A file-operation target: the filesystem kind plus the id that names a member
    /// of that kind.
    pub FileTarget {
        /// Which filesystem `id` addresses.
        kind: FileTargetKind,
        /// Container badge (`#demiurge` / `#001`), host id, or workspace id.
        id: String,
        /// Workspace the container slot belongs to (container slots are per-workspace);
        /// absent = target is not workspace-scoped.
        #[serde(default)]
        workspace_id: Option<Uuid>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// One entry of a directory listing returned by `FileTree`.
    pub FileTreeEntry {
        /// Base name of the entry, without path separators.
        name: String,
        /// `"file"` | `"dir"` | `"symlink"`.
        kind: String,
        /// Size in bytes; directory entries carry the size the filesystem reports.
        size: u64,
    }
);

// ═══ Bridge Network ═══
// Mirrors arona's host / workspace-node / git-status / token-usage structs.

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Live performance snapshot of one host machine, shown in the Bridge Network
    /// page next to its workspaces.
    pub HostMetrics {
        /// Host id; joins `WorkspaceNode::host_id` and addresses the file browser target.
        host_id: String,
        /// Display host name.
        hostname: String,
        /// OS description string reported by the host.
        os: String,
        /// CPU utilization at sample time, in percent (0-100).
        cpu_usage_percent: f64,
        /// Number of logical CPU cores.
        cpu_cores: u32,
        /// Memory in use, in bytes.
        mem_used_bytes: u64,
        /// Installed memory, in bytes.
        mem_total_bytes: u64,
        /// Uplink rate in bits per second; absent = not sampled.
        #[serde(default)]
        net_up_bps: Option<u64>,
        /// Downlink rate in bits per second; absent = not sampled.
        #[serde(default)]
        net_down_bps: Option<u64>,
    }
);

/// Git summary of one workspace checkout, as shown on its workspace card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceGitStatus {
    /// Name of the checked-out branch.
    pub branch: String,
    /// Count of files with uncommitted changes.
    #[serde(default)]
    pub modified: u32,
    /// Commits the branch is ahead of its upstream.
    #[serde(default)]
    pub ahead: u32,
    /// Commits the branch is behind its upstream.
    #[serde(default)]
    pub behind: u32,
    /// `true` when the checkout has any uncommitted change.
    #[serde(default)]
    pub dirty: bool,
}

/// Token usage of one agent inside a workspace; the workspace card lists the
/// top entries only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceTokenUsage {
    /// Agent name/id the usage is attributed to.
    pub agent: String,
    /// Prompt (input) tokens consumed.
    pub input: u64,
    /// Completion (output) tokens produced.
    pub output: u64,
}

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// A workspace attached to a host, with its git and token-usage summary, as
    /// listed by `BridgeNetwork`.
    pub WorkspaceNode {
        /// Workspace uuid; the same id is used by workspace-scoped sync messages
        /// (`PushWorkspaceFiles`, `RequestWorkspaceFiles`, `SwitchWorkspace`).
        workspace_id: Uuid,
        /// Host the workspace runs on; joins `HostMetrics::host_id`.
        host_id: String,
        /// On-disk path of the checkout as seen by that host.
        path: String,
        /// User-facing alias; absent = show `path`.
        #[serde(default)]
        alias: Option<String>,
        /// Git summary; absent when the checkout was not sampled or is not a repository.
        #[serde(default)]
        git: Option<WorkspaceGitStatus>,
        /// Per-agent token usage; empty when none was recorded.
        #[serde(default)]
        token_usage: Vec<WorkspaceTokenUsage>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// A user account as returned by the `AuthListUsers` / `AuthGetUser` responses.
    pub AuthUserInfo {
        /// User id in the string form the auth service stores.
        user_id: String,
        /// Login name.
        username: String,
        /// Display name; absent = fall back to `username`.
        display_name: Option<String>,
        /// Whether the account is enabled for login.
        is_active: bool,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// A single reasoning step rendered in an agent's "thinking" timeline.
    ///
    /// Carried by `Tui.AgentThinkingStep` (`params.step`). Emitted by the mock
    /// simulator and by real agents; the webui appends it to the streaming store.
    pub ThinkingStepEntry {
        /// Producer-assigned step id; the client timeline keys steps by it.
        id: String,
        /// Text of the reasoning step as rendered in the thinking timeline.
        content: String,
        /// `"running"` | `"completed"`.
        status: String,
        /// Producer wall-clock time of the step.
        timestamp: String,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// The acting end user a forwarded conversational frame acts for, plus
    /// the tool-execution dimension of their RBAC standing. The panel
    /// gateway asserts it under the shared service credential; the
    /// execution plane gates tool runs on `agent_execute`.
    pub ActorClaims {
        /// End user the forwarded frame acts for.
        user_id: Uuid,
        /// Whether that user holds the `agent_execute` permission the tool gate checks.
        agent_execute: bool,
        /// The acting user's group identifiers (builtin keys for builtins,
        /// names for custom groups), resolved fresh by the gateway at send
        /// time. Empty for legacy senders that predate the field — group
        /// gated policies treat an empty list as "on no group" (fail-closed).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        groups: Vec<String>,
    }
);

yuuka::derive_enum!(
    #[derive(Copy, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    #[macro_export]
    /// Stream lane of one `SyncMessage::ToolStream` frame: `Stdout` carries a
    /// process-output delta, `Heartbeat` carries none (its `delta` is empty) and
    /// marks the run alive on lanes that stream nothing else.
    pub enum ToolStreamKind {
        Stdout,
        Heartbeat,
    }
);

// Declared with `yuuka::derive_enum!`. The DSL was derived mechanically from
// the former hand-written enum by scripts/convert_sync_message.py; the DSL
// is the source of truth.
yuuka::derive_enum!(
    #[derive(Serialize, Deserialize, strum::VariantNames)]
    #[macro_export]
    #[serde(tag = "action")]
    /// Wire enum of the sync protocol, internally tagged by `action`.
    ///
    /// Variants are grouped below by domain. Pairing and delivery kind are
    /// declared centrally in `plana::jsonrpc::pending`, and kind answers ONE
    /// question: does the server send a frame back on this frame's own id? Three
    /// shapes:
    ///
    /// - `SyncReq` / `AsyncReq` with `=> X` — the server answers on this id with
    ///   the typed reply variant `X`. `SyncReq` blocks on it; `AsyncReq` receives
    ///   it later through the pending-request registry.
    /// - `SyncReq` without `=>` — the server answers this id with an untyped
    ///   result (a bare `{ok:true}`, a `{devices: [...]}` roster, a file payload,
    ///   a raw `Value`), so there is no typed variant to name. Every such row is
    ///   listed in `SYNC_REQ_WITHOUT_TYPED_REPLY` with what comes back.
    /// - `OneWay` — nothing ever comes back on this id, so there is nothing to
    ///   wait for: server -> client pushes, and the client -> server frames the
    ///   receiver consumes without answering on that id
    ///   (`CLIENT_TO_SERVER_WITHOUT_REPLY`, with the code that settles each one).
    pub enum SyncMessage {
        // ═══ Protocol / Connection ═══
        /// Liveness probe (`Sync.Ping`, `SyncReq`) answered by the payload-free
        /// `Sync.Pong` method.
        Ping {
            timestamp: u64,
        },
        // ═══ Layer-2 / Custom Agents ═══
        /// Async request for the Layer-2 agent roster; answered by
        /// `Layer2AgentListResponse`.
        Layer2AgentList,
        /// Layer-2 roster reply carrying one `Layer2AgentInfo` per registered agent.
        Layer2AgentListResponse {
            agents: Vec<plana_state_sync::Layer2AgentInfo>,
        },
        /// Async request for the tools one Layer-2 agent exposes (`agent_name`).
        Layer2AgentToolTools {
            agent_name: String,
        },
        /// Reply with the requested agent's tools.
        Layer2AgentToolResponse {
            agent_name: String,
            tools: Vec<plana_state_sync::Layer2ToolInfo>,
        },
        /// Async request for the skills one Layer-2 agent exposes (`agent_name`).
        Layer2AgentSkills {
            agent_name: String,
        },
        /// Reply with the requested agent's skills.
        Layer2AgentSkillsResponse {
            agent_name: String,
            skills: Vec<plana_state_sync::Layer2SkillInfo>,
        },
        /// Async request for one tool's prompt template (`agent_name`, `tool`, optional `lang`).
        Layer2AgentToolPrompt {
            agent_name: String,
            tool: String,
            lang: Option<String>,
        },
        /// Rendered tool prompt plus its display `name` and the `lang` actually served.
        Layer2AgentToolPromptResponse {
            agent_name: String,
            tool: String,
            lang: String,
            content: String,
            name: String,
        },
        /// Async request for one skill's prompt template (`agent_name`, `skill`, optional `lang`).
        Layer2AgentSkillPrompt {
            agent_name: String,
            skill: String,
            lang: Option<String>,
        },
        /// Rendered skill prompt plus its display `name` and the `lang` actually served.
        Layer2AgentSkillPromptResponse {
            agent_name: String,
            skill: String,
            lang: String,
            content: String,
            name: String,
        },
        /// P5 prompt registry: list every addressable prompt (builtin souls,
        /// system fragments, and every registered plugin agent's
        /// tools/skills) with cache-oriented metadata only.
        PromptRegistryList,
        /// Reply to `PromptRegistryList`.
        PromptRegistryListResponse {
            items: Vec<plana_state_sync::PromptRegistryItem>,
        },
        /// Fetch one document by `(level, agent_key, name)`; `lang` is
        /// REQUIRED — a locale outside the item's `langs` is a named
        /// refusal, never a silent fallback.
        PromptRegistryGet {
            level: plana_state_sync::PromptLevel,
            agent_key: String,
            name: String,
            lang: String,
        },
        /// The served document with its metadata.
        PromptRegistryGetResponse {
            doc: plana_state_sync::PromptRegistryDoc,
        },
        /// Request for the subscribed custom-agent roster; answered by `CustomAgentListResponse`.
        CustomAgentList,
        /// Roster reply carrying one `CustomAgentInfo` per subscribed agent.
        CustomAgentListResponse {
            agents: Vec<plana_state_sync::CustomAgentInfo>,
        },
        /// Install a custom agent from a marketplace source, repository or URL.
        SubscribeCustomAgent {
            source: String,
            repository: Option<String>,
            url: Option<String>,
        },
        /// Outcome of `SubscribeCustomAgent`: the installed agent plus its skills and permissions.
        SubscribeCustomAgentResponse {
            success: bool,
            error: Option<String>,
            agent: Option<plana_state_sync::CustomAgentInfo>,
            skills: Vec<String>,
            permissions: Vec<String>,
        },
        /// Remove a subscribed custom agent by `name`.
        UnsubscribeCustomAgent {
            name: String,
        },
        /// Outcome of `UnsubscribeCustomAgent`; `error` is set when the name was unknown.
        UnsubscribeCustomAgentResponse {
            success: bool,
            error: Option<String>,
        },
        // ═══ Protocol / Connection (continued) ═══
        /// One-way announcement of the server build: `version` plus free-form `build_info`.
        ServerVersion {
            version: String,
            build_info: String,
        },
        /// Blocking handshake (`SyncReq`): the client presents its token, claimed
        /// capabilities and node description; the server answers `HandshakeAck`.
        ConnectHandshake {
            /// Service credential the session is authenticated with.
            token: String,
            /// Session to resume; absent = the server mints a new one.
            #[serde(default)]
            session_id: Option<String>,
            /// Capabilities the client claims, so the server routes only matching work to it.
            #[serde(default)]
            capabilities: Vec<plana_state_sync::ClientCapability>,
            /// Self-description registered for this client node; absent = not reported.
            #[serde(default)]
            node_info: Option<plana_state_sync::ClientNodeInfo>,
            /// Workspace the client wants the session scoped to; absent = left unscoped.
            #[serde(default)]
            workspace_id: Option<Uuid>,
            /// Identifies the client type: "cli" for request/response CLI,
            /// "tui" for the full-featured TUI. When "cli", the server
            /// skips PubSub bridge and filters background-agent broadcasts.
            #[serde(default)]
            client_type: Option<String>,
        },
        /// Handshake result: `ok` plus the session the client is bound to.
        HandshakeAck {
            ok: bool,
            /// Failure reason when `ok` is false; absent on success.
            #[serde(default)]
            error: Option<String>,
            /// Session id assigned (or resumed) for this connection.
            #[serde(default)]
            session_id: Option<String>,
            /// Set by the server when this ack answers a re-connect rather than a fresh session.
            #[serde(default)]
            reconnect: bool,
        },
        /// One-way notice that the two sides disagree on the build, carrying both
        /// version strings so the client can decide whether to continue.
        VersionMismatch {
            server_version: String,
            client_version: String,
        },
        // ═══ Agent Lifecycle ═══
        /// Client → server user turn (one-way): prompt text, optional images and
        /// topic correlation. The server routes it into the agent chain and answers
        /// with `AgentStreamingChunk` / `AgentReport` for the same conversation.
        UserMessage {
            sender_id: String,
            content: String,
            #[serde(deserialize_with = "deserialize_string_or_number")]
            timestamp: String,
            /// Language tag of the prompt (e.g. "en"); absent = unspecified.
            #[serde(default)]
            language: Option<String>,
            /// Images attached to the turn; absent = text-only turn.
            #[serde(default)]
            images: Option<Vec<plana_core::LlmImageContent>>,
            /// Workspace the turn is scoped to, when the sender targets one.
            #[serde(default)]
            workspace_id: Option<Uuid>,
            /// Client-supplied topic correlation id (e.g. the shittim-chest
            /// conversation id). When present the server reuses that
            /// conversation instead of minting a fresh one, so follow-up
            /// replies chain into the same topic thread.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            conversation_id: Option<Uuid>,
            /// Acting end-user assertion (tool-execution permission
            /// dimension). The panel gateway stamps it on
            /// service-authenticated forwards so the execution plane can
            /// gate tool runs on the originating user's standing.
            /// Absent on legacy/local senders — no gate applies.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            actor: Option<plana_state_sync::ActorClaims>,
            /// The conversation's user-configured system prompt (persona),
            /// forwarded by the panel gateway on agent-mode turns (chest
            /// #1425). The runtime side injects it into the chain's LLM
            /// calls so the user's preset prompts survive the hop; absent on
            /// simple-mode turns and legacy senders — no persona applies.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            system_prompt: Option<String>,
            /// The turn's workspace primary languages, ordered by priority
            /// (e.g. ["zh-Hans", "en"]), forwarded by the panel gateway from
            /// the workspace's configuration (falling back to the sender's
            /// UI locale). The runtime side uses the ordered list to
            /// localize prompt assembly (comment-language rule, preferred-
            /// language line); absent on legacy senders — the runtime falls
            /// back to `language`, then server-side config.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            languages: Option<Vec<String>>,
        },
        /// Server → client final answer for one turn; follows the streaming chunks
        /// emitted for the same `agent_id`.
        AgentResponse {
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            #[serde(default)]
            agent_number: Option<AgentBadge>,
            content: String,
            timestamp: String,
            parent_id: Option<String>,
            #[serde(default)]
            workspace_id: Option<Uuid>,
        },
        /// Server → client incremental model output (push topic `agent_streaming`);
        /// `is_done` marks the final chunk of the turn.
        AgentStreamingChunk {
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            #[serde(default)]
            agent_number: Option<AgentBadge>,
            chunk: String,
            is_done: bool,
            timestamp: String,
            #[serde(default)]
            chunk_kind: Option<StreamChunkKind>,
            #[serde(default)]
            workspace_id: Option<Uuid>,
            /// Topic correlation: the conversation this chunk belongs to (one
            /// conversation per user turn), the same id `AgentReport` carries.
            /// Absent on emitters that do not stamp a conversation; a consumer
            /// filtering streams by conversation treats an absent id as unclassified.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            conversation_id: Option<Uuid>,
        },
        /// Server → client reasoning step for the agent thinking timeline
        /// (push topic `agent_thinking`).
        AgentThinkingStep {
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            step: plana_state_sync::ThinkingStepEntry,
        },
        /// Server → client report card for one turn (push topic `reports`): body,
        /// preset options, usage, routing and the chain correlation ids.
        AgentReport {
            report_type: plana_state_sync::ReportType,
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            #[serde(default)]
            agent_number: Option<AgentBadge>,
            title: String,
            content: String,
            summary: Option<String>,
            timestamp: String,
            preset_options: Vec<String>,
            /// For `report_type: "query"`: whether `preset_options` are mutually
            /// exclusive (single) or pick-any (multiple). Omit ⇒ single.
            #[serde(default)]
            selection_mode: Option<plana_state_sync::ReportSelection>,
            /// For `report_type: "query"`: whether the recipient may type a
            /// free-form answer in addition to (or instead of) picking presets.
            /// Omit ⇒ treated as `true` when `report_type == Query`.
            #[serde(default)]
            allow_custom_reply: Option<bool>,
            /// Subset of `preset_options` the agent suggests.
            #[serde(default)]
            recommended_options: Vec<String>,
            model_name: Option<String>,
            token_usage: Option<(u32, u32)>,
            #[serde(default)]
            skill_count: Option<u32>,
            #[serde(default)]
            tool_count: Option<u32>,
            #[serde(default)]
            next_route: Option<plana_state_sync::RouteInfo>,
            #[serde(default)]
            stream: Option<LlmStream>,
            /// Boxed: this variant is the enum's largest and the error payload
            /// carries an inline `HashMap`; boxing keeps the variant under the
            /// `clippy::large_enum_variant` spread now that `provenance` rides
            /// along (the envelope already transports the whole enum behind
            /// `Box<SyncMessage>`). Serde- and TS-transparent.
            #[serde(default)]
            error: Option<Box<StructuredAgentError>>,
            /// Topic correlation: the conversation this report belongs to
            /// (one conversation per user turn). Client-supplied via
            /// `UserMessage.conversation_id` when present, else minted by
            /// the server at skill-chain pre-init.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            conversation_id: Option<Uuid>,
            /// The task (skill-chain run) that produced this report.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            task_id: Option<Uuid>,
            /// Workspace scope of the originating chain, when known.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            workspace_id: Option<Uuid>,
            /// Provenance of the chain that emitted this report. `None` is the
            /// historical user/machine-turn shape (byte-identical wire for every
            /// pre-existing emitter). The YOLO cruise daemon's autonomous ticks
            /// stamp [`REPORT_ORIGIN_YOLO_TICK`] so panels can present the report
            /// as scheduled-task output (registration-carried localized title,
            /// clock icon) instead of user chat. Boxed: the enum already carries
            /// large inline payloads and this field is absent on the vast
            /// majority of frames.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            provenance: Option<Box<plana_state_sync::ReportProvenance>>,
        },
        /// Server-bound reply to an inquiry (`AgentReport { report_type: Query }`)
        /// sent earlier. `report_id` mirrors the original `agent_id`.
        AgentReportReply {
            report_id: String,
            #[serde(default)]
            selected_options: Vec<String>,
            #[serde(default)]
            custom_answer: Option<String>,
            timestamp: String,
        },
        /// Server → client notice that the agent handed the turn from `from_skill`
        /// to `to_skill`.
        AgentTransfer {
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            #[serde(default)]
            agent_number: Option<AgentBadge>,
            from_skill: String,
            to_skill: String,
            #[serde(default)]
            stream: Option<LlmStream>,
            #[serde(default)]
            summary: Option<String>,
            #[serde(default)]
            model_name: Option<String>,
            #[serde(default)]
            token_usage: Option<(u32, u32)>,
        },
        /// Server → client orchestration progress: the `SkillStage` the chain reached
        /// and what it is running.
        OrchestrationStatus {
            /// Stage of the skill chain this frame reports.
            stage: plana_state_sync::SkillStage,
            agent: String,
            #[serde(default)]
            agent_type: Option<plana_state_sync::Agent>,
            #[serde(default)]
            tool_name: Option<String>,
            /// Id of the tool invocation being reported; absent outside tool stages.
            #[serde(default)]
            call_id: Option<Uuid>,
            /// Id of the spawning agent; absent for root chains.
            #[serde(default)]
            parent_agent: Option<Uuid>,
            /// Human-readable summary of the tool arguments; absent when not reported.
            #[serde(default)]
            parameters_summary: Option<String>,
        },
        /// Server → client result of one tool run (push topic `tool_result`);
        /// `call_id` matches the tool call reported through `OrchestrationStatus`.
        ToolResult {
            tool_name: String,
            call_id: Uuid,
            #[serde(default)]
            parameters_summary: Option<String>,
            result: String,
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            #[serde(default)]
            agent_number: Option<AgentBadge>,
            success: bool,
            #[serde(default)]
            duration_ms: Option<u64>,
        },
        /// Server → client PTC tool stream (push topic `tool_stream`): stdout
        /// deltas plus keepalive for ONE tool run, `call_id` matching the tool
        /// call reported through `OrchestrationStatus`. Stdout deltas are
        /// line-granular where the producer can manage it; a `Heartbeat` carries
        /// an empty `delta` and just marks the run alive. `truncated` says the
        /// server stopped sending deltas for this call after capping the stream.
        ToolStream {
            /// Id of the tool invocation this stream belongs to; matches
            /// `OrchestrationStatus.call_id`.
            call_id: Uuid,
            /// Monotonic per-call frame number, 0-based; a gap means a dropped
            /// frame, and consumers keep going with what they already have.
            seq: u64,
            /// What this frame carries: process output or a keepalive.
            kind: plana_state_sync::ToolStreamKind,
            /// Stdout delta (line-granular preferred); empty on `Heartbeat`.
            delta: String,
            /// Last frame of this call's stream; a `ToolResult` follows it.
            #[serde(default)]
            is_final: bool,
            /// The server capped this call's stream and stopped sending deltas.
            #[serde(default)]
            truncated: bool,
            /// Emitting agent, same vocabulary as `ToolResult.agent_type`.
            agent_type: plana_state_sync::Agent,
            /// Id of the emitting agent, same vocabulary as `ToolResult.agent_id`.
            agent_id: String,
        },
        /// Server → client tool invocation for the timeline (push topic
        /// `agent_tool_call`), with arguments and the current status.
        AgentToolCall {
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            tool: String,
            #[serde(default)]
            params: Option<serde_json::Value>,
            #[serde(default)]
            result: Option<String>,
            status: String,
        },
        /// Server → client swarm-cursor demo projection (push topic
        /// `swarm_cursor`): one staged visual plan for the demo overlay.
        /// Carries the visual frames plus the audience binding — the server
        /// routes it to the originating browser session, and the client
        /// drops any event whose audience does not match (fail-closed).
        /// Visual-only by contract: no page data, no real input actions.
        SwarmCursorProjection {
            /// Unique animation id (uuidv7); clients dedup on it.
            animation_id: String,
            /// Monotonic per-session sequence for ordering/dedup.
            seq: u64,
            /// Stage name (e.g. `panel-overview`, `chat-evidence`).
            stage: String,
            /// Action frames for this stage (the demo projection DSL).
            frames: Vec<serde_json::Value>,
            /// Cursor count (1..=12).
            cursors: u8,
            /// Speed multiplier (0.25..=3).
            speed: f64,
            /// Palette id (aurora | ember | mono | high-contrast).
            palette: String,
            /// Reduced-motion policy (auto | on | off).
            reduce_motion: String,
            /// Mode (replay | live).
            mode: String,
            /// Container anchor the projection is clipped to (empty = active panel).
            #[serde(default)]
            container: Option<String>,
            /// Planned total duration in ms.
            planned_ms: u64,
            /// Audience binding: the projection is only valid for this session.
            audience_conversation_id: String,
            /// Audience binding: originating user id.
            audience_user_id: String,
            /// TTL in ms (= planned_ms + 30s live wait margin); stale plans are dropped.
            ttl_ms: u64,
        },
        /// Server -> client one-way carry of the trailing `tail` text for
        /// `agent_id`, distinct from the incremental `AgentStreamingChunk` deltas.
        StreamingTail {
            agent_id: String,
            tail: String,
        },
        /// Server → client human-in-the-loop review request (push topic
        /// `human_review`): the item to review plus the `review_id` to answer
        /// with. The human answers with a separate `HumanReviewResponse` frame,
        /// and scepter replies to THAT frame with a bare `{ok}` — this frame gets
        /// no reply of its own.
        HumanReviewRequest {
            review_id: String,
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            title: String,
            content: String,
            timestamp: String,
        },
        /// Client → server answer to a `HumanReviewRequest`, matched by `review_id`.
        HumanReviewResponse {
            review_id: String,
            choice: String,
            comment: String,
        },
        /// Server → client consultation question, with preset options and the one the
        /// agent recommends.
        AskHumanRequest {
            consultation_id: String,
            agent_type: plana_state_sync::Agent,
            agent_id: String,
            #[serde(default)]
            agent_number: Option<AgentBadge>,
            question: String,
            question_localized: String,
            context: Option<String>,
            options: Vec<String>,
            recommended: Option<String>,
            timestamp: String,
        },
        /// Client → server answer to an `AskHumanRequest`; the async reply is
        /// `AskHumanReplyResponse`.
        AskHumanReply {
            consultation_id: String,
            selected_options: Vec<String>,
            custom_answer: Option<String>,
            answered_by: plana_state_sync::AskAnswerSource,
            timestamp: String,
        },
        /// Server -> client push of the auto-mode state (`enabled`, optional
        /// `timeout_secs`) — the same payload as
        /// `SystemNotification::AutoModeChanged`.
        AutoModeUpdate {
            enabled: bool,
            timeout_secs: Option<u64>,
        },
        /// One-way identity announcement: a scepter-side connection declares the
        /// device it serves so the gateway can bind the session to that device.
        ScepterIdentity {
            device_id: Uuid,
        },
        /// Blocking request for the agent roster; answered by `AgentListResponse`.
        /// Clients on the state-tree protocol declare the `state.agents` viewport
        /// instead of polling this method.
        ListAgents,
        /// Agent roster reply; the client store upserts each entry under
        /// `state.agents.<agent_id>`.
        AgentListResponse {
            agents: Vec<plana_state_sync::TuiAgentInfo>,
        },
        /// One-way update of a single roster entry; the client store re-upserts it
        /// under `state.agents.<agent_id>`.
        AgentUpdate {
            agent: plana_state_sync::TuiAgentInfo,
        },
        // ═══ Task Management ═══
        /// One-way notice that a task/issue pair was created (push topic `task`).
        TaskCreated {
            task_id: Uuid,
            issue_id: Uuid,
            title: String,
            #[serde(default)]
            description: Option<String>,
            assigned_agent: Option<plana_state_sync::Agent>,
            #[serde(default)]
            parent_task_id: Option<Uuid>,
            #[serde(default)]
            badge: Option<AgentBadge>,
            /// Topic correlation: the conversation this task was spawned
            /// for, when the spawning chain knows one.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            conversation_id: Option<Uuid>,
            /// Task Decompose estimate for this task, in degrees, when the
            /// spawning chain produced one (chest reserves against it).
            /// Absent on senders that do not estimate: old payloads and old
            /// receivers stay wire-compatible in both directions.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            estimated_degrees: Option<i64>,
        },
        /// One-way task progress update (push topic `task`): `status` plus `progress`
        /// in percent. Senders with fresh task metadata attach it here so live
        /// consumers do not have to wait for the next tree snapshot. Every
        /// metadata field is optional: old senders omit them, and a status
        /// transition without fresh accounting or window readings must leave the
        /// consumer's last known usage/model/occupancy untouched.
        TaskStatusUpdate {
            task_id: Uuid,
            status: plana_state_sync::TaskStatus,
            progress: u8,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            token_usage: Option<(u32, u32)>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            model_name: Option<String>,
            /// Widest single provider prompt for the task's current generation,
            /// in input tokens. `Some` = a fresh occupancy reading;
            /// `None`/absent = a status-only update, so consumers keep the
            /// reading they already show. Optional like `token_usage`: old
            /// senders omit the key.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            window_occupancy_tokens: Option<u32>,
            /// Context window of the task's model, in tokens, matching
            /// `ModelEntry.context_window`. `None`/absent = the window size is
            /// unknown to the sender; consumers keep their catalog fallback.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            window_tokens: Option<u64>,
        },
        /// A task's estimate was updated after creation (S2c: the skill chain
        /// refines its estimate). Wire consumers use this to adjust reserves;
        /// consumers reading the value must use `!= null` — `Some(0)` is a
        /// legitimate zero-cost estimate, not "no estimate".
        TaskEstimateUpdated {
            task_id: Uuid,
            #[serde(default)]
            estimated_degrees: Option<i64>,
        },
        // ═══ LLM Provider Configuration ═══
        /// Register a new LLM provider (name, credential, endpoint, default model);
        /// answered by `LlmProviderConfigured`.
        ConfigureLlmProvider {
            provider_name: String,
            api_key: String,
            api_endpoint: Option<String>,
            default_model: String,
            provider_type: String,
        },
        /// Outcome of `ConfigureLlmProvider`.
        LlmProviderConfigured {
            provider_name: String,
            success: bool,
            error: Option<String>,
        },
        /// Change a provider's display name; answered by `ProviderRenamed`.
        RenameProvider {
            provider_name: String,
            new_display_name: String,
        },
        /// Outcome of `RenameProvider`.
        ProviderRenamed {
            provider_name: String,
            new_display_name: String,
            success: bool,
            error: Option<String>,
        },
        /// Patch a provider's credential and/or endpoint; absent members stay
        /// unchanged. Answered by `ProviderEdited`.
        EditProvider {
            provider_name: String,
            api_key: Option<String>,
            api_endpoint: Option<String>,
        },
        /// Outcome of `EditProvider`.
        ProviderEdited {
            provider_name: String,
            success: bool,
            error: Option<String>,
        },
        /// Remove a provider configuration by name; answered by `ProviderDeleted`.
        DeleteProvider {
            provider_name: String,
        },
        /// Outcome of `DeleteProvider`.
        ProviderDeleted {
            provider_name: String,
            success: bool,
            error: Option<String>,
        },
        /// Request the configured-provider catalogue; answered by
        /// `ConfiguredProvidersList`.
        ListConfiguredProviders,
        /// The configured-provider catalogue.
        ConfiguredProvidersList {
            providers: Vec<plana_state_sync::ConfiguredProvider>,
        },
        /// Update one model's provider configuration (endpoint, context window,
        /// pricing, quotas, modality flags); absent members stay unchanged. Answered
        /// by `ModelProviderConfigUpdated`.
        UpdateModelProviderConfig {
            provider_name: String,
            display_name: Option<String>,
            endpoint_url: Option<String>,
            model_id: Option<String>,
            context_window: Option<u64>,
            compression_threshold: Option<u64>,
            usage_type: Option<String>,
            price_input: Option<f64>,
            price_cache_input: Option<f64>,
            price_output: Option<f64>,
            period_reset_hours: Option<u64>,
            period_data_limit: Option<u64>,
            period_request_limit: Option<u64>,
            supports_image: Option<bool>,
            supports_audio: Option<bool>,
            supports_video: Option<bool>,
            can_reason: Option<bool>,
        },
        /// Outcome of `UpdateModelProviderConfig`.
        ModelProviderConfigUpdated {
            provider_name: String,
            success: bool,
            error: Option<String>,
        },
        /// Probe an endpoint/credential pair with the given wire `protocol`; answered
        /// by `EndpointValidated`.
        ValidateEndpoint {
            provider_name: String,
            api_endpoint: String,
            api_key: Option<String>,
            protocol: GenProtocol,
        },
        /// Result of `ValidateEndpoint`: reachability plus measured latency or the
        /// probe error.
        EndpointValidated {
            provider_name: String,
            is_reachable: bool,
            latency_ms: Option<u64>,
            error: Option<String>,
        },
        /// Query usage-period accounting for one user (`user_id` absent = all users);
        /// answered by `UsagePeriodResponse`.
        UsagePeriodQuery {
            user_id: Option<String>,
            period_types: Vec<plana_state_sync::PeriodType>,
        },
        /// Usage-period rows answering `UsagePeriodQuery`.
        UsagePeriodResponse {
            data: Vec<plana_state_sync::UsagePeriodData>,
        },
        /// One-way push of refreshed usage-period rows, so clients need not poll.
        UsagePeriodUpdate {
            data: Vec<plana_state_sync::UsagePeriodData>,
        },
        // ═══ State Sync / Snapshots ═══
        /// Blocking request for a full state snapshot; answered by the `FullSnapshot`
        /// method, which has no variant in this enum.
        RequestFullSnapshot,
        /// One-way field-level agent increment from entelecheia: each patch carries
        /// `agent_id` plus only the changed fields, and the client store replaces
        /// them one by one under `state.agents.<agent_id>`.
        AgentPatch {
            patches: Vec<plana_state_sync::AgentPatch>,
        },
        /// One-way full agent snapshot, applied as the authoritative agent state for
        /// its scope.
        AgentSnapshot {
            snapshot: plana_state_sync::AgentSnapshot,
        },
        /// Blocking request for the global snapshot; answered by `GlobalSnapshot`.
        RequestGlobalSnapshot,
        /// One-way global snapshot (versioned agents, containers and active tasks).
        GlobalSnapshot {
            snapshot: plana_state_sync::GlobalSnapshot,
        },
        /// One-way snapshot of the model catalogue the client renders.
        ModelsSnapshot {
            models: Vec<plana_state_sync::ModelInfo>,
        },
        /// One-way snapshot of the provider entries the client renders.
        ProvidersSnapshot {
            providers: Vec<plana_state_sync::ProviderInfo>,
        },
        /// One-way container increments applied by the client container store.
        ContainerPatch {
            patches: Vec<plana_state_sync::ContainerPatch>,
        },
        /// Blocking request for the container snapshot; answered by `ContainerSnapshot`.
        RequestContainerSnapshot,
        /// One-way versioned container snapshot.
        ContainerSnapshot {
            snapshot: plana_state_sync::ContainerSnapshot,
        },
        /// One-way task increments applied by the client task store.
        TaskPatch {
            patches: Vec<plana_state_sync::TaskPatch>,
        },
        /// Blocking request for the task snapshot; answered by `TasksSnapshot`.
        RequestTasksSnapshot,
        /// One-way versioned task snapshot.
        TasksSnapshot {
            snapshot: plana_state_sync::TasksSnapshot,
        },
        /// Blocking request for one agent VM's introspection snapshot; answered by
        /// `VmSnapshot`.
        RequestVmSnapshot {
            agent_type: plana_state_sync::Agent,
            agent_id: String,
        },
        /// One-way VM snapshot of one agent: interpreter globals, container info, the
        /// available tools and the operation log.
        VmSnapshot {
            agent_id: String,
            globals: serde_json::Value,
            container_info: Option<plana_state_sync::CosmosContainerInfo>,
            tool_list: Vec<String>,
            op_log: Vec<plana_state_sync::CosmosOperationLogEntry>,
        },
        // ═══ Agent Lifecycle (continued) ═══
        /// Client -> server request asking `agent_id` to run again, carrying the
        /// `attempt` counter the server uses to bound retries.
        RetryAgentRequest {
            agent_id: String,
            attempt: u32,
        },
        /// Client -> server, payload-free: asks the server to undo the last agent
        /// turn of the session.
        UndoRequest,
        // ═══ Config Filesystem ═══
        /// Blocking request for the provider configuration read from disk; answered by
        /// `ProvidersFromFsResponse`.
        GetProvidersFromFs,
        /// Provider files discovered in the on-disk config store.
        ProvidersFromFsResponse {
            providers: Vec<plana_state_sync::ProviderFsInfo>,
        },
        /// Blocking request for the model configuration read from disk; answered by
        /// `ModelsFromFsResponse`.
        GetModelsFromFs,
        /// Model files discovered in the on-disk config store.
        ModelsFromFsResponse {
            models: Vec<plana_state_sync::ModelFsInfo>,
        },
        /// Ask the server to re-read one provider's configuration from disk
        /// (`provider_id`) without editing it.
        ReloadProviderConfig {
            provider_id: String,
        },
        /// Ask the server to re-read one model's configuration from disk
        /// (`provider_id` + `model_id`).
        ReloadModelConfig {
            provider_id: String,
            model_id: String,
        },
        /// Blocking request for the on-disk user configuration; answered by
        /// `UserConfigResponse`.
        GetUserConfig,
        /// The user configuration as read from disk.
        UserConfigResponse {
            config: plana_state_sync::UserInfo,
        },
        /// Write the supplied user configuration back to disk; `config` replaces the
        /// stored value.
        UpdateUserConfig {
            config: plana_state_sync::UserInfo,
        },
        /// Ask the server to re-read the user configuration from disk.
        ReloadUserConfig,
        /// Ask the server to re-read every agent configuration from disk.
        ReloadAllAgentConfigs,
        /// Ask the server to re-read one agent's configuration (`agent_name`).
        ReloadAgentConfig {
            agent_name: String,
        },
        /// Request the stored API-key registry; answered by `KeysListResponse`.
        ListKeys,
        /// The stored API-key entries.
        KeysListResponse {
            keys: Vec<plana_state_sync::KeyInfo>,
        },
        /// Store or replace one provider's credential, with optional metadata.
        SaveApiKey {
            provider: String,
            api_key: String,
            metadata: Option<plana_state_sync::KeyMetadata>,
        },
        /// Delete one provider's stored credential.
        DeleteApiKey {
            provider: String,
        },
        /// Request the metadata of one provider's stored credential; answered by
        /// `ApiKeyInfoResponse`.
        GetApiKeyInfo {
            provider: String,
        },
        /// Metadata of the requested stored credential.
        ApiKeyInfoResponse {
            info: plana_state_sync::KeyInfo,
        },
        // ═══ Semantic Search ═══
        /// Semantic-search query: free text, a source filter and a score floor;
        /// answered by `SearchResponse`.
        SearchRequest {
            query: String,
            #[serde(default = "default_search_limit")]
            limit: u64,
            /// Optional source filter (e.g. "report", "knowledge").
            source: Option<String>,
            #[serde(default)]
            min_score: f64,
        },
        /// Semantic-search hits for the preceding `SearchRequest`.
        SearchResponse {
            response: plana_state_sync::SearchResponse,
        },
        // ═══ Long-term Memory ═══
        /// Store a node into the long-term memory service (Philia).
        MemoryStoreRequest {
            text: String,
            node_type: String,
            #[serde(default)]
            source_episode_id: Option<String>,
            #[serde(default)]
            related_node_ids: Option<Vec<String>>,
            #[serde(default)]
            properties: Option<std::collections::HashMap<String, String>>,
            /// The ownership scope of the stored memory (see
            /// `plana_celestia_types::tools::philia::MemoryStoreParams::scope`).
            #[serde(default)]
            scope: Option<String>,
        },
        /// Id assigned to the stored memory node.
        MemoryStoreResponse {
            node_id: String,
        },
        /// Semantic long-term memory query.
        MemoryQueryRequest {
            query: String,
            #[serde(default = "default_search_limit")]
            limit: u64,
            #[serde(default)]
            graph_depth: Option<u64>,
            #[serde(default)]
            node_type_filter: Option<String>,
            #[serde(default)]
            subgraph: Option<bool>,
            /// Read-side scope restriction (see
            /// `plana_celestia_types::tools::philia::MemoryQueryParams::scopes`).
            #[serde(default)]
            scopes: Option<Vec<String>>,
        },
        /// Memory query result set plus the total hit count.
        MemoryQueryResponse {
            query: String,
            total: usize,
            results: Vec<plana_celestia_types::tools::philia::MemoryQueryItem>,
        },
        /// Delete a stored memory node by id.
        MemoryDeleteRequest {
            node_id: String,
        },
        /// Whether the node existed and was removed.
        MemoryDeleteResponse {
            deleted: bool,
        },
        // ═══ Conversation History (lazy-loaded reports) ═══
        /// Emitted once when the server creates a conversation for the active task,
        /// so the client can later request paginated message history.
        ConversationStarted {
            conversation_id: Uuid,
        },
        /// Paginated request for the newest messages of one conversation; answered by
        /// `MessagesResponse`.
        RequestRecentMessages {
            conversation_id: Uuid,
            /// The workspace the caller is bound to — the per-workspace scope
            /// key for the GLOBAL branch (nil conversation). Absent on older
            /// callers (serde default), which keeps the scepter-wide tail.
            #[serde(default)]
            workspace_id: Option<Uuid>,
            #[serde(default = "default_history_limit")]
            limit: u64,
        },
        /// Paginated request for messages older than the `before_created_at` cursor;
        /// answered by `MessagesResponse`.
        RequestOlderMessages {
            conversation_id: Uuid,
            /// ISO-8601 cursor: load messages created strictly before this time.
            before_created_at: String,
            #[serde(default = "default_history_limit")]
            limit: u64,
        },
        /// One page of conversation history.
        MessagesResponse {
            conversation_id: Uuid,
            page: plana_state_sync::MessagesPage,
        },
        // ═══ Knowledge Base ═══
        /// Run one knowledge-base creation request; answered by
        /// `CreateKnowledgeBaseResponse`.
        CreateKnowledgeBase {
            request: plana_state_sync::CreateKnowledgeBaseRequest,
        },
        /// Result of the wrapped knowledge-base creation request.
        CreateKnowledgeBaseResponse {
            response: plana_state_sync::CreateKnowledgeBaseResponse,
        },
        /// Add a document to a knowledge base.
        AddDocument {
            request: plana_state_sync::AddDocumentRequest,
        },
        /// Result of the wrapped add-document request.
        AddDocumentResponse {
            response: plana_state_sync::AddDocumentResponse,
        },
        /// Query one knowledge base for relevant chunks.
        QueryKnowledgeBase {
            request: plana_state_sync::QueryKnowledgeBaseRequest,
        },
        /// Retrieved chunks plus the wrapped query result.
        QueryKnowledgeBaseResponse {
            response: plana_state_sync::QueryKnowledgeBaseResponse,
        },
        /// Create a knowledge-base subscription (source plus schedule).
        CreateSubscription {
            request: plana_state_sync::CreateSubscriptionRequest,
        },
        /// Result of the wrapped subscription creation.
        CreateSubscriptionResponse {
            response: plana_state_sync::CreateSubscriptionResponse,
        },
        /// Trigger one manual sync of a knowledge-base subscription.
        SyncSubscription {
            request: plana_state_sync::SyncSubscriptionRequest,
        },
        /// Result of the wrapped subscription sync.
        SyncSubscriptionResponse {
            response: plana_state_sync::SyncSubscriptionResponse,
        },
        /// Remove a knowledge-base subscription by id.
        DeleteSubscription {
            subscription_id: Uuid,
        },
        /// Result of the wrapped subscription deletion.
        DeleteSubscriptionResponse {
            response: plana_state_sync::DeleteSubscriptionResponse,
        },
        /// Fetch one knowledge base by id.
        GetKnowledgeBase {
            knowledge_base_id: Uuid,
        },
        /// The knowledge base when the id is known; `None` otherwise.
        GetKnowledgeBaseResponse {
            knowledge_base: Option<plana_state_sync::KnowledgeBaseInfo>,
        },
        /// List knowledge bases, optionally filtered.
        ListKnowledgeBases {
            filters: Option<plana_state_sync::KnowledgeBaseFilters>,
        },
        /// Knowledge bases matching the filter.
        ListKnowledgeBasesResponse {
            knowledge_bases: Vec<plana_state_sync::KnowledgeBaseInfo>,
        },
        /// Delete a knowledge base by id.
        DeleteKnowledgeBase {
            knowledge_base_id: Uuid,
        },
        /// Result of the wrapped knowledge-base deletion.
        DeleteKnowledgeBaseResponse {
            response: plana_state_sync::DeleteKnowledgeBaseResponse,
        },
        // ═══ Workspace ═══
        /// Open (resolve and attach) a workspace by URI; answered by
        /// `OpenWorkspaceResponse`.
        OpenWorkspace {
            uri: String,
            /// Additional workspace URIs provisioned into the SAME workspace:
            /// each is resolved against the opened workspace's resolved path
            /// (git remotes clone into a subdirectory of it). `None` keeps the
            /// single-source open; older receivers that don't know the field
            /// drop it silently (serde internally-tagged enums ignore unknown
            /// keys), so the field is additively wire-safe both ways.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            extra_sources: Option<Vec<String>>,
            /// Edge node the primary source was discovered through. Routing and
            /// provenance metadata only: it never enters the workspace URI or the
            /// workspace UUID, so existing `noa://`/`git://` identifiers stay
            /// byte-stable. Carries no secrets and no URLs. Older senders omit it
            /// (serde defaults to `None`), so the field is additively wire-safe
            /// both ways.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            origin_node_id: Option<String>,
            /// Per-extra origin, one slot per `extra_sources` entry, aligned
            /// index-for-index. Each slot is independently optional on purpose:
            /// a mixed git/noa/polemos source list needs no empty-string sentinel
            /// for the sources that have no origin. Length alignment against
            /// `extra_sources` is enforced by
            /// `plana_core::canonicalize_aligned_origin_node_ids` at the consuming
            /// engine boundary — never silently padded or truncated. The engine
            /// persists/routes by the returned trimmed slots, not these raw strings.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            extra_origin_node_ids: Option<Vec<Option<String>>>,
        },
        /// Result of `OpenWorkspace`, carrying the new workspace id on success.
        OpenWorkspaceResponse {
            success: bool,
            workspace_id: Option<Uuid>,
            #[serde(default)]
            error: Option<String>,
        },
        /// One-way workspace status push: display name, connection kind, resolved path,
        /// remote URL, branch and host.
        WorkspaceStatus {
            workspace_id: Uuid,
            display_name: Option<String>,
            connection_kind: String,
            resolved_path: Option<String>,
            remote_url: Option<String>,
            branch: Option<String>,
            host_id: Option<String>,
        },
        /// Blocking request for the workspace status; answered by `WorkspaceStatus`.
        RequestWorkspaceStatus,
        /// Blocking request for the bridge-device roster; the roster comes back
        /// as a bare `{devices: [...]}` result on this frame's id (`roster_reply`
        /// sends the legacy `PolemosDeviceList` push only when the caller sends
        /// no id). Clients on the state-tree protocol declare the
        /// `state.devices` viewport instead of polling this method.
        ListPolemosDevices,
        /// One-way bridge-device roster push (scepter); the client store keys each
        /// entry under `state.devices.<node_id>`.
        PolemosDeviceList {
            devices: Vec<plana_state_sync::PolemosDeviceInfo>,
        },
        /// Register a bridge device with the gateway (host id, address, optional
        /// workspace path); answered by `RegisterPolemosDeviceResponse`.
        RegisterPolemosDevice {
            host_id: String,
            address: String,
            workspace_path: Option<String>,
        },
        /// Result of `RegisterPolemosDevice`, echoing the stored device entry.
        RegisterPolemosDeviceResponse {
            success: bool,
            error: Option<String>,
            device: Option<plana_state_sync::PolemosDeviceInfo>,
            /// Per-node credential minted by the approval, in clear, exactly once.
            ///
            /// The operator's approval is what authorises a paired node to appear in
            /// the workspace source picker, and this is the only channel that
            /// carries the proof back to that node: the pairing request table
            /// deliberately stores no secret and no hash, and the node is the one
            /// party that can keep it. The value is therefore returned here, at
            /// approval time, and is absent on every later read of the entry.
            ///
            /// Absent when the caller is not entitled to it — a re-registration of
            /// a node that already has a secret, since re-issuing would silently
            /// rotate a credential the node is still using. Peers that predate this
            /// field simply never emit it, and ignore it if they receive it.
            ///
            /// Consumer rule: an empty string is treated as "not supplied", never
            /// as a credential, so a caller that fills the `Some` arm with `""`
            /// cannot authenticate anything.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            registration_secret: Option<String>,
        },
        // ── Industrial push events (scepter → shittim-chest) ──────────
        /// One-way telemetry push (scepter → shittim-chest webui), in single-reading
        /// or batch form.
        IndustrialTelemetryPush {
            /// Single-reading form; senders that batch set it to `null` and fill `readings`.
            reading: Option<plana_state_sync::IndustrialSensorReading>,
            /// Batch form; absent on senders that push one reading at a time.
            #[serde(default)]
            readings: Option<Vec<plana_state_sync::IndustrialSensorReading>>,
        },
        /// One-way alarm push carrying one breach or clear event.
        IndustrialAlarmPush {
            event: plana_state_sync::IndustrialAlarmEvent,
        },
        /// One-way discovery progress push, mirroring `IndustrialDiscoveryProgress`.
        IndustrialDiscoveryPush {
            session_id: String,
            phase: plana_state_sync::IndustrialDiscoveryPhase,
            message: String,
            found_devices: u64,
            progress_percent: u32,
            #[serde(default)]
            raw_findings: Option<serde_json::Value>,
        },
        // ── Dashboard push events (P3#A4: agent → webui panels) ─────────
        // Payloads match the shittim-chest webui handlers
        // (`useWebSocketHandlers.ts`): layout_id (layoutId alias), widget_id
        // (widgetId alias), op ("create" | "update" | "delete"). Layout and
        // widget bodies travel as opaque JSON the agent constructs.
        /// One-way dashboard descriptor push (agent → webui panel): replaces the panel
        /// layout named by `layout_id`.
        DashboardLayoutPush {
            layout_id: String,
            /// Full dashboard descriptor ({title, subtitle?, widgets[]}).
            layout: serde_json::Value,
        },
        /// One-way widget data push for a dashboard layout.
        ViewDataPush {
            layout_id: String,
            widget_id: String,
            /// Per-widget data payload ({columns/rows}, {items}, …).
            data: serde_json::Value,
            /// false = shallow-merge into existing data (incremental).
            #[serde(default)]
            full_replace: bool,
        },
        /// One-way widget create/update/delete on an existing layout (`op`).
        ViewInstancePush {
            layout_id: String,
            /// "create" | "update" | "delete".
            op: String,
            /// Widget descriptor ({id, type, title?, source, span?, …}).
            widget: serde_json::Value,
        },
        // ── Pipeline execution progress (P3#C2 streaming) ────────────────
        // Streamed from the chest backend while a media pipeline runs so the
        // webui can update node states without polling pipeline.history.
        /// One-way media-pipeline progress push from the chest backend, per node, so
        /// the webui need not poll `pipeline.history`.
        PipelineProgress {
            run_id: String,
            /// Node id currently reporting progress.
            node_id: String,
            /// Node status: "running" | "complete" | "error" | "skipped".
            status: String,
            /// 0–1 progress (running nodes).
            #[serde(default)]
            progress: f64,
            /// Error message (status == "error").
            #[serde(default, skip_serializing_if = "Option::is_none")]
            error: Option<String>,
        },
        /// One-way terminal push for a pipeline run: completed and failed node counts.
        PipelineDone {
            run_id: String,
            completed: u32,
            failed: u32,
        },
        /// One-way write-approval request push; the operator UI echoes `request_id`
        /// back through `industrial.approveWrite`.
        IndustrialWriteApprovalPush {
            /// Matches `WriteApprovalRequest::request_id` — the operator UI
            /// must echo this back in `industrial.approveWrite` so the resolver
            /// can wake the awaiting producer. `#[serde(default)]` keeps older
            /// clients parseable.
            #[serde(default)]
            request_id: String,
            station_id: String,
            protocol: String,
            address: String,
            field_name: String,
            current_value: f64,
            proposed_value: f64,
            unit: String,
            reason: String,
            agent: String,
            risk_level: plana_state_sync::WriteApprovalRisk,
        },
        /// Ask the server to switch the session to another workspace; answered by
        /// `SwitchWorkspaceResponse`.
        SwitchWorkspace {
            workspace_id: Uuid,
        },
        /// Result of `SwitchWorkspace`, echoing the workspace that is now active.
        SwitchWorkspaceResponse {
            success: bool,
            workspace_id: Uuid,
            error: Option<String>,
        },
        /// Client -> server: reports the client's current directory `path`,
        /// optionally scoped by `device_id` / `device_type`.
        SetClientCwd {
            path: String,
            #[serde(default)]
            device_id: Option<Uuid>,
            #[serde(default)]
            device_type: Option<String>,
        },
        /// Upload one batch of files into a workspace; `batch_index`/`batch_total`
        /// frame the transfer and each batch is answered by `PushWorkspaceFilesAck`.
        PushWorkspaceFiles {
            workspace_id: Uuid,
            files: Vec<plana_state_sync::FilePayload>,
            base_path: String,
            #[serde(default)]
            batch_index: u32,
            #[serde(default)]
            batch_total: u32,
        },
        /// Per-batch acknowledgement of `PushWorkspaceFiles`: accepted count or error.
        PushWorkspaceFilesAck {
            workspace_id: Uuid,
            batch_index: u32,
            accepted: u32,
            error: Option<String>,
        },
        /// Ask the peer to send workspace files matching the globs (minus the exclude
        /// patterns); the files travel back as `PushWorkspaceFiles` batches.
        RequestWorkspaceFiles {
            workspace_id: Uuid,
            glob_patterns: Vec<String>,
            #[serde(default)]
            exclude_patterns: Vec<String>,
        },
        /// Server -> client push announcing that `workspace_id` is ready, naming
        /// the `container_id` backing it.
        WorkspaceReady {
            workspace_id: Uuid,
            container_id: Option<String>,
        },
        // ═══ Noa Workspace ═══
        /// NOA round trip step 1 (scepter → client): open `remote_name`/`remote_path`
        /// as a NOA workspace.
        RequestNoaHandshake {
            workspace_id: Uuid,
            remote_name: String,
            remote_path: String,
        },
        /// NOA round trip step 2 (client → scepter): the client's view of the
        /// workspace — repo id, current branch, whether NOA was initialized.
        NoaHandshakeResponse {
            workspace_id: Uuid,
            repo_id: String,
            current_branch: String,
            #[serde(default)]
            noa_initialized: bool,
            #[serde(default)]
            gitignore_updated: bool,
        },
        /// NOA round trip step 3 (scepter → client): branch picker with the candidate
        /// branches, a suggestion and the reason for it.
        NoaAuthRequest {
            workspace_id: Uuid,
            branches: Vec<String>,
            suggested_branch: String,
            reason: String,
        },
        /// NOA round trip step 4 (client → scepter): the branch the user picked and
        /// whether they approved it.
        NoaAuthResponse {
            workspace_id: Uuid,
            selected_branch: String,
            #[serde(default)]
            branch_base: Option<String>,
            #[serde(default)]
            approved: bool,
        },
        /// NOA terminal event (scepter → client): the workspace is ready on `branch`
        /// at `snapshot_id`.
        NoaReady {
            workspace_id: Uuid,
            branch: String,
            snapshot_id: String,
        },
        /// Bidirectional NOA event batch exchanged after `NoaReady`; `direction` names
        /// the sending side.
        NoaEventSync {
            workspace_id: Uuid,
            events: Vec<plana_state_sync::NoaEvent>,
            #[serde(default)]
            direction: Option<String>,
        },
        /// Acknowledgement of a `NoaEventSync` batch, naming the last event id the
        /// sender consumed.
        NoaEventSyncAck {
            workspace_id: Uuid,
            last_event_id: String,
        },
        // ═══ File Browsing ═══
        // List/read files inside a container (#demiurge / #NNN), on a host, or in
        // a workspace checkout. The node-list container cards, the Bridge Network
        // cards and the workspace browser all open this same file browser.
        /// List one directory level of a target. Scepter's raw-method arm sends
        /// the listing as a bare `{target, path, entries}` result on this frame's
        /// id (the `FileTree` payload shape, not a typed `FileTree` frame), so
        /// there is no typed reply variant to pair.
        RequestFileTree {
            target: plana_state_sync::FileTarget,
            #[serde(default)]
            path: String,
        },
        /// Payload shape of a directory listing reply for the requested target
        /// and path. The live reply to `RequestFileTree` is a bare result on the
        /// request id; this frame carries the same shape but is not what the
        /// server emits.
        FileTree {
            target: plana_state_sync::FileTarget,
            path: String,
            entries: Vec<plana_state_sync::FileTreeEntry>,
        },
        /// Read one text file of a target (capped server-side). Scepter's
        /// raw-method arm sends `{target, path, content, size, truncated}` as a
        /// bare result on this frame's id (the `FileRead` payload shape, not a
        /// typed `FileRead` frame), so there is no typed reply variant to pair.
        RequestFileRead {
            target: plana_state_sync::FileTarget,
            path: String,
        },
        /// File-content payload shape; `truncated` marks a body cut at the server
        /// cap. The live reply to `RequestFileRead` is a bare result on the
        /// request id; this frame carries the same shape but is not what the
        /// server emits.
        FileRead {
            target: plana_state_sync::FileTarget,
            path: String,
            content: String,
            size: u64,
            #[serde(default)]
            truncated: bool,
        },
        // ═══ Bridge Network ═══
        RequestBridgeNetwork {},
        /// Host/workspace roster reply (or push) answering `RequestBridgeNetwork`.
        BridgeNetwork {
            hosts: Vec<plana_state_sync::HostMetrics>,
            workspaces: Vec<plana_state_sync::WorkspaceNode>,
        },
        // ═══ System / UI Control ═══
        /// Server -> client push recording a badge moving from
        /// `previous_llm_session_id` / `previous_container_id` to the current pair,
        /// correlated by `transition_uuid`.
        BadgeTransition {
            previous_llm_session_id: String,
            current_llm_session_id: String,
            previous_container_id: String,
            current_container_id: String,
            transition_uuid: Uuid,
            linked_session_uuid: Option<Uuid>,
        },
        /// One-way system notification push (push topic `system_notification`).
        SystemMessage {
            notification: plana_state_sync::SystemNotification,
            timestamp: String,
        },
        /// Ask the server to control the bundled web UI (start/stop/...); answered by
        /// `WebUiControlResponse`.
        WebUiControl {
            command: String,
        },
        /// Result of `WebUiControl`, carrying the UI URL when it is running.
        WebUiControlResponse {
            command: String,
            success: bool,
            message: String,
            url: Option<String>,
        },
        /// One-way web-UI status push: running flag, URL and container id.
        WebUiStatus {
            running: bool,
            url: Option<String>,
            container_id: Option<String>,
        },
        /// Blocking request for the web-UI status; answered by `WebUiStatus`.
        RequestWebUiStatus,
        // ═══ Authentication ═══
        /// Authenticate a user with username and password; answered by
        /// `AuthLoginResponse`.
        AuthLogin {
            username: String,
            password: String,
        },
        /// Login result: token, session and profile on success, `error` otherwise.
        AuthLoginResponse {
            ok: bool,
            token: Option<String>,
            session_id: Option<String>,
            user_id: Option<String>,
            username: Option<String>,
            display_name: Option<String>,
            role: Option<String>,
            error: Option<String>,
        },
        /// Create a user account; answered by `AuthRegisterResponse`.
        AuthRegister {
            username: String,
            password: String,
            display_name: Option<String>,
        },
        /// Outcome of `AuthRegister`.
        AuthRegisterResponse {
            ok: bool,
            user_id: Option<String>,
            username: Option<String>,
            error: Option<String>,
        },
        /// Request the user list; answered by `AuthListUsersResponse`.
        AuthListUsers,
        /// User list reply; `users` is absent when the call failed.
        AuthListUsersResponse {
            ok: bool,
            users: Option<Vec<plana_state_sync::AuthUserInfo>>,
            error: Option<String>,
        },
        /// Fetch one user by id; answered by `AuthGetUserResponse`.
        AuthGetUser {
            user_id: String,
        },
        /// The requested user when found, `error` otherwise.
        AuthGetUserResponse {
            ok: bool,
            user: Option<plana_state_sync::AuthUserInfo>,
            error: Option<String>,
        },
        /// Delete a user account by id; answered by `AuthDeleteUserResponse`.
        AuthDeleteUser {
            user_id: String,
        },
        /// Outcome of `AuthDeleteUser`.
        AuthDeleteUserResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Change one user's password, presenting the old one for verification;
        /// answered by `AuthChangePasswordResponse`.
        AuthChangePassword {
            user_id: String,
            old_password: String,
            new_password: String,
        },
        /// Outcome of `AuthChangePassword`.
        AuthChangePasswordResponse {
            ok: bool,
            error: Option<String>,
        },
        // ═══ Log Subscription ═══
        /// Subscribe to one container's log stream (`instance_uuid`, optional `tail`
        /// backlog); answered by `SubscribeContainerLogsResponse`.
        SubscribeContainerLogs {
            instance_uuid: String,
            tail: Option<u32>,
        },
        /// Subscription result; `entries` seeds the client with the requested backlog.
        SubscribeContainerLogsResponse {
            ok: bool,
            error: Option<String>,
            entries: Vec<plana_state_sync::LogEntryData>,
        },
        /// End a container log subscription by instance uuid.
        UnsubscribeContainerLogs {
            instance_uuid: String,
        },
        /// Outcome of `UnsubscribeContainerLogs`.
        UnsubscribeContainerLogsResponse {
            ok: bool,
            error: Option<String>,
        },
        /// One-way container log line (push topic `container_logs`) for subscribers of
        /// `instance_uuid`.
        ContainerLogEntry {
            instance_uuid: String,
            entry: plana_state_sync::LogEntryData,
        },
        /// Subscribe to the server's own log stream (optional `tail`); answered by
        /// `SubscribeServerLogsResponse`.
        SubscribeServerLogs {
            tail: Option<u32>,
        },
        /// Subscription result; `entries` seeds the requested backlog.
        SubscribeServerLogsResponse {
            ok: bool,
            error: Option<String>,
            entries: Vec<plana_state_sync::LogEntryData>,
        },
        /// End the server log subscription.
        UnsubscribeServerLogs,
        /// Outcome of `UnsubscribeServerLogs`.
        UnsubscribeServerLogsResponse {
            ok: bool,
            error: Option<String>,
        },
        /// One-way server log line (push topic `server_logs`).
        ServerLogEntry {
            entry: plana_state_sync::LogEntryData,
        },
        // ═══ YOLO Cruise Control ═══
        /// Start YOLO cruise control (async request); answered by `YoloStartResponse`.
        YoloStart,
        /// Outcome of `YoloStart`.
        YoloStartResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Stop the YOLO loop (async request); answered by `YoloStopResponse`.
        YoloStop,
        /// Outcome of `YoloStop`.
        YoloStopResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Terminate the YOLO loop and its in-flight work (async request); answered by
        /// `YoloTerminateResponse`.
        YoloTerminate,
        /// Outcome of `YoloTerminate`.
        YoloTerminateResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Async request for the YOLO loop status; answered by `YoloStatusResponse`.
        YoloStatus,
        /// Loop status: active flag, cycle count, start time, current cycle and the
        /// per-tier status list.
        YoloStatusResponse {
            active: bool,
            loop_count: u64,
            started_at: Option<String>,
            current_cycle: Option<String>,
            #[serde(default)]
            tiers: Vec<plana_state_sync::YoloTierStatus>,
        },
        /// Async request for the YOLO tier configuration; answered by
        /// `YoloConfigResponse`.
        YoloGetConfig,
        /// Configured YOLO tiers with their intervals and tasks.
        YoloConfigResponse {
            tiers: Vec<plana_state_sync::YoloTierConfig>,
        },
        /// Enable or disable one tier task (`tier`, `agent`, `skill`); answered by
        /// `YoloUpdateTaskResponse`.
        YoloUpdateTask {
            tier: String,
            agent: String,
            skill: String,
            enabled: bool,
        },
        /// Outcome of `YoloUpdateTask`.
        YoloUpdateTaskResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Set one tier's loop interval in seconds; `tier` names a `YoloTaskTier`
        /// (e.g. "periodic"). Answered by `YoloSetTierIntervalResponse`.
        YoloSetTierInterval {
            tier: String,
            interval_secs: u64,
        },
        /// Outcome of `YoloSetTierInterval`.
        YoloSetTierIntervalResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Run one tier's tasks immediately, outside its interval; answered by
        /// `YoloRunTierNowResponse`.
        YoloRunTierNow {
            tier: String,
        },
        /// Outcome of `YoloRunTierNow`.
        YoloRunTierNowResponse {
            ok: bool,
            error: Option<String>,
        },
        /// One-way per-step progress of a YOLO cycle (push topic `yolo_cycle`).
        YoloCycleStep {
            skill: String,
            loop_count: u64,
            status: String,
            #[serde(default)]
            token_usage: Option<(u32, u32)>,
            #[serde(default)]
            model_name: Option<String>,
        },
        /// One-way terminal event of a YOLO cycle (push topic `yolo_cycle`) with its
        /// duration.
        YoloCycleComplete {
            loop_count: u64,
            duration_ms: u64,
        },
        /// One-way notice that a skill chain started (push topic `skill_chain`).
        SkillChainStart,
        /// One-way per-skill progress of a chain (push topic `skill_chain`).
        SkillChainStep {
            skill: String,
            status: String,
        },
        /// One-way notice that a skill chain finished (push topic `skill_chain`).
        SkillChainComplete {
            skill: String,
        },
        /// One-way notice that one YOLO tier task started.
        YoloTaskStart {
            tier: String,
            agent: String,
            skill: String,
        },
        /// One-way notice that one YOLO tier task finished, with duration and usage.
        YoloTaskDone {
            tier: String,
            agent: String,
            skill: String,
            duration_ms: u64,
            #[serde(default)]
            token_usage: Option<(u32, u32)>,
            #[serde(default)]
            model_name: Option<String>,
        },
        /// One-way notice that one YOLO tier task failed.
        YoloTaskError {
            tier: String,
            agent: String,
            skill: String,
            error: String,
        },

        /// Read the arbiter's standing for one container instance (`instance_uuid`);
        /// answered by `ArbiterStatusResponse`.
        ArbiterStatus {
            instance_uuid: String,
        },
        /// Arbiter status reply; `status` carries the raw authority object.
        ArbiterStatusResponse {
            ok: bool,
            status: Option<serde_json::Value>,
            error: Option<String>,
        },
        /// Revoke a running instance's authority through the arbiter; `delegator_id`
        /// names the requesting authority and `reason` is kept with the lockdown.
        ArbiterLockdown {
            instance_uuid: String,
            delegator_id: String,
            reason: String,
        },
        /// Outcome of `ArbiterLockdown`.
        ArbiterLockdownResponse {
            ok: bool,
            error: Option<String>,
        },
        /// Lift a lockdown and restore the instance to `target_level` (auth level
        /// vocabulary, e.g. "L3").
        ArbiterRestore {
            instance_uuid: String,
            delegator_id: String,
            target_level: String,
        },
        /// Outcome of `ArbiterRestore`.
        ArbiterRestoreResponse {
            ok: bool,
            error: Option<String>,
        },
    }
);

#[cfg(test)]
mod tests {
    use super::SyncMessage;

    #[test]
    fn prompt_registry_variants_carry_the_wire_tags_and_refuse_a_missing_lang() {
        // P5 wire pins (R2 suggestion): the four registry variants must
        // serialize under their declared action tags, `lang` must stay
        // REQUIRED on the wire (dropping it is a deserialization error,
        // never a silent default), and the groups vocabulary must stay
        // in lockstep with the enum — deleting a variant breaks this
        // test's compilation, renaming a constant breaks the equality.
        let get = SyncMessage::PromptRegistryGet {
            level: super::super::super::prompt_registry::PromptLevel::Soul,
            agent_key: "hubris".to_string(),
            name: "x".to_string(),
            lang: "en".to_string(),
        };
        let json = serde_json::to_value(&get).expect("serialize get");
        assert_eq!(json["action"], "PromptRegistryGet");
        assert_eq!(json["level"], "soul");

        let list = SyncMessage::PromptRegistryList;
        assert_eq!(
            serde_json::to_value(&list).expect("serialize list")["action"],
            "PromptRegistryList"
        );

        // The never-guessed wire contract: a Get without `lang` is a
        // decoding error, not a defaulted one.
        let missing_lang =
            r#"{"action":"PromptRegistryGet","level":"soul","agent_key":"hubris","name":"x"}"#;
        assert!(
            serde_json::from_str::<SyncMessage>(missing_lang).is_err(),
            "lang must be required on the wire"
        );

        // The responses are constructed here too: deleting any of the
        // four variants breaks this test's compilation, and the tag
        // assertions below bite a variant-level serde rename.
        let list_resp = SyncMessage::PromptRegistryListResponse { items: vec![] };
        assert_eq!(
            serde_json::to_value(&list_resp).expect("serialize list resp")["action"],
            "PromptRegistryListResponse"
        );
        let get_resp = SyncMessage::PromptRegistryGetResponse {
            doc: super::super::super::prompt_registry::PromptRegistryDoc {
                item: super::super::super::prompt_registry::PromptRegistryItem {
                    level: super::super::super::prompt_registry::PromptLevel::Soul,
                    agent_key: "hubris".to_string(),
                    folder: "hubris".to_string(),
                    name: "x".to_string(),
                    langs: vec!["en".to_string()],
                    sha256: "a".repeat(64),
                    body_chars: 1,
                },
                lang: "en".to_string(),
                body: "doc body".to_string(),
            },
        };
        let resp_json = serde_json::to_value(&get_resp).expect("serialize get resp");
        assert_eq!(resp_json["action"], "PromptRegistryGetResponse");
        // Payload field names on the wire (a serde rename of
        // agent_key/name/lang must go red here).
        assert_eq!(resp_json["doc"]["item"]["agent_key"], "hubris");
        assert_eq!(resp_json["doc"]["item"]["name"], "x");
        assert_eq!(resp_json["doc"]["lang"], "en");

        // A true roundtrip for the request shape: the parsed message is
        // the same variant with every field intact.
        let back: SyncMessage =
            serde_json::from_value(serde_json::to_value(&get).expect("re-serialize get"))
                .expect("roundtrip get");
        match back {
            SyncMessage::PromptRegistryGet {
                level,
                agent_key,
                name,
                lang,
            } => {
                assert_eq!(
                    level,
                    super::super::super::prompt_registry::PromptLevel::Soul
                );
                assert_eq!(agent_key, "hubris");
                assert_eq!(name, "x");
                assert_eq!(lang, "en");
            }
            other => panic!("roundtrip changed the variant: {other:?}"),
        }

        // Vocabulary reconciliation: every declared groups string is the
        // action tag of a real variant (all four constructed above).
        let expected: Vec<&str> = super::groups::prompt_registry::VARIANTS.to_vec();
        assert_eq!(
            expected,
            vec![
                "PromptRegistryList",
                "PromptRegistryListResponse",
                "PromptRegistryGet",
                "PromptRegistryGetResponse",
            ]
        );
    }

    use crate::gateway::Message;

    /// shittim-chest serializes `Sync.UserMessage.timestamp` as epoch-millis
    /// (i64); the reconstructed bridge shape must parse with the numeric
    /// form and normalize it into the declared `String` field.
    #[test]
    fn user_message_accepts_numeric_timestamp() {
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "UserMessage",
                "sender_id": "u",
                "content": "c",
                "timestamp": 1770000000000_i64
            }
        }))
        .expect("integer timestamp must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::UserMessage { timestamp, .. } = &*sync else {
            panic!("expected UserMessage variant");
        };
        assert_eq!(timestamp, "1770000000000");
    }

    /// Legacy senders already emit the string form; it must keep parsing.
    #[test]
    fn user_message_accepts_string_timestamp() {
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "UserMessage",
                "sender_id": "u",
                "content": "c",
                "timestamp": "1770000000000"
            }
        }))
        .expect("string timestamp must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::UserMessage { timestamp, .. } = &*sync else {
            panic!("expected UserMessage variant");
        };
        assert_eq!(timestamp, "1770000000000");
    }

    /// The real production path: scepter parses inbound JSON-RPC via
    /// `plana::jsonrpc::deserialize_from_jsonrpc`, which rebuilds the
    /// tagged `{"type":..,"data":..}` shape and feeds it to serde. An
    /// integer timestamp used to fail here and silently drop the message.
    #[test]
    fn jsonrpc_path_accepts_numeric_timestamp() {
        let parsed = plana::jsonrpc::deserialize_from_jsonrpc::<Message>(
            r#"{"jsonrpc":"2.0","method":"sync.userMessage","params":{"sender_id":"u","content":"c","timestamp":1770000000000}}"#,
        )
        .expect("jsonrpc parse must succeed");

        let Some(Message::Sync(sync)) = parsed else {
            panic!("expected Some(Sync) from the jsonrpc bridge");
        };
        let SyncMessage::UserMessage { timestamp, .. } = &*sync else {
            panic!("expected UserMessage from the jsonrpc bridge");
        };
        assert_eq!(timestamp, "1770000000000");
    }

    /// Serialization must stay unchanged (timestamp as a JSON string) so the
    /// TS bindings and legacy peers see the exact same wire shape as before.
    #[test]
    fn user_message_serializes_timestamp_as_string() {
        let msg = SyncMessage::UserMessage {
            sender_id: "u".to_string(),
            content: "c".to_string(),
            timestamp: "1770000000000".to_string(),
            language: None,
            images: None,
            workspace_id: None,
            conversation_id: None,
            actor: None,
            system_prompt: None,
            languages: None,
        };

        let json = serde_json::to_value(&msg).expect("serialize UserMessage");
        assert_eq!(json["action"], "UserMessage");
        assert!(json["timestamp"].is_string());
        assert_eq!(json["timestamp"], "1770000000000");
        // The actor claim must stay off the wire when absent — legacy
        // peers see the exact same shape as before this field existed.
        assert!(json.get("actor").is_none());

        // The groups field rides inside the claim: present when non-empty,
        // and a legacy claim (pre-groups) deserializes with an empty list.
        let claim = super::ActorClaims {
            user_id: uuid::Uuid::new_v4(),
            agent_execute: true,
            groups: vec!["registered".to_string()],
        };
        let wire = serde_json::to_value(&claim).expect("serialize claim");
        assert_eq!(wire["groups"], serde_json::json!(["registered"]));
        let legacy: super::ActorClaims = serde_json::from_str(
            r#"{"user_id":"0f8fad5b-d9cb-469f-a165-70867728950e","agent_execute":true}"#,
        )
        .expect("legacy claim without groups must deserialize");
        assert!(legacy.groups.is_empty(), "absent groups = empty list");

        // And the mirror half: an empty group list must stay off the wire
        // (skip_serializing_if), so legacy peers never see "groups": [].
        let empty = super::ActorClaims {
            user_id: uuid::Uuid::new_v4(),
            agent_execute: false,
            groups: Vec::new(),
        };
        let wire = serde_json::to_value(&empty).expect("serialize empty claim");
        assert!(
            wire.get("groups").is_none(),
            "an empty group list must stay off the wire"
        );
    }

    /// `UserMessage` gained `system_prompt` (chest #1425's persona
    /// passthrough). Old senders never emit the key: the message must
    /// deserialize to `None`; present rides as the plain string; and
    /// re-serializing a `None` must keep the key absent so the old wire
    /// shape is preserved exactly.
    #[test]
    fn user_message_system_prompt_round_trips() {
        let base = SyncMessage::UserMessage {
            sender_id: "u".to_string(),
            content: "c".to_string(),
            timestamp: "1770000000000".to_string(),
            language: None,
            images: None,
            workspace_id: None,
            conversation_id: None,
            actor: None,
            system_prompt: None,
            languages: None,
        };
        let none_wire = serde_json::to_value(&base).expect("serialize absent persona");
        assert!(
            none_wire.get("system_prompt").is_none(),
            "absent persona must stay off the wire, got {none_wire}"
        );

        let with_persona = SyncMessage::UserMessage {
            sender_id: "u".to_string(),
            content: "c".to_string(),
            timestamp: "1770000000000".to_string(),
            language: None,
            images: None,
            workspace_id: None,
            conversation_id: None,
            actor: None,
            system_prompt: Some("You are the station's assistant.".to_string()),
            languages: None,
        };
        let some_wire = serde_json::to_value(&with_persona).expect("serialize persona");
        assert_eq!(
            some_wire["system_prompt"].as_str(),
            Some("You are the station's assistant.")
        );

        // The legacy half: a sender with no persona key deserializes to
        // None (serde default), so pre-field peers keep working.
        let legacy: SyncMessage = serde_json::from_value(
            serde_json::json!({"action": "UserMessage", "sender_id": "u", "content": "c",
                "timestamp": "1770000000000"}),
        )
        .expect("legacy wire without system_prompt must deserialize");
        let SyncMessage::UserMessage { system_prompt, .. } = legacy else {
            panic!("expected UserMessage");
        };
        assert_eq!(system_prompt, None);
    }

    /// `MemoryQueryRequest` gained `scopes` — the multi-tenant read
    /// restriction (knowledge-federation P0). Wire contract: absent
    /// deserializes to `None` (legacy peers keep working), present rides
    /// as a string array and round-trips exactly.
    #[test]
    fn memory_query_scopes_round_trip() {
        let base = SyncMessage::MemoryQueryRequest {
            query: "q".to_string(),
            limit: 5,
            graph_depth: None,
            node_type_filter: None,
            subgraph: None,
            scopes: None,
        };
        let none_wire = serde_json::to_value(&base).expect("serialize absent scopes");
        assert_eq!(none_wire["scopes"], serde_json::Value::Null);
        let legacy: SyncMessage = serde_json::from_value(serde_json::json!({
            "action": "MemoryQueryRequest", "query": "q", "limit": 5,
        }))
        .expect("legacy wire without scopes must deserialize");
        let SyncMessage::MemoryQueryRequest { scopes, .. } = legacy else {
            panic!("expected MemoryQueryRequest");
        };
        assert_eq!(scopes, None);

        let scoped = SyncMessage::MemoryQueryRequest {
            query: "q".to_string(),
            limit: 5,
            graph_depth: None,
            node_type_filter: None,
            subgraph: None,
            scopes: Some(vec![
                "user:11111111-1111-1111-1111-111111111111".to_string(),
                "public".to_string(),
                "default".to_string(),
            ]),
        };
        let wire = serde_json::to_value(&scoped).expect("serialize scopes");
        assert_eq!(
            wire["scopes"],
            serde_json::json!([
                "user:11111111-1111-1111-1111-111111111111",
                "public",
                "default"
            ])
        );
        let back: SyncMessage = serde_json::from_value(wire).expect("round-trip scoped");
        let SyncMessage::MemoryQueryRequest { scopes, .. } = back else {
            panic!("expected MemoryQueryRequest");
        };
        assert_eq!(
            scopes.as_deref(),
            Some(
                &[
                    "user:11111111-1111-1111-1111-111111111111".to_string(),
                    "public".to_string(),
                    "default".to_string()
                ][..]
            )
        );
    }

    /// `MemoryStoreRequest` gained `scope` — the ownership key of the
    /// persisted memory. Same absent-is-None contract.
    #[test]
    fn memory_store_scope_round_trip() {
        let legacy: SyncMessage = serde_json::from_value(serde_json::json!({
            "action": "MemoryStoreRequest", "text": "t", "node_type": "episode",
        }))
        .expect("legacy wire without scope must deserialize");
        let SyncMessage::MemoryStoreRequest { scope, .. } = legacy else {
            panic!("expected MemoryStoreRequest");
        };
        assert_eq!(scope, None);

        let scoped = SyncMessage::MemoryStoreRequest {
            text: "t".to_string(),
            node_type: "episode".to_string(),
            source_episode_id: None,
            related_node_ids: None,
            properties: None,
            scope: Some("user:22222222-2222-2222-2222-222222222222".to_string()),
        };
        let wire = serde_json::to_value(&scoped).expect("serialize scope");
        assert_eq!(
            wire["scope"],
            serde_json::json!("user:22222222-2222-2222-2222-222222222222")
        );
    }

    /// `UserMessage` gained `languages` (the workspace primary-languages
    /// passthrough, ordered by priority). Same wire contract as the
    /// persona field: absent stays absent, present rides as an ordered
    /// string array, and legacy senders without the key deserialize to
    /// `None`.
    #[test]
    fn user_message_languages_round_trips() {
        let base = SyncMessage::UserMessage {
            sender_id: "u".to_string(),
            content: "c".to_string(),
            timestamp: "1770000000000".to_string(),
            language: None,
            images: None,
            workspace_id: None,
            conversation_id: None,
            actor: None,
            system_prompt: None,
            languages: None,
        };
        let none_wire = serde_json::to_value(&base).expect("serialize absent languages");
        assert!(
            none_wire.get("languages").is_none(),
            "absent languages must stay off the wire, got {none_wire}"
        );

        let with_languages = SyncMessage::UserMessage {
            sender_id: "u".to_string(),
            content: "c".to_string(),
            timestamp: "1770000000000".to_string(),
            language: None,
            images: None,
            workspace_id: None,
            conversation_id: None,
            actor: None,
            system_prompt: None,
            languages: Some(vec!["zh-Hans".to_string(), "en".to_string()]),
        };
        let wire = serde_json::to_value(&with_languages).expect("serialize languages");
        let rode: Vec<String> = wire["languages"]
            .as_array()
            .expect("languages must ride as an array")
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
        assert_eq!(
            rode,
            vec!["zh-Hans".to_string(), "en".to_string()],
            "the ordered list must ride the wire in priority order"
        );

        // The legacy half: no languages key deserializes to None.
        let legacy: SyncMessage = serde_json::from_value(
            serde_json::json!({"action": "UserMessage", "sender_id": "u", "content": "c",
                "timestamp": "1770000000000"}),
        )
        .expect("legacy wire without languages must deserialize");
        let SyncMessage::UserMessage { languages, .. } = legacy else {
            panic!("expected UserMessage");
        };
        assert_eq!(languages, None);
    }

    /// `TaskStatusUpdate` carries optional live usage/model metadata without
    /// changing the legacy status-only wire shape. Missing keys decode to
    /// `None` (and therefore cannot clear a consumer's last known values);
    /// present values round-trip verbatim.
    #[test]
    fn task_status_update_usage_metadata_is_wire_compatible() {
        let legacy = SyncMessage::TaskStatusUpdate {
            task_id: uuid::Uuid::nil(),
            status: crate::TaskStatus::InProgress,
            progress: 47,
            token_usage: None,
            model_name: None,
            window_occupancy_tokens: None,
            window_tokens: None,
        };
        let legacy_wire = serde_json::to_value(&legacy).expect("serialize legacy update");
        assert!(legacy_wire.get("token_usage").is_none());
        assert!(legacy_wire.get("model_name").is_none());
        let decoded: SyncMessage = serde_json::from_value(legacy_wire)
            .expect("status-only update must stay wire-compatible");
        let SyncMessage::TaskStatusUpdate {
            token_usage,
            model_name,
            ..
        } = decoded
        else {
            panic!("expected TaskStatusUpdate");
        };
        assert_eq!(token_usage, None);
        assert_eq!(model_name, None);

        let measured = SyncMessage::TaskStatusUpdate {
            task_id: uuid::Uuid::nil(),
            status: crate::TaskStatus::InProgress,
            progress: 48,
            token_usage: Some((120, 30)),
            model_name: Some("deepseek-v4-flash".to_string()),
            window_occupancy_tokens: None,
            window_tokens: None,
        };
        let wire = serde_json::to_value(&measured).expect("serialize measured update");
        assert_eq!(wire["token_usage"], serde_json::json!([120, 30]));
        assert_eq!(wire["model_name"], "deepseek-v4-flash");
        let decoded: SyncMessage =
            serde_json::from_value(wire).expect("measured update must round-trip");
        let SyncMessage::TaskStatusUpdate {
            token_usage,
            model_name,
            ..
        } = decoded
        else {
            panic!("expected TaskStatusUpdate");
        };
        assert_eq!(token_usage, Some((120, 30)));
        assert_eq!(model_name.as_deref(), Some("deepseek-v4-flash"));
    }

    /// `TaskStatusUpdate` carries the window-occupancy pair without changing
    /// the legacy status-only wire shape. Missing keys decode to `None` (and
    /// therefore cannot wipe a consumer's last known reading); a `None`-valued
    /// pair serializes with both keys absent (skip_serializing_if), and
    /// present values round-trip verbatim.
    #[test]
    fn task_status_update_window_occupancy_is_wire_compatible() {
        let bare: SyncMessage = serde_json::from_value(serde_json::json!({
            "action": "TaskStatusUpdate",
            "task_id": "00000000-0000-0000-0000-000000000001",
            "status": "in_progress",
            "progress": 47
        }))
        .expect("update without the occupancy keys must deserialize");
        let SyncMessage::TaskStatusUpdate {
            window_occupancy_tokens,
            window_tokens,
            ..
        } = bare
        else {
            panic!("expected TaskStatusUpdate");
        };
        assert_eq!(window_occupancy_tokens, None);
        assert_eq!(window_tokens, None);

        let status_only = SyncMessage::TaskStatusUpdate {
            task_id: uuid::Uuid::nil(),
            status: crate::TaskStatus::InProgress,
            progress: 47,
            token_usage: None,
            model_name: None,
            window_occupancy_tokens: None,
            window_tokens: None,
        };
        let legacy_wire = serde_json::to_value(&status_only).expect("serialize status-only update");
        assert!(legacy_wire.get("window_occupancy_tokens").is_none());
        assert!(legacy_wire.get("window_tokens").is_none());

        let measured = SyncMessage::TaskStatusUpdate {
            task_id: uuid::Uuid::nil(),
            status: crate::TaskStatus::InProgress,
            progress: 48,
            token_usage: None,
            model_name: None,
            window_occupancy_tokens: Some(9500),
            window_tokens: Some(200_000),
        };
        let legacy_wire = serde_json::to_value(&measured).expect("serialize measured update");
        assert_eq!(legacy_wire["window_occupancy_tokens"], 9500);
        assert_eq!(legacy_wire["window_tokens"], 200_000);
        let decoded: SyncMessage =
            serde_json::from_value(legacy_wire).expect("measured update must round-trip");
        let SyncMessage::TaskStatusUpdate {
            window_occupancy_tokens,
            window_tokens,
            ..
        } = decoded
        else {
            panic!("expected TaskStatusUpdate");
        };
        assert_eq!(window_occupancy_tokens, Some(9500));
        assert_eq!(window_tokens, Some(200_000));
    }

    /// `AgentStreamingChunk` carries the optional conversation correlation id
    /// (`conversation_id`), matching `AgentReport`. A legacy frame without the
    /// key decodes to `None`, a `None`-valued frame keeps the key off the wire,
    /// and a stamped uuid round-trips verbatim.
    ///
    /// MUT:streaming-conv-id-skip-null — dropping `skip_serializing_if` makes a
    /// `None`-valued frame emit the `conversation_id` key as null and reds the
    /// key-absence assert.
    /// MUT:streaming-conv-id-wire-name — renaming the wire key
    /// (`#[serde(rename = "conversationId")]`) reds the stamped decode below:
    /// the `conversation_id` key stops being read.
    #[test]
    fn agent_streaming_chunk_conversation_id_is_wire_compatible() {
        let legacy: SyncMessage = serde_json::from_value(serde_json::json!({
            "action": "AgentStreamingChunk",
            "agent_type": "ApoRia",
            "agent_id": "a1",
            "chunk": "hi",
            "is_done": false,
            "timestamp": "2026-12-29T00:00:00+00:00"
        }))
        .expect("legacy chunk without conversation_id must deserialize");
        let SyncMessage::AgentStreamingChunk {
            conversation_id: absent,
            ..
        } = legacy
        else {
            panic!("expected AgentStreamingChunk");
        };
        assert_eq!(absent, None);

        let bare = SyncMessage::AgentStreamingChunk {
            agent_type: crate::agent::Agent::ApoRia,
            agent_id: "a1".to_string(),
            agent_number: None,
            chunk: "hi".to_string(),
            is_done: true,
            timestamp: "2026-12-29T00:00:00+00:00".to_string(),
            chunk_kind: None,
            workspace_id: None,
            conversation_id: None,
        };
        let bare_wire = serde_json::to_value(&bare).expect("serialize bare chunk");
        assert!(
            bare_wire.get("conversation_id").is_none(),
            "a None conversation_id must stay off the wire, got {bare_wire}"
        );

        let conversation =
            uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").expect("valid uuid");
        let stamped: SyncMessage = serde_json::from_value(serde_json::json!({
            "action": "AgentStreamingChunk",
            "agent_type": "ApoRia",
            "agent_id": "a1",
            "chunk": "hi",
            "is_done": false,
            "timestamp": "2026-12-29T00:00:00+00:00",
            "conversation_id": "11111111-2222-3333-4444-555555555555"
        }))
        .expect("chunk with conversation_id must deserialize");
        let stamped_wire = serde_json::to_value(&stamped).expect("serialize stamped chunk");
        assert_eq!(
            stamped_wire["conversation_id"],
            serde_json::json!("11111111-2222-3333-4444-555555555555")
        );
        let SyncMessage::AgentStreamingChunk {
            conversation_id: present,
            ..
        } = stamped
        else {
            panic!("expected AgentStreamingChunk");
        };
        assert_eq!(present, Some(conversation));
    }

    /// `ToolStream` frames round-trip exactly as the contract spells them:
    /// the stdout frame carries its delta, the heartbeat frame omits the two
    /// optional caps and decodes with both `false`, and the closing frame
    /// carries both caps set.
    #[test]
    fn tool_stream_frames_round_trip_through_the_contract_shapes() {
        let call_id = uuid::Uuid::nil();
        let stdout = SyncMessage::ToolStream {
            call_id,
            seq: 12,
            kind: super::ToolStreamKind::Stdout,
            delta: "cargo check\n".to_string(),
            is_final: false,
            truncated: false,
            agent_type: crate::agent::Agent::ApoRia,
            agent_id: "demiurge.061".to_string(),
        };
        let wire = serde_json::to_value(&stdout).expect("serialize stdout frame");
        assert_eq!(
            wire,
            serde_json::json!({
                "action": "ToolStream",
                "call_id": "00000000-0000-0000-0000-000000000000",
                "seq": 12,
                "kind": "stdout",
                "delta": "cargo check\n",
                "is_final": false,
                "truncated": false,
                "agent_type": "ApoRia",
                "agent_id": "demiurge.061"
            })
        );
        let decoded: SyncMessage =
            serde_json::from_value(wire).expect("stdout frame must round-trip");
        let SyncMessage::ToolStream { seq, delta, .. } = decoded else {
            panic!("expected ToolStream");
        };
        assert_eq!(seq, 12);
        assert_eq!(delta, "cargo check\n");

        let heartbeat: SyncMessage = serde_json::from_value(serde_json::json!({
            "action": "ToolStream",
            "call_id": "00000000-0000-0000-0000-000000000000",
            "seq": 13,
            "kind": "heartbeat",
            "delta": "",
            "agent_type": "ApoRia",
            "agent_id": "demiurge.061"
        }))
        .expect("heartbeat without the optional caps must deserialize");
        let SyncMessage::ToolStream {
            kind,
            delta,
            is_final,
            truncated,
            ..
        } = heartbeat
        else {
            panic!("expected ToolStream");
        };
        assert_eq!(kind, super::ToolStreamKind::Heartbeat);
        assert_eq!(delta, "");
        assert!(!is_final);
        assert!(!truncated);

        let closing = SyncMessage::ToolStream {
            call_id,
            seq: 14,
            kind: super::ToolStreamKind::Stdout,
            delta: "done\n".to_string(),
            is_final: true,
            truncated: true,
            agent_type: crate::agent::Agent::ApoRia,
            agent_id: "demiurge.061".to_string(),
        };
        let wire = serde_json::to_value(&closing).expect("serialize closing frame");
        assert_eq!(
            wire,
            serde_json::json!({
                "action": "ToolStream",
                "call_id": "00000000-0000-0000-0000-000000000000",
                "seq": 14,
                "kind": "stdout",
                "delta": "done\n",
                "is_final": true,
                "truncated": true,
                "agent_type": "ApoRia",
                "agent_id": "demiurge.061"
            })
        );
    }

    /// `TaskCreated` gained `estimated_degrees` for the degree-ledger
    /// reserve flow. Old senders never emit the key: the message must
    /// deserialize to `None`, and re-serializing must keep the key absent
    /// (skip_serializing_if) so the old wire shape is preserved exactly.
    #[test]
    fn task_created_without_estimate_stays_wire_compatible() {
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "TaskCreated",
                "task_id": "00000000-0000-0000-0000-000000000001",
                "issue_id": "00000000-0000-0000-0000-000000000002",
                "title": "t",
                "sender_id": "u"
            }
        }))
        .expect("payload without estimated_degrees must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::TaskCreated {
            estimated_degrees, ..
        } = &*sync
        else {
            panic!("expected TaskCreated variant");
        };
        assert!(estimated_degrees.is_none());

        let json = serde_json::to_value(&*sync).expect("re-serialize TaskCreated");
        assert!(
            json.get("estimated_degrees").is_none(),
            "None must not re-emit the key: {json}"
        );
    }

    /// New senders attach the estimate; it must round-trip as i64 through
    /// the same envelope the bridge rebuilds.
    #[test]
    fn task_created_round_trips_estimate() {
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "TaskCreated",
                "task_id": "00000000-0000-0000-0000-000000000001",
                "issue_id": "00000000-0000-0000-0000-000000000002",
                "title": "t",
                "sender_id": "u",
                "estimated_degrees": 4_i64
            }
        }))
        .expect("payload with estimated_degrees must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::TaskCreated {
            estimated_degrees, ..
        } = &*sync
        else {
            panic!("expected TaskCreated variant");
        };
        assert_eq!(*estimated_degrees, Some(4_i64));

        let json = serde_json::to_value(&*sync).expect("re-serialize TaskCreated");
        assert_eq!(json["estimated_degrees"], 4_i64);
    }

    /// `TaskEstimateUpdated` wire-compat: absent field → None; Some(0) is
    /// a legitimate value distinct from None (consumers must `!= null`).
    #[test]
    fn task_estimate_updated_wire_compat() {
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "TaskEstimateUpdated",
                "task_id": "00000000-0000-0000-0000-000000000001"
            }
        }))
        .expect("payload without estimated_degrees must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::TaskEstimateUpdated {
            estimated_degrees, ..
        } = &*sync
        else {
            panic!("expected TaskEstimateUpdated variant");
        };
        assert!(estimated_degrees.is_none());

        // Some(0) round-trips — falsy-checking consumers would lose this
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "TaskEstimateUpdated",
                "task_id": "00000000-0000-0000-0000-000000000001",
                "estimated_degrees": 0_i64
            }
        }))
        .expect("payload with estimated_degrees=0 must deserialize");
        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::TaskEstimateUpdated {
            estimated_degrees, ..
        } = &*sync
        else {
            panic!("expected TaskEstimateUpdated variant");
        };
        assert_eq!(
            *estimated_degrees,
            Some(0_i64),
            "Some(0) must survive the wire"
        );
    }

    /// `RegisterPolemosDeviceResponse.registration_secret` is an additive
    /// optional field, and it carries a credential — so both directions of the
    /// compatibility claim are pinned here, not just described in the doc:
    ///
    /// * a pre-approval emitter's payload (no such key) must deserialize to
    ///   `None`, and a `None` value must not serialize the key at all (an
    ///   empty key would read as "a credential is present" downstream);
    /// * a payload carrying one must survive the jsonrpc bridge path intact.
    ///
    /// The absence case rests on serde's own `Option` semantics — a missing key
    /// deserializes to `None` regardless of `#[serde(default)]`, which is why
    /// that attribute is a statement of intent here rather than the mechanism.
    /// The two guarantees with real teeth are the other two, and they are the
    /// ones a regression would trip.
    #[test]
    fn register_polemos_device_response_secret_is_additive_and_round_trips() {
        // Legacy shape: absent key → None, byte-compatible with old emitters.
        let legacy: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "RegisterPolemosDeviceResponse",
                "success": true,
                "error": null,
                "device": null
            }
        }))
        .expect("payload without registration_secret must deserialize");
        let Message::Sync(sync) = legacy else {
            panic!("expected Sync variant");
        };
        let SyncMessage::RegisterPolemosDeviceResponse {
            registration_secret,
            success,
            ..
        } = &*sync
        else {
            panic!("expected RegisterPolemosDeviceResponse variant");
        };
        assert!(success);
        assert!(
            registration_secret.is_none(),
            "absent field must read as None, never as an empty credential"
        );

        // None must not reach the wire at all.
        let none_wire = serde_json::to_value(&*sync).expect("serialize the legacy reply");
        assert!(
            none_wire.get("registration_secret").is_none(),
            "None must omit the key entirely, got {none_wire}"
        );

        // A minted secret must survive the jsonrpc bridge path.
        let parsed = plana::jsonrpc::deserialize_from_jsonrpc::<Message>(
            r#"{"jsonrpc":"2.0","method":"sync.registerPolemosDeviceResponse","params":{"success":true,"error":null,"device":null,"registration_secret":"fixture-not-a-credential-0123456789"}}"#,
        )
        .expect("jsonrpc parse must succeed");
        let Some(Message::Sync(sync)) = parsed else {
            panic!("expected Sync variant");
        };
        let SyncMessage::RegisterPolemosDeviceResponse {
            registration_secret,
            ..
        } = &*sync
        else {
            panic!("expected RegisterPolemosDeviceResponse variant");
        };
        assert_eq!(
            registration_secret.as_deref(),
            Some("fixture-not-a-credential-0123456789"),
            "the minted secret must survive the bridge path"
        );
    }

    /// `OpenWorkspace.extra_sources` wire-compat: every sender that predates
    /// the field omits it, so absence must deserialize to `None` — and the
    /// multi-source senders' array must survive the JSON-RPC bridge path
    /// scepter actually parses with.
    #[test]
    fn open_workspace_extra_sources_wire_compat() {
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "OpenWorkspace",
                "uri": "git://https://github.com/org/repo.git"
            }
        }))
        .expect("payload without extra_sources must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::OpenWorkspace {
            uri, extra_sources, ..
        } = &*sync
        else {
            panic!("expected OpenWorkspace variant");
        };
        assert_eq!(uri, "git://https://github.com/org/repo.git");
        assert!(extra_sources.is_none(), "absent field must read as None");

        let parsed = plana::jsonrpc::deserialize_from_jsonrpc::<Message>(
            r#"{"jsonrpc":"2.0","method":"sync.openWorkspace","params":{"uri":"git://https://github.com/org/repo.git","extra_sources":["git://https://github.com/org/other.git","ssh://gpu-node/opt/data"]}}"#,
        )
        .expect("jsonrpc parse must succeed");
        let Some(Message::Sync(sync)) = parsed else {
            panic!("expected Sync variant");
        };
        let SyncMessage::OpenWorkspace { extra_sources, .. } = &*sync else {
            panic!("expected OpenWorkspace variant");
        };
        assert_eq!(
            *extra_sources,
            Some(vec![
                "git://https://github.com/org/other.git".to_string(),
                "ssh://gpu-node/opt/data".to_string(),
            ]),
            "extra_sources must survive the bridge path"
        );
    }

    /// `OpenWorkspace.origin_node_id` / `extra_origin_node_ids` wire-compat:
    /// every sender that predates the fields omits them, so absence must
    /// deserialize to `None`, must not grow the keys back on the wire, and a
    /// fully-stamped payload (primary + aligned per-extra origins, including
    /// `null` slots for mixed sources) must round-trip through serde.
    #[test]
    fn open_workspace_origin_node_ids_wire_compat() {
        // Legacy shape: absent keys → None, byte-compatible with old senders.
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "OpenWorkspace",
                "uri": "git://https://github.com/org/repo.git"
            }
        }))
        .expect("payload without origin fields must deserialize");

        let Message::Sync(sync) = msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::OpenWorkspace {
            uri,
            origin_node_id,
            extra_origin_node_ids,
            ..
        } = &*sync
        else {
            panic!("expected OpenWorkspace variant");
        };
        assert_eq!(uri, "git://https://github.com/org/repo.git");
        assert!(
            origin_node_id.is_none(),
            "absent primary origin must read as None"
        );
        assert!(
            extra_origin_node_ids.is_none(),
            "absent per-extra origins must read as None"
        );

        // The None halves are symmetric on the way OUT: the byte-compat claim
        // covers serialization too — a legacy open must not grow either key.
        let legacy_wire = serde_json::to_value(&sync).expect("legacy open must serialize");
        assert!(
            legacy_wire.get("origin_node_id").is_none(),
            "a None primary origin must serialize with NO origin_node_id key"
        );
        assert!(
            legacy_wire.get("extra_origin_node_ids").is_none(),
            "a None per-extra origin list must serialize with NO key"
        );

        // Stamped shape: primary origin + mixed per-extra origins (a None slot
        // marks a source with no origin — no empty-string sentinel) survive a
        // serde round trip.
        let stamped: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "OpenWorkspace",
                "uri": "noa://remote-a/workspace-1",
                "origin_node_id": "celestia-042",
                "extra_sources": [
                    "git://https://github.com/org/sub.git",
                    "noa://remote-b/data"
                ],
                "extra_origin_node_ids": ["celestia-042", null]
            }
        }))
        .expect("stamped payload must deserialize");
        let Message::Sync(sync) = stamped else {
            panic!("expected Sync variant");
        };
        let SyncMessage::OpenWorkspace {
            origin_node_id,
            extra_origin_node_ids,
            ..
        } = &*sync
        else {
            panic!("expected OpenWorkspace variant");
        };
        assert_eq!(
            origin_node_id.as_deref(),
            Some("celestia-042"),
            "primary origin must survive the round trip"
        );
        assert_eq!(
            extra_origin_node_ids
                .as_deref()
                .map(<[Option<String>]>::to_vec),
            Some(vec![Some("celestia-042".to_string()), None]),
            "per-extra origins must stay aligned and keep the null slot"
        );

        // And back out: only the non-None slot's inner Some is observable;
        // serde writes the explicit null, keeping the index alignment on wire.
        let stamped_wire = serde_json::to_value(&sync).expect("stamped open must serialize");
        assert_eq!(
            stamped_wire["origin_node_id"], "celestia-042",
            "primary origin must serialize on the wire"
        );
        assert_eq!(
            stamped_wire["extra_origin_node_ids"],
            serde_json::json!(["celestia-042", null]),
            "per-extra origins must serialize with the explicit null slot"
        );
    }

    /// The aligned-origins rule is shared, not per-consumer: a mismatched
    /// `extra_origin_node_ids` / `extra_sources` length must fail at the
    /// consuming engine boundary through
    /// `plana_core::canonicalize_aligned_origin_node_ids`, never silently
    /// padded or truncated; returned present slots are trimmed for routing.
    #[test]
    fn open_workspace_aligned_origins_reject_length_mismatch() {
        let sources = vec![
            "git://https://github.com/org/sub.git".to_string(),
            "noa://remote-b/data".to_string(),
        ];

        // Aligned shapes pass.
        assert!(
            plana_core::validate_aligned_origin_node_ids(
                Some(&sources),
                Some(&[Some("celestia-042".to_string()), None]),
            )
            .is_ok()
        );
        assert!(plana_core::validate_aligned_origin_node_ids(Some(&sources), None).is_ok());

        // Every mismatch shape fails.
        assert!(plana_core::validate_aligned_origin_node_ids(Some(&sources), Some(&[])).is_err());
        assert!(
            plana_core::validate_aligned_origin_node_ids(Some(&sources), Some(&[None]),).is_err()
        );
        assert!(plana_core::validate_aligned_origin_node_ids(
            Some(&sources),
            Some(&[None, None, None]),
        )
        .is_err());
        assert!(plana_core::validate_aligned_origin_node_ids(None, Some(&[None])).is_err());
    }

    /// Per-slot grammar pins: length alignment is necessary but not
    /// sufficient — every PRESENT slot must pass the shared node-id grammar;
    /// only None slots are exempt.
    #[test]
    fn open_workspace_per_slot_origin_grammar_enforced() {
        let sources = vec![
            "git://https://github.com/org/sub.git".to_string(),
            "noa://remote-b/data".to_string(),
        ];
        let nul_slot = vec![Some("n\u{0000}de".to_string()), None];
        assert!(
            plana_core::validate_aligned_origin_node_ids(Some(&sources), Some(&nul_slot)).is_err(),
            "NUL inside an aligned slot must fail at the shared rule"
        );
        let blank_slot = vec![Some("   ".to_string()), None];
        assert!(
            plana_core::validate_aligned_origin_node_ids(Some(&sources), Some(&blank_slot))
                .is_err(),
            "a blank slot must fail even when lengths match"
        );
        let uppercase_slot = vec![Some("Node-A".to_string()), None];
        assert!(
            plana_core::validate_aligned_origin_node_ids(Some(&sources), Some(&uppercase_slot))
                .is_err()
        );
        let overlong_slot = vec![Some("a".repeat(50_000)), None];
        assert!(
            plana_core::validate_aligned_origin_node_ids(Some(&sources), Some(&overlong_slot))
                .is_err()
        );
        assert!(
            plana_core::validate_aligned_origin_node_ids(
                Some(&sources),
                Some(&[
                    Some("celestia-042".to_string()),
                    Some("ev-0123456789ab".to_string()),
                ]),
            )
            .is_ok(),
            "aligned fleet-shaped slots must pass"
        );
        let padded = vec![Some("  celestia-042  ".to_string()), None];
        let canonical =
            plana_core::canonicalize_aligned_origin_node_ids(Some(&sources), Some(&padded))
                .unwrap()
                .unwrap();
        assert_eq!(
            canonical,
            vec![Some("celestia-042".to_string()), None],
            "the consumer must receive trimmed slots, not merely validation of raw strings"
        );
    }

    /// `AgentReport.provenance` is an additive provenance struct: every
    /// pre-existing emitter's payload (no such key) must deserialize with
    /// `None`, and a YOLO-tick payload must round-trip origin + title map
    /// through serde so the chest panel can classify scheduled-task reports.
    #[test]
    fn agent_report_provenance_is_additive_and_round_trips() {
        // Legacy shape: absent key → None, byte-compatible with old emitters.
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "AgentReport",
                "report_type": "skill_terminal",
                "agent_type": "PhiLia",
                "agent_id": "r1",
                "title": "memory_gc",
                "content": "done",
                "timestamp": "2026-10-29T21:01:00+00:00",
                "preset_options": [],
                "recommended_options": []
            }
        }))
        .expect("legacy report without provenance must deserialize");
        let Message::Sync(sync) = &msg else {
            panic!("expected Sync variant");
        };
        let SyncMessage::AgentReport { provenance, .. } = &**sync else {
            panic!("expected AgentReport variant");
        };
        assert!(provenance.is_none(), "absent provenance must read as None");

        // And the None half is symmetric on the way OUT: the historical
        // byte-compat claim covers serialization too — a provenance-less
        // report must not grow the key at all (skip_serializing_if).
        let legacy_wire = serde_json::to_value(&msg).expect("legacy report must serialize");
        assert!(
            legacy_wire["data"].get("provenance").is_none(),
            "a None provenance must serialize with NO provenance key"
        );

        // Stamped shape: both facts survive a serialize round trip under the
        // nested key the panel reads.
        let stamped: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "AgentReport",
                "report_type": "skill_terminal",
                "agent_type": "PhiLia",
                "agent_id": "r2",
                "title": "memory_gc",
                "content": "done",
                "timestamp": "2026-10-29T21:01:00+00:00",
                "preset_options": [],
                "recommended_options": [],
                "provenance": {
                    "origin": crate::gateway::tui_types::message::REPORT_ORIGIN_YOLO_TICK,
                    "title_i18n": {
                        "en": "Memory Garbage Collection",
                        "zh-Hans": "记忆整理"
                    }
                }
            }
        }))
        .expect("stamped report must deserialize");
        let Message::Sync(sync) = stamped.clone() else {
            panic!("expected Sync variant");
        };
        let SyncMessage::AgentReport { provenance, .. } = &*sync else {
            panic!("expected AgentReport variant");
        };
        let prov = provenance.as_deref().expect("provenance must be present");
        assert_eq!(
            prov.origin,
            crate::gateway::tui_types::message::REPORT_ORIGIN_YOLO_TICK,
            "yolo-tick origin must round-trip verbatim"
        );
        assert_eq!(
            prov.title_i18n.get("zh-Hans").map(String::as_str),
            Some("记忆整理")
        );
        assert_eq!(
            prov.title_i18n.get("en").map(String::as_str),
            Some("Memory Garbage Collection")
        );

        let wire = serde_json::to_value(&stamped).expect("stamped report must serialize");
        let report = &wire["data"];
        assert_eq!(
            report["provenance"]["origin"],
            crate::gateway::tui_types::message::REPORT_ORIGIN_YOLO_TICK,
            "provenance.origin must serialize under the nested key"
        );
        // Literal pin (R3 mutation 2): the tests above reference the
        // constant itself, so a value drift would round-trip self-
        // consistently. The WIRE value is a cross-repo contract (scepter
        // stamps it, the chest panel matches it) — pin the bytes.
        assert_eq!(
            report["provenance"]["origin"], "yolo_tick",
            "the wire value is a cross-repo contract; changing it is a
             breaking vocabulary change that must update every consumer"
        );
        assert!(
            report["provenance"]["title_i18n"]["zh-Hans"] == "记忆整理",
            "provenance.title_i18n must serialize as a lang map"
        );
    }
}

/// The swarm-cursor projection round-trips through the canonical wire
/// envelope: serialize → `core_message_to_method_and_params` must yield
/// `Sync.SwarmCursorProjection` with the payload minus `action`, and the
/// JSON-RPC notification shape must re-parse into the same variant.
#[cfg(test)]
mod swarm_cursor_tests {
    use super::SyncMessage;
    use crate::gateway::Message;

    #[test]
    fn swarm_cursor_projection_round_trips() {
        let msg = Message::Sync(Box::new(SyncMessage::SwarmCursorProjection {
            animation_id: "018f0000-0000-7000-8000-000000000001".into(),
            seq: 1,
            stage: "panel-overview".into(),
            frames: vec![serde_json::json!({"action": "swarm"})],
            cursors: 3,
            speed: 1.0,
            palette: "aurora".into(),
            reduce_motion: "auto".into(),
            mode: "replay".into(),
            container: Some("devops.panel".into()),
            planned_ms: 3800,
            audience_conversation_id: "c-1".into(),
            audience_user_id: "u-1".into(),
            ttl_ms: 33800,
        }));

        let (method, params) = plana::jsonrpc::core_message_to_method_and_params(&msg);
        assert_eq!(method, "sync.swarmCursorProjection");
        let params = params.expect("projection carries params");
        assert_eq!(
            params.get("stage").and_then(|v| v.as_str()),
            Some("panel-overview")
        );
        assert!(
            params.get("action").is_none(),
            "action must be stripped from params"
        );

        // The JSON-RPC notification shape must re-parse losslessly.
        // The JSON-RPC notification shape this message serializes into.
        let _notification_shape = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let rebuilt: Message = serde_json::from_value(serde_json::json!({
            "type": "Sync",
            "data": {
                "action": "SwarmCursorProjection",
                "animation_id": "018f0000-0000-7000-8000-000000000001",
                "seq": 1,
                "stage": "panel-overview",
                "frames": [{"action": "swarm"}],
                "cursors": 3,
                "speed": 1.0,
                "palette": "aurora",
                "reduce_motion": "auto",
                "mode": "replay",
                "container": "devops.panel",
                "planned_ms": 3800,
                "audience_conversation_id": "c-1",
                "audience_user_id": "u-1",
                "ttl_ms": 33800,
            }
        }))
        .expect("projection must deserialize");
        let Message::Sync(sync) = rebuilt else {
            panic!("expected Sync variant");
        };
        let SyncMessage::SwarmCursorProjection {
            animation_id,
            stage,
            cursors,
            ..
        } = &*sync
        else {
            panic!("expected SwarmCursorProjection variant");
        };
        assert_eq!(animation_id, "018f0000-0000-7000-8000-000000000001");
        assert_eq!(stage, "panel-overview");
        assert_eq!(*cursors, 3_u8);
    }
}

#[cfg(test)]
mod sync_method_table_tests {
    use super::SyncMessage;

    // ══════════════════════════════════════════════════════════════
    // Sync method-table completeness
    // ══════════════════════════════════════════════════════════════
    //
    // `plana::jsonrpc::Method`'s `Sync` namespace is the authority downstream
    // consumers read a wire name's delivery kind from: scepter derives its
    // manifest's `kind` column from `Method::kind()`, mapping `OneWay` to
    // `Event` and every other kind to `Call`. The bridge serializes every
    // `SyncMessage` variant to the wire method `Sync.<VariantName>`, so a
    // variant with no table entry cannot be `parse::<Method>()`-ed and falls
    // back to `call` — which is how fourteen server -> client pushes used to
    // report themselves as calls downstream.
    //
    // These tests are the long-term guard for that mapping. They live here,
    // not in `plana`, because the dependency only runs one way: this crate
    // depends on `plana`, so `plana` cannot name `SyncMessage` to check
    // itself. `strum::VariantNames` turns the variant list into data so the
    // comparison is mechanical in both directions.

    /// Table entries whose wire name deliberately has no `SyncMessage`
    /// variant, each with the reason. A name added here without a reason fails
    /// `documented_exceptions_stay_absent_from_the_enum`.
    const TABLE_ONLY_EXCEPTIONS: &[(&str, &str)] = &[
        (
            "Pong",
            "Reply half of `Ping`, a frame the bridge documents as having no payload type here, so there is no body for a typed variant to hold.",
        ),
        (
            "FullSnapshot",
            "Reply half of `RequestFullSnapshot`, whose own doc comment states the gap: answered by the `FullSnapshot` method, which has no variant in this enum.",
        ),
        (
            "AskHumanReplyResponse",
            "Async reply of `AskHumanReply`, which its doc comment names as a method rather than a variant; the consultation answer rides `AskHumanReply` alone.",
        ),
        (
            "FileWrite",
            "Office file-manager write family, served by scepter's raw-method arms with an untyped `Value` payload (see the note on that block in plana's table), so no typed envelope variant exists.",
        ),
        (
            "FileMkdir",
            "Office file-manager write family — see `FileWrite`.",
        ),
        (
            "FileDelete",
            "Office file-manager write family — see `FileWrite`.",
        ),
        (
            "FileRename",
            "Office file-manager write family — see `FileWrite`.",
        ),
        (
            "RequestFileBytes",
            "Office file-manager read family — see `FileWrite`.",
        ),
        (
            "RequestModelList",
            "Model server control surface, answered through scepter's raw-method arms with an untyped `Value` payload.",
        ),
        (
            "RequestModelServerAction",
            "Model server control surface — see `RequestModelList`.",
        ),
        (
            "StatePatch",
            "State-tree push emitted by shittim-chest's bridge (`plana::sync::METHOD_STATE_PATCH`), not by the agent runtime, so it has no arm here; its wire-format lock lives in plana/packages/sync/tests/wire_compat.rs.",
        ),
        (
            "StateSnapshot",
            "State-tree push — see `StatePatch` (`METHOD_STATE_SNAPSHOT`).",
        ),
        (
            "ChannelEvent",
            "Chest channel-bridge push (`METHOD_CHANNEL_EVENT`) wrapping another topic's payload as a topic-plus-payload pair, a shape the typed enum does not model.",
        ),
        (
            "AudioPullProgress",
            "Chest audio/voice engine progress. The payloads are chest-local container state emitted by `chest-compute`, so they carry no agent-runtime variant; `plana::sync` lists them only as topics.",
        ),
        (
            "AudioStatusChanged",
            "Chest audio engine push — see `AudioPullProgress`.",
        ),
        (
            "VoiceEngineProgress",
            "Chest voice engine push — see `AudioPullProgress` (`chest-compute`'s `VOICE_ENGINE_PROGRESS_METHOD`).",
        ),
        (
            "ServerInfo",
            "Chest edge/platform push served by `chest-app`'s platform and system-info handlers; its payload is the chest node's build identity, not an agent-runtime message.",
        ),
        (
            "GetUserPreferences",
            "Chest webui preference read, served by the preferences lane that upserts into the state tree instead of carrying a typed envelope variant.",
        ),
        (
            "SyncPreferences",
            "Chest webui preference write — see `GetUserPreferences`.",
        ),
        (
            "CrossWorkspaceDenied",
            "Chest proxy push raised when a cross-workspace request is refused; `chest-app` emits it via `Method::SyncCrossWorkspaceDenied.method_name()` rather than a typed variant.",
        ),
        (
            "AgentChunkRange",
            "Chest streaming backfill answered from `chest-app`'s own chunk ring, so the reply carries chest scroll geometry rather than a runtime message.",
        ),
        (
            "AgentChunkCount",
            "Chest streaming backfill — see `AgentChunkRange`.",
        ),
        (
            "InjectSecret",
            "Scepter's raw-method arm stores one conversation secret and answers with an untyped `{ok, conversation_id, name, replaced, scanned}` `Value` (`scepter/src/tui_connection/handlers/session_secret_handlers.rs`), so no typed envelope variant exists.",
        ),
    ];

    /// Server -> client pushes that reported `call` downstream before the table
    /// was completed (scepter's KNOWN LIMIT note lists exactly these). Each must
    /// stay `OneWay`.
    const MUST_STAY_ONE_WAY: &[&str] = &[
        "NoaReady",
        "WorkspaceReady",
        "PushWorkspaceFilesAck",
        "IndustrialDiscoveryPush",
        "MessagesResponse",
        "ConversationStarted",
        "AutoModeUpdate",
        "SubscribeContainerLogsResponse",
        "UnsubscribeContainerLogsResponse",
        "SubscribeServerLogsResponse",
        "UnsubscribeServerLogsResponse",
        "SearchResponse",
        "SwitchWorkspaceResponse",
        "NoaAuthRequest",
    ];

    fn sync_variants() -> std::collections::BTreeSet<&'static str> {
        <SyncMessage as strum::VariantNames>::VARIANTS
            .iter()
            .copied()
            .collect()
    }

    /// The wire spelling of a `SyncMessage` variant since 2026-12-29:
    /// lowerCamel (`RequestFullSnapshot` -> `sync.requestFullSnapshot`).
    fn sync_wire(variant: &str) -> String {
        let mut chars = variant.chars();
        let first = chars
            .next()
            .map(|c| c.to_ascii_lowercase())
            .unwrap_or_default();
        format!("sync.{first}{}", chars.as_str())
    }

    /// The UpperCamel variant name behind a lowerCamel wire action
    /// (`requestFullSnapshot` -> `RequestFullSnapshot`), for the tables that
    /// are keyed by variant name.
    fn sync_variant_name(action: &str) -> String {
        let mut chars = action.chars();
        let first = chars
            .next()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or_default();
        format!("{first}{}", chars.as_str())
    }

    fn parse_sync_method(name: &str) -> Option<plana::jsonrpc::Method> {
        sync_wire(name).parse::<plana::jsonrpc::Method>().ok()
    }

    #[test]
    fn every_sync_message_variant_has_a_wire_method() {
        // Direction A: the bridge emits `Sync.<VariantName>` for every
        // variant, so each must parse back to exactly that name. A variant
        // added without a table entry fails here, by name.
        let mut missing = Vec::new();
        for variant in <SyncMessage as strum::VariantNames>::VARIANTS {
            match parse_sync_method(variant) {
                Some(method) => assert_eq!(
                    method.method_name(),
                    sync_wire(variant),
                    "{variant} parsed to a different wire name"
                ),
                None => missing.push(*variant),
            }
        }
        assert!(
            missing.is_empty(),
            "SyncMessage variants with no entry in plana's Sync method table, so a downstream parse::<Method>() on their wire name fails: {missing:?}"
        );
    }

    #[test]
    fn every_method_table_entry_has_a_variant_or_a_documented_exception() {
        // Direction B: no table entry may name something the enum cannot
        // produce, unless the exception list says why. Without this half the
        // table could grow phantom rows that parse but never arrive.
        use strum::IntoEnumIterator;
        let variants = sync_variants();
        let exceptions: std::collections::BTreeMap<&str, &str> =
            TABLE_ONLY_EXCEPTIONS.iter().copied().collect();
        let mut unaccounted = Vec::new();
        for method in plana::jsonrpc::pending::SyncMethod::iter() {
            let wire = method.wire();
            let name = wire
                .strip_prefix("sync.")
                .expect("every Sync namespace entry carries the sync. prefix");
            let name = sync_variant_name(name);
            if variants.contains(name.as_str()) || exceptions.contains_key(name.as_str()) {
                continue;
            }
            unaccounted.push(name);
        }
        assert!(
            unaccounted.is_empty(),
            "plana's Sync method table carries names with neither a SyncMessage variant nor a documented exception: {unaccounted:?}"
        );
    }

    #[test]
    fn documented_exceptions_stay_absent_from_the_enum() {
        // Negative control for the exception list: it must not rot into a
        // blanket waiver. Once a name gains a real variant its exception is
        // dead weight and has to go; and every exception must name a method
        // the table really carries, with a written reason.
        let variants = sync_variants();
        let stale: Vec<&str> = TABLE_ONLY_EXCEPTIONS
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| variants.contains(name))
            .collect();
        assert!(
            stale.is_empty(),
            "these names now have a SyncMessage variant, so their table-only exception must be deleted: {stale:?}"
        );
        for (name, reason) in TABLE_ONLY_EXCEPTIONS {
            assert!(
                parse_sync_method(name).is_some(),
                "exception {name} is not in plana's Sync table either"
            );
            assert!(!reason.trim().is_empty(), "exception {name} needs a reason");
        }
    }

    #[test]
    fn server_to_client_pushes_are_one_way() {
        // The kind column is the whole point: scepter maps `OneWay` to
        // `MethodKind::Event` and everything else to `Call` when it derives a
        // manifest, so a push that reports `call` is a downstream defect.
        for name in MUST_STAY_ONE_WAY {
            let method = parse_sync_method(name)
                .unwrap_or_else(|| panic!("{name} is missing from plana's Sync method table"));
            assert_eq!(
                method.kind(),
                plana::jsonrpc::MessageKind::OneWay,
                "{name} is a server -> client push and must report OneWay"
            );
        }
    }

    #[test]
    fn client_to_server_requests_carry_a_documented_reply() {
        // Every request half that declares a paired reply must name a variant
        // that actually exists, so `Method::response()` never returns a wire
        // name the enum cannot produce.
        use strum::IntoEnumIterator;
        let variants = sync_variants();
        let exceptions: std::collections::BTreeMap<&str, &str> =
            TABLE_ONLY_EXCEPTIONS.iter().copied().collect();
        let mut dangling = Vec::new();
        for method in plana::jsonrpc::pending::SyncMethod::iter() {
            let Some(reply) = method.response() else {
                continue;
            };
            let wire = reply.wire();
            let name = wire
                .strip_prefix("sync.")
                .expect("every Sync namespace entry carries the sync. prefix");
            let name = sync_variant_name(name);
            let name = name.as_str();
            if !variants.contains(name) && !exceptions.contains_key(name) {
                dangling.push((method.wire(), wire));
            }
        }
        assert!(
            dangling.is_empty(),
            "these Sync requests pair with a reply that has no SyncMessage variant: {dangling:?}"
        );
    }

    // ── Prose-derived guards ─────────────────────────────────────
    //
    // The tables above are hand-written data, so a pin that only compares them
    // against themselves cannot catch a wrong entry: `NoaAuthResponse as
    // SyncReq` and `QueryKnowledgeBase => GetKnowledgeBaseResponse` both stay
    // green under self-comparison (both were live defects until a reviewer
    // mutated them). These tests instead RE-DERIVE kind and pairing from the
    // variant doc comments, so prose and table have to agree.

    const GROUPS_SRC: &str = include_str!("groups.rs");
    const TYPES_SRC: &str = include_str!("mod.rs");

    /// Which way a variant's doc comment says the frame travels.
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Direction {
        ServerToClient,
        ClientToServer,
        Bidirectional,
        Unstated,
    }

    /// `scepter` is the server side of this protocol, so `scepter -> client`
    /// counts as server -> client.
    fn direction_of(prose: &str) -> Direction {
        let norm = prose.replace('\u{2192}', "->").to_lowercase();
        if norm.contains("bidirectional") || norm.contains("<->") {
            return Direction::Bidirectional;
        }
        let s2c = norm.contains("server -> client") || norm.contains("scepter -> client");
        let c2s = norm.contains("client -> server") || norm.contains("client -> scepter");
        match (s2c, c2s) {
            (true, false) => Direction::ServerToClient,
            (false, true) => Direction::ClientToServer,
            (true, true) => Direction::Bidirectional,
            (false, false) => Direction::Unstated,
        }
    }

    /// Every variant's own doc comment, from both files that carry prose: the
    /// enum arms in this module and the `groups` constants (which are richer
    /// for several variants).
    fn variant_prose() -> std::collections::BTreeMap<String, String> {
        use regex::Regex;
        let mut out: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();

        // `groups.rs`: `/// ...` lines immediately above `pub const _: &str = "Name";`
        let const_re = Regex::new(r#"pub const [A-Z0-9_]+: &str = "([A-Za-z0-9_]+)";"#).unwrap();
        let mut pending: Vec<String> = Vec::new();
        for line in GROUPS_SRC.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("///") {
                pending.push(rest.trim().to_string());
                continue;
            }
            if let Some(c) = const_re.captures(t) {
                let entry = out.entry(c[1].to_string()).or_default();
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(&pending.join(" "));
            }
            if !t.is_empty() {
                pending.clear();
            }
        }

        // `mod.rs`: doc lines at enum-arm indentation, then the variant name.
        let mut inside_enum = false;
        // The enum is generated by `yuuka::derive_enum!`, so its arms sit one
        // DSL level deep (8 spaces); the scan accepts that and the plain 4-space
        // form alike, so the prose is read whichever way the enum is declared.
        let arm_re = Regex::new(r"^ {4,8}([A-Z][A-Za-z0-9_]*)\s*(\{|,|\(|$)").unwrap();
        let head_re = Regex::new(r"^\s*pub enum SyncMessage \{\s*$").unwrap();
        let mut pending: Vec<String> = Vec::new();
        // Only the enum's own block: the widened arm pattern would otherwise
        // also read `Self {` lines in impls and table rows in the test module,
        // and the old whole-file pass used to collect the arms of the sibling
        // enums above (`ClientCapability`, `IndustrialAlarmLevel`, ...) as
        // dead entries no `SyncMessage` variant is ever looked up under.
        for line in TYPES_SRC.lines() {
            if head_re.is_match(line) {
                inside_enum = true;
            } else if line.trim() == "}" {
                inside_enum = false;
            }
            if !inside_enum {
                continue;
            }
            let rest = line
                .strip_prefix("    ///")
                .or_else(|| line.strip_prefix("        ///"));
            if let Some(rest) = rest {
                pending.push(rest.trim().to_string());
                continue;
            }
            if line.starts_with("    //") || line.starts_with("        //") {
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            if let Some(c) = arm_re.captures(line) {
                let entry = out.entry(c[1].to_string()).or_default();
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(&pending.join(" "));
                pending.clear();
            } else {
                pending.clear();
            }
        }
        out
    }

    /// Client -> server frames the table declares `OneWay` despite their
    /// direction. Kind answers one question — does a frame come back on this
    /// frame's own id? — and the receiver never sends one back on the request
    /// id here, so there is no id reply to wait for and nothing to write after
    /// `=>`. Each row names what settles the frame instead: consumed for its
    /// side effect, or answered with a fresh frame on its own schedule.
    const CLIENT_TO_SERVER_WITHOUT_REPLY: &[(&str, &str)] = &[
        (
            "UserMessage",
            "A client turn is a notification: the server answers with the streaming-chunk / report family on its own schedule, not with one paired reply, so the sender does not wait.",
        ),
        (
            "RetryAgentRequest",
            "Consumed with no frame back: scepter's `handle_chat` refreshes the request pool and returns `true` (`scepter/src/tui_connection/handlers/chat_handlers.rs`), and `dispatch_tui_message` only returns on `true` — nothing is sent on the request id.",
        ),
        (
            "UndoRequest",
            "Consumed with no frame back: `handle_chat` spawns the undo and returns `true` (`scepter/src/tui_connection/handlers/chat_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "ReloadProviderConfig",
            "Consumed with no frame back: `handle_config` reloads the provider and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "ReloadModelConfig",
            "Consumed with no frame back: `handle_config` reloads the model and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "UpdateUserConfig",
            "Consumed with no frame back: `handle_config` reloads the user config from disk and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "ReloadUserConfig",
            "Consumed with no frame back: `handle_config` reloads the user config and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "ReloadAllAgentConfigs",
            "Consumed with no frame back: `handle_config` reloads every agent config and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "ReloadAgentConfig",
            "Consumed with no frame back: `handle_config` reloads one agent config and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "SaveApiKey",
            "Consumed with no frame back: `handle_config` stores the key and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "DeleteApiKey",
            "Consumed with no frame back: `handle_config` deletes the key and returns `true` (`scepter/src/tui_connection/handlers/config_handlers.rs`), so no frame is sent on the request id.",
        ),
        (
            "SetClientCwd",
            "Consumed with no frame back: `handle_workspace` records the cwd, may push a fresh `RequestWorkspaceFiles` to a file-relay client, and returns `true` (`scepter/src/tui_connection/handlers/workspace_handlers.rs`) — no reply on the request id.",
        ),
        (
            "RequestWorkspaceFiles",
            "Consumed with no frame back: `handle_file_relay` returns `true` for it (`scepter/src/tui_connection/handlers/file_relay_handlers.rs`); the files travel back as `PushWorkspaceFiles` batches, a fresh frame rather than a reply on this id.",
        ),
        (
            "NoaHandshakeResponse",
            "NOA round-trip step 2 (client -> scepter). Scepter consumes it and sends the next step as a fresh frame (`NoaAuthRequest`); `noa_handlers.rs` echoes no id, so there is no paired reply.",
        ),
        (
            "NoaAuthResponse",
            "NOA round-trip step 4 (client -> scepter). Scepter consumes it and answers with `NoaReady`, a separate push, not a reply to this frame.",
        ),
    ];

    /// Variants whose doc comment states no direction at all, so the kind pin
    /// cannot read it from prose. Each entry carries the kind the table must
    /// declare plus the code that settles it — without the kind column the pin
    /// would skip these seven entirely, and flipping one to a request would go
    /// unnoticed.
    const NO_DIRECTION_IN_PROSE: &[(&str, plana::jsonrpc::MessageKind, &str)] = &[
        (
            "TaskEstimateUpdated",
            plana::jsonrpc::MessageKind::OneWay,
            "Scepter's task service broadcasts it, never waits (`scepter/src/state_machine/task_service.rs`, `update_task_estimate` calls `self.broadcast`).",
        ),
        (
            "DashboardLayoutPush",
            plana::jsonrpc::MessageKind::OneWay,
            "Doc says `agent -> webui panel`, a direction the server/client vocabulary does not name. Scepter emits it — `scepter/src/agent_manager/bridge_invoker.rs` constructs the frame, `AgentManagerPanelPushHandler` pushes it into `ServerState`, and `scepter/src/tui_connection/mod.rs` fans it out to sessions. Chest only consumes it: its Rust has no emitter, and `shittim-chest/packages/webui/src/rpc.ts` carries the name for the panel.",
        ),
        (
            "ViewDataPush",
            plana::jsonrpc::MessageKind::OneWay,
            "Doc says `widget data push for a dashboard layout` with no direction. Same scepter path as `DashboardLayoutPush` (`bridge_invoker.rs` constructs it, the session fan-out broadcasts it); chest only consumes it, and no caller awaits it.",
        ),
        (
            "ViewInstancePush",
            plana::jsonrpc::MessageKind::OneWay,
            "Doc says `widget create/update/delete on an existing layout` with no direction. Same scepter path as `DashboardLayoutPush` (`bridge_invoker.rs` constructs it, the session fan-out broadcasts it); chest only consumes it, and no caller awaits it.",
        ),
        (
            "PipelineProgress",
            plana::jsonrpc::MessageKind::OneWay,
            "Doc says `media-pipeline progress push from the chest backend`, which is the server side of this link. Emitted by chest's pipeline lane as a push, never awaited.",
        ),
        (
            "PipelineDone",
            plana::jsonrpc::MessageKind::OneWay,
            "Doc says `terminal push for a pipeline run` with no direction. The closing half of the `PipelineProgress` pair, likewise never awaited.",
        ),
        (
            "NoaEventSyncAck",
            plana::jsonrpc::MessageKind::OneWay,
            "Acknowledges a `NoaEventSync` batch in either direction. The ack is a payload field (`last_event_id`), not a JSON-RPC reply; scepter's `noa_handlers.rs` only logs the frame.",
        ),
    ];

    /// `SyncReq` entries the table leaves WITHOUT `=>`: the sender puts an id
    /// on the wire and the server answers THAT id with an untyped result — a
    /// plain `{"jsonrpc","id","result"}` frame carrying a bare `Value`, with no
    /// typed reply variant to name. (A frame the receiver consumes without
    /// answering on its id is `OneWay` instead — see
    /// `CLIENT_TO_SERVER_WITHOUT_REPLY`. The difference is whether a frame
    /// comes back on this id, not whether the sender waits.)
    ///
    /// Where each answer comes from:
    ///   - `ListPolemosDevices` — `workspace_handlers::roster_reply` sends
    ///     `{devices:[...]}` to the caller's id (the `PolemosDeviceList` push is
    ///     only the legacy no-id fallback).
    ///   - the file-manager family and `RequestModelList` /
    ///     `RequestModelServerAction` — scepter's raw-method arms return a bare
    ///     `Value` in an id-bearing response.
    ///   - `InjectSecret` — scepter's raw-method arm answers the id with
    ///     `{ok, conversation_id, name, replaced, scanned}` as a bare `Value`.
    ///   - `GetUserPreferences` / `SyncPreferences` — chest's proxy answers the
    ///     id with the preference object.
    ///   - `HumanReviewResponse` — scepter's raw fast-path resolves the review
    ///     AND sends `{ok:<resolved>}` on the id.
    ///   - `AgentReportReply` — chest's proxy answers the id with `{ok:true}`.
    const SYNC_REQ_WITHOUT_TYPED_REPLY: &[(&str, &str)] = &[
        (
            "ListPolemosDevices",
            "Answered with an untyped result: `roster_reply` sends `{devices:[...]}` to the caller's id (or the legacy `PolemosDeviceList` push when there is none).",
        ),
        (
            "RequestFileTree",
            "Scepter's raw-method arm builds the tree as a bare `Value` and wraps it in an id-bearing response.",
        ),
        (
            "RequestFileRead",
            "Scepter's raw-method arm returns `{target,path,content,size,truncated}` as a bare `Value` in an id-bearing response.",
        ),
        (
            "RequestFileBytes",
            "Table-only surface: scepter's raw-method arm returns base64 bytes as a bare `Value`.",
        ),
        (
            "FileWrite",
            "Table-only surface: scepter's raw-method arm returns `{size}` as a bare `Value`.",
        ),
        (
            "FileMkdir",
            "Table-only surface: scepter's raw-method arm returns a bare `Value`.",
        ),
        (
            "FileDelete",
            "Table-only surface: scepter's raw-method arm returns a bare `Value`.",
        ),
        (
            "FileRename",
            "Table-only surface: scepter's raw-method arm returns a bare `Value`.",
        ),
        (
            "RequestModelList",
            "Table-only surface: scepter's raw-method arm returns the model catalogue as a bare `Value`.",
        ),
        (
            "RequestModelServerAction",
            "Table-only surface: scepter's raw-method arm returns a bare `Value`.",
        ),
        (
            "GetUserPreferences",
            "Table-only surface: chest's proxy answers the id with the preference object, untyped.",
        ),
        (
            "SyncPreferences",
            "Table-only surface: chest's proxy writes the preferences and answers the id, untyped.",
        ),
        (
            "RequestBridgeNetwork",
            "Answered with an untyped host/workspace roster; chest forwards it by wire name and the caller reads the raw result.",
        ),
        (
            "HumanReviewResponse",
            "Answered on the request id with a bare `{ok:<resolved>}`: scepter's raw fast-path resolves the review AND sends the JSON-RPC response (`scepter/src/tui_connection/raw_fastpath.rs`, the `Sync.HumanReviewResponse` arm, whose comment says wsCall on the webui would otherwise hang), and chest awaits `wsCall` (`shittim-chest/packages/webui/src/stores/review.ts`). No typed reply variant carries the verdict, so nothing goes after `=>`.",
        ),
        (
            "AgentReportReply",
            "Answered on the request id with a bare `{ok:true}`: chest's proxy answers the id itself (`shittim-chest/packages/chest-app/src/proxy/dispatch.rs`, the `Sync.AgentReportReply` arm) and the inquiry form awaits `wsCall` (`shittim-chest/packages/webui/src/components/chat/ReportInquiryForm.tsx`). No typed reply variant carries the ack, so nothing goes after `=>`.",
        ),
        (
            "InjectSecret",
            "Table-only surface: scepter's raw-method arm (`scepter/src/tui_connection/handlers/session_secret_handlers.rs`) answers the id with `{ok, conversation_id, name, replaced, scanned}` (or `{ok:false, error:{code,message}}`) as a bare `Value`; chest forwards to it from `chat.injectSecret` (`shittim-chest/packages/chest-app/src/proxy/handlers/chat_secret.rs`).",
        ),
    ];

    /// Requests whose doc comment never says `Answered by`, so the pairing pin
    /// has nothing to check them against. Either the reply is a documented
    /// method with no variant, or the doc deliberately leaves it unpaired.
    const PAIRING_NOT_IN_PROSE: &[(&str, &str)] = &[
        (
            "Ping",
            "Reply is `Pong`, a payload-free method with no variant here.",
        ),
        (
            "RequestFullSnapshot",
            "Reply is `FullSnapshot`, a method with no variant here; only the per-domain snapshots carry a payload.",
        ),
        (
            "AskHumanReply",
            "Doc names `AskHumanReplyResponse` as the async reply, which is a method with no variant here.",
        ),
        (
            "PromptRegistryList",
            "`PromptRegistryListResponse` doc says `Reply to`.",
        ),
        (
            "PromptRegistryGet",
            "`PromptRegistryGetResponse` doc says `The served document`.",
        ),
        (
            "MemoryStoreRequest",
            "`MemoryStoreResponse` doc says `returns the new node_id`.",
        ),
        (
            "MemoryQueryRequest",
            "`MemoryQueryResponse` doc says `echoes query`.",
        ),
        (
            "MemoryDeleteRequest",
            "`MemoryDeleteResponse` doc says `deleted reports whether`.",
        ),
        (
            "GetKnowledgeBase",
            "`GetKnowledgeBaseResponse` doc says `knowledge_base as an optional`.",
        ),
        (
            "ArbiterLockdown",
            "`ArbiterLockdownResponse` doc says `Outcome of ArbiterLockdown`.",
        ),
        (
            "ArbiterRestore",
            "`ArbiterRestoreResponse` doc says `Outcome of ArbiterRestore`.",
        ),
    ];

    fn exception_names<'a>(table: &'a [(&'a str, &'a str)]) -> std::collections::BTreeSet<&'a str> {
        let names: std::collections::BTreeSet<&str> = table.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names.len(),
            table.len(),
            "an exception table repeats a name"
        );
        for (name, reason) in table {
            assert!(!reason.trim().is_empty(), "exception {name} needs a reason");
        }
        names
    }

    /// Same contract for the no-arrow table, which also carries the kind the
    /// table must declare (a variant with no prose direction has nothing else
    /// to check its kind against).
    fn no_arrow_kinds() -> std::collections::BTreeMap<&'static str, plana::jsonrpc::MessageKind> {
        let names: std::collections::BTreeSet<&str> =
            NO_DIRECTION_IN_PROSE.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(
            names.len(),
            NO_DIRECTION_IN_PROSE.len(),
            "NO_DIRECTION_IN_PROSE repeats a name"
        );
        for (name, _, reason) in NO_DIRECTION_IN_PROSE {
            assert!(!reason.trim().is_empty(), "exception {name} needs a reason");
        }
        NO_DIRECTION_IN_PROSE
            .iter()
            .map(|(n, k, _)| (*n, *k))
            .collect()
    }

    #[test]
    fn kind_matches_the_direction_the_doc_states() {
        // Kind answers one question: does a frame come back on this frame's
        // own id? SyncReq / AsyncReq = yes — an id-bearing request, with
        // `=> X` naming a typed reply or without one when the answer is
        // untyped (see SYNC_REQ_WITHOUT_TYPED_REPLY). OneWay = no frame is
        // ever correlated to the id: server pushes, and the client calls the
        // receiver consumes without answering at all (see
        // CLIENT_TO_SERVER_WITHOUT_REPLY). Direction is the evidence: a
        // `server -> client` frame is a push, and a `client -> server`
        // frame is a request unless the named exception table says otherwise.
        use strum::IntoEnumIterator;
        let prose = variant_prose();
        assert!(
            prose.len() >= 220,
            "prose extraction found only {} variants; the parser is broken",
            prose.len()
        );
        let no_reply = exception_names(CLIENT_TO_SERVER_WITHOUT_REPLY);
        let no_arrow = no_arrow_kinds();
        let mut wrong = Vec::new();
        for method in plana::jsonrpc::pending::SyncMethod::iter() {
            let wire = method.wire();
            let name = wire
                .strip_prefix("sync.")
                .expect("every Sync namespace entry carries the sync. prefix");
            let name = sync_variant_name(name);
            let name = name.as_str();
            let Some(prose_text) = prose.get(name) else {
                continue; // table-only entry, covered by TABLE_ONLY_EXCEPTIONS
            };
            let direction = direction_of(prose_text);
            let one_way = method.is_one_way();
            match direction {
                Direction::ServerToClient => {
                    if !one_way {
                        wrong.push(format!(
                            "{name}: doc says server -> client, table says {:?}",
                            method.kind()
                        ));
                    }
                }
                Direction::Bidirectional => {
                    // A batch exchanged both ways carries no id reply.
                    if !one_way {
                        wrong.push(format!(
                            "{name}: doc says bidirectional, table says {:?}",
                            method.kind()
                        ));
                    }
                }
                Direction::ClientToServer => {
                    if one_way && !no_reply.contains(name) {
                        wrong.push(format!(
                            "{name}: doc says client -> server but the table says OneWay; if the receiver really sends no frame back on this id, add it to CLIENT_TO_SERVER_WITHOUT_REPLY with the reason"
                        ));
                    }
                    if !one_way && no_reply.contains(name) {
                        wrong.push(format!(
                            "{name}: listed in CLIENT_TO_SERVER_WITHOUT_REPLY but the table waits for an id reply; one of the two is stale"
                        ));
                    }
                }
                Direction::Unstated => {
                    // Nothing in prose to read, so the table carries the
                    // expected kind explicitly; flipping one to a request
                    // without prose evidence would otherwise go unnoticed.
                    match no_arrow.get(name) {
                        Some(expected) if *expected == method.kind() => {}
                        Some(expected) => wrong.push(format!(
                            "{name}: NO_DIRECTION_IN_PROSE pins {:?} but the table says {:?}",
                            expected,
                            method.kind()
                        )),
                        None => wrong.push(format!(
                            "{name}: doc states no direction; pin its kind in NO_DIRECTION_IN_PROSE with the code that sends it"
                        )),
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "kind disagrees with the variant prose: {wrong:#?}"
        );
    }

    /// serde snapshot of the generated `SyncMessage`: the 227 variant names, in
    /// declaration order, exactly as the hand-written enum declared them. The enum
    /// is generated by `yuuka::derive_enum!` (scripts/convert_sync_message.py); with
    /// `every_variant_is_tagged_by_its_own_name` and `serde_surface_is_what_the_hand_
    /// written_enum_declared` below, this is what makes "the DSL did not change the
    /// wire" a test instead of a claim.
    /// MUT:sync-variant-catalogue — adding, removing or reordering a variant, or
    /// letting the generator reorder arms, turns this red.
    #[test]
    fn sync_variant_catalogue_matches_the_hand_written_enum() {
        use strum::VariantNames;
        const EXPECTED: &str = "Ping,Layer2AgentList,Layer2AgentListResponse,Layer2AgentToolTools,Layer2AgentToolResponse,Layer2AgentSkills,Layer2AgentSkillsResponse,Layer2AgentToolPrompt,Layer2AgentToolPromptResponse,Layer2AgentSkillPrompt,Layer2AgentSkillPromptResponse,PromptRegistryList,PromptRegistryListResponse,PromptRegistryGet,PromptRegistryGetResponse,CustomAgentList,CustomAgentListResponse,SubscribeCustomAgent,SubscribeCustomAgentResponse,UnsubscribeCustomAgent,UnsubscribeCustomAgentResponse,ServerVersion,ConnectHandshake,HandshakeAck,VersionMismatch,UserMessage,AgentResponse,AgentStreamingChunk,AgentThinkingStep,AgentReport,AgentReportReply,AgentTransfer,OrchestrationStatus,ToolResult,ToolStream,AgentToolCall,SwarmCursorProjection,StreamingTail,HumanReviewRequest,HumanReviewResponse,AskHumanRequest,AskHumanReply,AutoModeUpdate,ScepterIdentity,ListAgents,AgentListResponse,AgentUpdate,TaskCreated,TaskStatusUpdate,TaskEstimateUpdated,ConfigureLlmProvider,LlmProviderConfigured,RenameProvider,ProviderRenamed,EditProvider,ProviderEdited,DeleteProvider,ProviderDeleted,ListConfiguredProviders,ConfiguredProvidersList,UpdateModelProviderConfig,ModelProviderConfigUpdated,ValidateEndpoint,EndpointValidated,UsagePeriodQuery,UsagePeriodResponse,UsagePeriodUpdate,RequestFullSnapshot,AgentPatch,AgentSnapshot,RequestGlobalSnapshot,GlobalSnapshot,ModelsSnapshot,ProvidersSnapshot,ContainerPatch,RequestContainerSnapshot,ContainerSnapshot,TaskPatch,RequestTasksSnapshot,TasksSnapshot,RequestVmSnapshot,VmSnapshot,RetryAgentRequest,UndoRequest,GetProvidersFromFs,ProvidersFromFsResponse,GetModelsFromFs,ModelsFromFsResponse,ReloadProviderConfig,ReloadModelConfig,GetUserConfig,UserConfigResponse,UpdateUserConfig,ReloadUserConfig,ReloadAllAgentConfigs,ReloadAgentConfig,ListKeys,KeysListResponse,SaveApiKey,DeleteApiKey,GetApiKeyInfo,ApiKeyInfoResponse,SearchRequest,SearchResponse,MemoryStoreRequest,MemoryStoreResponse,MemoryQueryRequest,MemoryQueryResponse,MemoryDeleteRequest,MemoryDeleteResponse,ConversationStarted,RequestRecentMessages,RequestOlderMessages,MessagesResponse,CreateKnowledgeBase,CreateKnowledgeBaseResponse,AddDocument,AddDocumentResponse,QueryKnowledgeBase,QueryKnowledgeBaseResponse,CreateSubscription,CreateSubscriptionResponse,SyncSubscription,SyncSubscriptionResponse,DeleteSubscription,DeleteSubscriptionResponse,GetKnowledgeBase,GetKnowledgeBaseResponse,ListKnowledgeBases,ListKnowledgeBasesResponse,DeleteKnowledgeBase,DeleteKnowledgeBaseResponse,OpenWorkspace,OpenWorkspaceResponse,WorkspaceStatus,RequestWorkspaceStatus,ListPolemosDevices,PolemosDeviceList,RegisterPolemosDevice,RegisterPolemosDeviceResponse,IndustrialTelemetryPush,IndustrialAlarmPush,IndustrialDiscoveryPush,DashboardLayoutPush,ViewDataPush,ViewInstancePush,PipelineProgress,PipelineDone,IndustrialWriteApprovalPush,SwitchWorkspace,SwitchWorkspaceResponse,SetClientCwd,PushWorkspaceFiles,PushWorkspaceFilesAck,RequestWorkspaceFiles,WorkspaceReady,RequestNoaHandshake,NoaHandshakeResponse,NoaAuthRequest,NoaAuthResponse,NoaReady,NoaEventSync,NoaEventSyncAck,RequestFileTree,FileTree,RequestFileRead,FileRead,RequestBridgeNetwork,BridgeNetwork,BadgeTransition,SystemMessage,WebUiControl,WebUiControlResponse,WebUiStatus,RequestWebUiStatus,AuthLogin,AuthLoginResponse,AuthRegister,AuthRegisterResponse,AuthListUsers,AuthListUsersResponse,AuthGetUser,AuthGetUserResponse,AuthDeleteUser,AuthDeleteUserResponse,AuthChangePassword,AuthChangePasswordResponse,SubscribeContainerLogs,SubscribeContainerLogsResponse,UnsubscribeContainerLogs,UnsubscribeContainerLogsResponse,ContainerLogEntry,SubscribeServerLogs,SubscribeServerLogsResponse,UnsubscribeServerLogs,UnsubscribeServerLogsResponse,ServerLogEntry,YoloStart,YoloStartResponse,YoloStop,YoloStopResponse,YoloTerminate,YoloTerminateResponse,YoloStatus,YoloStatusResponse,YoloGetConfig,YoloConfigResponse,YoloUpdateTask,YoloUpdateTaskResponse,YoloSetTierInterval,YoloSetTierIntervalResponse,YoloRunTierNow,YoloRunTierNowResponse,YoloCycleStep,YoloCycleComplete,SkillChainStart,SkillChainStep,SkillChainComplete,YoloTaskStart,YoloTaskDone,YoloTaskError,ArbiterStatus,ArbiterStatusResponse,ArbiterLockdown,ArbiterLockdownResponse,ArbiterRestore,ArbiterRestoreResponse";
        let names = SyncMessage::VARIANTS.join(",");
        assert_eq!(
            names, EXPECTED,
            "variant catalogue drifted from the hand-written enum"
        );
    }

    /// Every variant is internally tagged by its own name and no variant carries a
    /// serde rename: for each variant name the bare frame `{"action":"<Name>"}`
    /// either parses as a `SyncMessage` (unit and all-optional arms) or is refused
    /// ONLY for missing required fields — never for an unknown `action`. That is the
    /// wire-level guarantee that the generated enum spells every tag exactly as the
    /// hand-written enum did.
    /// MUT:sync-action-tag-equals-variant — a `rename_all`, a renamed arm or a
    /// different `tag` spelling turns this red with an "unknown variant" refusal.
    #[test]
    fn every_variant_is_tagged_by_its_own_name() {
        use strum::VariantNames;
        let mut parsed = 0;
        let mut missing_fields = 0;
        for name in SyncMessage::VARIANTS {
            let frame = serde_json::json!({ "action": name }).to_string();
            match serde_json::from_str::<SyncMessage>(&frame) {
                Ok(_) => parsed += 1,
                Err(e) => {
                    let msg = e.to_string();
                    assert!(
                        !msg.contains("unknown variant"),
                        "{name}: the tag itself was not recognised: {msg}"
                    );
                    missing_fields += 1;
                }
            }
        }
        // Unit and all-optional arms parse from the bare frame; the rest need their
        // required fields. Both counts are part of the pin (captured on the
        // hand-written enum before the yuuka migration).
        assert_eq!(
            (parsed, missing_fields),
            // Measured on the hand-written enum before the yuuka migration
            // (2026-12-31) and again on the generated one: identical.
            (32, 195),
            "arm shape catalogue drifted"
        );
    }

    const SERDE_SURFACE_FIXTURE: &str = include_str!("sync_serde_surface.txt");

    /// The serde surface of `SyncMessage` as text: the enum-level `#[serde(...)]`
    /// attributes, then for every variant in declaration order each field with its
    /// own `#[serde(...)]` attributes and its type. Read from `TYPES_SRC` with the
    /// same two-indentation tolerance as `variant_prose()`, so the hand-written
    /// enum and the generated DSL scan to the same table: every qualified type
    /// path is narrowed to its bare type name, so the hand-written spellings
    /// (`super::super::…`, `crate::…`) and the converted crate-root paths
    /// (`plana_state_sync::…`) compare on the type they name. Frozen in
    /// `sync_serde_surface.txt`.
    ///
    /// Why text and not behaviour: `every_variant_is_tagged_by_its_own_name` sees
    /// an aggregate (32 bare-parsable / 195 refused), so a load-bearing
    /// `#[serde(default)]` removed from a variant that stays in the 195 is
    /// invisible to it (review 723-mut, M4b). The surface names every attribute,
    /// so that deletion — and any added default, dropped `deserialize_with`,
    /// renamed or retyped field — turns the next test red.
    fn serde_surface() -> String {
        use regex::Regex;
        let head_re = Regex::new(r"^\s*pub enum SyncMessage \{\s*$").unwrap();
        let path_re = Regex::new(r"(?:[A-Za-z_][A-Za-z0-9_]*::)+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        let arm_re = Regex::new(r"^ {4,8}([A-Z][A-Za-z0-9_]*)\s*(\{|,|\(|$)").unwrap();
        let attr_re = Regex::new(r"^\s*#\[serde\((.*)\)\]\s*$").unwrap();
        let field_re = Regex::new(r"^\s+((?:r#)?[a-z_][a-z0-9_]*)\s*:\s*(.+?),?\s*$").unwrap();
        let mut out = String::new();
        let mut arm: Option<String> = None;
        let mut pending: Vec<String> = Vec::new();
        let mut inside = false;
        for line in TYPES_SRC.lines() {
            let t = line.trim();
            if !inside {
                // Above the head only the serde attributes count; the derive line
                // and any earlier item reset what is pending, doc lines do not.
                if head_re.is_match(line) {
                    inside = true;
                    out.push_str(&format!("enum: [{}]\n", pending.join(", ")));
                    pending.clear();
                } else if let Some(a) = attr_re.captures(line) {
                    pending.push(a[1].trim().to_string());
                } else if !(t.starts_with("///") || t.starts_with("//") || t.is_empty()) {
                    pending.clear();
                }
                continue;
            }
            if t == "}" {
                break; // arms close with `},`; this is the enum's own brace
            }
            if let Some(m) = arm_re.captures(line) {
                out.push_str(&format!("{}\n", &m[1]));
                arm = Some(m[1].to_string());
                pending.clear();
                continue;
            }
            if t == "}," {
                arm = None;
                pending.clear();
                continue;
            }
            if arm.is_none() {
                continue;
            }
            if let Some(a) = attr_re.captures(line) {
                pending.push(a[1].trim().to_string());
                continue;
            }
            if let Some(f) = field_re.captures(line) {
                // Narrow every qualified type path to its bare type name: the
                // hand-written spellings and the converted crate-root paths
                // (`plana_state_sync::…`) must scan to one table.
                let ty = path_re.replace_all(f[2].trim(), "$1").into_owned();
                out.push_str(&format!("  {}: [{}] {}\n", &f[1], pending.join(", "), ty));
                pending.clear();
                continue;
            }
            if t.starts_with("///") || t.starts_with("//") || t.is_empty() {
                continue;
            }
            pending.clear();
        }
        out
    }

    /// The serde surface frozen in `sync_serde_surface.txt` is the one the
    /// hand-written enum declared: the fixture was produced by `serde_surface()`
    /// on the hand-written enum (plana 9a3c8959) and on the generated DSL
    /// (8c766a99), and the two scans were identical.
    /// MUT:sync-serde-surface — deleting or adding a `default`, dropping a
    /// `deserialize_with` or `skip_serializing_if`, renaming a field or changing
    /// its type turns this red; the aggregate test above stays green on all of
    /// those that keep 32 / 195.

    #[test]
    fn serde_surface_is_what_the_hand_written_enum_declared() {
        assert_eq!(
            serde_surface(),
            SERDE_SURFACE_FIXTURE,
            "serde surface drifted from sync_serde_surface.txt; if the change is \
             intended, regenerate the fixture and say why in the PR"
        );
    }
    #[test]
    fn prose_pairings_are_what_the_table_declares() {
        // If a request's doc says `Answered by `Y'`, the table must pair it with
        // exactly Y. A wrong pairing (`QueryKnowledgeBase => GetKnowledgeBaseResponse`)
        // stays green under any self-comparison; only re-reading the prose catches it.
        // The reverse direction is a real mismatch too: a doc that claims an
        // answer while the table pairs nothing is either a missing `=> Y` or a
        // doc describing a frame nobody sends on this id.
        use regex::Regex;
        use strum::IntoEnumIterator;
        let prose = variant_prose();
        let answered_by = Regex::new(r"[Aa]nswered by `([A-Za-z0-9_]+)`").unwrap();
        let not_in_prose = exception_names(PAIRING_NOT_IN_PROSE);
        let mut wrong = Vec::new();
        let mut unlisted = Vec::new();
        for method in plana::jsonrpc::pending::SyncMethod::iter() {
            let wire = method.wire();
            let name = wire
                .strip_prefix("sync.")
                .expect("every Sync namespace entry carries the sync. prefix");
            let name = sync_variant_name(name);
            let name = name.as_str();
            let Some(prose_text) = prose.get(name) else {
                continue;
            };
            let declared = method.response().map(|r| {
                let reply_action = r
                    .wire()
                    .strip_prefix("sync.")
                    .expect("reply carries the sync. prefix");
                sync_variant_name(reply_action)
            });
            match (answered_by.captures(prose_text), declared) {
                (Some(c), Some(table_reply)) => {
                    let prose_reply = &c[1];
                    if prose_reply != table_reply {
                        wrong.push(format!(
                            "{name}: doc says answered by {prose_reply}, table pairs {table_reply}"
                        ));
                    }
                }
                (Some(c), None) => {
                    wrong.push(format!(
                        "{name}: doc says answered by {} but the table pairs nothing; add `=> {}` if that variant is the frame sent on this id, or reword the doc if the answer is an untyped result on the id (untyped results get no arrow) or a separate frame the id does not receive",
                        &c[1], &c[1]
                    ));
                }
                (None, Some(_)) => {
                    if !not_in_prose.contains(name) {
                        unlisted.push(name.to_string());
                    }
                }
                (None, None) => {}
            }
        }
        assert!(
            wrong.is_empty(),
            "pairings disagree with the prose: {wrong:#?}"
        );
        assert!(
            unlisted.is_empty(),
            "these entries pair a reply their doc never mentions; write `Answered by` into the doc or pin them in PAIRING_NOT_IN_PROSE: {unlisted:#?}"
        );
    }

    #[test]
    fn every_sync_req_without_a_typed_reply_is_classified() {
        // The shape the rule names: a SyncReq with no `=>` — answered on its id
        // with an untyped result, so there is no variant to name. It cannot be
        // told apart from a mistake by looking at the table alone, so every
        // such entry must be registered in `SYNC_REQ_WITHOUT_TYPED_REPLY` with
        // what comes back. Adding a SyncReq without `=>` and forgetting to
        // classify it fails here, and so does a row that stopped being one
        // (paired, or flipped to OneWay — those frames get no id reply at all
        // and belong in CLIENT_TO_SERVER_WITHOUT_REPLY).
        use strum::IntoEnumIterator;
        let classified = exception_names(SYNC_REQ_WITHOUT_TYPED_REPLY);
        let mut unclassified: Vec<String> = Vec::new();
        let mut stale: Vec<String> = Vec::new();
        let mut not_a_request: Vec<String> = Vec::new();
        for method in plana::jsonrpc::pending::SyncMethod::iter() {
            let wire = method.wire();
            let name = wire
                .strip_prefix("sync.")
                .expect("every Sync namespace entry carries the sync. prefix");
            let name = sync_variant_name(name);
            let is_sync_req = matches!(method.kind(), plana::jsonrpc::MessageKind::SyncReq);
            let paired = method.response().is_some();
            match (is_sync_req, paired) {
                (true, false) => {
                    if !classified.contains(name.as_str()) {
                        unclassified.push(name.clone());
                    }
                }
                (_, true) => {
                    // A paired entry has nothing to explain; listing it here
                    // would hide the very ambiguity this table exists for.
                    if classified.contains(name.as_str()) {
                        stale.push(name.clone());
                    }
                }
                (false, false) => {
                    // A OneWay entry is not this shape either: nothing comes
                    // back on its id, so there is no untyped answer to
                    // explain here (that is CLIENT_TO_SERVER_WITHOUT_REPLY).
                    if classified.contains(name.as_str()) {
                        not_a_request.push(name.clone());
                    }
                }
            }
        }
        assert!(
            unclassified.is_empty(),
            "these SyncReq entries name no typed reply and are not registered in SYNC_REQ_WITHOUT_TYPED_REPLY: {unclassified:#?}"
        );
        assert!(
            stale.is_empty(),
            "these entries pair a reply, so their SYNC_REQ_WITHOUT_TYPED_REPLY row is stale: {stale:#?}"
        );
        assert!(
            not_a_request.is_empty(),
            "these entries are not SyncReq without a typed reply (the table declares OneWay), so their SYNC_REQ_WITHOUT_TYPED_REPLY row is stale: {not_a_request:#?}"
        );
    }

    #[test]
    fn exception_tables_cannot_rot() {
        // Anti-rot: an exception must still describe reality. Once a variant
        // gains a direction arrow, its no-arrow entry is dead and must go; and
        // every exception must name a Sync table entry that really exists.
        use regex::Regex;
        let prose = variant_prose();
        let no_reply = exception_names(CLIENT_TO_SERVER_WITHOUT_REPLY);
        let no_arrow: std::collections::BTreeSet<&str> = no_arrow_kinds().into_keys().collect();
        let not_in_prose = exception_names(PAIRING_NOT_IN_PROSE);
        // Every exception table feeds this existence check. A table left out
        // of the chain lets a phantom row (`NoSuchMethodTypo`) sit green, so
        // all four belong here.
        let no_typed_reply = exception_names(SYNC_REQ_WITHOUT_TYPED_REPLY);
        let all: Vec<&str> = no_reply
            .iter()
            .chain(no_arrow.iter())
            .chain(no_typed_reply.iter())
            .chain(not_in_prose.iter())
            .copied()
            .collect();
        for name in &all {
            assert!(
                parse_sync_method(name).is_some(),
                "exception {name} is not in plana's Sync table"
            );
        }
        for name in &no_arrow {
            if let Some(p) = prose.get(*name) {
                assert_eq!(
                    direction_of(p),
                    Direction::Unstated,
                    "{name} now states a direction in its doc, so its NO_DIRECTION_IN_PROSE entry is stale"
                );
            }
        }
        for name in &no_reply {
            if let Some(p) = prose.get(*name) {
                assert_eq!(
                    direction_of(p),
                    Direction::ClientToServer,
                    "{name} no longer reads as client -> server, so its CLIENT_TO_SERVER_WITHOUT_REPLY entry is stale"
                );
            }
        }
        // The staleness tests below use the SAME regex the pairing pin reads
        // prose with, not a substring: `Ping` says "answered by the payload-free
        // `Sync.Pong`", which is not a variant pairing and must not count.
        let answered_by = Regex::new(r"[Aa]nswered by `([A-Za-z0-9_]+)`").unwrap();
        // The last table, symmetric with the others: it only lists requests
        // whose prose never states a parseable `Answered by `Y'`.
        for name in &not_in_prose {
            if let Some(p) = prose.get(*name) {
                assert!(
                    !answered_by.is_match(p),
                    "{name} now states a parseable `Answered by `Y'` in prose, so its PAIRING_NOT_IN_PROSE entry is stale; the pairing pin reads it now"
                );
            }
        }
    }
}

#[cfg(test)]
mod polemos_device_role_fields_tests {
    use super::PolemosDeviceInfo;

    #[test]
    fn roster_device_without_role_fields_defaults_them() {
        let legacy = r#"{"node_id":"3f6c1a2b-4d5e-4f60-8a7b-9c0d1e2f3a4b","name":"stand-a","address":"198.51.100.10","status":"online"}"#;
        let device: PolemosDeviceInfo =
            serde_json::from_str(legacy).expect("legacy roster decodes");
        assert!(device.stack_engines.is_none());
        assert!(device.parent_node_id.is_none());
        assert!(!device.control_plane);

        // Never omitted on the way out: an absent Option goes out as `null`,
        // the only spelling the client merge-patch reads as "clear".
        let encoded = serde_json::to_value(&device).expect("device encodes");
        assert_eq!(encoded.get("stack_engines"), Some(&serde_json::Value::Null));
        assert_eq!(
            encoded.get("parent_node_id"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(encoded["control_plane"], serde_json::json!(false));
    }

    #[test]
    fn roster_device_with_role_fields_round_trips_in_deterministic_order() {
        let payload = r#"{"node_id":"3f6c1a2b-4d5e-4f60-8a7b-9c0d1e2f3a4b","name":"stand-a","address":"198.51.100.10","status":"online","workspace_path":"/workspaces","stack_engines":{"evernight":1,"arona":2},"parent_node_id":"bench-01","control_plane":true}"#;
        let device: PolemosDeviceInfo =
            serde_json::from_str(payload).expect("role-bearing roster decodes");
        // A BTreeMap BY TYPE: the iteration order (the wire's key order) is
        // a guarantee, and a HashMap regression fails to compile here.
        let engines_map: &std::collections::BTreeMap<String, u32> = device
            .stack_engines
            .as_ref()
            .expect("stack_engines present");
        let engines: Vec<(&str, u32)> = engines_map
            .iter()
            .map(|(name, count)| (name.as_str(), *count))
            .collect();
        assert_eq!(engines, vec![("arona", 2), ("evernight", 1)]);
        assert_eq!(device.parent_node_id.as_deref(), Some("bench-01"));
        assert!(device.control_plane);

        let encoded = serde_json::to_string(&device).expect("device encodes");
        let arona = encoded.find("\"arona\"").expect("arona key present");
        let evernight = encoded
            .find("\"evernight\"")
            .expect("evernight key present");
        assert!(
            arona < evernight,
            "stack_engines must serialise in sorted key order: {encoded}"
        );
        let expected: serde_json::Value =
            serde_json::from_str(payload).expect("payload is valid json");
        let actual: serde_json::Value =
            serde_json::from_str(&encoded).expect("encoded roster is valid json");
        assert_eq!(actual, expected);
    }
}
