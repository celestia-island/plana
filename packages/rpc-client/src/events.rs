//! The client side of the broadcast event hub: one
//! [`EventSubscription`] per subscribed topic.
//!
//! Three properties the wire contract forces on a consumer:
//!
//! 1. **A subscription belongs to one connection.** The hub keys its
//!    bookkeeping by `(connection id, principal)`, so a reconnect starts with
//!    no subscriptions — nothing is inherited. The local receiver survives the
//!    reconnect, so a caller that wants its topics back calls
//!    [`crate::RpcClient::resubscribe`] once the connection is up again.
//! 2. **Delivery is at most once.** The push lane drops (and counts) a frame
//!    rather than applying backpressure, so an event that never arrives is
//!    lost, not delayed: a consumer that needs completeness resynchronizes
//!    from an authoritative read (`op.status`, a snapshot call) instead of
//!    waiting for a replay that will not come.
//! 3. **A fan-out frame carries no id.** The `method` *is* the topic and
//!    `params` is the publisher's payload; on a legacy connection the same
//!    thing arrives as a plain notification. Both are routed here by topic,
//!    and both also keep flowing through
//!    [`crate::RpcClient::subscribe_notifications`]'s
//!    generic notification lane.

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::{RpcClient, RpcError};

/// One pushed event.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// The topic that was published to (the frame's `method`).
    pub topic: String,
    /// The publisher's payload, verbatim.
    pub params: Option<Value>,
}

/// The `event.subscribe` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct EventSubscribed {
    /// The topic as the server stored it (matched byte for byte).
    pub topic: String,
    /// Always true on success; a refusal is a JSON-RPC error instead.
    pub subscribed: bool,
    /// How many topics this connection holds afterwards.
    pub subscriptions: usize,
}

/// The `event.unsubscribe` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct EventUnsubscribed {
    /// The topic the call named.
    pub topic: String,
    /// True when a subscription was actually removed. A repeat — or a topic
    /// never joined — answers `false`: unsubscribe is cleanup, not an
    /// assertion.
    pub removed: bool,
    /// How many topics this connection holds afterwards.
    pub subscriptions: usize,
}

/// Why a subscription stopped delivering.
#[derive(Debug, thiserror::Error)]
pub enum EventError {
    /// The local buffer overflowed: `n` events were dropped. Delivery is at
    /// most once, so the gap is permanent — resynchronize from an
    /// authoritative read.
    #[error("the local event buffer dropped {0} events")]
    Lagged(u64),
    /// The client is shutting down, or this subscription was replaced.
    #[error("the event subscription is closed")]
    Closed,
}

/// A live subscription: the receiver half of one topic's fan-out.
///
/// Dropping it leaves the server-side subscription in place (the hub only
/// forgets a topic on `event.unsubscribe` or when the connection ends) — call
/// [`Self::unsubscribe`] to leave it.
pub struct EventSubscription {
    client: RpcClient,
    topic: String,
    subscriptions: usize,
    rx: broadcast::Receiver<Event>,
}

impl std::fmt::Debug for EventSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSubscription")
            .field("topic", &self.topic)
            .field("subscriptions", &self.subscriptions)
            .finish_non_exhaustive()
    }
}

impl EventSubscription {
    pub(crate) fn new(
        client: RpcClient,
        topic: String,
        subscriptions: usize,
        rx: broadcast::Receiver<Event>,
    ) -> Self {
        Self {
            client,
            topic,
            subscriptions,
            rx,
        }
    }

    /// The topic this subscription listens on.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// How many topics the connection held when this subscription was made.
    pub fn subscriptions(&self) -> usize {
        self.subscriptions
    }

    /// The next event for this topic.
    ///
    /// Events for other topics are not delivered here even though they share
    /// the connection: the client routes by the frame's `method`.
    pub async fn recv(&mut self) -> Result<Event, EventError> {
        match self.rx.recv().await {
            Ok(event) => Ok(event),
            Err(broadcast::error::RecvError::Lagged(dropped)) => Err(EventError::Lagged(dropped)),
            Err(broadcast::error::RecvError::Closed) => Err(EventError::Closed),
        }
    }

    /// Leave the topic on the server, consuming the subscription.
    ///
    /// Answers how many topics the connection holds afterwards. Dropping the
    /// subscription without this leaves the server-side entry in place until
    /// the connection ends.
    pub async fn unsubscribe(self) -> Result<usize, RpcError> {
        self.client
            .unsubscribe(&self.topic)
            .await
            .map(|answer| answer.subscriptions)
    }
}
