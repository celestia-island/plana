//! The outer-shell bind: who controls this host.
//!
//! `shittim-chest`, `arona` and `entelecheia` run as services on a node whose
//! owner is the co-resident `evernight` — the **outer shell**. The shell injects
//! exactly three environment variables into each of them:
//!
//! | variable | meaning |
//! | --- | --- |
//! | [`ENV_UUID_VAR`] | the shell's instance UUID — the **only** claim of "who controls this host". It is read from the environment and nowhere else (never a database, a config file or a workspace document): a migrated host gets a new shell with a new UUID, and a stored label would outlive it. |
//! | [`ENV_SOCK_VAR`] | the shell's local JSON-RPC endpoint (a Unix socket path, or the path-like string plana maps to a named pipe). |
//! | [`ENV_TOKEN_VAR`] | the shared handshake credential. |
//!
//! Missing or malformed, any one of them is a startup refusal, and
//! [`ShellError`] names which. The one entry the services call is
//! [`Shell::bind`]; [`Shell::bind_with`] is the same handshake against an
//! injected transport (hermetic tests, alternate deployments).
//!
//! # The handshake is two-way and never sends the token
//!
//! A socket path proves nothing: any process on the host can bind one. So the
//! client does not present the token — it presents a *proof* over a fresh
//! nonce, and the shell answers with a proof over that nonce plus one of its
//! own. A peer that squats on the path learns nothing it could replay, and a
//! peer that merely holds the token's *shape* cannot answer:
//!
//! ```text
//! client → shell   System.Info { auth_nonce: Nc,
//!                                    auth_proof: HMAC(token, "evernight-shell-v1|client|" ‖ Nc) }
//! shell → client   { uuid, name, version, nonce: Nc, server_nonce: Ns,
//!                    proof: HMAC(token, "evernight-shell-v1|server|" ‖ uuid ‖ Nc ‖ Ns) }
//! ```
//!
//! The client then checks, in this order: the echoed nonce (freshness), the
//! UUID against `EVERNIGHT_UUID` (identity), and the proof (the peer holds the
//! token). The proof functions live in [`proof`] so the shell's server side
//! computes them from this same code, never a hand-copied twin.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use plana::jsonrpc::{error_codes, Id, JsonRpcRequest, JsonRpcResponse};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::auth::{ENV_SOCK_VAR, ENV_TOKEN_VAR, ENV_UUID_VAR, METHOD_SYSTEM_INFO};
use crate::transport::{IpcSocketTransport, Transport, TransportError};

/// How long [`Shell::bind`] waits for the whole handshake. A startup gate must
/// fail fast: the shell is on the same host, and a co-resident peer that cannot
/// answer one line in ten seconds is not going to.
pub const BIND_TIMEOUT: Duration = Duration::from_secs(10);

/// Fresh random bytes per nonce (256 bits), rendered as 64 hex characters.
const NONCE_BYTES: usize = 32;

/// Longest socket address accepted from the environment. Linux limits a
/// Unix socket path to 108 bytes; a Windows pipe name may be longer, so the
/// cap only stops absurd input — it is not the kernel's limit.
const MAX_SOCK_LEN: usize = 256;

/// Proof primitives shared by both ends of the handshake.
pub mod proof {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    /// Domain separator: every proof in this protocol starts with this, so a
    /// proof can never be read as — or replayed as — another MAC under the
    /// same key.
    pub const CONTEXT: &str = "evernight-shell-v1";

    fn mac(token: &str, parts: &[&str]) -> HmacSha256 {
        let mut mac =
            HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts a key of any length");
        mac.update(CONTEXT.as_bytes());
        for part in parts {
            mac.update(b"|");
            mac.update(part.as_bytes());
        }
        mac
    }

    /// The client's proof over its nonce: binds this key to this challenge.
    pub fn client_proof(token: &str, client_nonce: &str) -> String {
        hex::encode(
            mac(token, &["client", client_nonce])
                .finalize()
                .into_bytes(),
        )
    }

