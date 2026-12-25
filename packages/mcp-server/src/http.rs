//! The Streamable HTTP transport (the `2025-03-26` wire form): one POST
//! endpoint answering each request with a JSON body, behind a bearer guard.
//!
//! Stateless: the leg issues no `Mcp-Session-Id`, requires none and ignores
//! one; it never answers with an event stream and refuses `GET`. The HTTP
//! status is the transport's verdict (`401`, `503`); a request that is
//! admitted always gets a JSON-RPC answer in the body (`200`) or, for a
//! notification, `202` with no body.

use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, WWW_AUTHENTICATE},
    },
    response::{IntoResponse, Response},
    routing::post,
};
use plana::jsonrpc::error_codes;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};

use crate::handler::McpHandler;
use crate::server::McpServer;

/// Equality that leaks only the lengths, never where the bytes differ.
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
    /// constant time; a missing or wrong token is refused with `401`.
    Open(SecretString),
}

/// The Streamable HTTP leg for one [`McpServer`].
pub struct HttpLeg<H> {
    server: Arc<McpServer<H>>,
    bearer: Bearer,
}

impl<H> Clone for HttpLeg<H> {
    fn clone(&self) -> Self {
        Self {
            server: self.server.clone(),
            bearer: self.bearer.clone(),
        }
    }
}

impl<H> HttpLeg<H> {
    /// Bind the server to an admission rule.
    #[must_use]
    pub fn new(server: Arc<McpServer<H>>, bearer: Bearer) -> Self {
        Self { server, bearer }
    }

    /// The admission rule in force.
    #[must_use]
    pub fn bearer(&self) -> &Bearer {
        &self.bearer
    }

    /// The admission verdict: `Ok` dispatches, `Err` is the HTTP refusal.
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
}

impl<H: McpHandler> HttpLeg<H> {
    /// A router with the endpoint at `path` (merge or nest it into yours).
    pub fn mount_at(self, path: &str) -> Router {
        Router::new().route(path, post(serve::<H>)).with_state(self)
    }

    /// [`Self::mount_at`] at `/`.
    pub fn router(self) -> Router {
        self.mount_at("/")
    }
}

async fn serve<H: McpHandler>(
    State(leg): State<HttpLeg<H>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = leg.admit(&headers) {
        return refusal;
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(e) => return axum::Json(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": { "code": error_codes::PARSE_ERROR, "message": format!("Parse error: {e}") }
        }))
        .into_response(),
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
}
