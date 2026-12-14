//! Wire-v1 server glue: capability negotiation, legacy-frame metrics, and the
//! pending-operation hook.
//!
//! The frame types themselves live in [`plana::jsonrpc::wire`] and are shared
//! with the clients and the generated TypeScript bindings. This module owns
//! the parts only a server has:
//!
//! - [`Features`] / [`ConnectionCaps`] — the capability set one connection
//!   declares in the handshake ([`NEGOTIATE_METHOD`]). The server never sends
//!   a kind frame a peer did not declare.
//! - [`WireMetrics`] — process-local counters the migration is judged by. An
//!   instance may switch to `strict` only after `legacy_frames` has stayed at
//!   zero for the agreed soak window, so the counter is the evidence, not a
//!   guess.
//! - [`PendingOps`] — the op acceptances this server handed out: the op id,
//!   the method that created it, the connection that owns it, and when it
//!   expires. The follow-up op slice makes `op.status` authoritative on top of
//!   this table; P0b1 only records and resolves it.
//!
//! Versioning stays where the wire put it: the protocol version is
//! [`PROTOCOL_VERSION`] (1) and capabilities are negotiated as feature names,
//! never by bumping a number.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use plana::jsonrpc::deferred::DeferredOpCreated;
use plana::jsonrpc::wire::{
    WireMode, FEATURE_CLIENT_EVENTS, FEATURE_EVENT_FANOUT, FEATURE_KIND, FEATURE_OP,
    FEATURE_REVERSE_CALL, WIRE_VERSION,
};
use plana::jsonrpc::JsonRpcError;
use serde::Deserialize;
use serde_json::{json, Value};

/// The method a peer calls to declare its capabilities on this connection.
///
/// One handshake per connection (idempotent: a second call merges). Params:
/// `{"protocol_version": 1, "features": ["kind", "client-events"]}`; the
/// answer echoes the server feature set, the declared client feature set and
/// the configured [`WireMode`]. Unknown feature names are refused with
/// `-32602` — a typo must not silently read as "feature not supported".
pub const NEGOTIATE_METHOD: &str = "rpc.negotiate";

/// The protocol version this server speaks. Tracks the wire version: a bump is
/// a protocol revision, never a second negotiation number.
pub const PROTOCOL_VERSION: u32 = WIRE_VERSION;
const _: () = assert!(PROTOCOL_VERSION == 1);

/// One declared wire capability.
///
/// The names are the wire spellings ([`FEATURE_KIND`] and friends); the
/// bitmask is only the server-side storage.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Features(u8);

impl Features {
    pub const KIND: Self = Self(1 << 0);
    pub const OP: Self = Self(1 << 1);
    pub const EVENT_FANOUT: Self = Self(1 << 2);
    pub const CLIENT_EVENTS: Self = Self(1 << 3);
    pub const REVERSE_CALL: Self = Self(1 << 4);

    const ALL: Self = Self((1 << 5) - 1);

    /// A feature set with nothing declared.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// The raw bits (already masked to the known features).
    pub const fn bits(self) -> u8 {
        self.0 & Self::ALL.0
    }

    /// Rebuild a set from stored bits; unknown bits are dropped.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::ALL.0)
    }

    /// Union of two sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// True when every feature of `other` is declared.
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
        FEATURE_TABLE
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, feature)| *feature)
    }

    /// The wire names of this set, in the vocabulary order.
    pub fn names(self) -> Vec<&'static str> {
        FEATURE_TABLE
            .iter()
            .filter(|(_, feature)| self.contains(*feature))
            .map(|(name, _)| *name)
            .collect()
    }
}

impl std::fmt::Debug for Features {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

const FEATURE_TABLE: [(&str, Features); 5] = [
    (FEATURE_KIND, Features::KIND),
    (FEATURE_OP, Features::OP),
    (FEATURE_EVENT_FANOUT, Features::EVENT_FANOUT),
    (FEATURE_CLIENT_EVENTS, Features::CLIENT_EVENTS),
    (FEATURE_REVERSE_CALL, Features::REVERSE_CALL),
];

/// The capability set this build implements, advertised in every handshake.
///
/// `event-fanout` (broadcast hub) and `reverse-call` (server-initiated calls)
/// arrive with their own slices; advertising them here would promise frames
/// this build does not emit yet.
pub const SERVER_FEATURES: Features = Features::KIND.union(Features::OP);

/// The capability set one connection negotiated.
///
/// Shared by the read loop (which gates inbound `event` / `op` frames) and the
/// outbound handle (which picks the reply dialect), so both sides read the
/// same declaration. Merging is additive: a second handshake can widen the
/// set but never silently loses one.
#[derive(Clone, Debug, Default)]
pub struct ConnectionCaps(Arc<AtomicU8>);

impl ConnectionCaps {
    /// The declared set.
    pub fn features(&self) -> Features {
        Features::from_bits(self.0.load(Ordering::Relaxed))
    }

