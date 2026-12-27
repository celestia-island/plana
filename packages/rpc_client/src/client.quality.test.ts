import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  TransportError,
  type SseChannel,
  type Transport,
  type TransportResponse,
  type WsChannel,
  type WsCloseInfo,
  type WsReadyState,
} from "@celestia-island/tairitsu-transport";
import { qualityFromLatencyMs, RpcClient, type ConnectionStateEvent } from "./client.js";

/**
 * Connection quality and the degraded link verdict.
 *
 * These pin the three inputs of the verdict:
 *
 *  - `qualityFromLatencyMs` buckets one measurement on the shared thresholds
 *    (hikari mirrors the same literals for hosts that only carry a latency);
 *  - a ws heartbeat RTT sets the quality, and the latency partial event carries
 *    quality + degraded;
 *  - the poll lane counts ANY status below 500 as "the lane answered" (a 4xx is
 *    a live server refusing this GET; a 5xx is the lane failing), which is what
 *    stops a working deployment from rendering a red light;
 *  - degraded means connected AND (poor quality OR a poll winner whose pushing
 *    tiers were tried and lost) — never a down link, never a healthy ws;
 *  - a probe-only client keeps its `connected` verdict after the one-shot
 *    handshake and never degrades on its tier.
 */

function jsonResponse(status: number, body: unknown): TransportResponse {
  const text = JSON.stringify(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: "",
    headers: new Headers({ "content-type": "application/json" }),
    text: async () => text,
    json: async <T = unknown>() => body as T,
  };
}

function healthOk(): TransportResponse {
  return jsonResponse(200, { status: "ok" });
}

/** A 2xx that is not the backend: an HTML maintenance / SPA interstitial. */
function htmlResponse(): TransportResponse {
  return {
    ok: true,
    status: 200,
    statusText: "",
    headers: new Headers({ "content-type": "text/html" }),
    text: async () => "<!doctype html><html><body>maintenance</body></html>",
    json: async () => {
      throw new SyntaxError("Unexpected token '<'");
    },
  };
}

/**
 * A ws channel that connects immediately and answers the client's heartbeats
 * after `ackDelayMs` (fake-clock milliseconds, so the measured RTT is exact).
 */
class HeartbeatWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  ackDelayMs = 0;
  readonly sent: string[] = [];
  #deliver: ((data: string) => void) | null = null;

  send(frame: string): void {
    this.sent.push(frame);
    let method: string | undefined;
    try {
      method = (JSON.parse(frame) as { method?: string }).method;
    } catch {
      return;
    }
    if (method !== "Base.Heartbeat") return;
    setTimeout(() => {
      this.#deliver?.(JSON.stringify({ jsonrpc: "2.0", method: "Base.HeartbeatAck" }));
    }, this.ackDelayMs);
  }

  close(): void {
    this.readyState = "closed";
  }

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }

  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.#deliver = (text) => cb(text);
    return () => { this.#deliver = null; };
  }

  onClose(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }
}

/** A ws channel that answers the anonymous probe call after `replyDelayMs`. */
class ProbeWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  replyDelayMs = 0;
  readonly sent: string[] = [];
  #deliver: ((data: string) => void) | null = null;

  send(frame: string): void {
    this.sent.push(frame);
    const parsed = JSON.parse(frame) as { id?: string; method?: string };
    if (parsed.method !== "system.probe") return;
    setTimeout(() => {
      this.#deliver?.(JSON.stringify({ jsonrpc: "2.0", kind: "reply", id: parsed.id, result: { ok: true } }));
    }, this.replyDelayMs);
  }

  close(): void {
    this.readyState = "closed";
  }

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }

  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.#deliver = (text) => cb(text);
    return () => { this.#deliver = null; };
  }

  onClose(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }
}

/** An SSE channel that opens immediately — a healthy push lane. */
class OpenSseChannel implements SseChannel {
  readyState: "open" | "closed" = "open";

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }

  onEvent(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }

  close(): void {
    this.readyState = "closed";
  }
}

type RequestHandler = (req: { url: string; method?: string }) => Promise<TransportResponse>;

function makeTransport(opts: {
  request: RequestHandler;
  sse?: SseChannel | (() => SseChannel);
  ws?: WsChannel | (() => WsChannel);
}): Transport {
  return {
    request: opts.request,
    openWs: () => {
      if (!opts.ws) throw new Error("test: ws unavailable");
      return typeof opts.ws === "function" ? opts.ws() : opts.ws;
    },
    openSse: () => {
      if (!opts.sse) throw new Error("test: sse unavailable");
      return typeof opts.sse === "function" ? opts.sse() : opts.sse;
    },
  };
}

async function settleConnect(): Promise<void> {
  // #raceTransports always waits the round's full timeout (1s) even when
  // every tier has already answered, so the fake clock must cross it.
  await vi.advanceTimersByTimeAsync(1_000);
}

/** Drain the promise chain a one-shot probe runs on (it awaits, never timers). */
async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 10; i++) await Promise.resolve();
}

/** The minimal browser lifecycle surface the client binds its resume edges to
 *  (a sibling of the liveness suite's stubPageLifecycle). */
function stubLifecycle(): Record<string, () => void> {
  const listeners: Record<string, () => void> = {};
  vi.stubGlobal("window", {
    addEventListener: (type: string, cb: () => void) => {
      listeners[type] = cb;
    },
    removeEventListener: (type: string) => {
      delete listeners[type];
    },
  });
  vi.stubGlobal("document", {
    visibilityState: "visible",
    addEventListener: () => {},
    removeEventListener: () => {},
  });
  return listeners;
}

describe("qualityFromLatencyMs", () => {
  it("buckets a measurement on the shared thresholds", () => {
    expect(qualityFromLatencyMs(0)).toBe("excellent");
    expect(qualityFromLatencyMs(120)).toBe("excellent");
    expect(qualityFromLatencyMs(121)).toBe("good");
    expect(qualityFromLatencyMs(350)).toBe("good");
    expect(qualityFromLatencyMs(351)).toBe("fair");
    expect(qualityFromLatencyMs(900)).toBe("fair");
    expect(qualityFromLatencyMs(901)).toBe("poor");
    expect(qualityFromLatencyMs(9_999)).toBe("poor");
  });

  it("answers unknown for a missing, non-finite or negative measurement", () => {
    expect(qualityFromLatencyMs(null)).toBe("unknown");
    expect(qualityFromLatencyMs(undefined)).toBe("unknown");
    expect(qualityFromLatencyMs(Number.NaN)).toBe("unknown");
    expect(qualityFromLatencyMs(Number.POSITIVE_INFINITY)).toBe("unknown");
    expect(qualityFromLatencyMs(-1)).toBe("unknown");
  });
});