    /// The shell's proof: binds the key to its UUID, the client's nonce and
    /// its own, so the answer is fresh and names the identity it claims.
    pub fn server_proof(token: &str, uuid: &str, client_nonce: &str, server_nonce: &str) -> String {
        hex::encode(
            mac(token, &["server", uuid, client_nonce, server_nonce])
                .finalize()
                .into_bytes(),
        )
    }

    /// Whether a presented client proof is the one this key yields for the
    /// nonce. The comparison is the MAC's own constant-time verify.
    pub fn client_proof_matches(token: &str, client_nonce: &str, presented: &str) -> bool {
        matches(mac(token, &["client", client_nonce]), presented)
    }

    /// Whether a presented server proof is the one this key yields for the
    /// identity and the two nonces. The comparison is the MAC's own
    /// constant-time verify.
    pub fn server_proof_matches(
        token: &str,
        uuid: &str,
        client_nonce: &str,
        server_nonce: &str,
        presented: &str,
    ) -> bool {
        matches(
            mac(token, &["server", uuid, client_nonce, server_nonce]),
            presented,
        )
    }

    /// Decode is the length check; `verify_slice` is the constant-time one. A
    /// proof that is not hex is not a proof, and answers `false` rather than
    /// an error: the caller's only move is to refuse either way.
    fn matches(computed: HmacSha256, presented: &str) -> bool {
        match hex::decode(presented) {
            Ok(tag) => computed.verify_slice(&tag).is_ok(),
            Err(_) => false,
        }
    }
}

/// A fresh nonce: 256 random bits as 64 lowercase hex characters.
pub fn new_nonce() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// A credential whose `Debug` is redacted. It lives in memory only.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Every way the bind refuses, each naming its cause.
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    /// `EVERNIGHT_UUID` is unset or blank.
    #[error("EVERNIGHT_UUID is not set: the outer evernight shell must inject its instance UUID")]
    MissingUuid,
    /// `EVERNIGHT_SOCK` is unset or blank.
    #[error("EVERNIGHT_SOCK is not set: the outer evernight shell must inject its local endpoint")]
    MissingSock,
    /// `EVERNIGHT_TOKEN` is unset or blank.
    #[error("EVERNIGHT_TOKEN is not set: the outer evernight shell must inject the handshake credential")]
    MissingToken,
    /// `EVERNIGHT_UUID` is not a UUID.
    #[error("EVERNIGHT_UUID is not a UUID: {0:?}")]
    MalformedUuid(String),
    /// `EVERNIGHT_SOCK` is not a usable local socket address.
    #[error("EVERNIGHT_SOCK is not a usable local socket address: {0:?}")]
    MalformedSock(String),
    /// The peer at the endpoint could not be reached or did not speak the
    /// one-line JSON-RPC protocol.
    #[error("cannot reach the outer evernight at {sock}: {source}")]
    Connect {
        sock: String,
        source: TransportError,
    },
    /// The peer accepted the connection and did not answer in time.
    #[error("the outer evernight at {sock} did not answer the handshake in time")]
    Timeout { sock: String },
    /// The peer refused the client proof.
    #[error("the outer evernight at {sock} refused the handshake credential")]
    Unauthorized { sock: String },
    /// The peer is a different shell than `EVERNIGHT_UUID` names.
    #[error(
        "the outer evernight at {sock} is {got}, but EVERNIGHT_UUID names {expected}: \
         this process is bound to a different shell"
    )]
    IdentityMismatch {
        sock: String,
        expected: String,
        got: String,
    },
    /// The peer did not echo the nonce or did not prove it holds the token.
    #[error("the peer at {sock} did not prove it holds EVERNIGHT_TOKEN")]
    ProofMismatch { sock: String },
    /// The peer answered something that is not the handshake shape.
    #[error("the peer at {sock} answered a malformed handshake: {what}")]
    PeerMalformed { sock: String, what: &'static str },
}

/// The three environment values, strictly read.
#[derive(Debug, Clone)]
pub struct ShellEnv {
    pub uuid: Uuid,
    pub sock: String,
    token: Secret,
}

