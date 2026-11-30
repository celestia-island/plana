//! plana's deployment tuning, read from one configuration file.
//!
//! `plana-core` is a library: its "environment" is whatever embeds it
//! (entelecheia, the RPC server, a test harness). So the migration here is a
//! **seam**, not an entry point — the embedder installs a
//! [`kirino_config::ConfigStore`] once, and the tuning knobs resolve from that
//! store instead of the process environment:
//!
//! ```no_run
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // `PLANA_CONFIG=/etc/celestia/plana.toml`
//! let _ = plana_core::deployment::install(plana_core::deployment::load()?);
//! # Ok(()) }
//! ```
//!
//! # Hard cut
//!
//! None of the knobs keeps an environment slot. An embedder that still exports
//! `CACHE_TTL_SECS` or `CONVERSATION_TTL_DAYS` gets the built-in default, not
//! its value: one source of truth, and the file is it. Installing nothing is
//! also legitimate — every knob has a default, which is exactly what an
//! unconfigured deployment got before.
//!
//! `PLANA_CONFIG` itself is the A-class boot root (which file to read) and
//! remains an environment variable by design.

use std::sync::OnceLock;

use kirino_config::{ConfigError, ConfigStore, KeySpec, Schema};

/// The environment variable naming the configuration file (A-class boot root).
pub const CONFIG_ENV: &str = "PLANA_CONFIG";

/// Every tuning knob this crate reads, with the environment name it used to
/// come from.
///
/// The keys are `plana.<lowercased environment name>`: a flat namespace, because
/// several knobs are read by more than one struct and they were always the same
/// environment variable. Splitting them per struct would invent two sources for
/// one value.
pub const KEYS: &[(&str, &str)] = &[
    ("plana.agent_stale_days", "AGENT_STALE_DAYS"),
    (
        "plana.archived_conversation_retention_days",
        "ARCHIVED_CONVERSATION_RETENTION_DAYS",
    ),
    (
        "plana.archived_message_retention_days",
        "ARCHIVED_MESSAGE_RETENTION_DAYS",
    ),
    ("plana.batch_default_size", "BATCH_DEFAULT_SIZE"),
    ("plana.batch_processor_wait_ms", "BATCH_PROCESSOR_WAIT_MS"),
    ("plana.batch_wait_ms", "BATCH_WAIT_MS"),
    ("plana.cache_default_size", "CACHE_DEFAULT_SIZE"),
    ("plana.cache_max_size", "CACHE_MAX_SIZE"),
    ("plana.cache_ttl_secs", "CACHE_TTL_SECS"),
    ("plana.chat_log_enabled", "CHAT_LOG_ENABLED"),
    ("plana.chat_log_retention_days", "CHAT_LOG_RETENTION_DAYS"),
    (
        "plana.child_session_retention_days",
        "CHILD_SESSION_RETENTION_DAYS",
    ),
    ("plana.cleanup_interval_minutes", "CLEANUP_INTERVAL_MINUTES"),
    (
        "plana.container_snapshot_retention_days",
        "CONTAINER_SNAPSHOT_RETENTION_DAYS",
    ),
    ("plana.conversation_ttl_days", "CONVERSATION_TTL_DAYS"),
    (
        "plana.dialogue_event_retention_days",
        "DIALOGUE_EVENT_RETENTION_DAYS",
    ),
    ("plana.dialogue_timeout_ms", "DIALOGUE_TIMEOUT_MS"),
    ("plana.llm_max_tokens", "LLM_MAX_TOKENS"),
    (
        "plana.llm_safety_filter_sample_size",
        "LLM_SAFETY_FILTER_SAMPLE_SIZE",
    ),
    ("plana.max_dialogue_history_len", "MAX_DIALOGUE_HISTORY_LEN"),
    ("plana.max_dialogue_records", "MAX_DIALOGUE_RECORDS"),
    ("plana.max_message_length", "MAX_MESSAGE_LENGTH"),
    ("plana.max_performance_reports", "MAX_PERFORMANCE_REPORTS"),
    ("plana.max_priority", "MAX_PRIORITY"),
    (
        "plana.model_usage_retention_days",
        "MODEL_USAGE_RETENTION_DAYS",
    ),
    (
        "plana.negotiation_round_timeout_secs",
        "NEGOTIATION_ROUND_TIMEOUT_SECS",
    ),
    (
        "plana.negotiation_total_timeout_secs",
        "NEGOTIATION_TOTAL_TIMEOUT_SECS",
    ),
    (
        "plana.orphan_conversation_ttl_days",
        "ORPHAN_CONVERSATION_TTL_DAYS",
    ),
    (
        "plana.rbac_audit_retention_days",
        "RBAC_AUDIT_RETENTION_DAYS",
    ),
    ("plana.recovery_threshold_secs", "RECOVERY_THRESHOLD_SECS"),
    ("plana.retention_log_days", "RETENTION_LOG_DAYS"),
    ("plana.retry_backoff_secs", "RETRY_BACKOFF_SECS"),
    ("plana.retry_interval_ms", "RETRY_INTERVAL_MS"),
    ("plana.retry_max_count", "RETRY_MAX_COUNT"),
    (
        "plana.skill_chain_force_tool_choice",
        "SKILL_CHAIN_FORCE_TOOL_CHOICE",
    ),
    ("plana.skill_chain_temperature", "SKILL_CHAIN_TEMPERATURE"),
    ("plana.skill_max_retries", "SKILL_MAX_RETRIES"),
    (
        "plana.task_queue_poll_intervals_ms",
        "TASK_QUEUE_POLL_INTERVALS_MS",
    ),
    ("plana.timeout_thresholds_secs", "TIMEOUT_THRESHOLDS_SECS"),
    (crate::logger::LOG_DIR_KEY, "LOG_DIR"),
];