    /// True when `feature` was declared.
    pub fn declares(&self, feature: Features) -> bool {
        self.features().contains(feature)
    }

    pub(crate) fn merge(&self, features: Features) {
        self.0.fetch_or(features.bits(), Ordering::Relaxed);
    }
}

/// Process-local counters of the dual-read migration.
///
/// Cloning the handle shares the counters; mount a server behind an `Arc` and
/// keep one clone for `/api/health` or a metrics endpoint.
#[derive(Clone, Debug, Default)]
pub struct WireMetrics(Arc<WireCounters>);

#[derive(Debug, Default)]
struct WireCounters {
    legacy_frames: AtomicU64,
    ambiguous_frames: AtomicU64,
    invalid_frames: AtomicU64,
    client_events: AtomicU64,
    rejected_client_events: AtomicU64,
    op_frames: AtomicU64,
    rejected_op_frames: AtomicU64,
    phase_violations: AtomicU64,
    push_frames: AtomicU64,
    push_dropped: AtomicU64,
    reply_frames: AtomicU64,
    unmatched_replies: AtomicU64,
}

/// One counter slot. Kept as an enum so the call sites name what happened
/// instead of an index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Counter {
    LegacyFrame,
    AmbiguousFrame,
    InvalidFrame,
    ClientEvent,
    RejectedClientEvent,
    OpFrame,
    RejectedOpFrame,
    PhaseViolation,
    PushFrame,
    PushDropped,
    ReplyFrame,
    UnmatchedReply,
}

/// A point-in-time copy of [`WireMetrics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireMetricsSnapshot {
    /// Frames that arrived in the legacy shape (no `kind`).
    pub legacy_frames: u64,
    /// Legacy frames that carried contradictory JSON-RPC members and were
    /// refused instead of being read twice.
    pub ambiguous_frames: u64,
    /// Frames refused as unparseable / invalid.
    pub invalid_frames: u64,
    /// Client `event` frames accepted for delivery.
    pub client_events: u64,
    /// Client events refused (feature not declared, or a legacy notification
    /// without the feature).
    pub rejected_client_events: u64,
    /// Client `op` frames accepted (a known op in a client phase).
    pub op_frames: u64,
    /// Client `op` frames refused (feature not declared, direction, unknown
    /// op). Phase-state violations use `phase_violations` as well.
    pub rejected_op_frames: u64,
    /// Op phase-state violations (an answer that matches no outstanding ask).
    pub phase_violations: u64,
    /// Push frames enqueued (events, op frames, server-initiated calls).
    pub push_frames: u64,
    /// Push frames dropped because the lane was full or the writer was gone.
    pub push_dropped: u64,
    /// Reply frames enqueued.
    pub reply_frames: u64,
    /// Client reply frames that matched no pending server call.
    pub unmatched_replies: u64,
}

impl WireMetrics {
    pub(crate) fn bump(&self, counter: Counter) {
        let slot = match counter {
            Counter::LegacyFrame => &self.0.legacy_frames,
            Counter::AmbiguousFrame => &self.0.ambiguous_frames,
            Counter::InvalidFrame => &self.0.invalid_frames,
            Counter::ClientEvent => &self.0.client_events,
            Counter::RejectedClientEvent => &self.0.rejected_client_events,
            Counter::OpFrame => &self.0.op_frames,
            Counter::RejectedOpFrame => &self.0.rejected_op_frames,
            Counter::PhaseViolation => &self.0.phase_violations,
            Counter::PushFrame => &self.0.push_frames,
            Counter::PushDropped => &self.0.push_dropped,
            Counter::ReplyFrame => &self.0.reply_frames,
            Counter::UnmatchedReply => &self.0.unmatched_replies,
        };
        slot.fetch_add(1, Ordering::Relaxed);
    }

