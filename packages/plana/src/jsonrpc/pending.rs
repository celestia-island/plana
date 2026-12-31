use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use strum::{Display, EnumIter, EnumString};
use tokio::sync::oneshot;
use uuid::Uuid;

// ══════════════════════════════════════════════════════════════
// namespace!  macro  —  single source of truth for each namespace.
//
// Each line:   Variant  [as Kind]  [=> ResponseVariant]
//   - "as Kind"  defaults to SyncReq;  OneWay / AsyncReq for others.
//   - "=> Resp"  pairs request→response.
//   - No hand-written wire strings — derived from enum path.
//
// Generates:
//   1.  Inner enum (SyncMethod, CliMethod, …) with strum derives
//   2.  wire()  —  "{prefix}.{variant}"  in lowerCamel (`sync.serverVersion`,
//       `cli.status`, `device.terminalOpen`, …) per the 2026-12-29 ruling: the
//       workspace-sync dialect joins the `lowercase.dotted` service profile.
//       The Rust variant KEEPS its UpperCamel name — only the wire string
//       changes — so every alias, match arm and `paste` reference stands;
//       `FromStr` folds the first letter back up before `EnumString`. The
//       legacy `Tui` prefix still parses (see `FromStr`).
//   3.  kind() / is_one_way() / response()  for the inner enum
//   4.  Paste-based flat aliases on Method  (Method::SyncServerVersion)
//
// `#[macro_export]` (plus the `$crate::`-qualified bodies below) makes the
// macro usable from external crates: it resolves at the foundation crate root
// as `plana::namespace`. The former `plana_jsonrpc::namespace` and
// `plana::jsonrpc::namespace` paths no longer exist after the JSON-RPC layer
// was absorbed into `plana`. Invokers only need the
// `strum::{Display, EnumIter, EnumString}` derives in scope.
#[macro_export]
macro_rules! namespace {
    (
        $prefix:literal, $ns:ident, $inner:ident,
        $( $variant:ident $(as $kind:ident)? $(=> $response:ident)? ),* $(,)?
    ) => {
        #[derive(Debug,Clone,Copy,PartialEq,Eq,Hash,Display,EnumString,EnumIter)]
        #[strum(serialize_all = "camelCase")]
        pub enum $inner { $( $variant, )* }

        impl $inner {
            pub fn wire(self) -> &'static str {
                // lowerCamel wire names come from strum's Display (serialize_all above);
                // the dotted name is interned once per variant (197 in total) and leaked
                // so the signature stays `&'static str` for every caller.
                match self { $(Self::$variant => {
                    static NAME: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
                    NAME.get_or_init(|| Box::leak(format!("{}.{}", $crate::jsonrpc::pending::lower_ns($prefix), Self::$variant).into_boxed_str()))
                },)* }
            }
            pub fn kind(self) -> $crate::jsonrpc::pending::MessageKind {
                match self {
                    // The `let _ = stringify!($($kind)?);` lines are no-op
                    // disambiguators: they pin the optional `$kind`/`$response`
                    // fragment as used inside the arm, so the `$($x)?` optional
                    // repetition resolves deterministically at macro-expansion
                    // time. The actual value comes from the helper macro
                    // invocation on the next line.
                    $( Self::$variant => { let _ = stringify!($($kind)?); $crate::namespace_kind!($($kind)?) }, )*
                }
            }
            pub fn is_one_way(self) -> bool { matches!(self.kind(), $crate::jsonrpc::pending::MessageKind::OneWay) }
            pub fn response(self) -> Option<Self> {
                match self {
                    $( Self::$variant => { let _ = stringify!($($response)?); $crate::namespace_resp!($($response)?) }, )*
                }
            }
        }
    };
}

// Helper macros for `namespace!` above. They are referenced through
// `$crate::`-qualified paths inside `namespace!`'s expansion, so they must
// stay `#[macro_export]`ed to be resolvable when the expansion runs in an
// external crate; `#[doc(hidden)]` keeps them out of the public docs (they
// are not part of the intended consumer surface).
#[doc(hidden)]
#[macro_export]
macro_rules! namespace_kind {
    ($k:ident) => {
        $crate::jsonrpc::pending::MessageKind::$k
    };
    () => {
        $crate::jsonrpc::pending::MessageKind::SyncReq
    };
}
#[doc(hidden)]
#[macro_export]
macro_rules! namespace_resp {
    ($r:ident) => {
        Some(Self::$r)
    };
    () => {
        None
    };
}

// ══════════════════════════════════════════════════════════════
// Method enum — namespace wrapper
// ══════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    Sync(SyncMethod),
    Cli(CliMethod),
    Tool(ToolMethod),
    Skill(SkillMethod),
    Base(BaseMethod),
    Device(DeviceMethod),
    Screen(ScreenMethod),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    OneWay,
    SyncReq,
    AsyncReq,
}

// ── Per-namespace definitions ─────────────────────────────────

