/**
 * The client side of the broadcast event hub: one `EventSubscription` per
 * subscribed topic.
 *
 * Three properties the wire contract forces on a consumer:
 *
 * 1. **A subscription belongs to one connection.** The hub keys its bookkeeping by
 *    (connection, principal), so a reconnect starts with no subscriptions —
 *    nothing is inherited. The local receiver survives the reconnect, so a caller
 *    that wants its topics back calls `resubscribe` once the connection is up
 *    again.
 * 2. **Delivery is at most once.** The push lane drops (and counts) a frame rather
 *    than applying backpressure, so an event that never arrives is lost, not
 *    delayed: a consumer that needs completeness resynchronizes from an
 *    authoritative read instead of waiting for a replay that will not come.
 * 3. **A fan-out frame carries no id.** The `method` *is* the topic and `params` is
 *    the publisher's payload; on a legacy connection the same thing arrives as a
 *    plain notification. Both are routed here by topic, and both also keep flowing
 *    through the client's generic `notification` lane.
 *
 * The live subscriptions are keyed by the client instance in a module-private
 * `WeakMap`, so the client object does not have to carry hub bookkeeping and a
 * discarded client takes its registry with it.
 */

import type { RpcClient } from "./client.js";
import { EVENT_SUBSCRIBE_METHOD, EVENT_UNSUBSCRIBE_METHOD, supports } from "./dialect.js";
import { RpcError } from "./error.js";

/** One pushed event. */
export interface PushedEvent {
  /** The topic that was published to (the frame's `method`). */
  readonly topic: string;
  /** The publisher's payload, verbatim. */
  readonly params: unknown;
}

/** The `event.subscribe` answer. */
export interface EventSubscribed {
  /** The topic as the server stored it (matched byte for byte). */
  readonly topic: string;
  /** Always true on success; a refusal is a JSON-RPC error instead. */
  readonly subscribed: boolean;
  /** How many topics this connection holds afterwards. */
  readonly subscriptions: number;
}

/** The `event.unsubscribe` answer. */
export interface EventUnsubscribed {
  /** The topic the call named. */
  readonly topic: string;
  /** True when a subscription was actually removed. A repeat — or a topic never
   * joined — answers `false`: unsubscribe is cleanup, not an assertion. */
  readonly removed: boolean;
  /** How many topics this connection holds afterwards. */
  readonly subscriptions: number;
}

/** Why a subscription stopped delivering. */
export type EventErrorKind = "lagged" | "closed";

export class EventError extends Error {
  readonly kind: EventErrorKind;
  /** `lagged`: how many events the local buffer dropped. */
  readonly skipped?: number;

  constructor(kind: EventErrorKind, message: string, skipped?: number) {
    super(message);
    this.name = "EventError";
    this.kind = kind;
    this.skipped = skipped;
  }
}

/** Registry of live subscriptions, keyed by the client they belong to. */
const REGISTRY = new WeakMap<RpcClient, Map<string, Set<EventSubscription>>>();

function registryFor(client: RpcClient): Map<string, Set<EventSubscription>> {
  let registry = REGISTRY.get(client);
  if (!registry) {
    registry = new Map();
    REGISTRY.set(client, registry);
  }
  return registry;
}

/** A live subscription: the receiver half of one topic's fan-out.
 *
 * Dropping it leaves the server-side subscription in place (the hub only forgets a
 * topic on `event.unsubscribe` or when the connection ends) — call `unsubscribe`
 * to leave it. */

export class EventSubscription implements AsyncIterable<PushedEvent> {
  readonly topic: string;
  /** How many topics the connection held when this subscription was made. */
  readonly subscriptions: number;
  readonly #client: RpcClient;
  readonly #capacity: number;
  #queue: PushedEvent[] = [];
  #waiter: ((event: PushedEvent | null) => void) | null = null;
  /** Serializes readers: one `next()` in flight at a time. */
  #readChain: Promise<void> = Promise.resolve();
  #dropped = 0;
  #closed = false;

  constructor(client: RpcClient, topic: string, subscriptions: number, capacity = 256) {
    this.#client = client;
    this.topic = topic;
    this.subscriptions = subscriptions;
    this.#capacity = Math.max(1, capacity);
  }

  /** True once the subscription is closed. */
  get closed(): boolean {
    return this.#closed;
  }

