import { afterEach, describe, expect, it } from "vitest";
import type {
  Transport,
  TransportRequest,
  TransportResponse,
  WsChannel,
  WsCloseInfo,
  WsReadyState,
} from "@celestia-island/tairitsu-transport";
import { RpcClient, type RpcClientOpts } from "./client.js";
import { ClientFeatures } from "./dialect.js";
import { RpcError } from "./error.js";
import { OpError } from "./op.js";

/**
 * The wire half of the client, against a fake peer that plays ONLY the far side of
 * the socket (the seam rule: mocks may not re-implement the subject).
 *
 * Four quadrants, the op channel and the event hub all live here, because every one
 * of them is decided by what the peer answers on the handshake:
 *
 * - kind ↔ legacy dialect,
 * - a peer that speaks `rpc.negotiate` ↔ one that does not (it answers -32601, the
 *   shape a pre-wire release serves),
 * - and the client's own declaration, which is half of the dialect decision.
 */

const OP_ID = "b4e1c2d3-4567-4abc-8def-012345678901";
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

type Frame = Record<string, unknown>;

interface PeerOptions {
  /** "dual" answers the handshake, "refuse" answers -32601 (a pre-wire server),
   *  "silent" never answers (the handshake times out). */
  handshake?: "dual" | "refuse" | "silent";
  serverFeatures?: string[];
  /** Echo the client's declaration back (default) or record nothing. */
  echoDeclared?: boolean;
  wireMode?: "legacy" | "dual" | "strict";
}

class FakeChannel implements WsChannel {
  readyState: WsReadyState = "open";
  readonly sent: Frame[] = [];
  readonly #peer: FakePeer;
  #message: ((data: string | ArrayBuffer) => void) | null = null;
  #close: ((info: WsCloseInfo) => void) | null = null;

  constructor(peer: FakePeer) {
    this.#peer = peer;
  }

