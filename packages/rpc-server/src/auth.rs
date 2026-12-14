//! Admission hooks: per-connection authentication and per-request guards.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::http::{HeaderMap, Uri};
use serde_json::Value;

use plana::jsonrpc::JsonRpcError;

/// Opaque per-connection identity established by the auth hook. Handlers
/// downcast it via [`crate::RpcRequestCtx::auth`].
pub type AuthContext = Arc<dyn Any + Send + Sync>;

/// The authenticated subject an operation belongs to.
///
/// The value is opaque to the framework: a service extracts it from its own
/// [`AuthContext`] in the [`PrincipalFn`] hook (a user id, a tenant, a token
/// fingerprint — whatever its auth model calls the subject). Every ownership
/// rule of the op channel compares principals, never connection ids, so a
/// client that reconnects keeps access to its own operations.
///
/// When no hook is configured (or the hook answers `None`), every connection
/// carries [`Principal::ANONYMOUS`]. That keeps the pre-registry behaviour:
/// any client of the same server may collect an op whose id it knows, and an
/// op survives a reconnect. A service that needs per-subject isolation must
/// configure the hook.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Principal(String);

impl Principal {
    /// The principal used when the service configured no extraction hook.
    pub const ANONYMOUS: &'static str = "anonymous";

    /// Adopt a subject id.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The shared fallback principal.
    pub fn anonymous() -> Self {
        Self(Self::ANONYMOUS.to_string())
    }

    /// The subject id as the service spelled it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Extracts the principal from the connection's auth context.
///
/// `None` falls back to [`Principal::anonymous`]. The hook runs once per
/// connection (and once per HTTP POST request), never on the dispatch path.
pub type PrincipalFn = Arc<dyn Fn(&AuthContext) -> Option<Principal> + Send + Sync>;

/// Runs once per WebSocket upgrade (and once per HTTP POST fallback
/// request). A denial aborts the handshake with HTTP 401 carrying the
/// returned JSON-RPC error body.
///
/// The boxed future is `'static`: hooks must extract owned data (tokens,
/// claims) from the header map before awaiting.
pub type ConnectionAuthFn = Arc<
    dyn Fn(
            &HeaderMap,
            &Uri,
        ) -> Pin<Box<dyn Future<Output = Result<AuthContext, JsonRpcError>> + Send>>
        + Send
        + Sync,
>;

/// Runs before every method dispatch on an authenticated connection. A
/// denial answers the request with the returned JSON-RPC error (fleet
/// convention: code `-32005` for auth failures).
///
/// As with [`ConnectionAuthFn`], the boxed future is `'static`.
pub type RequestGuardFn = Arc<
    dyn Fn(
            AuthContext,
            &str,
            &Value,
        ) -> Pin<Box<dyn Future<Output = Result<(), JsonRpcError>> + Send>>
        + Send
        + Sync,
>;
