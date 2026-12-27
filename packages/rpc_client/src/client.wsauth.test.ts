import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { TransportError } from "@celestia-island/tairitsu-transport";
import type { SseChannel, SseOptions, SseReadyState, Transport, WsChannel, WsCloseInfo, WsOptions, WsReadyState } from "@celestia-island/tairitsu-transport";
import { RpcClient } from "./client.js";

// Credential placement across recovery, and the explicit "query" opt-out (the
// mutation lane of #700 found these unpinned: a header-only-on-first-attempt
// mutant and a literal-"query"-treated-as-header mutant both survived).

class ProbeWsChannel implements WsChannel {
  readyState: WsReadyState = "open";
  private closeCb: ((info: WsCloseInfo) => void) | null = null;
  send(): void {}
  close(): void { this.readyState = "closed"; }
  onOpen(cb: () => void): () => void { cb(); return () => {}; }
  onMessage(): () => void { return () => {}; }
  onClose(cb: (info: WsCloseInfo) => void): () => void { this.closeCb = cb; return () => { this.closeCb = null; }; }
  onError(): () => void { return () => {}; }
  /** Server-side drop: the client did not call close() itself. */
  drop(): void { this.readyState = "closed"; this.closeCb?.({ code: 1006, reason: "gone", wasClean: false }); }
}

class ProbeSseChannel implements SseChannel {
  readyState: SseReadyState = "open";
  private errorCb: ((err: unknown) => void) | null = null;
  onOpen(cb: () => void): () => void { cb(); return () => {}; }
  onEvent(): () => void { return () => {}; }
  onError(cb: (err: unknown) => void): () => void { this.errorCb = cb; return () => { this.errorCb = null; }; }
  close(): void { this.readyState = "closed"; }
  fireError(): void { this.errorCb?.(new TransportError("channel-closed", "gone")); }
}

interface Opened {
  ws: { url: string; opts: WsOptions | undefined }[];
  sse: { url: string; opts: SseOptions | undefined }[];
}

function probeTransport(opened: Opened, wsWins: boolean, wsChannels: ProbeWsChannel[], sseChannels: ProbeSseChannel[]): Transport {
  return {
    request: async () => { throw new Error("probe: http not expected on this lane"); },
    openWs: (url, opts) => {
      opened.ws.push({ url, opts });
      if (!wsWins) throw new Error("probe: ws not expected on this lane");
      const ch = new ProbeWsChannel();
      wsChannels.push(ch);
      return ch;
    },
    openSse: (url, opts) => {
      opened.sse.push({ url, opts });
      const ch = new ProbeSseChannel();
      sseChannels.push(ch);
      return ch;
    },
  };
}

const TOKEN = "tok en&1";
const HEADER = { headers: { Authorization: `Bearer ${TOKEN}` }, auth: "none" as const };

describe("Credential placement (wsAuth): recovery and the explicit 'query'", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  it("'header' keeps the Bearer off the URL when the WS tier reconnects", async () => {
    const opened: Opened = { ws: [], sse: [] };
    const wsChannels: ProbeWsChannel[] = [];
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      rpcPath: "/api/rpc?workspace=ws-123",
      getToken: () => TOKEN,
      wsAuth: "header",
      negotiateTimeoutMs: 50,
      transport: probeTransport(opened, true, wsChannels, []),
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("ws");
    expect(wsChannels).toHaveLength(1);

    wsChannels[0]!.drop();
    await vi.advanceTimersByTimeAsync(3_000);
    expect(client.state).toBe("connected");
    expect(opened.ws.length).toBeGreaterThanOrEqual(2);
    for (const call of opened.ws) {
      expect(call.url).toBe("wss://backend.example.com/api/rpc?workspace=ws-123");
      expect(call.opts).toEqual(HEADER);
    }
    // The warning is the constructor's, for a transport that cannot carry the
    // header; a dial or a reconnect on a capable transport says nothing.
    expect(warn).not.toHaveBeenCalled();
    warn.mockRestore();
    await client.disconnect();
  });

  it("'header' keeps the Bearer off the URL when the SSE tier recovers", async () => {
    const opened: Opened = { ws: [], sse: [] };
    const sseChannels: ProbeSseChannel[] = [];
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      rpcPath: "/api/rpc?workspace=ws-123",
      getToken: () => TOKEN,
      wsAuth: "header",
      negotiateTimeoutMs: 50,
      transport: probeTransport(opened, false, [], sseChannels),
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(client.state).toBe("connected");
    expect(client.transportTier).toBe("sse");
    expect(sseChannels).toHaveLength(1);

    sseChannels[0]!.fireError();
    await vi.advanceTimersByTimeAsync(3_000);
    expect(client.state).toBe("connected");
    expect(opened.sse.length).toBeGreaterThanOrEqual(2);
    for (const call of opened.sse) {
      const params = new URLSearchParams(call.url.split("?")[1] ?? "");
      expect(params.get("token")).toBeNull();
      expect(call.opts).toEqual(HEADER);
    }
    await client.disconnect();
  });

  it("an explicit 'query' keeps the credential on the WS URL and sends no header", async () => {
    const opened: Opened = { ws: [], sse: [] };
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      rpcPath: "/api/rpc?workspace=ws-123",
      getToken: () => TOKEN,
      wsAuth: "query",
      negotiateTimeoutMs: 50,
      transport: probeTransport(opened, true, [], []),
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(client.state).toBe("connected");
    expect(opened.ws).toHaveLength(1);
    expect(opened.ws[0]!.url).toBe("wss://backend.example.com/api/rpc?workspace=ws-123&token=tok%20en%261");
    expect(opened.ws[0]!.opts).toBeUndefined();
    await client.disconnect();
  });

  it("an explicit 'query' keeps the credential on the SSE URL and sends no header", async () => {
    const opened: Opened = { ws: [], sse: [] };
    const client = new RpcClient({
      baseUrl: "https://backend.example.com",
      rpcPath: "/api/rpc?workspace=ws-123",
      getToken: () => TOKEN,
      wsAuth: "query",
      negotiateTimeoutMs: 50,
      transport: probeTransport(opened, false, [], []),
    });
    client.connect();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(client.state).toBe("connected");
    expect(opened.sse).toHaveLength(1);
    const params = new URLSearchParams(opened.sse[0]!.url.split("?")[1] ?? "");
    expect(params.get("token")).toBe(TOKEN);
    expect(opened.sse[0]!.opts).toBeUndefined();
    await client.disconnect();
  });
});
