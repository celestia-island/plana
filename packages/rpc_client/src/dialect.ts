/**
 * The client half of wire-v1 capability negotiation.
 *
 * A connection starts undecided. On every (re)connect the client declares what it
 * can speak in one `rpc.negotiate` call, the server answers with what this
 * instance implements plus its wire mode, and the pair fixes the dialect:
 *
 *     client declared kind ∧ server announced kind ∧ wire mode ≠ legacy ⇒ "kind"
 *
 * Both halves matter: the server only emits `kind` frames to a peer that declared
 * the feature, and a client must not send a shape the server never promised to
 * read. A server without `rpc.negotiate` (a pre-wire release) answers `-32601` or
 * times out: the connection speaks legacy, and every op-channel / fan-out API
 * answers a typed error instead of dropping the call on the floor.
 *
 * Unknown feature names in an answer are ignored: a server may announce a
 * capability this build predates.
 */

/** The method a peer calls to declare its capabilities on a connection. */
export const NEGOTIATE_METHOD = "rpc.negotiate";

/** Authoritative op status: `op.status {op_id}`. */
export const OP_STATUS_METHOD = "op.status";

/** Best-effort cancellation: `op.cancel {op_id}` (`ops.cancel` on a legacy
 * connection answers the same shape). */
export const OP_CANCEL_METHOD = "op.cancel";

/** Bind a reconnected connection to an op: `op.attach {op_id}` (WebSocket only). */
export const OP_ATTACH_METHOD = "op.attach";

/** Release the attached connection: `op.detach {op_id}` (WebSocket only). */
export const OP_DETACH_METHOD = "op.detach";

/** Join a broadcast topic: `event.subscribe {topic}`. */
export const EVENT_SUBSCRIBE_METHOD = "event.subscribe";

/** Leave a broadcast topic: `event.unsubscribe {topic}`. */
export const EVENT_UNSUBSCRIBE_METHOD = "event.unsubscribe";

/** Legacy collection aliases: a pre-wire server has no op channel, so a session
 * falls back to `ops.result` / `ops.cancel` for its outcome. */
export const OPS_RESULT_METHOD = "ops.result";
export const OPS_CANCEL_METHOD = "ops.cancel";

/** The protocol version this client speaks. Tracks the wire version: a bump is a
 * protocol revision, never a second negotiation number. */
export const PROTOCOL_VERSION = 1;

const _protocolVersionIsOne: 1 = PROTOCOL_VERSION;

/** The dialect the *server* is configured for. */
export type WireMode = "legacy" | "dual" | "strict";

/** The frame dialect one connection speaks. */
export type Dialect = "kind" | "legacy";

/**
 * One wire capability, as this client understands it.
 *
 * The set a client declares is a claim about what it can *read* and *write*,
 * never a request: the server decides what it will use.
 */
export type ClientFeature = "kind" | "op" | "event-fanout" | "client-events" | "reverse-call";

/** Every feature the handshake can carry, in the order `names` renders them. */
/** Every wire mode the handshake can report. */
export const ALL_WIRE_MODES = ["legacy", "dual", "strict"] as const;

export const ALL_FEATURES: readonly ClientFeature[] = [
  "kind",
  "op",
  "event-fanout",
  "client-events",
  "reverse-call",
];

/** A set of declared capabilities, stored as a plain set so callers can inspect
 * it without a bespoke wrapper. */
export type ClientFeatures = ReadonlySet<ClientFeature>;

