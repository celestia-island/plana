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
/// and one of three addressing dimensions.
///
/// `node_id` is the node's identity as the gateway knows it (the same id a
/// `PolemosRemote` workspace URI carries as its authority).
///
/// # Addressing dimensions and the resolution contract
///
/// A service has a human-chosen **alias** (`service_name`, the name it was
/// published under), a semantic **kind** (`service_type`, e.g. `ssh` — what
/// the service IS, stable across alias renames) and a publisher-assigned
/// stable **uid** (`service_uid` — computed by the publisher; evernight
/// derives it from kind + port. Plana carries it as an opaque,
/// node-scoped string and never parses it). A consumer that knows the
/// node's naming never breaks: the implementation — evernight, the only
/// dialer; this crate performs no lookup — MUST resolve with this
/// precedence: **uid, then type, then alias**, each lane falling through
/// to the next when it produces no hit (a stale uid or an unmatched kind
/// is a weaker guess, never a refusal). A kind matching SEVERAL services
/// on the node needs a non-empty alias to disambiguate WITHIN that kind
/// set; disambiguating to nothing — and any lane matching more than one
/// service — is a `Target` error, never an arbitrary pick. An empty alias
/// means "no name known"; the alias lane is skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTarget {
    /// Hosting node id.
    pub node_id: String,
    /// Published service alias (for example `sftp`). The weakest addressing
    /// dimension: it resolves LAST and an empty value skips the lane.
    pub service_name: String,
    /// Semantic service kind (e.g. `ssh`). `None` = the consumer addresses
    /// by alias or uid only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_type: Option<String>,
    /// Publisher-assigned stable service id. `None` = the consumer has no
    /// uid for the service (it learns one from a `service.list`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_uid: Option<String>,
}

impl RelayTarget {
    /// Address the service published as `service_name` on `node_id`.
    pub fn new(node_id: impl Into<String>, service_name: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            service_name: service_name.into(),
            service_type: None,
            service_uid: None,
        }
    }

    /// Address the node's service of semantic kind `service_type`, carrying
    /// the kind as the alias guess (the canonical publishing convention
    /// names a service after its kind; when the node renamed it, the type
    /// lane still resolves — the alias guess simply misses).
    pub fn by_type(node_id: impl Into<String>, service_type: impl Into<String>) -> Self {
        let service_type = service_type.into();
        Self {
            node_id: node_id.into(),
            service_name: service_type.clone(),
            service_type: Some(service_type),
            service_uid: None,
        }
    }

    /// Address the node's service by its stable uid, with no alias known.
    /// The uid is scoped to the node — pairing it with a different
    /// `node_id` simply finds nothing and degrades through the remaining
    /// (empty) lanes to a `Target` error.
    pub fn by_uid(node_id: impl Into<String>, service_uid: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            service_name: String::new(),
            service_type: None,
            service_uid: Some(service_uid.into()),
        }
    }

    /// Attach a known uid to an existing target (e.g. after a
    /// `service.list` lookup returned the stable id for an alias).
    pub fn with_uid(mut self, service_uid: impl Into<String>) -> Self {
        self.service_uid = Some(service_uid.into());
        self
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

    /// Old wire (no identity fields) keeps parsing — the fields are
    /// additive, so a pre-identity consumer payload stays valid.
    #[test]
    fn wire_without_identity_fields_parses_and_omits_them_when_none() {
        let target: RelayTarget =
            serde_json::from_str(r#"{"node_id":"node-a","service_name":"ssh"}"#).unwrap();
        assert_eq!(target.service_type, None);
        assert_eq!(target.service_uid, None);

        let typed = RelayTarget::by_type("node-a", "ssh");
        let wire = serde_json::to_string(&typed).unwrap();
        assert_eq!(
            wire,
            r#"{"node_id":"node-a","service_name":"ssh","service_type":"ssh"}"#
        );
        let back: RelayTarget = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, typed);
    }

    /// The uid lane never leaks an alias guess onto the wire: `by_uid` is
    /// the "I know nothing but the stable id" constructor.
    #[test]
    fn a_uid_target_carries_no_alias_and_round_trips() {
        let target = RelayTarget::by_uid("node-a", "ssh-1a2b3c4d");
        assert_eq!(target.service_name, "");
        assert_eq!(target.service_type, None);
        let wire = serde_json::to_string(&target).unwrap();
        assert_eq!(
            wire,
            r#"{"node_id":"node-a","service_name":"","service_uid":"ssh-1a2b3c4d"}"#
        );
        let back: RelayTarget = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, target);
    }

    /// A uid learned from a lookup attaches to an alias-addressed target
    /// without rebuilding it.
    #[test]
    fn with_uid_upgrades_an_existing_target_in_place() {
        let target = RelayTarget::new("node-a", "ssh").with_uid("ssh-1a2b3c4d");
        assert_eq!(target.service_name, "ssh");
        assert_eq!(target.service_uid.as_deref(), Some("ssh-1a2b3c4d"));
        assert_eq!(target.service_type, None);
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