describe("ws heartbeat quality", () => {
  beforeEach(() => {
    // `performance` is faked so a measured RTT is the delay the test chose rather
    // than however long the process took between two callbacks.
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("classifies the heartbeat round trip and carries it on the latency event", async () => {
    const ws = new HeartbeatWsChannel();
    ws.ackDelayMs = 150;
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected on the ws tier");
      },
      ws,
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    // Nothing measured yet: "not measured" must not read as "fast".
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);

    await vi.advanceTimersByTimeAsync(20);   // the first heartbeat goes out
    await vi.advanceTimersByTimeAsync(150);  // and its ack comes back

    expect(client.latencyMs).toBe(150);
    expect(client.quality).toBe("good");
    // A healthy ws winner is never degraded, even though the losing sse tier
    // failed in the same race: the verdict follows the WINNING lane.
    expect(client.degraded).toBe(false);
    const partial = events[events.length - 1]!;
    expect(partial).toMatchObject({
      state: "connected",
      latencyMs: 150,
      quality: "good",
      degraded: false,
      transportTier: "ws",
    });
    await client.disconnect();
  });

  it("turns a slow heartbeat into poor quality and a degraded link, then recovers", async () => {
    const ws = new HeartbeatWsChannel();
    ws.ackDelayMs = 950;
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected on the ws tier");
      },
      ws,
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();

    await vi.advanceTimersByTimeAsync(20);   // first heartbeat
    await vi.advanceTimersByTimeAsync(950);  // 950 ms later its ack lands

    expect(client.latencyMs).toBe(950);
    expect(client.quality).toBe("poor");
    expect(client.degraded).toBe(true);
    expect(events[events.length - 1]).toMatchObject({ quality: "poor", degraded: true });

    // The link is fine again on the next beat: quality and the verdict clear.
    ws.ackDelayMs = 20;
    await vi.advanceTimersByTimeAsync(1_000);
    expect(client.quality).toBe("excellent");
    expect(client.degraded).toBe(false);
    await client.disconnect();
  });
});

describe("poll lane reachability", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("counts a 4xx health answer as a live poll lane and degrades the fallback", async () => {
    const healthUrls: string[] = [];
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) {
          healthUrls.push(req.url);
          // A live backend that simply does not mount the health route.
          return jsonResponse(404, { error: "no such route" });
        }
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    // The round trip was measured, so the lane reports a quality instead of
    // claiming ignorance about a lane it just used.
    expect(client.quality).not.toBe("unknown");
    // ws + sse were tried and lost: the fallback is alive but degraded.
    expect(client.degraded).toBe(true);
    const connected = events.find((e) => e.state === "connected");
    expect(connected).toMatchObject({ state: "connected", transportTier: "poll", degraded: true });
    expect(connected?.quality).not.toBe("unknown");

    // The periodic liveness beat must keep the same verdict: a 404 is not a drop.
    await vi.advanceTimersByTimeAsync(15_000);
    expect(healthUrls.some((url) => url.includes("?_="))).toBe(true);
    expect(client.state).toBe("connected");
    expect(client.degraded).toBe(true);
    await client.disconnect();
  });

  it("does not treat a 5xx health answer as a live poll lane", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) return jsonResponse(503, { error: "down" });
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const states: string[] = [];
    client.on("state", (e) => states.push(e.state));
    client.connect();
    // Three progressive rounds: 1s + 3s + 5s.
    await vi.advanceTimersByTimeAsync(10_000);

    expect(states).not.toContain("connected");
    expect(client.state).toBe("failed");
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
    await client.disconnect();
  });

  it("does not adopt a 2xx whose body is not a JSON object", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) return htmlResponse();
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const states: string[] = [];
    client.on("state", (e) => states.push(e.state));
    client.connect();
    await vi.advanceTimersByTimeAsync(10_000);

    expect(states).not.toContain("connected");
    expect(client.state).toBe("failed");
    await client.disconnect();
  });
});

describe("degraded verdict by winning tier", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  /** Connect one client over the given transport and settle the first race. */
  async function connectWith(transport: Transport): Promise<{
    client: RpcClient;
    events: ConnectionStateEvent[];
  }> {
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    return { client, events };
  }

  it("does not degrade a ws winner when the sse attempt failed", async () => {
    const { client, events } = await connectWith(
      makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        // Opens at once; no heartbeat lands inside this window, so quality stays
        // unmeasured. No sse bridge: that attempt fails in the same race.
        ws: new HeartbeatWsChannel(),
      }),
    );

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
    expect(events.find((e) => e.state === "connected")).toMatchObject({
      state: "connected",
      transportTier: "ws",
      degraded: false,
    });
    await client.disconnect();
  });

  it("does not degrade an sse winner when the ws attempt failed", async () => {
    const { client, events } = await connectWith(
      makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        // The ws attempt fails, but SSE is a PUSH lane: it delivers notifications,
        // so this connection is healthy and must not inherit the poll verdict just
        // because a lower-priority attempt was lost.
        sse: () => new OpenSseChannel(),
      }),
    );

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("sse");
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
    expect(events.find((e) => e.state === "connected")).toMatchObject({
      state: "connected",
      transportTier: "sse",
      degraded: false,
    });
    await client.disconnect();
  });

  it("degrades a poll winner that both push tiers lost", async () => {
    const { client, events } = await connectWith(
      makeTransport({
        request: async (req) => {
          if (req.url.includes("/api/health")) return healthOk();
          throw new Error("test: rpc not expected");
        },
      }),
    );

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    expect(client.degraded).toBe(true);
    expect(events.find((e) => e.state === "connected")).toMatchObject({
      state: "connected",
      transportTier: "poll",
      degraded: true,
    });
    await client.disconnect();
  });
});

describe("probe-only verdict", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("stays connected after the one-shot ws handshake and reports its round trip", async () => {
    const ws = new ProbeWsChannel();
    ws.replyDelayMs = 150;
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected once the ws probe answers");
      },
      ws,
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const states: string[] = [];
    client.on("state", (e) => states.push(e.state));
    client.connect();
    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();

    expect(ws.sent.length).toBe(1);
    // The light reads reachability, not session life: the channel is gone but the
    // verdict is not. The probe announces `connecting` first (it may take up to
    // 10 s to answer), then its one verdict.
    expect(states).toEqual(["connecting", "connected"]);
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    expect(client.quality).toBe("good");
    expect(client.degraded).toBe(false);
  });

  it("keeps connected on the fallback GET without degrading on the tier", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) return healthOk();
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await flushMicrotasks();

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    // ws/sse never came up, but a probe never ran a race: the poll tier alone
    // must not degrade it (only a poor MEASURED round trip may).
    expect(client.degraded).toBe(false);
    expect(client.quality).not.toBe("unknown");
    expect(events.map((e) => e.state)).toEqual(["connecting", "connected"]);
    expect(events[1]).toMatchObject({ state: "connected", transportTier: "poll", degraded: false });
  });

  it("still reports failed when no lane answers", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) return jsonResponse(500, { error: "down" });
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await flushMicrotasks();

    expect(client.state).toBe("failed");
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
    // The failed event carries the same tier the getter reports.
    expect(events[events.length - 1]).toMatchObject({ state: "failed", transportTier: client.transportTier });
  });

  it("re-probes on forceReconnect after the verdict parked it", async () => {
    const channels: ProbeWsChannel[] = [];
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected");
      },
      ws: () => {
        const channel = new ProbeWsChannel();
        channel.replyDelayMs = 10;
        channels.push(channel);
        return channel;
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(client.state).toBe("connected");
    expect(channels).toHaveLength(1);

    // The parked client revives for its status-bar tap: the one-shot probe must
    // run again instead of being a permanent no-op.
    client.forceReconnect();
    await vi.advanceTimersByTimeAsync(50);
    expect(channels).toHaveLength(2);
    expect(client.state).toBe("connected");
  });
});

