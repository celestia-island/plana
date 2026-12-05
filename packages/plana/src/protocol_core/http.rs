use std::net::IpAddr;

use serde::Serialize;
use ts_rs::TS;

// ── Generic / Status ───────────────────────────────────────

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct OkResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct OkIdResponse {
    pub ok: bool,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct IdResponse {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct CreatedResponse {
    pub created: Vec<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct ErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct StatusResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub plugin_id: Option<String>,
}

// ── Health ─────────────────────────────────────────────────

/// Service health status. Serde uses lowercase so JSON returns "ok" etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
#[serde(rename_all = "lowercase")]
pub enum ServiceStatus {
    Ok,
    Degraded,
    Unhealthy,
}

/// Backend build profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Dev,
    Nightly,
    Prod,
    Mock,
}

/// Standard /api/health response for all plana backends (backend service
/// plane). Not to be confused with the malkuth supervision worker probe
/// `plana_celestia_types::malkuth::WorkerHealthResponse` (`/healthz` on the
/// worker-lifecycle plane) — a different type with a distinct field set.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct HealthResponse {
    pub status: ServiceStatus,
    pub version: String,
    pub kind: BackendKind,
    pub uptime: u64,
    pub network: NetworkInfo,
    /// Absent when unset: consumers flatten this base into service health
    /// payloads where a bare `null` field was deliberately retired (chest
    /// 2026-10-10 ruling); absence and null are equivalent to every .get()
    /// consumer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
}

impl HealthResponse {
    pub fn ok(
        version: impl Into<String>,
        kind: BackendKind,
        uptime: u64,
        network: NetworkInfo,
    ) -> Self {
        Self {
            status: ServiceStatus::Ok,
            version: version.into(),
            kind,
            uptime,
            network,
            build_hash: None,
            engine_version: None,
        }
    }

    /// Attach the build identity to a health payload.
    ///
    /// [`HealthResponse::ok`] deliberately leaves the hash empty, which is why
    /// every backend used to report `build_hash: null` on `/health` while its
    /// JSON-RPC twin said nothing at all. Services that know their revision
    /// chain this (typically `env!("VERSION_HASH")` / `env!("VERSION")`,
    /// exported by `plana_build_info::emit_version_line`) so HTTP and RPC
    /// answer with the same identity.
    pub fn with_build(
        mut self,
        build_hash: impl Into<String>,
        engine_version: Option<String>,
    ) -> Self {
        let hash = build_hash.into();
        if !hash.is_empty() {
            self.build_hash = Some(hash);
        }
        self.engine_version = engine_version;
        self
    }

    /// The version identity of this service, in the one shape every backend
    /// must expose on both `/health` and its `Service.Info` JSON-RPC method.
    pub fn version_report(&self) -> VersionReport {
        VersionReport {
            version: self.version.clone(),
            build_hash: self.build_hash.clone(),
            kind: self.kind,
            engine_version: self.engine_version.clone(),
        }
    }
}

/// The version half of a health payload, shared by HTTP and JSON-RPC.
///
/// Backends answer `Service.Info` with exactly this struct, built from the
/// same [`HealthResponse`] they serve on `/health`, so the two transports can
/// never drift apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct VersionReport {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub build_hash: Option<String>,
    pub kind: BackendKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub engine_version: Option<String>,
}

/// Wire method name of the JSON-RPC twin of `/health`. Every backend
/// registers this method and answers with [`VersionReport`].
pub const SERVICE_INFO_METHOD: &str = "Service.Info";

/// Network context from the incoming request.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct NetworkInfo {
    pub transport: String,
    pub region: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
}

impl NetworkInfo {
    pub fn unknown() -> Self {
        Self {
            transport: "sse".into(),
            region: "XX".into(),
            asn: None,
        }
    }
}

// ── Self geo (offline IP lookup) ───────────────────────────
//
// The type lives HERE, not in `rpc_server::geo`, because ts-rs exports
// one shared `httpTypes.ts`: a type behind the `rpc-server` feature
// would be dropped from the committed bindings by every default-feature
// `cargo test` and by `just gen bindings` (both run without that
// feature), leaving the generated contract dependent on which feature
// set ran last. `protocol-core` is never feature-gated, so the export
// anchor is stable. The lookup itself (databases, cascade) stays in
// `rpc_server::geo`.

/// One visitor's own classification.
///
/// Field names ARE the wire names (single words — no rename attribute).
/// Absent fields mean "this source did not know", which is different from a
/// zero: axis consumers must not read a five-field arm as a confident point.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct GeoSelfResponse {
    pub ip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub longitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub asn: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub org: Option<String>,
    /// Which offline source answered: "ip2region" | "maxmind" | "none".
    pub source: String,
}

