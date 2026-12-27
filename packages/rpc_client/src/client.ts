import {
  createBrowserTransport,
  TransportError,
  type SseChannel,
  type Transport,
  type WsChannel,
} from "@celestia-island/tairitsu-transport";

import {
  ClientFeatures,
  NEGOTIATE_METHOD,
  PROTOCOL_VERSION,
  callFrame,
  encodeCall,
  encodeEvent,
  isWsOnlyMethod,
  legacyNegotiated,
  readNegotiateAnswer,
  type Dialect,
  type Negotiated,
} from "./dialect.js";
import { RpcError, type RpcErrorKind } from "./error.js";
import {
  closeAll,
  deliverEvent,
  resubscribeTopics,
  subscribeToTopic,
  unsubscribeTopic,
  type EventSubscription,
  type EventUnsubscribed,
} from "./events.js";
import { OpAccepted, OpReader, OpSession, type WireOpFrame } from "./op.js";

// The error type lives in its own module so the dialect / op / event modules can
// build one without importing this one; the public import path stays `client.js`.
export { RpcError } from "./error.js";
export type { RpcErrorKind } from "./error.js";

export type ConnectionState =
  | "connected"
  | "disconnected"
  | "connecting"
  | "reconnecting"
  | "failed";

/**
 * Quality bucket of one measured round trip.
 *
 * The literal set AND the thresholds are mirrored in hikari's connection-status
 * vocabulary (`HkConnectionInfo.quality` and its Rust status-bar twin), so a host
 * that only carries a latency number classifies it with the same table: this package
 * must not depend on hikari, and hikari must stay free of protocol packages, so the
 * two copies are kept in step by a comment pointing at each other, never by an import.
 */
export type ConnectionQuality = "excellent" | "good" | "fair" | "poor" | "unknown";

/**
 * Classify one round-trip measurement, in milliseconds.
 *
 * A measurement that does not exist (null / undefined), is not a number (NaN,
 * ±Infinity) or is negative answers `unknown`: "not measured yet" is a different
 * verdict from "measured and slow", and only the latter may degrade a link.
 */
export function qualityFromLatencyMs(latencyMs: number | null | undefined): ConnectionQuality {
  if (latencyMs === null || latencyMs === undefined) return "unknown";
  if (!Number.isFinite(latencyMs) || latencyMs < 0) return "unknown";
  if (latencyMs <= 120) return "excellent";
  if (latencyMs <= 350) return "good";
  if (latencyMs <= 900) return "fair";
  return "poor";
}

export interface ConnectionStateEvent {
  state: ConnectionState;
  retryIn?: number;
  retryCount?: number;
  maxRetries?: number;
  transportTier?: string;
  attemptNumber?: number;
  countdown?: number;
  /** Round-trip time of the latest heartbeat (ws) or poll health GET, in
   *  milliseconds; absent until one is measured. */
  latencyMs?: number;
  /** Bucket the measured round trip falls in (`qualityFromLatencyMs`). */
  quality?: ConnectionQuality;
  /**
   * `true` while the link is up but unhealthy: the measured quality is poor, or
   * this connection only exists because the poll fallback won after a push tier
   * failed. Red stays reserved for a link that is actually down (`state`).
   */
  degraded?: boolean;
}

export interface RpcNotification {
  method: string;
  params: unknown;
}

/**
 * Heartbeat wire protocol (P59-W4). The default preserves shittim-chest's
 * shape; alternative backends (e.g. erp.celestia.world) speak a different
 * one and can now adopt the shared client without forking it.
 */
export interface HeartbeatProtocol {
  /**
   * - "notify" (default): fire-and-forget notification `method`; the server
   *   answers with an `ackMethod` notification.
   * - "request": JSON-RPC request `method` (default "ping"); the beat
   *   completes when the matching id-response arrives.
   */
  mode?: "notify" | "request";
  /** Notify mode: method to send (default "Base.Heartbeat"). */
  method?: string;
  /** Notify mode: ack method to listen for (default "Base.HeartbeatAck"). */
  ackMethod?: string;
  /**
   * Server-initiated pings to echo: when a notification named `on`
   * arrives, reply with a notification named `reply` (e.g. erp's
   * server "server.ping" → reply "client.pong" to satisfy its idle
   * timer). Echoes are fire-and-forget.
   */
  serverPings?: Array<{ on: string; reply: string }>;
}

export interface RpcClientOpts {
  baseUrl: string;
  rpcPath?: string;
  getToken: () => string | null;
  onAuthLost?: () => void;
  heartbeatProtocol?: HeartbeatProtocol;
  /**
   * Called when a request is rejected with 401: return a fresh access token
   * to retry the request once (the callback owns persisting it), or null to
   * give up and trigger authLost.
   */
  refreshToken?: () => Promise<string | null>;
  /**
   * Where the WebSocket and SSE tiers carry the credential. `"query"` (the
   * default) appends `?token=` to the URL — the only channel a browser
   * WebSocket / EventSource can authenticate. `"header"` sends
   * `Authorization: Bearer` through the transport instead and leaves the URL
   * clean, for header-capable transports (desktop bridges, Node hosts): the
   * token then reaches no server access log. Two preconditions: the transport
   * must actually carry headers — the default browser transport cannot, so
   * in header mode its push tiers authenticate as nobody and the client parks
   * on the poll tier (the constructor says so once) — and the server must
   * authenticate the upgrade and the SSE GET from that header. The HTTP poll
   * tier always used the header and is unaffected.
   */
  wsAuth?: "query" | "header";
  heartbeatInterval?: number;
  heartbeatTimeout?: number;
  callTimeoutMs?: number;
  pollIntervalMs?: number;
  local?: boolean;
  /**
   * The request-transport this client rides — every tier's primitive
   * (WebSocket, EventSource, HTTP fetch) comes from it. Defaults to the
   * browser transport (@celestia-island/tairitsu-transport), whose fetch
   * is the receiver-safe bindHostFetch; hosts with their own bridges
   * (desktop shells) inject a DesktopHost-backed twin.
   */
  transport?: Transport;
  /**
   * Probe-only mode: without a token the client performs one anonymous
   * handshake - a WS probe first, the `/api/health` GET as the fallback -
   * reports `connected` once it succeeds, then immediately tears the channel
   * down while KEEPING the `connected` verdict (the light reads reachability,
   * not session life). Used by status bars to
   * show backend health for anonymous visitors without holding a long-lived
   * connection (abuse prevention).
   */
  probeOnly?: boolean;
  /**
   * Wire capabilities this client declares in the `rpc.negotiate` handshake.
   * Defaults to `kind` + `op` + `client-events`; `op` implies `kind` on the wire.
   */
  features?: ClientFeatures;
  /**
   * Declare the `event-fanout` capability (shorthand for the one feature a caller
   * usually opts into). Required before `subscribe` can succeed.
   */
  eventFanout?: boolean;
  /**
   * Send `rpc.negotiate` on every (re)connect. Defaults to true; disabling it pins
   * the connection to the legacy dialect: calls keep working, while the op channel
   * and the event hub answer typed errors instead of being used.
   */
  negotiate?: boolean;
  /** Bound on one handshake round trip, capped by the connect round's own budget
   *  (default 5000ms). A server that does not answer in time leaves the connection
   *  in the legacy dialect; the handshake never fails the connection itself. */
  negotiateTimeoutMs?: number;
  /** Local frame buffer of one op channel or event topic (default 256). Both lanes
   *  are at-most-once end to end: an overflowing buffer reports the drop instead of
   *  stalling the connection's reader. */
  sessionCapacity?: number;
  /** First delay between `op.status` polls in `OpSession.awaitDone` (default 500ms);
   *  grows by `opPollFactor` up to `opPollMaxMs`. */
  opPollInitialMs?: number;
  opPollFactor?: number;
  opPollMaxMs?: number;
}

type NotificationHandler = (n: RpcNotification) => void;
type BinaryHandler = (data: ArrayBuffer) => void;
type StateHandler = (e: ConnectionStateEvent) => void;
type HeartbeatHandler = () => void;
type AuthLostHandler = () => void;

interface PendingCall {
  resolve: (v: unknown) => void;
  reject: (e: Error) => void;
  timer: ReturnType<typeof setTimeout>;
  method: string;
}

type TransportTier = "local" | "ws" | "sse" | "poll";

const HB_INTERVAL = 15_000;
const HB_TIMEOUT = 10_000;
const CALL_TIMEOUT = 30_000;
const LOCAL_CALL_TIMEOUT = 5_000;
const MAX_RETRIES = 3;
const POLL_INTERVAL = 30_000;
const ATTEMPT_TIMEOUTS = [1_000, 3_000, 5_000];
/** Poll→push upgrade handshake budget — a background-tab timer clamp must
 * not starve the attempt, but the client keeps serving over poll while
 * it runs, so no round needs to be longer than the last connect round. */
const UPGRADE_ATTEMPT_TIMEOUT_MS = 5_000;
/** Spacing between two poll→push upgrade attempts (the visibility resume
 * trigger can fire in bursts; the server should see at most one upgrade
 * handshake per window). */
const POLL_UPGRADE_MIN_INTERVAL_MS = 15_000;
/** After the connect ladder settles on poll, wait this long before the
 * one background upgrade attempt — a server that was mid-restart during
 * the race is typically back by then, and the client never left the
 * foreground to earn a visibility trigger (the desktop case). */
const POLL_UPGRADE_DEFERRAL_MS = 10_000;
/** TransportError codes that mean "the link is gone", as opposed to a
 *  server response that merely failed to parse (bad-json) or a host that
 *  cannot carry the request at all (no-fetch / unsupported-body). */
const NETWORK_FAILURE_CODES: ReadonlySet<string> = new Set([
  "network",
  "channel-closed",
  "send-failed",
]);
/** Poll-tier liveness cadence. Poll has no push channel and no heartbeat
 *  (heartbeats are ws-only), so without a periodic probe a dead link
 *  leaves the client reporting `connected` forever while every RPC call
 *  fails — the stale-green light this client exists to avoid. The cadence
 *  matches the ws heartbeat interval so both push tiers surface a drop in
 *  the same window. */
const POLL_LIVENESS_INTERVAL_MS = 15_000;
/** Per-probe budget for the poll-tier liveness GET. Kept short so a dead
 *  link is declared quickly; the normal call timeout is much longer. */
const POLL_LIVENESS_TIMEOUT_MS = 5_000;

function isLocalhost(baseUrl: string): boolean {
  try {
    const host = new URL(baseUrl).hostname;
    return host === "localhost" || host === "127.0.0.1" || host === "[::1]";
  } catch { return false; }
}

/** Clamp the poll factor into [1, 100] so the cadence can only ever grow. */
function normalizePollFactor(factor: number | undefined): number {
  if (factor === undefined || !Number.isFinite(factor) || factor < 1) return 1.5;
  return Math.min(factor, 100);
}

/**
 * A caller-owned bearer for header-capable transports, in the shape every
 * transport line accepts: the pinned line ignores `auth`, newer ones
 * (tairitsu-transport >= 0.4) refuse a hand-carried `Authorization` unless
 * the caller declares `auth: "none"`.
 */
function headerCredential(
  token: string,
): { headers: Record<string, string>; auth?: "session" | "none" } {
  return { headers: { Authorization: `Bearer ${token}` }, auth: "none" };
}

