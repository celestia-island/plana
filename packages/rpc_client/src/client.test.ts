import { afterEach, describe, expect, it, vi } from "vitest";
import type { SseChannel, SseOptions, Transport, TransportResponse, WsChannel, WsOptions, WsReadyState } from "@celestia-island/tairitsu-transport";
import { RpcClient, RpcError } from "./client.js";

/**
 * RpcError.code threading (L67 fix, Layer-1).
 *
 * Both request lanes (WS frame and HTTP body) already READ
 * `error.code` to classify `kind` (-32002/-32005 → forbidden) but used
 * to drop it on the floor — so web consumers could only string-match
 * message prose, which the web wire shape never embeds the code into.
 * These tests feed REAL envelope shapes (the exact JSON the server
 * sends; only the socket layer is faked, per the seam rule that mocks
 * may only play the far side) and assert the code survives onto the
 * rejected RpcError.
 */

function jsonResponse(status: number, body: unknown): TransportResponse {
  const text = JSON.stringify(body);
  return {
    ok: status < 400,
    status,
    statusText: "",
    headers: new Headers(),
    text: async () => text,
    // biome-ignore lint/suspicious/noExplicitAny: test fake matches the contract's <T> shape
    json: async <T = unknown>() => body as T,
  };
}

function httpOnlyTransport(status: number, body: unknown): Transport {
  return {
    request: async () => jsonResponse(status, body),
    openWs: () => {
      throw new Error("test: ws not expected on this lane");
    },
    openSse: () => {
      throw new Error("test: sse not expected on this lane");
    },
  };
}

/**
 * A WS channel that is already open and records outbound frames so the
 * test can answer with a same-id envelope — the shape a real server
 * emits. `onOpen` fires synchronously so the progressive-connect ladder
 * adopts this channel on its first round without waiting on real
 * timers.
 */
class FakeOpenWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  readonly sent: string[] = [];
  private messageHandler: ((data: string | ArrayBuffer) => void) | null = null;

  send(frame: string): void {
    this.sent.push(frame);
  }
  close(): void {
    this.readyState = "closed";
  }
  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }
  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.messageHandler = cb;
    return () => {
      this.messageHandler = null;
    };
  }
  onClose(): () => void {
    return () => {};
  }
  onError(): () => void {
    return () => {};
  }
  /** Deliver a server-shaped frame into the client. */
  deliver(data: unknown): void {
    this.messageHandler?.(JSON.stringify(data));
  }
}

function wsClient(): Promise<{ client: RpcClient; ws: FakeOpenWsChannel }> {
  const ws = new FakeOpenWsChannel();
  const transport: Transport = {
    request: async () => {
      throw new Error("test: http not expected on this lane");
    },
    openWs: () => ws,
    openSse: () => {
      throw new Error("test: sse not expected on this lane");
    },
  };
  const client = new RpcClient({
    baseUrl: "https://backend.example.com",
    getToken: () => "token-1",
    transport,
  });
  client.connect();
  // connect() flips the tier to "poll" for the ladder's first round and
  // only adopts ws when the race settles (the losing sentinel holds the
  // round open for its full attempt timeout). Calls made before the
  // "connected (ws)" state would silently ride HTTP — wait for adoption.
  return new Promise((resolve) => {
    const off = client.on("state", (e) => {
      if (e.state === "connected" && e.transportTier === "ws") {
        off();
        resolve({ client, ws });
      }
    });
  });
}

async function wsCallExpectError(envelope: {
  code: number;
  message: string;
}): Promise<RpcError> {
  const { client, ws } = await wsClient();
  try {
    const pending = client.call("demo.method", { a: 1 });
    // Let the send loop flush, then answer with the request's own id. The first
    // frame on a connection is the `rpc.negotiate` handshake, so the call is the
    // LAST frame on the wire (this fake never answers the handshake: the client
    // falls back to the legacy dialect, which is what a pre-wire server serves).
    await new Promise((r) => setTimeout(r, 0));
    const req = JSON.parse(ws.sent[ws.sent.length - 1]) as { id: string };
    ws.deliver({
      jsonrpc: "2.0",
      id: req.id,
      error: { code: envelope.code, message: envelope.message },
    });
    await pending;
    throw new Error("expected the call to reject");
  } catch (e) {
    if (e instanceof RpcError) return e;
    throw e;
  } finally {
    await client.disconnect();
  }
}

