//! plana's non-tuning deployment settings — paths, sockets, proxy, WebSocket —
//! read from one configuration file.
//!
//! plana-core carries its own `deployment` module for the tuning knobs
//! (`RuntimeTuningConfig` / `StorageLifecycleConfig`). This module hosts
//! everything else plana reads, in the crate everything already depends on:
//! `plana-config` is the base of the workspace dependency graph, so no crate
//! needs a new dependency to reach it.
//!
//! # The embedder's contract
//!
//! Each module owns a schema, and the unknown-key guard is per store — so ONE
//! file must be loaded through ONE merged schema and installed into BOTH
//! modules. This module provides the merge:
//!
//! This crate sits BELOW plana-core in the dependency graph, so the example
//! here cannot name `plana_core` — the working two-module example lives in
//! `tests/deployment_install.rs`, and `load_merged` takes whatever keys the
//! embedder's other modules declare:
//!
//! ```no_run
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // `PLANA_CONFIG=/etc/celestia/plana.toml`. Merge this module's keys with
//! // whatever the embedding crates declare — plana-core's tuning keys come
//! // from `plana_core::deployment::schema().keys().to_vec()`, named by the embedder,
//! // which depends on both crates.
//! let extra = vec![kirino_config::KeySpec::plain("plana.cache_ttl_secs")];
//! let store = plana_config::deployment::load_merged(extra)?;
//! let _ = plana_config::deployment::install(store);
//! # Ok(()) }
//! ```
//!
//! # Hard cut
//!
//! None of these keys keeps an environment slot (verified 2026-11-30: no
//! systemd unit on either deployment node sets any of the old names). The old
//! names are recorded per key so a migrating operator can find what replaced
//! them; they no longer work. Embedders that install nothing get the same
//! defaults as before.
//!
//! # Secrets
//!
//! `proxy.password` is declared a secret: it is held redacted and zeroized,
//! and the file may carry it as an `age:v1:` ciphertext — which is the point
//! of moving a proxy credential out of a unit file.

use std::sync::OnceLock;

use kirino_config::{ConfigError, ConfigStore, KeySpec, Schema};

/// The environment variable naming the configuration file (A-class boot root).
pub const CONFIG_ENV: &str = "PLANA_CONFIG";

/// Every non-tuning deployment key this workspace reads, with the environment
/// name it used to come from.
pub const KEYS: &[(&str, &str, bool)] = &[
    // … geo/IP databases (rpc_server::network, rpc_server::geo)
    ("plana.geoip_db_path", "GEOIP_DB_PATH", false),
    ("plana.asn_db_path", "ASN_DB_PATH", false),
    // The self-geo endpoint's own switch and its offline database. Both are
    // deployment-shape values: the operator drops the xdb at a path they
    // choose (the shipped files are ~11 MB, far too large to live in a
    // checkout) and opens the endpoint; an unconfigured deployment keeps the
    // endpoint answering 404 rather than guessing a path.
    // NOTE the value form: write it QUOTED —
    //   geoip_self_enabled = "true"
    // The store hands values back as strings, so a bare TOML boolean
    // (`= true`) is read as absent and the endpoint silently stays 404,
    // with no error anywhere. Same for every other boolean-looking key in
    // this table.
    ("plana.geoip_self_enabled", "GEOIP_SELF_ENABLED", false),
    ("plana.ip2region_db_path", "IP2REGION_DB_PATH", false),
    // … sockets (jsonrpc transports, bootloader stack, context config)
    (
        "plana.jsonrpc_persistent_timeout_secs",
        "JSONRPC_PERSISTENT_TIMEOUT_SECS",
        false,
    ),
    (
        "plana.entelecheia_socket_dir",
        "ENTELECHEIA_SOCKET_DIR",
        false,
    ),
    ("plana.cosmos_socket_dir", "COSMOS_SOCKET_DIR", false),
    ("plana.evernight_socket_dir", "EVERNIGHT_SOCKET_DIR", false),
    // … outbound proxy (rpc-client::relay::proxy) — password is a credential
    ("plana.proxy", "PLANA_PROXY", false),
    ("plana.proxy_scheme", "PLANA_PROXY_SCHEME", false),
    ("plana.proxy_username", "PLANA_PROXY_USERNAME", false),
    ("plana.proxy_password", "PLANA_PROXY_PASSWORD", true),
    // … embedder paths (provider / app / preference / context config)
    (
        "plana.entelecheia_config_dir",
        "ENTELECHEIA_CONFIG_DIR",
        false,
    ),
    (
        "plana.entelecheia_config_path",
        "ENTELECHEIA_CONFIG_PATH",
        false,
    ),
    (
        "plana.entelecheia_prefs_path",
        "ENTELECHEIA_PREFS_PATH",
        false,
    ),
    // … WebSocket server (app_config)
    ("plana.ws_bind_address", "WS_BIND_ADDRESS", false),
    ("plana.ws_max_connections", "WS_MAX_CONNECTIONS", false),
    (
        "plana.database_max_connections",
        "DATABASE_MAX_CONNECTIONS",
        false,
    ),
    // … misc
    ("plana.app_lang", "APP_LANG", false),
    ("plana.llm_disable_thinking", "LLM_DISABLE_THINKING", false),
];

