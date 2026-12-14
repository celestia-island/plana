//! The broadcast event hub: named topics, per-connection subscriptions, and
//! fan-out on each subscriber's push lane.
//!
//! A subscription is an **advisory** delivery interest. Publishing never waits:
//! every frame is handed to the subscriber's push lane with a non-blocking
//! send, and a lane that is full (or gone) drops the frame and counts it
//! ([`WireMetricsSnapshot::subscription_dropped`](crate::WireMetricsSnapshot)).
//! Nothing a subscriber must not miss may depend on the hub — the authoritative
//! path for a long task stays `op.status`.
//!
//! The subscriber identity is `(connection_id, principal)`, never the
//! connection alone: two subjects that happen to share a connection never share
//! a subscription, a repeated subscribe refreshes the lane handle without
//! consuming a second slot, and the read loop drops every subscription of a
//! connection when it ends ([`BroadcastHub::unsubscribe_connection`]), so a
//! gone connection leaves no entry behind.
//!
//! The surface is the built-in `event.subscribe` / `event.unsubscribe` pair
//! (default `64` topics per connection, configurable through
//! [`RpcServerConfig::hub_max_topics_per_connection`](crate::RpcServerConfig))
//! plus the server-side [`BroadcastHub::publish`] any handler, worker or
//! supervisor can call with a hub handle cloned from
//! [`RpcServer::hub`](crate::RpcServer::hub).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{json, Value};

use plana::jsonrpc::JsonRpcError;

use crate::auth::Principal;
use crate::connection::OutboundHandle;
use crate::wire::{Counter, WireMetrics};

/// The built-in method that joins a topic: `event.subscribe {topic}`.
///
/// Repeatable and idempotent: subscribing to a topic this connection already
/// holds refreshes the lane handle and answers the same count. The peer must
/// have negotiated the `event-fanout` feature; a server built without the hub
/// answers `-32600` + `data.reason = "feature_required"`.
pub const EVENT_SUBSCRIBE_METHOD: &str = "event.subscribe";

/// The built-in method that leaves a topic: `event.unsubscribe {topic}`.
///
/// Idempotent as well: leaving a topic that was never joined answers
/// `removed: false` instead of failing.
pub const EVENT_UNSUBSCRIBE_METHOD: &str = "event.unsubscribe";

/// Topics one connection (as one principal) may hold when nothing else is
/// configured. Matches the [`crate::RpcServerConfig`] default.
pub const DEFAULT_MAX_TOPICS_PER_CONNECTION: usize = 64;

/// Longest topic name accepted, in bytes. A topic is an event method name, and
/// the name is echoed on every fanned-out frame, so it is bounded like one.
pub const MAX_TOPIC_LEN: usize = 128;

/// Params of `event.subscribe` / `event.unsubscribe`.
#[derive(Clone, Debug, Deserialize)]
pub struct EventTopicParams {
    /// The topic to join or leave.
    pub topic: String,
}

/// Validate one subscribe / unsubscribe params object.
pub(crate) fn parse_topic_params(params: &Value) -> Result<EventTopicParams, JsonRpcError> {
    let parsed: EventTopicParams = serde_json::from_value(params.clone())
        .map_err(|error| JsonRpcError::invalid_params(&format!("event topic params: {error}")))?;
    if parsed.topic.trim().is_empty() {
        return Err(
            JsonRpcError::invalid_params("event topic must not be empty")
                .with_data(json!({ "reason": "topic_empty" })),
        );
    }
    if parsed.topic.len() > MAX_TOPIC_LEN {
        return Err(JsonRpcError::invalid_params("event topic is too long")
            .with_data(json!({ "reason": "topic_too_long", "max_topic_len": MAX_TOPIC_LEN })));
    }
    Ok(parsed)
}

/// Why the hub refused a subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubError {
    /// The connection already holds the budgeted number of topics (as this
    /// principal). Reported as `-32054` + `data.reason = "hub_capacity"`.
    Capacity {
        /// The configured per-connection budget.
        max_topics: usize,
    },
}

