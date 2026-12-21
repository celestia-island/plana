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
//! - **a reference is a name, namespaced or legacy.** New code writes
//!   `<namespace>:<name>`; a bare name is accepted because arona already stores
//!   them, and the adoption slice rewrites it. Neither form carries the
//!   credential itself: the node masks it and arona seals it.
//! - **the contract carries no secret of its own.** `credential_ref` names
//!   WHERE a credential lives (a namespace plus a name), and consumers
//!   resolve it locally: the node masks the value, arona seals it. The `env`
//!   VALUES may be sensitive too and every read face masks them; this type
//!   only guarantees that no credential FIELD exists.
//!
//! Node-local facts stay local: the layer-2 agent binding, the credential
//! store itself and the probe cache belong to the plane, not to this shape.
//! - **provenance is data**: `source` (`plugin:<id>@<version>`) and
//!   `embedded` (undeletable) are fields, not conventions in a comment.
//!
//! The TOML config file scepter reads (`external_mcp::McpServerConfig`) stays
//! where it is; [`ConnectorEntry::from_mcp_server`] converts it, so that file
//! keeps parsing exactly as before.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// How the connector is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "connector.ts")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "connector.ts")]
pub enum ConnectorSource {
    /// The operator created it.
    Operator,
    /// The product ships it (arona storage, the archive receiver): no
    /// plugin declares it, and it is undeletable like a plugin's.
    Builtin,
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
            Self::Builtin => Some("builtin".to_string()),
            Self::Plugin { id, version } => Some(format!("plugin:{id}@{version}")),
        }
    }
}

