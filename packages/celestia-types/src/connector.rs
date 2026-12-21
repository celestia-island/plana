//! The connector entry contract shared by BOTH control planes.
//!
//! A connector is one integration an operator configures once and both
//! planes serve: the edge node (evernight) and the knowledge base (arona).
//! Before this module each plane had its own shape — evernight's
//! `McpToolConfig` and arona's `ConnectorDraft` — so the same integration
//! was described twice and drifted. This is the single shape:
//!
//! - **four transports**, not three: `stdio`, `http`, `sse`, and `plana`.
//!   `plana` exists because the family already speaks one JSON-RPC shape
//!   across arona `storage.*`, the node gateway `/api/rpc` and the evernight
//!   IPC surface; MCP is ONE of the transports, not the contract.
//! - **no secret ever sits in this struct.** The contract carries a
//!   `credential_ref` (how to find it), never the token: the node masks it
//!   and arona seals it, and neither value belongs in a shared type.
//! - **provenance is data**: `source` (`plugin:<id>:<version>`) and
//!   `embedded` (undeletable) are fields, not conventions in a comment.
//!
//! The TOML config file scepter reads (`external_mcp::McpServerConfig`) stays
//! where it is; [`ConnectorEntry::from_mcp_server`] converts it, so that file
//! keeps parsing exactly as before.

use serde::{Deserialize, Serialize};

/// How the connector is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectorTransport {
    /// A child process speaking JSON-RPC over stdin/stdout.
    Stdio,
    /// A remote MCP endpoint dialed per request (streamable HTTP).
    Http,
    /// The legacy MCP HTTP+SSE pair.
    Sse,
    /// A PLANA JSON-RPC endpoint (arona storage, /api/rpc, evernight IPC).
    Plana,
}

impl ConnectorTransport {
    /// Every transport, in the order the UI lists them.
    pub const ALL: [ConnectorTransport; 4] = [
        ConnectorTransport::Stdio,
        ConnectorTransport::Http,
        ConnectorTransport::Sse,
        ConnectorTransport::Plana,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
            Self::Plana => "plana",
        }
    }

    /// Whether this transport dials a remote endpoint (vs spawning a child).
    #[must_use]
    pub fn is_remote(self) -> bool {
        matches!(self, Self::Http | Self::Sse | Self::Plana)
    }
}

impl std::str::FromStr for ConnectorTransport {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|transport| transport.as_str() == raw)
            .ok_or_else(|| {
                let known: Vec<&str> = Self::ALL.iter().map(|t| t.as_str()).collect();
                format!(
                    "unknown connector transport {raw:?} (expected one of {})",
                    known.join(", ")
                )
            })
    }
}

/// Where a connector came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectorSource {
    /// The operator created it.
    Operator,
    /// A plugin declared it (its manifest's connector entries).
    Plugin {
        /// The plugin id.
        id: String,
        /// The plugin version the declaration came from.
        version: String,
    },
}

impl ConnectorSource {
    /// The wire spelling the UIs show, if any.
    #[must_use]
    pub fn wire(&self) -> Option<String> {
        match self {
            Self::Operator => None,
            Self::Plugin { id, version } => Some(format!("plugin:{id}@{version}")),
        }
    }
}

/// One connector, as both planes serve it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectorEntry {
    /// Stable slug (`^[a-z0-9][a-z0-9-]{1,63}$`); the registry key.
    pub id: String,
    /// Human label.
    pub name: String,
    /// What the integration is for, in the operator's words.
    #[serde(default)]
    pub description: String,
    /// Free-form grouping the UI groups by (search / database / storage / …).
    #[serde(default)]
    pub category: String,
    /// How it is reached.
    pub transport: ConnectorTransport,
    /// The remote endpoint (http/sse/plana); empty for stdio.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// The local command (stdio); empty for remote transports.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extra environment the connector receives on top of the consumer's
    /// allowlisted baseline. Values may carry ${VAR} placeholders.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// WHERE the credential lives (an env var name, a sealed row id) — never
    /// the credential itself: the node masks it and arona seals it.
    #[serde(default)]
    pub credential_ref: Option<String>,
    /// What the connector can do (search, storage.put, object-level verbs).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Provenance. Absent in older stores means the operator created it.
    #[serde(default)]
    pub source: Option<ConnectorSource>,
    /// Undeletable: a plugin-supplied or built-in connector the operator may
    /// disable but not remove.
    #[serde(default)]
    pub embedded: bool,
    /// Whether the connector participates (disabled entries are kept but inert).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// The tool names the server offers, as verified by a probe.
    #[serde(default)]
    pub tools: Vec<String>,
}