  /** The next event for this topic, or a rejection when the local buffer dropped
   * events (`lagged`) or the subscription is closed. */
  async next(): Promise<PushedEvent> {
    // The whole read is serialized, not just the wait: a reader that queued
    // behind another re-checks the buffer when its turn comes, so a batch that
    // landed in the same tick is not skipped and the order does not invert.
    const result = await this.#serializedRead();
    if (result.kind === "lagged") {
      throw new EventError(
        "lagged",
        "the local event buffer dropped " + result.skipped + " events",
        result.skipped,
      );
    }
    if (result.kind === "event") return result.event;
    throw new EventError("closed", "the event subscription is closed");
  }

  /** Iterate the topic's events (see the module note on at-most-once delivery). */
  async *[Symbol.asyncIterator](): AsyncGenerator<PushedEvent> {
    for (;;) {
      try {
        yield await this.next();
      } catch (error) {
        // A lagged buffer is reported once and the iteration continues: the gap is
        // permanent either way, and closing the iteration would hide every later
        // event.
        if (error instanceof EventError && error.kind === "lagged") continue;
        throw error;
      }
    }
  }

  /** Leave the topic on the server, consuming the subscription. Answers how many
   * topics the connection holds afterwards. */
  async unsubscribe(): Promise<EventUnsubscribed> {
    return unsubscribeTopic(this.#client, this.topic);
  }

  /** @internal Record one routed event. */
  push(event: PushedEvent): void {
    if (this.#closed) return;
    const waiter = this.#waiter;
    if (waiter) {
      this.#waiter = null;
      waiter(event);
      return;
    }
    if (this.#queue.length >= this.#capacity) {
      this.#queue.shift();
      this.#dropped += 1;
    }
    this.#queue.push(event);
  }

  /** @internal Stop delivering: resolve a pending read and drop later events. */
  close(): void {
    this.#closed = true;
    const waiter = this.#waiter;
    this.#waiter = null;
    waiter?.(null);
  }

  /** Serialize whole reads, like the op reader: a reader that queued behind
   * another must re-check the buffer when its turn comes. */
  #serializedRead(): Promise<ReadResult> {
    const chained = this.#readChain.then(async () => {
      // The lag report must not eat a surviving event: decide before the shift.
      if (this.#dropped > 0) {
        const skipped = this.#dropped;
        this.#dropped = 0;
        return { kind: "lagged", skipped } as ReadResult;
      }
      const queued = this.#queue.shift();
      if (queued !== undefined) return { kind: "event", event: queued } as ReadResult;
      if (this.#closed) return { kind: "closed" } as ReadResult;
      return this.#awaitEventOnce().then((event) =>
        event === null ? ({ kind: "closed" } as ReadResult) : ({ kind: "event", event } as ReadResult),
      );
    });
    this.#readChain = chained.then(
      () => undefined,
      () => undefined,
    );
    return chained;
  }

  #awaitEventOnce(): Promise<PushedEvent | null> {
    return new Promise((resolve) => {
      const done = (event: PushedEvent | null): void => {
        if (this.#waiter === done) this.#waiter = null;
        resolve(event);
      };
      this.#waiter = done;
    });
  }
}

/**
 * Refuse a subscription locally when this connection cannot carry one.
 *
 * The server gates `event.subscribe` on the peer's declaration and the instance's
 * hub; checking both halves here answers the same distinction the server's
 * `data.detail` would (`client_not_declared` / `server_disabled`) without a round
 * trip, and keeps a legacy connection from sending a frame no peer will read.
 */
/** What one serialized read produced. */
type ReadResult =
  | { kind: "event"; event: PushedEvent }
  | { kind: "lagged"; skipped: number }
  | { kind: "closed" };

function requireFanout(client: RpcClient, method: string): void {
  const negotiated = client.negotiated;
  if (negotiated !== null && supports(negotiated, "event-fanout")) return;
  // No settled handshake is not the same as a refusal: the client may well have
  // declared the feature and the peer may well serve it — the connection simply
  // has not finished negotiating. Saying `client_not_declared` here would be a
  // lie, and `detail` is a machine-readable field.
  if (negotiated === null) {
    throw new RpcError(
      "transport",
      method,
      method + ": the connection has no settled handshake yet; subscribe after `connected`",
    );
  }
  const declared = negotiated.client.has("event-fanout");
  throw new RpcError(
    "unsupported",
    method,
    method +
      ": the event hub needs the kind dialect and the event-fanout feature (" +
      (declared
        ? "the server did not announce event-fanout: the hub is disabled on this instance"
        : "this client did not declare event-fanout: build it with eventFanout: true") +
      ")",
    undefined,
    { reason: "feature_required", feature: "event-fanout", detail: declared ? "server_disabled" : "client_not_declared" },
  );
}

