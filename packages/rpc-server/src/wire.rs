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
//! - [`PendingOps`] — the authoritative op registry: the op id, the method
//!   that created it, the owner principal and attached connection, the expiry
//!   window, the `seq` / outstanding-`ask` bookkeeping, the input byte budget
//!   and the input queue. `op.status` / `op.cancel` / `op.attach` /
//!   `op.detach` answer from this table; [`crate::DeferredOps`] owns only the
//!   outcome payload.
//!
//! Versioning stays where the wire put it: the protocol version is
//! [`PROTOCOL_VERSION`] (1) and capabilities are negotiated as feature names,
//! never by bumping a number.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use plana::jsonrpc::deferred::{DeferredOpCreated, DeferredOpOutcome, DeferredOpStatus};
use plana::jsonrpc::wire::{Frame, OpPhase};
use plana::jsonrpc::wire::{
    WireMode, FEATURE_CLIENT_EVENTS, FEATURE_EVENT_FANOUT, FEATURE_KIND, FEATURE_OP,
    FEATURE_REVERSE_CALL, WIRE_VERSION,
};
use plana::jsonrpc::JsonRpcError;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::auth::Principal;
use crate::connection::OutboundHandle;
use crate::deferred::OpInput;

/// The method a peer calls to declare its capabilities on this connection.
///
/// One handshake per connection (idempotent: a second call merges). Params:
/// `{"protocol_version": 1, "features": ["kind", "client-events"]}`; the
/// answer echoes the server feature set, the declared client feature set and
/// the configured [`WireMode`]. Unknown feature names are refused with
/// `-32602` — a typo must not silently read as "feature not supported".
/// Authoritative op status: `op.status {op_id}` answers the acceptance state
/// (owner visibility, outstanding asks, next seq) plus the current outcome.
/// Never a bare registry lookup: the op registry is the authority, so an id
/// the server did not issue (or issued to another principal) is `-32052`.
pub const OP_STATUS_METHOD: &str = "op.status";

/// Best-effort cancellation request: `op.cancel {op_id}`. Same answer shape as
/// the legacy [`plana::jsonrpc::deferred::OPS_CANCEL_METHOD`] alias.
pub const OP_CANCEL_METHOD: &str = "op.cancel";

/// Attach a reconnected connection to an op: `op.attach {op_id}`. Requires the
/// same principal that owns the op; a different principal sees `-32052`.
pub const OP_ATTACH_METHOD: &str = "op.attach";

/// Release the attached connection: `op.detach {op_id}`. The op stays
/// collectable through `op.status` and its worker keeps running.
pub const OP_DETACH_METHOD: &str = "op.detach";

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
/// This is the set every instance speaks. `event-fanout` is added by
/// [`server_features`] when the server actually mounts the broadcast hub — the
/// handshake never promises a fan-out this instance cannot serve.
/// `reverse-call` (server-initiated calls) arrives with its own slice.
pub const SERVER_FEATURES: Features = Features::KIND.union(Features::OP);

/// The capability set one configured server advertises.
///
/// `event_fanout` is the builder switch ([`crate::RpcServerBuilder::event_fanout`],
/// off by default): a server without the hub must not announce a feature it
/// would refuse to serve.
pub fn server_features(event_fanout: bool) -> Features {
    if event_fanout {
        SERVER_FEATURES.union(Features::EVENT_FANOUT)
    } else {
        SERVER_FEATURES
    }
}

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

    /// Declare `features` on this connection, additively: a later
    /// handshake widens the set and never silently loses a feature. The
    /// server's read loop calls this on `rpc.negotiate`; a host that built its
    /// handle with [`crate::OutboundHandle::bounded`] calls it from its own
    /// handshake, on the caps it handed over.
    pub fn merge(&self, features: Features) {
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
    subscription_dropped: AtomicU64,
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
    SubscriptionDropped,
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
    /// Op phase-state violations: a phase the sender may not originate, a
    /// replayed client `seq`, an `answer` naming no outstanding `ask`, or a
    /// method that does not match the accepted op.
    pub phase_violations: u64,
    /// Push frames enqueued (events, op frames, server-initiated calls).
    pub push_frames: u64,
    /// Push frames dropped because the lane was full or the writer was gone.
    pub push_dropped: u64,
    /// Fanned-out event frames dropped because a subscriber's push lane was
    /// full or its writer was gone. The event hub's own drop counter:
    /// `push_dropped` counts every push (op frames included), this counts only
    /// the frames a subscription asked for.
    pub subscription_dropped: u64,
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
            Counter::SubscriptionDropped => &self.0.subscription_dropped,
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
            subscription_dropped: self.0.subscription_dropped.load(Ordering::Relaxed),
            reply_frames: self.0.reply_frames.load(Ordering::Relaxed),
            unmatched_replies: self.0.unmatched_replies.load(Ordering::Relaxed),
        }
    }
}

/// Largest op `seq` value an op frame may carry: the JS-safe integer ceiling
/// the wire validator enforces (2^53-1).
const MAX_OP_SEQ: u64 = 9_007_199_254_740_991;

/// Depth of one op's client-input queue. A caller that outruns its worker past
/// this many frames is refused with `-32054` instead of letting the queue grow
/// without a bound.
const OP_INPUT_QUEUE_CAPACITY: usize = 64;

/// Who began an operation: the authenticated subject and the connection that
/// own it.
///
/// The principal survives a reconnect; the connection id does not.
/// [`PendingOps::attach`] moves the owner connection, never the principal, so
/// an operation cannot be taken over by a differently authenticated client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpOwner {
    /// The subject the operation belongs to.
    pub principal: Principal,
    /// The connection that began it (0 for the HTTP transport, which has no
    /// push lane and therefore attaches no owner handle).
    pub connection_id: u64,
}

