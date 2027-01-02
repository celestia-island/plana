//! The Streamable HTTP transport (the `2025-03-26` wire form): one POST
//! endpoint answering each request with a JSON body, behind an ordered guard.
//!
//! # Guard order
//!
//! Every request on the endpoint passes the same gates, in this order:
//!
//! 1. **Admission** (`401` / `503`) — [`Bearer::Closed`] answers `503` to
//!    every request and dispatches nothing; [`Bearer::Open`] requires
//!    `Authorization: Bearer <token>` under an equal-length constant-time
//!    compare and answers a missing or wrong token `401`. Neither the method,
//!    a header nor the body is looked at before this gate, so a closed face
//!    answers `503` even to a `GET` or an oversized `POST`.
//! 2. **Method** (`405`) — only `POST` is served; `GET` and `DELETE` answer
//!    `405` with `Allow: POST`. (`GET` would be the SSE answer stream of the
//!    `2024-11-05` HTTP transport; this leg is stateless and opens none.)
//! 3. **Origin** (`403`) — MCP `2025-03-26` requires servers to validate the
//!    `Origin` header against DNS rebinding. A request without `Origin` is
//!    admitted (non-browser MCP clients — DSH, OpenCode — do not send one);
//!    a request with `Origin` must name the request's own `Host` (the
//!    same-origin default) or one of [`HttpConfig::allowed_origins`]. An
//!    `Origin: null` is never admitted. This gate is a browser-side
//!    safeguard, not authentication: the bearer token is the authentication,
//!    and a missing `Origin` is not evidence of anything. Behind a reverse
//!    proxy that rewrites `Host`, name the external origins explicitly with
//!    [`HttpLeg::allow_origin`].
//! 4. **Body** (`413`) — the body is read up to
//!    [`HttpConfig::max_body_bytes`] (default [`DEFAULT_MAX_BODY_BYTES`] =
//!    2 MiB, the axum default made explicit); a larger body answers `413`.
//!    [`HttpLeg::with_max_body_bytes`] sets another cap; a host that mounts
//!    the leg into a router with its own body limit must keep the two
//!    consistent (this leg reads the raw body itself, so axum's
//!    `DefaultBodyLimit` does not apply to it).
//! 5. **Parse / dispatch** — a body that is not JSON answers `200` with a
//!    `-32700` JSON-RPC error object; otherwise the JSON-RPC answer is `200`,
//!    or `202` with no body for a notification (or an all-notification batch).
//!
//! Stateless: the leg issues no `Mcp-Session-Id`, requires none and ignores
//! one; the negotiated revision comes from the server's version set (by
//! default the Streamable HTTP set [`crate::protocol::STREAMABLE_HTTP_PROTOCOL_VERSIONS`]
//! = `{2025-03-26}`), never from a per-request header — `MCP-Protocol-Version`
//! is ignored.

use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    http::{
        HeaderMap, Method, StatusCode,
        header::{ALLOW, AUTHORIZATION, HOST, ORIGIN, WWW_AUTHENTICATE},
    },
    response::{IntoResponse, Response},
    routing::any,
};
use http_body_util::LengthLimitError;
use plana::jsonrpc::error_codes;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};

use crate::handler::McpHandler;
use crate::protocol::VersionSet;
use crate::server::McpServer;

/// The default request-body cap: 2 MiB (the axum default, set explicitly so
/// the leg owns it and a test pins it).
pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Equality that leaks only whether the lengths match, never where the bytes
/// differ: a length mismatch returns early, equal lengths fold every byte in
/// a single XOR accumulation with no content-dependent exit.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// How the HTTP leg admits callers.
#[derive(Debug, Clone, Default)]
pub enum Bearer {
    /// No token configured: every request is refused with `503` — the face
    /// is closed until an operator opens it. The default.
    #[default]
    Closed,
    /// Requests must present `Authorization: Bearer <token>`, compared in
    /// equal-length constant time; a missing or wrong token is refused with
    /// `401`.
    Open(SecretString),
}

/// Knobs of the HTTP leg; [`HttpConfig::default`] is the documented
/// baseline (`DEFAULT_MAX_BODY_BYTES`, no extra origins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    /// Maximum request-body bytes; a larger body answers `413`.
    pub max_body_bytes: usize,
    /// Extra exact origins (`scheme://host[:port]`) admitted besides the
    /// request's own `Host`; compared case-insensitively.
    pub allowed_origins: Vec<String>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            allowed_origins: Vec::new(),
        }
    }
}

/// The Streamable HTTP leg for one [`McpServer`].
pub struct HttpLeg<H> {
    server: Arc<McpServer<H>>,
    bearer: Bearer,
    config: HttpConfig,
}

impl<H> Clone for HttpLeg<H> {
    fn clone(&self) -> Self {
        Self {
            server: self.server.clone(),
            bearer: self.bearer.clone(),
            config: self.config.clone(),
        }
    }
}