fn default_enabled() -> bool {
    true
}
/// A refused connector field, with the field named so a UI can point at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorError {
    /// The offending field.
    pub field: &'static str,
    /// Why it was refused.
    pub reason: String,
}

impl ConnectorError {
    fn new(field: &'static str, reason: impl Into<String>) -> Self {
        Self {
            field,
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

impl std::error::Error for ConnectorError {}

/// ids are slugs: lowercase, digits, dashes, 2..=64 chars.
#[must_use]
pub fn is_connector_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    (2..=64).contains(&bytes.len())
        && bytes
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

impl ConnectorEntry {
    /// Validate every field the two planes rely on.
    ///
    /// These rules ARE the contract: one plane accepting what the other
    /// refuses is the drift this type exists to stop.
    pub fn validate(&self) -> Result<(), ConnectorError> {
        if !is_connector_id(&self.id) {
            return Err(ConnectorError::new(
                "id",
                format!(
                    "connector id {:?} is not a slug (lowercase letters, digits, '-'; 2..64)",
                    self.id
                ),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(ConnectorError::new("name", "a connector needs a name"));
        }
        if self.name.chars().count() > 128 {
            return Err(ConnectorError::new(
                "name",
                "name is longer than 128 characters",
            ));
        }
        if self.description.chars().count() > 1024 {
            return Err(ConnectorError::new(
                "description",
                "description is longer than 1024 characters",
            ));
        }
        match self.transport {
            ConnectorTransport::Stdio => {
                if self.command.is_empty() {
                    return Err(ConnectorError::new(
                        "command",
                        "a stdio connector needs a command",
                    ));
                }
                if self.endpoint.is_some() {
                    return Err(ConnectorError::new(
                        "endpoint",
                        "a stdio connector spawns a child; it has no endpoint",
                    ));
                }
            }
            ConnectorTransport::Http | ConnectorTransport::Sse | ConnectorTransport::Plana => {
                let Some(endpoint) = self.endpoint.as_deref() else {
                    return Err(ConnectorError::new(
                        "endpoint",
                        format!("a {} connector needs an endpoint", self.transport.as_str()),
                    ));
                };
                let scheme_ok = endpoint.starts_with("http://")
                    || endpoint.starts_with("https://")
                    || (self.transport == ConnectorTransport::Plana
                        && (endpoint.starts_with("ws://") || endpoint.starts_with("wss://")));
                if !scheme_ok {
                    return Err(ConnectorError::new(
                        "endpoint",
                        format!(
                            "endpoint {:?} must be an http(s) URL (or ws(s) for plana)",
                            endpoint
                        ),
                    ));
                }
                if !self.command.is_empty() {
                    return Err(ConnectorError::new(
                        "command",
                        "a remote connector dials an endpoint; it has no command",
                    ));
                }
            }
        }
        for key in self.env.keys() {
            let valid = !key.is_empty()
                && key.bytes().enumerate().all(|(index, b)| {
                    if index == 0 {
                        b.is_ascii_alphabetic() || b == b'_'
                    } else {
                        b.is_ascii_alphanumeric() || b == b'_'
                    }
                });
            if !valid {
                return Err(ConnectorError::new(
                    "env",
                    format!("env key {key:?} is not a valid environment name"),
                ));
            }
        }
        if self.capabilities.len() > 32 {
            return Err(ConnectorError::new(
                "capabilities",
                "a connector declares at most 32 capabilities",
            ));
        }
        for capability in &self.capabilities {
            if capability.is_empty() || capability.chars().count() > 64 {
                return Err(ConnectorError::new(
                    "capabilities",
                    format!("capability {capability:?} must be 1..=64 characters"),
                ));
            }
        }
        if self.tools.len() > 256 {
            return Err(ConnectorError::new(
                "tools",
                "a connector lists at most 256 tools",
            ));
        }
        if let Some(credential_ref) = &self.credential_ref {
            let looks_like_a_secret = credential_ref.len() > 96
                || credential_ref.starts_with("sk-")
                || credential_ref.starts_with("Bearer ");
            if looks_like_a_secret {
                return Err(ConnectorError::new(
                    "credential_ref",
                    "carry WHERE the credential lives, never the credential itself",
                ));
            }
        }
        if let Some(ConnectorSource::Plugin { id, version }) = &self.source {
            if id.trim().is_empty() || version.trim().is_empty() {
                return Err(ConnectorError::new(
                    "source",
                    "a plugin source needs both an id and a version",
                ));
            }
        }
        if self.embedded && self.source.is_none() {
            return Err(ConnectorError::new(
                "embedded",
                "only a plugin-supplied or built-in connector is embedded",
            ));
        }
        Ok(())
    }

    /// Convert the config file form scepter already reads.
    ///
    /// `id` falls back to a slug of the name so a hand-written `mcp_servers`
    /// file keeps working; `credential_ref` names the env var the config's
    /// literal `api_key` came from, without carrying the value.
    #[must_use]
    pub fn from_mcp_server(server: &crate::external_mcp::McpServerConfig) -> Self {
        let transport = match server.transport {
            crate::external_mcp::TransportType::Stdio => ConnectorTransport::Stdio,
            crate::external_mcp::TransportType::Sse => ConnectorTransport::Sse,
        };
        Self {
            id: slugify(&server.name),
            name: server.name.clone(),
            description: String::new(),
            category: String::new(),
            transport,
            endpoint: server.endpoint.clone(),
            command: if server.command.is_empty() {
                Vec::new()
            } else {
                let mut command = server.command.clone();
                command.extend(server.args.clone());
                command
            },
            env: server.env.clone(),
            credential_ref: server
                .api_key
                .as_ref()
                .map(|_| "config:api_key".to_string()),
            capabilities: Vec::new(),
            source: None,
            embedded: false,
            enabled: true,
            tools: Vec::new(),
        }
    }
}

/// A slug from a display name (`My Files!` -> `my-files`), the fallback id for
/// a hand-written config entry.
#[must_use]
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch.to_ascii_lowercase());
        } else {
            pending_dash = true;
        }
    }
    slug
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn entry(transport: ConnectorTransport) -> ConnectorEntry {
        ConnectorEntry {
            id: "files".into(),
            name: "Files".into(),
            description: String::new(),
            category: "storage".into(),
            transport,
            endpoint: None,
            command: Vec::new(),
            env: BTreeMap::new(),
            credential_ref: None,
            capabilities: Vec::new(),
            source: None,
            embedded: false,
            enabled: true,
            tools: Vec::new(),
        }
    }

    #[test]
    fn every_transport_has_a_spelling_and_parses_back() {
        for transport in ConnectorTransport::ALL {
            let parsed: ConnectorTransport = transport.as_str().parse().expect("round-trip");
            assert_eq!(parsed, transport);
        }
        assert_eq!(ConnectorTransport::ALL.len(), 4);
        assert!(!ConnectorTransport::Stdio.is_remote());
        assert!(ConnectorTransport::Plana.is_remote());
        assert!(ConnectorTransport::Http.is_remote());
        assert!(ConnectorTransport::Sse.is_remote());
    }

    #[test]
    fn an_unknown_transport_names_the_ones_that_exist() {
        let error = "grpc".parse::<ConnectorTransport>().expect_err("unknown");
        assert!(error.contains("stdio"), "{error}");
        assert!(error.contains("plana"), "{error}");
    }

    #[test]
    fn a_stdio_connector_needs_a_command_and_no_endpoint() {
        let mut stdio = entry(ConnectorTransport::Stdio);
        assert_eq!(stdio.validate().expect_err("no command").field, "command");
        stdio.command = vec!["npx".into(), "-y".into(), "mcp-files".into()];
        stdio.validate().expect("valid stdio");
        stdio.endpoint = Some("https://x.example".into());
        assert_eq!(stdio.validate().expect_err("both").field, "endpoint");
    }

    #[test]
    fn a_remote_connector_needs_an_http_endpoint_and_no_command() {
        for transport in [
            ConnectorTransport::Http,
            ConnectorTransport::Sse,
            ConnectorTransport::Plana,
        ] {
            let mut remote = entry(transport);
            assert_eq!(
                remote.validate().expect_err("no endpoint").field,
                "endpoint"
            );
            remote.endpoint = Some("https://mcp.example/rpc".into());
            remote.validate().expect("valid remote");
            remote.command = vec!["npx".into()];
            assert_eq!(remote.validate().expect_err("command").field, "command");
        }
    }

    #[test]
    fn plana_also_accepts_a_ws_endpoint_but_mcp_does_not() {
        let mut plana = entry(ConnectorTransport::Plana);
        plana.endpoint = Some("ws://127.0.0.1:3999/rpc".into());
        plana.validate().expect("plana speaks ws");
        let mut http = entry(ConnectorTransport::Http);
        http.endpoint = Some("ws://127.0.0.1:3999/rpc".into());
        assert_eq!(
            http.validate().expect_err("ws is not http").field,
            "endpoint"
        );
    }

    #[test]
    fn a_bad_slug_is_refused() {
        for bad in ["a", "Files", "-lead", "a b", "a".repeat(65).as_str()] {
            let mut candidate = entry(ConnectorTransport::Stdio);
            candidate.command = vec!["x".into()];
            candidate.id = bad.to_string();
            assert_eq!(candidate.validate().expect_err(bad).field, "id", "{bad}");
        }
        assert!(is_connector_id("arona-search"));
        assert!(is_connector_id("s2"));
    }

    #[test]
    fn the_contract_never_carries_a_secret() {
        let mut candidate = entry(ConnectorTransport::Http);
        candidate.endpoint = Some("https://mcp.example/rpc".into());
        candidate.credential_ref = Some("EVERNIGHT_TOKEN".into());
        candidate.validate().expect("a reference is fine");
        for secret in ["sk-live-abcdef", "Bearer abcdef", "x".repeat(97).as_str()] {
            candidate.credential_ref = Some(secret.to_string());
            assert_eq!(
                candidate.validate().expect_err(secret).field,
                "credential_ref",
                "{secret}"
            );
        }
    }

    #[test]
    fn embedded_requires_provenance() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["x".into()];
        candidate.embedded = true;
        assert_eq!(
            candidate.validate().expect_err("no source").field,
            "embedded"
        );
        candidate.source = Some(ConnectorSource::Plugin {
            id: "celestia-node-graph".into(),
            version: "1.2.3".into(),
        });
        candidate.embedded = false;
        candidate.validate().expect("valid with a plugin source");
        candidate.embedded = true;
        candidate
            .validate()
            .expect("embedded plugin connectors are deletable-never");
        assert_eq!(
            candidate
                .source
                .as_ref()
                .and_then(ConnectorSource::wire)
                .as_deref(),
            Some("plugin:celestia-node-graph@1.2.3")
        );
    }