impl GeoSelfResponse {
    /// An address nothing could place.
    #[must_use]
    pub fn unknown(ip: IpAddr) -> Self {
        Self {
            ip: ip.to_string(),
            latitude: None,
            longitude: None,
            country: None,
            region: None,
            city: None,
            timezone: None,
            asn: None,
            org: None,
            source: "none".into(),
        }
    }
}

/// Connection status of a dependency, as reported in health payloads.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct ConnectionStatus {
    pub connected: bool,
    pub latency: u64,
    #[serde(rename = "lastCheck")]
    pub last_check: String,
}

// ── RBAC ───────────────────────────────────────────────────
//
// These shapes are the CONTRACT for the admin RBAC listings. The canonical
// emitter is shittim-chest's `proxy::handlers::iam` (`user_row_to_json` /
// `group_row_to_json` plus the roster fields it attaches at the call site);
// until 2026-10-06 the DTOs drifted from that wire in both directions —
// fields the DTO promised that no emitter sent (`avatar_url`, `tier`,
// `updated_at` on groups) and fields the emitter sent that the DTO never
// grew (`updated_at` on users, the builtin/personal-visibility group
// bookkeeping). The scalars are reconciled here; the nested rosters
// (`members`, `workspaces`, per-user `groups`, presence) stay documented
// client-side extensions until they earn their own DTOs.

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct RbacUser {
    pub id: String,
    pub username: String,
    /// `auth_users.email` is nullable — accounts can exist without one.
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub is_active: bool,
    pub role: String,
    pub tier: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct RbacUsersResponse {
    pub users: Vec<RbacUser>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct RbacGroup {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// Members attached to this listing (the list response computes it from
    /// the membership table; single-group reads may not). Carried since the
    /// first DTO revision — the doc comment is what 2026-10-06 added.
    pub member_count: u32,
    /// Personal-visibility enforcement: members see only their own
    /// resources while the flag is on (and must acknowledge it once).
    pub enforce_personal_visibility: bool,
    /// Builtin groups ship with the deployment and cannot be deleted.
    pub is_builtin: bool,
    /// Stable key for a builtin group (e.g. "administrators"); null for
    /// admin-authored groups.
    pub builtin_key: Option<String>,
    /// Admin-authored per-locale display names (locale tag → name); null
    /// when none are authored.
    pub display_names: Option<std::collections::BTreeMap<String, String>>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct RbacGroupsResponse {
    pub groups: Vec<RbacGroup>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct MyPermissions {
    pub role: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct PermissionsResponse {
    pub role: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct GrantItem {
    pub id: String,
    pub scope: String,
    pub user_id: Option<String>,
    pub group_id: Option<String>,
    pub permission: String,
    pub resource_id: Option<String>,
    pub granted: bool,
    pub created_at: String,
}

impl GrantItem {
    /// Validate that the `permission` field holds a valid Permission path
    /// (leaf node like `"agent.read"`) or domain name (branch like `"agent"`).
    /// Returns `None` when valid; otherwise returns the invalid path.
    #[must_use]
    pub fn validate_permission(&self) -> Option<&str> {
        let valid = crate::protocol_core::rbac::Permission::from_path(&self.permission).is_some()
            || !crate::protocol_core::rbac::Permission::expand_domain(&self.permission).is_empty();
        if valid {
            None
        } else {
            Some(&self.permission)
        }
    }
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct GrantListResponse {
    pub grants: Vec<GrantItem>,
}

// ── OAuth ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct OAuthProvider {
    pub provider: String,
    pub client_id: String,
    pub client_secret_masked: String,
    pub public_domain: String,
    pub enabled: bool,
}

// ── Common response helpers ────────────────────────────────

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct DeletedResponse {
    pub deleted: u64,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct OkMessageResponse {
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "httpTypes.ts")]
pub struct ReadinessResponse {
    pub status: String,
    pub database: bool,
}

#[cfg(test)]
mod health_serde_tests {
    use super::*;

    #[test]
    fn optional_fields_stay_absent_when_none() {
        let health = HealthResponse::ok(
            "0.1.0 master:abc1234",
            BackendKind::Prod,
            60,
            NetworkInfo::unknown(),
        );
        let json = serde_json::to_value(&health).unwrap();
        let object = json.as_object().unwrap();
        assert!(
            !object.contains_key("build_hash"),
            "None -> absent: {object:?}"
        );
        assert!(!object.contains_key("engine_version"), "None -> absent");
        assert_eq!(object.get("status").and_then(|v| v.as_str()), Some("ok"));
        assert_eq!(object.get("kind").and_then(|v| v.as_str()), Some("prod"));
    }

    #[test]
    fn optional_fields_serialize_when_set() {
        let mut health = HealthResponse::ok("v", BackendKind::Dev, 1, NetworkInfo::unknown());
        health.build_hash = Some("abc1234".into());
        health.engine_version = Some("v".into());
        let json = serde_json::to_value(&health).unwrap();
        assert_eq!(json["build_hash"], "abc1234");
        assert_eq!(json["engine_version"], "v");
    }
}