describe("verifier round 1 regressions", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("does not let a slow LOSING poll probe degrade a healthy ws winner", async () => {
    // The race runs all three tiers in parallel; here ws wins at once while the
    // poll GET answers 950 ms later (poor on the shared ladder). The losing poll
    // measurement must not become the ws winner's quality - that would paint a
    // healthy push link yellow until the next heartbeat (15 s later).
    const ws = new HeartbeatWsChannel();
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        await new Promise((resolve) => setTimeout(resolve, 950));
        return healthOk();
      },
      ws,
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    expect(client.quality).not.toBe("poor");
    expect(client.degraded).toBe(false);
    const connected = events.find((e) => e.state === "connected");
    expect(connected).toMatchObject({ transportTier: "ws", degraded: false });
    expect(connected?.quality).not.toBe("poor");
    await client.disconnect();
  });

  it("keeps a parked probe disconnected when its reply lands after disconnect()", async () => {
    const slowProbe = new ProbeWsChannel();
    slowProbe.replyDelayMs = 2_000;
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected");
      },
      ws: slowProbe,
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const states: string[] = [];
    client.on("state", (e) => states.push(e.state));
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    await client.disconnect();

    // The reply lands AFTER the host tore the client down. Its generation is
    // stale, so it must neither emit connected nor change the final state.
    await vi.advanceTimersByTimeAsync(3_000);
    expect(states).not.toContain("connected");
    expect(client.state).toBe("disconnected");
  });

  it("carries a SLOW probe handshake's quality on its single state event", async () => {
    // A probe is one-shot: the connected event is the only chance a
    // state-listening host sees the quality, so the RTT must be recorded BEFORE
    // the event (950 ms -> poor/degraded).
    const slowProbe = new ProbeWsChannel();
    slowProbe.replyDelayMs = 950;
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected");
      },
      ws: slowProbe,
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(1_000);

    expect(client.state).toBe("connected");
    expect(client.quality).toBe("poor");
    expect(client.degraded).toBe(true);
    expect(events.find((e) => e.state === "connected")).toMatchObject({
      state: "connected",
      transportTier: "ws",
      quality: "poor",
      degraded: true,
    });
  });
});

describe("poll status edge cases", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("accepts a 3xx health answer as a live poll lane (any answer below 500)", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) return jsonResponse(302, { location: "/login" });
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    client.connect();
    await settleConnect();
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    await client.disconnect();
  });

  it("does not accept a 204 no-body answer as a live poll lane", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) {
          return {
            ok: true,
            status: 204,
            statusText: "No Content",
            headers: new Headers(),
            text: async () => "",
            json: async () => {
              throw new SyntaxError("Unexpected end of JSON input");
            },
          };
        }
        throw new Error("test: rpc not expected");
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(client.state).toBe("failed");
    expect(client.degraded).toBe(false);
    await client.disconnect();
  });
});

describe("verifier round 2 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("drops a parked probe to failed on the offline edge and re-probes on the next online edge", async () => {
    const listeners = stubLifecycle();
    const channels: ProbeWsChannel[] = [];
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected");
      },
      ws: () => {
        const channel = new ProbeWsChannel();
        channel.replyDelayMs = 10;
        channels.push(channel);
        return channel;
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(client.state).toBe("connected");
    expect(channels).toHaveLength(1);

    // The browser says the network is gone: a parked verdict is not a licence
    // to keep the light green while nothing can be reached.
    listeners.offline?.();
    expect(client.state).toBe("failed");
    expect(events[events.length - 1]).toMatchObject({ state: "failed", degraded: false });

    // Back online (foreground): the one-shot probe runs again instead of
    // waiting for the user to tap the light.
    listeners.online?.();
    await vi.advanceTimersByTimeAsync(50);
    expect(channels).toHaveLength(2);
    expect(client.state).toBe("connected");
  });

  it("re-verifies a parked probe's reachability on the online edge without an offline event", async () => {
    // The verdict parked green; the browser reports the network edge (or the
    // foreground return) - the light must FOLLOW the backend, not record one
    // handshake for the page's whole life.
    const listeners = stubLifecycle();
    const channels: ProbeWsChannel[] = [];
    const transport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected");
      },
      ws: () => {
        const channel = new ProbeWsChannel();
        channel.replyDelayMs = 10;
        channels.push(channel);
        return channel;
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(client.state).toBe("connected");
    expect(channels).toHaveLength(1);

    listeners.online?.();
    await vi.advanceTimersByTimeAsync(50);
    expect(channels).toHaveLength(2);
    expect(client.state).toBe("connected");
  });
  it("never revives a host-disconnected client through forceReconnect", async () => {
    const channels: ProbeWsChannel[] = [];
    const probeTransport = makeTransport({
      request: async () => {
        throw new Error("test: http not expected");
      },
      ws: () => {
        const channel = new ProbeWsChannel();
        channels.push(channel);
        return channel;
      },
    });
    const probe = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: probeTransport,
      probeOnly: true,
    });
    probe.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(probe.state).toBe("connected");
    await probe.disconnect();
    // A probe parked by ITS OWN verdict may revive; one the HOST tore down may
    // not - the two share `#disposed`, so this pins the #hostDisposed split.
    probe.forceReconnect();
    await vi.advanceTimersByTimeAsync(50);
    expect(probe.state).toBe("disconnected");
    expect(channels).toHaveLength(1);

    const live = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (req.url.includes("/api/health")) return healthOk();
          throw new Error("test: rpc not expected");
        },
      }),
    });
    live.connect();
    await settleConnect();
    expect(live.state).toBe("connected");
    await live.disconnect();
    live.forceReconnect();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(live.state).toBe("disconnected");
  });

  it("never reports a down link as degraded, whatever it measured before the drop", async () => {
    // A poll winner IS degraded while up (both push tiers lost); the moment the
    // link is down, red is the verdict and `degraded` must be false - the
    // connected guard in #computeDegraded is what makes that so.
    const poll = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (req.url.includes("/api/health")) return healthOk();
          throw new Error("test: rpc not expected");
        },
      }),
    });
    poll.connect();
    await settleConnect();
    expect(poll.degraded).toBe(true);
    const pollEvents: ConnectionStateEvent[] = [];
    poll.on("state", (e) => pollEvents.push(e));
    await poll.disconnect();
    expect(poll.state).toBe("disconnected");
    expect(poll.degraded).toBe(false);
    expect(pollEvents[pollEvents.length - 1]).toMatchObject({ state: "disconnected", degraded: false });

    // A poor ws measurement survives into the drop as a number (the RTT was
    // real) but never as a degraded verdict.
    const listeners = stubLifecycle();
    const ws = new HeartbeatWsChannel();
    ws.ackDelayMs = 950;
    const push = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws,
      }),
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const pushEvents: ConnectionStateEvent[] = [];
    push.on("state", (e) => pushEvents.push(e));
    push.connect();
    await settleConnect();
    await vi.advanceTimersByTimeAsync(20);
    await vi.advanceTimersByTimeAsync(950);
    expect(push.quality).toBe("poor");
    expect(push.degraded).toBe(true);

    listeners.offline?.();
    expect(push.state).toBe("reconnecting");
    expect(push.quality).toBe("poor");
    expect(push.degraded).toBe(false);
    expect(pushEvents[pushEvents.length - 1]).toMatchObject({
      state: "reconnecting",
      quality: "poor",
      degraded: false,
    });
    await push.disconnect();
  });

  it("does not let a late poll-fallback probe reply leave a measurement on a disconnected client", async () => {
    // No ws bridge: the probe falls back to a SLOW health GET (2 s). The host
    // disconnects while it is in flight; the reply lands afterwards and must
    // change nothing - not the state, and not the quality either.
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        await new Promise((resolve) => setTimeout(resolve, 2_000));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const states: string[] = [];
    client.on("state", (e) => states.push(e.state));
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    await client.disconnect();

    await vi.advanceTimersByTimeAsync(3_000);
    expect(states).not.toContain("connected");
    expect(client.state).toBe("disconnected");
    expect(client.latencyMs).toBeNull();
    expect(client.quality).toBe("unknown");
  });
});

/** A ws channel in REQUEST heartbeat mode: it answers the `ping` request with
 *  an id-correlated reply after `replyDelayMs` (fake-clock milliseconds). */
class RequestPingWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  replyDelayMs = 0;
  #deliver: ((data: string) => void) | null = null;

  send(frame: string): void {
    const parsed = JSON.parse(frame) as { id?: string | number; method?: string };
    if (parsed.method !== "ping" || parsed.id === undefined) return;
    setTimeout(() => {
      this.#deliver?.(
        JSON.stringify({ jsonrpc: "2.0", kind: "reply", id: parsed.id, result: { ok: true } }),
      );
    }, this.replyDelayMs);
  }

  close(): void {
    this.readyState = "closed";
  }

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }

  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.#deliver = (text) => cb(text);
    return () => {
      this.#deliver = null;
    };
  }

  onClose(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }
}

describe("verifier round 3 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  /** Cross the recovery delay (1s + <=0.5s jitter) and one 1s connect round. */
  async function settleRecovery(): Promise<void> {
    await vi.advanceTimersByTimeAsync(3_000);
  }

  /** The first `connected` event after the last `reconnecting` one. */
  function connectedAfterRecovery(events: ConnectionStateEvent[]): ConnectionStateEvent {
    let lastReconnecting = -1;
    events.forEach((e, i) => {
      if (e.state === "reconnecting") lastReconnecting = i;
    });
    const next = events.slice(lastReconnecting + 1).find((e) => e.state === "connected");
    if (!next) throw new Error("test: no connected event after the recovery");
    return next;
  }

  it("starts a recovered ws link unmeasured instead of inheriting the dropped socket's poor round trip", async () => {
    const listeners = stubLifecycle();
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          const channel = new HeartbeatWsChannel();
          // The link that drops measured poor; the recovered one is fast.
          channel.ackDelayMs = dials === 1 ? 950 : 20;
          return channel;
        },
      }),
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    await vi.advanceTimersByTimeAsync(20);
    await vi.advanceTimersByTimeAsync(950);
    expect(client.quality).toBe("poor");
    expect(client.degraded).toBe(true);

    listeners.offline?.();
    expect(client.state).toBe("reconnecting");
    await settleRecovery();

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    // The recovered channel had not measured anything yet: its `connected`
    // event must say so, not reuse the dropped link's 950 ms.
    expect(connectedAfterRecovery(events)).toMatchObject({
      state: "connected",
      transportTier: "ws",
      quality: "unknown",
      degraded: false,
    });
    await client.disconnect();
  });

  it("keeps a recovered sse link healthy for good - sse never measures, so a stale round trip would be permanent", async () => {
    const listeners = stubLifecycle();
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        // ws wins the first race and measures poor; on recovery it cannot dial
        // any more and the healthy sse lane wins.
        ws: () => {
          dials += 1;
          if (dials > 1) throw new Error("test: ws gone after the drop");
          const channel = new HeartbeatWsChannel();
          channel.ackDelayMs = 950;
          return channel;
        },
        sse: () => new OpenSseChannel(),
      }),
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    expect(client.transportTier).toBe("ws");
    await vi.advanceTimersByTimeAsync(20);
    await vi.advanceTimersByTimeAsync(950);
    expect(client.degraded).toBe(true);

    listeners.offline?.();
    await settleRecovery();

    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("sse");
    expect(connectedAfterRecovery(events)).toMatchObject({
      state: "connected",
      transportTier: "sse",
      quality: "unknown",
      degraded: false,
    });
    // Two minutes later the sse lane has measured nothing and is not degraded.
    await vi.advanceTimersByTimeAsync(120_000);
    expect(client.state).toBe("connected");
    expect(client.degraded).toBe(false);
    expect(client.quality).toBe("unknown");
    await client.disconnect();
  });

  it("classifies a REQUEST-mode heartbeat's round trip like a notify-mode one", async () => {
    const ws = new RequestPingWsChannel();
    ws.replyDelayMs = 950;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws,
      }),
      heartbeatProtocol: { mode: "request" },
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();

    await vi.advanceTimersByTimeAsync(20);
    await vi.advanceTimersByTimeAsync(950);

    expect(client.latencyMs).toBe(950);
    expect(client.quality).toBe("poor");
    expect(client.degraded).toBe(true);
    expect(events[events.length - 1]).toMatchObject({ quality: "poor", degraded: true, latencyMs: 950 });
    await client.disconnect();
  });

  it("carries the measured round trip on a state event, not only on the latency partial", async () => {
    // A probe is one-shot: its single `connected` event is everything a
    // state-only consumer ever sees, so the measurement must ride it.
    const ws = new ProbeWsChannel();
    ws.replyDelayMs = 150;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws,
      }),
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(300);

    expect(events).toHaveLength(2);
    expect(events[1]).toMatchObject({ state: "connected", latencyMs: 150, quality: "good", degraded: false });
  });

  it("never emits an orphan countdown tick after the host disconnected mid-round", async () => {
    // Every tier is slow, so the first connect round is still racing when the
    // host tears the client down. The round's 1s countdown tick used to fire
    // afterwards with a hardcoded `connecting` under a `disconnected` client.
    const transport = makeTransport({
      request: async () => {
        await new Promise((resolve) => setTimeout(resolve, 5_000));
        return jsonResponse(500, { error: "down" });
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(500);
    expect(client.state).toBe("connecting");
    await client.disconnect();
    const cut = events.length;

    await vi.advanceTimersByTimeAsync(6_000);
    expect(events.slice(cut)).toEqual([]);
    expect(client.state).toBe("disconnected");
  });
});

/** A ws channel that never opens: the handshake hangs until the attempt times out. */
class HangingWsChannel implements WsChannel {
  readyState: WsReadyState = "connecting";

  send(): void {}

  close(): void {
    this.readyState = "closed";
  }

  onOpen(): () => void {
    return () => {};
  }

  onMessage(): () => void {
    return () => {};
  }

  onClose(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }
}

describe("verifier round 4 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("ignores a liveness GET that lands after the lane upgraded from poll to sse", async () => {
    // Timeline: poll wins at 1 s (ws hangs, sse refused); the deferred upgrade's
    // ws attempt times out at 16 s and sse is adopted; the 15 s liveness beat
    // started a slow GET at 16 s that lands at 20 s. That GET measured the POLL
    // lane - stamping it on the fresh sse lane left a healthy link poor for
    // good (sse never measures).
    let sseDials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          if (req.url.includes("?_=")) await new Promise((resolve) => setTimeout(resolve, 4_000));
          return healthOk();
        },
        ws: () => new HangingWsChannel(),
        sse: () => {
          sseDials += 1;
          if (sseDials === 1) throw new Error("test: sse refused at connect");
          return new OpenSseChannel();
        },
      }),
    });
    client.connect();
    await settleConnect();
    expect(client.transportTier).toBe("poll");
    expect(client.degraded).toBe(true);

    await vi.advanceTimersByTimeAsync(16_500);
    expect(client.transportTier).toBe("sse");
    expect(client.latencyMs).toBeNull();
    expect(client.degraded).toBe(false);

    await vi.advanceTimersByTimeAsync(5_000);
    expect(client.latencyMs).toBeNull();
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
    await vi.advanceTimersByTimeAsync(120_000);
    expect(client.state).toBe("connected");
    expect(client.degraded).toBe(false);
    await client.disconnect();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("ignores a liveness GET that lands after the host disconnected", async () => {
    let beat = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          beat += 1;
          if (beat > 1) await new Promise((resolve) => setTimeout(resolve, 2_000));
          return healthOk();
        },
      }),
    });
    client.connect();
    await settleConnect();
    expect(client.transportTier).toBe("poll");
    await vi.advanceTimersByTimeAsync(15_500); // the beat's GET is in flight
    await client.disconnect();
    expect(client.latencyMs).toBeNull();

    await vi.advanceTimersByTimeAsync(3_000); // the GET lands on a dead client
    expect(client.state).toBe("disconnected");
    expect(client.latencyMs).toBeNull();
    expect(client.quality).toBe("unknown");
  });

  it("announces a poll beat that moves the quality bucket once, and stays quiet when it does not", async () => {
    let beat = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          beat += 1;
          if (beat >= 2 && beat <= 3) await new Promise((resolve) => setTimeout(resolve, 2_000));
          return healthOk();
        },
      }),
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    expect(client.quality).toBe("excellent");
    const before = events.length;

    // Beat 2: a 2 s round trip moves the bucket excellent -> poor: ONE partial
    // event carries the move (the same shape the ws heartbeat emits).
    await vi.advanceTimersByTimeAsync(17_000);
    expect(client.quality).toBe("poor");
    expect(events.length).toBe(before + 1);
    expect(events[events.length - 1]).toMatchObject({ state: "connected", quality: "poor", latencyMs: 2_000 });

    // Beat 3: the same poor bucket again - nothing to announce.
    const afterMove = events.length;
    await vi.advanceTimersByTimeAsync(15_000);
    expect(client.quality).toBe("poor");
    expect(events.length).toBe(afterMove);
    await client.disconnect();
  });

  it("delays a debounced online edge instead of dropping it, so a probe parked red still re-probes", async () => {
    const listeners = stubLifecycle();
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          return new ProbeWsChannel();
        },
      }),
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(dials).toBe(1);

    listeners.offline?.();
    expect(client.state).toBe("failed");
    // A burst of online edges inside the debounce window: one re-probe now,
    // one trailing re-probe when the window closes, nothing in between.
    for (let i = 0; i < 5; i += 1) {
      listeners.online?.();
      await vi.advanceTimersByTimeAsync(100);
    }
    expect(dials).toBe(2);
    expect(client.state).toBe("connected");

    await vi.advanceTimersByTimeAsync(6_000);
    expect(dials).toBe(3);
    expect(client.state).toBe("connected");
    await client.disconnect();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("tears an in-flight probe handshake down with the client", async () => {
    const hanging = new HangingWsChannel();
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => hanging,
      }),
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    expect(hanging.readyState).toBe("connecting");

    await client.disconnect();
    expect(vi.getTimerCount()).toBe(0);
    expect(hanging.readyState).toBe("closed");
    expect(client.state).toBe("disconnected");
  });
});