impl OpOwner {
    /// The owner of one acceptance.
    pub fn new(principal: Principal, connection_id: u64) -> Self {
        Self {
            principal,
            connection_id,
        }
    }

    /// The owner of an operation begun outside a dispatch: anonymous, with no
    /// connection a frame could be pushed to.
    pub fn anonymous() -> Self {
        Self {
            principal: Principal::anonymous(),
            connection_id: 0,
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
    /// The connection currently attached to the op (0 for the HTTP transport).
    /// [`PendingOps::attach`] moves it without changing [`AcceptedOp::principal`].
    pub connection_id: u64,
    /// The authenticated subject that owns the op: `op.status` / `op.cancel` /
    /// `op.attach` / `op.detach` default to the same principal.
    pub principal: Principal,
    /// The advertised validity window, in seconds.
    pub expires_in: u64,
    /// Absolute expiry in Unix epoch milliseconds, for clients that should not
    /// have to trust their own clock.
    pub expires_at_ms: i64,
}

impl AcceptedOp {
    /// Record one acceptance.
    pub fn new(
        op_id: impl Into<String>,
        method: impl Into<String>,
        connection_id: u64,
        principal: Principal,
        expires_in: u64,
        expires_at_ms: i64,
    ) -> Self {
        Self {
            op_id: op_id.into(),
            method: method.into(),
            connection_id,
            principal,
            expires_in,
            expires_at_ms,
        }
    }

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

/// Point-in-time view of one op channel's bookkeeping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpChannelState {
    /// True when a connection is currently bound to the channel.
    pub attached: bool,
    /// The attached connection, if any.
    pub owner_connection_id: Option<u64>,
    /// The seq the next server-originated frame (`progress` / `ask` /
    /// terminal) will carry.
    pub next_seq: u64,
    /// Ask seqs the server issued and the client has not answered yet.
    pub outstanding_asks: Vec<u64>,
    /// Input / answer payload bytes accepted for this op so far.
    pub input_bytes: usize,
    /// True once the terminal `done` / `error` frame has been emitted (or the
    /// channel was ended by a violation). Further client frames are dropped.
    pub terminal: bool,
}

/// One inbound client op frame, as the registry validates it.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientOpFrame<'a> {
    /// The op the frame names.
    pub op_id: &'a str,
    /// The sender's principal.
    pub principal: &'a Principal,
    /// The sender's connection id.
    pub connection_id: u64,
    /// The method the frame claims (must equal the accepted method).
    pub method: &'a str,
    /// `input` or `answer`.
    pub phase: OpPhase,
    /// The client's sequence number for this frame.
    pub seq: u64,
    /// The ask seq an `answer` replies to.
    pub ask_ref: Option<u64>,
    /// The frame payload, when it carried one.
    pub params: Option<Value>,
}

/// One live acceptance plus the state of its op channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpLookup {
    /// The acceptance record.
    pub accepted: AcceptedOp,
    /// The channel bookkeeping.
    pub state: OpChannelState,
}

/// Why the registry refused one op frame or lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpFrameError {
    /// No live op with this id for this principal. A wrong-principal lookup
    /// answers this too, so an id outside the caller's tenant is
    /// indistinguishable from an id that never existed.
    Unknown,
    /// The id existed and its validity window has elapsed.
    Expired,
    /// The principal owns the op, but another connection is attached to it.
    NotAttached,
    /// The channel already emitted its terminal frame; a second terminal frame
    /// is itself a wire violation, so the frame is dropped without an answer.
    Terminal,
    /// A phase / seq / ref violation: the channel must end (`-32056`).
    PhaseViolation {
        /// Stable sub-reason, reported as `error.data.detail`.
        detail: &'static str,
    },
    /// The input budget or the input queue is exhausted (`-32054`).
    Capacity {
        /// Stable sub-reason, reported as `error.data.detail`.
        detail: &'static str,
    },
    /// The channel cannot deliver a server-originated frame (detached, or the
    /// push lane refused it). Not a wire refusal.
    Unavailable {
        /// Stable sub-reason for diagnostics.
        detail: &'static str,
    },
}

impl OpFrameError {
    /// True when the refusal must end the op channel: a protocol violation or
    /// a hard capacity refusal. The caller settles the deferred op with
    /// [`OpFrameError::to_jsonrpc_error`], which both answers the sender and
    /// marks the channel terminal.
    pub fn ends_the_channel(&self) -> bool {
        matches!(self, Self::PhaseViolation { .. } | Self::Capacity { .. })
    }

    /// True when no frame may answer the refusal: the channel already ended,
    /// and a second terminal frame would itself be a wire violation.
    pub fn is_silent(&self) -> bool {
        matches!(self, Self::Terminal)
    }

    /// The JSON-RPC error a refusal is reported as.
    pub fn to_jsonrpc_error(&self) -> JsonRpcError {
        match self {
            Self::Unknown => JsonRpcError::new(
                plana::jsonrpc::error_codes::OPS_UNKNOWN,
                "unknown deferred operation",
            )
            .with_data(json!({ "reason": "unknown_op_id" })),
            Self::Expired => JsonRpcError::new(
                plana::jsonrpc::error_codes::OPS_EXPIRED,
                "deferred operation expired",
            )
            .with_data(json!({ "reason": "op_id_expired" })),
            Self::NotAttached => phase_violation_error("not_attached"),
            Self::Terminal => phase_violation_error("op_terminal"),
            Self::PhaseViolation { detail } => phase_violation_error(detail),
            Self::Capacity { detail } => JsonRpcError::new(
                plana::jsonrpc::error_codes::OPS_CAPACITY,
                "op input capacity exhausted",
            )
            .with_data(json!({ "reason": "op_input_capacity", "detail": detail })),
            Self::Unavailable { detail } => {
                JsonRpcError::internal_error(&format!("op channel unavailable: {detail}"))
            }
        }
    }
}