export const ClientFeatures = {
  /** A set with nothing declared. */
  empty(): ClientFeatures {
    return new Set<ClientFeature>();
  },

  of(...features: ClientFeature[]): ClientFeatures {
    return new Set(features);
  },

  /**
   * The capabilities this client declares unless a caller says otherwise:
   * framed envelopes, the op channel, and client events.
   *
   * `client-events` is in the default because this client has always sent
   * notifications (the heartbeat above all) and the server gates a non-heartbeat
   * event on the declaration — dropping it would silently stop a feature that
   * used to work.
   *
   * `event-fanout` is deliberately **not** in the default: a subscription is an
   * explicit choice, and a client that declares the feature without using it
   * still changes what the server may push.
   */
  defaultDeclared(): ClientFeatures {
    return new Set<ClientFeature>(["kind", "op", "client-events"]);
  },

  /** Build a set from wire names; unknown names are ignored (a peer may
   * announce a capability this build predates). */
  fromNames(names: Iterable<unknown>): ClientFeatures {
    const features = new Set<ClientFeature>();
    for (const name of names) {
      if (typeof name !== "string") continue;
      if ((ALL_FEATURES as readonly string[]).includes(name)) {
        features.add(name as ClientFeature);
      }
    }
    return features;
  },

  /** The wire names of a set, in vocabulary order. */
  names(features: ClientFeatures): ClientFeature[] {
    return ALL_FEATURES.filter((feature) => features.has(feature));
  },

  has(features: ClientFeatures, feature: ClientFeature): boolean {
    return features.has(feature);
  },

  /** Union of two sets. */
  union(left: ClientFeatures, right: ClientFeatures): ClientFeatures {
    const merged = new Set<ClientFeature>(left);
    for (const feature of right) merged.add(feature);
    return merged;
  },

  /**
   * The set to send on the wire: `op` and `reverse-call` frames are only ever
   * `kind` frames, so declaring either without `kind` would describe a peer that
   * cannot read its own traffic. The server applies the same implication, so a
   * caller never has to know.
   */
  normalize(features: ClientFeatures): ClientFeatures {
    if (features.has("op") || features.has("reverse-call")) {
      return ClientFeatures.union(features, ClientFeatures.of("kind"));
    }
    return features;
  },
};

/** What one connection settled on. */
export interface Negotiated {
  /** The capabilities the server announced for this instance. */
  readonly server: ClientFeatures;
  /** The capabilities recorded for this connection (an echo of the declaration,
   * widened by the server's own implications). */
  readonly client: ClientFeatures;
  /** The dialect the server is configured for. */
  readonly wireMode: WireMode;
  /** The protocol revision the server answered. */
  readonly protocolVersion: number;
  /** The dialect this connection speaks (see `dialectOf`). */
  readonly dialect: Dialect;
}

/** The `rpc.negotiate` answer, as the server sends it. */
export interface NegotiateAnswer {
  readonly protocol_version: number;
  readonly features: readonly unknown[];
  readonly client_features: readonly unknown[];
  readonly wire_mode: WireMode;
}

const WIRE_MODES: ReadonlySet<string> = new Set(["legacy", "dual", "strict"]);

/**
 * The dialect a settled connection speaks.
 *
 * `kind` requires the server to have announced the feature, the client to have
 * declared it, and the server not to be configured `legacy` — that last case
 * never emits `kind` frames however much it parses them.
 */
function dialectOf(server: ClientFeatures, client: ClientFeatures, wireMode: WireMode): Dialect {
  return server.has("kind") && client.has("kind") && wireMode !== "legacy" ? "kind" : "legacy";
}

/** The state of a connection that never completed a handshake: everything the
 * client declared is irrelevant because the server never recorded it, so only
 * the legacy dialect is safe. */
export function legacyNegotiated(declared: ClientFeatures): Negotiated {
  const client = ClientFeatures.normalize(declared);
  return {
    server: ClientFeatures.empty(),
    client,
    wireMode: "legacy",
    protocolVersion: PROTOCOL_VERSION,
    dialect: "legacy",
  };
}

/**
 * Read a `rpc.negotiate` result into the connection state.
 *
 * `null` means the answer is unusable (not an object, or another protocol
 * revision) and the connection must stay on the legacy dialect — a handshake
 * that cannot be read never fails the connection itself.
 *
 * The **echo** is the authority on what the connection recorded, not the
 * client's own request: the server judges every gated path against its own copy,
 * so a client that believed a feature it sent but the server dropped would emit
 * frames the peer refuses. A server that omits the echo is therefore treated as
 * having recorded nothing — which costs a dialect downgrade, never an unreadable
 * frame.
 */