describe("verifier round 5 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("carries a SLOW fallback GET's quality on the probe's single connected event", async () => {
    // The HTTP fallback used to emit before adopting its round trip, so a
    // state-only consumer read `unknown / not degraded` while the getters said
    // poor / degraded - a green pill for a 950 ms probe.
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        await new Promise((resolve) => setTimeout(resolve, 950));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(6_000);

    expect(client.state).toBe("connected");
    expect(client.quality).toBe("poor");
    expect(client.degraded).toBe(true);
    const connected = events.filter((e) => e.state === "connected");
    expect(connected).toHaveLength(1);
    expect(connected[0]).toMatchObject({ state: "connected", transportTier: "poll", latencyMs: 950, quality: "poor", degraded: true });
  });

  it("announces connecting the moment a probe starts, so a tap on a red light answers at once", async () => {
    // A black-holed backend: the ws handshake and the GET both hang until their
    // timeouts. The tap used to give no feedback for the whole 10 s window.
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        // The black-holed GET ends at the probe's 5 s budget (a real transport
        // honours the abort signal; AbortSignal.timeout is not on the fake clock).
        await new Promise((_, reject) => setTimeout(() => reject(new Error("test: aborted")), 5_000));
        return healthOk();
      },
      ws: () => new HangingWsChannel(),
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport,
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await flushMicrotasks();
    expect(events.map((e) => e.state)).toEqual(["connecting"]);

    await vi.advanceTimersByTimeAsync(11_000);
    expect(client.state).toBe("failed");
    expect(events[events.length - 1]).toMatchObject({ state: "failed", degraded: false });

    // The user taps the red light: the re-probe is visible immediately.
    events.length = 0;
    client.forceReconnect();
    await flushMicrotasks();
    expect(events.map((e) => e.state)).toEqual(["connecting"]);
    expect(client.state).toBe("connecting");
    await client.disconnect();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("a ladder's connecting events carry the tier the getter reports", async () => {
    const transport = makeTransport({
      request: async (req) => {
        if (req.url.includes("/api/health")) await new Promise((resolve) => setTimeout(resolve, 2_500));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(1_500);
    const connecting = events.filter((e) => e.state === "connecting");
    expect(connecting.length).toBeGreaterThan(0);
    for (const e of connecting) {
      expect(e.transportTier).toBe(client.transportTier);
    }
    await client.disconnect();
    // Let the in-flight round settle so no client timer outlives the test.
    await vi.advanceTimersByTimeAsync(8_000);
    expect(vi.getTimerCount()).toBe(0);
  });
});

/** A ws channel whose close() delivers its close event on a LATER task, the
 *  way a real WebSocket does. */
class AsyncCloseWsChannel implements WsChannel {
  readyState: WsReadyState = "connecting";
  closeCalls = 0;
  #closeCb: (() => void) | null = null;

  send(): void {}

  close(): void {
    this.closeCalls += 1;
    this.readyState = "closed";
    setTimeout(() => this.#closeCb?.(), 0);
  }

  onOpen(): () => void {
    return () => {};
  }

  onMessage(): () => void {
    return () => {};
  }

  onClose(cb: (info: WsCloseInfo) => void): () => void {
    this.#closeCb = () => cb({ code: 1005, reason: "", wasClean: false });
    return () => {
      this.#closeCb = null;
    };
  }

  onError(): () => void {
    return () => {};
  }
}

describe("verifier round 6 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("a stale socket's close event does not disarm the next probe's abort handle", async () => {
    // Tap inside the probing window: probe A is aborted (its close event is a
    // queued task), probe B arms its own handle, THEN A's close event lands.
    // That event used to null the shared handle, so a later host disconnect()
    // left B's timer and half-open socket alive.
    const channels: AsyncCloseWsChannel[] = [];
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          const channel = new AsyncCloseWsChannel();
          channels.push(channel);
          return channel;
        },
      }),
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    expect(channels).toHaveLength(1);

    client.forceReconnect();
    await vi.advanceTimersByTimeAsync(100); // A's close event lands after B armed
    expect(channels).toHaveLength(2);
    expect(channels[0]!.closeCalls).toBe(1);
    expect(channels[1]!.closeCalls).toBe(0);

    await client.disconnect();
    expect(channels[1]!.closeCalls).toBe(1);
    expect(channels[1]!.readyState).toBe("closed");
    await vi.advanceTimersByTimeAsync(10); // B's own close event task
    expect(vi.getTimerCount()).toBe(0);
    expect(client.state).toBe("disconnected");
  });
});