/// plana's declared keys.
///
/// ```
/// # use kirino_config::Schema;
/// let schema = plana_core::deployment::schema();
/// assert!(schema.validate().is_ok());
/// assert_eq!(schema.keys().len(), plana_core::deployment::KEYS.len());
/// ```
#[must_use]
pub fn schema() -> Schema {
    Schema::new(
        KEYS.iter()
            // No `.env(..)`: the cut is deliberate (see the module docs).
            .map(|(key, _)| KeySpec::plain(key))
            .collect(),
    )
}

/// Read the configuration file named by [`CONFIG_ENV`].
///
/// A missing file is not an error — every knob has a default. A malformed file,
/// an unknown key, or a value that will not decrypt **is**.
pub fn load() -> Result<ConfigStore, ConfigError> {
    ConfigStore::builder()
        .schema(schema())
        .file_from_env(CONFIG_ENV)
        .load()
}

/// Install the store for the process. Call once, early.
///
/// Returns the store back when one was already installed, so the caller can
/// tell "someone else won" from "install failed". (`Result<(), ConfigStore>`
/// would put a 152-byte value in the error arm of a function that never
/// errors that way.)
pub fn install(store: ConfigStore) -> Option<ConfigStore> {
    STORE.set(store).err()
}

/// The installed store, if [`install`] ran.
#[must_use]
pub fn store() -> Option<&'static ConfigStore> {
    STORE.get()
}

/// Resolve one key from the installed store (`None` when nothing is installed
/// or the key is unset — both mean "use the built-in default").
#[must_use]
pub(crate) fn value(key: &str) -> Option<String> {
    // R4's residual: the two-way guards walk the `from_lookup` closures, so a
    // future struct calling `value()` directly for an undeclared key would
    // slip past them. This turns that into a loud failure in the builds where
    // a developer would notice (tests and debug runs), which is the only place
    // a new call site gets written.
    debug_assert!(
        is_declared(key),
        "{key} is read from the deployment store but not declared in KEYS: the file would \
         reject it as unknown and the old environment variable no longer serves it"
    );
    store()?.plain(key)
}