export class RpcClient {
  readonly #baseUrl: string;
  readonly #rpcPath: string;
  readonly #getToken: () => string | null;
  readonly #wsAuth: "query" | "header";
  readonly #onAuthLost?: () => void;
  readonly #refreshToken?: () => Promise<string | null>;
  readonly #transport: Transport;
  readonly #heartbeatInterval: number;
  readonly #heartbeatTimeout: number;
  readonly #callTimeoutMs: number;
  readonly #pollIntervalMs: number;
  /** The capabilities this client declares on every handshake, already normalized
   *  (`op` / `reverse-call` imply `kind`). */
  readonly #declared: ClientFeatures;
  readonly #negotiateEnabled: boolean;
  readonly #negotiateTimeoutMs: number;
  readonly #sessionCapacity: number;
  readonly #opPoll: { initial: number; factor: number; max: number };

  #ws: WsChannel | null = null;
  #wsGen = 0;
  #pending = new Map<string, PendingCall>();
  #disposed = false;

  /** What the current connection settled on; `null` while it is down or its
   *  handshake is still in flight. */
  #negotiated: Negotiated | null = null;
  /** The last frame the server refused on this connection's sender lane (a null-id
   *  `-32600` reply). An op frame carries no id, so this is the only breadcrumb a
   *  stranded op frame leaves. */
  #lastRefusal: { code: number; message: string; data?: unknown } | null = null;
  /** Op handles this client accepted, in acceptance order (op_id → method). Bounded:
   *  the pairing is only needed until the session for that handle is built. */
  #acceptedOps = new Map<string, string>();
  /** Live op readers, by handle (inbound fan-out only). */
  #opChannels = new Map<string, Set<OpReader>>();
  /** Client seq counters, by op, kept apart from the frame channel: the channel may
   *  be rebuilt (a session dropped and recreated), and the server settles a live op
   *  as failed on a replayed seq — so the counter must outlive its sessions. */
  #opSeqs = new Map<string, { next: number }>();
  /** Op frames that arrived before a reader existed for their handle. */
  #earlyOpFrames = new Map<string, WireOpFrame[]>();

  #sessionId: string;
  #eventSource: SseChannel | null = null;

  #tier: TransportTier = "ws";
  readonly #local: boolean;

  #hbTimer: ReturnType<typeof setInterval> | null = null;
  #hbAckTimer: ReturnType<typeof setTimeout> | null = null;
  #hbSentAt: number | null = null;
  #latencyMs: number | null = null;
  /** `true` when the winning connect race reached poll after a push tier (ws /
   *  sse) was tried and failed: the fallback lane works, the push lane does not.
   *  Recomputed by every winning race, cleared by a poll->push upgrade (a fresh
   *  push lane is not deaf) and by a probe (a probe only asks whether the
   *  backend answers, not which lane a session would have used). */
  #pushTierLost = false;
  /** Generation of the one-shot anonymous probe. An explicit disconnect(), the
   *  probe-only `offline` edge, or a newer probe bumps it so a late reply can
   *  neither resurrect `connected` nor overwrite a fresher verdict. */
  #probeGen = 0;
  /** Generation of the latest ladder / probe attempt cycle. A superseded
   *  round (a newer ladder, a probe, or a disconnect) must not adopt a lane,
   *  arm a guard or write a verdict when it finally settles. */
  #connectGen = 0;
  /** Cancels the in-flight anonymous WS handshake (timer + half-open socket);
   *  the teardown calls it so a host disconnect leaves nothing behind. */
  #probeAbort: (() => void) | null = null;
  /** The trailing re-probe a debounced resume edge schedules, so an online edge
   *  that lands inside the debounce window is delayed rather than dropped. */
  #probeResumeTimer: ReturnType<typeof setTimeout> | null = null;
  /** Resolved heartbeat protocol (defaults preserve the chest shape). */
  readonly #hbProtocol: Required<Pick<HeartbeatProtocol, "mode" | "method" | "ackMethod">> & { serverPings: Map<string, string> };
  /** Pending request-mode heartbeat ids → completion callbacks. */
  #hbRequests = new Map<string, () => void>();
  /** Established-connection loss recovery: delayed re-entry into the
   *  progressive rounds (exponential backoff, 1.5× → 30s cap + jitter).
   *  `connect()`/`forceReconnect()` reset it so manual retries are fresh. */
  #reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  /** The 1 s countdown tick paired with #reconnectTimer. It MUST be cleared
   *  with the timer — a leaked tick keeps re-emitting `reconnecting` after
   *  a manual retry / fresh connect has already reached `connected`. */
  #reconnectTick: ReturnType<typeof setInterval> | null = null;
  #reconnectDelay = 1_000;
  #reconnectArmed = false;
  /** True while a progressive session was entered by the recovery loop —
   *  exhausting its rounds re-arms recovery instead of parking on
   *  "failed" (only FIRST-EVER connection attempts park on failed). */
  #fromRecovery = false;
  /** Poll-tier liveness watchdog: the only signal that the HTTP lane is
   *  still alive (poll has no heartbeat and no channel events). The
   *  generation invalidates a probe that resolves after a stop/restart
   *  (an upgrade or recovery must not be killed by a stale result). */
  #pollGuardTimer: ReturnType<typeof setInterval> | null = null;
  #pollGuardInFlight = false;
  #pollGuardGen = 0;

  #notifHandlers = new Set<NotificationHandler>();
  #binaryHandlers = new Set<BinaryHandler>();
  #stateHandlers = new Set<StateHandler>();
  #heartbeatHandlers = new Set<HeartbeatHandler>();
  #authLostHandlers = new Set<AuthLostHandler>();

  #state: ConnectionState = "disconnected";
  #retryCount = 0;
  #probeOnly = false;