describe("verifier round 7 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("never resurrects connected when a poll win lands after the host disconnected mid-round", async () => {
    // The health GET answers 300 ms in - inside the first round - but the host
    // tears the client down before the race settles. The race used to adopt
    // the lane anyway, leaving a host-disconnected client `connected` for good.
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        await new Promise((resolve) => setTimeout(resolve, 300));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(400);
    expect(client.state).toBe("connecting");
    await client.disconnect();
    const cut = events.length;

    await vi.advanceTimersByTimeAsync(1_500);
    expect(events.slice(cut)).toEqual([]);
    expect(client.state).toBe("disconnected");
    expect(client.degraded).toBe(false);
    // Nor may the late round leave its measurement on the dead client.
    expect(client.latencyMs).toBeNull();
    expect(client.quality).toBe("unknown");
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("verifier round 8 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("a superseded round never adopts its lane over a newer ladder", async () => {
    // Round A's poll GET answers at 300 ms; forceReconnect at 500 ms starts
    // ladder B; A's race sentinel settles at ~1 s and used to adopt poll for B
    // (so the pill showed a lane measured by the round that was replaced).
    let getCount = 0;
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        getCount += 1;
        await new Promise((resolve) => setTimeout(resolve, 300));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(500);
    expect(client.state).toBe("connecting");
    client.forceReconnect();
    const cut = events.length;
    await vi.advanceTimersByTimeAsync(400); // A settles at ~700 ms, before B's first round
    // Whatever A said must not become the client's verdict: no connected event
    // can come from the superseded round.
    expect(events.slice(cut).some((e) => e.state === "connected")).toBe(false);
    expect(client.state).toBe("connecting");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(client.state).toBe("connected");
    await client.disconnect();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("a disconnect() then connect() on the same instance is not adopted by the old round", async () => {
    // #disposed cannot tell 'this round was disposed' from 'the client is live
    // again'; the connect generation can.
    let getCount = 0;
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        getCount += 1;
        await new Promise((resolve) => setTimeout(resolve, 300));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    await client.disconnect();
    client.connect();
    const cut = events.length;
    await vi.advanceTimersByTimeAsync(250); // the OLD round's GET answered now
    expect(events.slice(cut).some((e) => e.state === "connected")).toBe(false);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(client.state).toBe("connected");
    await client.disconnect();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("a stale liveness beat cannot hand its round trip to the next poll winner", async () => {
    // Poll connected on a 10 ms link. The 15 s beat starts a SLOW GET (1.5 s);
    // an offline edge starts recovery whose ladder adopts poll before that GET
    // lands. The stale beat's 1.5 s measurement must not paint the new link.
    let beat = 0;
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        if (req.url.includes("?_=")) {
          beat += 1;
          await new Promise((resolve) => setTimeout(resolve, 1_500));
          return healthOk();
        }
        await new Promise((resolve) => setTimeout(resolve, 10));
        return healthOk();
      },
    });
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
    });
    client.connect();
    await settleConnect();
    expect(client.state).toBe("connected");
    expect(client.quality).toBe("excellent");

    await vi.advanceTimersByTimeAsync(15_100); // the slow beat is in flight
    expect(beat).toBe(1);
    await client.disconnect();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("a 401 token refresh that lands after disconnect() does not retry or fan out authLost", async () => {
    const authLost: string[] = [];
    let posts = 0;
    const transport = makeTransport({
      request: async () => {
        posts += 1;
        return {
          ok: false,
          status: 401,
          statusText: "Unauthorized",
          headers: new Headers(),
          text: async () => "",
          json: async <T = unknown>() => ({} as T),
        } satisfies TransportResponse;
      },
    });
    let release: (token: string | null) => void = () => {};
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport,
      refreshToken: () => new Promise<string | null>((resolve) => {
        release = resolve;
      }),
    });
    client.on("authLost", () => authLost.push("authLost"));
    const pending = client.call("M", {}).catch((e) => e);
    await vi.advanceTimersByTimeAsync(50);
    expect(posts).toBe(1);
    await client.disconnect();
    release("fresh");
    const outcome = await pending;
    expect(posts).toBe(1);
    expect(authLost).toHaveLength(0);
    expect(String(outcome)).toContain("superseded");
  });
});

describe("verifier round 8 secondary pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("a torn-down sse channel's queued event does not fan out", async () => {
    const events: Array<(ev: { event?: string; data: string }) => void> = [];
    const sse = {
      readyState: "open" as const,
      onOpen(cb: () => void) {
        setTimeout(cb, 0);
        return () => {};
      },
      onEvent(cb: (ev: { event?: string; data: string }) => void) {
        events.push(cb);
        return () => {};
      },
      onError() {
        return () => {};
      },
      close() {},
    };
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: rpc not expected");
        },
        sse,
      }),
    });
    const seen: string[] = [];
    client.on("notification", (n) => seen.push(n.method));
    client.connect();
    await settleConnect();
    expect(client.transportTier).toBe("sse");
    await client.disconnect();
    expect(events.length).toBeGreaterThan(0);
    for (const deliver of events) {
      deliver({ data: JSON.stringify({ jsonrpc: "2.0", method: "from.torn.down.channel", params: {} }) });
    }
    expect(seen).toEqual([]);
  });

  it("a probe reply that lands after the offline edge does not revive the parked verdict", async () => {
    const listeners: Record<string, () => void> = {};
    vi.stubGlobal("window", {
      addEventListener: (type: string, cb: () => void) => {
        listeners[type] = cb;
      },
      removeEventListener: (type: string) => {
        delete listeners[type];
      },
    });
    vi.stubGlobal("document", {
      visibilityState: "visible",
      addEventListener: () => {},
      removeEventListener: () => {},
    });
    const slow = new ProbeWsChannel();
    slow.replyDelayMs = 2_000;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: slow,
      }),
      probeOnly: true,
    });
    const states: string[] = [];
    client.on("state", (e) => states.push(e.state));
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    listeners.offline?.();
    expect(client.state).toBe("failed");
    const cut = states.length;
    await vi.advanceTimersByTimeAsync(3_000);
    expect(states.slice(cut)).toEqual([]);
    expect(client.state).toBe("failed");
  });
});


/** A ws channel that opens at once and answers the `rpc.negotiate` handshake in
 *  the wire-v1 `kind` shape (a strict server), so the client settles dialect
 *  `kind` on it. */
class KindServerWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  #deliver: ((data: string) => void) | null = null;

  send(frame: string): void {
    const parsed = JSON.parse(frame) as { id?: string; method?: string; params?: { features?: string[] } };
    if (parsed.method !== "rpc.negotiate" || parsed.id === undefined) return;
    setTimeout(() => {
      this.#deliver?.(
        JSON.stringify({
          jsonrpc: "2.0",
          kind: "reply",
          id: parsed.id,
          result: {
            protocol_version: 1,
            features: ["kind", "op", "event-fanout"],
            client_features: parsed.params?.features ?? [],
            wire_mode: "strict",
          },
        }),
      );
    }, 0);
  }

  close(): void {
    this.readyState = "closed";
  }

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }

  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.#deliver = (text) => cb(text);
    return () => {
      this.#deliver = null;
    };
  }

  onClose(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }
}