/// This module's declarations, for an embedder merging its own keys.
///
/// ```
/// # use kirino_config::Schema;
/// let schema = plana_config::deployment::schema();
/// assert!(schema.validate().is_ok());
/// ```
#[must_use]
pub fn schema() -> Schema {
    Schema::new(
        KEYS.iter()
            .map(|(key, env, secret)| {
                let spec = if *secret {
                    KeySpec::secret(key)
                } else {
                    KeySpec::plain(key)
                };
                // No `.env(..)`: the cut is deliberate (see the module docs).
                let _ = env;
                spec
            })
            .collect(),
    )
}

/// This module's keys **plus** an embedder's own — the merge the module docs
/// describe. `plana_core::deployment::schema().keys().to_vec()` is the expected argument.
///
/// ```
/// # fn main() -> Result<(), kirino_config::ConfigError> {
/// // One file, one store, both modules' keys declared.
/// let _store = plana_config::deployment::load_merged(Vec::new())?;
/// # Ok(()) }
/// ```
pub fn load_merged(extra: Vec<KeySpec>) -> Result<ConfigStore, ConfigError> {
    let mut keys = schema().keys().to_vec();
    keys.extend(extra);
    ConfigStore::builder()
        .schema(Schema::new(keys))
        .file_from_env(CONFIG_ENV)
        .load()
}

/// Install the store for this module's readers. Call once; returns the store
/// back when the slot was already taken.
pub fn install(store: ConfigStore) -> Option<ConfigStore> {
    STORE.set(store).err()
}

/// The installed store, if [`install`] ran.
#[must_use]
pub fn store() -> Option<&'static ConfigStore> {
    STORE.get()
}

/// Resolve one key from the installed store (`None` when nothing is installed
/// or the key is unset — both mean "use the caller's default").
#[must_use]
pub fn value(key: &str) -> Option<String> {
    let store = store()?;
    // R4's lesson, mirrored here: a secret must be read through the secret
    // accessor so it never travels as a plain value it could be printed from.
    let spec = KEYS.iter().find(|(k, _, _)| *k == key)?;
    if spec.2 {
        store.secret(key).map(|s| s.expose().to_owned())
    } else {
        store.plain(key)
    }
}