impl HubError {
    /// The JSON-RPC error this refusal is answered with.
    pub fn to_jsonrpc_error(&self) -> JsonRpcError {
        match self {
            Self::Capacity { max_topics } => JsonRpcError::new(
                plana::jsonrpc::error_codes::OPS_CAPACITY,
                "event hub subscription budget exhausted",
            )
            .with_data(json!({
                "reason": "hub_capacity",
                "max_topics": max_topics,
            })),
        }
    }
}

impl From<HubError> for JsonRpcError {
    fn from(error: HubError) -> Self {
        error.to_jsonrpc_error()
    }
}

/// The refusal for a hub method the caller cannot use: `-32600` plus
/// `data.reason = "feature_required"` and a `detail` naming which side is
/// missing the capability (`server_disabled` / `client_not_declared`).
pub fn feature_required_error(detail: &'static str) -> JsonRpcError {
    JsonRpcError::invalid_request().with_data(json!({
        "reason": "feature_required",
        "detail": detail,
        "feature": plana::jsonrpc::wire::FEATURE_EVENT_FANOUT,
    }))
}

/// What one publish did. Fan-out is best-effort by design: a frame counted in
/// `dropped` was refused by a full or closed push lane and is gone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishReport {
    /// Subscriptions the topic had; each was offered one frame.
    pub subscribers: usize,
    /// Frames handed to a push lane.
    pub delivered: usize,
    /// Frames a full or closed push lane refused.
    pub dropped: usize,
}

/// One subscription: who holds it and where its frames go.
struct Subscription {
    connection_id: u64,
    principal: Principal,
    outbound: OutboundHandle,
}

#[derive(Default)]
struct HubState {
    /// Topic -> subscriptions. A topic with no subscription is never kept.
    topics: HashMap<String, Vec<Subscription>>,
    /// How many topics each identity holds, so the budget is O(1) to check.
    per_identity: HashMap<(u64, Principal), usize>,
}

struct HubInner {
    state: Mutex<HubState>,
    max_topics_per_connection: usize,
    metrics: WireMetrics,
}

/// Named topics fanned out to the connections that subscribed to them.
///
/// Cheap to clone (one `Arc`): a server keeps one behind its builder, handlers
/// clone the handle from the request context, and a supervisor keeps another to
/// publish from outside a dispatch.
#[derive(Clone)]
pub struct BroadcastHub {
    inner: Arc<HubInner>,
}

impl fmt::Debug for BroadcastHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.lock().unwrap();
        f.debug_struct("BroadcastHub")
            .field("topics", &state.topics.len())
            .field(
                "subscriptions",
                &state.topics.values().map(Vec::len).sum::<usize>(),
            )
            .field(
                "max_topics_per_connection",
                &self.inner.max_topics_per_connection,
            )
            .finish()
    }
}

impl BroadcastHub {
    /// A hub bounding each connection to `max_topics_per_connection` topics.
    pub fn new(max_topics_per_connection: usize) -> Self {
        Self::with_metrics(max_topics_per_connection, WireMetrics::default())
    }

    /// A hub whose fan-out drops are counted in `metrics` — the same handle the
    /// server exposes through [`crate::RpcServer::wire_metrics`], so a
    /// deployment sees them next to the lane counters.
    pub fn with_metrics(max_topics_per_connection: usize, metrics: WireMetrics) -> Self {
        Self {
            inner: Arc::new(HubInner {
                state: Mutex::new(HubState::default()),
                // A budget of zero would refuse every subscription, so it is
                // raised to one here (the builder passes the configured value
                // through unchanged: a configured 0 reads back as 1).
                max_topics_per_connection: max_topics_per_connection.max(1),
                metrics,
            }),
        }
    }

    /// The per-identity topic budget.
    pub fn max_topics_per_connection(&self) -> usize {
        self.inner.max_topics_per_connection
    }