impl<H> HttpLeg<H> {
    /// Bind the server to an admission rule. A server built without
    /// `with_versions` advertises the Streamable HTTP version set here
    /// (`{2025-03-26}`), not the stdio set.
    #[must_use]
    pub fn new(server: Arc<McpServer<H>>, bearer: Bearer) -> Self {
        Self {
            server: Arc::new(server.http_view()),
            bearer,
            config: HttpConfig::default(),
        }
    }

    /// The admission rule in force.
    #[must_use]
    pub fn bearer(&self) -> &Bearer {
        &self.bearer
    }

    /// The knobs in force.
    #[must_use]
    pub fn config(&self) -> &HttpConfig {
        &self.config
    }

    /// The protocol revisions this leg negotiates with.
    #[must_use]
    pub fn versions(&self) -> &VersionSet {
        self.server.versions()
    }

    /// Admit one more origin besides the request's own `Host`. Give the
    /// external origin (`scheme://host[:port]`) when a proxy rewrites `Host`.
    #[must_use]
    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        self.config.allowed_origins.push(origin.into());
        self
    }

    /// Replace the request-body cap (default [`DEFAULT_MAX_BODY_BYTES`]).
    #[must_use]
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.config.max_body_bytes = max_body_bytes;
        self
    }

    /// Replace all knobs at once.
    #[must_use]
    pub fn with_config(mut self, config: HttpConfig) -> Self {
        self.config = config;
        self
    }

    /// Override the protocol revisions of this leg (a server's
    /// `with_versions` override is kept; this replaces it for this leg only).
    #[must_use]
    pub fn with_versions(mut self, versions: VersionSet) -> Self {
        let mut view = self.server.http_view();
        view.set_versions(versions);
        self.server = Arc::new(view);
        self
    }

    /// The admission verdict: `Ok` continues to the method gate, `Err` is the
    /// HTTP refusal. Runs before every other gate.
    fn admit(&self, headers: &HeaderMap) -> Result<(), Response> {
        let Bearer::Open(expected) = &self.bearer else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP server not configured: no bearer token set",
            )
                .into_response());
        };
        let presented = presented_token(headers);
        if !presented.is_some_and(|presented| {
            ct_eq(presented.as_bytes(), expected.expose_secret().as_bytes())
        }) {
            return Err((
                StatusCode::UNAUTHORIZED,
                [(WWW_AUTHENTICATE, "Bearer")],
                "unauthorized",
            )
                .into_response());
        }
        Ok(())
    }

    /// The `Origin` verdict: absent admits, present must be same-host or in
    /// the allow list.
    fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        let Some(origin) = headers.get(ORIGIN) else {
            return true;
        };
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        origin_allowed(
            origin,
            headers.get(HOST).and_then(|value| value.to_str().ok()),
            &self.config,
        )
    }
}

impl<H: McpHandler> HttpLeg<H> {
    /// A router with the endpoint at `path` (merge or nest it into yours).
    /// Every method on the path reaches the guard chain; only `POST` is served.
    pub fn mount_at(self, path: &str) -> Router {
        Router::new().route(path, any(serve::<H>)).with_state(self)
    }

    /// [`Self::mount_at`] at `/`.
    pub fn router(self) -> Router {
        self.mount_at("/")
    }
}