/// Whether `key` is one this crate declares.
///
/// A `lookup(..)` call for a key that is not declared here would be silently
/// unconfigurable — the file would reject the name as unknown while the old
/// environment variable no longer serves it. `every_lookup_key_is_declared`
/// pins that.
#[must_use]
pub fn is_declared(key: &str) -> bool {
    KEYS.iter().any(|(declared, _)| *declared == key)
}

/// The key for an environment name, for callers that kept the old constant.
#[must_use]
pub fn key_for_env(env: &str) -> Option<&'static str> {
    KEYS.iter()
        .find(|(_, name)| *name == env)
        .map(|(key, _)| *key)
}

static STORE: OnceLock<ConfigStore> = OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("plana-core-deployment-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn the_schema_validates() {
        schema().validate().expect("plana's declarations are legal");
    }

    #[test]
    fn every_key_is_unique_and_namespaced() {
        let mut seen = std::collections::HashSet::new();
        for (key, env) in KEYS {
            assert!(
                key.starts_with("plana."),
                "{key} must live in the plana namespace"
            );
            assert!(seen.insert(*key), "{key} is declared twice");
            assert_eq!(key_for_env(env), Some(*key));
        }
    }

    #[test]
    fn a_file_supplies_a_tuning_value() {
        let dir = scratch("file");
        let path = dir.join("plana.toml");
        std::fs::write(&path, "[plana]\ncache_ttl_secs = \"1800\"\n").expect("write");
        let store = ConfigStore::builder()
            .schema(schema())
            .file(&path)
            .load()
            .expect("load");
        assert_eq!(store.plain("plana.cache_ttl_secs").as_deref(), Some("1800"));
    }

    #[test]
    fn the_old_environment_names_no_longer_serve_anything() {
        // The negative control for the cut. MUT:tuning-env-slot-restored.
        let dir = scratch("hard-cut");
        let path = dir.join("plana.toml");
        std::fs::write(&path, "[plana]\n").expect("write");
        unsafe {
            std::env::set_var("CACHE_TTL_SECS", "9999");
            std::env::set_var("CONVERSATION_TTL_DAYS", "9999");
        }
        let store = ConfigStore::builder()
            .schema(schema())
            .file(&path)
            .load()
            .expect("load");
        assert!(store.plain("plana.cache_ttl_secs").is_none());
        assert!(store.plain("plana.conversation_ttl_days").is_none());
        unsafe {
            std::env::remove_var("CACHE_TTL_SECS");
            std::env::remove_var("CONVERSATION_TTL_DAYS");
        }
    }

    #[test]
    fn an_undeclared_key_refuses_the_load() {
        let dir = scratch("unknown");
        let path = dir.join("plana.toml");
        std::fs::write(&path, "[plana]\ncache_ttl_sec = \"1\"\n").expect("write");
        assert!(
            ConfigStore::builder()
                .schema(schema())
                .file(&path)
                .load()
                .is_err()
        );
    }

    #[test]
    // `debug_assert!` is compiled out under `--release`, so the pill only has
    // meaning where the guard exists. Without this gate
    // `cargo test --release` fails on a test that is correctly not panicking.
    #[cfg(debug_assertions)]
    #[should_panic(expected = "not declared in KEYS")]
    fn an_undeclared_key_is_a_loud_failure_in_developer_builds() {
        // R4's residual, pinned: a direct `value()` call for a key the table
        // does not declare must not quietly return None (which would look
        // exactly like "unset" and lose the setting).
        let _ = value("plana.this_key_does_not_exist");
    }

    #[test]
    fn nothing_installed_means_no_override() {
        assert!(store().is_none());
        assert!(value("plana.cache_ttl_secs").is_none());
    }
}