    /// Subscribe `connection_id` (as `principal`) to `topic`.
    ///
    /// Idempotent: a topic this identity already holds is refreshed in place and
    /// consumes no budget. Identity is `(connection_id, principal)`, and a
    /// reconnect gets a fresh connection id, so a reconnecting client starts
    /// with no subscriptions and must subscribe again — nothing is inherited.
    /// The topic is matched byte for byte: no case folding, no whitespace or
    /// unicode normalization; the wire layer only rejects a name that is empty
    /// after trimming or longer than MAX_TOPIC_LEN, and stores what it was given.
    /// Returns how many topics the identity holds afterwards.
    pub fn subscribe(
        &self,
        topic: &str,
        connection_id: u64,
        principal: Principal,
        outbound: OutboundHandle,
    ) -> Result<usize, HubError> {
        let mut state = self.inner.state.lock().unwrap();
        let identity = (connection_id, principal.clone());
        if let Some(bucket) = state.topics.get_mut(topic) {
            if let Some(existing) = bucket
                .iter_mut()
                .find(|sub| sub.connection_id == connection_id && sub.principal == principal)
            {
                existing.outbound = outbound;
                // The identity holds this topic by construction, so the
                // count is at least one even if the bookkeeping drifted.
                return Ok(state.per_identity.get(&identity).copied().unwrap_or(1));
            }
        }
        let used = state.per_identity.get(&identity).copied().unwrap_or(0);
        if used >= self.inner.max_topics_per_connection {
            return Err(HubError::Capacity {
                max_topics: self.inner.max_topics_per_connection,
            });
        }
        state
            .topics
            .entry(topic.to_string())
            .or_default()
            .push(Subscription {
                connection_id,
                principal,
                outbound,
            });
        state.per_identity.insert(identity, used + 1);
        Ok(used + 1)
    }

    /// Leave `topic` as `principal`. True when a subscription was removed; a
    /// repeat (or a topic never joined) removes nothing and answers `false`.
    pub fn unsubscribe(&self, topic: &str, connection_id: u64, principal: &Principal) -> bool {
        let mut state = self.inner.state.lock().unwrap();
        let Some(bucket) = state.topics.get_mut(topic) else {
            return false;
        };
        let before = bucket.len();
        bucket.retain(|sub| !(sub.connection_id == connection_id && &sub.principal == principal));
        let removed = before - bucket.len();
        if removed == 0 {
            return false;
        }
        let empty = bucket.is_empty();
        if empty {
            state.topics.remove(topic);
        }
        let identity = (connection_id, principal.clone());
        match state.per_identity.get_mut(&identity) {
            Some(held) if *held > removed => *held -= removed,
            _ => {
                state.per_identity.remove(&identity);
            }
        }
        true
    }

    /// Drop every subscription of `connection_id`, whichever principal made
    /// it. Called by the read loop when a connection ends, so a closed socket
    /// leaves nothing behind. Returns how many subscriptions went away.
    pub fn unsubscribe_connection(&self, connection_id: u64) -> usize {
        let mut state = self.inner.state.lock().unwrap();
        let mut removed = 0;
        state.topics.retain(|_, bucket| {
            let before = bucket.len();
            bucket.retain(|sub| sub.connection_id != connection_id);
            removed += before - bucket.len();
            !bucket.is_empty()
        });
        state
            .per_identity
            .retain(|(holder, _), _| *holder != connection_id);
        removed
    }