namespace!("Sync", Sync, SyncMethod,
    ServerVersion              as OneWay,
    ConnectHandshake           as SyncReq   => HandshakeAck,
    HandshakeAck               as OneWay,
    VersionMismatch            as OneWay,
    ScepterIdentity            as OneWay,
    StatePatch                 as OneWay,
    StateSnapshot              as OneWay,
    ChannelEvent               as OneWay,
    RequestGlobalSnapshot      as SyncReq   => GlobalSnapshot,
    GlobalSnapshot             as OneWay,
    RequestContainerSnapshot   as SyncReq   => ContainerSnapshot,
    ContainerSnapshot          as OneWay,
    RequestTasksSnapshot       as SyncReq   => TasksSnapshot,
    TasksSnapshot              as OneWay,
    RequestVmSnapshot          as SyncReq   => VmSnapshot,
    VmSnapshot                 as OneWay,
    RequestFullSnapshot        as SyncReq   => FullSnapshot,
    FullSnapshot               as OneWay,
    GetProvidersFromFs         as SyncReq   => ProvidersFromFsResponse,
    ProvidersFromFsResponse    as OneWay,
    GetModelsFromFs            as SyncReq   => ModelsFromFsResponse,
    ModelsFromFsResponse       as OneWay,
    GetUserConfig              as SyncReq   => UserConfigResponse,
    UserConfigResponse         as OneWay,
    ModelsSnapshot             as OneWay,
    ProvidersSnapshot          as OneWay,
    UserMessage                as OneWay,
    AgentResponse              as OneWay,
    AgentStreamingChunk        as OneWay,
    AgentThinkingStep          as OneWay,
    AgentReport                as OneWay,
    AgentReportReply           as SyncReq,
    AgentToolCall              as OneWay,
    AgentTransfer              as OneWay,
    AgentPatch                 as OneWay,
    AgentUpdate                as OneWay,
    AgentListResponse          as OneWay,
    AgentSnapshot              as OneWay,
    OrchestrationStatus        as OneWay,
    ToolResult                 as OneWay,
    ToolStream                 as OneWay,
    TaskCreated                as OneWay,
    TaskStatusUpdate           as OneWay,
    TaskPatch                  as OneWay,
    ContainerPatch             as OneWay,
    SystemMessage              as OneWay,
    AskHumanRequest            as OneWay,
    AskHumanReply              as AsyncReq  => AskHumanReplyResponse,
    AskHumanReplyResponse      as OneWay,
    HumanReviewRequest         as OneWay,
    HumanReviewResponse        as SyncReq,
    SkillChainStart            as OneWay,
    SkillChainStep             as OneWay,
    SkillChainComplete         as OneWay,
    YoloStart                  as AsyncReq  => YoloStartResponse,
    YoloStartResponse          as OneWay,
    YoloStop                   as AsyncReq  => YoloStopResponse,
    YoloStopResponse           as OneWay,
    YoloTerminate              as AsyncReq  => YoloTerminateResponse,
    YoloTerminateResponse      as OneWay,
    YoloStatus                 as AsyncReq  => YoloStatusResponse,
    YoloStatusResponse         as OneWay,
    YoloGetConfig              as AsyncReq  => YoloConfigResponse,
    YoloConfigResponse         as OneWay,
    YoloUpdateTask             as AsyncReq  => YoloUpdateTaskResponse,
    YoloUpdateTaskResponse     as OneWay,
    YoloSetTierInterval        as AsyncReq  => YoloSetTierIntervalResponse,
    YoloSetTierIntervalResponse as OneWay,
    YoloRunTierNow             as AsyncReq  => YoloRunTierNowResponse,
    YoloRunTierNowResponse     as OneWay,
    YoloCycleStep              as OneWay,
    YoloCycleComplete          as OneWay,
    YoloTaskStart              as OneWay,
    YoloTaskDone               as OneWay,
    YoloTaskError              as OneWay,
    OpenWorkspace              as SyncReq   => OpenWorkspaceResponse,
    OpenWorkspaceResponse      as OneWay,
    RequestWorkspaceStatus     as SyncReq   => WorkspaceStatus,
    WorkspaceStatus            as OneWay,
    ListAgents                 as SyncReq   => AgentListResponse,
    PolemosDeviceList          as OneWay,
    ListPolemosDevices         as SyncReq,
    RegisterPolemosDevice      as SyncReq   => RegisterPolemosDeviceResponse,
    RegisterPolemosDeviceResponse as OneWay,
    AuthLogin                  as SyncReq   => AuthLoginResponse,
    AuthLoginResponse          as OneWay,
    AuthRegister               as SyncReq   => AuthRegisterResponse,
    AuthRegisterResponse       as OneWay,
    AuthListUsers              as SyncReq   => AuthListUsersResponse,
    AuthListUsersResponse      as OneWay,
    AuthGetUser                as SyncReq   => AuthGetUserResponse,
    AuthGetUserResponse        as OneWay,
    AuthDeleteUser             as SyncReq   => AuthDeleteUserResponse,
    AuthDeleteUserResponse     as OneWay,
    AuthChangePassword         as SyncReq   => AuthChangePasswordResponse,
    AuthChangePasswordResponse as OneWay,
    Ping                       as SyncReq   => Pong,
    Pong                       as OneWay,
    UsagePeriodQuery           as SyncReq   => UsagePeriodResponse,
    UsagePeriodResponse        as OneWay,
    Layer2AgentList            as AsyncReq  => Layer2AgentListResponse,
    Layer2AgentListResponse    as OneWay,
    Layer2AgentToolTools       as AsyncReq  => Layer2AgentToolResponse,
    Layer2AgentToolResponse    as OneWay,
    Layer2AgentSkills          as AsyncReq  => Layer2AgentSkillsResponse,
    Layer2AgentSkillsResponse  as OneWay,
    GetUserPreferences         as SyncReq,
    SyncPreferences            as SyncReq,
    AudioPullProgress          as OneWay,
    AudioStatusChanged         as OneWay,
    VoiceEngineProgress        as OneWay,
    SwarmCursorProjection      as OneWay,
    ServerInfo                 as OneWay,
    CrossWorkspaceDenied       as OneWay,
    RequestBridgeNetwork       as SyncReq,
    RequestFileTree            as SyncReq,
    RequestFileRead            as SyncReq,
    // ── Office file-manager plane (2026-11-19) ──
    // Binary-safe read (RequestFileRead's UTF-8-lossy text corrupts
    // zip-based office documents) + the write family; handled by
    // scepter's raw-method arms, response payload is an untyped Value.
    RequestFileBytes           as SyncReq,
    FileWrite                  as SyncReq,
    FileMkdir                  as SyncReq,
    FileDelete                 as SyncReq,
    FileRename                 as SyncReq,
    RequestModelList           as SyncReq,
    RequestModelServerAction   as SyncReq,
    // Session-secret input (2026-12-31): scepter's raw-method arm stores one
    // conversation secret and answers with an untyped
    // `{ok, conversation_id, name, replaced, scanned}` Value
    // (`scepter/src/tui_connection/handlers/session_secret_handlers.rs`); chest forwards
    // it from `chat.injectSecret` (`shittim-chest/packages/chest-app/src/proxy/handlers/chat_secret.rs`).
    InjectSecret               as SyncReq,
    AgentChunkRange            as OneWay,
    AgentChunkCount            as OneWay,
    IndustrialTelemetryPush        as OneWay,
    IndustrialAlarmPush            as OneWay,
    IndustrialWriteApprovalPush    as OneWay,
    DashboardLayoutPush            as OneWay,
    ViewDataPush                   as OneWay,
    ViewInstancePush               as OneWay,
    PipelineProgress               as OneWay,
    PipelineDone                   as OneWay,
    ServerLogEntry             as OneWay,
    ContainerLogEntry          as OneWay,
    // ── Typed-envelope completeness (every `SyncMessage` variant) ──
    // `SyncMessage` in `plana-state-sync` is the typed envelope: the bridge
    // serializes each variant to wire method `Sync.<VariantName>`. Every
    // variant therefore needs an entry here or a downstream consumer cannot
    // `parse::<Method>()` it and silently falls back to "call".
    //
    // Kind and pairing are derived from each variant's own doc comment
    // (`gateway/tui_types/message/types/mod.rs`, `groups.rs`).
    //
    // KIND ANSWERS ONE QUESTION: does the server send a frame back on THIS
    // frame's own id? Not "does a related frame exist elsewhere" and not
    // "which way does it travel". So there are three shapes:
    //
    //   SyncReq / AsyncReq WITH `=> X`
    //     A frame comes back on this id and it has a typed variant to name.
    //     SyncReq blocks on it; AsyncReq receives it later through the
    //     pending-request registry.
    //
    //   SyncReq WITHOUT `=>`
    //     A frame comes back on this id, but as an untyped result — a bare
    //     `{devices: [...]}`, a file payload, a `{ok:true}`, a raw `Value`
    //     from a raw-method arm — so there is no variant to write after `=>`.
    //     Every such row is listed in `SYNC_REQ_WITHOUT_TYPED_REPLY` with what
    //     comes back; the pin fails on any SyncReq that omits `=>` without an
    //     entry there. A frame the server consumes WITHOUT answering on its
    //     id is not this shape: nothing ever comes back on that id, so it is
    //     `OneWay`.
    //
    //   OneWay
    //     Nothing ever comes back on this id, so there is nothing to wait
    //     for: server -> client pushes (no reply exists), plus the 15
    //     client -> server frames the receiver consumes without answering on
    //     their id, listed with the code that settles each one in
    //     `CLIENT_TO_SERVER_WITHOUT_REPLY`.
    //
    // Kind decides how the CLIENT frames the call: `PendingRegistry::request`
    // sends a UUID id, `PendingRegistry::prepare_notify` sends none. A frame
    // answered on its id is a request (with or without a typed reply to
    // name); a frame that never gets one is a notification.
    //
    // Direction is the main EVIDENCE for that rule, because most frames
    // nobody answers are server -> client pushes and most that are answered
    // go the other way: a doc saying `server -> client` is OneWay, and a doc
    // saying `client -> server` is SyncReq / AsyncReq. Direction is evidence,
    // not the definition — a `client -> server` frame the server consumes
    // without answering on its id is still OneWay (`NoaHandshakeResponse`,
    // `NoaAuthResponse`: the NOA round trip in
    // `celestia-types/src/ws/ui/noa.rs`, where the next message is a fresh
    // frame rather than a reply and `noa_handlers.rs` echoes no id; plus the
    // side-effect-only config/chat/workspace frames listed in
    // `CLIENT_TO_SERVER_WITHOUT_REPLY`), and a `client -> server` frame an
    // endpoint answers on its id with a bare `{ok}` is SyncReq without `=>`
    // (`HumanReviewResponse` answered by scepter's raw fast-path,
    // `AgentReportReply` answered by chest's proxy — both in
    // `SYNC_REQ_WITHOUT_TYPED_REPLY`).
    //
    // Seven variants state no direction at all in prose. Their kind cannot
    // come from the doc, so the pin table carries it explicitly:
    //   `TaskEstimateUpdated` — scepter's task service broadcasts it
    //     (`scepter/src/state_machine/task_service.rs`).
    //   `DashboardLayoutPush` — scepter's bridge invoker emits it
    //     (`scepter/src/agent_manager/bridge_invoker.rs`) and the session
    //     fan-out broadcasts it; chest only consumes it.
    //   `ViewDataPush` — same scepter path as `DashboardLayoutPush`.
    //   `ViewInstancePush` — same scepter path as `DashboardLayoutPush`.
    //   `PipelineProgress` — chest's pipeline lane, a progress push.
    //   `PipelineDone` — chest's pipeline lane, the closing push.
    //   `NoaEventSyncAck` — a payload-level ack (`last_event_id`).
    //
    // `plana-state-sync`'s `sync_method_table_tests` re-derives this table
    // from prose and carries four named exception tables, each entry with a
    // reason: `CLIENT_TO_SERVER_WITHOUT_REPLY` (15),
    // `NO_DIRECTION_IN_PROSE` (7), `SYNC_REQ_WITHOUT_TYPED_REPLY` (16),
    // `PAIRING_NOT_IN_PROSE` (11).
    // Entries whose variant has no `SyncMessage` arm at all (23 of them, the
    // chest-only and raw-`Value` surfaces) are listed in
    // `TABLE_ONLY_EXCEPTIONS` instead, and every other entry is checked
    // against its own doc comment there.
    //
    // An entry and its `flat_aliases!` line are a pair, but only one side
    // fails loudly: dropping the TABLE entry is a compile error (`E0599` on
    // `Method::Sync<Variant>`), while dropping the ALIAS line compiles clean.
    // `every_sync_entry_has_a_flat_alias` reads both lists out of this file
    // and refuses either kind of shrinkage, so do not delete one side alone.
    Layer2AgentToolPrompt as AsyncReq       => Layer2AgentToolPromptResponse,
    Layer2AgentToolPromptResponse as OneWay,
    Layer2AgentSkillPrompt as AsyncReq      => Layer2AgentSkillPromptResponse,
    Layer2AgentSkillPromptResponse as OneWay,
    PromptRegistryList                      => PromptRegistryListResponse,
    PromptRegistryListResponse as OneWay,
    PromptRegistryGet                       => PromptRegistryGetResponse,
    PromptRegistryGetResponse as OneWay,
    CustomAgentList                         => CustomAgentListResponse,
    CustomAgentListResponse as OneWay,
    SubscribeCustomAgent                    => SubscribeCustomAgentResponse,
    SubscribeCustomAgentResponse as OneWay,
    UnsubscribeCustomAgent                  => UnsubscribeCustomAgentResponse,
    UnsubscribeCustomAgentResponse as OneWay,
    StreamingTail as OneWay,
    AutoModeUpdate as OneWay,
    TaskEstimateUpdated as OneWay,
    ConfigureLlmProvider                    => LlmProviderConfigured,
    LlmProviderConfigured as OneWay,
    RenameProvider                          => ProviderRenamed,
    ProviderRenamed as OneWay,
    EditProvider                            => ProviderEdited,
    ProviderEdited as OneWay,
    DeleteProvider                          => ProviderDeleted,
    ProviderDeleted as OneWay,
    ListConfiguredProviders                 => ConfiguredProvidersList,
    ConfiguredProvidersList as OneWay,
    UpdateModelProviderConfig               => ModelProviderConfigUpdated,
    ModelProviderConfigUpdated as OneWay,
    ValidateEndpoint                        => EndpointValidated,
    EndpointValidated as OneWay,
    UsagePeriodUpdate as OneWay,
    RetryAgentRequest as OneWay,
    UndoRequest as OneWay,
    ReloadProviderConfig as OneWay,
    ReloadModelConfig as OneWay,
    UpdateUserConfig as OneWay,
    ReloadUserConfig as OneWay,
    ReloadAllAgentConfigs as OneWay,
    ReloadAgentConfig as OneWay,
    ListKeys                                => KeysListResponse,
    KeysListResponse as OneWay,
    SaveApiKey as OneWay,
    DeleteApiKey as OneWay,
    GetApiKeyInfo                           => ApiKeyInfoResponse,
    ApiKeyInfoResponse as OneWay,
    SearchRequest                           => SearchResponse,
    SearchResponse as OneWay,
    MemoryStoreRequest                      => MemoryStoreResponse,
    MemoryStoreResponse as OneWay,
    MemoryQueryRequest                      => MemoryQueryResponse,
    MemoryQueryResponse as OneWay,
    MemoryDeleteRequest                     => MemoryDeleteResponse,
    MemoryDeleteResponse as OneWay,
    ConversationStarted as OneWay,
    RequestRecentMessages                   => MessagesResponse,
    RequestOlderMessages                    => MessagesResponse,
    MessagesResponse as OneWay,
    CreateKnowledgeBase                     => CreateKnowledgeBaseResponse,
    CreateKnowledgeBaseResponse as OneWay,
    AddDocument                             => AddDocumentResponse,
    AddDocumentResponse as OneWay,
    QueryKnowledgeBase                      => QueryKnowledgeBaseResponse,
    QueryKnowledgeBaseResponse as OneWay,
    CreateSubscription                      => CreateSubscriptionResponse,
    CreateSubscriptionResponse as OneWay,
    SyncSubscription                        => SyncSubscriptionResponse,
    SyncSubscriptionResponse as OneWay,
    DeleteSubscription                      => DeleteSubscriptionResponse,
    DeleteSubscriptionResponse as OneWay,
    GetKnowledgeBase                        => GetKnowledgeBaseResponse,
    GetKnowledgeBaseResponse as OneWay,
    ListKnowledgeBases                      => ListKnowledgeBasesResponse,
    ListKnowledgeBasesResponse as OneWay,
    DeleteKnowledgeBase                     => DeleteKnowledgeBaseResponse,
    DeleteKnowledgeBaseResponse as OneWay,
    IndustrialDiscoveryPush as OneWay,
    SwitchWorkspace                         => SwitchWorkspaceResponse,
    SwitchWorkspaceResponse as OneWay,
    SetClientCwd as OneWay,
    PushWorkspaceFiles                      => PushWorkspaceFilesAck,
    PushWorkspaceFilesAck as OneWay,
    RequestWorkspaceFiles as OneWay,
    WorkspaceReady as OneWay,
    RequestNoaHandshake as OneWay,
    NoaHandshakeResponse as OneWay,
    NoaAuthRequest as OneWay,
    NoaAuthResponse as OneWay,
    NoaReady as OneWay,
    NoaEventSync as OneWay,
    NoaEventSyncAck as OneWay,
    FileTree as OneWay,
    FileRead as OneWay,
    BridgeNetwork as OneWay,
    BadgeTransition as OneWay,
    WebUiControl                            => WebUiControlResponse,
    WebUiControlResponse as OneWay,
    WebUiStatus as OneWay,
    RequestWebUiStatus                      => WebUiStatus,
    SubscribeContainerLogs                  => SubscribeContainerLogsResponse,
    SubscribeContainerLogsResponse as OneWay,
    UnsubscribeContainerLogs                => UnsubscribeContainerLogsResponse,
    UnsubscribeContainerLogsResponse as OneWay,
    SubscribeServerLogs                     => SubscribeServerLogsResponse,
    SubscribeServerLogsResponse as OneWay,
    UnsubscribeServerLogs                   => UnsubscribeServerLogsResponse,
    UnsubscribeServerLogsResponse as OneWay,
    ArbiterStatus                           => ArbiterStatusResponse,
    ArbiterStatusResponse as OneWay,
    ArbiterLockdown                         => ArbiterLockdownResponse,
    ArbiterLockdownResponse as OneWay,
    ArbiterRestore                          => ArbiterRestoreResponse,
    ArbiterRestoreResponse as OneWay,
);

