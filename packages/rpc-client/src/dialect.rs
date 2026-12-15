//! The client half of wire-v1 capability negotiation.
//!
//! A connection starts undecided. On every (re)connect the client declares the
//! capabilities it can speak in one `rpc.negotiate` call, the server answers
//! with the capabilities this instance implements plus the [`WireMode`] it is
//! configured for, and the pair fixes the dialect the connection speaks from
//! then on:
//!
//! ```text
//! client declared `kind`  ∧  server announced `kind`  ∧  not configured `legacy`
//!     ⇒ Dialect::Kind
//! otherwise ⇒ Dialect::Legacy
//! ```
//!
//! Both halves matter: the server only emits `kind` frames to a peer that
//! declared the feature, and a client must not send a frame shape the server
//! never promised to read. A server that does not implement `rpc.negotiate` at
//! all (a pre-wire release) answers `-32601`, or the handshake times out: the
//! connection then speaks the legacy dialect, and every op-channel / fan-out
//! API answers a typed [`crate::RpcError::Unsupported`] instead of dropping the
//! call on the floor.
//!
//! The feature names are the wire spellings shared with `plana-rpc-server` (
//! [`plana::jsonrpc::wire::FEATURE_KIND`] and friends). Unknown names in a
//! server answer are ignored rather than refused: a server is allowed to
//! announce a capability this client build does not know yet.

use serde::Deserialize;

use plana::jsonrpc::wire::{
    WireMode, FEATURE_CLIENT_EVENTS, FEATURE_EVENT_FANOUT, FEATURE_KIND, FEATURE_OP,
    FEATURE_REVERSE_CALL,
};

/// The method a peer calls to declare its capabilities on a connection.
pub const NEGOTIATE_METHOD: &str = "rpc.negotiate";

/// Authoritative op status: `op.status {op_id}`.
pub const OP_STATUS_METHOD: &str = "op.status";

/// Best-effort cancellation: `op.cancel {op_id}` (the legacy `ops.cancel`
/// alias answers the same shape and remains the fallback on a legacy
/// connection).
pub const OP_CANCEL_METHOD: &str = "op.cancel";

/// Bind a reconnected connection to an op: `op.attach {op_id}` (WebSocket
/// only).
pub const OP_ATTACH_METHOD: &str = "op.attach";

/// Release the attached connection: `op.detach {op_id}` (WebSocket only).
pub const OP_DETACH_METHOD: &str = "op.detach";

/// Join a broadcast topic: `event.subscribe {topic}`.
pub const EVENT_SUBSCRIBE_METHOD: &str = "event.subscribe";

/// Leave a broadcast topic: `event.unsubscribe {topic}`.
pub const EVENT_UNSUBSCRIBE_METHOD: &str = "event.unsubscribe";

/// The protocol version this client speaks. Tracks the wire version: a bump
/// is a protocol revision, never a second negotiation number.
pub const PROTOCOL_VERSION: u32 = 1;

const _: () = assert!(PROTOCOL_VERSION == 1);

/// One wire capability, as this client understands it.
///
/// The bitmask is only the local storage; [`Self::names`] renders the wire
/// spellings. The set a client declares is a claim about what it can *read*
/// and *write*, never a request: the server decides what it will use.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ClientFeatures(u8);

impl ClientFeatures {
    /// `kind`: framed envelopes (`call` / `reply` / `event` / `op`).
    pub const KIND: Self = Self(1 << 0);
    /// `op`: the long-task op channel (`input` / `answer` frames).
    pub const OP: Self = Self(1 << 1);
    /// `event-fanout`: `event.subscribe` / `event.unsubscribe` and pushed
    /// topic frames. Opt-in: declaring it changes what the server pushes.
    pub const EVENT_FANOUT: Self = Self(1 << 2);
    /// `client-events`: the server accepts one-way `event` frames from this
    /// peer. Opt-in.
    pub const CLIENT_EVENTS: Self = Self(1 << 3);
    /// `reverse-call`: the server may call this peer. Opt-in; no server
    /// announces it yet.
    pub const REVERSE_CALL: Self = Self(1 << 4);