impl ShellEnv {
    /// Reads the three variables from the process environment.
    ///
    /// Checked in the contract's order — UUID, endpoint, credential — so a
    /// half-configured host names the first thing missing rather than an
    /// arbitrary one.
    pub fn from_env() -> Result<Self, ShellError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// The same read against a lookup (tests, alternate environments).
    pub fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Result<Self, ShellError> {
        let uuid_raw = lookup(ENV_UUID_VAR)
            .filter(|value| !value.trim().is_empty())
            .ok_or(ShellError::MissingUuid)?;
        let uuid = Uuid::parse_str(uuid_raw.trim())
            .map_err(|_| ShellError::MalformedUuid(truncate(&uuid_raw)))?;

        let sock = lookup(ENV_SOCK_VAR)
            .filter(|value| !value.trim().is_empty())
            .ok_or(ShellError::MissingSock)?;
        let sock = sock.trim().to_string();
        if sock.len() > MAX_SOCK_LEN || sock.chars().any(char::is_control) {
            return Err(ShellError::MalformedSock(truncate(&sock)));
        }

        let token = lookup(ENV_TOKEN_VAR)
            .filter(|value| !value.trim().is_empty())
            .ok_or(ShellError::MissingToken)?;

        Ok(Self {
            uuid,
            sock,
            token: Secret(token),
        })
    }
}

/// Keep an offending value short enough to put in an error message.
fn truncate(value: &str) -> String {
    value.chars().take(64).collect()
}

/// A verified bind to the outer shell. It exists only after the handshake
/// succeeded, so holding one *is* the proof that the shell was reached and
/// checked. The token is carried for later calls and never printed.
#[derive(Clone)]
pub struct ShellHandle {
    uuid: Uuid,
    sock: String,
    peer_name: Option<String>,
    peer_version: Option<String>,
    verified_at: SystemTime,
    token: Secret,
}

impl fmt::Debug for ShellHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellHandle")
            .field("uuid", &self.uuid)
            .field("sock", &self.sock)
            .field("peer_name", &self.peer_name)
            .field("peer_version", &self.peer_version)
            .field("verified_at", &self.verified_at)
            .field("token", &self.token)
            .finish()
    }
}

/// Read-only shell status for a health or webui face. Never carries the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellStatus {
    /// The shell's instance UUID as env-injected.
    pub uuid: String,
    /// The endpoint the shell was reached at.
    pub sock: String,
    /// The shell's reported name (`System.Info`'s `name`), when it gave one.
    pub peer_name: Option<String>,
    /// The shell's reported version, when it gave one.
    pub peer_version: Option<String>,
    /// When the handshake verified, in seconds since the Unix epoch.
    pub verified_at_unix: u64,
}

impl ShellHandle {
    /// The shell's instance UUID.
    pub fn uuid(&self) -> Uuid {
        self.uuid
    }

    /// The endpoint the shell was reached at.
    pub fn sock(&self) -> &str {
        &self.sock
    }

    /// The shell's reported name, when it gave one.
    pub fn peer_name(&self) -> Option<&str> {
        self.peer_name.as_deref()
    }

    /// The shell's reported version, when it gave one.
    pub fn peer_version(&self) -> Option<&str> {
        self.peer_version.as_deref()
    }

    /// When the handshake verified.
    pub fn verified_at(&self) -> SystemTime {
        self.verified_at
    }

    /// A transport bound to the verified endpoint. Every later call to the
    /// shell rides this socket; the credential is attached per request by
    /// the caller (the dispatch envelope's `auth` field).
    pub fn transport(&self) -> IpcSocketTransport {
        IpcSocketTransport::new(&self.sock)
    }

    /// The status a health or webui face shows.
    pub fn status(&self) -> ShellStatus {
        ShellStatus {
            uuid: self.uuid.to_string(),
            sock: self.sock.clone(),
            peer_name: self.peer_name.clone(),
            peer_version: self.peer_version.clone(),
            verified_at_unix: self
                .verified_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|since| since.as_secs())
                .unwrap_or(0),
        }
    }
}

/// The outer-shell bind.
pub struct Shell;

