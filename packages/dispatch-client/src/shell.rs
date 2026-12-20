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
//! injected transport (hermetic tests, alternate deployments). The UUID and
//! the endpoint are trimmed (surrounding whitespace is not part of them); a
//! credential padded with whitespace is refused by name rather than silently
//! changed, because the shell's side reads the same bytes and a one-sided
//! trim would surface as a misleading proof failure on every node.
//!
//! # The handshake is two-way and never sends the token
//!
//! A socket path proves nothing: any process on the host can bind one. So the
//! client does not present the token — it presents a *proof* over a fresh
//! nonce, and the shell answers with a proof over that nonce plus one of its
//! own. A peer that merely squats on the path learns nothing it could replay,
//! and a peer that holds the token's *shape* cannot answer:
//!
//! ```text
//! client → shell   System.Info { auth_nonce: Nc,
//!                                    auth_proof: HMAC(token, "evernight-shell-v1|client|" ‖ Nc) }
//! shell → client   { uuid, name, version, nonce: Nc, server_nonce: Ns,
//!                    proof: HMAC(token, "evernight-shell-v1|server|" ‖ uuid ‖ Nc ‖ Ns) }
//! ```
//!
//! The client then checks, in this order: the response id, the echoed nonce
//! (freshness), the UUID against `EVERNIGHT_UUID` (identity), and the proof
//! (the peer holds the token). The proof functions live in [`proof`] so the
//! shell's server side computes them from this same code, never a
//! hand-copied twin.
//!
//! # What the handshake does not prevent
//!
//! A peer that **relays** the handshake to the real shell and returns the
//! genuine answer passes: the answer is real. The next call a service makes on
//! the bound transport (`Command.Exec`) carries the credential in the
//! envelope's `auth` field, so a relaying squatter sees it one message later.
//! The scheme raises the bar from "bind the path" to "be in the path during
//! the handshake", and it rests on the socket directory being owned by the
//! shell's user (the deployment contract for W0b). Closing the residual fully
//! needs a peer-credential check on the socket or a session key derived from
//! the handshake; both are follow-ups, not claims of this module.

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

/// Nonces are exactly this many lowercase hex characters on the wire.
const NONCE_HEX_LEN: usize = NONCE_BYTES * 2;

/// Longest socket address accepted from the environment. Linux limits a
/// Unix socket path to 108 bytes; a Windows pipe name may be longer, so the
/// cap only stops absurd input — it is not the kernel's limit.
const MAX_SOCK_LEN: usize = 256;

/// Longest `name` / `version` string accepted from the peer.
const MAX_PEER_TEXT_LEN: usize = 128;

/// Longest peer error message kept in a [`ShellError::PeerError`].
const MAX_PEER_MESSAGE_LEN: usize = 128;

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
    /// its own, so the answer is fresh and names the identity it claims. The
    /// UUID is signed in its canonical form (lowercase, hyphenated) and the
    /// nonces are 64 hex characters, so the `|` delimiter cannot be shifted
    /// across a field boundary.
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