    /// Read every counter once. Counters are gauges of the moment, not a
    /// transactionally consistent snapshot.
    pub fn snapshot(&self) -> WireMetricsSnapshot {
        WireMetricsSnapshot {
            legacy_frames: self.0.legacy_frames.load(Ordering::Relaxed),
            ambiguous_frames: self.0.ambiguous_frames.load(Ordering::Relaxed),
            invalid_frames: self.0.invalid_frames.load(Ordering::Relaxed),
            client_events: self.0.client_events.load(Ordering::Relaxed),
            rejected_client_events: self.0.rejected_client_events.load(Ordering::Relaxed),
            op_frames: self.0.op_frames.load(Ordering::Relaxed),
            rejected_op_frames: self.0.rejected_op_frames.load(Ordering::Relaxed),
            phase_violations: self.0.phase_violations.load(Ordering::Relaxed),
            push_frames: self.0.push_frames.load(Ordering::Relaxed),
            push_dropped: self.0.push_dropped.load(Ordering::Relaxed),
            reply_frames: self.0.reply_frames.load(Ordering::Relaxed),
            unmatched_replies: self.0.unmatched_replies.load(Ordering::Relaxed),
        }
    }
}

/// One operation this server accepted as a long task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedOp {
    /// The client-facing op handle.
    pub op_id: String,
    /// The method whose dispatch answered with the handle.
    pub method: String,
    /// The connection the acceptance reply was sent on (0 for the HTTP
    /// transport, which has no connection state). The follow-up slice uses it
    /// for the default same-owner rule of `op.status` / `op.attach`.
    pub connection_id: u64,
    /// The advertised validity window, in seconds.
    pub expires_in: u64,
    /// Absolute expiry in Unix epoch milliseconds, for clients that should not
    /// have to trust their own clock.
    pub expires_at_ms: i64,
}

impl AcceptedOp {
    /// True once the advertised window has closed.
    pub fn is_expired(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_at_ms
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(i64::MAX)
}

/// The server-side op-acceptance table.
///
/// P0b1 records an acceptance and resolves it for inbound client op frames
/// (input needs a live, same-connection handle). The op registry slice adds
/// authoritative `op.status` / `op.cancel` / `op.attach` on top of this table
/// and the seq/ask bookkeeping the phase rules need; it is deliberately not
/// duplicated here.
#[derive(Clone, Debug, Default)]
pub struct PendingOps(Arc<Mutex<HashMap<String, AcceptedOp>>>);

impl PendingOps {
    /// Record one acceptance. A repeated op id keeps the latest entry (an op id
    /// is minted per acceptance and never reused by this build). Recording
    /// also retires every acceptance whose advertised window has closed, so
    /// the table is bounded by the live window rather than by history.
    pub fn record(&self, accepted: AcceptedOp) {
        let mut table = self.0.lock().unwrap();
        table.retain(|_, entry| !entry.is_expired(now_ms()));
        table.insert(accepted.op_id.clone(), accepted);
    }

    /// Look a live acceptance up. An acceptance whose window closed is not
    /// returned: the op registry no longer holds its work, so its channel
    /// must not keep accepting frames.
    pub fn get(&self, op_id: &str) -> Option<AcceptedOp> {
        let table = self.0.lock().unwrap();
        table
            .get(op_id)
            .filter(|entry| !entry.is_expired(now_ms()))
            .cloned()
    }

    /// True when this server issued `op_id` and it is still live.
    pub fn contains(&self, op_id: &str) -> bool {
        self.get(op_id).is_some()
    }

    /// Retire one acceptance (terminal frame sent, or the op channel is done).
    pub fn remove(&self, op_id: &str) -> Option<AcceptedOp> {
        self.0.lock().unwrap().remove(op_id)
    }

    /// Retire every acceptance whose window has closed. Returns how many.
    pub fn retire_expired(&self) -> usize {
        let mut table = self.0.lock().unwrap();
        let before = table.len();
        table.retain(|_, entry| !entry.is_expired(now_ms()));
        before - table.len()
    }

