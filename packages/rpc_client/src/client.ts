import {
  createBrowserTransport,
  TransportError,
  type SseChannel,
  type Transport,
  type WsChannel,
} from "@celestia-island/tairitsu-transport";

export type ConnectionState =
  | "connected"
  | "disconnected"
  | "connecting"
  | "reconnecting"
  | "failed";

export interface ConnectionStateEvent {
  state: ConnectionState;
  retryIn?: number;
  retryCount?: number;
  maxRetries?: number;
  transportTier?: string;
  attemptNumber?: number;
  countdown?: number;
  /** Round-trip time of the latest heartbeat, in milliseconds (ws tier only). */
  latencyMs?: number;
}

export type RpcErrorKind =
  | "transport"
  | "timeout"
  | "forbidden"
  | "rpc";

export class RpcError extends Error {
  readonly kind: RpcErrorKind;
  readonly method: string;
  /**
   * The JSON-RPC error code from the wire envelope, when the server sent
   * one (-32002 authz denial, -32001 not-found gate, -32032 rate limit,
   * ...). Absent for transport/timeout failures that never produced an
   * envelope. Consumers branch on `kind` first; this field is the
   * machine-readable half of the failure — the message string is prose
   * and only the desktop gateway prefixes the code into it, so web-side
   * string-matching on messages is structurally blind (the reason this
   * field exists — see chest ledger L67).
   */
  readonly code?: number;
  constructor(kind: RpcErrorKind, method: string, message: string, code?: number) {
    super(message);
    this.name = "RpcError";
    this.kind = kind;
    this.method = method;
    this.code = code;
  }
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
   * Probe-only mode: without a token the client performs a single anonymous
   * `/api/health` handshake, reports `connected` once it succeeds, then
   * immediately tears the connection down. Used by status bars to show
   * backend health for anonymous visitors without holding a long-lived
   * connection (abuse prevention).
   */
  probeOnly?: boolean;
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

export class RpcClient {
  readonly #baseUrl: string;
  readonly #rpcPath: string;
  readonly #getToken: () => string | null;
  readonly #onAuthLost?: () => void;
  readonly #refreshToken?: () => Promise<string | null>;
  readonly #transport: Transport;
  readonly #heartbeatInterval: number;
  readonly #heartbeatTimeout: number;
  readonly #callTimeoutMs: number;
  readonly #pollIntervalMs: number;

  #ws: WsChannel | null = null;
  #wsGen = 0;
  #idCounter = 0;
  #pending = new Map<string, PendingCall>();
  #disposed = false;

  #sessionId: string;
  #eventSource: SseChannel | null = null;

  #tier: TransportTier = "ws";
  readonly #local: boolean;