  send(frame: string): void {
    const parsed = JSON.parse(frame) as Frame;
    this.sent.push(parsed);
    // Deliver out of band, like a socket: the reply must never land inside send().
    queueMicrotask(() => this.#peer.receive(this, parsed));
  }

  close(): void {
    const wasOpen = this.readyState === "open";
    this.readyState = "closed";
    if (wasOpen) this.#close?.({ code: 1006, reason: "test close", wasClean: false });
  }

  onOpen(cb: () => void): () => void {
    cb();
    return () => {};
  }
  onMessage(cb: (data: string | ArrayBuffer) => void): () => void {
    this.#message = cb;
    return () => { this.#message = null; };
  }
  onClose(cb: (info: WsCloseInfo) => void): () => void {
    this.#close = cb;
    return () => { this.#close = null; };
  }
  onError(): () => void {
    return () => {};
  }

  deliver(frame: unknown): void {
    this.#message?.(JSON.stringify(frame));
  }
}

interface SubscriptionAnswer {
  topic: string;
  subscribed: boolean;
  subscriptions: number;
}

class FakePeer {
  readonly channels: FakeChannel[] = [];
  /** Every non-handshake frame the client sent, in order, across connections. */
  readonly calls: Frame[] = [];
  /** Per-connection hub bookkeeping, so `event.subscribe` behaves like the real one. */
  readonly topics = new Map<FakeChannel, Set<string>>();
  onCall: ((frame: Frame, channel: FakeChannel) => void) | null = null;

  constructor(private readonly options: PeerOptions = {}) {}

  transport(): Transport {
    return {
      request: async () => {
        throw new Error("test: http not expected on the ws lane");
      },
      openWs: () => {
        const channel = new FakeChannel(this);
        this.channels.push(channel);
        return channel;
      },
      openSse: () => {
        throw new Error("test: sse not expected on this lane");
      },
    };
  }

  get channel(): FakeChannel {
    const channel = this.channels[this.channels.length - 1];
    if (!channel) throw new Error("test: no connection was dialed");
    return channel;
  }

  receive(channel: FakeChannel, frame: Frame): void {
    if (frame.method === "rpc.negotiate") {
      this.#answerNegotiate(channel, frame);
      return;
    }
    this.calls.push(frame);
    const joined = this.topics.get(channel) ?? new Set<string>();
    this.topics.set(channel, joined);
    if (frame.method === "event.subscribe" || frame.method === "event.unsubscribe") {
      const topic = String((frame.params as { topic?: unknown } | undefined)?.topic ?? "");
      if (frame.method === "event.subscribe") joined.add(topic);
      else joined.delete(topic);
      channel.deliver({
        jsonrpc: "2.0",
        kind: "reply",
        id: frame.id,
        result: {
          topic,
          subscribed: true,
          removed: frame.method === "event.unsubscribe",
          subscriptions: joined.size,
        },
      });
      return;
    }
    this.onCall?.(frame, channel);
  }

  #answerNegotiate(channel: FakeChannel, frame: Frame): void {
    const mode = this.options.handshake ?? "dual";
    if (mode === "silent") return;
    if (mode === "refuse") {
      // The legacy shape a pre-wire release serves: no `kind`, an error object.
      channel.deliver({ jsonrpc: "2.0", id: frame.id, error: { code: -32601, message: "method not found" } });
      return;
    }
    const declared = (frame.params as { features?: unknown } | undefined)?.features ?? [];
    channel.deliver({
      jsonrpc: "2.0",
      kind: "reply",
      id: frame.id,
      result: {
        protocol_version: 1,
        features: this.options.serverFeatures ?? ["kind", "op", "event-fanout"],
        client_features: this.options.echoDeclared === false ? [] : declared,
        wire_mode: this.options.wireMode ?? "dual",
      },
    });
  }
}

const clients: RpcClient[] = [];

afterEach(async () => {
  while (clients.length > 0) {
    await clients.pop()?.disconnect();
  }
});

function flush(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

async function waitFor(predicate: () => boolean, timeoutMs = 6_000): Promise<void> {
  const started = Date.now();
  while (!predicate()) {
    if (Date.now() - started > timeoutMs) throw new Error("timed out waiting for the client");
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}

/** Connect a client over the fake peer and wait until the ws tier is adopted — which
 * only happens after the handshake settled the dialect. */
async function connectPeer(
  options: PeerOptions & { clientOptions?: Partial<RpcClientOpts> } = {},
): Promise<{ peer: FakePeer; client: RpcClient }> {
  const peer = new FakePeer(options);
  const client = new RpcClient({
    baseUrl: "https://backend.example.com",
    getToken: () => "token-1",
    transport: peer.transport(),
    // Keep the keepalive out of the way unless a test is about the heartbeat.
    heartbeatInterval: 60_000,
    heartbeatTimeout: 60_000,
    ...options.clientOptions,
  });
  clients.push(client);
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("the ws tier never became connected")), 5_000);
    const off = client.on("state", (event) => {
      if (event.state === "connected" && event.transportTier === "ws") {
        clearTimeout(timer);
        off();
        resolve();
      }
    });
    client.connect();
  });
  return { peer, client };
}

/** Complete one deferred-capable call and return the accepted handle. */
async function acceptOp(client: RpcClient, peer: FakePeer, method: string): Promise<Frame> {
  const answer = client.call<Frame>(method, {});
  await flush();
  const request = [...peer.calls].reverse().find((frame) => frame.method === method);
  if (!request) throw new Error("the call never reached the peer");
  peer.channel.deliver({
    jsonrpc: "2.0",
    kind: "reply",
    id: request.id,
    op_id: OP_ID,
    expires_in: 600,
  });
  return answer;
}

/** One server-originated op frame. */
function serverOpFrame(seq: number, phase: string, extra: Frame = {}): Frame {
  return {
    jsonrpc: "2.0",
    kind: "op",
    op_id: OP_ID,
    phase,
    seq,
    method: "slow.task",
    ...(phase === "error" ? { error: { code: -32055, message: "cancelled" } } : {}),
    ...extra,
  };
}