    /// Number of live acceptances.
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// True when no acceptance is live.
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
}

#[derive(Debug, Deserialize)]
struct NegotiateParams {
    #[serde(default)]
    protocol_version: Option<u32>,
    #[serde(default)]
    features: Vec<String>,
}

/// Validate a `rpc.negotiate` params object and return the declared set.
pub(crate) fn parse_negotiation(params: &Value) -> Result<Features, JsonRpcError> {
    let parsed: NegotiateParams = serde_json::from_value(params.clone())
        .map_err(|error| JsonRpcError::invalid_params(&format!("negotiate params: {error}")))?;
    if let Some(version) = parsed.protocol_version {
        if version != PROTOCOL_VERSION {
            return Err(JsonRpcError::invalid_params(&format!(
                "unsupported protocol_version {version}"
            ))
            .with_data(json!({ "protocol_version": PROTOCOL_VERSION })));
        }
    }
    let mut declared = Features::default();
    for name in parsed.features {
        let Some(feature) = Features::from_name(&name) else {
            return Err(JsonRpcError::invalid_params(&format!(
                "unknown feature {name:?}"
            )));
        };
        declared.insert(feature);
    }
    // A peer that speaks `op` or `reverse-call` frames is sent kind frames
    // by those paths (the terminal op error, the server-initiated call), so it
    // necessarily reads `kind`. Implying it here keeps the server's promise
    // never to send a kind frame to a peer that did not declare it.
    if declared.contains(Features::OP) || declared.contains(Features::REVERSE_CALL) {
        declared.insert(Features::KIND);
    }
    Ok(declared)
}

/// The handshake answer: what the server supports, what the peer declared, and
/// the dialect the server is configured for.
pub(crate) fn negotiation_result(declared: Features, mode: WireMode) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "features": SERVER_FEATURES.names(),
        "client_features": declared.names(),
        "wire_mode": mode,
    })
}

/// Records the op acceptance a handler produced during the current dispatch.
///
/// `RpcRequestCtx::defer` / `begin_deferred` record here, and the dispatch path
/// reads it once the handler resolves: a request that deferred must answer with
/// the op handle, and a request that deferred **and then** stalled must still
/// tell the caller the op it can collect (`-32051`).
#[derive(Clone, Debug, Default)]
pub(crate) struct DeferralCell(Arc<Mutex<Option<DeferredOpCreated>>>);

impl DeferralCell {
    pub(crate) fn record(&self, created: DeferredOpCreated) {
        *self.0.lock().unwrap() = Some(created);
    }

    pub(crate) fn take(&self) -> Option<DeferredOpCreated> {
        self.0.lock().unwrap().take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plana::jsonrpc::WireMode;

    #[test]
    fn feature_names_round_trip() {
        for feature in [
            Features::KIND,
            Features::OP,
            Features::EVENT_FANOUT,
            Features::CLIENT_EVENTS,
            Features::REVERSE_CALL,
        ] {
            let name = feature.names();
            assert_eq!(name.len(), 1);
            assert_eq!(Features::from_name(name[0]), Some(feature));
        }
        assert_eq!(Features::from_name("no-such-feature"), None);
        assert_eq!(Features::from_name("Kind"), None, "names are exact");
    }

    /// Declaring `op` or `reverse-call` implies `kind`: those paths send
    /// kind frames, so a peer that reads them reads `kind`.
    #[test]
    fn op_and_reverse_call_imply_kind() {
        for declared in [vec!["op"], vec!["reverse-call"], vec!["op", "reverse-call"]] {
            let features =
                parse_negotiation(&json!({ "features": declared })).expect("known features");
            assert!(features.contains(Features::KIND), "{declared:?}");
        }
        // A peer that declares neither still reads no kind frames.
        let plain =
            parse_negotiation(&json!({ "features": ["client-events"] })).expect("known features");
        assert!(!plain.contains(Features::KIND));
    }

    #[test]
    fn vocabulary_matches_the_wire_constants() {
        assert_eq!(
            Features::KIND.names(),
            vec![FEATURE_KIND],
            "the server vocabulary must stay the wire vocabulary"
        );
        assert_eq!(
            Features::KIND
                .union(Features::OP)
                .union(Features::EVENT_FANOUT)
                .union(Features::CLIENT_EVENTS)
                .union(Features::REVERSE_CALL)
                .names(),
            vec![
                FEATURE_KIND,
                FEATURE_OP,
                FEATURE_EVENT_FANOUT,
                FEATURE_CLIENT_EVENTS,
                FEATURE_REVERSE_CALL,
            ]
        );
    }

    #[test]
    fn server_features_pin_what_this_build_emits() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(NEGOTIATE_METHOD, "rpc.negotiate");
        assert_eq!(
            SERVER_FEATURES.names(),
            vec![FEATURE_KIND, FEATURE_OP],
            "advertise only frames this build can actually emit"
        );
        assert!(!SERVER_FEATURES.contains(Features::EVENT_FANOUT));
        assert!(!SERVER_FEATURES.contains(Features::REVERSE_CALL));
    }