  #hbTimer: ReturnType<typeof setInterval> | null = null;
  #hbAckTimer: ReturnType<typeof setTimeout> | null = null;
  #hbSentAt: number | null = null;
  #latencyMs: number | null = null;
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
  /** Last measured heartbeat round-trip time (ws tier only); null when unknown. */
  get latencyMs(): number | null { return this.#latencyMs; }

  constructor(opts: RpcClientOpts) {
    this.#baseUrl = opts.baseUrl.replace(/\/+$/, "");
    this.#rpcPath = opts.rpcPath ?? "/api/rpc";
    this.#getToken = opts.getToken;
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
    this.#local = opts.local ?? isLocalhost(this.#baseUrl);
    this.#probeOnly = opts.probeOnly ?? false;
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
    this.#cancelRecovery();
    this.#teardownAll();
    this.#unbindResumeTriggers();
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
    return !this.#disposed || this.#probeOnly;
  }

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
    // A real drop must not park on a bare `reconnecting` label: enter the
    // SAME link-loss path used by failed requests. That path closes the
    // now untrustworthy channels (a real EventSource would otherwise keep
    // reconnecting and delivering into the old handler set), rejects their
    // pending calls and arms the recovery loop. (While `connecting` the
    // ladder is already running; the light is already yellow and must not
    // be restarted underneath it.)
    if (this.#state === "connected") this.#noteNetworkFailure();
  };

  #onResumeTrigger(): void {
    if (!this.#revivable) return;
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
          this.#setState("connected", undefined, "ws");
          return;
        }
        if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
        if (await this.#trySseOnce(UPGRADE_ATTEMPT_TIMEOUT_MS)) {
          if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
          this.#tier = "sse";
          if (this.#ws) this.#cleanupWs(this.#ws, this.#wsGen);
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
    this.#tier = "poll";
    for (let round = 0; round < MAX_RETRIES; round++) {
      if (this.#disposed) return;
      const timeoutMs = ATTEMPT_TIMEOUTS[round];
      const roundNum = round + 1;
      this.#retryCount = roundNum;

      this.#setState("connecting", undefined, undefined, roundNum, Math.ceil(timeoutMs / 1000));

      let remaining = Math.ceil(timeoutMs / 1000);
      const countdownTimer = setInterval(() => {
        remaining--;
        if (remaining >= 0) {
          this.#stateHandlers.forEach((h) =>
            h({
              state: "connecting",
              attemptNumber: roundNum,
              countdown: remaining,
              retryCount: roundNum,
              maxRetries: MAX_RETRIES,
            })
          );
        }
      }, 1000);

      const tier = await this.#raceTransports(timeoutMs);
      clearInterval(countdownTimer);

      if (tier) {
        this.#tier = tier;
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

  /** Try ws, sse, poll in parallel. Return highest-priority tier that succeeded.
   *  Always waits the full timeout so the countdown is visible. */
  async #raceTransports(timeoutMs: number): Promise<TransportTier | null> {
    const results = await Promise.allSettled([
      this.#tryWsOnce(timeoutMs).then((ok) => ({ tier: "ws" as TransportTier, ok })),
      this.#trySseOnce(timeoutMs).then((ok) => ({ tier: "sse" as TransportTier, ok })),
      this.#tryPollOnce(timeoutMs).then((ok) => ({ tier: "poll" as TransportTier, ok })),
      // Sentinel keeps the settled-result type homogeneous ({ tier, ok }) so
      // `r.value.ok` below is well-typed; its value is never read.
      sleep(timeoutMs).then(() => ({ tier: null, ok: false })),
    ]);

    const priority: TransportTier[] = ["ws", "sse", "poll"];
    for (const tier of priority) {
      const r = results[priority.indexOf(tier)];
      if (r.status === "fulfilled" && r.value.ok) {
        return tier;
      }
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

      // Join the query correctly: rpcPath may already carry a query
      // string (e.g. "?workspace=<id>" — every webui consumer passes
      // one). Appending "?token=" to such a path produced
      // "/api/rpc?workspace=X?token=Y": the server read the token as
      // part of the workspace value, the upgrade failed with 401, and
      // the WS tier never connected at all.
      const tokenJoin = this.#rpcPath.includes("?") ? "&token=" : "?token=";
      const wsUrl =
        this.#baseUrl.replace(/^http/, "ws") +
        this.#rpcPath +
        tokenJoin +
        encodeURIComponent(token);
      const gen = ++this.#wsGen;
      // Every primitive rides the injected transport (browser default =
      // window APIs through the receiver-safe contract; desktop shells
      // inject their host bridge). binaryType is the channel's concern.
      const ws = this.#transport.openWs(wsUrl);
      this.#ws = ws;
      let settled = false;

      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        this.#cleanupWs(ws, gen);
        resolve(false);
      }, timeoutMs);

      const offOpen = ws.onOpen?.(() => {
        if (settled || this.#wsGen !== gen) return;
        settled = true;
        clearTimeout(timer);
        resolve(true);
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

        let parsed: any;
        try { parsed = JSON.parse(data); } catch { return; }

        // Upstreams may answer unknown methods with a literal `null`
        // body (JSON.parse("null") → null). Reading `.method` off it
        // throws, and the uncaught TypeError is treated as a boot
        // failure by the shell's pre-boot error landing, freezing the
        // whole page behind a full-screen overlay. Only JSON objects carry
        // JSON-RPC semantics — drop everything else (null, scalars,
        // arrays) without touching `.method`/`.id`.
        if (typeof parsed !== "object" || parsed === null) return;

        if (parsed.method === this.#hbProtocol.ackMethod) {
          this.#completeHeartbeat();
          return;
        }

        if (parsed.method && parsed.id === undefined) {
          // Server-initiated ping → echo the configured reply (if any)
          // BEFORE fanning the notification out, so idle timers on the
          // server side are satisfied even if a consumer throws.
          const echo = this.#hbProtocol.serverPings.get(parsed.method);
          if (echo !== undefined) {
            try { ws.send(JSON.stringify({ jsonrpc: "2.0", method: echo })); } catch { /* closing */ }
          }
          this.#notifHandlers.forEach((h) => h({ method: parsed.method, params: parsed.params }));
          return;
        }

        if (parsed.id !== undefined) {
          // Request-mode heartbeat completion (id-correlated response).
          const hbDone = this.#hbRequests.get(String(parsed.id));
          if (hbDone) {
            this.#hbRequests.delete(String(parsed.id));
            hbDone();
            return;
          }
        }

        if (parsed.id !== undefined) {
          const id = String(parsed.id);
          const entry = this.#pending.get(id);
          if (entry) {
            this.#pending.delete(id);
            clearTimeout(entry.timer);
            if (parsed.error) {
              const msg: string = parsed.error.message || "unknown rpc error";
              // Authorization denials only: -32002 is chest's dedicated
              // admin/workspace-role gate code, -32005 its platform-proxy
              // grant gate. -32003 is chest's GENERIC internal/upstream
              // error code — classifying it as "forbidden" (the old
              // mapping) made upstream faults render as permission
              // problems in every consumer webui.
              const kind: RpcErrorKind =
                parsed.error.code === -32002 || parsed.error.code === -32005 ? "forbidden" : "rpc";
              entry.reject(new RpcError(kind, entry.method, msg, parsed.error.code));
            } else {
              entry.resolve(parsed.result);
            }
          }
        }
      });
    });
  }

  #cleanupWs(ws: WsChannel, gen: number): void {
    // Channels own their listener sets; closing tears the socket and the
    // settled/generation guards make stale callbacks no-ops. A transport
    // whose close() throws must not escape the link-loss path before the
    // recovery ladder is armed (the SSE sibling is guarded for the same
    // reason).
    try { ws.close(); } catch { /* already closing */ }
    if (this.#ws === ws) this.#ws = null;
    this.#clearHeartbeat();
    this.#rejectAllPending("connection lost");
  }

  #sendOverWs<T>(method: string, params: unknown, timeoutMs: number): Promise<T> {
    const id = `rpc-${(++this.#idCounter).toString(36)}`;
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
        frame = JSON.stringify({ jsonrpc: "2.0", id, method, params: params ?? undefined });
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
      // Credential + scope ride the URL (the WS URL's ?token= precedent):
      // EventSource cannot set an Authorization header, so without
      // `?token=` the server cannot authenticate this GET at all; and the
      // rpcPath's own query (every webui consumer passes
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
      if (token) params.set("token", token);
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
        es = this.#transport.openSse(url);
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

  async #tryPollOnce(timeoutMs: number, liveness = false): Promise<boolean> {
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

      if (!resp.ok) return false;
      // A 200 from something that is not the backend (maintenance page,
      // intercepting proxy) is not a live poll lane. Validate the body on
      // BOTH phases: a lax connect probe plus a strict beat flaps forever
      // (connect through HTML, beat kills it 15s later, repeat).
      try {
        const body = await resp.json();
        if (body === null || typeof body !== "object" || Array.isArray(body)) return false;
      } catch {
        return false;
      }

      return true;
    } catch {
      return false;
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
    // Preferred: one long-connection attempt over the real transport path.
    // The server replies with a success ack and actively closes the socket,
    // so the probe validates the WS upgrade + roundtrip without holding an
    // anonymous connection open (no connection storm on login pages).
    if (await this.#probeWsOnce(5000)) {
      this.#tier = "ws";
      this.#setState("connected");
      this.#disposed = true;
      this.#teardownAll();
      this.#setState("disconnected");
      return;
    }
    // Fallback: plain HTTP GET on the health endpoint.
    try {
      const url = this.#baseUrl + "/api/health";
      const resp = await this.#transport.request({
        url,
        method: "GET",
        credentials: "include",
        signal: AbortSignal.timeout(5000),
      });
      if (!resp.ok) {
        this.#setState("failed");
        return;
      }
      this.#tier = "poll";
      this.#setState("connected");
      // Handshake succeeded — tear down immediately. The status bar only
      // needs to know the backend is reachable; keeping a connection open
      // for anonymous visitors would invite abuse.
      this.#disposed = true;
      this.#teardownAll();
      this.#setState("disconnected");
    } catch {
      this.#setState("failed");
    }
  }

