// Relay extension — the edge (webview/UI) side.
//
// Mirrors `plana-rpc-client`'s Rust `relay` module and `plana-tauri`'s
// bridge: one request/response function, one one-way function, and one inbound
// lane, canonical JSON-RPC 2.0 frames, the reserved `relay.*` system-control
// method names, and the hop context for chains. Every message is a whole wire
// frame — `kind`, `id`, `op_id`, `phase`, `seq`, `ref`, `params`, `result`,
// `error`, `expires_*` — plus the relay extension member, so a frame crosses a
// hop unchanged and an op frame keeps its handle end to end. A webview picks a
// transport (Tauri v2 global bridge or in-memory for tests) and speaks the same
// surface in every app.

import { newCallId } from "./client.js";
import type { JsonRpcErrorLike, OpPhase } from "./op.js";

/** Reserved system-control namespace (never forwarded). */
export const RELAY = "relay";

/** Pre-standardized `relay.*` method names (see docs/en/rpc/relay-profile.md). */
export const relayMethods = {
  netSetProxy: "relay.net.set_proxy",
  netConfigureEntrypoint: "relay.net.configure_entrypoint",
  connOpen: "relay.conn.open",
  fwdMap: "relay.fwd.map",
  fwdList: "relay.fwd.list",
  windowMinimize: "relay.window.minimize",
  windowMaximizeToggle: "relay.window.maximize_toggle",
  windowClose: "relay.window.close",
  windowState: "relay.window.state",
} as const;

/** Per-frame relay context: hop count for the loop guard + trace. */
export interface RelayContext {
  hops: number;
  via?: string[];
}

/** The four wire frame kinds (mirror of plana's `WireKind`). */
export type WireKind = "call" | "reply" | "event" | "op";

/**
 * One wire frame, member for member the `Frame` that plana exports from Rust
 * (`packages/plana/bindings/wire.ts`): a `call`/`reply` pair carries `id`, an
 * `event` carries `method` alone, and an `op` carries `op_id` + `phase` + `seq`
 * (plus `ref` on an answer and `expires_in`/`expires_at` on an op-accepting
 * reply). The edge never re-spells these; it adds one member of its own
 * ({@link EdgeFrame.relay}).
 */
export interface WireFrame {
  jsonrpc: string;
  kind: WireKind;
  id?: string | number | null;
  op_id?: string;
  phase?: OpPhase;
  seq?: number;
  ref?: number;
  method?: string;
  params?: unknown;
  result?: unknown;
  error?: JsonRpcErrorLike;
  expires_in?: number;
  expires_at?: number;
}

/**
 * One edge message: the whole wire frame plus the relay extension member.
 *
 * The relay member sits beside the frame's own members (the position the
 * profile puts the extension in), and is absent on a frame an edge
 * originates: `{jsonrpc, kind, op_id, phase, seq, method, relay: {hops, via}}`.
 * Nothing here is a second copy of the frame — a relay that steps a hop
 * changes `relay` and nothing else.
 */
export type EdgeFrame = WireFrame & { relay?: RelayContext };

/**
 * The far end of an edge channel (in an app: the relay host).
 *
 * `call` answers a request/response frame with its reply; `send` accepts a
 * one-way frame and produces nothing. The split is the point: an event or an
 * op frame never has to be smuggled back through a call's return value.
 */
export interface EdgeFarEnd {
  /** Request/response: answer `frame` with its reply, carrying the same `id`. */
  call(frame: EdgeFrame): Promise<WireFrame>;
  /** One-way: accept `frame` (an event, or an op). Nothing comes back. */
  send(frame: EdgeFrame): Promise<void>;
}

/** The transport contract any framework adapter implements. */
export interface EdgeTransport {
  /** Request/response lane: `call` → `reply`. */
  call(frame: EdgeFrame): Promise<WireFrame>;
  /** One-way lane: events and op frames (progress / ask / input / answer /
   * done / error). */
  send(frame: EdgeFrame): Promise<void>;
  /** Subscribe to the inbound lane with whole frames; returns an unsubscribe. */
  listen(handler: (frame: EdgeFrame) => void): () => void;
}

/**
 * True for the two one-way kinds (`event`, `op`): they travel `send` and never
 * produce a reply. `call` and `reply` are the request/response pair and travel
 * `call` — which is what lets a caller tell an event from an op without
 * guessing at the method name.
 */
export function isOneWay(frame: WireFrame): boolean {
  return frame.kind === "event" || frame.kind === "op";
}

/** The lane a frame belongs on, for the adapters' one shared guard. */
function laneOf(frame: WireFrame): "request/response" | "one-way" {
  return isOneWay(frame) ? "one-way" : "request/response";
}

/** Refuse a frame that belongs on the other lane, before it reaches a far end. */
function expectLane(frame: EdgeFrame, lane: "request/response" | "one-way"): void {
  const actual = laneOf(frame);
  if (actual !== lane) {
    throw new Error(`a ${frame.kind} frame belongs on the ${actual} lane, not the ${lane} lane`);
  }
}

/**
 * Accept `reply` as the answer to `request`: a `reply` frame carrying the
 * request's `id`. Adapters route every answer through this so correlation is
 * one rule rather than one per framework.
 */
function expectReply(request: EdgeFrame, reply: WireFrame): WireFrame {
  if (!reply || reply.kind !== "reply") {
    throw new Error(`edge call answer is not a reply frame: ${JSON.stringify(reply)}`);
  }
  if (reply.id !== request.id) {
    throw new Error("edge call answer id does not match the call id");
  }
  return reply;
}

/**
 * Complete a bridge payload into an edge frame. A pre-wire bridge emits
 * `{method, params}` for what wire v1 spells as an `event` frame, so the
 * adapter fills in the kind those payloads always stood for.
 */