static STORE: OnceLock<ConfigStore> = OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("plana-config-deployment-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn the_schema_validates() {
        schema().validate().expect("plana's declarations are legal");
    }

    #[test]
    fn keys_are_unique_and_namespaced() {
        let mut seen = std::collections::HashSet::new();
        for (key, _, _) in KEYS {
            assert!(key.starts_with("plana."), "{key} must be namespaced");
            assert!(seen.insert(*key), "{key} declared twice");
        }
    }

    #[test]
    fn the_only_secret_is_the_proxy_password() {
        let secrets: Vec<&str> = KEYS
            .iter()
            .filter(|(_, _, secret)| *secret)
            .map(|(key, _, _)| *key)
            .collect();
        assert_eq!(secrets, vec!["plana.proxy_password"]);
    }

    #[test]
    fn a_file_supplies_paths_and_the_proxy() {
        let dir = scratch("file");
        let path = dir.join("plana.toml");
        std::fs::write(
            &path,
            "[plana]\n\
             geoip_db_path = \"/var/lib/GeoLite2-City.mmdb\"\n\
             ip2region_db_path = \"/usr/share/GeoIP/ip2region_v4.xdb\"\n\
             geoip_self_enabled = \"true\"\n\
             entelecheia_socket_dir = \"/run/entelecheia\"\n\
             proxy = \"proxy.example.test:3128\"\n\
             proxy_password = \"sentinel-8c4\"\n",
        )
        .expect("write");
        let store = ConfigStore::builder()
            .schema(schema())
            .file(&path)
            .load()
            .expect("load");
        assert_eq!(
            store.plain("plana.geoip_db_path").as_deref(),
            Some("/var/lib/GeoLite2-City.mmdb")
        );
        assert_eq!(
            store.plain("plana.ip2region_db_path").as_deref(),
            Some("/usr/share/GeoIP/ip2region_v4.xdb")
        );
        assert_eq!(
            store.plain("plana.geoip_self_enabled").as_deref(),
            Some("true")
        );
        // The password is declared secret, so it must not surface as plain.
        assert!(store.plain("plana.proxy_password").is_none());
    }

    #[test]
    fn an_undeclared_key_refuses_the_load() {
        let dir = scratch("unknown");
        let path = dir.join("plana.toml");
        std::fs::write(&path, "[plana]\nproxy_passwort = \"x\"\n").expect("write");
        assert!(
            ConfigStore::builder()
                .schema(schema())
                .file(&path)
                .load()
                .is_err()
        );
    }

    #[test]
    fn the_old_environment_names_no_longer_serve_anything() {
        // The negative control for the cut, on THIS module's keys. Note the
        // variables this test sets are the ones the old code read; the store
        // must ignore them. MUT:deployment-env-slot-restored.
        let dir = scratch("hard-cut");
        let path = dir.join("plana.toml");
        std::fs::write(&path, "[plana]\n").expect("write");
        unsafe {
            std::env::set_var("ENTELECHEIA_SOCKET_DIR", "/tmp/should-be-ignored");
            std::env::set_var("APP_LANG", "en-US");
        }
        let store = ConfigStore::builder()
            .schema(schema())
            .file(&path)
            .load()
            .expect("load");
        assert!(store.plain("plana.entelecheia_socket_dir").is_none());
        assert!(store.plain("plana.app_lang").is_none());
        unsafe {
            std::env::remove_var("ENTELECHEIA_SOCKET_DIR");
            std::env::remove_var("APP_LANG");
        }
    }
}
/// Every declared key must appear in at least one in-crate reader file, and
/// every file-layer reader must name a declared key.
///
/// plana-core has a runtime two-way guard because its readers share one
/// `from_lookup` closure. plana-config's readers are scattered across six
/// files and read `value()` directly, so this is a text-level guard over
/// those files: mechanical, but it catches a dropped row and a renamed
/// reader key in either direction (review R4's INVALID mutation was invisible
/// here precisely because this guard did not exist).
/// MUT:config-key-row-dropped / MUT:config-reader-renamed.
#[test]
fn the_key_table_and_the_readers_agree() {
    // Readers live across the workspace: in this crate AND in the binary
    // / rpc-client / bootloader / prompt / llm_provider crates (paths are
    // relative to this crate's manifest, i.e. packages/config).
    const READER_FILES: &[&str] = &[
        "src/app_config.rs",
        "src/provider_config.rs",
        "src/context_config.rs",
        "src/model_preference.rs",
        "../plana/src/rpc_server/network.rs",
        "../plana/src/rpc_server/geo.rs",
        "../plana/src/jsonrpc/unix_transport/local_impl.rs",
        "../plana/src/jsonrpc/unix_socket/log_socket.rs",
        "../plana/src/jsonrpc/unix_socket/cosmos_socket.rs",
        "../rpc-client/src/relay/proxy.rs",
        "../bootloader/src/stack.rs",
        "../prompt/src/soul_loader.rs",
        "../llm_provider/src/openai/mod.rs",
    ];
    // A missing reader file must fail LOUDLY: `unwrap_or_default` would let a
    // renamed or moved file silently drop out of the reader-side check while
    // the declared-key direction kept passing.
    let corpus: String = READER_FILES
        .iter()
        .map(|f| {
            std::fs::read_to_string(f).unwrap_or_else(|e| panic!("reader file missing: {f} ({e})"))
        })
        .collect();
    assert!(
        corpus.len() > 1000,
        "the reader corpus is suspiciously small; READER_FILES paths are wrong"
    );

    for (key, _, _) in KEYS {
        assert!(
            corpus.contains(&format!("\"{key}\"")),
            "{key} is declared but no in-crate reader names it"
        );
    }

    // Reader call sites come in two shapes: `deployment::value("…")` and
    // the injected `lookup("…")` closures. Capture both.
    for marker in ["deployment::value(\"", "lookup(\""] {
        for (i, _) in corpus.match_indices(marker) {
            let rest = &corpus[i + marker.len()..];
            let captured = rest.split('"').next().unwrap_or_default().to_string();
            assert!(
                KEYS.iter().any(|(k, _, _)| *k == captured),
                "reader names {captured:?}, which the key table does not declare"
            );
        }
    }
}