describe("the negotiated dialect (four quadrants)", () => {
  it("speaks kind against a peer that answers the handshake, and folds an acceptance", async () => {
    const { peer, client } = await connectPeer();
    expect(client.negotiated?.wireMode).toBe("dual");
    expect(client.dialect).toBe("kind");
    // The declaration rides the handshake: op implies kind, fan-out is opt-in.
    expect(peer.channel.sent[0]).toMatchObject({
      kind: "call",
      method: "rpc.negotiate",
      params: { protocol_version: 1, features: ["kind", "op", "client-events"] },
    });

    const answer = client.call<Frame>("slow.task", { a: 1 });
    await flush();
    const request = peer.calls[0]!;
    expect(request).toMatchObject({ jsonrpc: "2.0", kind: "call", method: "slow.task", params: { a: 1 } });
    expect(String(request.id)).toMatch(UUID);

    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "reply",
      id: request.id,
      op_id: OP_ID,
      expires_in: 1800,
      expires_at: 1_700_000_000_000,
    });
    // The kind acceptance (handle on the frame) is folded into the one object shape a
    // legacy server already answered.
    await expect(answer).resolves.toEqual({
      op_id: OP_ID,
      expires_in: 1800,
      expires_at: 1_700_000_000_000,
    });
  });

  it("downgrades to legacy against a peer without the handshake (-32601)", async () => {
    const { peer, client } = await connectPeer({ handshake: "refuse" });
    expect(client.dialect).toBe("legacy");
    expect(peer.channel.sent[0]).toMatchObject({ kind: "call", method: "rpc.negotiate" });

    const answer = client.call<Frame>("demo.method", { b: 2 });
    await flush();
    const request = peer.calls[0]!;
    // A bare JSON-RPC request: no kind, still a canonical UUID id.
    expect(request.kind).toBeUndefined();
    expect(request.jsonrpc).toBe("2.0");
    expect(String(request.id)).toMatch(UUID);

    peer.channel.deliver({ jsonrpc: "2.0", id: request.id, result: { ok: true } });
    await expect(answer).resolves.toEqual({ ok: true });
  });

  it("stays legacy when the client declares no kind, however capable the peer is", async () => {
    // The dialect needs BOTH halves: a server may not push a shape the peer never
    // promised to read.
    const { peer, client } = await connectPeer({
      clientOptions: { features: ClientFeatures.of("client-events") },
    });
    expect(client.negotiated?.server.has("kind")).toBe(true);
    expect(client.dialect).toBe("legacy");

    const answer = client.call<Frame>("demo.method", {});
    await flush();
    expect(peer.calls[0]!.kind).toBeUndefined();
    peer.channel.deliver({ jsonrpc: "2.0", id: peer.calls[0]!.id, result: 1 });
    await expect(answer).resolves.toBe(1);
  });

  it("keeps the legacy assumption when the peer never answers the handshake", async () => {
    const { client } = await connectPeer({
      handshake: "silent",
      clientOptions: { negotiateTimeoutMs: 50 },
    });
    expect(client.negotiated).not.toBeNull();
    expect(client.dialect).toBe("legacy");
    expect(client.state).toBe("connected");
  });
});