describe("RpcError.code threading (HTTP body envelope)", () => {
  it("carries a not-found gate code (-32001) through to the rejected error", async () => {
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: httpOnlyTransport(200, {
        jsonrpc: "2.0",
        id: "http-1",
        error: { code: -32001, message: "revision not found (or not an applied content revision)" },
      }),
    });
    const err = await client.call("panel.revision.get", {}).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RpcError);
    const rpcErr = err as RpcError;
    expect(rpcErr.kind).toBe("rpc");
    expect(rpcErr.code).toBe(-32001);
    expect(rpcErr.message).toBe("revision not found (or not an applied content revision)");
  });

  it("keeps the forbidden classification (-32002) AND exposes the code", async () => {
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: httpOnlyTransport(200, {
        jsonrpc: "2.0",
        id: "http-2",
        error: { code: -32002, message: "workspace role gate refused" },
      }),
    });
    const err = await client.call("admin.rbac.listGroups", {}).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RpcError);
    const rpcErr = err as RpcError;
    expect(rpcErr.kind).toBe("forbidden");
    expect(rpcErr.code).toBe(-32002);
  });

  it("leaves code undefined when the envelope carries no code", async () => {
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: httpOnlyTransport(200, {
        jsonrpc: "2.0",
        id: "http-3",
        error: { message: "legacy server without codes" },
      }),
    });
    const err = await client.call("legacy.method", {}).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RpcError);
    const rpcErr = err as RpcError;
    expect(rpcErr.kind).toBe("rpc");
    expect(rpcErr.code).toBeUndefined();
  });
});

describe("RpcError.code threading (WS frame envelope)", () => {
  it("carries the generic-upstream code (-32003) on the WS lane too", async () => {
    const err = await wsCallExpectError({ code: -32003, message: "upstream blew up" });
    expect(err.kind).toBe("rpc");
    expect(err.code).toBe(-32003);
    expect(err.message).toBe("upstream blew up");
  });

  it("forbidden classification on the WS lane keeps its code (-32005)", async () => {
    const err = await wsCallExpectError({ code: -32005, message: "platform proxy grant missing" });
    expect(err.kind).toBe("forbidden");
    expect(err.code).toBe(-32005);
  });
});

describe("success path untouched", () => {
  it("still resolves envelope results without inventing errors", async () => {
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      getToken: () => null,
      transport: httpOnlyTransport(200, {
        jsonrpc: "2.0",
        id: "http-ok",
        result: { value: 42 },
      }),
    });
    await expect(client.call<{ value: number }>("ok.method", {})).resolves.toEqual({ value: 42 });
  });
});

// ── SSE URL credential + scope (the ?token= precedent from the WS URL) ──

/**
 * An SSE channel that is already open and RECORDS the URL it was opened
 * with — the assertion surface for the URL-construction contract. `onOpen`
 * fires synchronously so the progressive-connect ladder adopts the sse tier
 * on its first round (the ws/poll fakes below throw, so sse wins the race).
 * MUT:sse-onopen-sync — making onOpen a no-op strands both cases in
 * `connecting` and reddens them (verified before this anchor was written).
 */
class RecordingOpenSseChannel implements SseChannel {
  readyState: "open" | "closed" = "open";
  static lastUrl: string | null = null;
  constructor(url: string) {
    RecordingOpenSseChannel.lastUrl = url;
  }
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

function sseClient(rpcPath: string): Promise<RpcClient> {
  const transport: Transport = {
    request: async () => {
      throw new Error("test: http not expected on this lane");
    },
    openWs: () => {
      throw new Error("test: ws not expected on this lane");
    },
    openSse: (url: string) => new RecordingOpenSseChannel(url),
  };
  const client = new RpcClient({
    baseUrl: "https://backend.example.com",
    rpcPath,
    getToken: () => "sse&tok=en=1",
    transport,
  });
  client.connect();
  return new Promise((resolve) => {
    const off = client.on("state", (e) => {
      if (e.state === "connected" && e.transportTier === "sse") {
        off();
        resolve(client);
      }
    });
  });
}

describe("SSE URL construction (credential + scope on the URL)", () => {
  afterEach(() => { RecordingOpenSseChannel.lastUrl = null; });

  it("carries the token, the session id and the rpcPath's workspace query", async () => {
    const client = await sseClient("/api/rpc?workspace=ws-123");
    const url = RecordingOpenSseChannel.lastUrl ?? "";
    expect(url.startsWith("https://backend.example.com/api/rpc/events?")).toBe(true);
    const params = new URLSearchParams(url.split("?")[1] ?? "");
    expect(params.get("token")).toBe("sse&tok=en=1");
    expect(params.get("workspace")).toBe("ws-123");
    expect(params.get("session")).toBeTruthy();
    await client.disconnect();
  });

  it("still opens without a token (an unauthenticated host answers for itself)", async () => {
    const transport: Transport = {
      request: async () => {
        throw new Error("test: http not expected on this lane");
      },
      openWs: () => {
        throw new Error("test: ws not expected on this lane");
      },
      openSse: (url: string) => new RecordingOpenSseChannel(url),
    };
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      rpcPath: "/api/rpc",
      getToken: () => null,
      transport,
    });
    client.connect();
    await new Promise((resolve) => {
      const off = client.on("state", (e) => {
        if (e.state === "connected" && e.transportTier === "sse") {
          off();
          resolve(null);
        }
      });
    });
    const params = new URLSearchParams(
      (RecordingOpenSseChannel.lastUrl ?? "").split("?")[1] ?? "",
    );
    expect(params.get("token")).toBeNull();
    expect(params.get("session")).toBeTruthy();
    await client.disconnect();
  });
});

// ── Credential placement (wsAuth): URL query by default, header on request ──

/** What the transport was asked to open, per tier — the assertion surface. */
interface Opened {
  ws: { url: string; opts: WsOptions | undefined }[];
  sse: { url: string; opts: SseOptions | undefined }[];
}

