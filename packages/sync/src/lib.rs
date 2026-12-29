//! 全局状态树同步状态机 —— 联机游戏式的客户端/服务端状态同步设施。
//!
//! arona 的通信协调核心。提供两套同步机制：
//!
//! - **同步上下文（高频状态同步）**：服务端权威的状态树，客户端声明视口
//!   （path 前缀），服务端推送增量 patch（`PatchOp`）+ 周期全量快照兜底。
//!   适合状态类数据（agents、devices、conversations 等）。
//!
//! - **推送上下文（低频按需查询）**：topic 订阅制的事件流频道，
//!   适合时间序列数据（logs、reports、streaming chunks 等）。
//!
//! ## 结构
//!
//! - [`patch`] —— JSON-Merge-Patch 合并 + diff 生成（RFC 7396 变体）。
//!   **实现已迁 yuuka**（`yuuka::patch` / `yuuka::merge` / `yuuka::diff`
//!   / `yuuka::path`），本模块为兼容重导出层，pub 表面与使用路径不变。
//! - [`snapshot`] —— 视口路径前缀匹配 + 子树裁剪。**实现已迁 yuuka**
//!   （`yuuka::viewport`），本模块为兼容重导出层，pub 表面与使用路径
//!   不变。
//! - [`tree`] —— 单个隔离树实例（scope = workspace 全局 / user 私有）。
//! - [`registry`] —— 树实例表，懒加载 + 空闲回收 reaper。
//! - [`store`] —— 叶子持久化 trait（NoopStore / MemoryStore / 消费方自定义）。
//! - [`session`] —— 客户端会话（视口 + 频道订阅 + 双 scope）。
//! - [`channel`] —— 推送上下文：topic → method 映射表 + 事件包装。
//! - [`state_bridge`] —— 同步上下文的服务端推送 writer。
//! - [`domains`] —— 域适配器（agents / devices / conversations）。

pub mod catalog;
pub mod domains;
pub mod patch;
pub mod registry;
pub mod snapshot;
pub mod store;
pub mod tree;

// ═══════════════════════════════════════════════════════════════
//  Re-exports
// ═══════════════════════════════════════════════════════════════

pub use patch::{PatchKind, PatchOp};
pub use registry::StateTreeRegistry;
pub use store::{MemoryStore, NoopStore, StateStore};
pub use tree::{PatchEvent, ScopeKey, ScopeOwner, StateTree};

// ═══════════════════════════════════════════════════════════════
//  Wire protocol constants
// ═══════════════════════════════════════════════════════════════

/// JSON-RPC method name for state patch notifications.
pub const METHOD_STATE_PATCH: &str = "sync.statePatch";
/// JSON-RPC method name for state snapshot notifications.
pub const METHOD_STATE_SNAPSHOT: &str = "sync.stateSnapshot";
/// JSON-RPC method name for channel event notifications.
pub const METHOD_CHANNEL_EVENT: &str = "sync.channelEvent";

/// RPC method for subscribing to state viewports.
pub const RPC_STATE_SUBSCRIBE: &str = "state.subscribe";
/// RPC method for unsubscribing from state viewports.
pub const RPC_STATE_UNSUBSCRIBE: &str = "state.unsubscribe";
/// RPC method for subscribing to channels.
pub const RPC_CHANNEL_SUBSCRIBE: &str = "channel.subscribe";
/// RPC method for unsubscribing from channels.
pub const RPC_CHANNEL_UNSUBSCRIBE: &str = "channel.unsubscribe";

/// Periodic full-snapshot fallback interval (server pushes viewport snapshot
/// every this duration as a self-healing mechanism).
pub const SNAPSHOT_TICK_SECS: u64 = 3;

/// Topic → JSON-RPC method mapping for the push context (channel) layer.
///
/// Maps server-push notification method names to snake_case topic names.
/// State-snapshot methods are deliberately excluded (they belong to the
/// sync context, not the push context).
pub const ALL_TOPICS: &[(&str, &str)] = &[
    ("sync.agentStreamingChunk", "agent_streaming"),
    ("sync.agentThinkingStep", "agent_thinking"),
    ("sync.agentToolCall", "agent_tool_call"),
    ("sync.toolResult", "tool_result"),
    ("sync.toolStream", "tool_stream"),
    ("sync.skillChainStart", "skill_chain"),
    ("sync.skillChainStep", "skill_chain"),
    ("sync.skillChainComplete", "skill_chain"),
    ("sync.yoloCycleStep", "yolo_cycle"),
    ("sync.yoloCycleComplete", "yolo_cycle"),
    ("sync.taskCreated", "task"),
    ("sync.taskStatusUpdate", "task"),
    ("sync.serverLogEntry", "server_logs"),
    ("sync.containerLogEntry", "container_logs"),
    ("sync.agentReport", "reports"),
    ("sync.industrialTelemetryPush", "industrial_telemetry"),
    ("sync.industrialAlarmPush", "industrial_alarm"),
    (
        "sync.industrialWriteApprovalPush",
        "industrial_write_approval",
    ),
    ("sync.humanReviewRequest", "human_review"),
    ("sync.systemMessage", "system_notification"),
    ("sync.audioPullProgress", "audio_pull_progress"),
    ("sync.voiceEngineProgress", "voice_engine_progress"),
    ("sync.swarmCursorProjection", "swarm_cursor"),
];

/// Look up the channel topic name for a given JSON-RPC method.
/// Returns `None` if the method is not an event-stream method.
pub fn topic_for_method(method: &str) -> Option<&'static str> {
    ALL_TOPICS
        .iter()
        .find(|(m, _)| *m == method)
        .map(|(_, t)| *t)
}

#[cfg(test)]
mod topic_tests {
    use super::*;

    #[test]
    fn system_message_maps_to_system_notification_topic() {
        assert_eq!(
            topic_for_method("sync.systemMessage"),
            Some("system_notification")
        );
    }

    #[test]
    fn voice_engine_progress_maps_to_its_topic() {
        assert_eq!(
            topic_for_method("sync.voiceEngineProgress"),
            Some("voice_engine_progress")
        );
    }

    #[test]
    fn swarm_cursor_projection_maps_to_its_topic() {
        assert_eq!(
            topic_for_method("sync.swarmCursorProjection"),
            Some("swarm_cursor")
        );
    }

    #[test]
    fn tool_stream_maps_to_its_topic() {
        assert_eq!(topic_for_method("sync.toolStream"), Some("tool_stream"));
    }
}