describe("the op channel", () => {
  it("routes frames by handle and reports a replayed seq once", async () => {
    const { peer, client } = await connectPeer();
    await acceptOp(client, peer, "slow.task");
    const session = client.op(OP_ID);
    expect(session.method).toBe("slow.task");

    peer.channel.deliver(serverOpFrame(1, "progress", { params: { step: 1 } }));
    peer.channel.deliver(serverOpFrame(1, "progress", { params: { step: 1 } }));
    peer.channel.deliver(serverOpFrame(2, "done", { result: { ok: true } }));

    await expect(session.next()).resolves.toMatchObject({ phase: "progress", seq: 1 });
    await expect(session.next()).rejects.toMatchObject({ kind: "seq_replayed", expected: 2, got: 1 });
    await expect(session.next()).resolves.toMatchObject({ phase: "done", seq: 2 });
    // The terminal frame is delivered exactly once.
    await expect(session.next()).rejects.toMatchObject({ kind: "ended" });
  });

  it("answers an ask with its ref and keeps one client seq across sessions", async () => {
    const { peer, client } = await connectPeer();
    await acceptOp(client, peer, "slow.task");
    const writer = client.op(OP_ID);
    const second = client.op(OP_ID);

    peer.channel.deliver(serverOpFrame(1, "ask", { params: { question: "ok?" } }));
    await expect(writer.next()).resolves.toMatchObject({ phase: "ask", seq: 1 });

    expect(await writer.answer(1, { yes: true })).toBe(1);
    await flush();
    expect(peer.calls.find((frame) => frame.phase === "answer")).toMatchObject({
      kind: "op",
      op_id: OP_ID,
      phase: "answer",
      seq: 1,
      ref: 1,
      method: "slow.task",
      params: { yes: true },
    });

    // The server enforces one client sequence per OP, not per session.
    expect(await second.sendInput({ more: 1 })).toBe(2);
    // Dropping every session and rebuilding one must continue the counter: the
    // server settles a live op as failed on a replayed seq.
    const rebuilt = client.op(OP_ID);
    expect(await rebuilt.sendInput({ more: 2 })).toBe(3);
  });

  it("keeps frames that arrived before a session existed", async () => {
    const { peer, client } = await connectPeer();
    await acceptOp(client, peer, "slow.task");
    // A fast op pushes its whole life before the caller has built a session.
    peer.channel.deliver(serverOpFrame(1, "progress"));
    peer.channel.deliver(serverOpFrame(2, "done", { result: 7 }));

    const session = client.op(OP_ID);
    await expect(session.next()).resolves.toMatchObject({ phase: "progress", seq: 1 });
    await expect(session.next()).resolves.toMatchObject({ phase: "done", result: 7 });
  });

  it("falls back to op.status when the terminal frame was dropped", async () => {
    const { peer, client } = await connectPeer({ clientOptions: { opPollInitialMs: 25 } });
    await acceptOp(client, peer, "slow.task");
    peer.onCall = (frame, channel) => {
      if (frame.method !== "op.status") return;
      channel.deliver({
        jsonrpc: "2.0",
        kind: "reply",
        id: frame.id,
        result: {
          op_id: OP_ID,
          status: "completed",
          method: "slow.task",
          expires_in: 100,
          cancel_requested: false,
          result: { ok: true },
          attached: true,
          pending_asks: [],
          next_seq: 3,
          input_bytes: 0,
        },
      });
    };
    // Delivery on the push lane is at most once: nothing ever arrives here.
    await expect(client.op(OP_ID).awaitDone(3_000)).resolves.toMatchObject({
      status: "completed",
      result: { ok: true },
    });
  });



  it("waits out a deadline beyond the 32-bit timer range instead of failing at once", async () => {
    // setTimeout overflows past 2^31-1 ms and fires on the next tick: an absurd
    // deadline used to answer "deadline" in milliseconds. Rust clamps; so must we.
    const { peer, client } = await connectPeer({ clientOptions: { opPollInitialMs: 25 } });
    await acceptOp(client, peer, "slow.task");
    peer.onCall = (frame, channel) => {
      if (frame.method !== "op.status") return;
      // The answer is deliberately slower than the overflowed timer would be:
      // an unclamped 30-day setTimeout fires on the next tick and would win the
      // race, which is exactly the bug this pins.
      setTimeout(() => {
        channel.deliver({
          jsonrpc: "2.0",
          kind: "reply",
          id: frame.id,
          result: {
            op_id: OP_ID,
            status: "completed",
            method: "slow.task",
            expires_in: 100,
            cancel_requested: false,
            result: { ok: true },
            attached: true,
            pending_asks: [],
            next_seq: 1,
            input_bytes: 0,
          },
        });
      }, 50);
    };
    const month = 30 * 24 * 60 * 60 * 1000;
    await expect(client.op(OP_ID).awaitDone(month)).resolves.toMatchObject({
      status: "completed",
      result: { ok: true },
    });
  });

  it("does not call a subscription a client refusal before the handshake settles", async () => {
    // The client did declare the feature; the connection simply has not
    // negotiated yet. Claiming `client_not_declared` there is a lie in a
    // machine-readable field.
    const { client } = await connectPeer({ clientOptions: {} });
    await client.disconnect();
    await expect(client.subscribe("chat")).rejects.toMatchObject({ kind: "transport" });
  });
  it("polls a legacy connection on the cadence instead of spinning", async () => {
    // A legacy connection has no op channel to wait on, so `awaitDone` can only
    // poll. It must pace those polls: an unpaced loop measured 38k `ops.result`
    // calls in 400ms.
    const { peer, client } = await connectPeer({
      handshake: "refuse",
      clientOptions: { opPollInitialMs: 100, opPollFactor: 1, opPollMaxMs: 100 },
    });
    expect(client.dialect).toBe("legacy");
    let polls = 0;
    peer.onCall = (frame, channel) => {
      if (frame.method !== "ops.result") return;
      polls += 1;
      channel.deliver({
        jsonrpc: "2.0",
        id: frame.id,
        result: {
          op_id: OP_ID,
          status: "pending",
          method: "slow.task",
          expires_in: 100,
          cancel_requested: false,
        },
      });
    };
    await expect(client.op(OP_ID).awaitDone(450)).rejects.toMatchObject({ kind: "deadline" });
    // 100ms cadence over 450ms: a handful of polls, not tens of thousands.
    expect(polls).toBeGreaterThan(0);
    expect(polls).toBeLessThanOrEqual(8);
  });


  it("meets the awaitDone deadline even while a caller is parked in next", async () => {
    // A caller already waiting on `next()` holds the read chain. awaitDone must
    // not queue behind that unbounded wait: its deadline still has to fire.
    const { peer, client } = await connectPeer({ clientOptions: { opPollInitialMs: 25 } });
    await acceptOp(client, peer, "slow.task");
    const session = client.op(OP_ID);
    const parked = session.next();
    parked.catch(() => undefined);
    await flush();
    peer.onCall = (frame, channel) => {
      if (frame.method !== "op.status") return;
      channel.deliver({
        jsonrpc: "2.0",
        kind: "reply",
        id: frame.id,
        result: {
          op_id: OP_ID,
          status: "pending",
          method: "slow.task",
          expires_in: 100,
          cancel_requested: false,
          attached: true,
          pending_asks: [],
          next_seq: 1,
          input_bytes: 0,
        },
      });
    };
    const started = Date.now();
    await expect(session.awaitDone(300)).rejects.toMatchObject({ kind: "deadline" });
    const waited = Date.now() - started;
    expect(waited).toBeLessThan(2_000);
  });


  it("gives two concurrent event readers their events in order", async () => {
    // Same serialization as the op reader: both readers are parked at once and
    // the events land together, so neither may be skipped or reordered.
    const { peer, client } = await connectPeer({ clientOptions: { eventFanout: true } });
    client.on("notification", () => undefined);
    const pending = client.subscribe("chat.a");
    await flush();
    const answering = peer.calls.find((frame) => frame.method === "event.subscribe");
    expect(answering).toBeDefined();
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "reply",
      id: answering!.id,
      result: { topic: "chat.a", subscribed: true, subscriptions: 1 },
    });
    const subscription = await pending;
    const first = subscription.next();
    const second = subscription.next();
    await flush();
    peer.channel.deliver({ jsonrpc: "2.0", kind: "event", method: "chat.a", params: { text: "one" } });
    peer.channel.deliver({ jsonrpc: "2.0", kind: "event", method: "chat.a", params: { text: "two" } });
    await expect(first).resolves.toMatchObject({ params: { text: "one" } });
    await expect(second).resolves.toMatchObject({ params: { text: "two" } });
  });

  it("keeps reading the channel after an awaitDone times out", async () => {
    // The pump is parked while awaitDone runs, so the channel is owned: awaitDone
    // must not read it (a lost race would swallow a frame), must still pace
    // itself, and the parked reader must get the very next frame.
    const { peer, client } = await connectPeer({
      clientOptions: { opPollInitialMs: 100, opPollFactor: 1, opPollMaxMs: 100 },
    });
    await acceptOp(client, peer, "slow.task");
    let polls = 0;
    peer.onCall = (frame, channel) => {
      if (frame.method !== "op.status") return;
      polls += 1;
      channel.deliver({
        jsonrpc: "2.0",
        kind: "reply",
        id: frame.id,
        result: {
          op_id: OP_ID,
          status: "pending",
          method: "slow.task",
          expires_in: 100,
          cancel_requested: false,
          attached: true,
          pending_asks: [],
          next_seq: 2,
          input_bytes: 0,
        },
      });
    };
    const session = client.op(OP_ID);
    const parked = session.next();
    await flush();
    await expect(session.awaitDone(300)).rejects.toMatchObject({ kind: "deadline" });
    // 100ms cadence over 300ms: the busy branch must sleep, not spin.
    expect(polls).toBeLessThanOrEqual(8);

    // Two frames, two reads: an abandoned read left behind by awaitDone would
    // swallow one of them (and an `ask` lost that way strands the worker).
    const after = session.next();
    await flush();
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "op",
      op_id: OP_ID,
      phase: "progress",
      seq: 1,
      method: "slow.task",
      params: { step: 1 },
    });
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "op",
      op_id: OP_ID,
      phase: "progress",
      seq: 2,
      method: "slow.task",
      params: { step: 2 },
    });
    await expect(parked).resolves.toMatchObject({ phase: "progress", seq: 1 });
    await expect(after).resolves.toMatchObject({ phase: "progress", seq: 2 });
  });

  it("reports a lagged buffer without eating the surviving event", async () => {
    // The lag report is a number, not a delivery: the event that is still in the
    // buffer must arrive on the following read.
    const { peer, client } = await connectPeer({
      clientOptions: { eventFanout: true, sessionCapacity: 2 },
    });
    client.on("notification", () => undefined);
    const pending = client.subscribe("chat.a");
    await flush();
    const join = peer.calls.find((frame) => frame.method === "event.subscribe");
    expect(join).toBeDefined();
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "reply",
      id: join!.id,
      result: { topic: "chat.a", subscribed: true, subscriptions: 1 },
    });
    const subscription = await pending;
    for (const text of ["one", "two", "three"]) {
      peer.channel.deliver({ jsonrpc: "2.0", kind: "event", method: "chat.a", params: { text } });
    }
    await flush();
    const lagged = await subscription.next().catch((error: unknown) => error);
    expect(lagged).toBeInstanceOf(Error);
    expect((lagged as { kind?: string }).kind).toBe("lagged");
    expect((lagged as { skipped?: number }).skipped).toBe(1);
    // Capacity 2 dropped the first event; the two that fit still arrive, in order.
    await expect(subscription.next()).resolves.toMatchObject({ params: { text: "two" } });
    await expect(subscription.next()).resolves.toMatchObject({ params: { text: "three" } });
  });

  it("accepts a strict wire mode from the handshake", async () => {
    // The runtime wire-mode set is the one that decides whether a strict peer is
    // believed: a renamed spelling would silently downgrade every connection.
    const { client } = await connectPeer({ wireMode: "strict" });
    expect(client.dialect).toBe("kind");
    expect(client.negotiated?.wireMode).toBe("strict");
  });

  it("paces the poll when the channel already saw its terminal frame", async () => {
    // A reader that already delivered the terminal frame cannot be waited on:
    // without the pacing guard this loop spins at round-trip speed.
    const { peer, client } = await connectPeer({
      clientOptions: { opPollInitialMs: 100, opPollFactor: 1, opPollMaxMs: 100 },
    });
    await acceptOp(client, peer, "slow.task");
    let polls = 0;
    peer.onCall = (frame, channel) => {
      if (frame.method !== "op.status") return;
      polls += 1;
      channel.deliver({
        jsonrpc: "2.0",
        kind: "reply",
        id: frame.id,
        result: {
          op_id: OP_ID,
          status: "pending",
          method: "slow.task",
          expires_in: 100,
          cancel_requested: false,
          attached: true,
          pending_asks: [],
          next_seq: 2,
          input_bytes: 0,
        },
      });
    };
    const session = client.op(OP_ID);
    const terminal = session.next();
    await flush();
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "op",
      op_id: OP_ID,
      phase: "done",
      seq: 1,
      method: "slow.task",
      result: { ok: true },
    });
    await terminal;
    await expect(session.awaitDone(450)).rejects.toMatchObject({ kind: "deadline" });
    expect(polls).toBeGreaterThan(0);
    expect(polls).toBeLessThanOrEqual(8);
  });
  it("hands two concurrent readers the two frames that arrived together", async () => {
    // Both readers are waiting at once and the two frames land in one tick: a
    // reader that only serialized its *wait* (not its read) would skip the
    // queued frame and strand the other caller.
    const { peer, client } = await connectPeer({ clientOptions: { opPollInitialMs: 25 } });
    await acceptOp(client, peer, "slow.task");
    const session = client.op(OP_ID);
    const first = session.next();
    const second = session.next();
    await flush();
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "op",
      op_id: OP_ID,
      phase: "progress",
      seq: 1,
      method: "slow.task",
      params: { step: 1 },
    });
    peer.channel.deliver({
      jsonrpc: "2.0",
      kind: "op",
      op_id: OP_ID,
      phase: "done",
      seq: 2,
      method: "slow.task",
      result: { ok: true },
    });
    await expect(first).resolves.toMatchObject({ phase: "progress", seq: 1 });
    await expect(second).resolves.toMatchObject({ phase: "done", seq: 2 });
  });
  it("honours the awaitDone deadline without losing the operation", async () => {
    const { peer, client } = await connectPeer({ clientOptions: { opPollInitialMs: 25 } });
    await acceptOp(client, peer, "slow.task");
    peer.onCall = (frame, channel) => {
      if (frame.method !== "op.status") return;
      channel.deliver({
        jsonrpc: "2.0",
        kind: "reply",
        id: frame.id,
        result: {
          op_id: OP_ID,
          status: "pending",
          method: "slow.task",
          expires_in: 100,
          cancel_requested: false,
          attached: true,
          pending_asks: [],
          next_seq: 1,
          input_bytes: 0,
        },
      });
    };
    const error = await client.op(OP_ID).awaitDone(150).catch((e: unknown) => e);
    expect(error).toBeInstanceOf(OpError);
    expect((error as OpError).kind).toBe("deadline");
  });
});

