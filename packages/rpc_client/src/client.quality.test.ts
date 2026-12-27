import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  SseChannel,
  Transport,
  TransportResponse,
  WsChannel,
  WsReadyState,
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
    // verdict is not.
    expect(states).toEqual(["connected"]);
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
    expect(events.map((e) => e.state)).toEqual(["connected"]);
    expect(events[0]).toMatchObject({ state: "connected", transportTier: "poll", degraded: false });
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
    client.connect();
    await flushMicrotasks();

    expect(client.state).toBe("failed");
    expect(client.quality).toBe("unknown");
    expect(client.degraded).toBe(false);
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

  /** The minimal browser lifecycle surface the client binds its resume edges
   *  to (the same stub the liveness suite uses). */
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