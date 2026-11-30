/// Re-export shim (T1 decoupling 2026-10-27): lives in `plana_config`.
pub use plana_config::DEFAULT_NETWORK;

pub struct RuntimeTuningConfig {
    pub retry_backoff_secs: Vec<u64>,
    pub retry_interval_ms: u64,
    pub retry_max_count: u32,

    pub timeout_thresholds_secs: Vec<u64>,

    pub cache_default_size: usize,
    pub cache_max_size: usize,
    pub cache_ttl_secs: u64,

    pub task_queue_poll_intervals_ms: Vec<u64>,

    pub batch_default_size: usize,
    pub batch_wait_ms: u64,
    pub batch_processor_wait_ms: u64,

    pub dialogue_timeout_ms: u64,
    pub max_dialogue_history_len: usize,
    pub max_dialogue_records: usize,
    pub max_priority: u32,

    pub max_performance_reports: usize,

    pub llm_max_tokens: u32,
    pub llm_safety_filter_sample_size: usize,

    pub skill_max_retries: usize,

    pub negotiation_round_timeout_secs: u64,
    pub negotiation_total_timeout_secs: u64,
    pub max_message_length: usize, // 0 = unlimited (outer transport handles size limits)

    pub recovery_threshold_secs: u64,

    pub skill_chain_temperature: f32,

    /// Whether the skill-chain loop pins `tool_choice=required` on LLM calls
    /// that carry tool definitions. Reasoning ("thinking") model backends —
    /// e.g. DeepSeek V4 thinking mode — reject a forced tool_choice with
    /// HTTP 400 (`Thinking mode does not support this tool_choice`), so
    /// deployments routing skill chains through such models must set
    /// `SKILL_CHAIN_FORCE_TOOL_CHOICE=false` to let the model pick tools
    /// freely. Defaults to `true` (the historical behavior).
    pub skill_chain_force_tool_choice: bool,
}

fn parse_u64_list(s: &str) -> Vec<u64> {
    s.split(',').filter_map(|v| v.trim().parse().ok()).collect()
}

impl RuntimeTuningConfig {
    /// The knobs as this process is deployed: from the installed
    /// configuration store, falling back to each built-in default.
    ///
    /// This used to be `from_env`; the environment is deliberately no longer a
    /// source (see [`crate::deployment`]).
    pub fn from_deployment() -> Self {
        Self::from_lookup(&|key| crate::deployment::value(key))
    }

    /// The same knobs over an injected lookup (the store, or a test double).
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let retry_backoff_secs = lookup("plana.retry_backoff_secs")
            .map(|v| parse_u64_list(&v))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![5, 10, 30, 60, 120]);

        let task_queue_poll_intervals_ms = lookup("plana.task_queue_poll_intervals_ms")
            .map(|v| parse_u64_list(&v))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![100, 200, 500]);

        let timeout_thresholds_secs = lookup("plana.timeout_thresholds_secs")
            .map(|v| parse_u64_list(&v))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![300, 600, 7200]);

        Self {
            retry_backoff_secs,
            retry_interval_ms: lookup("plana.retry_interval_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
            retry_max_count: lookup("plana.retry_max_count")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3),

            timeout_thresholds_secs,

            cache_default_size: lookup("plana.cache_default_size")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
            cache_max_size: lookup("plana.cache_max_size")
                .and_then(|v| v.parse().ok())
                .unwrap_or(10000),
            cache_ttl_secs: lookup("plana.cache_ttl_secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3600),

            task_queue_poll_intervals_ms,

            batch_default_size: lookup("plana.batch_default_size")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100),
            batch_wait_ms: lookup("plana.batch_wait_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100),
            batch_processor_wait_ms: lookup("plana.batch_processor_wait_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(5000),

            dialogue_timeout_ms: lookup("plana.dialogue_timeout_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(300_000),
            max_dialogue_history_len: lookup("plana.max_dialogue_history_len")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100),
            max_dialogue_records: lookup("plana.max_dialogue_records")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
            max_priority: lookup("plana.max_priority")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100),

            max_performance_reports: lookup("plana.max_performance_reports")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100),

            llm_max_tokens: lookup("plana.llm_max_tokens")
                .and_then(|v| v.parse().ok())
                .unwrap_or(16384),
            llm_safety_filter_sample_size: lookup("plana.llm_safety_filter_sample_size")
                .and_then(|v| v.parse().ok())
                .unwrap_or(10000),

            skill_max_retries: lookup("plana.skill_max_retries")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3),

            negotiation_round_timeout_secs: lookup("plana.negotiation_round_timeout_secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(120),
            negotiation_total_timeout_secs: lookup("plana.negotiation_total_timeout_secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(600),
            max_message_length: lookup("plana.max_message_length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),

            recovery_threshold_secs: lookup("plana.recovery_threshold_secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(300),

            skill_chain_temperature: lookup("plana.skill_chain_temperature")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0),

            skill_chain_force_tool_choice: lookup("plana.skill_chain_force_tool_choice")
                .map(|v| {
                    !matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "no" | "off"
                    )
                })
                .unwrap_or(true),
        }
    }
}