namespace!(
    "Cli",
    Cli,
    CliMethod,
    Status,
    ChatHistory,
    TimelineList,
    TimelineShow,
    RecentChats,
    ListPolemosDevices,
    SessionStats,
    SessionPurge,
    SessionVacuum,
    Search,
    TraceChain,
    ListTools,
    ListSkills,
    ListWorkspaces,
    OpenWorkspace,
    SwitchWorkspace,
);

namespace!("Tool", Tool, ToolMethod,
    CallTool         as AsyncReq => ToolCallResult,
    ToolCallResult   as OneWay,
    ListTools        as SyncReq  => ToolsListResponse,
    ToolsListResponse as OneWay,
);

namespace!("Skill", Skill, SkillMethod,
    CallSkill         as AsyncReq => SkillCallResult,
    SkillCallResult   as OneWay,
    ListSkills        as SyncReq  => SkillsListResponse,
    SkillsListResponse as OneWay,
);

namespace!("Base", Base, BaseMethod,
    Heartbeat        as SyncReq => HeartbeatAck,
    HeartbeatAck     as OneWay,
    Error            as OneWay,
    Ack              as OneWay,
);

namespace!("Device", Device, DeviceMethod,
    PolemosRegister   as SyncReq => PolemosRegisterAck,
    PolemosRegisterAck as OneWay,
    Heartbeat         as SyncReq => HeartbeatAck,
    HeartbeatAck      as OneWay,
    TerminalOpen      as SyncReq => TerminalReady,
    TerminalReady     as OneWay,
    TerminalInput     as OneWay,
    TerminalResize    as OneWay,
    TerminalPoll      as SyncReq => TerminalPollResult,
    TerminalPollResult as OneWay,
    TerminalClose     as SyncReq => TerminalCloseAck,
    TerminalCloseAck  as OneWay,
    FileList          as SyncReq => FileListResult,
    FileListResult    as OneWay,
    FileDownload      as SyncReq => FileDownloadResult,
    FileDownloadResult as OneWay,
    FileUpload        as SyncReq => FileUploadResult,
    FileUploadResult  as OneWay,
    Ping              as SyncReq => Pong,
    Pong              as OneWay,
    WebrtcOffer       as SyncReq => WebrtcAnswer,
    WebrtcAnswer      as OneWay,
    WebrtcIce         as OneWay,
    SubscribeOutput   as OneWay,
    TerminalList      as SyncReq,
    TerminalOutput    as OneWay,
    Error             as OneWay,
);