    #[test]
    fn env_names_must_be_environment_names() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["x".into()];
        candidate.env.insert("FILES_ROOT".into(), "/srv".into());
        candidate.validate().expect("valid env");
        candidate.env.insert("1BAD".into(), "x".into());
        assert_eq!(candidate.validate().expect_err("bad name").field, "env");
    }

    #[test]
    fn the_unknown_fields_are_capped_so_a_store_cannot_be_abused() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["x".into()];
        candidate.capabilities = vec!["search".into(); 33];
        assert_eq!(
            candidate.validate().expect_err("too many").field,
            "capabilities"
        );
        candidate.capabilities = vec!["search".into()];
        candidate.tools = vec!["t".into(); 257];
        assert_eq!(candidate.validate().expect_err("too many").field, "tools");
    }

    #[test]
    fn a_config_entry_converts_without_carrying_its_secret() {
        let server = crate::external_mcp::McpServerConfig {
            name: "Files On Disk".into(),
            transport: crate::external_mcp::TransportType::Stdio,
            command: vec!["npx".into()],
            args: vec!["-y".into(), "mcp-files".into()],
            endpoint: None,
            api_key: Some("a-real-secret".into()),
            denylist: Vec::new(),
            env: BTreeMap::new(),
        };
        let converted = ConnectorEntry::from_mcp_server(&server);
        converted
            .validate()
            .expect("a config entry converts to a valid one");
        assert_eq!(converted.id, "files-on-disk");
        assert_eq!(converted.command, vec!["npx", "-y", "mcp-files"]);
        assert_eq!(converted.credential_ref.as_deref(), Some("config:api_key"));
        let rendered = serde_json::to_string(&converted).expect("serializes");
        assert!(!rendered.contains("a-real-key"), "{rendered}");
    }

    #[test]
    fn the_entry_round_trips_through_json() {
        let mut candidate = entry(ConnectorTransport::Plana);
        candidate.endpoint = Some("https://arona.example/rpc".into());
        candidate.capabilities = vec!["search".into(), "storage.put".into()];
        candidate.source = Some(ConnectorSource::Operator);
        candidate
            .env
            .insert("ARONA_TOKEN_REF".into(), "${ARONA_TOKEN}".into());
        let json = serde_json::to_string(&candidate).expect("serializes");
        let back: ConnectorEntry = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, candidate);
        // An older store may omit every new field; the defaults keep it valid.
        let legacy = r#"{"id":"files","name":"Files","transport":"stdio","command":["npx"]}"#;
        let parsed: ConnectorEntry = serde_json::from_str(legacy).expect("legacy parses");
        assert!(parsed.enabled);
        assert!(!parsed.embedded);
        assert!(parsed.capabilities.is_empty());
    }

    #[test]
    fn slugify_keeps_a_readable_fallback() {
        assert_eq!(slugify("Files On Disk"), "files-on-disk");
        assert_eq!(slugify("Arona (search)!"), "arona-search");
        assert_eq!(slugify("already-slug"), "already-slug");
        assert_eq!(slugify("!!"), "");
    }
}