  get state(): ConnectionState { return this.#state; }
  get connected(): boolean { return this.#ws?.readyState === "open"; }
  get transportTier(): TransportTier { return this.#tier; }
  get retryCount(): number { return this.#retryCount; }
  /** Last measured round trip (ws heartbeat or poll health GET); null when
   *  unknown. */
  get latencyMs(): number | null { return this.#latencyMs; }
  /** Quality bucket of the latest measured round trip; `unknown` until one lands. */
  get quality(): ConnectionQuality { return qualityFromLatencyMs(this.#latencyMs); }
  /**
   * `true` when the connection is up but not healthy: the measured quality is
   * `poor`, or a poll connection is only up because no push lane came up.
   *
   * Never `true` while the link is down — that is `state`, not quality — and a
   * probe-only client never degrades on its tier (its handshake RTT may still set
   * a poor quality, which does degrade it: that IS a measurement).
   */
  get degraded(): boolean { return this.#computeDegraded(); }
  /**
   * What the current connection settled on, or null while it is down.
   *
   * A settled value with no server features is a legacy connection: the handshake
   * did not complete (a pre-wire server, a disabled handshake, or a protocol
   * revision this client does not speak).
   */
  get negotiated(): Negotiated | null { return this.#negotiated; }
  /**
   * The dialect the current connection speaks.
   *
   * A connection that is down — or has not finished its handshake — answers
   * "legacy", the safe assumption: every server understands a legacy frame, no
   * pre-wire server understands a kind one.
   */
  get dialect(): Dialect { return this.#negotiated?.dialect ?? "legacy"; }
  /** The capabilities this client declares in the handshake (normalized). */
  get declaredFeatures(): ClientFeatures { return this.#declared; }
  /** The last op frame the server refused on this connection's sender lane. */
  get lastRefusal(): { code: number; message: string; data?: unknown } | null {
    return this.#lastRefusal;
  }
  /** @internal Poll cadence `OpSession.awaitDone` uses. */
  get opPoll(): { initial: number; factor: number; max: number } { return this.#opPoll; }

  constructor(opts: RpcClientOpts) {
    this.#baseUrl = opts.baseUrl.replace(/\/+$/, "");
    this.#rpcPath = opts.rpcPath ?? "/api/rpc";
    this.#getToken = opts.getToken;
    this.#wsAuth = opts.wsAuth ?? "query";
    this.#onAuthLost = opts.onAuthLost;
    this.#refreshToken = opts.refreshToken;
    this.#heartbeatInterval = opts.heartbeatInterval ?? HB_INTERVAL;
    const proto = opts.heartbeatProtocol ?? {};
    this.#hbProtocol = {
      mode: proto.mode ?? "notify",
      method: proto.method ?? (proto.mode === "request" ? "ping" : "Base.Heartbeat"),
      ackMethod: proto.ackMethod ?? "Base.HeartbeatAck",
      serverPings: new Map((proto.serverPings ?? []).map(({ on, reply }) => [on, reply])),
    };
    this.#heartbeatTimeout = opts.heartbeatTimeout ?? HB_TIMEOUT;
    this.#callTimeoutMs = opts.callTimeoutMs ?? CALL_TIMEOUT;
    this.#pollIntervalMs = opts.pollIntervalMs ?? POLL_INTERVAL;
    this.#sessionId = randomSessionId();
    this.#transport = opts.transport ?? createBrowserTransport();
    if (opts.wsAuth === "header" && opts.transport == null) {
      // The default browser transport cannot carry a header: in header mode
      // its push tiers would authenticate as nobody and the client would
      // settle on the poll tier without a word. Say it once.
      console.warn(
        "[RpcClient] wsAuth:'header' needs a header-capable transport; the default browser transport cannot carry it, so the push tiers will not authenticate",
      );
    }
    this.#local = opts.local ?? isLocalhost(this.#baseUrl);
    this.#probeOnly = opts.probeOnly ?? false;
    const declared = opts.features ?? ClientFeatures.defaultDeclared();
    this.#declared = ClientFeatures.normalize(
      opts.eventFanout === true ? ClientFeatures.union(declared, ClientFeatures.of("event-fanout")) : declared,
    );
    this.#negotiateEnabled = opts.negotiate ?? true;
    this.#negotiateTimeoutMs = opts.negotiateTimeoutMs ?? 5_000;
    this.#sessionCapacity = opts.sessionCapacity ?? 256;
    this.#opPoll = {
      // Normalized once: a zero initial delay or a shrinking factor would turn the
      // helper into the busy loop its contract forbids.
      initial: Math.max(10, opts.opPollInitialMs ?? 500),
      factor: normalizePollFactor(opts.opPollFactor),
      max: Math.max(10, opts.opPollMaxMs ?? 5_000),
    };
  }

  // ── main API ────────────────────────────────────────────

  async call<T>(method: string, params?: unknown, timeoutMs?: number): Promise<T> {
    const timeout = timeoutMs ?? (this.#tier === "local" ? LOCAL_CALL_TIMEOUT : this.#callTimeoutMs);

    if (this.#tier !== "ws") {
      try {
        return await this.#sendOverHttp<T>(method, params, timeout);
      } catch (e) {
        if (this.#tier === "local" && !this.#disposed) {
          console.info("[RpcClient:local] request failed, downgrading to ws");
          this.#downgradeToWs();
        }
        throw e;
      }
    }

    if (this.connected) {
      return this.#sendOverWs<T>(method, params, timeout);
    }

    return this.#sendOverHttp<T>(method, params, timeout);
  }

  connect(): void {
    this.#disposed = false;
    this.#hostDisposed = false;
    this.#retryCount = 0;
    this.#cancelRecovery();
    this.#fromRecovery = false;
    this.#bindResumeTriggers();
    if (this.#probeOnly) {
      this.#probeHealthOnce();
    } else if (this.#local) {
      this.#tier = "local";
      console.info("[RpcClient:local] detected localhost, using direct HTTP");
      this.#setState("connected");
    } else {
      this.#progressiveConnect();
    }
  }

  async disconnect(): Promise<void> {
    this.#disposed = true;
    this.#hostDisposed = true;
    // Cancel an in-flight one-shot probe: its late reply must not revive a
    // client the host explicitly disconnected.
    this.#probeGen += 1;
    this.#cancelRecovery();
    this.#teardownAll();
    this.#unbindResumeTriggers();
    // The local receivers die with the client; the server-side subscriptions die
    // with the connection. A caller that reconnects builds new ones.
    closeAll(this);
    for (const sinks of this.#opChannels.values()) {
      for (const reader of sinks) reader.close();
    }
    this.#opChannels.clear();
    this.#setState("disconnected");
  }

  forceReconnect(): void {
    if (!this.#revivable) return;
    this.#retryCount = 0;
    this.#cancelRecovery();
    this.#fromRecovery = false;
    this.#teardownAll();
    if (this.#probeOnly) {
      // Anonymous clients park `disposed` right after their one-shot
      // health probe succeeds; without this revive the status-bar tap
      // on a red light was a permanent no-op (nothing ever re-probed).
      this.#disposed = false;
      this.#probeHealthOnce();
      return;
    }
    if (this.#local) {
      this.#tier = "local";
      this.#setState("connected");
    } else {
      this.#progressiveConnect();
    }
  }

  // ═══════════════════════════════════════════════════════════
  // Resume triggers: phones suspend timers in the background, so the
  // recovery loop (exponential backoff up to 30s + jitter) can sit
  // frozen while the page is hidden and the light stays red long after
  // connectivity returned. Re-entering the foreground or the network
  // coming back online forces a prompt reconnect instead of waiting
  // out a stale countdown.
  // ═══════════════════════════════════════════════════════════

  #resumeBound = false;
  #lastResumeAttemptAt = 0;

  /** A host-killed client (logout disconnect()) must never revive;
   *  a disposed probeOnly client (its one-shot probe parked it) may. */
  get #revivable(): boolean {
    return !this.#hostDisposed && (!this.#disposed || this.#probeOnly);
  }

  /** Set by the host's explicit disconnect(); cleared by connect(). A parked
   *  probe is revivable, a HOST-KILLED client is not — the two share
   *  `#disposed`, so the distinction needs its own flag. */
  #hostDisposed = false;

  readonly #onVisibilityChange = (): void => {
    if (typeof document === "undefined" || document.visibilityState !== "visible") return;
    this.#onResumeTrigger();
  };

  readonly #onOnline = (): void => {
    // `online` can fire while the page is still hidden (network restored
    // in the background); leave that resume to visibilitychange so a
    // foreground return within the debounce window still gets its own
    // fresh attempt.
    if (typeof document === "undefined" || document.visibilityState !== "visible") return;
    this.#onResumeTrigger();
  };

  /** The browser's own link verdict. `offline` is authoritative even when
   *  the tier's channel is still holding a half-open socket (mobile
   *  suspend, Wi-Fi hop, VPN flap): surface the reconnecting state now so
   *  the host's light turns yellow instead of staying green until the
   *  heartbeat / next call notices. The existing `online` resume trigger
   *  owns the reconnect itself. */
  readonly #onOffline = (): void => {
    if (!this.#revivable || this.#local) return;
    // A parked one-shot probe is not a session: the browser's offline verdict is
    // authoritative, and leaving the parked `connected` verdict would keep the
    // pill green while nothing can be reached.
    if (this.#probeOnly) {
      this.#probeGen += 1;
      this.#setState("failed");
      return;
    }
    // A real drop must not park on a bare `reconnecting` label: enter the
    // SAME link-loss path used by failed requests. That path closes the
    // now untrustworthy channels (a real EventSource would otherwise keep
    // reconnecting and delivering into the old handler set), rejects their
    // pending calls and arms the recovery loop. (While `connecting` the
    // ladder is already running; the light is already yellow and must not
    // be restarted underneath it.)
    if (this.#state === "connected") {
      this.#noteNetworkFailure();
      return;
    }
    // A ladder in flight measured a link the browser just reported down: its
    // round must not adopt a lane when it settles. A fresh ladder supersedes it
    // (each ladder owns a generation), so the client is never left parked on
    // `connecting` with no round left to run.
    if (this.#state === "connecting") this.#progressiveConnect();
  };

  #onResumeTrigger(): void {
    if (!this.#revivable) return;
    // A parked one-shot probe re-verifies reachability on the foreground/online
    // edge (it holds no channel to upgrade). The same 5 s debounce as the
    // ladder below keeps visibility flapping from hammering the backend - but
    // a debounced edge is DELAYED, not dropped: the last flap of a burst still
    // re-probes once the window closes, so a probe parked red by an offline
    // edge cannot stay red until the user happens to tap the light.
    if (this.#probeOnly) {
      const now = Date.now();
      const elapsed = now - this.#lastResumeAttemptAt;
      if (elapsed < 5_000) {
        if (this.#probeResumeTimer === null) {
          this.#probeResumeTimer = setTimeout(() => {
            this.#probeResumeTimer = null;
            if (!this.#hostDisposed && this.#probeOnly) this.forceReconnect();
          }, 5_000 - elapsed);
        }
        return;
      }
      this.#lastResumeAttemptAt = now;
      this.forceReconnect();
      return;
    }
    if (this.#state === "connected" || this.#state === "connecting") {
      // Deaf-but-green: the poll tier reports "connected" yet NEVER
      // delivers notifications (server pushes only ride ws/sse). A client
      // that lost its socket mid-session (server restart, slow handshake
      // on a flaky link) and settled on poll would otherwise stay mute
      // forever with a green light — the foreground return is exactly the
      // moment to try to climb back onto a push tier. SSE needs no help
      // here: it already delivers notifications.
      if (this.#state === "connected" && this.#tier === "poll") {
        this.#tryUpgradeFromPoll();
      }
      return;
    }
    const now = Date.now();
    // Debounce: visibility flips and online events can burst together.
    if (now - this.#lastResumeAttemptAt < 5_000) return;
    this.#lastResumeAttemptAt = now;
    this.forceReconnect();
  }

  /** Earliest next poll→push upgrade attempt (ms epoch). Bounded retry
   * cadence: visibility flapping must not hammer the server with
   * handshakes, but one attempt per foreground return is cheap. */
  #nextPollUpgradeAt = 0;
  #pollUpgradeInFlight = false;
  /** Pending deferred upgrade timer (settle-on-poll backstop); cleared
   * with the rest of the machinery in #teardownAll. */
  #pollUpgradeTimer: ReturnType<typeof setTimeout> | null = null;

  /**
   * Try to climb from the deaf poll tier back onto a push tier (ws
   * preferred, sse fallback), WITHOUT tearing the working poll lane: a
   * failure keeps serving calls over HTTP, a success swaps `#tier` and
   * re-emits `connected` so consumers re-declare their subscriptions on
   * the fresh server session (chest's channel/state-tree viewport ride
   * exactly that event). Fire-and-forget by design — callers never await
   * a transport upgrade.
   */
  #tryUpgradeFromPoll(): void {
    // `#state === "connected"` is load-bearing: a ladder (recovery /
    // forceReconnect / connect) flips #state synchronously on entry, so an
    // upgrade that started before it aborts at the next guard instead of
    // racing the fresh ladder's own attempts (two #trySseOnce clobbering
    // #eventSource, the upgrade's adoption sweeping the ladder's
    // mid-handshake ws — the ladder then settles on a dead winner).
    if (this.#disposed || this.#local || this.#pollUpgradeInFlight) return;
    if (this.#tier !== "poll" || this.#state !== "connected") return;
    const now = Date.now();
    if (now < this.#nextPollUpgradeAt) return;
    this.#nextPollUpgradeAt = now + POLL_UPGRADE_MIN_INTERVAL_MS;
    this.#pollUpgradeInFlight = true;
    void (async () => {
      try {
        if (await this.#tryWsOnce(UPGRADE_ATTEMPT_TIMEOUT_MS)) {
          if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
          this.#tier = "ws";
          this.#startHeartbeat();
          this.#eventSource?.close();
          this.#eventSource = null;
          // The poll lane's RTT measured a different lane: a fresh push tier
          // starts unmeasured, and the poll fallback is no longer in force.
          this.#latencyMs = null;
          this.#pushTierLost = false;
          this.#setState("connected", undefined, "ws");
          return;
        }
        if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
        if (await this.#trySseOnce(UPGRADE_ATTEMPT_TIMEOUT_MS)) {
          if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
          this.#tier = "sse";
          if (this.#ws) this.#cleanupWs(this.#ws, this.#wsGen);
          this.#latencyMs = null;
          this.#pushTierLost = false;
          this.#setState("connected", undefined, "sse");
        }
      } finally {
        this.#pollUpgradeInFlight = false;
      }
    })().catch(() => { /* a throwing state handler must not become an unhandled rejection */ });
  }

  #bindResumeTriggers(): void {
    if (this.#resumeBound || typeof window === "undefined" || typeof document === "undefined") return;
    this.#resumeBound = true;
    document.addEventListener("visibilitychange", this.#onVisibilityChange);
    window.addEventListener("online", this.#onOnline);
    window.addEventListener("offline", this.#onOffline);
  }

  #unbindResumeTriggers(): void {
    if (!this.#resumeBound) return;
    this.#resumeBound = false;
    document.removeEventListener("visibilitychange", this.#onVisibilityChange);
    window.removeEventListener("online", this.#onOnline);
    window.removeEventListener("offline", this.#onOffline);
  }

  on(event: "notification", handler: NotificationHandler): () => void;
  on(event: "binary", handler: BinaryHandler): () => void;
  on(event: "state", handler: StateHandler): () => void;
  on(event: "heartbeat", handler: HeartbeatHandler): () => void;
  on(event: "authLost", handler: AuthLostHandler): () => void;
  on(event: string, handler: (...args: any[]) => void): () => void {
    const sets: Record<string, Set<(...args: any[]) => void>> = {
      notification: this.#notifHandlers,
      binary: this.#binaryHandlers,
      state: this.#stateHandlers,
      heartbeat: this.#heartbeatHandlers,
      authLost: this.#authLostHandlers,
    };
    const set = sets[event];
    if (!set) throw new Error(`unknown event: ${event}`);
    set.add(handler);
    return () => set.delete(handler);
  }

  // ═══════════════════════════════════════════════════════════
  // Progressive connect: 3 rounds, each tries ws+sse+poll in parallel.
  // Priority: ws > sse > poll. Timeouts: 1s, 3s, 5s.
  // ═══════════════════════════════════════════════════════════

  async #progressiveConnect(): Promise<void> {
    const ladderGen = ++this.#connectGen;
    const current = (): boolean => !this.#disposed && this.#connectGen === ladderGen;
    this.#tier = "poll";
    for (let round = 0; round < MAX_RETRIES; round++) {
      if (!current()) return;
      const timeoutMs = ATTEMPT_TIMEOUTS[round];
      const roundNum = round + 1;
      this.#retryCount = roundNum;

      this.#setState("connecting", undefined, this.#tier, roundNum, Math.ceil(timeoutMs / 1000));

      let remaining = Math.ceil(timeoutMs / 1000);
      const countdownTimer = setInterval(() => {
        remaining--;
        // A host disconnect() mid-round stops the ladder, but this interval
        // is cleared only when the round settles: without this guard the
        // orphan tick kept emitting a hardcoded `connecting` under a client
        // whose state is `disconnected`.
        // ...and a superseded ladder's tick must not speak either: the newer
        // ladder also sits on `connecting`, so the state alone cannot tell the
        // two apart - the generation can.
        if (remaining >= 0 && this.#state === "connecting" && current()) {
          this.#stateHandlers.forEach((h) =>
            h({
              state: "connecting",
              attemptNumber: roundNum,
              countdown: remaining,
              retryCount: roundNum,
              maxRetries: MAX_RETRIES,
              // The countdown rebuilds the SAME snapshot shape rather than
              // bypassing #setState: every state event carries quality,
              // degraded, the measurement and the tier, so a state-only
              // consumer never has to ask the getters.
              quality: qualityFromLatencyMs(this.#latencyMs),
              degraded: this.#computeDegraded(),
              latencyMs: this.#latencyMs === null ? undefined : this.#latencyMs,
              transportTier: this.#tier,
            })
          );
        }
      }, 1000);

      const won = await this.#raceTransports(timeoutMs);
      clearInterval(countdownTimer);
      // A host disconnect() (or a forceReconnect that started a fresh ladder)
      // while the race was in flight supersedes this round. The race is PURE -
      // it only reports what it saw - so this is the ONE place a round touches
      // the client: adopting a lane, its measurement and its verdict. A
      // superseded round bows out here before any of that, so it can neither
      // resurrect `connected` on a torn-down client nor stamp its latency onto
      // the newer ladder's live lane (sse never measures: that stamp would have
      // been permanent).
      if (!current()) return;

      if (won) {
        const tier = won.tier;
        this.#tier = tier;
        this.#pushTierLost = tier === "poll";
        // A fresh channel starts UNMEASURED: the previous socket's round trip
        // describes a link that dropped, and carrying it into the new
        // `connected` event would paint a healthy recovery degraded - on sse
        // permanently, since sse never measures a round trip.
        this.#latencyMs = null;
        // Only a poll winner ADOPTS the poll GET's round trip as the link's
        // measurement; a ws/sse winner keeps its own (the first heartbeat
        // supplies one) so a slow losing health probe cannot paint a healthy
        // push connection degraded for the next heartbeat interval.
        if (won.rtt !== null) this.#noteLatency(won.rtt);
        // Close only the LOSING push channels. The old blanket else-branch
        // closed `#eventSource` even when SSE had just WON the race — the
        // client then reported connected/sse with its notification lane
        // dead (the same deaf-green class as the poll tier). Symmetrically,
        // a losing-but-open SSE used to leak when ws won.
        if (tier === "ws") {
          this.#startHeartbeat();
          this.#eventSource?.close();
          this.#eventSource = null;
        } else if (tier === "sse") {
          // #eventSource is the winner — keep it. The losing ws cleaned
          // itself up in #tryWsOnce's failure path; the belt-and-braces
          // sweep covers a bridged transport that never errored it.
          if (this.#ws) this.#cleanupWs(this.#ws, this.#wsGen);
        } else {
          this.#eventSource?.close();
          this.#eventSource = null;
          if (this.#ws) this.#cleanupWs(this.#ws, this.#wsGen);
        }
        // A fresh success also ends any recovery cycle with a clean
        // backoff for the next drop.
        if (this.#reconnectArmed || this.#reconnectDelay !== 1_000) this.#cancelRecovery();
        this.#setState("connected", undefined, this.#tier);
        if (tier === "poll") {
          // Settled deaf (see #tryUpgradeFromPoll): arm one background
          // upgrade attempt so even a client that never leaves the
          // foreground regains a push tier. Failure keeps poll serving;
          // the next visibility resume retries.
          this.#pollUpgradeTimer = setTimeout(() => {
            this.#pollUpgradeTimer = null;
            this.#tryUpgradeFromPoll();
          }, POLL_UPGRADE_DEFERRAL_MS);
        }
        return;
      }
    }

    this.#tier = "poll";
    if (this.#fromRecovery && !this.#disposed) {
      // Recovery session exhausted its rounds — keep the loop alive.
      this.#fromRecovery = false;
      this.#scheduleRecovery();
      return;
    }
    this.#setState("failed", undefined, "poll", undefined, undefined);
  }

  /** Try ws, sse, poll in parallel. Return the highest-priority tier that
   *  succeeded together with the poll GET's own round trip (null for a push
   *  winner). Always waits the full timeout so the countdown is visible.
   *  PURE: it writes nothing on the client - the caller adopts the result only
   *  after its generation check, so a superseded race cannot clobber the lane
   *  a newer round already adopted. */
  async #raceTransports(timeoutMs: number): Promise<{ tier: TransportTier; rtt: number | null } | null> {
    type Attempt = { tier: TransportTier | null; ok: boolean; rtt: number | null };
    const results = await Promise.allSettled<Attempt>([
      this.#tryWsOnce(timeoutMs).then((ok) => ({ tier: "ws" as TransportTier, ok, rtt: null })),
      this.#trySseOnce(timeoutMs).then((ok) => ({ tier: "sse" as TransportTier, ok, rtt: null })),
      // The poll attempt's round trip travels WITH its result: a shared slot
      // would let a stale liveness beat leak its measurement into this race.
      this.#tryPollOnce(timeoutMs, false).then((rtt) => ({ tier: "poll" as TransportTier, ok: rtt !== null, rtt })),
      // Sentinel keeps the settled-result type homogeneous ({ tier, ok, rtt }) so
      // `r.value.ok` below is well-typed; its value is never read.
      sleep(timeoutMs).then(() => ({ tier: null, ok: false, rtt: null })),
    ]);

    const attempt = (index: number): Attempt | null => {
      const settled = results[index];
      return settled !== undefined && settled.status === "fulfilled" ? settled.value : null;
    };
    const priority: TransportTier[] = ["ws", "sse", "poll"];
    for (const tier of priority) {
      const won = attempt(priority.indexOf(tier));
      if (!won || !won.ok) continue;
      // The caller derives the push-lost verdict from this tier: this loop
      // reaches poll only after ws AND sse failed, so "the winner is poll" is
      // exactly "no push lane came up". An SSE winner is a push tier (it
      // delivers notifications) even though the ws attempt lost the same race.
      return { tier, rtt: won.rtt };
    }
    return null;
  }

  // ═══════════════════════════════════════════════════════════
  // Tier 1 — WebSocket (single attempt, promise-based)
  // ═══════════════════════════════════════════════════════════

  async #tryWsOnce(timeoutMs: number): Promise<boolean> {
    return new Promise((resolve) => {
      const token = this.#getToken();
      if (!token) { resolve(false); return; }

      const wsUrl = this.#baseUrl.replace(/^http/, "ws") + this.#rpcPath;
      const gen = ++this.#wsGen;
      // Every primitive rides the injected transport (browser default =
      // window APIs through the receiver-safe contract; desktop shells
      // inject their host bridge). binaryType is the channel's concern.
      const ws =
        this.#wsAuth === "header"
          ? // Header-capable transports (desktop bridges, Node hosts) carry
            // the credential on the upgrade request itself, and `auth: "none"`
            // declares the caller as its owner (see `headerCredential`).
            this.#transport.openWs(wsUrl, headerCredential(token))
          : // Join the query correctly: rpcPath may already carry a query
            // string (e.g. "?workspace=<id>" — every webui consumer passes
            // one). Appending "?token=" to such a path produced
            // "/api/rpc?workspace=X?token=Y": the server read the token as
            // part of the workspace value, the upgrade failed with 401, and
            // the WS tier never connected at all.
            this.#transport.openWs(
              wsUrl +
                (this.#rpcPath.includes("?") ? "&token=" : "?token=") +
                encodeURIComponent(token),
            );
      this.#ws = ws;
      let settled = false;

      let timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        this.#cleanupWs(ws, gen);
        resolve(false);
      }, timeoutMs);

      const offOpen = ws.onOpen?.(() => {
        if (settled || this.#wsGen !== gen) return;
        // The handshake settles the dialect BEFORE the tier is adopted: a caller
        // that observes "connected" must be able to read `dialect()`, and a frame
        // rendered for the wrong dialect is exactly what the handshake exists to
        // prevent. The budget is the round's own (a pre-wire server must not hold
        // the ladder past the attempt it is already inside).
        clearTimeout(timer);
        const budgetMs = Math.min(this.#negotiateTimeoutMs, timeoutMs);
        // A safety net STRICTLY longer than the handshake budget: the handshake
        // always settles first (a silent server becomes a legacy connection, not a
        // failed attempt), and a handshake that somehow never settles still cannot
        // wedge the ladder.
        timer = setTimeout(() => {
          if (settled) return;
          settled = true;
          this.#cleanupWs(ws, gen);
          resolve(false);
        }, budgetMs + 250);
        void this.#settleDialect(ws, budgetMs).then(() => {
          if (settled || this.#wsGen !== gen) return;
          settled = true;
          clearTimeout(timer);
          resolve(true);
        });
      }) ?? (() => {});

      const offError = ws.onError(() => {
        if (settled || this.#wsGen !== gen) return;
        settled = true;
        clearTimeout(timer);
        this.#cleanupWs(ws, gen);
        resolve(false);
      });

      const offClose = ws.onClose(() => {
        if (!settled) {
          // Attempt-phase close (never opened / failed mid-handshake).
          settled = true;
          clearTimeout(timer);
          this.#cleanupWs(ws, gen);
          resolve(false);
          return;
        }
        // Established connection lost (server idle-close, heartbeat
        // timeout's close(4000), network drop): the progressive rounds
        // only retry before the FIRST success, so without this a single
        // dropped socket left consumers on a stale green light forever.
        if (this.#ws === ws && this.#tier === "ws" && !this.#disposed) {
          this.#scheduleRecovery();
        }
      });
      void offOpen; void offClose;

      const offMessage = ws.onMessage((data: string | ArrayBuffer | Blob) => {
        if (this.#wsGen !== gen) return;
        this.#resetHeartbeatTimeout();

        if (data instanceof ArrayBuffer) {
          this.#binaryHandlers.forEach((h) => h(data));
          return;
        }
        if (data instanceof Blob) {
          data.arrayBuffer().then((buf) => { this.#binaryHandlers.forEach((h) => h(buf)); }).catch(() => {});
          return;
        }

        let parsed: unknown;
        try { parsed = JSON.parse(data); } catch { return; }
        this.#handleInbound(parsed);
      });
    });
  }

  // ═══════════════════════════════════════════════════════════
  // Negotiation: the dialect this connection speaks
  // ═══════════════════════════════════════════════════════════

  /**
   * Run `rpc.negotiate` on the freshly dialed connection.
   *
   * Frames the server sends before its answer are routed as usual instead of being
   * dropped, so an early push is not lost to the handshake. The handshake never
   * fails the connection: a server that does not speak it (no handler, a different
   * protocol revision, a timeout) leaves the connection in the legacy dialect,
   * which every server understands.
   */
  async #settleDialect(ws: WsChannel, budgetMs: number): Promise<void> {
    this.#negotiated = null;
    if (!this.#negotiateEnabled) {
      this.#negotiated = legacyNegotiated(this.#declared);
      return;
    }
    const id = newCallId();
    const params = {
      protocol_version: PROTOCOL_VERSION,
      features: ClientFeatures.names(this.#declared),
    };
    const answer = this.#awaitReply(id, NEGOTIATE_METHOD, budgetMs);
    // The dialect belongs to THIS socket only while it is the current one: a
    // superseded socket's late answer (or its timeout) must not overwrite the
    // dialect the live socket already settled.
    const settle = (value: Negotiated): void => {
      if (this.#ws === ws) this.#negotiated = value;
    };
    try {
      ws.send(JSON.stringify(callFrame(id, NEGOTIATE_METHOD, params)));
    } catch {
      this.#dropPending(id);
      settle(legacyNegotiated(this.#declared));
      return;
    }
    try {
      // A refusal (-32601 from a pre-wire release, an auth denial), a timeout, or
      // another protocol revision all leave the connection on the legacy dialect.
      settle(readNegotiateAnswer(await answer) ?? legacyNegotiated(this.#declared));
    } catch {
      settle(legacyNegotiated(this.#declared));
    }
  }

  /** Register a pending call by id and resolve it when its reply arrives. */
  #awaitReply(id: string, method: string, timeoutMs: number): Promise<unknown> {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new RpcError("timeout", method, `rpc call '${method}' timed out`));
      }, timeoutMs);
      this.#pending.set(id, { resolve, reject, timer, method });
    });
  }

  #dropPending(id: string): void {
    const entry = this.#pending.get(id);
    if (!entry) return;
    this.#pending.delete(id);
    clearTimeout(entry.timer);
  }

  // ═══════════════════════════════════════════════════════════
  // Inbound routing (dual read: kind frames and their legacy shapes)
  // ═══════════════════════════════════════════════════════════

  /**
   * Route one inbound frame in either dialect.
   *
   * The client reads through the same dual parser the server writes with, so a kind
   * frame and its legacy equivalent land in the same place: replies complete calls,
   * events reach subscribers, op frames reach their session. Only JSON objects carry
   * JSON-RPC semantics — a literal `null` body (some upstreams answer unknown
   * methods with it) or a scalar is dropped without touching `.method`/`.id`.
   */
  #handleInbound(parsed: unknown): void {
    if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) return;
    const frame = parsed as Record<string, unknown>;
    const kind = typeof frame.kind === "string" ? frame.kind : inferKind(frame);
    if (kind === "reply") { this.#handleReply(frame); return; }
    if (kind === "event") { this.#handleEvent(frame); return; }
    if (kind === "op") { this.#handleOpFrame(frame); return; }
    // A `call` from the server would be a reverse call; no server announces
    // reverse-call yet, and this client cannot answer one.
  }

  /** Complete the pending call a reply answers, in either dialect. */
  #handleReply(frame: Record<string, unknown>): void {
    const id = frame.id;
    if (id === undefined || id === null) {
      // A null id is the frame-level refusal shape: an op frame refused on this
      // lane, or a frame the server could not correlate. It has no call to
      // complete, so it is recorded as the diagnostic breadcrumb an op session
      // cannot otherwise see.
      const refusal = asWireError(frame.error);
      if (refusal) this.#lastRefusal = refusal;
      return;
    }
    const key = String(id);
    // Request-mode heartbeat completion (id-correlated response).
    const heartbeat = this.#hbRequests.get(key);
    if (heartbeat) {
      this.#hbRequests.delete(key);
      heartbeat();
      return;
    }
    const entry = this.#pending.get(key);
    if (!entry) return;
    this.#pending.delete(key);
    clearTimeout(entry.timer);
    const error = asWireError(frame.error);
    if (error) {
      // Authorization denials only: -32002 is chest's dedicated admin/workspace-role
      // gate code, -32005 its platform-proxy grant gate. -32003 is chest's GENERIC
      // internal/upstream error code — classifying it as "forbidden" made upstream
      // faults render as permission problems in every consumer webui.
      const kind = error.code === -32002 || error.code === -32005 ? "forbidden" : "rpc";
      entry.reject(new RpcError(kind, entry.method, error.message || "unknown rpc error", error.code, error.data));
      return;
    }
    entry.resolve(this.#responseBody(frame, entry.method));
  }

  /**
   * Read one successful reply: a result, or an op acceptance.
   *
   * Only the KIND shape needs rewriting: it carries the handle as frame members
   * (`op_id` + `expires_in`, no result at all), while a legacy acceptance already is
   * its `result.{op_id, expires_in}` object — both normalize to
   * `{op_id, expires_in, expires_at?}` so one call site reads either dialect.
   *
   * That distinction also keeps `ops.result` / `op.status` answers readable: they
   * carry `op_id` and `expires_in` too, so a shape test would misread them as a
   * fresh acceptance.
   */
  #responseBody(frame: Record<string, unknown>, method: string): unknown {
    if (typeof frame.op_id === "string" && frame.op_id !== "") {
      const accepted = OpAccepted.parse(frame, method);
      if (accepted) {
        this.#rememberOp(accepted);
        return OpAccepted.toValue(accepted);
      }
    }
    const result = frame.result === undefined ? null : frame.result;
    if (!isOpControlMethod(method)) {
      const accepted = OpAccepted.parse(result, method);
      if (accepted) {
        this.#rememberOp(accepted);
        return OpAccepted.toValue(accepted);
      }
    }
    return result;
  }

  /** Record the handle → method pairing an acceptance implies, bounded. */
  #rememberOp(accepted: OpAccepted): void {
    if (this.#acceptedOps.size >= 256) {
      const oldest = this.#acceptedOps.keys().next();
      if (!oldest.done) this.#acceptedOps.delete(oldest.value);
    }
    this.#acceptedOps.set(accepted.opId, accepted.method);
  }

  /**
   * Route one event: to its topic subscribers, and to the generic notification lane
   * in the shape every existing subscriber already reads. Both dialects land here —
   * a fan-out frame and a plain notification are the same thing on the wire except
   * for `kind`.
   */
  #handleEvent(frame: Record<string, unknown>): void {
    const method = frame.method;
    if (typeof method !== "string") return;
    // Heartbeat acks are liveness, not content: consumed by the watchdog, never
    // forwarded to subscribers.
    if (method === this.#hbProtocol.ackMethod) {
      this.#completeHeartbeat();
      return;
    }
    // Server-initiated ping → echo the configured reply (if any) BEFORE fanning the
    // notification out, so idle timers on the server side are satisfied even if a
    // consumer throws.
    const echo = this.#hbProtocol.serverPings.get(method);
    if (echo !== undefined) this.#sendEvent(echo);
    // The frame's `method` IS the topic; subscribers route on it.
    deliverEvent(this, method, frame.params);
    this.#notifHandlers.forEach((h) => h({ method, params: frame.params }));
  }

  /** Route one op frame to the session that owns its handle. */
  #handleOpFrame(frame: Record<string, unknown>): void {
    const opId = frame.op_id;
    if (typeof opId !== "string" || opId === "") return;
    const sinks = this.#opChannels.get(opId);
    let delivered = 0;
    if (sinks) {
      for (const reader of [...sinks]) {
        if (reader.done) {
          sinks.delete(reader);
          continue;
        }
        reader.push(frame as unknown as WireOpFrame);
        delivered += 1;
      }
      if (sinks.size === 0) this.#opChannels.delete(opId);
    }
    // An entry with no live reader is the same situation as no entry at all: a
    // session built a moment from now would see a hole where the frames were.
    if (delivered === 0) this.#recordEarlyOpFrame(opId, frame as unknown as WireOpFrame);
  }

  /** Remember a frame until a session for its handle subscribes. */
  #recordEarlyOpFrame(opId: string, frame: WireOpFrame): void {
    // Bounded per handle and per table: a fast op must still reach its reader, and
    // an op nobody ever reads must not pin memory.
    if (!this.#earlyOpFrames.has(opId) && this.#earlyOpFrames.size >= 64) {
      const oldest = this.#earlyOpFrames.keys().next();
      if (!oldest.done) this.#earlyOpFrames.delete(oldest.value);
    }
    const buffer = this.#earlyOpFrames.get(opId) ?? [];
    if (buffer.length >= 16) buffer.shift();
    buffer.push(frame);
    this.#earlyOpFrames.set(opId, buffer);
  }

  /** The reader for one op handle, replayed with anything that arrived before a
   * session existed for it. */
  #openOpReader(opId: string): OpReader {
    const reader = new OpReader(this.#sessionCapacity);
    let sinks = this.#opChannels.get(opId);
    if (!sinks) {
      sinks = new Set();
      this.#opChannels.set(opId, sinks);
    }
    sinks.add(reader);
    // Subscribe first, then replay: the whole point of the buffer is that this
    // session hears frames that arrived before it existed.
    const early = this.#earlyOpFrames.get(opId);
    if (early) {
      this.#earlyOpFrames.delete(opId);
      for (const frame of early) reader.push(frame);
    }
    return reader;
  }

  // ═══════════════════════════════════════════════════════════
  // Op channel and event hub (the public halves of op.ts / events.ts)
  // ═══════════════════════════════════════════════════════════

  /**
   * A session on an accepted op, using the method this client recorded when the call
   * was accepted.
   *
   * `opId` comes from either acceptance shape: the kind reply carries it as a frame
   * member, the legacy response as `result.op_id`, and `call` normalizes both. Use
   * `opWithMethod` when this client did not accept the op itself (a handle restored
   * from persisted state): the server refuses an op frame whose `method` differs
   * from the accepted one.
   */
  op(opId: string): OpSession {
    return new OpSession(this, opId, this.#acceptedOps.get(opId), this.#openOpReader(opId));
  }

  /** A session on an op accepted elsewhere, with the method stated explicitly. */
  opWithMethod(opId: string, method: string): OpSession {
    return new OpSession(this, opId, method, this.#openOpReader(opId));
  }

  /**
   * Join a broadcast topic (`event.subscribe`).
   *
   * The peer must have declared `event-fanout` (see the `eventFanout` option) and
   * the server must mount the hub; either refusal surfaces as a typed
   * `RpcError` carrying `reason: "feature_required"` and a `detail` naming the
   * missing half (`client_not_declared` / `server_disabled`).
   *
   * The subscription receives this topic's fan-out frames until it is dropped and
   * unsubscribed: dropping it only drops the local receiver.
   */
  async subscribe(topic: string): Promise<EventSubscription> {
    return subscribeToTopic(this, topic, this.#sessionCapacity);
  }

  /** Leave a broadcast topic (`event.unsubscribe`). Idempotent on the server: a
   * repeat answers `removed: false` instead of failing. */
  async unsubscribe(topic: string): Promise<EventUnsubscribed> {
    return unsubscribeTopic(this, topic);
  }

  /**
   * Replay every locally tracked subscription on the current connection.
   *
   * The hub keys subscriptions by (connection, principal), so a reconnect starts
   * with none — nothing is inherited. The client does not replay them by itself (a
   * supervisor may want to restore state or re-authenticate first), and the local
   * receivers survive the reconnect, so a subscription keeps working once its topic
   * is replayed. Answers how many topics were re-established.
   */
  async resubscribe(): Promise<number> {
    return resubscribeTopics(this);
  }

  /**
   * The next client-originated seq for `opId` (the transport beneath `OpSession`).
   *
   * Shared by every session for that handle and never reset by a session teardown:
   * the server enforces one client sequence per op, and a replay settles the live op
   * as failed.
   *
   * @internal
   */
  nextOpSeq(opId: string): number {
    let entry = this.#opSeqs.get(opId);
    if (!entry) {
      entry = { next: 1 };
      this.#opSeqs.set(opId, entry);
      if (this.#opSeqs.size > 256) {
        const oldest = this.#opSeqs.keys().next();
        if (!oldest.done) this.#opSeqs.delete(oldest.value);
      }
    }
    return entry.next++;
  }

  /**
   * Put one op frame on the wire (the transport beneath `OpSession`).
   *
   * Op frames exist only in the kind dialect, so a legacy connection refuses here
   * instead of sending a shape its peer never promised to read.
   *
   * @internal
   */
  sendOpFrame(frame: WireOpFrame): void {
    if (this.dialect !== "kind") {
      throw new RpcError(
        "unsupported",
        "op",
        "the connection negotiated the legacy dialect; op frames require the `op` feature",
      );
    }
    const ws = this.#ws;
    if (!ws || ws.readyState !== "open") {
      throw new RpcError("transport", "op", "connection closed");
    }
    try {
      ws.send(JSON.stringify(frame));
    } catch (e) {
      // The socket was open when the frame was built but the send failed: the link
      // is gone even if `onClose` has not fired yet.
      this.#noteNetworkFailure();
      throw new RpcError("transport", "op", `Failed to send: ${e}`);
    }
  }

  /** Send one one-way event in the negotiated dialect (heartbeat, ping echoes). */
  #sendEvent(method: string, params?: unknown): void {
    const ws = this.#ws;
    if (!ws || ws.readyState !== "open") return;
    try {
      // The heartbeat is an outbound frame like any other: it is rendered by the
      // dialect, not hand-built. A hand-built notification on a kind connection is a
      // legacy frame the server counts as one (and a strict server rejects with
      // `missing_kind`), which would keep the migration metric from ever reaching
      // zero.
      ws.send(encodeEvent(this.dialect, method, params));
    } catch { /* closing */ }
  }

  #cleanupWs(ws: WsChannel, gen: number): void {
    // Channels own their listener sets; closing tears the socket and the
    // settled/generation guards make stale callbacks no-ops. A transport
    // whose close() throws must not escape the link-loss path before the
    // recovery ladder is armed (the SSE sibling is guarded for the same
    // reason).
    try { ws.close(); } catch { /* already closing */ }
    if (this.#ws !== ws) {
      // A SUPERSEDED attempt (its dial was orphaned by a newer ladder) must not
      // clear the live socket's dialect, heartbeat or in-flight calls: only the
      // current channel may take the shared state with it.
      return;
    }
    this.#ws = null;
    // The dialect belonged to this connection: a replacement dials undecided, and
    // "legacy" is the only safe assumption in between.
    this.#negotiated = null;
    this.#clearHeartbeat();
    this.#rejectAllPending("connection lost");
  }

  #sendOverWs<T>(method: string, params: unknown, timeoutMs: number): Promise<T> {
    // A UUID id in both dialects: a strict server refuses anything else on a kind
    // `call` (`-32600` `id_not_uuid`), and every JSON-RPC peer accepts a string id.
    const id = newCallId();
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new RpcError("timeout", method, `rpc call '${method}' timed out`));
      }, timeoutMs);

      this.#pending.set(id, { resolve: resolve as (v: unknown) => void, reject, timer, method });

      // Serialization is caller-side work, not link health. Keeping it out
      // of the send try prevents a circular/BigInt payload from closing a
      // healthy socket and entering the recovery ladder.
      let frame: string;
      try {
        frame = encodeCall(this.dialect, id, method, params);
      } catch (e) {
        this.#pending.delete(id);
        clearTimeout(timer);
        reject(new RpcError("transport", method, `Failed to serialize: ${e}`));
        return;
      }

      try {
        this.#ws!.send(frame);
      } catch (e) {
        this.#pending.delete(id);
        clearTimeout(timer);
        // The socket was open when the call started but the send failed:
        // the link is gone even if `onClose` has not fired yet.
        this.#noteNetworkFailure();
        reject(new RpcError("transport", method, `Failed to send: ${e}`));
      }
    }) as Promise<T>;
  }

  // ═══════════════════════════════════════════════════════════
  // Tier 2 — EventSource (SSE, single attempt)
  // ═══════════════════════════════════════════════════════════

  async #trySseOnce(timeoutMs: number): Promise<boolean> {
    return new Promise((resolve) => {
      const cleanPath = this.#rpcPath.split("?")[0];
      // Credential + scope ride the URL in the default `query` mode (the WS
      // URL's ?token= precedent): EventSource cannot set an Authorization
      // header, so without `?token=` the server cannot authenticate this GET
      // at all; `header` mode sends the Bearer through the transport instead.
      // The rpcPath's own query (every webui consumer passes
      // `?workspace=<id>`) is what scopes the stream to the caller's
      // workspace, so it must survive the join. The session id stays the
      // correlation key for the server-side session registry. Merged
      // through URLSearchParams for the same reason the WS join once
      // needed care: naive concatenation let the workspace value swallow
      // the next parameter (the server then read "X?token=Y" as one
      // workspace id and the tier never connected).
      const token = this.#getToken();
      const params = new URLSearchParams(
        this.#rpcPath.includes("?") ? this.#rpcPath.split("?")[1]! : "",
      );
      if (token && this.#wsAuth !== "header") params.set("token", token);
      params.set("session", this.#sessionId);
      const search = params.toString();
      const url =
        this.#baseUrl + cleanPath + "/events" + (search ? "?" + search : "");
      let settled = false;

      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        es.close();
        // Identity-guarded: an aborted attempt (e.g. an upgrade raced
        // away by a fresh ladder) must not null the WINNER a later
        // session installed — the close() above only kills its own
        // channel; nulling the shared slot orphaned the live one.
        if (this.#eventSource === es) this.#eventSource = null;
        resolve(false);
      }, timeoutMs);

      let es: SseChannel;
      try {
        es =
          this.#wsAuth === "header" && token
            ? this.#transport.openSse(url, headerCredential(token))
            : this.#transport.openSse(url);
        this.#eventSource = es;
      } catch {
        // openSse throws synchronously on hosts without an SSE bridge
        // (R2 on #451: the already-armed timer would later call
        // es.close() on undefined — clear it before falling through).
        settled = true;
        clearTimeout(timer);
        resolve(false);
        return;
      }

      const offOpen = es.onOpen?.(() => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(true);
      });
      void offOpen;

      const offError = es.onError(() => {
        if (!settled) {
          settled = true;
          clearTimeout(timer);
          es.close();
          // Identity-guarded — see the timeout path above.
          if (this.#eventSource === es) this.#eventSource = null;
          resolve(false);
          return;
        }
        // Established channel lost (server restart, proxy reset, network
        // drop). The attempt-phase path above only covers a failure before
        // adoption; without this branch a winning SSE left the client on a
        // stale green light with a dead notification lane — the same
        // "green but deaf" class the poll tier used to have. Re-enter the
        // ONE recovery loop rather than trusting the error's own retry.
        if (this.#disposed || this.#eventSource !== es || this.#tier !== "sse") return;
        try { es.close(); } catch { /* already closing */ }
        this.#eventSource = null;
        this.#scheduleRecovery();
      });
      void offError;

      const offEvent = es.onEvent((event: { event?: string; data: string; id?: string }) => {
        // A torn-down / superseded channel's queued event must not fan out:
        // the browser transport does not unbind on close().
        if (this.#disposed || this.#eventSource !== es) return;
        try {
          const data = JSON.parse(event.data);
          if (data.method && data.params !== undefined) {
            this.#notifHandlers.forEach((h) => h({ method: data.method, params: data.params }));
          }
          if (data.method === this.#hbProtocol.ackMethod) {
            this.#heartbeatHandlers.forEach((h) => h());
          }
        } catch { /* ignore */ }
      });
      void offEvent;
    });
  }

  // ═══════════════════════════════════════════════════════════
  // Tier 3 — HTTP POST probe (uses health endpoint)
  // ═══════════════════════════════════════════════════════════

  async #tryPollOnce(timeoutMs: number, liveness: boolean): Promise<number | null> {
    const startedAt = performance.now();
    try {
      // The liveness beat MUST NOT be answered from the HTTP cache: a
      // cached 200 would keep the light green through a real outage. The
      // connect-phase probe keeps the clean URL (server logs, proxies).
      const url = this.#baseUrl + "/api/health" + (liveness ? `?_=${Date.now()}` : "");
      const headers: Record<string, string> = {};
      const token = this.#getToken();
      if (token) headers["Authorization"] = `Bearer ${token}`;

      const resp = await this.#transport.request({
        url,
        method: "GET",
        headers,
        signal: AbortSignal.timeout(timeoutMs),
        credentials: "include",
      });

      // ANY HTTP status below 500 means the lane ANSWERED. A 4xx is the backend
      // refusing this particular GET (in the worst case `/api/health` is not
      // mounted on this deployment), which still proves a live HTTP server sits in
      // front of us; the old strict `!resp.ok` rule turned exactly that into a
      // permanent red light while every other RPC over the same lane kept
      // succeeding. A 5xx is the lane failing. A status below 200 (0 included) is
      // not a completed HTTP exchange at all, so it stays a failure.
      if (resp.status < 200 || resp.status >= 500) return null;
      // A 2xx from something that is not the backend (maintenance page,
      // intercepting proxy) is not a live poll lane. Validate the body on
      // BOTH phases: a lax connect probe plus a strict beat flaps forever
      // (connect through HTML, beat kills it 15s later, repeat). A 4xx/3xx
      // carries no contract about the body and needs no parsing.
      if (resp.status < 300) {
        try {
          const body = await resp.json();
          if (body === null || typeof body !== "object" || Array.isArray(body)) return null;
        } catch {
          return null;
        }
      }

      // The round trip is RETURNED, never adopted here: poll has no heartbeat, so
      // this GET is the only latency sample a poll connection ever contributes,
      // but which lane (if any) may adopt it is decided by the caller after its
      // own generation check - a losing poll probe must not classify a ws/sse
      // winner, and a beat that outlived its lane must not classify the next one.
      return Math.max(0, Math.round(performance.now() - startedAt));
    } catch {
      return null;
    }
  }

  // ═══════════════════════════════════════════════════════════
  // Tier 0 → 1 downgrade
  // ═══════════════════════════════════════════════════════════

  #downgradeToWs(): void {
    this.#tier = "ws";
    this.#teardownAll();
    this.#progressiveConnect();
  }

  // ═══════════════════════════════════════════════════════════
  // Anonymous health probe (probeOnly)
  // ═══════════════════════════════════════════════════════════

  async #probeHealthOnce(): Promise<void> {
    // A newer probe (or an explicit disconnect) supersedes this one: the
    // generation is checked after every await so a late reply can neither
    // resurrect `connected` nor overwrite a fresher verdict.
    const gen = ++this.#probeGen;
    // A probe is not a session: whatever a previous probe learned about the tiers
    // must not colour this verdict (a probe never degrades on its tier - only a
    // measured round trip can degrade it), and no previous RTT may leak into
    // this verdict's one-shot state event either.
    this.#pushTierLost = false;
    this.#latencyMs = null;
    // A probe announces that it is probing: up to 5 s of ws handshake plus 5 s
    // of HTTP fallback can pass before the verdict. Every probe start (the
    // connect, a tap on a red light, a resume edge) re-announces it, so the
    // pill never sits on a verdict the probe is already superseding.
    this.#setState("connecting");
    // Preferred: one long-connection attempt over the real transport path.
    // The server replies with a success ack and actively closes the socket,
    // so the probe validates the WS upgrade + roundtrip without holding an
    // anonymous connection open (no connection storm on login pages).
    // The handshake's round trip is the ONLY thing a probe contributes beyond the
    // verdict itself: it classifies quality - the lane that answered is reported
    // as the tier, but a probe never runs the race that degrades a poll winner.
    const wsRtt = await this.#probeWsOnce(5000);
    if (gen !== this.#probeGen || this.#disposed) return;
    if (wsRtt !== null) {
      this.#tier = "ws";
      // Measure BEFORE the state event: a probe is one-shot, so the event is
      // the only chance a state-listening host gets to see this RTT's quality.
      this.#noteLatency(wsRtt);
      this.#setState("connected", undefined, "ws");
      // The channel is torn down for good (a status bar only needs to know the
      // backend is reachable, and holding a connection open for anonymous
      // visitors would invite abuse) but the VERDICT STAYS: the light reads
      // reachability, not session life, so a probe never reports `disconnected`
      // for a backend that just answered.
      this.#disposed = true;
      this.#teardownAll();
      // #teardownAll drops the RTT with the channel it was measured on; the
      // handshake's quality must outlive the one-shot connection.
      this.#noteLatency(wsRtt);
      return;
    }
    // Fallback: the SAME HTTP health lane the poll tier rides, so a probe and a
    // live poll connection agree on what "reachable" means (any status below 500;
    // a 2xx body must be a JSON object).
    // The GET parks its round trip; it is adopted below only after the
    // generation guard, so a reply that lands after a disconnect() leaves no
    // measurement on a dead client.
    const probedRtt = await this.#tryPollOnce(5000, false);
    if (gen !== this.#probeGen || this.#disposed) return;
    if (probedRtt !== null) {
      const rtt = probedRtt;
      this.#tier = "poll";
      // Measure BEFORE the state event, exactly like the ws branch: a probe is
      // one-shot, so this event is the only chance a state-listening host gets
      // to see the fallback GET's quality (a slow health GET is a degraded
      // verdict, and the event used to say `unknown` while the getter said poor).
      if (rtt !== null) this.#noteLatency(rtt);
      this.#setState("connected", undefined, "poll");
      this.#disposed = true;
      this.#teardownAll();
      // #teardownAll drops the measurement with the (never held) channel; the
      // verdict's quality must outlive it.
      if (rtt !== null) this.#noteLatency(rtt);
      return;
    }
    // The event carries the same tier the getter would (the ladder's `failed`
    // event does the same), so a state-only consumer never has to ask.
    this.#setState("failed", undefined, this.#tier);
  }

  // ═══════════════════════════════════════════════════════════
  // Anonymous WS probe (single long-connection attempt)
  // ═══════════════════════════════════════════════════════════

  /** One anonymous WS handshake; resolves to its round trip in ms, or null.
   *  The latency is what the probe reports as quality; the tier it reports on
   *  its event is a fact (which lane answered), never a degraded verdict. */
  async #probeWsOnce(timeoutMs: number): Promise<number | null> {
    return new Promise((resolve) => {
      let ws: WsChannel | null = null;
      try {
        ws = this.#transport.openWs(this.#baseUrl.replace(/^http/, "ws") + this.#rpcPath);
      } catch {
        resolve(null);
        return;
      }
      let settled = false;
      let sentAt: number | null = null;
      // This handshake's own abort handle. It is cleared by IDENTITY only: a
      // stale socket's close event (queued when a newer probe's teardown closed
      // the previous one) must not disarm the newer probe's handle.
      const abortHandle = (): void => finish(null);
      const releaseAbort = (): void => {
        if (this.#probeAbort === abortHandle) this.#probeAbort = null;
      };
      const finish = (latencyMs: number | null): void => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        releaseAbort();
        try { ws?.close(); } catch { /* ignore */ }
        resolve(latencyMs);
      };
      const timer = setTimeout(() => finish(null), timeoutMs);
      // The host's teardown can land mid-handshake; without this handle the
      // probe kept its own 5 s timer and the half-open socket alive until
      // they expired on their own.
      this.#probeAbort = abortHandle;

      const offOpen = ws.onOpen?.(() => {
        try {
          // The probe is a call like any other: it is rendered in the wire-v1
          // shape with a uuid id, which every mode parses (strict requires
          // `kind`, dual/legacy tolerate it). A hand-built legacy frame would be
          // refused by a strict instance, and the probe would still report
          // reachable because it treats any inbound frame as success.
          sentAt = performance.now();
          ws?.send(encodeCall("kind", newCallId(), "system.probe", {}));
        } catch {
          finish(null);
        }
      });
      void offOpen;
      const offMessage = ws.onMessage((raw) => {
        // Only a reply envelope proves the transport works: a peer that pushes a
        // heartbeat or a session event first is healthy, so a non-reply frame is
        // ignored rather than read as a failure.
        if (parseReplyEnvelope(raw) !== null) {
          // A reply that somehow beats the send is a 0 ms round trip, not an
          // unknown one.
          finish(sentAt === null ? 0 : performance.now() - sentAt);
        }
      });
      void offMessage;
      const offError = ws.onError(() => finish(null));
      void offError;
      const offClose = ws.onClose(() => {
        clearTimeout(timer);
        releaseAbort();
        if (!settled) {
          settled = true;
          resolve(null);
        }
      });
      void offClose;
    });
  }

  // ═══════════════════════════════════════════════════════════
  // HTTP POST (used by all tiers)
  // ═══════════════════════════════════════════════════════════

  async #sendOverHttp<T>(method: string, params: unknown, timeoutMs: number, retried = false): Promise<T> {
    // Each of these needs connection state the one-shot POST does not have (a
    // fan-out lane, an op attachment, the handshake slot). Refusing here makes the
    // boundary explicit and spends no round trip on a request that cannot succeed.
    if (isWsOnlyMethod(method)) {
      throw new RpcError(
        "unsupported",
        method,
        `${method} needs a WebSocket connection; the HTTP transport carries plain calls only`,
      );
    }
    const url = this.#baseUrl + this.#rpcPath;
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);

    try {
      const headers: Record<string, string> = { "Content-Type": "application/json" };
      const token = this.#getToken();
      if (token) headers["Authorization"] = `Bearer ${token}`;
      headers["X-Session-Id"] = this.#sessionId;

      const resp = await this.#transport.request({
        url,
        method: "POST",
        headers,
        // The POST transport has no handshake, so it cannot know which shape the
        // server reads. It sends the wire-v1 shape: a strict server requires `kind`,
        // and dual/legacy servers parse it too (a legacy server answers in the legacy
        // shape, which the reader below accepts).
        body: JSON.stringify(callFrame(newCallId(), method, params)),
        signal: controller.signal,
        credentials: "include",
      });

      if (resp.status === 401) {
        if (this.#refreshToken && !retried) {
          const gen = this.#connectGen;
          const fresh = await this.#refreshToken();
          // A disconnect() or a newer attempt cycle superseded this call while
          // the token refresh was in flight: do not retry, do not fan out
          // authLost on a session that no longer exists.
          if (this.#disposed || this.#connectGen !== gen) {
            throw new RpcError("transport", method, "connection superseded while refreshing the token");
          }
          if (fresh) {
            return this.#sendOverHttp(method, params, timeoutMs, true);
          }
        }
        this.#authLostHandlers.forEach((h) => h());
        this.#onAuthLost?.();
        throw new RpcError("forbidden", method, "unauthorized");
      }

      if (!resp.ok) {
        throw new RpcError("transport", method, `HTTP ${resp.status}`);
      }

      const body = await resp.json() as any;
      // JSON-RPC responses are objects; a null/array/scalar body is a
      // malformed server reply, not link loss. Classify it explicitly so
      // the catch below cannot mistake a downstream TypeError for a
      // network failure.
      if (body === null || typeof body !== "object" || Array.isArray(body)) {
        throw new RpcError("transport", method, "malformed JSON-RPC response body");
      }
      if (body.error) {
        const msg: string = body.error.message || "unknown rpc error";
        // Same classification as the WS path: -32002/-32005 are chest's
        // authorization-denial codes; -32003 is generic upstream/internal.
        const kind: RpcErrorKind =
          body.error.code === -32002 || body.error.code === -32005 ? "forbidden" : "rpc";
        throw new RpcError(kind, method, msg, body.error.code, body.error.data);
      }
      return foldReply(body) as T;
    } catch (e) {
      if (e instanceof RpcError) throw e;
      if (
        (e instanceof DOMException && e.name === "AbortError") ||
        (e instanceof TransportError && (e.code === "aborted" || e.code === "timeout"))
      ) {
        // The transport maps fetch aborts onto TransportError (not a
        // DOMException) — classify both shapes as the same timeout this
        // client always reported (R2 on #451 caught the kind drift).
        throw new RpcError("timeout", method, `HTTP call '${method}' timed out`);
      }
      // Reaching here means the request transport rejected (fetch network
      // error / channel closed) rather than answering with an HTTP or
      // JSON-RPC error — the link itself is down. Surface it on the state
      // machine before rejecting the caller so hosts can show the
      // reconnecting light while the recovery ladder runs. A malformed
      // 200 body is a server bug, not link loss, so only the transport's
      // network-shaped codes count (the browser transport wraps a fetch
      // rejection as `network`; host-contract codes are not link verdicts).
      if (e instanceof TransportError && NETWORK_FAILURE_CODES.has(e.code)) {
        this.#noteNetworkFailure();
      }
      throw new RpcError("transport", method, String(e));
    } finally {
      clearTimeout(timer);
    }
  }

  // ═══════════════════════════════════════════════════════════
  // Heartbeat (WS only)
  // ═══════════════════════════════════════════════════════════

  /** Shared beat completion: latency bookkeeping + fan-out. */
  #completeHeartbeat(): void {
    this.#resetHeartbeatTimeout();
    if (this.#hbSentAt !== null) {
      this.#noteLatency(performance.now() - this.#hbSentAt);
      this.#hbSentAt = null;
      this.#emitLatency();
    }
    this.#heartbeatHandlers.forEach((h) => h());
  }

  #startHeartbeat(): void {
    this.#clearHeartbeat();
    this.#hbTimer = setInterval(() => {
      if (!this.#ws || this.#ws.readyState !== "open") return;
      if (this.#hbAckTimer) return;
      try {
        this.#hbSentAt = performance.now();
        if (this.#hbProtocol.mode === "request") {
          // Request mode: a JSON-RPC request whose id-correlated response
          // completes the beat (matched in the inbound reply router).
          const id = newCallId();
          this.#hbRequests.set(id, () => this.#completeHeartbeat());
          this.#ws.send(encodeCall(this.dialect, id, this.#hbProtocol.method));
        } else {
          // Rendered by the dialect: a kind connection beats with a kind `event`,
          // never with a bare notification (a strict server refuses the latter with
          // `missing_kind`).
          this.#sendEvent(this.#hbProtocol.method);
        }
        this.#hbAckTimer = setTimeout(() => {
          this.#hbAckTimer = null;
          this.#hbSentAt = null;
          this.#hbRequests.clear();
          if (this.#ws && this.#ws.readyState === "open") {
            this.#ws.close(4000, "heartbeat timeout");
          }
        }, this.#heartbeatTimeout);
      } catch { /* ignore */ }
    }, this.#heartbeatInterval);
  }

  /** Notify state handlers about a fresh latency measurement (partial event). */
  #emitLatency(): void {
    const latencyMs = this.#latencyMs;
    if (latencyMs === null) return;
    this.#stateHandlers.forEach((h) => h({
      state: this.#state,
      latencyMs,
      quality: qualityFromLatencyMs(latencyMs),
      degraded: this.#computeDegraded(),
      transportTier: this.#tier,
    }));
  }

  /** Record one measured round trip; the quality bucket follows from it. */
  #noteLatency(latencyMs: number): void {
    this.#latencyMs = Math.max(0, Math.round(latencyMs));
  }

  #resetHeartbeatTimeout(): void {
    if (this.#hbAckTimer) { clearTimeout(this.#hbAckTimer); this.#hbAckTimer = null; }
  }

  #clearHeartbeat(): void {
    if (this.#hbTimer) { clearInterval(this.#hbTimer); this.#hbTimer = null; }
    this.#resetHeartbeatTimeout();
    this.#hbRequests.clear();
  }

  // ═══════════════════════════════════════════════════════════
  // Teardown
  // ═══════════════════════════════════════════════════════════

  #teardownAll(): void {
    this.#cancelRecovery();
    this.#stopPollGuard();
    if (this.#pollUpgradeTimer) {
      clearTimeout(this.#pollUpgradeTimer);
      this.#pollUpgradeTimer = null;
    }
    this.#eventSource?.close();
    this.#eventSource = null;
    this.#clearHeartbeat();
    this.#latencyMs = null;
    this.#hbSentAt = null;
    // An in-flight one-shot probe belongs to the client being torn down.
    this.#probeAbort?.();
    this.#probeAbort = null;
    if (this.#probeResumeTimer) {
      clearTimeout(this.#probeResumeTimer);
      this.#probeResumeTimer = null;
    }

    if (this.#ws) {
      // Channel listeners die with the socket; nothing to null out.
      this.#ws.close();
      this.#ws = null;
    }
    this.#wsGen++;
    this.#negotiated = null;
    this.#rejectAllPending("disconnected");
  }

  /** Recovery loop for an established connection that dropped: surface
   *  `reconnecting` with a countdown, then re-enter the progressive
   *  rounds after an exponential backoff. Backoff resets on a successful
   *  reconnect (see the connected branch of #progressiveConnect). */
  #scheduleRecovery(): void {
    if (this.#disposed || this.#reconnectArmed) return;
    this.#reconnectArmed = true;
    this.#clearHeartbeat();
    this.#retryCount = MAX_RETRIES; // exhaust the "rounds" so a failure re-arms recovery, not the loop
    const jitter = Math.random() * this.#reconnectDelay * 0.5;
    const delay = this.#reconnectDelay + jitter;
    this.#reconnectDelay = Math.min(this.#reconnectDelay * 1.5, 30_000);
    let remaining = Math.ceil(delay / 1000);
    this.#setState("reconnecting", remaining);
    this.#reconnectTick = setInterval(() => {
      remaining -= 1;
      if (remaining >= 0 && !this.#disposed) {
        this.#setState("reconnecting", remaining);
      }
    }, 1_000);
    this.#reconnectTimer = setTimeout(() => {
      this.#clearRecoveryTick();
      this.#reconnectTimer = null;
      this.#reconnectArmed = false;
      if (!this.#disposed) {
        this.#fromRecovery = true;
        this.#progressiveConnect();
      }
    }, delay);
  }

  #clearRecoveryTick(): void {
    if (this.#reconnectTick !== null) {
      clearInterval(this.#reconnectTick);
      this.#reconnectTick = null;
    }
  }

  #cancelRecovery(): void {
    this.#reconnectArmed = false;
    this.#reconnectDelay = 1_000;
    this.#clearRecoveryTick();
    if (this.#reconnectTimer !== null) {
      clearTimeout(this.#reconnectTimer);
      this.#reconnectTimer = null;
    }
  }

  // ═══════════════════════════════════════════════════════════
  // Established-link liveness (poll tier + shared failure signal)
  // ═══════════════════════════════════════════════════════════

  /** A request failed at the NETWORK layer while the client believed it
   *  was connected. WS has its heartbeat and SSE has its channel error,
   *  but the poll tier has neither — and an HTTP fallback call can fail
   *  long before the next visibility resume. Enter the ONE recovery loop
   *  so hosts render the reconnecting light instead of a stale green.
   *  Server-side failures (non-2xx, JSON-RPC errors, call timeouts) are
   *  classified before this point and never reach here. */
  #noteNetworkFailure(): void {
    if (this.#disposed || this.#local) return;
    if (this.#state !== "connected") return;
    // The HTTP lane and the SSE lane share one server; a rejected request
    // means the notification channel is not trustworthy either. Close it
    // before the recovery ladder opens a fresh one (a stale channel would
    // otherwise be overwritten and leak).
    if (this.#eventSource) {
      try { this.#eventSource.close(); } catch { /* already closing */ }
      this.#eventSource = null;
    }
    // Same for a ws socket that is open-but-broken (a send just failed) or
    // still mid-handshake: drop it (and its pending calls) so the next
    // ladder starts clean instead of overwriting a live listener set.
    if (this.#ws) this.#cleanupWs(this.#ws, this.#wsGen);
    this.#scheduleRecovery();
  }

  /** Arm the poll-tier watchdog. Poll has no push channel and no
   *  heartbeat, so a health GET is the only proof the lane still works. */
  #startPollGuard(): void {
    if (this.#disposed || this.#probeOnly || this.#tier !== "poll") return;
    if (this.#pollGuardTimer !== null) return;
    this.#pollGuardGen += 1;
    this.#pollGuardTimer = setInterval(() => {
      void this.#checkPollLiveness();
    }, POLL_LIVENESS_INTERVAL_MS);
  }

  #stopPollGuard(): void {
    if (this.#pollGuardTimer !== null) {
      clearInterval(this.#pollGuardTimer);
      this.#pollGuardTimer = null;
    }
    this.#pollGuardInFlight = false;
    this.#pollGuardGen += 1;
  }

  /** One poll-tier health probe. A failure means the HTTP lane is gone;
   *  a success leaves the green light alone (no state churn per beat) but
   *  refreshes the lane's measurement - this GET is the only latency sample
   *  poll ever contributes. The measurement is adopted HERE, after the
   *  generation check, never inside the GET: a beat that was in flight while
   *  the lane upgraded to sse/ws or the host disconnected describes a lane
   *  that no longer exists, and stamping it on the new lane painted a healthy
   *  sse link poor for good (sse never measures).
   *
   *  When the beat moves the quality BUCKET, the same latency partial event
   *  the ws heartbeat emits carries the move, so a state-only consumer sees
   *  it; a beat that lands in the same bucket emits nothing (no churn). */
  async #checkPollLiveness(): Promise<void> {
    if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
    if (this.#pollGuardInFlight) return;
    this.#pollGuardInFlight = true;
    const gen = this.#pollGuardGen;
    try {
      const beatRtt = await this.#tryPollOnce(POLL_LIVENESS_TIMEOUT_MS, true);
      const healthy = beatRtt !== null;
      if (
        this.#pollGuardGen !== gen ||
        this.#disposed ||
        this.#tier !== "poll" ||
        this.#state !== "connected"
      ) {
        return;
      }
      if (!healthy) {
        this.#scheduleRecovery();
        return;
      }
      const before = qualityFromLatencyMs(this.#latencyMs);
      this.#noteLatency(beatRtt);
      if (qualityFromLatencyMs(this.#latencyMs) !== before) this.#emitLatency();
    } finally {
      if (this.#pollGuardGen === gen) this.#pollGuardInFlight = false;
    }
  }

  /**
   * The degraded verdict: the link is UP (`state === "connected"`) but not healthy.
   *
   * Exactly two causes, never a third: the latest measured round trip is `poor`, or
   * this connection sits on the poll fallback because a push tier was tried and lost
   * in the race that produced it. A probe never runs that race, so an anonymous
   * light is never degraded merely for riding poll; a probe's handshake RTT can
   * still make its quality `poor`, which is a measurement, not a tier verdict.
   */
  #computeDegraded(): boolean {
    if (this.#state !== "connected") return false;
    return this.quality === "poor" || (this.#tier === "poll" && this.#pushTierLost);
  }

  #setState(state: ConnectionState, retryIn?: number, transportTier?: string, attemptNumber?: number, countdown?: number): void {
    this.#state = state;
    // The poll tier's watchdog follows the ONE state machine: green starts
    // it, every non-connected state stops it (and the recovery loop owns
    // the next connect ladder). This is the only place it is armed, so a
    // missed call site cannot leave an interval behind.
    if (state === "connected") {
      if (this.#tier === "poll") this.#startPollGuard();
      else this.#stopPollGuard();
    } else {
      this.#stopPollGuard();
    }
    this.#stateHandlers.forEach((h) => h({
      state,
      retryIn,
      retryCount: MAX_RETRIES - this.#retryCount >= 0 ? this.#retryCount : undefined,
      maxRetries: MAX_RETRIES,
      transportTier,
      attemptNumber,
      countdown,
      // Every state event carries the snapshot the host would get from the getters,
      // so a consumer that only listens for state changes still sees quality move.
      quality: qualityFromLatencyMs(this.#latencyMs),
      degraded: this.#computeDegraded(),
      // The measurement the two verdicts above were derived from, so a
      // state-only consumer can show the same latency chip the getters would.
      latencyMs: this.#latencyMs === null ? undefined : this.#latencyMs,
    }));
  }

  #rejectAllPending(reason: string): void {
    for (const [, entry] of this.#pending) {
      clearTimeout(entry.timer);
      entry.reject(new RpcError("transport", entry.method, reason));
    }
    this.#pending.clear();
  }
}

/// Parse one inbound text frame as a reply envelope, or `null`.
///
/// The probe treats "any traffic" as reachable, which a refusal also is: this
/// narrows it to a frame that actually answers the probe call.
function parseReplyEnvelope(raw: unknown): Record<string, unknown> | null {
  const text = typeof raw === "string" ? raw : null;
  if (text === null) return null;
  try {
    const value = JSON.parse(text) as Record<string, unknown>;
    if (value === null || typeof value !== "object") return null;
    const isReply = value.kind === "reply" || (value.kind === undefined && (value.result !== undefined || value.error !== undefined));
    return isReply ? value : null;
  } catch {
    return null;
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

/**
 * A canonical lowercase hyphenated UUID v4 — the only id shape a kind `call`
 * accepts (a strict server answers `-32600` `id_not_uuid` otherwise).
 *
 * `crypto.randomUUID` only exists in secure contexts (https or localhost); a
 * plain-http deployment must still get the canonical shape, so the fallback builds
 * one from `Math.random` instead of throwing at the first call.
 */
export function newCallId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  const hex = "0123456789abcdef";
  let out = "";
  for (let i = 0; i < 32; i++) {
    const random = Math.floor(Math.random() * 16);
    // Version 4 at the 13th hex digit, variant 8..b at the 17th — the two fields a
    // UUID parser checks.
    if (i === 12) out += "4";
    else if (i === 16) out += hex[(random & 0x3) | 0x8];
    else out += hex[random];
    if (i === 7 || i === 11 || i === 15 || i === 19) out += "-";
  }
  return out;
}

/** The frame class of a legacy shape (a frame with no `kind` member). */
function inferKind(frame: Record<string, unknown>): "op" | "event" | "reply" | null {
  if (typeof frame.op_id === "string" && typeof frame.phase === "string") return "op";
  if (typeof frame.method === "string" && frame.id === undefined) return "event";
  if (frame.id !== undefined) return "reply";
  return null;
}

/** Read a wire `error` object into the shape `lastRefusal` keeps. */
function asWireError(value: unknown): { code: number; message: string; data?: unknown } | null {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return null;
  const object = value as Record<string, unknown>;
  if (typeof object.code !== "number") return null;
  return {
    code: object.code,
    message: typeof object.message === "string" ? object.message : "",
    data: object.data,
  };
}

/**
 * The built-in methods whose answers carry `op_id` + `expires_in` without being an
 * acceptance.
 *
 * `op.status` / `ops.result` / the cancel and attach methods all echo the handle, so
 * a shape test would misread every one of them as a fresh long task.
 */
function isOpControlMethod(method: string): boolean {
  return (
    method === "ops.result" ||
    method === "ops.cancel" ||
    method === "op.status" ||
    method === "op.cancel" ||
    method === "op.attach" ||
    method === "op.detach"
  );
}

/**
 * Fold a kind `reply` into the result shape callers already read.
 *
 * A wire-v1 acceptance carries its handle at the frame level (`kind: "reply"`,
 * `op_id`, `expires_in`), while the legacy shape puts it in `result`. The POST
 * transport has no session to route a frame to, so it presents both as `result` —
 * which is what every existing caller expects, and a strict instance refuses a
 * request without `kind` in the first place.
 */
function foldReply(body: Record<string, unknown>): unknown {
  if (body.kind !== "reply") return body.result;
  if (typeof body.op_id === "string" && body.op_id !== "") {
    const accepted = OpAccepted.parse(body, "");
    return accepted ? OpAccepted.toValue(accepted) : null;
  }
  return body.result;
}

/**
 * Session id for the RPC client. `crypto.randomUUID()` only exists in secure
 * contexts (https or localhost); plain-http deployments would crash at
 * startup, so fall back to a local random id there.
 */
function randomSessionId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `sess-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 12)}`;
}