    /// Fan `params` out to every subscriber of `topic` as an event frame whose
    /// method is the topic itself.
    ///
    /// Never waits: each frame is offered to a bounded push lane that drops
    /// (and counts) instead of applying backpressure, so a subscriber that
    /// stopped reading can never stall the publisher. The subscriber set is
    /// snapshotted before any frame is written, so a fan-out never holds the
    /// lock while pushing.
    pub fn publish(&self, topic: &str, params: Value) -> PublishReport {
        let handles: Vec<OutboundHandle> = {
            let state = self.inner.state.lock().unwrap();
            state
                .topics
                .get(topic)
                .map(|bucket| bucket.iter().map(|sub| sub.outbound.clone()).collect())
                .unwrap_or_default()
        };
        let mut report = PublishReport {
            subscribers: handles.len(),
            delivered: 0,
            dropped: 0,
        };
        for handle in handles {
            match handle.push_event(topic, params.clone()) {
                Ok(()) => report.delivered += 1,
                Err(_) => {
                    report.dropped += 1;
                    self.inner.metrics.bump(Counter::SubscriptionDropped);
                }
            }
        }
        report
    }

    /// How many subscriptions `topic` has.
    pub fn subscribers(&self, topic: &str) -> usize {
        self.inner
            .state
            .lock()
            .unwrap()
            .topics
            .get(topic)
            .map_or(0, Vec::len)
    }

    /// How many topics currently have at least one subscriber.
    pub fn topic_count(&self) -> usize {
        self.inner.state.lock().unwrap().topics.len()
    }

    /// How many subscriptions `connection_id` holds, whichever principal made
    /// them.
    pub fn subscription_count(&self, connection_id: u64) -> usize {
        self.inner
            .state
            .lock()
            .unwrap()
            .topics
            .values()
            .flatten()
            .filter(|sub| sub.connection_id == connection_id)
            .count()
    }

    /// How many topics `connection_id` holds as `principal` — the number
    /// [`BroadcastHub::subscribe`] reports afterwards, and the budget
    /// [`BroadcastHub::subscribe`] charges.
    pub fn subscriptions_of(&self, connection_id: u64, principal: &Principal) -> usize {
        self.inner
            .state
            .lock()
            .unwrap()
            .per_identity
            .get(&(connection_id, principal.clone()))
            .copied()
            .unwrap_or(0)
    }

    /// True when no topic has a subscriber.
    pub fn is_empty(&self) -> bool {
        self.topic_count() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_params_reject_empty_and_oversized_names() {
        assert_eq!(
            parse_topic_params(&json!({ "topic": "chat.message" }))
                .expect("a valid topic")
                .topic,
            "chat.message"
        );
        let empty = parse_topic_params(&json!({ "topic": "  " })).unwrap_err();
        assert_eq!(empty.code, plana::jsonrpc::error_codes::INVALID_PARAMS);
        assert_eq!(empty.data.expect("data")["reason"], "topic_empty");
        let long =
            parse_topic_params(&json!({ "topic": "x".repeat(MAX_TOPIC_LEN + 1) })).unwrap_err();
        assert_eq!(long.data.expect("data")["reason"], "topic_too_long");
        let shape = parse_topic_params(&json!({ "topic": 7 })).unwrap_err();
        assert_eq!(shape.code, plana::jsonrpc::error_codes::INVALID_PARAMS);
    }

    #[test]
    fn hub_capacity_refusals_carry_the_documented_code_and_reason() {
        let error = HubError::Capacity { max_topics: 64 }.to_jsonrpc_error();
        assert_eq!(error.code, plana::jsonrpc::error_codes::OPS_CAPACITY);
        assert_eq!(-32054, error.code);
        let data = error.data.expect("data");
        assert_eq!(data["reason"], "hub_capacity");
        assert_eq!(data["max_topics"], 64);
    }

    #[test]
    fn an_empty_hub_answers_an_empty_fan_out() {
        let hub = BroadcastHub::new(4);
        assert!(hub.is_empty());
        assert_eq!(hub.max_topics_per_connection(), 4);
        assert_eq!(hub.subscribers("chat.message"), 0);
        assert_eq!(hub.unsubscribe_connection(1), 0);
        let report = hub.publish("chat.message", json!({}));
        assert_eq!(
            (report.subscribers, report.delivered, report.dropped),
            (0, 0, 0)
        );
    }
}