namespace!(
    "Screen",
    Screen,
    ScreenMethod,
    Offer as OneWay,
    Answer as OneWay,
    Ice as OneWay,
    IceCandidate as OneWay,
);

// ══════════════════════════════════════════════════════════════
// Generated flat aliases on Method (via paste)
// ══════════════════════════════════════════════════════════════

macro_rules! flat_aliases {
    ($ns:ident, $inner:ident, $($variant:ident),* $(,)?) => {
        impl Method {
            // The paste-generated aliases mix namespaces and variants
            // (e.g. `SyncServerVersion`); keep the mixed case.
            $( paste::paste! { #[allow(non_upper_case_globals)] pub const [<$ns $variant>]: Method = Method::$ns($inner::$variant); } )*
        }
    };
}

flat_aliases!(
    Sync,
    SyncMethod,
    ServerVersion,
    ConnectHandshake,
    HandshakeAck,
    VersionMismatch,
    ScepterIdentity,
    StatePatch,
    StateSnapshot,
    ChannelEvent,
    RequestGlobalSnapshot,
    GlobalSnapshot,
    RequestContainerSnapshot,
    ContainerSnapshot,
    RequestTasksSnapshot,
    TasksSnapshot,
    RequestVmSnapshot,
    VmSnapshot,
    RequestFullSnapshot,
    FullSnapshot,
    GetProvidersFromFs,
    ProvidersFromFsResponse,
    GetModelsFromFs,
    ModelsFromFsResponse,
    GetUserConfig,
    UserConfigResponse,
    ModelsSnapshot,
    ProvidersSnapshot,
    UserMessage,
    AgentResponse,
    AgentStreamingChunk,
    AgentThinkingStep,
    AgentReport,
    AgentReportReply,
    AgentToolCall,
    AgentTransfer,
    AgentPatch,
    AgentUpdate,
    AgentListResponse,
    AgentSnapshot,
    OrchestrationStatus,
    ToolResult,
    ToolStream,
    TaskCreated,
    TaskStatusUpdate,
    TaskPatch,
    ContainerPatch,
    SystemMessage,
    AskHumanRequest,
    AskHumanReply,
    AskHumanReplyResponse,
    HumanReviewRequest,
    HumanReviewResponse,
    SkillChainStart,
    SkillChainStep,
    SkillChainComplete,
    YoloStart,
    YoloStartResponse,
    YoloStop,
    YoloStopResponse,
    YoloTerminate,
    YoloTerminateResponse,
    YoloStatus,
    YoloStatusResponse,
    YoloGetConfig,
    YoloConfigResponse,
    YoloUpdateTask,
    YoloUpdateTaskResponse,
    YoloSetTierInterval,
    YoloSetTierIntervalResponse,
    YoloRunTierNow,
    YoloRunTierNowResponse,
    YoloCycleStep,
    YoloCycleComplete,
    YoloTaskStart,
    YoloTaskDone,
    YoloTaskError,
    OpenWorkspace,
    OpenWorkspaceResponse,
    RequestWorkspaceStatus,
    WorkspaceStatus,
    ListAgents,
    PolemosDeviceList,
    ListPolemosDevices,
    RegisterPolemosDevice,
    RegisterPolemosDeviceResponse,
    AuthLogin,
    AuthLoginResponse,
    AuthRegister,
    AuthRegisterResponse,
    AuthListUsers,
    AuthListUsersResponse,
    AuthGetUser,
    AuthGetUserResponse,
    AuthDeleteUser,
    AuthDeleteUserResponse,
    AuthChangePassword,
    AuthChangePasswordResponse,
    Ping,
    Pong,
    UsagePeriodQuery,
    UsagePeriodResponse,
    Layer2AgentList,
    Layer2AgentListResponse,
    Layer2AgentToolTools,
    Layer2AgentToolResponse,
    Layer2AgentSkills,
    Layer2AgentSkillsResponse,
    GetUserPreferences,
    SyncPreferences,
    AudioPullProgress,
    AudioStatusChanged,
    VoiceEngineProgress,
    SwarmCursorProjection,
    ServerInfo,
    CrossWorkspaceDenied,
    RequestBridgeNetwork,
    RequestFileTree,
    RequestFileRead,
    RequestFileBytes,
    FileWrite,
    FileMkdir,
    FileDelete,
    FileRename,
    RequestModelList,
    RequestModelServerAction,
    InjectSecret,
    AgentChunkRange,
    AgentChunkCount,
    IndustrialTelemetryPush,
    IndustrialAlarmPush,
    IndustrialWriteApprovalPush,
    DashboardLayoutPush,
    ViewDataPush,
    ViewInstancePush,
    PipelineProgress,
    PipelineDone,
    ServerLogEntry,
    ContainerLogEntry,
    // ── Typed-envelope completeness (mirrors the Sync table above) ──
    Layer2AgentToolPrompt,
    Layer2AgentToolPromptResponse,
    Layer2AgentSkillPrompt,
    Layer2AgentSkillPromptResponse,
    PromptRegistryList,
    PromptRegistryListResponse,
    PromptRegistryGet,
    PromptRegistryGetResponse,
    CustomAgentList,
    CustomAgentListResponse,
    SubscribeCustomAgent,
    SubscribeCustomAgentResponse,
    UnsubscribeCustomAgent,
    UnsubscribeCustomAgentResponse,
    StreamingTail,
    AutoModeUpdate,
    TaskEstimateUpdated,
    ConfigureLlmProvider,
    LlmProviderConfigured,
    RenameProvider,
    ProviderRenamed,
    EditProvider,
    ProviderEdited,
    DeleteProvider,
    ProviderDeleted,
    ListConfiguredProviders,
    ConfiguredProvidersList,
    UpdateModelProviderConfig,
    ModelProviderConfigUpdated,
    ValidateEndpoint,
    EndpointValidated,
    UsagePeriodUpdate,
    RetryAgentRequest,
    UndoRequest,
    ReloadProviderConfig,
    ReloadModelConfig,
    UpdateUserConfig,
    ReloadUserConfig,
    ReloadAllAgentConfigs,
    ReloadAgentConfig,
    ListKeys,
    KeysListResponse,
    SaveApiKey,
    DeleteApiKey,
    GetApiKeyInfo,
    ApiKeyInfoResponse,
    SearchRequest,
    SearchResponse,
    MemoryStoreRequest,
    MemoryStoreResponse,
    MemoryQueryRequest,
    MemoryQueryResponse,
    MemoryDeleteRequest,
    MemoryDeleteResponse,
    ConversationStarted,
    RequestRecentMessages,
    RequestOlderMessages,
    MessagesResponse,
    CreateKnowledgeBase,
    CreateKnowledgeBaseResponse,
    AddDocument,
    AddDocumentResponse,
    QueryKnowledgeBase,
    QueryKnowledgeBaseResponse,
    CreateSubscription,
    CreateSubscriptionResponse,
    SyncSubscription,
    SyncSubscriptionResponse,
    DeleteSubscription,
    DeleteSubscriptionResponse,
    GetKnowledgeBase,
    GetKnowledgeBaseResponse,
    ListKnowledgeBases,
    ListKnowledgeBasesResponse,
    DeleteKnowledgeBase,
    DeleteKnowledgeBaseResponse,
    IndustrialDiscoveryPush,
    SwitchWorkspace,
    SwitchWorkspaceResponse,
    SetClientCwd,
    PushWorkspaceFiles,
    PushWorkspaceFilesAck,
    RequestWorkspaceFiles,
    WorkspaceReady,
    RequestNoaHandshake,
    NoaHandshakeResponse,
    NoaAuthRequest,
    NoaAuthResponse,
    NoaReady,
    NoaEventSync,
    NoaEventSyncAck,
    FileTree,
    FileRead,
    BridgeNetwork,
    BadgeTransition,
    WebUiControl,
    WebUiControlResponse,
    WebUiStatus,
    RequestWebUiStatus,
    SubscribeContainerLogs,
    SubscribeContainerLogsResponse,
    UnsubscribeContainerLogs,
    UnsubscribeContainerLogsResponse,
    SubscribeServerLogs,
    SubscribeServerLogsResponse,
    UnsubscribeServerLogs,
    UnsubscribeServerLogsResponse,
    ArbiterStatus,
    ArbiterStatusResponse,
    ArbiterLockdown,
    ArbiterLockdownResponse,
    ArbiterRestore,
    ArbiterRestoreResponse,
);
flat_aliases!(
    Cli,
    CliMethod,
    Status,
    ChatHistory,
    TimelineList,
    TimelineShow,
    RecentChats,
    ListPolemosDevices,
    SessionStats,
    SessionPurge,
    SessionVacuum,
    Search,
    TraceChain,
    ListTools,
    ListSkills,
    ListWorkspaces,
    OpenWorkspace,
    SwitchWorkspace
);
flat_aliases!(
    Tool,
    ToolMethod,
    CallTool,
    ToolCallResult,
    ListTools,
    ToolsListResponse
);
flat_aliases!(
    Skill,
    SkillMethod,
    CallSkill,
    SkillCallResult,
    ListSkills,
    SkillsListResponse
);
flat_aliases!(Base, BaseMethod, Heartbeat, HeartbeatAck, Error, Ack);
flat_aliases!(
    Device,
    DeviceMethod,
    PolemosRegister,
    PolemosRegisterAck,
    Heartbeat,
    HeartbeatAck,
    TerminalOpen,
    TerminalReady,
    TerminalInput,
    TerminalResize,
    TerminalPoll,
    TerminalPollResult,
    TerminalClose,
    TerminalCloseAck,
    FileList,
    FileListResult,
    FileDownload,
    FileDownloadResult,
    FileUpload,
    FileUploadResult,
    Ping,
    Pong,
    WebrtcOffer,
    WebrtcAnswer,
    WebrtcIce,
    SubscribeOutput,
    TerminalList,
    TerminalOutput,
    Error,
);
flat_aliases!(Screen, ScreenMethod, Offer, Answer, Ice, IceCandidate);

// ══════════════════════════════════════════════════════════════
// Method impl — delegates to inner
// ══════════════════════════════════════════════════════════════

impl Method {
    pub fn method_name(self) -> &'static str {
        match self {
            Method::Sync(m) => m.wire(),
            Method::Cli(m) => m.wire(),
            Method::Tool(m) => m.wire(),
            Method::Skill(m) => m.wire(),
            Method::Base(m) => m.wire(),
            Method::Device(m) => m.wire(),
            Method::Screen(m) => m.wire(),
        }
    }
    pub fn kind(self) -> MessageKind {
        match self {
            Method::Sync(m) => m.kind(),
            Method::Cli(m) => m.kind(),
            Method::Tool(m) => m.kind(),
            Method::Skill(m) => m.kind(),
            Method::Base(m) => m.kind(),
            Method::Device(m) => m.kind(),
            Method::Screen(m) => m.kind(),
        }
    }
    pub fn is_one_way(self) -> bool {
        matches!(self.kind(), MessageKind::OneWay)
    }
    pub fn response(self) -> Option<Method> {
        match self {
            Method::Sync(m) => m.response().map(Method::Sync),
            Method::Cli(m) => m.response().map(Method::Cli),
            Method::Tool(m) => m.response().map(Method::Tool),
            Method::Skill(m) => m.response().map(Method::Skill),
            Method::Base(m) => m.response().map(Method::Base),
            Method::Device(m) => m.response().map(Method::Device),
            Method::Screen(m) => m.response().map(Method::Screen),
        }
    }
}

/// The wire namespace prefix: lowerCamel everywhere (`sync`, `cli`, …),
/// for every namespace — the built-in ones and any an external crate declares
/// through `namespace!`. Only the first letter folds; the rest is untouched.
#[must_use]
pub fn lower_ns(prefix: &str) -> String {
    let mut chars = prefix.chars();
    match chars.next() {
        Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
        None => prefix.to_string(),
    }
}

/// Fold a wire action's first letter to lowerCamel: strum's `EnumString`
/// derives from the variant name under `serialize_all = "camelCase"`, so it
/// resolves `serverVersion` (and also accepts the legacy UpperCamel
/// `ServerVersion`, which this helper normalizes away).
fn lower_first(action: &str) -> std::borrow::Cow<'_, str> {
    let mut chars = action.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() => {
            std::borrow::Cow::Owned(first.to_ascii_lowercase().to_string() + chars.as_str())
        }
        Some(_) => std::borrow::Cow::Borrowed(action),
        None => std::borrow::Cow::Borrowed(action),
    }
}

