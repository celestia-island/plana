//! State and wire types for the entelecheia platform.
//!
//! This crate owns the plain data that flows between the agent runtime, the
//! gateway and the TUI dashboard: agent lifecycle, tool configuration, gateway
//! messages and the snapshot/patch model behind the dashboard. Every type here
//! is `Serialize`/`Deserialize` data with no business logic, which is what lets
//! those components share one definition instead of translating between three.
//!
//! What lives here, module by module:
//! - `agent`: agent kinds and categories, plus per-instance state and the two
//!   status axes (`AgentInfo`, `AgentStatus`, `WorkStatus`).
//! - `tools`: tool metadata and invocation contracts (`ToolInfo`,
//!   `ToolCallRequest`, `ToolCallResponse`), mandatory-prompt injection, and
//!   the todo/compression payloads.
//! - `gateway`: the `Message` union (Base, Agent, Tool, Skill, Node, Monitor,
//!   Sync, Conversation) and the `tui_types` snapshot/patch model for agents,
//!   containers, providers, knowledge bases and tasks.
//! - `types`: task status; `doc_loader`: per-tool markdown docs;
//!   `agent_context`: the in-process agent handle; `agent_error`: a re-export
//!   shim over the error taxonomy defined in `plana_core`.
//!
//! What does not live here: the primitive id, tier and error types come from
//! `plana_core`, the canonical agent list from `plana_domain_agent`, and the
//! generic protocol foundation is re-exported wholesale as `plana`.
#![allow(clippy::type_complexity)]

// The crate's own name as a path root. `SyncMessage` is declared with
// `yuuka::derive_enum!` + `#[macro_export]`, and the exported `auto!` helper
// embeds its field types verbatim — `crate::` there would mean the *calling*
// crate (clippy::crate_in_macro_def), so the declaration names this crate.
extern crate self as plana_state_sync;

/// Agent kinds, categories and per-instance state; see `AgentInfo` and `Agent`.
pub mod agent;
/// The in-process agent handle (`AgentContext`); deliberately not a wire type.
pub mod agent_context;
/// Re-export shim: `AgentErrorCode` and `StructuredAgentError` live in `plana_core`.
///
/// The root surface is what external consumers (the engine) name, so it is
/// pinned by a consumer-shaped doctest — the 0.5.1 publish shipped the
/// vocabulary re-export inside `agent_error` only, and nothing in this
/// crate's tests (which resolve through `self`) noticed until the engine's
/// compile broke on the root path.
pub mod agent_error;
/// The runtime agent identity: builtin enum or plugin-carried folder
/// (the L2 plugin platform's non-hardcoded key).
pub mod agent_key;
/// Reads per-tool markdown docs from disk and folds them into `ToolInfo`.
pub mod doc_loader;
/// The gateway `Message` union and the `tui_types` snapshot/patch model.
pub mod gateway;
/// Tool definitions, invocation envelopes, prompt injection and todo markers.
pub mod tools;
/// Task status and its parse error; `ModelTier` is re-exported from `plana_core`.
pub mod types;

pub use agent::{
    Agent, AgentCategory, AgentInfo, AgentRegisterRequest, AgentStatus, AgentUnregisterRequest,
    CustomAgentId, WorkStatus,
};
pub use agent_context::AgentContext;
// The context vocabularies join the code enum at the crate root: the engine
// writes them through this re-export (scepter's `reason_label` maps onto
// them), and a module-only path would compile green while the root surface
// silently lags — exactly the gap the published 0.5.1 shipped with.
pub use agent_error::{
    AgentErrorCode, AgentErrorReason, AgentInterruptReason, StructuredAgentError,
};
pub use agent_key::{AgentKey, InvalidAgentKey, PLUGIN_PREFIX};
pub use doc_loader::{ToolDoc, ToolDocLoader};
pub use gateway::{
    AgentMessage, AskAnswerSource, BaseMessage, ClientCapability, ClientNodeInfo,
    ConversationMessage, CosmosContainerInfo, CosmosOperationLogEntry, FilePayload, Message,
    MetricsData, MonitorMessage, NodeInfo, NodeMessage, PolemosDeviceInfo, REPORT_ORIGIN_YOLO_TICK,
    ReportProvenance, ReportSelection, ReportType, RetryReason, RouteInfo, SkillMessage,
    SkillStage, SyncMessage, SystemNotification, ToolMessage, ToolStreamKind,
    tui_types::{
        ActorClaims, AgentPatch, AgentSnapshot, AgentUpdateParams, AuthUserInfo, CompletionOutcome,
        ConfiguredProvider, ContainerInfo, ContainerPatch, ContainerSnapshot, CustomAgentInfo,
        EntrypointApiConfigInfo, EntrypointConfigInfo, EntrypointDefaultsInfo, FileTarget,
        FileTargetKind, FileTreeEntry, GlobalSnapshot, HistoryMessage, HostMetrics,
        IndustrialAlarmEvent, IndustrialDiscoveryPhase, IndustrialSensorReading, KeyInfo,
        KeyMetadata, KnowledgeBaseFilters, KnowledgeBaseInfo, KnowledgeBaseStatus, Layer2AgentInfo,
        Layer2SkillInfo, Layer2ToolInfo, LogEntryData, MaxConcurrentInfo, MessagesPage,
        ModelFsInfo, ModelFsPricing, ModelInfo, NoaEvent, PeriodType, PromptLevel,
        PromptRegistryDoc, PromptRegistryItem, ProviderCapabilitiesInfo, ProviderFsInfo,
        ProviderInfo, ProviderLimitsInfo, QuotaInfo, RateRuleInfo, RequestState, SearchHit,
        SearchResponse, TaskInfo, TaskPatch, TasksSnapshot, ThinkingStepEntry, TuiAgentInfo,
        UsagePeriodData, UserInfo, WorkspaceGitStatus, WorkspaceNode, WorkspaceTokenUsage,
        WriteApprovalRisk,
        knowledge_base::{
            AddDocumentRequest, AddDocumentResponse, CreateKnowledgeBaseRequest,
            CreateKnowledgeBaseResponse, CreateSubscriptionRequest, CreateSubscriptionResponse,
            DeleteKnowledgeBaseResponse, DeleteSubscriptionResponse, DocumentStatus,
            EmbeddingModel, QueryKnowledgeBaseRequest, QueryKnowledgeBaseResponse,
            QueryResultChunk, SubscriptionStatus, SubscriptionType, SyncSubscriptionRequest,
            SyncSubscriptionResponse,
        },
        message::SyncMessage as GatewaySyncMessage,
        yolo::{
            YoloFullConfig, YoloTaskResult, YoloTaskStatus, YoloTaskTier, YoloTierConfig,
            YoloTierStatus, YoloTierTaskConfig,
        },
    },
};
/// Re-export of the `plana` protocol foundation this crate is built on, so a
/// consumer can name both through `plana_state_sync` alone.
pub use plana;
pub use tools::{
    CompressedContext, MarkedTodoItem, MarkerStrategy, PreserveState, PromptInjectionPolicy,
    SkillInfo, SkillLocation, TodoMarker, ToolCallMode, ToolCallRequest, ToolCallResponse,
    ToolConfig, ToolInfo, ToolLocation, ToolMaturity, ToolParameters, ToolPromptInjector,
    ToolVisibility,
};
pub use types::{ModelTier, TaskStatus, UnknownTaskStatusError};