function inboundFrame(payload: unknown): EdgeFrame | null {
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) return null;
  const object = payload as Record<string, unknown>;
  // A payload that already carries a kind is a whole frame; the object shape is
  // the frame shape, so the cast only re-attaches the interface name.
  if (typeof object.kind === "string") return object as unknown as EdgeFrame;
  if (typeof object.method !== "string") return null;
  const frame: EdgeFrame = { jsonrpc: "2.0", kind: "event", method: object.method };
  if (object.params !== undefined) frame.params = object.params;
  return frame;
}

/**
 * Tauri v2 transport: `bridge_call` / `bridge_send` invokes + the
 * `bridge_event` lane. Reads the strict v2 global shape
 * (`__TAURI__.core.invoke`).
 */
export function createTauriTransport(): EdgeTransport {
  const raw = (window as unknown as {
    __TAURI__?: {
      core?: { invoke?: (cmd: string, args?: Record<string, unknown>) => Promise<unknown> };
      event?: {
        listen?: (
          event: string,
          handler: (e: { payload: unknown }) => void,
        ) => Promise<() => void>;
      };
    };
  }).__TAURI__;
  const invoke = raw?.core?.invoke;
  const listen = raw?.event?.listen;
  if (!invoke || !listen) {
    throw new Error("tauri v2 global API unavailable (no withGlobalTauri shell)");
  }
  const subscribers = new Set<(frame: EdgeFrame) => void>();
  let wired = false;
  return {
    async call(frame) {
      expectLane(frame, "request/response");
      const answer = await invoke("bridge_call", {
        method: frame.method,
        params: frame.params ?? null,
        relay: frame.relay ?? null,
      });
      // A bridge that hands back a whole reply frame passes it through; one
      // that answers with the resolved value gets the reply frame completed
      // around the id the call went out with.
      const reply =
        answer && typeof answer === "object" && (answer as WireFrame).kind === "reply"
          ? (answer as WireFrame)
          : { jsonrpc: "2.0", kind: "reply", ...(frame.id !== undefined ? { id: frame.id } : {}), result: answer ?? null } satisfies WireFrame;
      return expectReply(frame, reply as WireFrame);
    },
    async send(frame) {
      expectLane(frame, "one-way");
      await invoke("bridge_send", { frame });
    },
    listen(handler) {
      if (!wired) {
        wired = true;
        void listen("bridge_event", (e) => {
          const frame = inboundFrame(e.payload);
          if (frame) for (const fn of subscribers) fn(frame);
        });
      }
      subscribers.add(handler);
      return () => subscribers.delete(handler);
    },
  };
}

/**
 * In-memory transport for tests and non-framework embedding: the far end is
 * dispatched inline, and `emit` is the far end's push side — it delivers whole
 * frames to every listener, so the inbound lane is testable without a shell.
 */
export function createMemoryTransport(
  far: EdgeFarEnd,
): EdgeTransport & { emit(frame: EdgeFrame): void } {
  const subscribers = new Set<(frame: EdgeFrame) => void>();
  return {
    async call(frame) {
      expectLane(frame, "request/response");
      return expectReply(frame, await far.call(frame));
    },
    async send(frame) {
      expectLane(frame, "one-way");
      await far.send(frame);
    },
    listen(handler) {
      subscribers.add(handler);
      return () => subscribers.delete(handler);
    },
    emit(frame) {
      for (const fn of [...subscribers]) fn(frame);
    },
  };
}

/** The edge client every UI surface shares. */
export class RelayClient {
  constructor(private transport: EdgeTransport) {}

  /**
   * One request/response call. The reply frame is returned whole: it carries
   * `result` / `error`, and for a deferred handler the op handle (`op_id` +
   * `expires_in`) — the caller decides what the answer means.
   */
  async call(method: string, params?: unknown, relay?: RelayContext): Promise<WireFrame> {
    const frame: EdgeFrame = { jsonrpc: "2.0", kind: "call", id: newCallId(), method };
    if (params !== undefined) frame.params = params;
    if (relay !== undefined) frame.relay = relay;
    return this.transport.call(frame);
  }

  /** Hand one one-way frame to the far end: an event, or an op frame. */
  send(frame: EdgeFrame): Promise<void> {
    return this.transport.send(frame);
  }

  /** Subscribe to the inbound lane (whole frames); returns an unsubscribe. */
  onFrame(handler: (frame: EdgeFrame) => void): () => void {
    return this.transport.listen(handler);
  }

  /** Typed helpers over the standard system-control battery. */
  setProxy(config: {
    scheme: "http" | "https" | "socks5";
    host: string;
    username?: string;
    password?: string;
  }): Promise<WireFrame> {
    return this.call(relayMethods.netSetProxy, config);
  }

  configureEntrypoint(url: string): Promise<WireFrame> {
    return this.call(relayMethods.netConfigureEntrypoint, { url });
  }

  fwdMap(namespacePrefix: string, endpoint: string): Promise<WireFrame> {
    return this.call(relayMethods.fwdMap, { namespacePrefix, endpoint });
  }

  fwdList(): Promise<WireFrame> {
    return this.call(relayMethods.fwdList);
  }

  windowMinimize(): Promise<WireFrame> {
    return this.call(relayMethods.windowMinimize);
  }

  windowMaximizeToggle(): Promise<WireFrame> {
    return this.call(relayMethods.windowMaximizeToggle);
  }

  windowClose(): Promise<WireFrame> {
    return this.call(relayMethods.windowClose);
  }

  windowState(): Promise<WireFrame> {
    return this.call(relayMethods.windowState);
  }
}
