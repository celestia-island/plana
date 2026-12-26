export { qualityFromLatencyMs, RpcClient } from "./client.js";
export { newCallId } from "./client.js";
export { RpcError } from "./error.js";
export type {
  RpcClientOpts,
  HeartbeatProtocol,
  ConnectionState,
  ConnectionStateEvent,
  ConnectionQuality,
  RpcNotification,
} from "./client.js";
export type { RpcErrorKind } from "./error.js";

// ── wire v1: negotiated dialect ──────────────────────────────
export {
  ALL_FEATURES,
  ALL_WIRE_MODES,
  ClientFeatures,
  EVENT_SUBSCRIBE_METHOD,
  EVENT_UNSUBSCRIBE_METHOD,
  NEGOTIATE_METHOD,
  OP_ATTACH_METHOD,
  OP_CANCEL_METHOD,
  OP_DETACH_METHOD,
  OP_STATUS_METHOD,
  OPS_CANCEL_METHOD,
  OPS_RESULT_METHOD,
  PROTOCOL_VERSION,
  callFrame,
  encodeCall,
  encodeEvent,
  eventFrame,
  isWsOnlyMethod,
  legacyCallFrame,
  legacyNegotiated,
  legacyNotificationFrame,
  readNegotiateAnswer,
  supports,
} from "./dialect.js";
export type {
  ClientFeature,
  Dialect,
  NegotiateAnswer,
  Negotiated,
  WireMode,
} from "./dialect.js";

// ── the op channel ──────────────────────────────────────────
export { MAX_SEQ, OpAccepted, OpError, OpReader, OpSession, buildOpFrame, isSettled, isTerminal, parseOpStatus } from "./op.js";
export type {
  JsonRpcErrorLike,
  OpChannelStatus,
  OpErrorFields,
  OpErrorKind,
  OpEvent,
  OpOutcome,
  OpOutcomeStatus,
  OpStatus,
  WireOpFrame,
} from "./op.js";

// ── the broadcast event hub ─────────────────────────────────
export { EventError, EventSubscription, resubscribeTopics, subscribeToTopic, unsubscribeTopic } from "./events.js";
export type {
  EventErrorKind,
  EventSubscribed,
  EventUnsubscribed,
  PushedEvent,
} from "./events.js";

// Relay extension (edge side) — see docs/en/rpc/relay-profile.md.
export {
  RELAY,
  relayMethods,
  RelayClient,
  createTauriTransport,
  createMemoryTransport,
  isOneWay,
} from "./relay.js";
export type {
  RelayContext,
  EdgeFarEnd,
  EdgeFrame,
  EdgeTransport,
  WireFrame,
  WireKind,
} from "./relay.js";