describe("verifier round 9 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("an offline edge mid-connect supersedes the running round AND keeps a ladder running", async () => {
    // The first health GET (the old round's) answers fast; after the browser's
    // offline edge every further GET hangs (the network is down). The old round
    // used to adopt its lane after the edge; bumping the generation without a
    // restart would instead park the client on connecting for good.
    let gets = 0;
    const listeners = stubLifecycle();
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          gets += 1;
          if (gets === 1) return healthOk();
          // The network is down: a real transport fails the GET at once.
          throw new TransportError("network", "test: network down after the offline edge");
        },
      }),
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(400);
    expect(client.state).toBe("connecting");
    listeners.offline?.();
    const cut = events.length;

    await vi.advanceTimersByTimeAsync(12_000); // 1 s + 3 s + 5 s of hanging rounds
    expect(events.slice(cut).some((e) => e.state === "connected")).toBe(false);
    expect(client.state).toBe("failed");
    expect(gets).toBeGreaterThan(1); // the fresh ladder really ran
    await client.disconnect();
  });

  it("a superseded ws dial's late cleanup leaves the live socket's dialect alone", async () => {
    // Dial #1 never opens; forceReconnect starts ladder B whose dial #2 settles
    // the kind dialect. Dial #1's own attempt timer fires later and used to
    // clear the shared negotiated dialect (and reject pending calls) as if it
    // were still the current socket.
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          return dials === 1 ? new HangingWsChannel() : new KindServerWsChannel();
        },
      }),
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(500);
    client.forceReconnect();
    await vi.advanceTimersByTimeAsync(2_000); // dial #1's timer fires at ~1 s, B adopts at ~1.5 s
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    expect(client.dialect).toBe("kind");
    await client.disconnect();
  });

  it("a stale liveness beat's round trip never reaches the next poll winner", async () => {
    // Poll connected on a 10 ms link. The 15 s beat starts a SLOW GET (1.5 s);
    // an offline edge starts recovery whose ladder adopts poll BEFORE that GET
    // lands. The stale 1.5 s measurement used to sit in a shared slot the new
    // race read from, painting a 10 ms link poor.
    let beatGets = 0;
    const listeners = stubLifecycle();
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          if (req.url.includes("?_=")) {
            beatGets += 1;
            await new Promise((resolve) => setTimeout(resolve, 1_500));
            return healthOk();
          }
          await new Promise((resolve) => setTimeout(resolve, 10));
          return healthOk();
        },
      }),
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    expect(client.quality).toBe("excellent");

    await vi.advanceTimersByTimeAsync(15_100); // the slow beat is in flight
    expect(beatGets).toBe(1);
    listeners.offline?.();
    await vi.advanceTimersByTimeAsync(6_000); // recovery + the new ladder's poll win
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    const adopted = events.filter((e) => e.state === "connected").pop();
    expect(adopted?.quality).not.toBe("poor");
    expect(adopted?.latencyMs).not.toBe(1_500);
    expect(client.quality).not.toBe("poor");
    await client.disconnect();
  });

  it("a 401 token refresh that lands after a NEWER attempt cycle does not retry", async () => {
    let posts = 0;
    let release: (token: string | null) => void = () => {};
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          // The fresh ladder's health GET is not a retry of the 401 call.
          if (req.url.includes("/api/health")) return healthOk();
          posts += 1;
          return {
            ok: false,
            status: 401,
            statusText: "Unauthorized",
            headers: new Headers(),
            text: async () => "",
            json: async <T = unknown>() => ({} as T),
          } satisfies TransportResponse;
        },
      }),
      refreshToken: () =>
        new Promise<string | null>((resolve) => {
          release = resolve;
        }),
    });
    const pending = client.call("M", {}).catch((e) => e);
    await vi.advanceTimersByTimeAsync(50);
    expect(posts).toBe(1);
    client.forceReconnect(); // a newer cycle, NOT a disconnect
    release("fresh");
    await pending;
    expect(posts).toBe(1);
    await client.disconnect();
  });
});


describe("verifier round 10 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("a superseded round that settles AFTER the newer ladder adopted never stamps the live lane", async () => {
    // Ladder A: round 1 fails outright, round 2 (3 s) has a slow poll GET in
    // flight. forceReconnect at 2 s starts ladder B, which adopts sse at 3 s.
    // A's race settles at 4 s with a 2.4 s poll round trip; the race used to
    // write that measurement (and the push-lost flag) onto the client even
    // though B's sse lane was already live - permanently, since sse never measures.
    let gets = 0;
    let sseDials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          gets += 1;
          if (gets === 1) throw new TransportError("network", "test: round 1 unreachable");
          if (gets === 2) await new Promise((resolve) => setTimeout(resolve, 2_400));
          return healthOk();
        },
        sse: () => {
          sseDials += 1;
          if (sseDials <= 2) throw new Error("test: sse refused for ladder A");
          return new OpenSseChannel();
        },
      }),
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(2_000);
    client.forceReconnect();
    await vi.advanceTimersByTimeAsync(1_500);
    expect(client.transportTier).toBe("sse");
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);

    await vi.advanceTimersByTimeAsync(3_000); // A's round-2 race settles here
    expect(client.transportTier).toBe("sse");
    expect(client.latencyMs).toBeNull();
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(client.degraded).toBe(false);
    await client.disconnect();
  });

  it("tears a pending resume re-probe down with the client", async () => {
    // A probe parked red, two online edges inside the debounce window (one
    // re-probe now, one trailing), then disconnect() + connect(): the stale
    // trailing timer must not fire into the fresh cycle.
    const listeners = stubLifecycle();
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          const channel = new ProbeWsChannel();
          channel.replyDelayMs = 10;
          return channel;
        },
      }),
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    listeners.offline?.();
    listeners.online?.();
    await vi.advanceTimersByTimeAsync(100);
    listeners.online?.(); // debounced: a trailing re-probe is scheduled
    await vi.advanceTimersByTimeAsync(100);
    expect(dials).toBe(2);
    await client.disconnect();
    expect(vi.getTimerCount()).toBe(0);
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(dials).toBe(3);
    await vi.advanceTimersByTimeAsync(8_000);
    expect(dials).toBe(3);
    expect(client.state).toBe("connected");
    await client.disconnect();
  });

  it("a poll -> ws upgrade starts the fresh lane unmeasured", async () => {
    // The poll lane measured 950 ms (poor). The deferred upgrade climbs onto
    // a kind-speaking ws; its connected event must say unknown, not poor.
    let gets = 0;
    let wsDials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          gets += 1;
          if (gets === 1) await new Promise((resolve) => setTimeout(resolve, 950));
          return healthOk();
        },
        // ws is refused at the connect race and answers the deferred upgrade.
        ws: () => {
          wsDials += 1;
          if (wsDials === 1) throw new Error("test: ws refused at connect");
          return new KindServerWsChannel();
        },
      }),
      heartbeatInterval: 60_000,
      heartbeatTimeout: 120_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    expect(client.transportTier).toBe("poll");
    expect(client.quality).toBe("poor");
    await vi.advanceTimersByTimeAsync(11_000); // the deferred upgrade runs
    expect(client.transportTier).toBe("ws");
    const upgraded = events.filter((e) => e.state === "connected").pop();
    expect(upgraded).toMatchObject({ transportTier: "ws", quality: "unknown", degraded: false });
    await client.disconnect();
  });

  it("a recovery ladder's countdown ticks carry the measurement they were derived from", async () => {
    // A poor ws link drops; the recovery ladder's rounds are slow enough for
    // a tick to fire. The tick must carry the same latency / quality snapshot
    // as the round-start event does.
    const listeners = stubLifecycle();
    const ws = new HeartbeatWsChannel();
    ws.ackDelayMs = 950;
    let slowRecovery = false;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          if (slowRecovery) await new Promise((resolve) => setTimeout(resolve, 4_000));
          throw new TransportError("network", "test: no poll lane");
        },
        ws: () => {
          if (slowRecovery) return new HangingWsChannel();
          return ws;
        },
      }),
      heartbeatInterval: 20,
      heartbeatTimeout: 5_000,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await settleConnect();
    await vi.advanceTimersByTimeAsync(20);
    await vi.advanceTimersByTimeAsync(950);
    expect(client.quality).toBe("poor");
    slowRecovery = true;
    listeners.offline?.();
    expect(client.state).toBe("reconnecting");
    const cut = events.length;
    await vi.advanceTimersByTimeAsync(5_000);
    const ticks = events.slice(cut).filter((e) => e.state === "connecting" && e.countdown !== undefined);
    expect(ticks.length).toBeGreaterThan(1);
    for (const tick of ticks) {
      expect(tick).toMatchObject({ latencyMs: 950, quality: "poor", degraded: false });
    }
    await client.disconnect();
  });

  it("a bare connect() on a parked poor probe starts the new probe unmeasured", async () => {
    // The parked verdict measured 950 ms; the re-probe's connecting event
    // must not inherit that number as its quality.
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          const channel = new ProbeWsChannel();
          channel.replyDelayMs = dials === 1 ? 950 : 10;
          return channel;
        },
      }),
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(1_100);
    expect(client.quality).toBe("poor");
    events.length = 0;
    client.connect();
    expect(events[0]).toMatchObject({ state: "connecting", quality: "unknown", degraded: false });
    await vi.advanceTimersByTimeAsync(100);
    expect(client.state).toBe("connected");
    expect(client.quality).toBe("excellent");
  });

  it("connect() revives a host-disconnected probe client", async () => {
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          return new ProbeWsChannel();
        },
      }),
      probeOnly: true,
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    await client.disconnect();
    client.connect();
    await vi.advanceTimersByTimeAsync(50);
    expect(dials).toBe(2);
    client.forceReconnect();
    await vi.advanceTimersByTimeAsync(50);
    expect(dials).toBe(3);
  });

  it("a 404 with a non-JSON body still counts as an answered lane", async () => {
    // A proxy or maintenance page answers 404 in HTML: the lane answered,
    // and the 2xx-only body rule must not turn that into a red light.
    const transport = makeTransport({
      request: async (req) => {
        if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
        return {
          ok: false,
          status: 404,
          statusText: "Not Found",
          headers: new Headers({ "content-type": "text/html" }),
          text: async () => "<html>not found</html>",
          json: async () => {
            throw new SyntaxError("Unexpected token '<'");
          },
        };
      },
    });
    const client = new RpcClient({ baseUrl: "https://backend.example.com", getToken: () => "t", transport });
    client.connect();
    await settleConnect();
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    await client.disconnect();
  });
});