  // ═══════════════════════════════════════════════════════════
  // Anonymous WS probe (single long-connection attempt)
  // ═══════════════════════════════════════════════════════════

  async #probeWsOnce(timeoutMs: number): Promise<boolean> {
    return new Promise((resolve) => {
      let ws: WsChannel | null = null;
      try {
        ws = this.#transport.openWs(this.#baseUrl.replace(/^http/, "ws") + this.#rpcPath);
      } catch {
        resolve(false);
        return;
      }
      let settled = false;
      const finish = (ok: boolean): void => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        try { ws?.close(); } catch { /* ignore */ }
        resolve(ok);
      };
      const timer = setTimeout(() => finish(false), timeoutMs);

      const offOpen = ws.onOpen?.(() => {
        try {
          ws?.send(
            JSON.stringify({
              jsonrpc: "2.0",
              id: "probe",
              method: "system.probe",
              params: {},
            }),
          );
        } catch {
          finish(false);
        }
      });
      void offOpen;
      const offMessage = ws.onMessage(() => finish(true));
      void offMessage;
      const offError = ws.onError(() => finish(false));
      void offError;
      const offClose = ws.onClose(() => {
        clearTimeout(timer);
        if (!settled) resolve(false);
      });
      void offClose;
    });
  }

  // ═══════════════════════════════════════════════════════════
  // HTTP POST (used by all tiers)
  // ═══════════════════════════════════════════════════════════

  async #sendOverHttp<T>(method: string, params: unknown, timeoutMs: number, retried = false): Promise<T> {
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
        body: JSON.stringify({ jsonrpc: "2.0", id: "http-" + (++this.#idCounter).toString(36), method, params }),
        signal: controller.signal,
        credentials: "include",
      });

      if (resp.status === 401) {
        if (this.#refreshToken && !retried) {
          const fresh = await this.#refreshToken();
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
        throw new RpcError(kind, method, msg, body.error.code);
      }
      return body.result as T;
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
      this.#latencyMs = Math.max(0, Math.round(performance.now() - this.#hbSentAt));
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
          // completes the beat (matched in the WS onmessage handler).
          const id = `hb-${(++this.#idCounter).toString(36)}`;
          this.#hbRequests.set(id, () => this.#completeHeartbeat());
          this.#ws.send(JSON.stringify({ jsonrpc: "2.0", method: this.#hbProtocol.method, id }));
        } else {
          this.#ws.send(JSON.stringify({ jsonrpc: "2.0", method: this.#hbProtocol.method }));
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
      transportTier: this.#tier,
    }));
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

    if (this.#ws) {
      // Channel listeners die with the socket; nothing to null out.
      this.#ws.close();
      this.#ws = null;
    }
    this.#wsGen++;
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
   *  a success leaves the green light alone (no state churn per beat). */
  async #checkPollLiveness(): Promise<void> {
    if (this.#disposed || this.#tier !== "poll" || this.#state !== "connected") return;
    if (this.#pollGuardInFlight) return;
    this.#pollGuardInFlight = true;
    const gen = this.#pollGuardGen;
    try {
      const healthy = await this.#tryPollOnce(POLL_LIVENESS_TIMEOUT_MS, true);
      if (
        !healthy &&
        this.#pollGuardGen === gen &&
        !this.#disposed &&
        this.#tier === "poll" &&
        this.#state === "connected"
      ) {
        this.#scheduleRecovery();
      }
    } finally {
      if (this.#pollGuardGen === gen) this.#pollGuardInFlight = false;
    }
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

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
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