function recordingTransport(opened: Opened, wsWins: boolean): Transport {
  return {
    request: async () => {
      throw new Error("test: http not expected on this lane");
    },
    openWs: (url, opts) => {
      opened.ws.push({ url, opts });
      if (!wsWins) throw new Error("test: ws not expected on this lane");
      return new FakeOpenWsChannel();
    },
    openSse: (url, opts) => {
      opened.sse.push({ url, opts });
      return new RecordingOpenSseChannel(url);
    },
  };
}

/**
 * Connect through a recording transport and resolve once any tier is
 * adopted. The negotiate budget is short so a fake channel that stays
 * silent on the handshake cannot hold the case for the default 5 s.
 */
async function connectedClient(
  opts: { wsAuth?: "query" | "header"; wsWins: boolean; token?: string | null },
): Promise<{ client: RpcClient; opened: Opened }> {
  const opened: Opened = { ws: [], sse: [] };
  const client = new RpcClient({
    baseUrl: "https://backend.example.com",
    rpcPath: "/api/rpc?workspace=ws-123",
    getToken: () => (opts.token === undefined ? "tok en&1" : opts.token),
    wsAuth: opts.wsAuth,
    negotiateTimeoutMs: 50,
    transport: recordingTransport(opened, opts.wsWins),
  });
  client.connect();
  await new Promise((resolve) => {
    const off = client.on("state", (e) => {
      if (e.state === "connected") {
        off();
        resolve(null);
      }
    });
  });
  return { client, opened };
}

describe("Credential placement (wsAuth)", () => {
  // Pinned below: in header mode the token never appears in an open URL — not
  // on the first attempt, not on a recovery. Mutation anchors: MUT:M7a (the
  // WS header only on the first attempt) and MUT:M7b (the SSE header only on
  // the first round), both killed by client.wsauth.test.ts.
  it("default keeps the credential on the WS URL (a browser WebSocket cannot send headers)", async () => {
    const { client, opened } = await connectedClient({ wsWins: true });
    expect(opened.ws).toHaveLength(1);
    const [call] = opened.ws;
    expect(call.url).toBe("wss://backend.example.com/api/rpc?workspace=ws-123&token=tok%20en%261");
    expect(call.opts).toBeUndefined();
    await client.disconnect();
  });

  it("'header' sends the Bearer on the upgrade and leaves the URL untouched", async () => {
    const { client, opened } = await connectedClient({ wsAuth: "header", wsWins: true });
    const [call] = opened.ws;
    expect(call.url).toBe("wss://backend.example.com/api/rpc?workspace=ws-123");
    expect(call.opts).toEqual({ headers: { Authorization: "Bearer tok en&1" }, auth: "none" });
    await client.disconnect();
  });

  it("'header' does the same on the SSE tier", async () => {
    const { client, opened } = await connectedClient({ wsAuth: "header", wsWins: false });
    expect(opened.sse).toHaveLength(1);
    const [call] = opened.sse;
    expect(call.url.startsWith("https://backend.example.com/api/rpc/events?")).toBe(true);
    const params = new URLSearchParams(call.url.split("?")[1] ?? "");
    expect(params.get("token")).toBeNull();
    expect(params.get("workspace")).toBe("ws-123");
    expect(params.get("session")).toBeTruthy();
    expect(call.opts).toEqual({ headers: { Authorization: "Bearer tok en&1" }, auth: "none" });
    await client.disconnect();
  });

  it("'header' without a token sends no Authorization and no ?token=", async () => {
    const { client, opened } = await connectedClient({ wsAuth: "header", wsWins: true, token: null });
    expect(opened.ws).toHaveLength(0);
    const [call] = opened.sse;
    const params = new URLSearchParams(call.url.split("?")[1] ?? "");
    expect(params.get("token")).toBeNull();
    expect(call.opts).toBeUndefined();
    await client.disconnect();
  });

  it("'header' on the default browser transport warns that nothing can carry the credential", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      new RpcClient({
        baseUrl: "https://backend.example.com",
        getToken: () => "tok en&1",
        wsAuth: "header",
      }).disconnect();
      expect(warn).toHaveBeenCalledTimes(1);
      expect(String(warn.mock.calls[0]?.[0])).toMatch(/header-capable transport/);
      // A given transport is the caller's statement that it can carry the
      // header: the same options with one stay silent.
      new RpcClient({
        baseUrl: "https://backend.example.com",
        getToken: () => "tok en&1",
        wsAuth: "header",
        transport: recordingTransport({ ws: [], sse: [] }, true),
      }).disconnect();
      expect(warn).toHaveBeenCalledTimes(1);
    } finally {
      warn.mockRestore();
    }
  });

  it("an explicit 'query' on the default browser transport stays silent", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      new RpcClient({ baseUrl: "https://backend.example.com", getToken: () => "tok en&1", wsAuth: "query" }).disconnect();
      new RpcClient({ baseUrl: "https://backend.example.com", getToken: () => "tok en&1" }).disconnect();
      expect(warn).not.toHaveBeenCalled();
    } finally {
      warn.mockRestore();
    }
  });
});