describe("the broadcast event hub", () => {
  it("joins a topic and routes its fan-out frames to the subscription", async () => {
    const { peer, client } = await connectPeer({ clientOptions: { eventFanout: true } });
    // The declaration is the opt-in the hub gates on.
    expect(client.negotiated?.client.has("event-fanout")).toBe(true);
    const notifications: string[] = [];
    client.on("notification", (note) => notifications.push(note.method));

    const subscription = client.subscribe("Sync.AgentPatch");
    await flush();
    const join = peer.calls.find((frame) => frame.method === "event.subscribe");
    expect(join).toMatchObject({ kind: "call", params: { topic: "Sync.AgentPatch" } });
    await expect(subscription).resolves.toMatchObject({
      topic: "Sync.AgentPatch",
      subscriptions: 1,
    });

    peer.channel.deliver({ jsonrpc: "2.0", kind: "event", method: "Sync.AgentPatch", params: { a: 1 } });
    await expect((await subscription).next()).resolves.toEqual({
      topic: "Sync.AgentPatch",
      params: { a: 1 },
    });
    // The generic lane a pre-wire consumer already reads keeps seeing it.
    expect(notifications).toEqual(["Sync.AgentPatch"]);
  });

  it("refuses a subscription locally when the client never declared the feature", async () => {
    const { peer, client } = await connectPeer();
    const error = await client.subscribe("Sync.AgentPatch").catch((e: unknown) => e);
    expect(error).toBeInstanceOf(RpcError);
    expect(error).toMatchObject({
      kind: "unsupported",
      reason: "feature_required",
      detail: "client_not_declared",
      feature: "event-fanout",
    });
    // Nothing was sent: a refused frame is a wasted round trip and a peer-side
    // feature check that cannot pass.
    expect(peer.calls.some((frame) => frame.method === "event.subscribe")).toBe(false);
  });

  it("replays only the topics a reconnect forgot, on request", async () => {
    const { peer, client } = await connectPeer({ clientOptions: { eventFanout: true } });
    await client.subscribe("Sync.AgentPatch");
    expect(peer.calls.filter((frame) => frame.method === "event.subscribe")).toHaveLength(1);

    // A dropped connection is a new (connection, principal) key: the hub forgets
    // every subscription.
    peer.channel.close();
    await waitFor(() => peer.channels.length === 2 && client.state === "connected", 8_000);
    await flush();
    expect(peer.calls.filter((frame) => frame.method === "event.subscribe")).toHaveLength(1);
    expect(peer.channel.sent[0]).toMatchObject({ method: "rpc.negotiate" });

    await expect(client.resubscribe()).resolves.toBe(1);
    expect(peer.calls.filter((frame) => frame.method === "event.subscribe")).toHaveLength(2);
  }, 20_000);
});