/** Join a broadcast topic (`event.subscribe`). `capacity` bounds the local frame
 * buffer: an overflowing one reports the drop instead of stalling the reader. */
export async function subscribeToTopic(
  client: RpcClient,
  topic: string,
  capacity = 256,
): Promise<EventSubscription> {
  requireFanout(client, EVENT_SUBSCRIBE_METHOD);
  const answer = parseSubscribed(
    await client.call<unknown>(EVENT_SUBSCRIBE_METHOD, { topic }),
  );
  if (!answer) {
    throw new RpcError("unsupported", EVENT_SUBSCRIBE_METHOD, "event.subscribe answered an unreadable result");
  }
  const subscription = new EventSubscription(client, answer.topic, answer.subscriptions, capacity);
  const registry = registryFor(client);
  let sinks = registry.get(answer.topic);
  if (!sinks) {
    sinks = new Set();
    registry.set(answer.topic, sinks);
  }
  sinks.add(subscription);
  return subscription;
}

/** Leave a broadcast topic (`event.unsubscribe`). */
export async function unsubscribeTopic(
  client: RpcClient,
  topic: string,
): Promise<EventUnsubscribed> {
  requireFanout(client, EVENT_UNSUBSCRIBE_METHOD);
  const answer = parseUnsubscribed(
    await client.call<unknown>(EVENT_UNSUBSCRIBE_METHOD, { topic }),
  );
  if (!answer) {
    throw new RpcError("unsupported", EVENT_UNSUBSCRIBE_METHOD, "event.unsubscribe answered an unreadable result");
  }
  // The local receivers go too, so a later event for the topic is no longer
  // buffered for a subscriber that asked to leave.
  const registry = registryFor(client);
  const sinks = registry.get(topic);
  registry.delete(topic);
  for (const sink of sinks ?? []) sink.close();
  return answer;
}

/** Replay one local subscription after a reconnect. */
async function resubscribeOne(client: RpcClient, topic: string): Promise<void> {
  await client.call<unknown>(EVENT_SUBSCRIBE_METHOD, { topic });
}

/**
 * Replay every locally tracked subscription on the current connection.
 *
 * The hub keys subscriptions by (connection, principal), so a reconnect starts with
 * none — nothing is inherited. The client does not replay them by itself (a
 * supervisor may want to restore state or re-authenticate first), and the local
 * receivers survive the reconnect, so an `EventSubscription` keeps working once its
 * topic is replayed. Answers how many topics were re-established; the first failure
 * aborts, leaving the remaining topics tracked for a later retry.
 */
export async function resubscribeTopics(client: RpcClient): Promise<number> {
  requireFanout(client, EVENT_SUBSCRIBE_METHOD);
  const topics = [...registryFor(client).keys()];
  let restored = 0;
  for (const topic of topics) {
    await resubscribeOne(client, topic);
    restored += 1;
  }
  return restored;
}

/** Route one fan-out frame to this client's subscribers of `topic`. */
export function deliverEvent(client: RpcClient, topic: string, params: unknown): void {
  const sinks = registryFor(client).get(topic);
  if (!sinks) return;
  for (const sink of sinks) sink.push({ topic, params });
}

/** Close every local receiver of one client (teardown). */
export function closeAll(client: RpcClient): void {
  const registry = REGISTRY.get(client);
  if (!registry) return;
  for (const sinks of registry.values()) {
    for (const sink of sinks) sink.close();
  }
  registry.clear();
}

function parseSubscribed(value: unknown): EventSubscribed | null {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return null;
  const object = value as Record<string, unknown>;
  if (typeof object.topic !== "string" || object.topic === "") return null;
  if (object.subscribed !== true) return null;
  if (typeof object.subscriptions !== "number") return null;
  return { topic: object.topic, subscribed: true, subscriptions: object.subscriptions };
}

function parseUnsubscribed(value: unknown): EventUnsubscribed | null {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return null;
  const object = value as Record<string, unknown>;
  if (typeof object.topic !== "string" || object.topic === "") return null;
  if (typeof object.removed !== "boolean") return null;
  if (typeof object.subscriptions !== "number") return null;
  return { topic: object.topic, removed: object.removed, subscriptions: object.subscriptions };
}