/// One connector, as both planes serve it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export, export_to = "connector.ts")]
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
    /// WHERE the credential lives — `<namespace>:<name>` (env, config,
    /// sealed, file, vault) or a bare legacy name — never the value:
    /// the node masks it and arona seals it; each plane resolves it.
    ///
    /// A secret-shaped NAME is accepted: detection is not this type's job.
    #[serde(default)]
    pub credential_ref: Option<String>,
    /// What the connector can do (search, storage.put, object-level verbs).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Provenance. `None` is an operator-created entry, or a row written before
    /// this contract existed; a plugin-supplied row must say so.
    #[serde(default)]
    pub source: Option<ConnectorSource>,
    /// Undeletable: a plugin-supplied or built-in connector the operator may
    /// disable but not remove.
    #[serde(default)]
    pub embedded: bool,
    /// Whether the connector participates (disabled entries are kept but inert).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Tools this connector must never expose, whatever the server offers.
    /// The consumer enforces it on every call.
    #[serde(default)]
    pub denylist: Vec<String>,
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
                if self.command[0].trim().is_empty() {
                    return Err(ConnectorError::new(
                        "command",
                        "the first argv element is the program; it cannot be blank",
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
                if let Err(reason) = check_endpoint(self.transport, endpoint) {
                    return Err(ConnectorError::new("endpoint", reason));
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
        if self.env.len() > 64 {
            return Err(ConnectorError::new(
                "env",
                "a connector declares at most 64 env vars",
            ));
        }
        for (key, value) in &self.env {
            if key.len() > 128 || value.len() > 4096 {
                return Err(ConnectorError::new(
                    "env",
                    format!("env {key:?} is too long (key <= 128, value <= 4096 bytes)"),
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
        validate_tool_names(&self.tools, "tools")?;
        validate_tool_names(&self.denylist, "denylist")?;
        if let Some(credential_ref) = &self.credential_ref {
            if !is_credential_ref(credential_ref) {
                return Err(ConnectorError::new(
                    "credential_ref",
                    format!(
                        "credential_ref {credential_ref:?} must name where the credential lives, as <namespace>:<name> (env/config/sealed/file/vault)"
                    ),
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
            // The plugin id and version are rendered into `plugin:<id>@<version>`
            // and matched on uninstall, so their shape is the wire's shape.
            let id_ok = id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
            let version_ok = version.len() <= 64
                && !version.contains('@')
                && !version.chars().any(char::is_whitespace);
            if !id_ok || !version_ok {
                return Err(ConnectorError::new(
                    "source",
                    "plugin id is [A-Za-z0-9._-] <=128 and version <=64 with no whitespace or @",
                ));
            }
        }
        // Undeletable is a property of PROVENANCE: a plugin's connector or a
        // built-in one. An operator-created entry (or an old row with no source)
        // must not claim it.
        if self.embedded
            && !matches!(
                self.source,
                Some(ConnectorSource::Plugin { .. } | ConnectorSource::Builtin)
            )
        {
            return Err(ConnectorError::new(
                "embedded",
                "only a plugin-supplied or built-in connector is undeletable",
            ));
        }
        Ok(())
    }

    /// Convert the config file form scepter already reads.
    ///
    /// `id` falls back to a slug of the name so a hand-written entry keeps
    /// working; a literal `api_key` becomes a `config:` reference naming the
    /// server it came from — the value itself is never carried.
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
                .map(|_| format!("config:mcp_servers.{}.api_key", slugify(&server.name))),
            capabilities: Vec::new(),
            source: None,
            embedded: false,
            enabled: true,
            denylist: server.denylist.clone(),
            tools: Vec::new(),
        }
    }
}

/// The endpoint rules both planes need: a real scheme, a non-empty host/path,
/// no whitespace, and **no userinfo** — a credential in the URL would bypass
/// the sealed column and land in logs. `plana` may also dial a unix socket
/// (evernight's IPC surface) or ws(s) (arona `/api/rpc`).
fn check_endpoint(transport: ConnectorTransport, endpoint: &str) -> Result<(), String> {
    if endpoint.chars().any(char::is_whitespace) {
        return Err(format!("endpoint {endpoint:?} contains whitespace"));
    }
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| format!("endpoint {endpoint:?} has no scheme"))?;
    let allowed: &[&str] = match transport {
        ConnectorTransport::Plana => &["http", "https", "ws", "wss", "unix"],
        ConnectorTransport::Http | ConnectorTransport::Sse => &["http", "https"],
        ConnectorTransport::Stdio => &[],
    };
    if !allowed.contains(&scheme) {
        return Err(format!(
            "endpoint {endpoint:?} must use one of {} for a {} connector",
            allowed.join(", "),
            transport.as_str()
        ));
    }
    if rest.is_empty() {
        return Err(format!("endpoint {endpoint:?} has no host or path"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err(format!(
            "endpoint {endpoint:?} carries userinfo; a credential belongs in credential_ref"
        ));
    }
    if scheme == "unix" {
        if !rest.starts_with('/') {
            return Err(format!(
                "endpoint {endpoint:?} must be an absolute socket path"
            ));
        }
        return Ok(());
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() {
        return Err(format!("endpoint {endpoint:?} has no host"));
    }
    if host.starts_with(':') {
        return Err(format!("endpoint {endpoint:?} has no host before its port"));
    }
    // A host is a DNS name, an IPv4 literal, or a bracketed IPv6 literal.
    let host_ok = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if !host_ok || host == "." {
        return Err(format!(
            "endpoint {endpoint:?} has an unusable host {host:?}"
        ));
    }
    Ok(())
}

/// Tool and deny-list names: non-empty, 1..=128 bytes, no `:` (evernight
/// addresses a tool as `mcp:<entry>:<tool>:<agent>`, so a colon forges a
/// capability segment) and unique within the list.
fn validate_tool_names(names: &[String], field: &'static str) -> Result<(), ConnectorError> {
    if names.len() > 256 {
        return Err(ConnectorError::new(
            field,
            format!("a connector lists at most 256 {field}"),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        if name.is_empty() || name.len() > 128 {
            return Err(ConnectorError::new(
                field,
                format!("{field} entry {name:?} must be 1..=128 bytes"),
            ));
        }
        if name.contains(':') {
            return Err(ConnectorError::new(
                field,
                format!("{field} entry {name:?} must not contain ':' (it would forge a capability segment)"),
            ));
        }
        if !seen.insert(name.as_str()) {
            return Err(ConnectorError::new(
                field,
                format!("{field} entry {name:?} is listed twice"),
            ));
        }
    }
    Ok(())
}

/// A credential REFERENCE: `namespace:name`, never the credential itself.
///
/// The namespaces are the places a consumer can resolve from (`env` var,
/// the operator's config file (`config`), a sealed row, a file, an external
/// vault); the name is up to 128 bytes of `[A-Za-z0-9._/-]` and may start
/// with `/` for a path. Secret *detection* is deliberately out of scope: a
/// shape guess rejects legal names (arona already allows 128 bytes of
/// `[A-Za-z0-9._:/-]`) and still misses a secret with other characters, so
/// the rule is positive instead.
#[must_use]
pub fn is_credential_ref(raw: &str) -> bool {
    fn name_ok(name: &str) -> bool {
        (1..=128).contains(&name.len())
            && name.bytes().next().is_some_and(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'-')
            })
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    }
    match raw.split_once(':') {
        Some((namespace, name)) => {
            matches!(namespace, "env" | "config" | "sealed" | "file" | "vault") && name_ok(name)
        }
        // A bare name is a LEGACY reference (arona rows carry names like
        // `feishu-prod-token`); it is accepted so adoption cannot fail on
        // existing data, and the adoption slice rewrites it into a namespaced
        // one. A bare reference resolves only where the consumer has a rule.
        None => name_ok(raw),
    }
}

pub(crate) fn slugify(name: &str) -> String {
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
    // Keep the result inside `is_connector_id`'s window: pad a too-short
    // slug up to two characters, cut a too-long one at 64 (a trailing dash is
    // legal, so no trimming is needed).
    if slug.is_empty() {
        return "connector".to_string();
    }
    if slug.len() == 1 {
        return format!("{slug}-connector");
    }
    slug.truncate(64);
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
            denylist: Vec::new(),
            tools: Vec::new(),
        }
    }

    /// A valid HTTP entry, so a test can vary one field at a time.
    fn exec_entry() -> ConnectorEntry {
        let mut candidate = entry(ConnectorTransport::Http);
        candidate.endpoint = Some("https://mcp.example/rpc".into());
        candidate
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
        candidate.credential_ref = Some("env:EVERNIGHT_TOKEN".into());
        candidate.validate().expect("a reference is fine");
        // The guarantee is STRUCTURAL, not lexical: the type has no field for
        // the value, so a secret cannot be carried even though a secret-shaped
        // NAME is accepted (the grammar test pins that deliberately).
        let rendered = serde_json::to_string(&candidate).expect("serializes");
        assert!(rendered.contains("env:EVERNIGHT_TOKEN"));
        // The ref serializes as a NAME; there is no field a value could live in.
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
        assert_eq!(
            converted.credential_ref.as_deref(),
            Some("config:mcp_servers.files-on-disk.api_key")
        );
        let rendered = serde_json::to_string(&converted).expect("serializes");
        assert!(!rendered.contains("a-real-secret"), "{rendered}");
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
        assert_eq!(slugify("!!"), "connector");
        assert_eq!(slugify("A"), "a-connector");
        assert_eq!(slugify("文件"), "connector");
        // A name longer than the id window is cut, not passed through.
        assert_eq!(slugify(&"a".repeat(80)).len(), 64);
        assert!(is_connector_id(&slugify(&"a".repeat(80))));
    }

    #[test]
    fn a_builtin_connector_can_be_embedded_without_a_plugin() {
        let mut candidate = entry(ConnectorTransport::Http);
        candidate.endpoint = Some("https://arona.example/rpc".into());
        candidate.source = Some(ConnectorSource::Builtin);
        candidate.embedded = true;
        candidate
            .validate()
            .expect("a built-in connector is embedded");
        assert_eq!(
            candidate
                .source
                .as_ref()
                .and_then(ConnectorSource::wire)
                .as_deref(),
            Some("builtin")
        );
        // An OPERATOR-created entry still may not claim to be undeletable.
        candidate.source = Some(ConnectorSource::Operator);
        assert_eq!(
            candidate.validate().expect_err("operator").field,
            "embedded"
        );
    }

    #[test]
    fn plana_reaches_a_unix_socket_where_the_mcp_transports_cannot() {
        let mut plana = entry(ConnectorTransport::Plana);
        plana.endpoint = Some("unix:///run/evernight/inst-1.sock".into());
        plana.validate().expect("the IPC surface is a unix socket");
        let mut http = entry(ConnectorTransport::Http);
        http.endpoint = Some("unix:///run/x.sock".into());
        assert_eq!(http.validate().expect_err("not http").field, "endpoint");
    }

    #[test]
    fn a_credential_reference_names_a_namespace_and_a_name() {
        let mut candidate = entry(ConnectorTransport::Http);
        candidate.endpoint = Some("https://mcp.example/rpc".into());
        for good in [
            "env:EVERNIGHT_TOKEN",
            "config:mcp_servers.files.api_key",
            "sealed:12",
            "file:/run/secrets/token",
            "vault:kv/arona/token",
        ] {
            candidate.credential_ref = Some(good.to_string());
            candidate.validate().expect(good);
        }
        // A bare name is a legacy reference, so a secret-shaped bare string
        // is ACCEPTED here on purpose: this type cannot detect secrets, and
        // pretending otherwise is what the earlier heuristic got wrong.
        for legacy in ["EVERNIGHT_TOKEN", "feishu-prod-token"] {
            candidate.credential_ref = Some(legacy.to_string());
            candidate.validate().expect(legacy);
        }
        for bad in ["env:", "env:has space", "other:name"] {
            candidate.credential_ref = Some(bad.into());
            assert_eq!(
                candidate.validate().expect_err(bad).field,
                "credential_ref",
                "{bad}"
            );
        }
    }

    #[test]
    fn tool_names_reject_the_separator_that_would_forge_a_capability() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["x".into()];
        candidate.tools = vec!["export".into(), "search".into()];
        candidate.validate().expect("plain names are fine");
        candidate.tools = vec!["a:b".into()];
        assert_eq!(candidate.validate().expect_err("colon").field, "tools");
        candidate.tools = vec!["same".into(), "same".into()];
        assert_eq!(candidate.validate().expect_err("dup").field, "tools");
        candidate.tools = vec![String::new()];
        assert_eq!(candidate.validate().expect_err("empty").field, "tools");
        candidate.tools = Vec::new();
        candidate.denylist = vec!["rm_rf".into()];
        candidate.validate().expect("a denylist is honoured");
        candidate.denylist = vec!["rm:rf".into()];
        assert_eq!(candidate.validate().expect_err("colon").field, "denylist");
    }

    #[test]
    fn the_converter_carries_the_deny_list_and_a_namespaced_reference() {
        let server = crate::external_mcp::McpServerConfig {
            name: "Files On Disk".into(),
            transport: crate::external_mcp::TransportType::Stdio,
            command: vec!["npx".into()],
            args: vec![],
            endpoint: None,
            api_key: Some("a-real-secret".into()),
            denylist: vec!["rm_rf".into()],
            env: BTreeMap::new(),
        };
        let converted = ConnectorEntry::from_mcp_server(&server);
        assert_eq!(converted.denylist, vec!["rm_rf".to_string()]);
        assert_eq!(
            converted.credential_ref.as_deref(),
            Some("config:mcp_servers.files-on-disk.api_key")
        );
        converted.validate().expect("the converted entry validates");
    }

    #[test]
    fn a_punctuation_only_name_still_converts_to_a_valid_id() {
        for name in ["!!", "A", "文件"] {
            let server = crate::external_mcp::McpServerConfig {
                name: name.into(),
                transport: crate::external_mcp::TransportType::Sse,
                command: Vec::new(),
                args: Vec::new(),
                endpoint: Some("https://mcp.example/sse".into()),
                api_key: None,
                denylist: Vec::new(),
                env: BTreeMap::new(),
            };
            let converted = ConnectorEntry::from_mcp_server(&server);
            assert!(is_connector_id(&converted.id), "{name} -> {}", converted.id);
            converted.validate().expect(name);
        }
    }

    #[test]
    fn an_unknown_json_field_is_tolerated_so_an_older_consumer_reads_a_newer_store() {
        let legacy = r#"{"id":"files","name":"Files","transport":"stdio","command":["npx"],"future_field":42}"#;
        let parsed: ConnectorEntry = serde_json::from_str(legacy).expect("forward compatible");
        assert_eq!(parsed.id, "files");
    }

    #[test]
    fn the_field_rules_that_have_no_other_way_to_bite() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["x".into()];
        candidate.name = "   ".into();
        assert_eq!(candidate.validate().expect_err("blank name").field, "name");
        candidate.name = "n".repeat(129);
        assert_eq!(candidate.validate().expect_err("long name").field, "name");
        candidate.name = "ok".into();
        candidate.description = "d".repeat(1025);
        assert_eq!(
            candidate.validate().expect_err("long description").field,
            "description"
        );
        candidate.description = String::new();
        candidate.capabilities = vec![String::new()];
        assert_eq!(
            candidate.validate().expect_err("empty capability").field,
            "capabilities"
        );
        candidate.capabilities = vec!["c".repeat(65)];
        assert_eq!(
            candidate.validate().expect_err("long capability").field,
            "capabilities"
        );
        candidate.capabilities = Vec::new();
        candidate.source = Some(ConnectorSource::Plugin {
            id: String::new(),
            version: "1.0.0".into(),
        });
        assert_eq!(
            candidate.validate().expect_err("empty plugin id").field,
            "source"
        );
        candidate.source = Some(ConnectorSource::Plugin {
            id: "p".into(),
            version: "  ".into(),
        });
        assert_eq!(
            candidate.validate().expect_err("blank version").field,
            "source"
        );
    }

    #[test]
    fn an_endpoint_must_be_dialable_and_carry_no_credential() {
        for bad in [
            "https://",
            "http://",
            "https://user:pass@mcp.example/rpc",
            "http://mcp example/rpc",
            "not a url",
            "https://./x",
        ] {
            let mut candidate = entry(ConnectorTransport::Http);
            candidate.endpoint = Some(bad.into());
            assert_eq!(
                candidate.validate().expect_err(bad).field,
                "endpoint",
                "{bad}"
            );
        }
        let mut ok = entry(ConnectorTransport::Http);
        ok.endpoint = Some("https://host.example.com:8443/rpc?x=1".into());
        ok.validate().expect("a real endpoint");
        let mut ipv6 = entry(ConnectorTransport::Http);
        ipv6.endpoint = Some("http://[2001:db8::1]:8080/rpc".into());
        ipv6.validate().expect("an IPv6 literal");
    }

    #[test]
    fn a_unix_endpoint_must_be_absolute() {
        let mut plana = entry(ConnectorTransport::Plana);
        plana.endpoint = Some("unix://relative.sock".into());
        assert_eq!(plana.validate().expect_err("relative").field, "endpoint");
        plana.endpoint = Some("unix:///run/evernight/inst-1.sock".into());
        plana.validate().expect("absolute");
    }

    #[test]
    fn a_blank_program_is_refused() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["   ".into()];
        assert_eq!(
            candidate.validate().expect_err("blank program").field,
            "command"
        );
        candidate.command = vec!["npx".into()];
        candidate.validate().expect("a real program passes");
    }

    #[test]
    fn the_reference_grammar_takes_the_leading_names_arona_allows() {
        let mut candidate = entry(ConnectorTransport::Http);
        candidate.endpoint = Some("https://mcp.example/rpc".into());
        for good in [
            "env:_INTERNAL_TOKEN",
            "file:/run/secrets/token",
            "sealed:12",
            "vault:.hidden/name",
            "config:a".to_string().as_str(),
        ] {
            candidate.credential_ref = Some(good.to_string());
            candidate.validate().expect(good);
        }
        // 129 bytes is past the window; 128 is exactly inside it.
        let long = format!("env:{}", "a".repeat(129));
        candidate.credential_ref = Some(long.clone());
        assert_eq!(
            candidate.validate().expect_err("too long").field,
            "credential_ref"
        );
        let ok = format!("env:{}", "a".repeat(128));
        candidate.credential_ref = Some(ok);
        candidate.validate().expect("128 bytes total");
    }

    #[test]
    fn the_env_and_denylist_caps_bite() {
        let mut candidate = entry(ConnectorTransport::Stdio);
        candidate.command = vec!["x".into()];
        candidate.env = (0..65)
            .map(|i| (format!("K{i}"), "v".to_string()))
            .collect();
        assert_eq!(candidate.validate().expect_err("too many env").field, "env");
        candidate.env = BTreeMap::new();
        candidate.env.insert("BIG".into(), "v".repeat(4097));
        assert_eq!(
            candidate.validate().expect_err("value too long").field,
            "env"
        );
        candidate.env = BTreeMap::new();
        candidate.denylist = (0..257).map(|i| format!("t{i}")).collect();
        assert_eq!(
            candidate.validate().expect_err("too many").field,
            "denylist"
        );
    }

    #[test]
    fn an_endpoint_keeps_a_query_that_merely_contains_at() {
        let mut candidate = entry(ConnectorTransport::Http);
        candidate.endpoint = Some("https://host.example/rpc?u=a@b".into());
        candidate
            .validate()
            .expect("an @ after the authority is not userinfo");
        candidate.endpoint = Some("https://:8443/rpc".into());
        assert_eq!(
            candidate.validate().expect_err("hostless").field,
            "endpoint"
        );
    }

    #[test]
    fn a_host_must_be_a_plausible_host_and_a_tool_name_has_a_byte_cap() {
        let mut candidate = exec_entry();
        candidate.endpoint = Some("https://ho_st.example/rpc".into());
        assert_eq!(
            candidate.validate().expect_err("underscore host").field,
            "endpoint"
        );
        candidate.endpoint = Some("https://host.example/rpc".into());
        candidate.validate().expect("a normal host");
        candidate.tools = vec!["t".repeat(129)];
        assert_eq!(candidate.validate().expect_err("long tool").field, "tools");
        candidate.tools = vec!["t".repeat(128)];
        candidate.validate().expect("128 bytes is the last allowed");
    }

    #[test]
    fn a_legacy_bare_reference_validates_so_existing_rows_adopt() {
        let mut candidate = exec_entry();
        for legacy in ["feishu-prod-token", "EVERNIGHT_TOKEN", "/run/x"] {
            candidate.credential_ref = Some(legacy.into());
            candidate.validate().expect(legacy);
        }
        let weird = format!("Bearer {}", "a".repeat(120));
        candidate.credential_ref = Some(weird);
        assert_eq!(
            candidate.validate().expect_err("too long").field,
            "credential_ref"
        );
    }

    #[test]
    fn a_plugin_source_has_the_shape_its_wire_rendering_needs() {
        let mut candidate = exec_entry();
        for (id, version) in [("ok-id", "1.2.3"), ("plugin.with_dots", "2.0.0-rc1")] {
            candidate.source = Some(ConnectorSource::Plugin {
                id: id.into(),
                version: version.into(),
            });
            candidate.validate().expect(id);
        }
        for (id, version) in [
            ("bad id", "1.0.0"),
            ("ok", "1.0 0"),
            ("ok", "1@0"),
            ("o".repeat(129).as_str(), "1.0.0"),
            ("ok", "1".repeat(65).as_str()),
        ] {
            candidate.source = Some(ConnectorSource::Plugin {
                id: id.into(),
                version: version.into(),
            });
            assert_eq!(
                candidate.validate().expect_err(id).field,
                "source",
                "{id} / {version}"
            );
        }
    }
}