/** A ws channel that opens at once but answers the negotiate handshake LATE
 *  and in the legacy refusal shape (a pre-wire server, slow on the uptake). */
class SlowRefuseWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  #deliver: ((data: string) => void) | null = null;

  send(frame: string): void {
    const parsed = JSON.parse(frame) as { id?: string; method?: string };
    if (parsed.method !== "rpc.negotiate" || parsed.id === undefined) return;
    setTimeout(() => {
      this.#deliver?.(
        JSON.stringify({ jsonrpc: "2.0", id: parsed.id, error: { code: -32601, message: "method not found" } }),
      );
    }, 900);
  }

  close(): void {
    this.readyState = "closed";
  }

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }

  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.#deliver = (text) => cb(text);
    return () => {
      this.#deliver = null;
    };
  }

  onClose(): () => void {
    return () => {};
  }

  onError(): () => void {
    return () => {};
  }
}

describe("verifier round 11 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("a superseded socket's late negotiate answer never overwrites the live dialect", async () => {
    // Dial #1 opens but its legacy refusal lands 900 ms later. An offline edge
    // at 300 ms restarts the ladder WITHOUT a teardown (so the stale handshake
    // stays pending until its budget runs out); ladder B's dial #2 settles the
    // kind dialect at once. The stale settle used to write `legacy` over the
    // live socket's `kind` a second later.
    const listeners = stubLifecycle();
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async () => {
          throw new Error("test: http not expected");
        },
        ws: () => {
          dials += 1;
          return dials === 1 ? new SlowRefuseWsChannel() : new KindServerWsChannel();
        },
      }),
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(300);
    listeners.offline?.();
    await vi.advanceTimersByTimeAsync(3_000); // dial #1's handshake budget ran out at ~1 s
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    expect(client.dialect).toBe("kind");
    await client.disconnect();
  });

  it("a superseded ladder's countdown ticks fall silent", async () => {
    // Ladder A reaches its 3 s round (attempt 2); forceReconnect starts ladder
    // B, which adopts sse in its first round. A's round-2 tick used to fire
    // `connecting / attempt 2 / countdown 2` while B was still in round 1 -
    // the state alone (connecting) could not tell the two ladders apart.
    let sseDials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          throw new TransportError("network", "test: no poll lane");
        },
        sse: () => {
          sseDials += 1;
          // sse is refused for ladder A's rounds and answers ladder B's.
          if (sseDials <= 2) throw new Error("test: sse refused for ladder A");
          return new OpenSseChannel();
        },
      }),
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(1_500); // A: round 1 done, round 2 (attempt 2) running
    expect(client.state).toBe("connecting");
    client.forceReconnect();
    const cut = events.length;
    await vi.advanceTimersByTimeAsync(4_000);
    expect(client.transportTier).toBe("sse");
    const stale = events.slice(cut).filter((e) => e.state === "connecting" && e.attemptNumber === 2 && e.countdown !== undefined);
    expect(stale).toEqual([]);
    await client.disconnect();
  });
});

describe("verifier round 12 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("a liveness beat that outlived its own guard generation is dropped even on a live poll lane", async () => {
    // The beat's GET is slow (4 s); an offline edge starts recovery and the new
    // ladder adopts poll BEFORE the stale beat lands. When it lands, state and
    // tier read exactly like the lane it was started on - only the guard
    // generation can tell that it belongs to a torn-down guard.
    let beatGets = 0;
    const listeners = stubLifecycle();
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => "t",
      transport: makeTransport({
        request: async (req) => {
          if (!req.url.includes("/api/health")) throw new Error("test: rpc not expected");
          if (req.url.includes("?_=")) {
            beatGets += 1;
            await new Promise((resolve) => setTimeout(resolve, 4_000));
            return healthOk();
          }
          await new Promise((resolve) => setTimeout(resolve, 10));
          return healthOk();
        },
      }),
    });
    client.connect();
    await settleConnect();
    expect(client.quality).toBe("excellent");

    await vi.advanceTimersByTimeAsync(15_100); // the slow beat is in flight
    expect(beatGets).toBe(1);
    listeners.offline?.();
    await vi.advanceTimersByTimeAsync(3_000); // recovery + the new poll win (10 ms)
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("poll");
    expect(client.latencyMs).toBe(10);

    await vi.advanceTimersByTimeAsync(2_000); // the stale 4 s beat lands now
    expect(client.latencyMs).toBe(10);
    expect(client.quality).toBe("excellent");
    await client.disconnect();
  });
});

describe("verifier round 13 pins", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("an aborted probe that falls back to HTTP never reports failed over the newer probe", async () => {
    // forceReconnect mid-handshake aborts probe A (its ws resolves null), so
    // A continues into the HTTP fallback while probe B is in flight. Only the
    // generation check can stop A from reporting `failed` (no HTTP lane here)
    // under B's `connecting`.
    let dials = 0;
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: makeTransport({
        request: async () => {
          throw new Error("test: no http lane");
        },
        ws: () => {
          dials += 1;
          const channel = new ProbeWsChannel();
          channel.replyDelayMs = 2_000;
          return channel;
        },
      }),
      probeOnly: true,
    });
    const events: ConnectionStateEvent[] = [];
    client.on("state", (e) => events.push(e));
    client.connect();
    await vi.advanceTimersByTimeAsync(100);
    const cut = events.length;
    client.forceReconnect();
    await vi.advanceTimersByTimeAsync(2_500);
    expect(client.state).toBe("connected");
    expect(events.slice(cut).map((e) => e.state)).toEqual(["connecting", "connected"]); 
  });
});