impl std::str::FromStr for Method {
    type Err = strum::ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (ns, action) = s
            .split_once('.')
            .ok_or(strum::ParseError::VariantNotFound)?;
        // strum resolves the camelCase serialization; a legacy UpperCamel
        // action (`ServerVersion`) is folded to it (`serverVersion`).
        let action = lower_first(action);
        Ok(match ns {
            // `Tui` is the pre-2026-12-29 spelling of the sync namespace; it
            // still parses so an un-upgraded peer's frames are readable.
            "tui" | "Tui" | "sync" | "Sync" => Method::Sync(action.parse()?),
            "cli" | "Cli" => Method::Cli(action.parse()?),
            "tool" | "Tool" => Method::Tool(action.parse()?),
            "skill" | "Skill" => Method::Skill(action.parse()?),
            "base" | "Base" => Method::Base(action.parse()?),
            "device" | "Device" => Method::Device(action.parse()?),
            "screen" | "Screen" => Method::Screen(action.parse()?),
            _ => return Err(strum::ParseError::VariantNotFound),
        })
    }
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.method_name())
    }
}

// ══════════════════════════════════════════════════════════════
// PendingRegistry
// ══════════════════════════════════════════════════════════════

pub struct PendingHandle {
    pub id: Uuid,
    rx: oneshot::Receiver<Value>,
}
impl PendingHandle {
    pub async fn wait(self) -> Result<Value, oneshot::error::RecvError> {
        self.rx.await
    }
}

