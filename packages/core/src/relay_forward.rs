//! The relay-forward client contract: a tunnel from a consumer to a service
//! published by a mesh node, reached through the evernight gateway's relay.
//!
//! This is the transport seam behind a `PolemosRemote` workspace source
//! (ledger L964's file-stream slice): the workspace manager names a node and a
//! service, and something dials it. The DIALING is evernight's — it owns the
//! relay wire format and the gateway session — so the contract lives here as a
//! trait and evernight supplies the implementation. Keeping the trait in plana
//! means a consumer (scepter's workspace provisioning) can depend on the
//! contract without depending on evernight's internals.
//!
//! The trait is deliberately small: open a tunnel, learn where it landed
//! locally, close it. Everything about how the tunnel is carried (direct dial
//! vs relay, E2EE, retries) belongs to the implementation.

use std::net::SocketAddr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// A service published by a mesh node, addressed by the node that hosts it
/// and the name it was published under.
///
/// `node_id` is the node's identity as the gateway knows it (the same id a
/// `PolemosRemote` workspace URI carries as its authority).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTarget {
    /// Hosting node id.
    pub node_id: String,
    /// Published service name (for example `sftp`).
    pub service_name: String,
}

impl RelayTarget {
    /// Address `service_name` on `node_id`.
    pub fn new(node_id: impl Into<String>, service_name: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            service_name: service_name.into(),
        }
    }
}

/// How a tunnel should be carried.
///
/// Every field is optional so a consumer that knows nothing about the
/// deployment can pass `Default` and let the implementation resolve the
/// gateway and the route itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayOptions {
    /// Gateway URL (`ws://host:port`). `None` lets the implementation use its
    /// configured gateway.
    pub gateway_url: Option<String>,
    /// `Bearer <token>` for a token-gated gateway.
    pub authorization: Option<String>,
    /// Always relay through the gateway; skip the direct dial.
    pub force_relay: bool,
    /// Local bind address for the tunnel's listener. `None` binds a
    /// loopback OS-assigned port.
    pub local_addr: Option<SocketAddr>,
}

/// Why a tunnel could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum RelayForwardError {
    /// The gateway could not be reached.
    #[error("relay gateway unreachable: {0}")]
    Gateway(String),
    /// The node or service is unknown to the gateway.
    #[error("relay target unavailable: {0}")]
    Target(String),
    /// Authorization was refused.
    #[error("relay authorization refused: {0}")]
    Unauthorized(String),
    /// Any other failure.
    #[error("relay forward failed: {0}")]
    Other(String),
}

/// An open tunnel: a local listener whose connections are carried to the
/// target service.
#[async_trait]
pub trait RelayTunnel: Send + Sync {
    /// The local address a consumer dials to reach the target through the
    /// tunnel. Loopback by default.
    fn local_addr(&self) -> SocketAddr;

    /// Close the tunnel and every session it is carrying. Idempotent.
    async fn close(&self);
}

/// Opens relay tunnels to services published by mesh nodes.
#[async_trait]
pub trait RelayForward: Send + Sync {
    /// Open a tunnel to `target`, carried per `options`.
    async fn open(
        &self,
        target: RelayTarget,
        options: RelayOptions,
    ) -> Result<Box<dyn RelayTunnel>, RelayForwardError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_round_trips_through_serde_with_snake_case_fields() {
        let target = RelayTarget::new("node-a", "sftp");
        let wire = serde_json::to_string(&target).unwrap();
        assert_eq!(wire, r#"{"node_id":"node-a","service_name":"sftp"}"#);
        let back: RelayTarget = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, target);
    }

    #[test]
    fn options_default_to_letting_the_implementation_decide_everything() {
        let options = RelayOptions::default();
        assert!(options.gateway_url.is_none());
        assert!(options.authorization.is_none());
        assert!(!options.force_relay);
        assert!(options.local_addr.is_none());
    }

    /// The error's Display is what a workspace outcome will carry to a user;
    /// pin the shape so a change is a conscious one.
    #[test]
    fn each_error_renders_its_category_and_detail() {
        assert_eq!(
            RelayForwardError::Target("no such node".into()).to_string(),
            "relay target unavailable: no such node"
        );
        assert_eq!(
            RelayForwardError::Gateway("dns".into()).to_string(),
            "relay gateway unreachable: dns"
        );
        assert_eq!(
            RelayForwardError::Unauthorized("token".into()).to_string(),
            "relay authorization refused: token"
        );
        assert_eq!(
            RelayForwardError::Other("io".into()).to_string(),
            "relay forward failed: io"
        );
    }

    /// A stub implementation proves the trait is object-safe and usable from a
    /// `Box<dyn RelayForward>` — the shape a consumer holds.
    struct StubTunnel(SocketAddr);

    #[async_trait]
    impl RelayTunnel for StubTunnel {
        fn local_addr(&self) -> SocketAddr {
            self.0
        }
        async fn close(&self) {}
    }

    struct StubForward;

    #[async_trait]
    impl RelayForward for StubForward {
        async fn open(
            &self,
            _target: RelayTarget,
            _options: RelayOptions,
        ) -> Result<Box<dyn RelayTunnel>, RelayForwardError> {
            Ok(Box::new(StubTunnel("127.0.0.1:1".parse().unwrap())))
        }
    }

    #[tokio::test]
    async fn the_trait_is_object_safe_and_round_trips_through_a_boxed_handle() {
        let forward: Box<dyn RelayForward> = Box::new(StubForward);
        let tunnel = forward
            .open(RelayTarget::new("node-a", "sftp"), RelayOptions::default())
            .await
            .expect("stub opens");
        assert_eq!(tunnel.local_addr().ip().to_string(), "127.0.0.1");
        tunnel.close().await;
    }
}