    const ALL: u8 = 0b1_1111;

    const TABLE: [(&'static str, Self); 5] = [
        (FEATURE_KIND, Self::KIND),
        (FEATURE_OP, Self::OP),
        (FEATURE_EVENT_FANOUT, Self::EVENT_FANOUT),
        (FEATURE_CLIENT_EVENTS, Self::CLIENT_EVENTS),
        (FEATURE_REVERSE_CALL, Self::REVERSE_CALL),
    ];

    /// A set with nothing declared.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// The capabilities this client declares unless a caller says otherwise:
    /// framed envelopes, the op channel, and client events.
    ///
    /// `client-events` is in the default because this client has always sent
    /// them (the heartbeat and [`crate::RpcClient::send_event`]) and the server
    /// gates a non-heartbeat event on the declaration — dropping it would
    /// silently stop a feature that used to work.
    ///
    /// `event-fanout` is deliberately **not** in the default: a subscription is
    /// an explicit choice, and a client that declares the feature without using
    /// it still changes what the server may push.
    pub const fn default_declared() -> Self {
        Self(Self::KIND.0 | Self::OP.0 | Self::CLIENT_EVENTS.0)
    }

    /// The raw bits (already masked to the known features).
    pub const fn bits(self) -> u8 {
        self.0 & Self::ALL
    }

    /// Rebuild a set from stored bits; unknown bits are dropped.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::ALL)
    }

    /// Union of two sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// True when every feature of `other` is present.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// True when nothing is declared.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Add every feature of `other`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// The feature a wire name denotes, if this build knows it.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::TABLE
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, feature)| *feature)
    }

    /// Build a set from wire names. Unknown names are ignored: a peer may
    /// announce a capability this build predates.
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut features = Self::empty();
        for name in names {
            if let Some(feature) = Self::from_name(name) {
                features.insert(feature);
            }
        }
        features
    }

    /// The wire names of this set, in vocabulary order.
    pub fn names(self) -> Vec<&'static str> {
        Self::TABLE
            .iter()
            .filter(|(_, feature)| self.contains(*feature))
            .map(|(name, _)| *name)
            .collect()
    }

    /// The set to send on the wire: `op` and `reverse-call` frames are only
    /// ever `kind` frames, so declaring either without `kind` would describe a
    /// peer that cannot read its own traffic. The server applies the same
    /// implication, so a caller never has to know.
    pub const fn normalize(self) -> Self {
        if self.0 & (Self::OP.0 | Self::REVERSE_CALL.0) != 0 {
            Self(self.0 | Self::KIND.0)
        } else {
            self
        }
    }
}

impl std::fmt::Debug for ClientFeatures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

/// The frame dialect one connection speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Framed envelopes: every outbound call / event carries `kind`.
    Kind,
    /// The pre-wire shape: a bare JSON-RPC request or notification, and a bare
    /// response. No op channel exists in this dialect.
    Legacy,
}

impl Dialect {
    /// True for [`Dialect::Kind`].
    pub const fn is_kind(self) -> bool {
        matches!(self, Self::Kind)
    }
}

/// The `rpc.negotiate` answer, as the server sends it.
///
/// Deserialized leniently: a field this client does not know is ignored, and a
/// missing one keeps its default, so a server that grows the answer does not
/// break an older client.
#[derive(Debug, Clone, Deserialize)]
pub struct NegotiateAnswer {
    /// The protocol revision the server speaks.
    #[serde(default)]
    pub protocol_version: u32,
    /// The capabilities the server implements on this instance.
    #[serde(default)]
    pub features: Vec<String>,
    /// The capabilities the server recorded for this connection.
    #[serde(default)]
    pub client_features: Vec<String>,
    /// The dialect the *server* is configured for.
    #[serde(default)]
    pub wire_mode: WireMode,
}