/// Soft ceiling on live pending entries (audit R1-JR-8): at the ceiling
/// the OLDEST entry is evicted (its receiver errors with "registry
/// evicted a stale pending"), so the map can never grow without bound
/// no matter how many deferred ops are registered without resolution.
const MAX_PENDING_ENTRIES: usize = 10_000;

pub struct PendingRegistry {
    pending: HashMap<Uuid, oneshot::Sender<Value>>,
    /// Insertion order for FIFO eviction at [`MAX_PENDING_ENTRIES`].
    insertion_order: VecDeque<Uuid>,
}

impl PendingRegistry {
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            insertion_order: VecDeque::new(),
        }
    }
    pub fn prepare_notify(method: Method, params: Value) -> Value {
        serde_json::json!({"jsonrpc":"2.0","method":method.method_name(),"params":params})
    }
    pub fn request(&mut self, method: Method, params: Value) -> (Value, PendingHandle) {
        let (h, id) = self.register_pending();
        (
            serde_json::json!({"jsonrpc":"2.0","id":id.to_string(),"method":method.method_name(),"params":params}),
            h,
        )
    }
    pub fn request_async(&mut self, method: Method, params: Value) -> (Value, PendingHandle) {
        self.request(method, params)
    }
    pub fn on_response(&mut self, id: &str, result: Value) -> bool {
        Uuid::parse_str(id)
            .ok()
            .and_then(|u| self.pending.remove(&u))
            .map(|tx| {
                let _ = tx.send(result);
            })
            .is_some()
    }
    pub fn on_error(&mut self, id: &str, error: Value) -> bool {
        self.on_response(id, serde_json::json!({"__error":error}))
    }
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    fn register_pending(&mut self) -> (PendingHandle, Uuid) {
        // Audit R1-JR-8: evict the oldest entry at the cap so the map
        // cannot grow without bound.
        while self.pending.len() >= MAX_PENDING_ENTRIES {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.pending.remove(&oldest);
            } else {
                break;
            }
        }
        let id = Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        self.insertion_order.push_back(id);
        (PendingHandle { id, rx }, id)
    }
}
impl Default for PendingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UpperCamel variant name of a lowerCamel wire action (the flat
    /// aliases and the source tables are spelled UpperCamel).
    fn upper_first(action: &str) -> std::borrow::Cow<'_, str> {
        let mut chars = action.chars();
        match chars.next() {
            Some(first) => {
                std::borrow::Cow::Owned(first.to_ascii_uppercase().to_string() + chars.as_str())
            }
            None => std::borrow::Cow::Borrowed(action),
        }
    }

    #[test]
    fn test_wire_from_enum_path() {
        // Wire names are lowerCamel (2026-12-29 ruling); the Rust variant stays UpperCamel.
        assert_eq!(
            Method::Sync(SyncMethod::ServerVersion).method_name(),
            "sync.serverVersion"
        );
        assert_eq!(
            Method::SyncServerVersion.method_name(),
            "sync.serverVersion"
        ); // flat alias
        assert_eq!(Method::Cli(CliMethod::Status).method_name(), "cli.status");
        assert_eq!(Method::CliStatus.method_name(), "cli.status");
        assert_eq!(
            Method::Tool(ToolMethod::CallTool).method_name(),
            "tool.callTool"
        );
    }
    #[test]
    fn test_parse_roundtrip() {
        assert_eq!(
            "sync.serverVersion"
                .parse::<Method>()
                .unwrap()
                .method_name(),
            "sync.serverVersion"
        );
        assert_eq!(
            "cli.status".parse::<Method>().unwrap().method_name(),
            "cli.status"
        );
        assert_eq!(
            "device.terminalOpen"
                .parse::<Method>()
                .unwrap()
                .method_name(),
            "device.terminalOpen"
        );
    }
    /// The pre-ruling UpperCamel spelling still PARSES (an un-upgraded peer's
    /// frames stay readable), but nothing emits it any more.
    /// MUT:legacy-wire-parse
    #[test]
    fn test_legacy_upper_wire_still_parses() {
        assert_eq!(
            "Sync.ServerVersion".parse::<Method>().unwrap(),
            Method::SyncServerVersion
        );
        assert_eq!(
            "Tui.ServerVersion".parse::<Method>().unwrap(),
            Method::SyncServerVersion
        );
    }
    #[test]
    fn test_kind() {
        assert_eq!(SyncMethod::ServerVersion.kind(), MessageKind::OneWay);
        assert_eq!(SyncMethod::ConnectHandshake.kind(), MessageKind::SyncReq);
        assert_eq!(SyncMethod::YoloStart.kind(), MessageKind::AsyncReq);
        assert_eq!(Method::SyncServerVersion.kind(), MessageKind::OneWay);
    }
    #[test]
    fn test_response() {
        assert_eq!(
            SyncMethod::ConnectHandshake.response(),
            Some(SyncMethod::HandshakeAck)
        );
        assert_eq!(SyncMethod::Ping.response(), Some(SyncMethod::Pong));
        assert_eq!(SyncMethod::ServerVersion.response(), None);
        assert_eq!(Method::SyncServerVersion.response(), None);
    }
    #[tokio::test]
    async fn test_pending() {
        let mut r = PendingRegistry::new();
        let (f, h) = r.request(Method::CliStatus, Value::Null);
        r.on_response(f["id"].as_str().unwrap(), serde_json::json!({"ok":true}));
        assert_eq!(h.wait().await.unwrap(), serde_json::json!({"ok":true}));
    }

    // ══════════════════════════════════════════════════════════════
    // Table / flat-alias agreement
    // ══════════════════════════════════════════════════════════════
    //
    // A namespace entry and its `flat_aliases!` line are two hand-written
    // copies of the same name. Dropping the TABLE entry is a compile error
    // (`E0599` on `Method::Sync<Variant>`), but dropping only the ALIAS line
    // compiles clean — nothing names it. This pin reads the file itself so
    // neither side can shrink alone.
    //
    // It lives here, beside the macro that generates the aliases, so the
    // `include_str!` stays inside one crate: `plana-state-sync` is published,
    // and a path into a sibling checkout does not exist in a packaged crate.
    const PENDING_SRC: &str = include_str!("pending.rs");

    /// Names in one `flat_aliases!` block, in declaration order.
    fn alias_names(src: &str, namespace: &str) -> Vec<String> {
        // Scan for `flat_aliases!(` then take lines until the first line that
        // is exactly `);` at column 0. Splitting on the literal `);` instead
        // would truncate the list at the first comment containing it.
        let start = src
            .split("flat_aliases!(")
            .skip(1)
            .find(|blk| {
                // The macro call line ends right after the paren, so the
                // namespace is the first NON-EMPTY line of the block.
                blk.lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    // The namespace line carries a trailing comma.
                    .is_some_and(|first| first.trim_end_matches(',') == namespace)
            })
            .unwrap_or_else(|| panic!("no flat_aliases! block for {namespace}"));
        let mut names = Vec::new();
        for line in start.lines().skip(1) {
            if line == ");" {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            names.push(trimmed.trim_end_matches(',').to_string());
        }
        names
    }

    #[test]
    fn every_sync_entry_has_a_flat_alias() {
        use strum::IntoEnumIterator;
        // The block opens with the namespace (`Sync`) then the inner enum
        // (`SyncMethod`); neither is a variant name.
        let aliased: std::collections::BTreeSet<String> = alias_names(PENDING_SRC, "Sync")
            .into_iter()
            .filter(|n| n != "Sync" && n != "SyncMethod")
            .collect();
        let tabled: std::collections::BTreeSet<String> = SyncMethod::iter()
            .map(|m| {
                // wire() is lowerCamel (`sync.requestFullSnapshot`); the flat
                // alias is the UpperCamel variant name. Fold the first letter
                // back up so the two sets are comparable.
                let action = m
                    .wire()
                    .strip_prefix("sync.")
                    .expect("every Sync entry carries the sync. prefix")
                    .to_string();
                upper_first(&action).into_owned()
            })
            .collect();
        let missing: Vec<&str> = tabled
            .iter()
            .map(String::as_str)
            .filter(|n| !aliased.contains(*n))
            .collect();
        let extra: Vec<&String> = aliased.iter().filter(|a| !tabled.contains(*a)).collect();
        assert!(
            missing.is_empty(),
            "these Sync table entries have no flat alias (add them to flat_aliases!): {missing:#?}"
        );
        assert!(
            extra.is_empty(),
            "these flat aliases have no Sync table entry: {extra:#?}"
        );
    }

    #[test]
    fn test_prepare_notify() {
        let f =
            PendingRegistry::prepare_notify(Method::SyncAgentReport, serde_json::json!({"x":1}));
        assert!(f.get("id").is_none());
        assert_eq!(f["method"], "sync.agentReport");
    }
}