    #[test]
    fn features_bits_are_masked() {
        assert_eq!(Features::from_bits(0xff), Features::from_bits(0b1_1111));
        assert!(Features::from_bits(0b1_1111).contains(Features::REVERSE_CALL));
        assert_eq!(Features::from_bits(0b1_1111).bits(), 0b1_1111);
        assert_eq!(Features::from_bits(0b10_0000).bits(), 0);
    }

    #[test]
    fn caps_merge_is_additive_and_shared() {
        let caps = ConnectionCaps::default();
        assert!(caps.features().is_empty());
        caps.merge(Features::KIND);
        let shared = caps.clone();
        shared.merge(Features::CLIENT_EVENTS);
        assert!(caps.declares(Features::KIND));
        assert!(caps.declares(Features::CLIENT_EVENTS));
        assert!(!caps.declares(Features::OP));
    }

    #[test]
    fn negotiation_parses_version_and_features() {
        let declared = parse_negotiation(&json!({
            "protocol_version": 1,
            "features": ["kind", "op", "client-events"],
        }))
        .expect("valid handshake");
        assert!(declared.contains(Features::KIND));
        assert!(declared.contains(Features::OP));
        assert!(declared.contains(Features::CLIENT_EVENTS));
        assert!(!declared.contains(Features::EVENT_FANOUT));

        let empty = parse_negotiation(&json!({})).expect("no features is legal");
        assert!(empty.is_empty());
    }

    #[test]
    fn negotiation_refuses_unknown_features_and_versions() {
        let unknown = parse_negotiation(&json!({"features": ["task"]})).unwrap_err();
        assert_eq!(unknown.code, plana::jsonrpc::error_codes::INVALID_PARAMS);
        assert!(unknown.message.contains("unknown feature"));

        let version = parse_negotiation(&json!({"protocol_version": 2})).unwrap_err();
        assert_eq!(version.code, plana::jsonrpc::error_codes::INVALID_PARAMS);
        assert_eq!(version.data.expect("data")["protocol_version"], 1);

        let shape = parse_negotiation(&json!({"features": "kind"})).unwrap_err();
        assert_eq!(shape.code, plana::jsonrpc::error_codes::INVALID_PARAMS);
    }

    #[test]
    fn negotiation_result_names_the_dialect() {
        let value = negotiation_result(Features::KIND, WireMode::Dual);
        assert_eq!(value["protocol_version"], 1);
        assert_eq!(value["wire_mode"], "dual");
        assert_eq!(value["features"], json!([FEATURE_KIND, FEATURE_OP]));
        assert_eq!(value["client_features"], json!([FEATURE_KIND]));
    }

    #[test]
    fn pending_ops_record_and_retire() {
        let ops = PendingOps::default();
        let accepted = AcceptedOp {
            op_id: "01912345-6789-7abc-8def-0123456789ab".into(),
            method: "slow.upstream".into(),
            connection_id: 7,
            expires_in: 1800,
            expires_at_ms: 1_800_000_000_000,
        };
        ops.record(accepted.clone());
        assert_eq!(ops.len(), 1);
        assert!(!ops.is_empty());
        assert!(ops.contains(&accepted.op_id));
        assert_eq!(ops.get(&accepted.op_id), Some(accepted.clone()));
        assert_eq!(ops.remove(&accepted.op_id), Some(accepted));
        assert!(ops.is_empty());
        assert_eq!(ops.get("missing"), None);
    }

    #[test]
    fn metrics_counters_are_shared_and_additive() {
        let metrics = WireMetrics::default();
        let shared = metrics.clone();
        shared.bump(Counter::LegacyFrame);
        shared.bump(Counter::LegacyFrame);
        shared.bump(Counter::PushDropped);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.legacy_frames, 2);
        assert_eq!(snapshot.push_dropped, 1);
        assert_eq!(snapshot.push_frames, 0);
    }

    #[test]
    fn deferral_cell_hands_the_created_op_out_once() {
        let cell = DeferralCell::default();
        let cloned = cell.clone();
        assert!(cloned.take().is_none());
        cell.record(DeferredOpCreated {
            op_id: plana::jsonrpc::deferred::DeferredOpRef::new_random(),
            expires_in: 60,
        });
        assert!(cell.take().is_some());
        assert!(cloned.take().is_none(), "take is destructive");
    }
}