impl NegotiateAnswer {
    /// Fold the answer into the connection state.
    ///
    /// The **echo** is the authority on what the connection recorded, not the
    /// client's own request: the server judges every gated path against its own
    /// copy, so a client that believed a feature it sent but the server dropped
    /// would emit frames the peer refuses. A server that omits the echo is
    /// therefore treated as having recorded nothing — which costs a dialect
    /// downgrade, never an unreadable frame.
    pub fn negotiated(&self) -> Negotiated {
        Negotiated {
            server: ClientFeatures::from_names(self.features.iter().map(String::as_str)),
            client: ClientFeatures::from_names(self.client_features.iter().map(String::as_str)),
            wire_mode: self.wire_mode,
            protocol_version: self.protocol_version,
        }
    }
}

/// What one connection settled on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    /// The capabilities the server announced for this instance.
    pub server: ClientFeatures,
    /// The capabilities recorded for this connection (an echo of the
    /// declaration, widened by the server's own implications).
    pub client: ClientFeatures,
    /// The dialect the server is configured for.
    pub wire_mode: WireMode,
    /// The protocol revision the server answered.
    pub protocol_version: u32,
}

impl Negotiated {
    /// The state of a connection that never completed a handshake: everything
    /// the client declared is irrelevant because the server never recorded it,
    /// so only the legacy dialect is safe.
    pub fn legacy(declared: ClientFeatures) -> Self {
        Self {
            server: ClientFeatures::empty(),
            client: declared.normalize(),
            wire_mode: WireMode::Legacy,
            protocol_version: PROTOCOL_VERSION,
        }
    }

    /// The dialect this connection speaks.
    ///
    /// `Kind` requires the server to have announced the feature, the client to
    /// have declared it, and the server not to be configured `legacy` — that
    /// last case never emits `kind` frames however much it parses them.
    pub fn dialect(&self) -> Dialect {
        if self.supports(ClientFeatures::KIND) && self.wire_mode != WireMode::Legacy {
            Dialect::Kind
        } else {
            Dialect::Legacy
        }
    }