fn phase_violation_error(detail: &'static str) -> JsonRpcError {
    JsonRpcError::new(
        plana::jsonrpc::error_codes::PHASE_VIOLATION,
        "op phase violation: the frame does not match the op channel state",
    )
    .with_data(json!({ "reason": "phase_violation", "detail": detail }))
}

impl From<OpFrameError> for JsonRpcError {
    fn from(error: OpFrameError) -> Self {
        error.to_jsonrpc_error()
    }
}

/// One op's registry entry: the acceptance plus the state of its channel.
struct OpEntry {
    accepted: AcceptedOp,
    /// Where pushed op frames (progress / ask / terminal) go. `None` after
    /// `op.detach` and before/without an attachment.
    owner: Option<OutboundHandle>,
    /// Next server-originated seq (starts at 1).
    next_seq: u64,
    /// Last client-originated seq accepted; 0 until the first frame.
    last_client_seq: u64,
    /// Ask seqs waiting for an answer.
    outstanding_asks: BTreeSet<u64>,
    input_bytes: usize,
    max_input_bytes: usize,
    inputs: Option<mpsc::Sender<OpInput>>,
    inputs_rx: Option<mpsc::Receiver<OpInput>>,
    terminal: bool,
}

impl OpEntry {
    fn snapshot(&self) -> OpChannelState {
        OpChannelState {
            attached: self.owner.is_some(),
            owner_connection_id: self.owner.as_ref().map(|_| self.accepted.connection_id),
            next_seq: self.next_seq,
            outstanding_asks: self.outstanding_asks.iter().copied().collect(),
            input_bytes: self.input_bytes,
            terminal: self.terminal,
        }
    }
}

/// The server-side op registry: who owns each accepted operation, how far its
/// frame sequences have advanced, which asks are unanswered, and the lane its
/// server-originated frames are pushed on.
///
/// This table is the **authoritative** op state: `op.status`, `op.cancel`,
/// `op.attach` and `op.detach` answer from it (deferring to
/// [`crate::DeferredOps`] only for the outcome payload), and inbound op frames
/// are validated against it before anything is delivered. An entry outlives
/// settlement — a terminal op stays queryable until its window closes, which
/// is what keeps `op.status` authoritative even when the terminal frame was
/// dropped on a saturated push lane.
#[derive(Clone)]
pub struct PendingOps {
    table: Arc<Mutex<HashMap<String, OpEntry>>>,
    /// Hard bound on retained entries, the registry's `max_retained`: the
    /// window alone bounds entries in time, not in count, so a burst of
    /// acceptances needs a count bound too.
    max_entries: usize,
    /// Slots [`PendingOps::reserve`] handed out that [`PendingOps::register`]
    /// has not consumed yet. A reservation is a promise: the registration
    /// that follows it is admitted without a second capacity check, so the
    /// two steps cannot race each other.
    reserved: Arc<AtomicUsize>,
}

/// Bound on retained op entries when no registry config is given. Mirrors
/// the deferred registry's default retention; a configured server takes the
/// bound from its `DeferredOpsConfig::max_retained` instead.
pub const DEFAULT_MAX_OP_ENTRIES: usize = 4096;

impl std::fmt::Debug for PendingOps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOps")
            .field("entries", &self.table.lock().unwrap().len())
            .finish()
    }
}

/// Look one entry up and fail if its window has closed, removing it then.
fn live_entry<'a>(
    table: &'a mut HashMap<String, OpEntry>,
    op_id: &str,
    now_ms: i64,
) -> Result<&'a mut OpEntry, OpFrameError> {
    let expired = match table.get(op_id) {
        None => return Err(OpFrameError::Unknown),
        Some(entry) => now_ms >= entry.accepted.expires_at_ms,
    };
    if expired {
        table.remove(op_id);
        return Err(OpFrameError::Expired);
    }
    table.get_mut(op_id).ok_or(OpFrameError::Unknown)
}

impl Default for PendingOps {
    fn default() -> Self {
        Self::with_max_entries(DEFAULT_MAX_OP_ENTRIES)
    }
}

/// The one capacity gate every insert goes through. The reserved count is
/// the slots already promised to in-flight registrations; those are not
/// free. A promise that would push past the bound is refused outright --
/// no eviction makes room for a promise -- and otherwise expired and
/// terminal entries are swept to make room for this one insert.
fn admit(table: &mut HashMap<String, OpEntry>, max_entries: usize, reserved: usize) -> bool {
    let promised = reserved.saturating_add(1);
    if promised > max_entries {
        return false;
    }
    evict_for_capacity(table, max_entries - promised)
}

/// Make room for one more entry. Terminal entries go first (their only
/// remaining value is an `op.status` answer), oldest expiry first. A live
/// entry is never evicted: an op whose worker is still running must stay
/// collectable. Answers whether room was made.
fn evict_for_capacity(table: &mut HashMap<String, OpEntry>, keep: usize) -> bool {
    if table.len() <= keep {
        return true;
    }
    let mut terminal: Vec<(i64, String)> = table
        .iter()
        .filter(|(_, entry)| entry.terminal)
        .map(|(op_id, entry)| (entry.accepted.expires_at_ms, op_id.clone()))
        .collect();
    terminal.sort();
    for (_, op_id) in terminal {
        table.remove(&op_id);
        if table.len() <= keep {
            return true;
        }
    }
    table.len() <= keep
}