impl Shell {
    /// Reads the three variables from the environment and binds to the shell
    /// at `EVERNIGHT_SOCK`. The one entry a service calls at startup.
    pub async fn bind() -> Result<ShellHandle, ShellError> {
        let env = ShellEnv::from_env()?;
        let transport = Arc::new(IpcSocketTransport::new(&env.sock));
        Self::bind_with(env, transport).await
    }

    /// The same handshake against an injected transport, with the default
    /// [`BIND_TIMEOUT`].
    pub async fn bind_with(
        env: ShellEnv,
        transport: Arc<dyn Transport>,
    ) -> Result<ShellHandle, ShellError> {
        Self::bind_with_deadline(env, transport, BIND_TIMEOUT).await
    }

    /// The handshake with an explicit deadline for the whole exchange.
    pub async fn bind_with_deadline(
        env: ShellEnv,
        transport: Arc<dyn Transport>,
        deadline: Duration,
    ) -> Result<ShellHandle, ShellError> {
        let client_nonce = new_nonce();
        let request = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(Id::new_uuid()),
            method: METHOD_SYSTEM_INFO.into(),
            // The token itself never leaves this process.
            params: Some(serde_json::json!({
                "auth_nonce": client_nonce,
                "auth_proof": proof::client_proof(env.token.expose(), &client_nonce),
            })),
        };
        let sock = env.sock.clone();
        let response = match tokio::time::timeout(deadline, transport.call(request)).await {
            Ok(Ok(response)) => response,
            Ok(Err(source)) => return Err(ShellError::Connect { sock, source }),
            Err(_) => return Err(ShellError::Timeout { sock }),
        };
        Self::verify(env, client_nonce, response)
    }

    /// The checking half of the handshake, split out so every refusal is
    /// testable without a transport: nonce echo, then identity, then proof.
    fn verify(
        env: ShellEnv,
        client_nonce: String,
        response: JsonRpcResponse,
    ) -> Result<ShellHandle, ShellError> {
        let sock = env.sock.clone();
        if let Some(error) = response.error {
            return Err(if error.code == error_codes::AUTH_ERROR {
                ShellError::Unauthorized { sock }
            } else {
                ShellError::PeerMalformed {
                    sock,
                    what: "System.Info answered an error",
                }
            });
        }
        let fields = response
            .result
            .and_then(|result| result.as_object().cloned())
            .ok_or(ShellError::PeerMalformed {
                sock: sock.clone(),
                what: "result is not an object",
            })?;
        let text = |key: &str| fields.get(key).and_then(Value::as_str).map(str::to_owned);

        // Freshness: the answer must be about this challenge.
        let echoed = text("nonce").ok_or(ShellError::PeerMalformed {
            sock: sock.clone(),
            what: "no nonce echo",
        })?;
        if echoed != client_nonce {
            return Err(ShellError::ProofMismatch { sock });
        }

        // Identity: this process is bound to one shell by its environment.
        let got = text("uuid").ok_or(ShellError::PeerMalformed {
            sock: sock.clone(),
            what: "no uuid",
        })?;
        let got = Uuid::parse_str(got.trim()).map_err(|_| ShellError::PeerMalformed {
            sock: sock.clone(),
            what: "uuid is not a UUID",
        })?;
        if got != env.uuid {
            return Err(ShellError::IdentityMismatch {
                sock,
                expected: env.uuid.to_string(),
                got: got.to_string(),
            });
        }

        // Possession: the peer holds the token.
        let server_nonce = text("server_nonce").ok_or(ShellError::PeerMalformed {
            sock: sock.clone(),
            what: "no server_nonce",
        })?;
        let presented = text("proof").ok_or(ShellError::PeerMalformed {
            sock: sock.clone(),
            what: "no proof",
        })?;
        if !proof::server_proof_matches(
            env.token.expose(),
            &env.uuid.to_string(),
            &client_nonce,
            &server_nonce,
            &presented,
        ) {
            return Err(ShellError::ProofMismatch { sock });
        }

        Ok(ShellHandle {
            uuid: env.uuid,
            sock: env.sock,
            peer_name: text("name"),
            peer_version: text("version"),
            verified_at: SystemTime::now(),
            token: env.token,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;

    const UUID: &str = "6f1c2a3e-9b4d-4c5e-8a7f-0123456789ab";
    const TOKEN: &str = "<your-evernight-token>";

    fn lookup(
        uuid: Option<&str>,
        sock: Option<&str>,
        token: Option<&str>,
    ) -> impl FnMut(&str) -> Option<String> {
        let mut values = HashMap::new();
        if let Some(uuid) = uuid {
            values.insert(ENV_UUID_VAR.to_string(), uuid.to_string());
        }
        if let Some(sock) = sock {
            values.insert(ENV_SOCK_VAR.to_string(), sock.to_string());
        }
        if let Some(token) = token {
            values.insert(ENV_TOKEN_VAR.to_string(), token.to_string());
        }
        move |name| values.get(name).cloned()
    }

    fn env() -> ShellEnv {
        ShellEnv::from_lookup(lookup(
            Some(UUID),
            Some("/run/celestia/evernight-e.sock"),
            Some(TOKEN),
        ))
        .expect("the three values parse")
    }

    // ── a fake shell ────────────────────────────────────────────────────

    type Reply<'a> =
        Pin<Box<dyn Future<Output = Result<JsonRpcResponse, TransportError>> + Send + 'a>>;

    struct FakeShell {
        reply: Box<dyn Fn(&JsonRpcRequest) -> Reply<'_> + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl Transport for FakeShell {
        async fn call(&self, req: JsonRpcRequest) -> Result<JsonRpcResponse, TransportError> {
            (self.reply)(&req).await
        }
    }

    fn fake(
        reply: impl Fn(&JsonRpcRequest) -> Reply<'_> + Send + Sync + 'static,
    ) -> Arc<dyn Transport> {
        Arc::new(FakeShell {
            reply: Box::new(reply),
        })
    }

    fn immediate(
        reply: impl Fn(&JsonRpcRequest) -> Result<JsonRpcResponse, TransportError>
            + Send
            + Sync
            + 'static,
    ) -> Arc<dyn Transport> {
        fake(move |request| Box::pin(std::future::ready(reply(request))))
    }

    async fn bind_against(transport: Arc<dyn Transport>) -> Result<ShellHandle, ShellError> {
        Shell::bind_with_deadline(env(), transport, Duration::from_secs(5)).await
    }

    /// The shell's side of the handshake, built from the shared proof code —
    /// exactly how the real server does it.
    fn shell_reply(
        token: &str,
        uuid: &str,
    ) -> impl Fn(&JsonRpcRequest) -> Result<JsonRpcResponse, TransportError> + Send + Sync + 'static
    {
        let token = token.to_string();
        let uuid = uuid.to_string();
        move |request| {
            let params = request.params.as_ref().expect("handshake carries params");
            let nonce = params["auth_nonce"].as_str().expect("nonce").to_string();
            let server_nonce = new_nonce();
            Ok(JsonRpcResponse::success(
                request.id.clone().unwrap_or_default(),
                serde_json::json!({
                    "name": "evernight",
                    "version": "0.1.0",
                    "uuid": uuid,
                    "nonce": nonce,
                    "server_nonce": server_nonce,
                    "proof": proof::server_proof(&token, &uuid, &nonce, &server_nonce),
                }),
            ))
        }
    }

    // ── environment ─────────────────────────────────────────────────────

    #[test]
    fn the_three_values_parse_and_the_token_is_redacted() {
        let env = env();
        assert_eq!(env.uuid.to_string(), UUID);
        assert_eq!(env.sock, "/run/celestia/evernight-e.sock");
        assert_eq!(env.token.expose(), TOKEN);
        let rendered = format!("{env:?}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(
            !rendered.contains(TOKEN),
            "Debug must not print the token: {rendered}"
        );
    }

    #[test]
    fn values_are_trimmed_and_the_uuid_is_normalised() {
        let env = ShellEnv::from_lookup(lookup(
            Some("  \n6F1C2A3E-9B4D-4C5E-8A7F-0123456789AB "),
            Some(" /run/x.sock "),
            Some(TOKEN),
        ))
        .expect("whitespace around values is not part of them");
        assert_eq!(env.uuid.to_string(), UUID);
        assert_eq!(env.sock, "/run/x.sock");
    }

    /// The contract's order: with everything missing, the first thing named is
    /// the UUID; with the UUID present, the endpoint; and so on.
    #[test]
    fn missing_values_are_named_in_contract_order() {
        assert!(matches!(
            ShellEnv::from_lookup(lookup(None, None, None)),
            Err(ShellError::MissingUuid)
        ));
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some(UUID), None, None)),
            Err(ShellError::MissingSock)
        ));
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some(UUID), Some("/run/x.sock"), None)),
            Err(ShellError::MissingToken)
        ));
    }

    #[test]
    fn blank_values_count_as_missing() {
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some("   "), Some("/run/x.sock"), Some(TOKEN))),
            Err(ShellError::MissingUuid)
        ));
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some(UUID), Some("\t"), Some(TOKEN))),
            Err(ShellError::MissingSock)
        ));
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some(UUID), Some("/run/x.sock"), Some(" "))),
            Err(ShellError::MissingToken)
        ));
    }

    #[test]
    fn a_non_uuid_is_refused_by_name() {
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some("celestia-042"), Some("/run/x.sock"), Some(TOKEN))),
            Err(ShellError::MalformedUuid(value)) if value == "celestia-042"
        ));
    }

    #[test]
    fn an_unusable_endpoint_is_refused() {
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some(UUID), Some("/run/x\0.sock"), Some(TOKEN))),
            Err(ShellError::MalformedSock(_))
        ));
        let long = format!("/run/{}.sock", "a".repeat(MAX_SOCK_LEN));
        assert!(matches!(
            ShellEnv::from_lookup(lookup(Some(UUID), Some(&long), Some(TOKEN))),
            Err(ShellError::MalformedSock(_))
        ));
    }

    // ── proofs ──────────────────────────────────────────────────────────

    /// Fixed vectors: the proof is a deterministic function of its inputs, so
    /// both ends agree byte for byte and a change to any input moves it.
    #[test]
    fn proofs_are_deterministic_and_bound_to_every_input() {
        let client = proof::client_proof(TOKEN, "aa");
        assert_eq!(client, proof::client_proof(TOKEN, "aa"));
        assert_eq!(client.len(), 64);
        assert_ne!(client, proof::client_proof(TOKEN, "bb"));
        assert_ne!(client, proof::client_proof("other", "aa"));

        let server = proof::server_proof(TOKEN, UUID, "aa", "bb");
        assert_eq!(server, proof::server_proof(TOKEN, UUID, "aa", "bb"));
        assert_ne!(server, proof::server_proof(TOKEN, UUID, "aa", "cc"));
        assert_ne!(server, proof::server_proof(TOKEN, UUID, "ab", "bb"));
        assert_ne!(server, proof::server_proof(TOKEN, "other", "aa", "bb"));
        // The two roles never produce the same tag for the same nonces.
        assert_ne!(
            proof::client_proof(TOKEN, "aa"),
            proof::server_proof(TOKEN, UUID, "aa", "aa")
        );
    }

    #[test]
    fn proof_verification_rejects_wrong_and_malformed_proofs() {
        let client = proof::client_proof(TOKEN, "aa");
        assert!(proof::client_proof_matches(TOKEN, "aa", &client));
        assert!(!proof::client_proof_matches(TOKEN, "ab", &client));
        assert!(!proof::client_proof_matches("other", "aa", &client));
        assert!(!proof::client_proof_matches(TOKEN, "aa", "not hex"));
        assert!(!proof::client_proof_matches(TOKEN, "aa", ""));
        assert!(!proof::client_proof_matches(TOKEN, "aa", &client[..63]));

        let server = proof::server_proof(TOKEN, UUID, "aa", "bb");
        assert!(proof::server_proof_matches(
            TOKEN, UUID, "aa", "bb", &server
        ));
        assert!(!proof::server_proof_matches(
            TOKEN, UUID, "aa", "bb", &client
        ));
    }

    #[test]
    fn nonces_are_fresh_hex() {
        let a = new_nonce();
        let b = new_nonce();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    // ── handshake ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_shell_that_holds_the_token_binds() {
        let handle = bind_against(immediate(shell_reply(TOKEN, UUID)))
            .await
            .expect("binds");
        assert_eq!(handle.uuid().to_string(), UUID);
        assert_eq!(handle.sock(), "/run/celestia/evernight-e.sock");
        assert_eq!(handle.peer_name(), Some("evernight"));
        assert_eq!(handle.peer_version(), Some("0.1.0"));

        let status = serde_json::to_value(handle.status()).expect("status serialises");
        assert_eq!(status["uuid"], UUID);
        assert_eq!(status["peer_name"], "evernight");
        assert!(status["verified_at_unix"].as_u64().unwrap() > 0);
        let rendered = format!("{handle:?}");
        assert!(
            !rendered.contains(TOKEN),
            "handle Debug must redact: {rendered}"
        );
    }

    #[tokio::test]
    async fn the_request_carries_a_proof_and_never_the_token() {
        let seen: Arc<std::sync::Mutex<Option<JsonRpcRequest>>> = Default::default();
        let capture = seen.clone();
        let reply = shell_reply(TOKEN, UUID);
        bind_against(immediate(move |request| {
            *capture.lock().unwrap() = Some(request.clone());
            reply(request)
        }))
        .await
        .expect("binds");

        let request = seen.lock().unwrap().clone().expect("the shell saw it");
        assert_eq!(request.method, "System.Info");
        let wire = serde_json::to_string(&request).expect("serialises");
        assert!(!wire.contains(TOKEN), "the token must not be sent: {wire}");
        let params = request.params.expect("params");
        let nonce = params["auth_nonce"].as_str().expect("nonce");
        assert!(proof::client_proof_matches(
            TOKEN,
            nonce,
            params["auth_proof"].as_str().expect("proof"),
        ));
    }

    #[tokio::test]
    async fn another_shell_is_an_identity_mismatch() {
        let other = "00000000-0000-4000-8000-000000000001";
        assert!(matches!(
            bind_against(immediate(shell_reply(TOKEN, other))).await,
            Err(ShellError::IdentityMismatch { got, expected, .. }) if got == other && expected == UUID
        ));
    }

    #[tokio::test]
    async fn a_peer_without_the_token_cannot_bind() {
        assert!(matches!(
            bind_against(immediate(shell_reply("not-the-token", UUID))).await,
            Err(ShellError::ProofMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn an_answer_about_another_challenge_is_not_fresh() {
        let reply = shell_reply(TOKEN, UUID);
        assert!(matches!(
            bind_against(immediate(move |request| {
                let mut response = reply(request)?;
                response.result.as_mut().expect("result")["nonce"] = Value::String("0".repeat(64));
                Ok(response)
            }))
            .await,
            Err(ShellError::ProofMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn a_refused_credential_is_unauthorized() {
        assert!(matches!(
            bind_against(immediate(|request| {
                Ok(JsonRpcResponse::error(
                    request.id.clone().unwrap_or_default(),
                    plana::jsonrpc::JsonRpcError::new(
                        error_codes::AUTH_ERROR,
                        "dispatch authentication required",
                    ),
                ))
            }))
            .await,
            Err(ShellError::Unauthorized { .. })
        ));
    }

    /// An old shell answers the legacy `System.Info` shape: no nonce echo, no
    /// identity, no proof. Each missing field is named.
    #[tokio::test]
    async fn an_old_shell_without_the_identity_fields_is_malformed() {
        // (what is missing, the fields that are present, whether the nonce is
        // echoed — the freshness check runs first, so only the "no nonce echo"
        // case may leave it out)
        let cases: [(&'static str, Value, bool); 4] = [
            ("no nonce echo", serde_json::json!({ "uuid": UUID }), false),
            ("no uuid", serde_json::json!({}), true),
            (
                "no server_nonce",
                serde_json::json!({ "uuid": UUID, "proof": "00" }),
                true,
            ),
            (
                "no proof",
                serde_json::json!({ "uuid": UUID, "server_nonce": "bb" }),
                true,
            ),
        ];
        for (what, result, echo_nonce) in cases {
            let reply = shell_reply(TOKEN, UUID);
            let error = bind_against(immediate(move |request| {
                let mut response = reply(request)?;
                let nonce = response.result.as_ref().expect("result")["nonce"].clone();
                let mut result = result.clone();
                if echo_nonce {
                    result["nonce"] = nonce;
                }
                response.result = Some(result);
                Ok(response)
            }))
            .await
            .expect_err("refuses");
            assert!(
                matches!(error, ShellError::PeerMalformed { what: got, .. } if got == what),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_error_answer_that_is_not_auth_is_malformed() {
        assert!(matches!(
            bind_against(immediate(|request| {
                Ok(JsonRpcResponse::error(
                    request.id.clone().unwrap_or_default(),
                    plana::jsonrpc::JsonRpcError::new(
                        error_codes::METHOD_NOT_FOUND,
                        "no such method",
                    ),
                ))
            }))
            .await,
            Err(ShellError::PeerMalformed { .. })
        ));
    }

    #[tokio::test]
    async fn an_unreachable_peer_is_a_connect_error() {
        let error = bind_against(immediate(|_| {
            Err(TransportError::Connect("refused".into()))
        }))
        .await
        .expect_err("refuses");
        assert!(
            matches!(error, ShellError::Connect { ref source, .. } if matches!(source, TransportError::Connect(_))),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_silent_peer_times_out() {
        let error = Shell::bind_with_deadline(
            env(),
            fake(|_| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    unreachable!("the deadline fires first")
                })
            }),
            Duration::from_millis(50),
        )
        .await
        .expect_err("refuses");
        assert!(matches!(error, ShellError::Timeout { .. }), "{error:?}");
    }

    // ── the real transport ─────────────────────────────────────────────

    /// A real local socket, both ends through plana's cross-platform layer,
    /// with the shell's side computed from the shared proof code. This is
    /// the path the services take.
    #[tokio::test]
    async fn binds_over_a_real_local_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("evernight-test.sock");
        let listener = plana::jsonrpc::unix_socket::bind_interprocess_tokio(&path).expect("bind");

        let server = tokio::spawn(async move {
            use interprocess::local_socket::traits::tokio::Listener as _;
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let stream = listener.accept().await.expect("accept");
            let (read, mut write) = tokio::io::split(stream);
            let mut line = String::new();
            let mut reader = BufReader::new(read);
            reader.read_line(&mut line).await.expect("read");
            let request: JsonRpcRequest = serde_json::from_str(line.trim()).expect("request");
            let params = request.params.expect("params");
            let nonce = params["auth_nonce"].as_str().expect("nonce").to_string();
            let presented = params["auth_proof"].as_str().expect("proof");
            assert!(
                proof::client_proof_matches(TOKEN, &nonce, presented),
                "the shell must see a valid client proof"
            );
            let server_nonce = new_nonce();
            let response = JsonRpcResponse::success(
                request.id.clone().unwrap_or_default(),
                serde_json::json!({
                    "name": "evernight",
                    "version": "test",
                    "uuid": UUID,
                    "nonce": nonce,
                    "server_nonce": server_nonce,
                    "proof": proof::server_proof(TOKEN, UUID, &nonce, &server_nonce),
                }),
            );
            let mut framed = serde_json::to_string(&response).expect("serialise");
            framed.push('\n');
            write.write_all(framed.as_bytes()).await.expect("write");
        });

        let env = ShellEnv::from_lookup(lookup(
            Some(UUID),
            Some(&path.to_string_lossy()),
            Some(TOKEN),
        ))
        .expect("env");
        let handle = Shell::bind_with(
            env,
            Arc::new(IpcSocketTransport::new(path.to_string_lossy().to_string())),
        )
        .await
        .expect("binds over the real socket");
        assert_eq!(handle.uuid().to_string(), UUID);
        server.await.expect("server task");
    }
}