describe("the transport boundaries", () => {
  function jsonResponse(status: number, body: unknown): TransportResponse {
    const text = JSON.stringify(body);
    return {
      ok: status < 400,
      status,
      statusText: "",
      headers: new Headers(),
      text: async () => text,
      json: async <T = unknown>() => body as T,
    };
  }

  it("sends the v1 shape over HTTP POST and folds a kind acceptance", async () => {
    const requests: TransportRequest[] = [];
    const transport: Transport = {
      request: async (request) => {
        requests.push(request);
        return jsonResponse(200, { jsonrpc: "2.0", kind: "reply", id: "srv", op_id: OP_ID, expires_in: 60 });
      },
      openWs: () => {
        throw new Error("test: ws not expected on this lane");
      },
      openSse: () => {
        throw new Error("test: sse not expected on this lane");
      },
    };
    const client = new RpcClient({ baseUrl: "https://backend.example.com", getToken: () => null, transport, local: true });
    clients.push(client);
    client.connect();

    await expect(client.call<Frame>("slow.task", { a: 1 })).resolves.toEqual({ op_id: OP_ID, expires_in: 60 });
    const body = JSON.parse(String(requests[0]!.body ?? "{}")) as Frame;
    // A strict server refuses a request without `kind`; the POST transport has no
    // handshake, so it always sends the v1 shape.
    expect(body).toMatchObject({ jsonrpc: "2.0", kind: "call", method: "slow.task", params: { a: 1 } });
    expect(String(body.id)).toMatch(UUID);

    // WebSocket-only methods are refused here, before a request is spent.
    for (const method of ["event.subscribe", "event.unsubscribe", "op.attach", "op.detach", "rpc.negotiate"]) {
      const error = await client.call(method, { topic: "t", op_id: OP_ID }).catch((e: unknown) => e);
      expect(error, method).toBeInstanceOf(RpcError);
      expect((error as RpcError).kind, method).toBe("unsupported");
    }
    // Exactly one RPC body was posted; the refusals above spent no round trip (the
    // bodiless health GET the degraded ladder starts is not an RPC request).
    expect(requests.filter((request) => request.body !== undefined && request.body !== null)).toHaveLength(1);
    await client.disconnect();
  });

  it("renders the heartbeat in the negotiated dialect", async () => {
    const { peer } = await connectPeer({
      clientOptions: { heartbeatInterval: 20, heartbeatTimeout: 5_000 },
    });
    await waitFor(() => peer.channel.sent.some((frame) => frame.method === "Base.Heartbeat"), 3_000);
    const beat = peer.channel.sent.find((frame) => frame.method === "Base.Heartbeat");
    // A bare notification on a kind connection is a legacy frame the server counts
    // as one (and a strict server refuses with `missing_kind`).
    expect(beat).toMatchObject({ jsonrpc: "2.0", kind: "event", method: "Base.Heartbeat" });
    expect(beat?.id).toBeUndefined();
  });
});