async fn serve<H: McpHandler>(
    State(leg): State<HttpLeg<H>>,
    request: axum::extract::Request,
) -> Response {
    if let Err(refusal) = leg.admit(request.headers()) {
        return refusal;
    }
    if request.method() != Method::POST {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(ALLOW, "POST")],
            "only POST is served",
        )
            .into_response();
    }
    if !leg.origin_allowed(request.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "forbidden: the Origin header is not this server or an allowed origin",
        )
            .into_response();
    }
    let (_parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, leg.config.max_body_bytes).await {
        Ok(body) => body,
        Err(err) => {
            let over_limit = std::error::Error::source(&err)
                .is_some_and(|source| source.is::<LengthLimitError>());
            if over_limit {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!(
                        "request body exceeds the configured limit of {} bytes",
                        leg.config.max_body_bytes
                    ),
                )
                    .into_response();
            }
            return (
                StatusCode::BAD_REQUEST,
                "the request body could not be read",
            )
                .into_response();
        }
    };
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(e) => {
            return axum::Json(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": error_codes::PARSE_ERROR, "message": format!("Parse error: {e}") }
            }))
            .into_response();
        }
    };
    match leg.server.handle_message(&message).await {
        Some(response) => axum::Json(response).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// The token of an `Authorization: Bearer <token>` header (scheme
/// case-insensitive); `None` for anything else.
fn presented_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// The `Origin` policy: absent admits; `null` never; an allow-listed origin
/// admits; otherwise the origin's host[:port] must equal the `Host` header.
fn origin_allowed(origin: &str, host: Option<&str>, config: &HttpConfig) -> bool {
    let origin = origin.trim();
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let key = normalize_origin(origin);
    if config
        .allowed_origins
        .iter()
        .any(|allowed| normalize_origin(allowed) == key)
    {
        return true;
    }
    host.is_some_and(|host| same_host(origin, host.trim()))
}

/// Lower-case an origin string and drop a trailing slash.
fn normalize_origin(origin: &str) -> String {
    origin.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Whether `origin` names the same host[:port] as the request's `Host`
/// header. The scheme's default port (`http:80`, `https:443`) is normalized
/// away on both sides; any other port must match textually.
fn same_host(origin: &str, host: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    let Some(authority) = rest.split(['/', '?', '#']).next() else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => Some("80"),
        "https" => Some("443"),
        _ => None,
    };
    host_key(authority, default_port) == host_key(host, default_port)
}

/// `authority` lower-cased, with a default port and an empty port dropped.
fn host_key(authority: &str, default_port: Option<&str>) -> String {
    let lower = authority.trim().to_ascii_lowercase();
    if let Some((host, port)) = lower.rsplit_once(':')
        && (port.is_empty() || Some(port) == default_port)
    {
        return host.to_owned();
    }
    lower
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_matches_equality_semantics() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(!ct_eq(b"abcd", b"abc"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn presented_token_parses_the_bearer_scheme() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer tok-1".parse().unwrap());
        assert_eq!(presented_token(&headers), Some("tok-1"));
        headers.insert(AUTHORIZATION, "bearer   tok-2 ".parse().unwrap());
        assert_eq!(
            presented_token(&headers),
            Some("tok-2"),
            "scheme is case-insensitive, padding trimmed"
        );
        headers.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(presented_token(&headers), None);
        headers.insert(AUTHORIZATION, "Bearer".parse().unwrap());
        assert_eq!(presented_token(&headers), None);
        headers.remove(AUTHORIZATION);
        assert_eq!(presented_token(&headers), None);
    }

    #[test]
    fn bearer_defaults_closed_and_redacts_in_debug() {
        assert!(matches!(Bearer::default(), Bearer::Closed));
        let open = Bearer::Open(SecretString::new("sekrit-value".to_owned()));
        let debug = format!("{open:?}");
        assert!(!debug.contains("sekrit-value"), "{debug}");
    }

    #[test]
    fn http_config_defaults_to_the_documented_body_cap() {
        let config = HttpConfig::default();
        assert_eq!(config.max_body_bytes, 2 * 1024 * 1024);
        assert_eq!(config.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
        assert!(config.allowed_origins.is_empty());
    }

    /// The origin policy in both directions: absent admits, same-host
    /// (default ports normalized) admits, an allow-listed origin admits; a
    /// foreign origin, a foreign port and `null` are refused.
    /// MUT:origin-policy
    #[test]
    fn origin_policy_admits_absent_same_host_and_allowlisted_only() {
        let config = HttpConfig::default();
        assert!(origin_allowed(
            "https://example.com",
            Some("example.com"),
            &config
        ));
        assert!(origin_allowed(
            "http://example.com:80",
            Some("example.com"),
            &config
        ));
        assert!(origin_allowed(
            "https://example.com:443",
            Some("example.com:443"),
            &config
        ));
        assert!(
            origin_allowed("https://EXAMPLE.com", Some("example.com"), &config),
            "host compare is case-insensitive"
        );
        assert!(!origin_allowed(
            "http://evil.example",
            Some("example.com"),
            &config
        ));
        assert!(!origin_allowed(
            "https://example.com:8443",
            Some("example.com"),
            &config
        ));
        assert!(!origin_allowed("null", Some("example.com"), &config));
        assert!(!origin_allowed("https://example.com", None, &config));
        let with_allow = HttpConfig {
            allowed_origins: vec!["https://app.example/".to_owned()],
            ..HttpConfig::default()
        };
        assert!(origin_allowed(
            "https://app.example",
            Some("internal:9000"),
            &with_allow
        ));
        assert!(origin_allowed(
            "HTTPS://APP.EXAMPLE",
            Some("internal:9000"),
            &with_allow
        ));
        assert!(!origin_allowed(
            "https://other.example",
            Some("internal:9000"),
            &with_allow
        ));
        for sibling in [
            "https://app.example.evil.example",
            "https://app.example:8443",
            "https://app.example/foo",
            "http://app.example",
            "https://app.example@evil.example",
        ] {
            assert!(
                !origin_allowed(sibling, Some("internal:9000"), &with_allow),
                "sibling origin {sibling} must be refused"
            );
        }
        assert!(
            !same_host("https://app.example", "app.example.evil.example"),
            "a sibling host must not match a bare host under same_host"
        );
    }

    #[test]
    fn same_host_normalizes_the_default_port() {
        assert!(same_host("https://example.com", "example.com"));
        assert!(same_host("https://example.com:443", "example.com"));
        assert!(same_host("http://example.com", "example.com:80"));
        assert!(!same_host("http://example.com", "example.com:81"));
        assert!(!same_host("https://example.com", "example.com:4430"));
        assert!(!same_host("not-an-origin", "example.com"));
    }
}