/// Whether a wire nonce has the shape this protocol produces.
fn is_nonce(raw: &str) -> bool {
    raw.len() == NONCE_HEX_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A credential whose `Debug` is redacted. It lives in memory only and is
/// never compared: a non-constant-time `==` on a credential is a footgun
/// nobody needs.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// The credential, to attach to a request. Callers must not persist or
    /// log what this returns.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Every way the bind refuses, each naming its cause. The credential is never
/// a field of any variant, and the raw value of a malformed UUID, endpoint or
/// token is never echoed (a variable mix-up must not land in a log line). The
/// endpoint and the expected UUID do appear in connection and identity
/// refusals, because those are the address and the identity being reported.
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
    /// A variable is present but not UTF-8.
    #[error("{variable} is set but is not valid UTF-8")]
    NotUnicode { variable: &'static str },
    /// `EVERNIGHT_UUID` is not a UUID.
    #[error("EVERNIGHT_UUID is not a UUID")]
    MalformedUuid,
    /// `EVERNIGHT_SOCK` is not a usable local socket address.
    #[error("EVERNIGHT_SOCK is not a usable local socket address (control characters, or longer than 256 bytes)")]
    MalformedSock,
    /// `EVERNIGHT_TOKEN` is padded with whitespace. Refused rather than
    /// trimmed: the shell reads the same bytes, and a one-sided trim would
    /// surface as a misleading proof failure on every node.
    #[error("EVERNIGHT_TOKEN is padded with whitespace: the shell reads the same bytes, so the padding must be removed at the source")]
    MalformedToken,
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
    /// The peer answered a JSON-RPC error that is not the auth refusal, for
    /// example a shell whose dispatch surface has no token configured (503).
    /// A pre-handshake shell WITH a token answers the auth refusal instead,
    /// which surfaces as Unauthorized. The code and a bounded message travel
    /// with it so the operator can tell the two apart.
    #[error("the outer evernight at {sock} answered error {code}: {message}")]
    PeerError {
        sock: String,
        code: i64,
        message: String,
    },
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
    /// arbitrary one. A variable that is present but not UTF-8 is named as
    /// such instead of reading as "not set".
    pub fn from_env() -> Result<Self, ShellError> {
        fn read(variable: &'static str) -> Result<Option<String>, ShellError> {
            match std::env::var_os(variable) {
                None => Ok(None),
                Some(raw) => raw
                    .into_string()
                    .map(Some)
                    .map_err(|_| ShellError::NotUnicode { variable }),
            }
        }
        let uuid = parse_uuid(read(ENV_UUID_VAR)?)?;
        let sock = parse_sock(read(ENV_SOCK_VAR)?)?;
        let token = parse_token(read(ENV_TOKEN_VAR)?)?;
        Ok(Self {
            uuid,
            sock,
            token: Secret(token),
        })
    }

    /// The same strict read over three values (hermetic tests, alternate
    /// environments). This is a seam for *reading*, not a licence to source
    /// the UUID from a database or a config file: the contract forbids that,
    /// and a service calls [`Self::from_env`].
    pub fn from_values(
        uuid: Option<String>,
        sock: Option<String>,
        token: Option<String>,
    ) -> Result<Self, ShellError> {
        let uuid = parse_uuid(uuid)?;
        let sock = parse_sock(sock)?;
        let token = parse_token(token)?;
        Ok(Self {
            uuid,
            sock,
            token: Secret(token),
        })
    }
}

fn parse_uuid(raw: Option<String>) -> Result<Uuid, ShellError> {
    let raw = raw
        .filter(|value| !value.trim().is_empty())
        .ok_or(ShellError::MissingUuid)?;
    Uuid::parse_str(raw.trim()).map_err(|_| ShellError::MalformedUuid)
}

fn parse_sock(raw: Option<String>) -> Result<String, ShellError> {
    let raw = raw
        .filter(|value| !value.trim().is_empty())
        .ok_or(ShellError::MissingSock)?;
    let sock = raw.trim().to_string();
    if sock.len() > MAX_SOCK_LEN || sock.chars().any(char::is_control) {
        return Err(ShellError::MalformedSock);
    }
    Ok(sock)
}

fn parse_token(raw: Option<String>) -> Result<String, ShellError> {
    let token = raw
        .filter(|value| !value.trim().is_empty())
        .ok_or(ShellError::MissingToken)?;
    if token.trim().len() != token.len() {
        return Err(ShellError::MalformedToken);
    }
    Ok(token)
}

/// A verified bind to the outer shell. It exists only after the handshake
/// succeeded, so holding one *is* the proof that the shell was reached and
/// checked. The token is carried so later calls on the bound transport can
/// attach it; it is never printed.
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
/// A service that has not bound (the observe phase, or a refused start)
/// reports no status rather than a falsified one.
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

    /// The credential, to attach to a request on the bound transport. Its
    /// `Debug` is redacted; [`Secret::expose`] is the only way to the bytes.
    pub fn token(&self) -> &Secret {
        &self.token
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
        let request_id = Id::new_uuid();
        let request = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(request_id.clone()),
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
        Self::verify(env, request_id, client_nonce, response)
    }

    /// The checking half of the handshake, split out so every refusal is
    /// testable without a transport: response id, nonce echo, identity,
    /// proof.
    fn verify(
        env: ShellEnv,
        request_id: Id,
        client_nonce: String,
        response: JsonRpcResponse,
    ) -> Result<ShellHandle, ShellError> {
        let sock = env.sock.clone();
        if response.id != request_id {
            return Err(ShellError::PeerMalformed {
                sock,
                what: "response id does not echo the request id",
            });
        }
        if let Some(error) = response.error {
            return Err(if error.code == error_codes::AUTH_ERROR {
                ShellError::Unauthorized { sock }
            } else {
                let message: String = error
                    .message
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_PEER_MESSAGE_LEN)
                    .collect();
                ShellError::PeerError {
                    sock,
                    code: error.code,
                    message,
                }
            });
        }
        let Some(Value::Object(fields)) = &response.result else {
            return Err(ShellError::PeerMalformed {
                sock,
                what: "result is not an object",
            });
        };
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

        // Possession: the peer holds the token. The nonce shape is checked
        // first so the delimiter inside the proof cannot be shifted.
        let server_nonce = text("server_nonce").ok_or(ShellError::PeerMalformed {
            sock: sock.clone(),
            what: "no server_nonce",
        })?;
        if !is_nonce(&server_nonce) {
            return Err(ShellError::PeerMalformed {
                sock,
                what: "server_nonce is not 64 hex characters",
            });
        }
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

        // Descriptive text is kept, bounded, only after the peer proved itself.
        let peer_name = text("name");
        let peer_version = text("version");
        if [&peer_name, &peer_version]
            .into_iter()
            .flatten()
            .any(|value| {
                value.chars().count() > MAX_PEER_TEXT_LEN || value.chars().any(char::is_control)
            })
        {
            return Err(ShellError::PeerMalformed {
                sock,
                what: "name or version is oversized or contains control characters",
            });
        }

        Ok(ShellHandle {
            uuid: env.uuid,
            sock: env.sock,
            peer_name,
            peer_version,
            verified_at: SystemTime::now(),
            token: env.token,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;

    const UUID: &str = "6f1c2a3e-9b4d-4c5e-8a7f-0123456789ab";
    const TOKEN: &str = "<your-evernight-token>";

    fn from(
        uuid: Option<&str>,
        sock: Option<&str>,
        token: Option<&str>,
    ) -> Result<ShellEnv, ShellError> {
        ShellEnv::from_values(
            uuid.map(str::to_owned),
            sock.map(str::to_owned),
            token.map(str::to_owned),
        )
    }

    fn env() -> ShellEnv {
        from(
            Some(UUID),
            Some("/run/celestia/evernight-e.sock"),
            Some(TOKEN),
        )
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

    fn silent() -> Arc<dyn Transport> {
        fake(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                unreachable!("the deadline fires first")
            })
        })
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
        let env = from(
            Some("  \n6F1C2A3E-9B4D-4C5E-8A7F-0123456789AB "),
            Some(" /run/x.sock "),
            Some(TOKEN),
        )
        .expect("whitespace around the uuid and endpoint is not part of them");
        assert_eq!(env.uuid.to_string(), UUID);
        assert_eq!(env.sock, "/run/x.sock");
    }

    /// The contract's order: with everything missing, the first thing named is
    /// the UUID; with the UUID present, the endpoint; and so on.
    #[test]
    fn missing_values_are_named_in_contract_order() {
        assert!(matches!(
            from(None, None, None),
            Err(ShellError::MissingUuid)
        ));
        assert!(matches!(
            from(Some(UUID), None, None),
            Err(ShellError::MissingSock)
        ));
        assert!(matches!(
            from(Some(UUID), Some("/run/x.sock"), None),
            Err(ShellError::MissingToken)
        ));
    }

    /// The read order is a real order: an earlier missing variable wins over a
    /// later non-UTF-8 one, exactly as the contract states.
    #[cfg(unix)]
    #[test]
    fn missing_earlier_variable_beats_a_later_non_utf8_one() {
        use std::os::unix::ffi::OsStringExt as _;
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::remove_var(ENV_UUID_VAR);
            std::env::set_var(ENV_SOCK_VAR, std::ffi::OsString::from_vec(vec![0xff]));
            std::env::set_var(ENV_TOKEN_VAR, TOKEN);
        }
        assert!(matches!(ShellEnv::from_env(), Err(ShellError::MissingUuid)));
        unsafe {
            std::env::set_var(ENV_UUID_VAR, UUID);
            std::env::set_var(ENV_SOCK_VAR, "   ");
            std::env::set_var(ENV_TOKEN_VAR, std::ffi::OsString::from_vec(vec![0xff]));
        }
        assert!(matches!(ShellEnv::from_env(), Err(ShellError::MissingSock)));
        unsafe {
            std::env::remove_var(ENV_UUID_VAR);
            std::env::remove_var(ENV_SOCK_VAR);
            std::env::remove_var(ENV_TOKEN_VAR);
        }
    }

    #[cfg(unix)]
    #[test]
    fn every_variable_names_itself_when_not_utf8() {
        use std::os::unix::ffi::OsStringExt as _;
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for variable in [ENV_UUID_VAR, ENV_SOCK_VAR] {
            unsafe {
                std::env::set_var(ENV_UUID_VAR, UUID);
                std::env::set_var(ENV_SOCK_VAR, "/run/x.sock");
                std::env::set_var(ENV_TOKEN_VAR, TOKEN);
                std::env::set_var(variable, std::ffi::OsString::from_vec(vec![0xff]));
            }
            let error = ShellEnv::from_env().expect_err("non-UTF-8 refuses");
            assert!(
                matches!(&error, ShellError::NotUnicode { variable: got } if *got == variable),
                "{variable}: {error:?}"
            );
            unsafe {
                std::env::remove_var(variable);
            }
        }
        unsafe {
            std::env::remove_var(ENV_UUID_VAR);
            std::env::remove_var(ENV_SOCK_VAR);
            std::env::remove_var(ENV_TOKEN_VAR);
        }
    }

    #[test]
    fn blank_values_count_as_missing() {
        assert!(matches!(
            from(Some("   "), Some("/run/x.sock"), Some(TOKEN)),
            Err(ShellError::MissingUuid)
        ));
        assert!(matches!(
            from(Some(UUID), Some("\t"), Some(TOKEN)),
            Err(ShellError::MissingSock)
        ));
        assert!(matches!(
            from(Some(UUID), Some("/run/x.sock"), Some(" ")),
            Err(ShellError::MissingToken)
        ));
    }

    #[test]
    fn a_non_uuid_is_refused_without_echoing_the_value() {
        let err = from(Some("celestia-042"), Some("/run/x.sock"), Some(TOKEN))
            .expect_err("a slug is not a UUID");
        assert!(matches!(err, ShellError::MalformedUuid));
        // A variable mix-up must not land in a log line.
        assert!(!err.to_string().contains("celestia-042"), "{err}");
    }

    #[test]
    fn an_unusable_endpoint_is_refused_without_echoing_it() {
        let err = from(Some(UUID), Some("/run/x\0.sock"), Some(TOKEN)).expect_err("NUL");
        assert!(matches!(err, ShellError::MalformedSock));
        assert!(!err.to_string().contains("x.sock"), "{err}");
        let long = format!("/run/{}.sock", "a".repeat(MAX_SOCK_LEN));
        assert!(matches!(
            from(Some(UUID), Some(&long), Some(TOKEN)),
            Err(ShellError::MalformedSock)
        ));
    }

    /// The credential is used byte-for-byte; padding is a misconfiguration
    /// at the source, refused by name on both ends rather than trimmed on one.
    #[test]
    fn a_padded_token_is_refused_by_name() {
        for padded in [" xyz-secret", "xyz-secret ", "\nxyz-secret\n"] {
            let err = from(Some(UUID), Some("/run/x.sock"), Some(padded)).expect_err("padded");
            assert!(matches!(err, ShellError::MalformedToken), "{err}");
            assert!(!err.to_string().contains("xyz-secret"), "{err}");
        }
        // Interior whitespace is the credential's business.
        from(Some(UUID), Some("/run/x.sock"), Some("in ner")).expect("interior space is kept");
    }

    /// The real entry: the process environment, through var_os.
    #[test]
    fn from_env_reads_the_process_environment() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var(ENV_UUID_VAR, UUID);
            std::env::set_var(ENV_SOCK_VAR, "/run/from-env.sock");
            std::env::set_var(ENV_TOKEN_VAR, TOKEN);
        }
        let env = ShellEnv::from_env().expect("binds from the process environment");
        assert_eq!(env.uuid.to_string(), UUID);
        assert_eq!(env.sock, "/run/from-env.sock");
        assert_eq!(env.token.expose(), TOKEN);

        unsafe {
            std::env::remove_var(ENV_SOCK_VAR);
        }
        assert!(matches!(ShellEnv::from_env(), Err(ShellError::MissingSock)));
        unsafe {
            std::env::remove_var(ENV_UUID_VAR);
            std::env::remove_var(ENV_TOKEN_VAR);
        }
    }

    /// A variable that is present but not UTF-8 is named as such instead of
    /// reading as "not set".
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_value_is_named_not_missing() {
        use std::os::unix::ffi::OsStringExt as _;
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var(ENV_UUID_VAR, UUID);
            std::env::set_var(ENV_SOCK_VAR, "/run/x.sock");
            std::env::set_var(
                ENV_TOKEN_VAR,
                std::ffi::OsString::from_vec(vec![0xff, 0xfe]),
            );
        }
        assert!(matches!(
            ShellEnv::from_env(),
            Err(ShellError::NotUnicode {
                variable: ENV_TOKEN_VAR
            })
        ));
        unsafe {
            std::env::remove_var(ENV_UUID_VAR);
            std::env::remove_var(ENV_SOCK_VAR);
            std::env::remove_var(ENV_TOKEN_VAR);
        }
    }

    // ── proofs ──────────────────────────────────────────────────────────

    /// Fixed vectors. These literals pin the wire format: change the context
    /// string, a role tag or the field order and this goes red — the only
    /// detector the shell's server side has before it exists.
    #[test]
    fn proofs_are_pinned_to_literal_vectors() {
        assert_eq!(
            proof::client_proof(TOKEN, "aa"),
            "659d90cf00151515caaff34c3fca26c6461086ff45ee7a546eb0441dec2f3307"
        );
        assert_eq!(
            proof::server_proof(TOKEN, UUID, "aa", "bb"),
            "417d53371ec11591b13662ade1d350e5ca59a6b1d1d76fe6e981bddb8d80a765"
        );
    }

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
        // The UUID is signed in its canonical spelling.
        assert_ne!(
            proof::server_proof(TOKEN, &UUID.to_uppercase(), "aa", "bb"),
            server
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
        assert!(is_nonce(&a));
        // Full-length wrong shapes: length alone must not pass.
        assert!(!is_nonce(&"A".repeat(64)), "uppercase is not canonical hex");
        assert!(!is_nonce(&"g".repeat(64)), "g is not a hex digit");
        assert!(!is_nonce(&"a".repeat(63)));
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
        assert_eq!(handle.token().expose(), TOKEN, "later calls attach it");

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
    async fn a_response_under_another_id_is_malformed() {
        let reply = shell_reply(TOKEN, UUID);
        assert!(matches!(
            bind_against(immediate(move |request| {
                let mut response = reply(request)?;
                response.id = Id::Null;
                Ok(response)
            }))
            .await,
            Err(ShellError::PeerMalformed { what, .. }) if what.contains("response id")
        ));
    }

    #[tokio::test]
    async fn a_server_nonce_that_is_not_hex_is_malformed() {
        let reply = shell_reply(TOKEN, UUID);
        assert!(matches!(
            bind_against(immediate(move |request| {
                let mut response = reply(request)?;
                response.result.as_mut().expect("result")["server_nonce"] =
                    Value::String("x|y".into());
                Ok(response)
            }))
            .await,
            Err(ShellError::PeerMalformed { what, .. }) if what.contains("server_nonce")
        ));
    }

    #[tokio::test]
    async fn oversized_or_control_descriptive_text_is_refused() {
        // Literal 128: the test does not mirror the constant, so raising it
        // fails here.
        assert_eq!(MAX_PEER_TEXT_LEN, 128);
        for (field, bad) in [
            ("name", "n".repeat(129)),
            ("version", "v".repeat(129)),
            ("name", "ever\u{7}night".to_string()),
        ] {
            let reply = shell_reply(TOKEN, UUID);
            let shown = bad.clone();
            assert!(
                matches!(
                    bind_against(immediate(move |request| {
                        let mut response = reply(request)?;
                        response.result.as_mut().expect("result")[field] = Value::String(bad.clone());
                        Ok(response)
                    }))
                    .await,
                    Err(ShellError::PeerMalformed { what, .. })
                        if what.contains("oversized or contains control")
                ),
                "{field} {shown:?}"
            );
        }
    }

    /// The id check runs before an error answer: an error under another id is
    /// malformed, never mistaken for an auth refusal.
    #[tokio::test]
    async fn an_error_under_another_id_is_malformed() {
        assert!(matches!(
            bind_against(immediate(|_| {
                Ok(JsonRpcResponse::error(
                    Id::Null,
                    plana::jsonrpc::JsonRpcError::new(
                        error_codes::AUTH_ERROR,
                        "dispatch authentication required",
                    ),
                ))
            }))
            .await,
            Err(ShellError::PeerMalformed { what, .. }) if what.contains("response id")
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

    /// An old shell answers the legacy System.Info shape: no nonce echo, no
    /// identity, no proof. Each missing field is named.
    #[tokio::test]
    async fn an_old_shell_without_the_identity_fields_is_malformed() {
        // (what is missing, the fields that are present, whether the nonce is
        // echoed — the freshness check runs first, so only the "no nonce echo"
        // case may leave it out)
        let cases: [(&str, Value, bool); 4] = [
            ("no nonce echo", serde_json::json!({ "uuid": UUID }), false),
            ("no uuid", serde_json::json!({}), true),
            (
                "no server_nonce",
                serde_json::json!({ "uuid": UUID, "proof": "00" }),
                true,
            ),
            (
                "no proof",
                serde_json::json!({ "uuid": UUID, "server_nonce": "c".repeat(64) }),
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

    /// A pre-handshake shell most likely answers -32601: the code travels, so
    /// the operator can tell an old shell from a broken one.
    #[tokio::test]
    async fn another_error_code_is_a_peer_error_that_carries_the_code() {
        let error = bind_against(immediate(|request| {
            Ok(JsonRpcResponse::error(
                request.id.clone().unwrap_or_default(),
                plana::jsonrpc::JsonRpcError::new(
                    error_codes::METHOD_NOT_FOUND,
                    format!("bad\u{1b}[31m\u{7}{}", "x".repeat(1000)),
                ),
            ))
        }))
        .await
        .expect_err("refuses");
        match error {
            ShellError::PeerError { code, message, .. } => {
                assert_eq!(code, error_codes::METHOD_NOT_FOUND);
                assert!(
                    !message.chars().any(char::is_control),
                    "control characters must not reach logs: {message:?}"
                );
                // Exact length: the filtered message fills the cap, so a
                // shorter take (or a filter-after-take order swap) fails.
                assert_eq!(message.chars().count(), 128);
                assert!(message.starts_with("bad[31m"), "{message:?}");
            }
            other => panic!("expected PeerError, got {other:?}"),
        }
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
        let error = Shell::bind_with_deadline(env(), silent(), Duration::from_millis(50))
            .await
            .expect_err("refuses");
        assert!(matches!(error, ShellError::Timeout { .. }), "{error:?}");
    }

    /// The default path a service takes (bind → bind_with) refuses a silent
    /// peer after exactly BIND_TIMEOUT of virtual time — a regression that
    /// inflates or drops the default budget shows up as the clock advancing
    /// past it.
    #[tokio::test(start_paused = true)]
    async fn the_default_deadline_is_bounded() {
        // Literal 10 s, pinned twice: the constant itself, and the virtual
        // clock the default path actually advanced.
        assert_eq!(BIND_TIMEOUT, Duration::from_secs(10));
        let started = tokio::time::Instant::now();
        let error = Shell::bind_with(env(), silent())
            .await
            .expect_err("a silent peer is refused on the default path");
        assert!(matches!(error, ShellError::Timeout { .. }), "{error:?}");
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(10),
            "the default deadline advanced the wrong amount"
        );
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

        let env = from(Some(UUID), Some(&path.to_string_lossy()), Some(TOKEN)).expect("env");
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