    /// True when both ends declared `feature`. A server refuses a capability
    /// the peer never declared, so a local check needs both halves to be
    /// predictive.
    ///
    /// `client-events` is the exception: the server never announces it (it
    /// gates the *inbound* direction on the peer's declaration alone), so that
    /// rule reads [`Self::client`] directly.
    pub fn supports(&self, feature: ClientFeatures) -> bool {
        if feature == ClientFeatures::CLIENT_EVENTS {
            // The server gates the inbound direction on the peer's
            // declaration alone and never announces it back, so requiring the
            // server half here would answer `false` for a capability the peer
            // accepts — and a TS port reading this would refuse client events
            // the Rust client happily sends.
            return self.client.contains(feature);
        }
        self.server.contains(feature) && self.client.contains(feature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_unknown_names_are_ignored() {
        let declared = ClientFeatures::KIND
            .union(ClientFeatures::EVENT_FANOUT)
            .union(ClientFeatures::from_name("future-feature").unwrap_or_default());
        assert_eq!(declared.names(), vec![FEATURE_KIND, FEATURE_EVENT_FANOUT]);
        assert_eq!(ClientFeatures::from_names(declared.names()), declared);
        assert_eq!(
            ClientFeatures::from_names(["kind", "not-a-feature"]),
            ClientFeatures::KIND
        );
        assert_eq!(ClientFeatures::from_name("not-a-feature"), None);
        assert!(ClientFeatures::empty().is_empty());
        assert_eq!(
            ClientFeatures::from_bits(ClientFeatures::EVENT_FANOUT.bits()),
            ClientFeatures::EVENT_FANOUT
        );
        // Unknown bits are masked away instead of round-tripping.
        assert!(ClientFeatures::from_bits(0x80).is_empty());
    }

    #[test]
    fn the_default_declaration_is_kind_op_and_client_events_without_fanout() {
        assert_eq!(
            ClientFeatures::default_declared().names(),
            vec![FEATURE_KIND, FEATURE_OP, FEATURE_CLIENT_EVENTS]
        );
        assert!(!ClientFeatures::default_declared().contains(ClientFeatures::EVENT_FANOUT));
        assert_eq!(
            ClientFeatures::OP.normalize(),
            ClientFeatures::KIND.union(ClientFeatures::OP)
        );
        assert_eq!(
            ClientFeatures::EVENT_FANOUT.normalize(),
            ClientFeatures::EVENT_FANOUT
        );
    }

    #[test]
    fn a_legacy_fallback_never_claims_a_feature() {
        let legacy = Negotiated::legacy(ClientFeatures::default_declared());
        assert_eq!(legacy.dialect(), Dialect::Legacy);
        assert!(!legacy.supports(ClientFeatures::KIND));
        assert!(!legacy.supports(ClientFeatures::EVENT_FANOUT));
    }

    /// The connection one server answered registers: the features it
    /// implements and the ones it recorded for this peer.
    fn answer(server: &[&str], echo: &[&str], wire_mode: WireMode) -> NegotiateAnswer {
        NegotiateAnswer {
            protocol_version: 1,
            features: server.iter().map(|name| (*name).to_string()).collect(),
            client_features: echo.iter().map(|name| (*name).to_string()).collect(),
            wire_mode,
        }
    }

    #[test]
    fn the_dialect_needs_both_halves_and_a_server_that_emits_kind() {
        let both = answer(
            &[FEATURE_KIND, FEATURE_OP],
            &[FEATURE_KIND, FEATURE_OP],
            WireMode::Dual,
        );
        let negotiated = both.negotiated();
        assert_eq!(negotiated.dialect(), Dialect::Kind);
        assert!(negotiated.supports(ClientFeatures::OP));

        // The server recorded nothing for this peer: a legacy connection, even
        // though the instance lists the feature.
        assert_eq!(
            answer(&[FEATURE_KIND, FEATURE_OP], &[], WireMode::Dual)
                .negotiated()
                .dialect(),
            Dialect::Legacy
        );

        // A legacy-configured server answers in the legacy shape, so the
        // client must not believe in kind frames there.
        assert_eq!(
            answer(
                &[FEATURE_KIND, FEATURE_OP],
                &[FEATURE_KIND, FEATURE_OP],
                WireMode::Legacy
            )
            .negotiated()
            .dialect(),
            Dialect::Legacy
        );

        // A server that never heard of `kind` is a legacy server for this
        // client, even if it recorded the declaration verbatim.
        assert_eq!(
            answer(&[], &[FEATURE_KIND, FEATURE_OP], WireMode::Dual)
                .negotiated()
                .dialect(),
            Dialect::Legacy
        );
    }

    #[test]
    fn a_fanout_declaration_needs_the_servers_announcement_too() {
        // The server mounts the hub but did not record the peer's declaration.
        assert!(!answer(
            &[FEATURE_KIND, FEATURE_OP, FEATURE_EVENT_FANOUT],
            &[FEATURE_KIND, FEATURE_OP],
            WireMode::Dual
        )
        .negotiated()
        .supports(ClientFeatures::EVENT_FANOUT));

        // Declared by both ends.
        assert!(answer(
            &[FEATURE_KIND, FEATURE_OP, FEATURE_EVENT_FANOUT],
            &[FEATURE_KIND, FEATURE_OP, FEATURE_EVENT_FANOUT],
            WireMode::Dual
        )
        .negotiated()
        .supports(ClientFeatures::EVENT_FANOUT));

        // The peer declared it, the instance does not mount the hub.
        assert!(!answer(
            &[FEATURE_KIND, FEATURE_OP],
            &[FEATURE_KIND, FEATURE_OP, FEATURE_EVENT_FANOUT],
            WireMode::Dual
        )
        .negotiated()
        .supports(ClientFeatures::EVENT_FANOUT));
    }
}