impl PendingOps {
    /// A registry bounded to `max_entries` retained ops.
    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            table: Arc::default(),
            max_entries: max_entries.max(1),
            reserved: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The retained-entry bound.
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Record one acceptance without an owner handle. Kept for callers that
    /// only need the table (instrumentation, tests); the dispatch path uses
    /// [`PendingOps::register`] through [`crate::DeferredOps::begin_with`].
    pub fn record(&self, accepted: AcceptedOp) {
        // Instrumentation helper: judged on its own merits, never at the
        // expense of a reservation a dispatch is about to consume. A full
        // registry silently drops the record.
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        table.retain(|_, entry| now < entry.accepted.expires_at_ms);
        // A slot promised to an in-flight dispatch is not free: the record
        // is dropped rather than taking it and letting the dispatch overshoot
        // the bound when it consumes its reservation.
        if admit(
            &mut table,
            self.max_entries,
            self.reserved.load(Ordering::Relaxed),
        ) {
            insert_entry(
                &mut table,
                accepted,
                None,
                crate::deferred::DEFAULT_MAX_OP_INPUT_BYTES,
            );
        }
    }

    /// Register one acceptance and open its op channel.
    ///
    /// `owner` is the lane pushed frames ride on; `None` opens a channel with
    /// no attached connection (the HTTP transport, or an op begun outside a
    /// dispatch). `max_input_bytes` bounds the client payload bytes the channel
    /// accepts over its lifetime.
    ///
    /// Answers whether the acceptance was recorded: `true` when the entry is in
    /// the table, `false` when the registry is full and the caller must report
    /// the refusal (`-32054` + `data.reason = "op_registry_full"`). A slot
    /// promised by [`PendingOps::reserve`] is always honoured — the promise was
    /// made before the deferred entry existed, and re-checking capacity here is
    /// exactly the race the reservation closes. Without a promise the same
    /// admission gate as every other insert judges the slots that are really
    /// free: expired and terminal entries are swept, a live op is never evicted,
    /// and a full registry answers `false`.
    pub fn register(
        &self,
        accepted: AcceptedOp,
        owner: Option<OutboundHandle>,
        max_input_bytes: usize,
    ) -> bool {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        table.retain(|_, entry| now < entry.accepted.expires_at_ms);
        // A reservation made by `reserve` is honoured unconditionally: the
        // slot was promised before the deferred entry existed, and a second
        // check here is exactly the race the reservation exists to close.
        // Without one (a caller that skipped the reservation, or one that
        // registered straight from a table it owns) only expired or terminal
        // entries make room; a live op is never evicted, so a full registry
        // refuses.
        let reserved = self
            .reserved
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok();
        // A reservation is honoured unconditionally: the slot was promised
        // before the deferred entry existed. Without one, the same gate as
        // every other insert judges the slots that are really free, so a
        // dispatch holding a promise is never squeezed out of the bound.
        if !reserved
            && !admit(
                &mut table,
                self.max_entries,
                self.reserved.load(Ordering::Relaxed),
            )
        {
            return false;
        }
        insert_entry(&mut table, accepted, owner, max_input_bytes);
        true
    }