export function readNegotiateAnswer(value: unknown): Negotiated | null {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return null;
  const answer = value as Record<string, unknown>;
  if (answer.protocol_version !== PROTOCOL_VERSION) return null;
  const wireMode = typeof answer.wire_mode === "string" && WIRE_MODES.has(answer.wire_mode)
    ? (answer.wire_mode as WireMode)
    : "legacy";
  const server = ClientFeatures.fromNames(Array.isArray(answer.features) ? answer.features : []);
  const client = ClientFeatures.fromNames(
    Array.isArray(answer.client_features) ? answer.client_features : [],
  );
  return {
    server,
    client,
    wireMode,
    protocolVersion: PROTOCOL_VERSION,
    dialect: dialectOf(server, client, wireMode),
  };
}

/**
 * True when both ends declared `feature`. A server refuses a capability the peer
 * never declared, so a local check needs both halves to be predictive.
 *
 * `client-events` is the exception: the server never announces it (it gates the
 * *inbound* direction on the peer's declaration alone), so that rule reads the
 * client half directly.
 */
export function supports(negotiated: Negotiated, feature: ClientFeature): boolean {
  if (feature === "client-events") return negotiated.client.has(feature);
  return negotiated.server.has(feature) && negotiated.client.has(feature);
}

/** A wire-v1 `call` frame. */
export function callFrame(id: string, method: string, params?: unknown): Record<string, unknown> {
  const frame: Record<string, unknown> = { jsonrpc: "2.0", kind: "call", id, method };
  if (params !== undefined) frame.params = params;
  return frame;
}

/** A wire-v1 `event` frame (the spelling of a one-way notification). */
export function eventFrame(method: string, params?: unknown): Record<string, unknown> {
  const frame: Record<string, unknown> = { jsonrpc: "2.0", kind: "event", method };
  if (params !== undefined) frame.params = params;
  return frame;
}

/** The pre-wire request shape: a bare JSON-RPC request. */
export function legacyCallFrame(
  id: string,
  method: string,
  params?: unknown,
): Record<string, unknown> {
  const frame: Record<string, unknown> = { jsonrpc: "2.0", id, method };
  if (params !== undefined) frame.params = params;
  return frame;
}

/** The pre-wire notification shape: no id, no kind. */
export function legacyNotificationFrame(
  method: string,
  params?: unknown,
): Record<string, unknown> {
  const frame: Record<string, unknown> = { jsonrpc: "2.0", method };
  if (params !== undefined) frame.params = params;
  return frame;
}

/** Render a `call` in the dialect this connection settled on. */
export function encodeCall(
  dialect: Dialect,
  id: string,
  method: string,
  params?: unknown,
): string {
  return JSON.stringify(
    dialect === "kind" ? callFrame(id, method, params) : legacyCallFrame(id, method, params),
  );
}

/** Render a one-way `event` in the dialect this connection settled on. */
export function encodeEvent(dialect: Dialect, method: string, params?: unknown): string {
  return JSON.stringify(
    dialect === "kind" ? eventFrame(method, params) : legacyNotificationFrame(method, params),
  );
}

/**
 * The methods that only exist on a WebSocket connection: each needs connection
 * state the one-shot POST transport does not have (a fan-out lane, an op
 * attachment, the handshake slot). The server refuses them too (`-32600`
 * `transport_unsupported`; `method not found` for the handshake) — refusing here
 * makes the boundary explicit and spends no round trip on a request that cannot
 * succeed.
 */
const WS_ONLY_METHODS: ReadonlySet<string> = new Set([
  NEGOTIATE_METHOD,
  EVENT_SUBSCRIBE_METHOD,
  EVENT_UNSUBSCRIBE_METHOD,
  OP_ATTACH_METHOD,
  OP_DETACH_METHOD,
]);

/** True when `method` needs a WebSocket connection. */
export function isWsOnlyMethod(method: string): boolean {
  return WS_ONLY_METHODS.has(method);
}