pub struct StorageLifecycleConfig {
    pub conversation_ttl_days: u64,
    pub archived_conversation_retention_days: u64,
    pub orphan_conversation_ttl_days: u64,
    pub child_session_retention_days: u64,
    pub archived_message_retention_days: u64,
    pub max_dialogue_history_len: usize,
    pub max_dialogue_records: usize,
    pub dialogue_timeout_ms: u64,
    pub cleanup_interval_minutes: u64,
    pub retention_log_days: u64,
    pub chat_log_enabled: bool,
    pub chat_log_retention_days: u64,
    pub dialogue_event_retention_days: u64,
    pub agent_stale_days: u64,
    pub rbac_audit_retention_days: u64,
    pub model_usage_retention_days: u64,
    pub container_snapshot_retention_days: u64,
}

impl StorageLifecycleConfig {
    /// The knobs as this process is deployed: from the installed
    /// configuration store, falling back to each built-in default.
    ///
    /// This used to be `from_env`; the environment is deliberately no longer a
    /// source (see [`crate::deployment`]).
    pub fn from_deployment() -> Self {
        Self::from_lookup(&|key| crate::deployment::value(key))
    }

    /// The same knobs over an injected lookup — see
    /// [`RuntimeTuningConfig::from_lookup`].
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            conversation_ttl_days: lookup("plana.conversation_ttl_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(90),
            archived_conversation_retention_days: lookup(
                "plana.archived_conversation_retention_days",
            )
            .and_then(|v| v.parse().ok())
            .unwrap_or(7),
            orphan_conversation_ttl_days: lookup("plana.orphan_conversation_ttl_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            child_session_retention_days: lookup("plana.child_session_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(7),
            archived_message_retention_days: lookup("plana.archived_message_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(7),
            max_dialogue_history_len: lookup("plana.max_dialogue_history_len")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100),
            max_dialogue_records: lookup("plana.max_dialogue_records")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
            dialogue_timeout_ms: lookup("plana.dialogue_timeout_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(300_000),
            cleanup_interval_minutes: lookup("plana.cleanup_interval_minutes")
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            retention_log_days: lookup("plana.retention_log_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            chat_log_enabled: lookup("plana.chat_log_enabled")
                .and_then(|v| v.parse().ok())
                .unwrap_or(false),
            chat_log_retention_days: lookup("plana.chat_log_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(7),
            dialogue_event_retention_days: lookup("plana.dialogue_event_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            agent_stale_days: lookup("plana.agent_stale_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(7),
            rbac_audit_retention_days: lookup("plana.rbac_audit_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(90),
            model_usage_retention_days: lookup("plana.model_usage_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(90),
            container_snapshot_retention_days: lookup("plana.container_snapshot_retention_days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut errors = Vec::new();
        if self.conversation_ttl_days == 0 {
            errors.push("CONVERSATION_TTL_DAYS must be > 0".to_string());
        }
        if self.archived_conversation_retention_days == 0 {
            errors.push("ARCHIVED_CONVERSATION_RETENTION_DAYS must be > 0".to_string());
        }
        if self.cleanup_interval_minutes == 0 {
            errors.push("CLEANUP_INTERVAL_MINUTES must be > 0".to_string());
        }
        if self.max_dialogue_history_len == 0 {
            errors.push("MAX_DIALOGUE_HISTORY_LEN must be > 0".to_string());
        }
        if self.dialogue_timeout_ms == 0 {
            errors.push("DIALOGUE_TIMEOUT_MS must be > 0".to_string());
        }
        if self.retention_log_days == 0 {
            errors.push("RETENTION_LOG_DAYS must be > 0".to_string());
        }
        if self.dialogue_event_retention_days == 0 {
            errors.push("DIALOGUE_EVENT_RETENTION_DAYS must be > 0".to_string());
        }
        if self.agent_stale_days == 0 {
            errors.push("AGENT_STALE_DAYS must be > 0".to_string());
        }
        if self.rbac_audit_retention_days == 0 {
            errors.push("RBAC_AUDIT_RETENTION_DAYS must be > 0".to_string());
        }
        if self.model_usage_retention_days == 0 {
            errors.push("MODEL_USAGE_RETENTION_DAYS must be > 0".to_string());
        }
        if self.container_snapshot_retention_days == 0 {
            errors.push("CONTAINER_SNAPSHOT_RETENTION_DAYS must be > 0".to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

#[cfg(test)]
mod deployment_seam_tests {
    use super::*;

    /// The seam the migration introduced: the struct takes its values from the
    /// injected lookup, not from the process environment.
    /// MUT:lookup-ignored-in-from_lookup.
    #[test]
    fn from_lookup_reads_the_injected_source() {
        let tuning = RuntimeTuningConfig::from_lookup(&|key| match key {
            "plana.cache_ttl_secs" => Some("1800".to_string()),
            "plana.cache_max_size" => Some("42".to_string()),
            "plana.retry_backoff_secs" => Some("1,2,3".to_string()),
            _ => None,
        });
        assert_eq!(tuning.cache_ttl_secs, 1800);
        assert_eq!(tuning.cache_max_size, 42);
        assert_eq!(tuning.retry_backoff_secs, vec![1, 2, 3]);
        // An unset key keeps its built-in default.
        assert_eq!(tuning.cache_default_size, 1000);

        let lifecycle = StorageLifecycleConfig::from_lookup(&|key| match key {
            "plana.conversation_ttl_days" => Some("7".to_string()),
            _ => None,
        });
        assert_eq!(lifecycle.conversation_ttl_days, 7);
    }

    /// The hard cut on the REAL path.
    ///
    /// The module-level negative control asserts on `ConfigStore::plain`, which
    /// a regression inside `deployment::value()` would never touch: restoring an
    /// environment fallback there would tune the crate again while every store
    /// assertion stayed green (review R1 S1). This drives the path the crate
    /// actually uses — `from_deployment()` → `deployment::value()` — with the
    /// legacy variable set, and demands the default.
    /// MUT:value-falls-back-to-env.
    #[test]
    fn a_legacy_environment_value_cannot_tune_the_crate() {
        // SAFETY: test process; the variable is removed before returning, and
        // the assertion is that it is IGNORED, so a concurrent reader cannot
        // make this pass by accident.
        unsafe {
            std::env::set_var("CACHE_TTL_SECS", "9999");
            std::env::set_var("CONVERSATION_TTL_DAYS", "9999");
        }
        let tuning = RuntimeTuningConfig::from_deployment();
        let lifecycle = StorageLifecycleConfig::from_deployment();
        unsafe {
            std::env::remove_var("CACHE_TTL_SECS");
            std::env::remove_var("CONVERSATION_TTL_DAYS");
        }
        assert_eq!(
            tuning.cache_ttl_secs, 3600,
            "CACHE_TTL_SECS must no longer tune cache_ttl_secs"
        );
        assert_eq!(
            lifecycle.conversation_ttl_days, 90,
            "CONVERSATION_TTL_DAYS must no longer tune conversation_ttl_days"
        );
    }

    /// Nothing installed anywhere: every knob is its default, which is exactly
    /// what an unconfigured deployment had before the migration.
    #[test]
    fn from_deployment_without_a_store_is_all_defaults() {
        let tuning = RuntimeTuningConfig::from_deployment();
        assert_eq!(tuning.cache_ttl_secs, 3600);
        assert_eq!(tuning.batch_default_size, 100);
        assert_eq!(tuning.retry_max_count, 3);
    }
}

#[cfg(test)]
mod key_table_tests {
    use super::*;

    /// Every key the structs ask for must be declared.
    ///
    /// Review R3's S1: the first key table was generated from a single-line
    /// regex, so thirteen names that rustfmt had wrapped onto their own line
    /// were absent — unconfigurable through the file, silently ignored through
    /// the environment. This walks the REAL lookups of both structs and
    /// demands each key be declared. MUT:key-missing-from-table.
    #[test]
    fn every_lookup_key_is_declared() {
        use std::cell::RefCell;
        let asked: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let lookup = |key: &str| -> Option<String> {
            asked.borrow_mut().push(key.to_string());
            None
        };
        let _ = RuntimeTuningConfig::from_lookup(&lookup);
        let _ = StorageLifecycleConfig::from_lookup(&lookup);

        let asked = asked.into_inner();
        assert!(!asked.is_empty(), "the structs must ask for keys");
        let undeclared: Vec<&String> = asked
            .iter()
            .filter(|key| !crate::deployment::is_declared(key))
            .collect();
        assert!(
            undeclared.is_empty(),
            "these keys are read but not declared, so the file cannot set them: {undeclared:?}"
        );
    }

    /// And the reverse: a declared key that nothing reads is dead weight.
    #[test]
    fn every_declared_key_is_read() {
        use std::cell::RefCell;
        let asked: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let lookup = |key: &str| -> Option<String> {
            asked.borrow_mut().push(key.to_string());
            None
        };
        let _ = RuntimeTuningConfig::from_lookup(&lookup);
        let _ = StorageLifecycleConfig::from_lookup(&lookup);
        let asked = asked.into_inner();
        // Keys read directly through `deployment::value` outside the tuning
        // structs (currently only the TUI logger). The constant lives next to
        // its read site, so it is updated together with it.
        let mut read = asked;
        read.push(crate::logger::LOG_DIR_KEY.to_string());
        for (key, _) in crate::deployment::KEYS {
            assert!(
                read.iter().any(|used| used == key),
                "{key} is declared but nothing reads it"
            );
        }
    }
}