    /// Whether a registration would be admitted right now: expired and
    /// terminal entries are swept first. A caller that must not insert into
    /// two tables and then roll one back asks this before reserving.
    pub fn reserve(&self) -> bool {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        table.retain(|_, entry| now < entry.accepted.expires_at_ms);
        // Every slot is either taken, or already promised to an in-flight
        // registration, or this one. The promises alone may never exceed the
        // bound: the gate refuses a promise nothing can make room for.
        if !admit(
            &mut table,
            self.max_entries,
            self.reserved.load(Ordering::Relaxed),
        ) {
            return false;
        }
        self.reserved
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                // The bound is re-checked inside the CAS: the `load` above is
                // a snapshot, and two concurrent reservations could otherwise
                // both pass it.
                (n < self.max_entries).then(|| n + 1)
            })
            .is_ok()
    }

    /// Look a live acceptance up. An acceptance whose window closed is
    /// removed and not returned.
    pub fn get(&self, op_id: &str) -> Option<AcceptedOp> {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        let expired = {
            let entry = table.get(op_id)?;
            now >= entry.accepted.expires_at_ms
        };
        if expired {
            table.remove(op_id);
            return None;
        }
        table.get(op_id).map(|entry| entry.accepted.clone())
    }

    /// True when this server issued `op_id` and it is still live.
    pub fn contains(&self, op_id: &str) -> bool {
        self.get(op_id).is_some()
    }

    /// Forget one acceptance outright (a failing handler, or an op whose
    /// channel ended without a retained outcome).
    pub fn remove(&self, op_id: &str) -> Option<AcceptedOp> {
        self.table
            .lock()
            .unwrap()
            .remove(op_id)
            .map(|entry| entry.accepted)
    }

    /// Remove every acceptance whose window has closed. Returns how many.
    pub fn retire_expired(&self) -> usize {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        let before = table.len();
        table.retain(|_, entry| now < entry.accepted.expires_at_ms);
        before - table.len()
    }

    /// Number of live (not yet expired) acceptances, including settled ones
    /// that are still queryable through `op.status`.
    pub fn len(&self) -> usize {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        table.retain(|_, entry| now < entry.accepted.expires_at_ms);
        table.len()
    }

    /// True when no acceptance is live.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Resolve one acceptance and its channel state for `principal`.
    ///
    /// A wrong principal answers [`OpFrameError::Unknown`]: an op id outside
    /// the caller's subject is indistinguishable from one that never existed.
    pub fn lookup(&self, op_id: &str, principal: &Principal) -> Result<OpLookup, OpFrameError> {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        let entry = live_entry(&mut table, op_id, now)?;
        if &entry.accepted.principal != principal {
            return Err(OpFrameError::Unknown);
        }
        Ok(OpLookup {
            accepted: entry.accepted.clone(),
            state: entry.snapshot(),
        })
    }

    /// Validate one client-originated `op` frame against the channel state.
    ///
    /// Enforced here: ownership (principal + attached connection), phase
    /// direction, strictly increasing client `seq`, an `answer`'s `ref`
    /// naming an outstanding ask, the method matching the accepted method, and
    /// the per-op input byte budget. On success the frame is queued for the
    /// worker ([`crate::OpInput`]) and the accounting advances; on failure the
    /// frame is not delivered and the caller decides whether the refusal ends
    /// the channel (`OpFrameError::ends_the_channel`).
    pub fn accept_client_frame(&self, frame: ClientOpFrame<'_>) -> Result<(), OpFrameError> {
        let now = now_ms();
        let op_id = frame.op_id;
        let mut table = self.table.lock().unwrap();
        let entry = live_entry(&mut table, op_id, now)?;
        if &entry.accepted.principal != frame.principal {
            return Err(OpFrameError::Unknown);
        }
        if entry.terminal {
            return Err(OpFrameError::Terminal);
        }
        // Ownership is judged before any content rule: a frame from a
        // connection that is not attached to the op is refused as a stranger
        // and must never be able to end a channel it does not own, whatever
        // method or phase it names.
        if entry.owner.is_none() || entry.accepted.connection_id != frame.connection_id {
            return Err(OpFrameError::NotAttached);
        }
        if entry.accepted.method != frame.method {
            return Err(OpFrameError::PhaseViolation {
                detail: "method_mismatch",
            });
        }
        if !frame.phase.is_client_phase() {
            return Err(OpFrameError::PhaseViolation {
                detail: "server_phase",
            });
        }
        if frame.seq <= entry.last_client_seq {
            return Err(OpFrameError::PhaseViolation {
                detail: "seq_replayed",
            });
        }
        if frame.phase == OpPhase::Answer {
            let Some(ask) = frame.ask_ref else {
                return Err(OpFrameError::PhaseViolation {
                    detail: "ref_missing",
                });
            };
            if !entry.outstanding_asks.contains(&ask) {
                return Err(OpFrameError::PhaseViolation {
                    detail: "no_outstanding_ask",
                });
            }
        }
        let bytes = frame
            .params
            .as_ref()
            .and_then(|value| serde_json::to_vec(value).ok())
            .map_or(0, |encoded| encoded.len());
        if entry.input_bytes.saturating_add(bytes) > entry.max_input_bytes {
            return Err(OpFrameError::Capacity {
                detail: "op_input_bytes",
            });
        }
        let Some(sender) = entry.inputs.as_ref() else {
            return Err(OpFrameError::Terminal);
        };
        let input = OpInput {
            phase: frame.phase,
            seq: frame.seq,
            ask_ref: frame.ask_ref,
            params: frame.params,
        };
        match sender.try_send(input) {
            Ok(()) => {
                entry.input_bytes = entry.input_bytes.saturating_add(bytes);
                entry.last_client_seq = frame.seq;
                if frame.phase == OpPhase::Answer {
                    if let Some(ask) = frame.ask_ref {
                        entry.outstanding_asks.remove(&ask);
                    }
                }
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(OpFrameError::Capacity {
                detail: "op_input_queue",
            }),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                entry.inputs = None;
                Err(OpFrameError::Terminal)
            }
        }
    }

    /// Bind `connection_id` as the op's new owner (same principal only).
    ///
    /// The principal never moves: a reconnect by the same subject may take the
    /// channel over, a different subject sees an unknown op.
    pub fn attach(
        &self,
        op_id: &str,
        principal: &Principal,
        connection_id: u64,
        owner: OutboundHandle,
    ) -> Result<OpLookup, OpFrameError> {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        let entry = live_entry(&mut table, op_id, now)?;
        if &entry.accepted.principal != principal {
            return Err(OpFrameError::Unknown);
        }
        if entry.terminal {
            return Err(OpFrameError::PhaseViolation {
                detail: "op_terminal",
            });
        }
        entry.accepted.connection_id = connection_id;
        entry.owner = Some(owner);
        Ok(OpLookup {
            accepted: entry.accepted.clone(),
            state: entry.snapshot(),
        })
    }

    /// Release the attached connection. The op stays collectable and its
    /// worker keeps running; only pushed frames stop being delivered.
    pub fn detach(&self, op_id: &str, principal: &Principal) -> Result<OpLookup, OpFrameError> {
        let now = now_ms();
        let mut table = self.table.lock().unwrap();
        let entry = live_entry(&mut table, op_id, now)?;
        if &entry.accepted.principal != principal {
            return Err(OpFrameError::Unknown);
        }
        if entry.terminal {
            return Err(OpFrameError::PhaseViolation {
                detail: "op_terminal",
            });
        }
        entry.owner = None;
        Ok(OpLookup {
            accepted: entry.accepted.clone(),
            state: entry.snapshot(),
        })
    }

    /// Take the receiver of this op's client frames, at most once.
    ///
    /// Draining it is how a worker observes `input` / `answer` frames; a
    /// worker that never takes it still leaves the frames buffered (bounded by
    /// [`OP_INPUT_QUEUE_CAPACITY`]) until the channel is refused with `-32054`.
    pub fn take_inputs(&self, op_id: &str) -> Option<mpsc::Receiver<OpInput>> {
        self.table
            .lock()
            .unwrap()
            .get_mut(op_id)
            .and_then(|entry| entry.inputs_rx.take())
    }

    /// Push one server-originated `progress` frame; returns its seq.
    pub fn emit_progress(&self, op_id: &str, params: Option<Value>) -> Result<u64, OpFrameError> {
        self.emit_server_frame(op_id, OpPhase::Progress, params)
    }

    /// Push one `ask` frame and record its seq as outstanding; returns the seq.
    pub fn emit_ask(&self, op_id: &str, params: Option<Value>) -> Result<u64, OpFrameError> {
        self.emit_server_frame(op_id, OpPhase::Ask, params)
    }

    fn emit_server_frame(
        &self,
        op_id: &str,
        phase: OpPhase,
        params: Option<Value>,
    ) -> Result<u64, OpFrameError> {
        let now = now_ms();
        let (seq, method, owner) = {
            let mut table = self.table.lock().unwrap();
            let entry = live_entry(&mut table, op_id, now)?;
            if entry.terminal {
                return Err(OpFrameError::Terminal);
            }
            let Some(owner) = entry.owner.clone() else {
                return Err(OpFrameError::NotAttached);
            };
            let seq = entry.next_seq;
            if seq > MAX_OP_SEQ {
                return Err(OpFrameError::Terminal);
            }
            entry.next_seq = seq + 1;
            if phase == OpPhase::Ask {
                entry.outstanding_asks.insert(seq);
            }
            (seq, entry.accepted.method.clone(), owner)
        };
        let mut frame = Frame::op(op_id, phase, seq, method);
        if let Some(params) = params {
            frame = frame.with_params(params);
        }
        if let Err(error) = frame.validate() {
            tracing::warn!(?error, op_id, "refusing to push an invalid op frame");
            self.forget_ask(op_id, phase, seq);
            return Err(OpFrameError::Unavailable {
                detail: "invalid_frame",
            });
        }
        if !owner.declares(Features::OP) {
            self.forget_ask(op_id, phase, seq);
            if phase == OpPhase::Ask {
                // A peer that did not negotiate `op` never reads the question;
                // answering Ok would leave the worker waiting for an answer
                // nobody can send.
                return Err(OpFrameError::Unavailable {
                    detail: "op_feature_not_declared",
                });
            }
            return Ok(seq);
        }
        if owner.push_op_frame(&frame).is_err() {
            self.forget_ask(op_id, phase, seq);
            return Err(OpFrameError::Unavailable {
                detail: "push_lane_full",
            });
        }
        Ok(seq)
    }

    fn forget_ask(&self, op_id: &str, phase: OpPhase, seq: u64) {
        if phase != OpPhase::Ask {
            return;
        }
        if let Some(entry) = self.table.lock().unwrap().get_mut(op_id) {
            entry.outstanding_asks.remove(&seq);
        }
    }

    /// Mark the channel terminal and push its authoritative `done` / `error`
    /// frame with the real server seq. Returns the emitted seq, or `None` when
    /// the op is unknown or already terminal.
    pub fn terminal(&self, op_id: &str, outcome: &DeferredOpOutcome) -> Option<u64> {
        let (seq, frame, owner) = {
            let mut table = self.table.lock().unwrap();
            // The same liveness gate every other registry entry point uses:
            // an op whose window has closed is retired, and no terminal frame
            // is pushed for it. Pushing one would contradict `op.status`
            // (which answers -32053 for the same id) with a frame about an op
            // the registry no longer holds.
            let entry = live_entry(&mut table, op_id, now_ms()).ok()?;
            if entry.terminal {
                return None;
            }
            entry.terminal = true;
            entry.outstanding_asks.clear();
            // Close the input queue so a worker blocked on `inputs.recv()`
            // wakes immediately instead of waiting for the window to close.
            entry.inputs = None;
            let seq = entry.next_seq;
            if seq > MAX_OP_SEQ {
                return None;
            }
            entry.next_seq = seq + 1;
            let frame =
                match outcome.status {
                    DeferredOpStatus::Failed => {
                        Frame::op(op_id, OpPhase::Error, seq, entry.accepted.method.clone())
                            .with_error(outcome.error.clone().unwrap_or_else(|| {
                                JsonRpcError::internal_error("operation failed")
                            }))
                    }
                    DeferredOpStatus::Pending | DeferredOpStatus::Completed => {
                        Frame::op(op_id, OpPhase::Done, seq, entry.accepted.method.clone())
                            .with_result(outcome.result.clone().unwrap_or(Value::Null))
                    }
                };
            let owner = entry.owner.take();
            (seq, frame, owner)
        };
        if let Err(error) = frame.validate() {
            tracing::warn!(
                ?error,
                op_id,
                "refusing to push an invalid terminal op frame"
            );
            return None;
        }
        if let Some(owner) = owner {
            if owner.declares(Features::OP) && owner.push_op_frame(&frame).is_err() {
                tracing::debug!(op_id, "terminal op frame dropped on a full push lane");
            }
        }
        Some(seq)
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
pub(crate) fn negotiation_result(declared: Features, mode: WireMode, server: Features) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "features": server.names(),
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

/// Open the op channel and insert it; capacity was judged by the caller.
fn insert_entry(
    table: &mut HashMap<String, OpEntry>,
    accepted: AcceptedOp,
    owner: Option<OutboundHandle>,
    max_input_bytes: usize,
) {
    let (inputs, inputs_rx) = mpsc::channel(OP_INPUT_QUEUE_CAPACITY);
    table.insert(
        accepted.op_id.clone(),
        OpEntry {
            accepted,
            owner,
            next_seq: 1,
            last_client_seq: 0,
            outstanding_asks: BTreeSet::new(),
            input_bytes: 0,
            max_input_bytes: max_input_bytes.max(1),
            inputs: Some(inputs),
            inputs_rx: Some(inputs_rx),
            terminal: false,
        },
    );
}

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

    /// The hub is opt-in: a server that mounts no hub must not advertise
    /// `event-fanout`, and an enabled server advertises exactly one more
    /// feature.
    #[test]
    fn event_fanout_is_advertised_only_when_the_hub_is_mounted() {
        assert_eq!(server_features(false), SERVER_FEATURES);
        assert!(!server_features(false).contains(Features::EVENT_FANOUT));
        assert_eq!(
            server_features(true).names(),
            vec![FEATURE_KIND, FEATURE_OP, FEATURE_EVENT_FANOUT],
            "enabling the hub adds the feature and nothing else"
        );
        assert!(!server_features(true).contains(Features::REVERSE_CALL));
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
        let value = negotiation_result(Features::KIND, WireMode::Dual, SERVER_FEATURES);
        assert_eq!(value["protocol_version"], 1);
        assert_eq!(value["wire_mode"], "dual");
        assert_eq!(value["features"], json!([FEATURE_KIND, FEATURE_OP]));
        assert_eq!(value["client_features"], json!([FEATURE_KIND]));
    }

    #[test]
    fn pending_ops_record_and_retire() {
        let ops = PendingOps::default();
        let accepted = AcceptedOp::new(
            "01912345-6789-7abc-8def-0123456789ab",
            "slow.upstream",
            7,
            Principal::new("user-a"),
            1800,
            1_800_000_000_000,
        );
        ops.record(accepted.clone());
        assert_eq!(ops.len(), 1);
        assert!(!ops.is_empty());
        assert!(ops.contains(&accepted.op_id));
        assert_eq!(ops.get(&accepted.op_id), Some(accepted.clone()));
        assert_eq!(
            ops.get(&accepted.op_id).unwrap().principal,
            Principal::new("user-a")
        );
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
        shared.bump(Counter::SubscriptionDropped);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.legacy_frames, 2);
        assert_eq!(snapshot.push_dropped, 1);
        assert_eq!(snapshot.subscription_dropped, 1);
        assert_eq!(snapshot.push_frames, 0);
    }

    fn registry_for(principal: &str) -> PendingOps {
        let ops = PendingOps::default();
        ops.register(
            AcceptedOp::new(
                "01912345-6789-7abc-8def-0123456789ab",
                "slow.upstream",
                1,
                Principal::new(principal),
                1800,
                i64::MAX,
            ),
            Some(OutboundHandle::closed()),
            1024,
        );
        ops
    }

    #[test]
    fn expired_entries_are_filtered_from_counts_and_lookups() {
        let ops = PendingOps::default();
        ops.record(AcceptedOp::new(
            "live",
            "m",
            1,
            Principal::anonymous(),
            1800,
            i64::MAX,
        ));
        ops.record(AcceptedOp::new(
            "stale",
            "m",
            1,
            Principal::anonymous(),
            1800,
            0,
        ));
        assert_eq!(ops.len(), 1, "a closed window is not live");
        assert!(!ops.is_empty());
        assert!(!ops.contains("stale"));
        assert!(ops.lookup("stale", &Principal::anonymous()).is_err());
    }

    #[test]
    fn attach_and_detach_require_the_same_principal() {
        let ops = registry_for("user-a");
        let op = "01912345-6789-7abc-8def-0123456789ab";
        let stranger = Principal::new("user-b");
        assert_eq!(
            ops.attach(op, &stranger, 2, OutboundHandle::closed()),
            Err(OpFrameError::Unknown),
            "another principal must not see the op exists"
        );
        assert_eq!(ops.detach(op, &stranger), Err(OpFrameError::Unknown));

        let owner = Principal::new("user-a");
        let attached = ops.attach(op, &owner, 2, OutboundHandle::closed()).unwrap();
        assert_eq!(attached.accepted.connection_id, 2);
        assert!(attached.state.attached);
        let detached = ops.detach(op, &owner).unwrap();
        assert!(!detached.state.attached);
        assert_eq!(detached.state.owner_connection_id, None);
    }

    fn client_frame<'a>(
        op: &'a str,
        principal: &'a Principal,
        connection_id: u64,
        method: &'a str,
        phase: OpPhase,
        seq: u64,
    ) -> ClientOpFrame<'a> {
        ClientOpFrame {
            op_id: op,
            principal,
            connection_id,
            method,
            phase,
            seq,
            ask_ref: None,
            params: None,
        }
    }

    #[test]
    fn client_frames_need_increasing_seq_and_the_accepted_method() {
        let ops = registry_for("user-a");
        let op = "01912345-6789-7abc-8def-0123456789ab";
        let owner = Principal::new("user-a");
        assert!(ops
            .accept_client_frame(client_frame(
                op,
                &owner,
                1,
                "slow.upstream",
                OpPhase::Input,
                1
            ))
            .is_ok());
        assert_eq!(
            ops.accept_client_frame(client_frame(
                op,
                &owner,
                1,
                "slow.upstream",
                OpPhase::Input,
                1
            )),
            Err(OpFrameError::PhaseViolation {
                detail: "seq_replayed"
            })
        );
        assert_eq!(
            ops.accept_client_frame(ClientOpFrame {
                ask_ref: Some(1),
                ..client_frame(op, &owner, 1, "slow.upstream", OpPhase::Answer, 2)
            }),
            Err(OpFrameError::PhaseViolation {
                detail: "no_outstanding_ask"
            })
        );
        assert_eq!(
            ops.accept_client_frame(client_frame(
                op,
                &owner,
                1,
                "other.method",
                OpPhase::Input,
                2
            )),
            Err(OpFrameError::PhaseViolation {
                detail: "method_mismatch"
            })
        );
        // A connection that is not the attached one may not drive the channel.
        assert_eq!(
            ops.accept_client_frame(client_frame(
                op,
                &owner,
                2,
                "slow.upstream",
                OpPhase::Input,
                2
            )),
            Err(OpFrameError::NotAttached)
        );
    }

    #[test]
    fn the_input_budget_is_enforced_per_op() {
        let ops = PendingOps::default();
        ops.register(
            AcceptedOp::new("op-bytes", "m", 1, Principal::anonymous(), 1800, i64::MAX),
            Some(OutboundHandle::closed()),
            8,
        );
        assert_eq!(
            ops.accept_client_frame(ClientOpFrame {
                params: Some(json!({"payload": "way too large"})),
                ..client_frame(
                    "op-bytes",
                    &Principal::anonymous(),
                    1,
                    "m",
                    OpPhase::Input,
                    1
                )
            }),
            Err(OpFrameError::Capacity {
                detail: "op_input_bytes"
            })
        );
    }

    #[test]
    fn the_terminal_frame_uses_the_real_seq_and_is_emitted_once() {
        let ops = registry_for("user-a");
        let op = "01912345-6789-7abc-8def-0123456789ab";
        let outcome = DeferredOpOutcome {
            op_id: plana::jsonrpc::deferred::DeferredOpRef::from_wire(op),
            status: DeferredOpStatus::Completed,
            method: "slow.upstream".into(),
            expires_in: 1800,
            cancel_requested: false,
            result: Some(json!({"ok": true})),
            error: None,
        };
        assert_eq!(ops.terminal(op, &outcome), Some(1));
        assert_eq!(
            ops.terminal(op, &outcome),
            None,
            "exactly one terminal frame"
        );
        let lookup = ops.lookup(op, &Principal::new("user-a")).unwrap();
        assert!(lookup.state.terminal);
        assert!(!lookup.state.attached);
        assert_eq!(lookup.state.next_seq, 2);
        assert_eq!(
            ops.accept_client_frame(client_frame(
                op,
                &Principal::new("user-a"),
                1,
                "slow.upstream",
                OpPhase::Input,
                1
            )),
            Err(OpFrameError::Terminal)
        );
    }

    /// An op whose window closed is retired before anything is pushed: a
    /// terminal frame for it would contradict the authoritative answer about an
    /// op the registry no longer holds (the same id is `-32053` while the entry
    /// is still there, `-32052` once it has been retired). The positive control
    /// is the test above, where a live op does emit.
    #[test]
    fn an_expired_op_never_gets_a_terminal_frame() {
        let expired = || {
            AcceptedOp::new(
                "op-expired",
                "slow.upstream",
                1,
                Principal::anonymous(),
                1800,
                // A window that already closed.
                0,
            )
        };
        // Read before anything retires it: the authoritative path says expired.
        let observed = PendingOps::default();
        assert!(observed.register(expired(), Some(OutboundHandle::closed()), 1024));
        assert_eq!(
            observed.lookup("op-expired", &Principal::anonymous()),
            Err(OpFrameError::Expired)
        );

        // The terminal path refuses instead of pushing a frame for it.
        let ops = PendingOps::default();
        assert!(ops.register(expired(), Some(OutboundHandle::closed()), 1024));
        let outcome = DeferredOpOutcome {
            op_id: plana::jsonrpc::deferred::DeferredOpRef::from_wire("op-expired"),
            status: DeferredOpStatus::Completed,
            method: "slow.upstream".into(),
            expires_in: 1800,
            cancel_requested: false,
            result: Some(json!({"late": true})),
            error: None,
        };
        assert_eq!(
            ops.terminal("op-expired", &outcome),
            None,
            "no terminal frame for an op the registry has retired"
        );
        assert_eq!(
            ops.lookup("op-expired", &Principal::anonymous()),
            Err(OpFrameError::Unknown),
            "the terminal path retired it: the id is gone, not live"
        );
        assert!(!ops.contains("op-expired"));
        assert_eq!(ops.terminal("op-expired", &outcome), None);
    }

    /// `register` answers whether the acceptance was recorded: a full registry
    /// refuses (the caller reports `-32054` + `op_registry_full`) while a slot
    /// promised by `reserve` beforehand is honoured even at the bound.
    #[test]
    fn register_reports_whether_the_acceptance_was_recorded() {
        let accepted =
            |op_id: &str| AcceptedOp::new(op_id, "m", 1, Principal::anonymous(), 1800, i64::MAX);
        let ops = PendingOps::with_max_entries(1);
        assert!(ops.register(accepted("first"), Some(OutboundHandle::closed()), 1024));
        assert!(
            !ops.register(accepted("second"), None, 1024),
            "a full registry refuses instead of evicting a live op"
        );
        assert_eq!(ops.len(), 1);

        let promised = PendingOps::with_max_entries(1);
        assert!(promised.reserve(), "the slot is free at reservation time");
        assert!(
            promised.register(accepted("promised"), None, 1024),
            "a reservation is a promise: the registration is admitted"
        );
        assert_eq!(promised.len(), 1);
        assert!(!promised.register(accepted("overflow"), None, 1024));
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
