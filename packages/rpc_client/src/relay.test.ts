import { readFileSync } from "node:fs";
import { describe, expect, expectTypeOf, it } from "vitest";
import type { OpPhase } from "./op.js";
import {
  RelayClient,
  createMemoryTransport,
  createTauriTransport,
  isOneWay,
  relayMethods,
  type EdgeFarEnd,
  type EdgeFrame,
  type RelayContext,
  type WireFrame,
  type WireKind,
} from "./relay.js";

/**
 * The edge channel carries whole wire frames on both lanes. These tests are the
 * TS half of the Rust `relay::edge` suite: the frame table is the SAME golden
 * vector set the Rust crate validates against
 * (packages/plana/tests/fixtures/wire/golden.json), so a member that drifts on
 * one side of the language boundary fails on both.
 */

const CALL_ID = "0193f0c2-1111-7abc-8def-0123456789ab";
const OP_ID = "b4e1c2d3-4567-4abc-8def-012345678901";

/**
 * Every member a wire frame may carry. The `satisfies` half proves the list only
 * names members `WireFrame` declares; the type test below proves the reverse, so
 * the mirror cannot quietly grow or lose a member.
 */
const WIRE_FRAME_MEMBERS = [
  "jsonrpc",
  "kind",
  "id",
  "op_id",
  "phase",
  "seq",
  "ref",
  "method",
  "params",
  "result",
  "error",
  "expires_in",
  "expires_at",
] as const satisfies readonly (keyof WireFrame)[];

interface GoldenCase {
  name: string;
  mode: string;
  valid: boolean;
  legacy?: boolean;
  frame: Record<string, unknown>;
}

/** The strict kind frames the Rust crate parses end to end. */
function goldenFrames(): GoldenCase[] {
  const fixture = JSON.parse(
    readFileSync(new URL("../../plana/tests/fixtures/wire/golden.json", import.meta.url), "utf8"),
  ) as { cases: GoldenCase[] };
  return fixture.cases.filter((entry) => entry.valid && entry.mode === "strict" && !entry.legacy);
}

interface RecordingFarEnd extends EdgeFarEnd {
  readonly seen: EdgeFrame[];
  /** How many request/response frames the far end answered. */
  answered: number;
}

/** Records every frame it is handed and answers each call with a correlated reply. */
function recordingFarEnd(): RecordingFarEnd {
  const far: RecordingFarEnd = {
    seen: [],
    answered: 0,
    async call(frame: EdgeFrame): Promise<WireFrame> {
      far.answered += 1;
      far.seen.push(frame);
      return { jsonrpc: "2.0", kind: "reply", id: frame.id, result: { answered: true } };
    },
    async send(frame: EdgeFrame): Promise<void> {
      far.seen.push(frame);
    },
  };
  return far;
}

const oneOpFrame: EdgeFrame = {
  jsonrpc: "2.0",
  kind: "op",
  op_id: OP_ID,
  phase: "progress",
  seq: 1,
  method: "rescue.diagnose",
  params: { step: 1 },
};

describe("the edge channel carries whole frames", () => {
  it("carries every kind of the golden vector set member for member", async () => {
    const far = recordingFarEnd();
    const transport = createMemoryTransport(far);
    const relay: RelayContext = { hops: 1, via: ["edge"] };
    const cases = goldenFrames();
    expect(cases.length).toBeGreaterThan(8);
    expect(new Set(cases.map((entry) => entry.frame.kind))).toEqual(new Set(["call", "reply", "event", "op"]));

    for (const { name, frame } of cases) {
      for (const member of Object.keys(frame)) {
        expect(WIRE_FRAME_MEMBERS as readonly string[], name).toContain(member);
      }
      const sent = { ...frame, relay } as unknown as EdgeFrame;
      if (isOneWay(sent)) {
        await transport.send(sent);
      } else {
        const reply = await transport.call(sent);
        expect(reply.kind, name).toBe("reply");
        expect(reply.id, name).toBe(sent.id);
      }
      expect(far.seen.at(-1), name).toEqual(sent);
    }
  });

  it("keeps the relay member beside the frame instead of nesting it", () => {
    const sent: EdgeFrame = { ...oneOpFrame, relay: { hops: 1, via: ["edge"] } };
    expect(sent.kind).toBe("op");
    expect(sent).not.toHaveProperty("frame");
    expect(JSON.parse(JSON.stringify(sent))).toEqual(sent);
  });

  it("sends one-way frames without a reply and refuses the other lane", async () => {
    const far = recordingFarEnd();
    const transport = createMemoryTransport(far);

    await transport.send({ jsonrpc: "2.0", kind: "event", method: "Sync.AgentPatch", params: { a: 1 } });
    await transport.send(oneOpFrame);
    expect(far.answered).toBe(0);
    expect(far.seen.map((frame) => frame.kind)).toEqual(["event", "op"]);

    await expect(transport.send({ jsonrpc: "2.0", kind: "call", id: CALL_ID, method: "m" })).rejects.toThrow(/one-way/);
    await expect(transport.call({ jsonrpc: "2.0", kind: "event", method: "m" })).rejects.toThrow(/request\/response/);
    expect(far.seen).toHaveLength(2);
  });

  it("delivers whole frames on the inbound lane", () => {
    const transport = createMemoryTransport(recordingFarEnd());
    const first: EdgeFrame[] = [];
    const second: EdgeFrame[] = [];
    const unsubscribe = transport.listen((frame) => first.push(frame));
    transport.listen((frame) => second.push(frame));

    transport.emit({ jsonrpc: "2.0", kind: "event", method: "Sync.AgentPatch", params: { a: 1 } });
    transport.emit({ ...oneOpFrame, phase: "ask", seq: 2 });

    for (const received of [first, second]) {
      expect(received.map((frame) => frame.kind)).toEqual(["event", "op"]);
      expect(received[0].method).toBe("Sync.AgentPatch");
      expect(received[1]).toMatchObject({ op_id: OP_ID, phase: "ask", seq: 2 });
    }

    unsubscribe();
    transport.emit({ jsonrpc: "2.0", kind: "event", method: "Sync.AgentPatch" });
    expect(first).toHaveLength(2);
    expect(second).toHaveLength(3);
  });
});

describe("the mirror agrees with the Rust frame", () => {
  it("declares exactly the members and kinds the Rust Frame declares", () => {
    expectTypeOf<keyof WireFrame>().toEqualTypeOf<(typeof WIRE_FRAME_MEMBERS)[number]>();
    expectTypeOf<WireKind>().toEqualTypeOf<"call" | "reply" | "event" | "op">();
    expectTypeOf<EdgeFrame["relay"]>().toEqualTypeOf<RelayContext | undefined>();
    expectTypeOf<OpPhase>().toEqualTypeOf<"progress" | "ask" | "done" | "error" | "input" | "answer">();
  });

  it("exercises the op phases the golden vectors spell", () => {
    const phases = new Set(
      goldenFrames()
        .map((entry) => entry.frame.phase)
        .filter((phase) => typeof phase === "string"),
    );
    expect(phases.size).toBeGreaterThan(3);
    for (const phase of phases) {
      expect(["progress", "ask", "done", "error", "input", "answer"]).toContain(phase);
    }
  });
});

describe("the shared edge client", () => {
  it("mints a UUID call frame, returns the whole reply and sends op frames", async () => {
    const far = recordingFarEnd();
    const client = new RelayClient(createMemoryTransport(far));

    const reply = await client.call("enrollment.mint", { ttl: 30 }, { hops: 0 });
    const sent = far.seen[0];
    expect(sent.kind).toBe("call");
    expect(sent.method).toBe("enrollment.mint");
    expect(sent.id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    expect(sent.relay).toEqual({ hops: 0 });
    expect(reply.result).toEqual({ answered: true });

    await client.send({ ...oneOpFrame, phase: "answer", ref: 2 });
    expect(far.seen.at(-1)).toMatchObject({ kind: "op", phase: "answer", ref: 2 });
    await client.fwdList();
    expect(far.seen.at(-1)?.method).toBe(relayMethods.fwdList);
    expect(far.answered).toBe(2);

    const received: EdgeFrame[] = [];
    const unsubscribe = client.onFrame((frame) => received.push(frame));
    unsubscribe();
    expect(received).toHaveLength(0);
  });
});

describe("the tauri adapter", () => {
  it("sends one-way frames on bridge_send and delivers whole frames", async () => {
    const invokes: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    const bridge = { deliver: null as ((e: { payload: unknown }) => void) | null };
    const globals = globalThis as unknown as { window?: unknown };
    globals.window = {
      __TAURI__: {
        core: {
          invoke: async (cmd: string, args: Record<string, unknown>) => {
            invokes.push({ cmd, args });
            return { answered: true };
          },
        },
        event: {
          listen: async (_name: string, handler: (e: { payload: unknown }) => void) => {
            bridge.deliver = handler;
            return () => {};
          },
        },
      },
    };
    try {
      const transport = createTauriTransport();
      const reply = await transport.call({
        jsonrpc: "2.0",
        kind: "call",
        id: CALL_ID,
        method: relayMethods.fwdList,
        params: { x: 1 },
      });
      expect(reply).toEqual({ jsonrpc: "2.0", kind: "reply", id: CALL_ID, result: { answered: true } });

      await transport.send(oneOpFrame);
      expect(invokes.map((call) => call.cmd)).toEqual(["bridge_call", "bridge_send"]);
      expect(invokes[0].args).toEqual({ method: relayMethods.fwdList, params: { x: 1 }, relay: null });

      const received: EdgeFrame[] = [];
      transport.listen((frame) => received.push(frame));
      const deliver = bridge.deliver;
      expect(deliver).not.toBeNull();
      deliver!({ payload: oneOpFrame });
      // A pre-wire payload (method + params, no kind) arrives as the event frame
      // those payloads always stood for.
      deliver!({ payload: { method: "Sync.AgentPatch", params: { a: 1 } } });
      expect(received.map((frame) => frame.kind)).toEqual(["op", "event"]);
      expect(received[0]).toMatchObject({ op_id: OP_ID, phase: "progress", seq: 1 });
      expect(received[1]).toMatchObject({ method: "Sync.AgentPatch", params: { a: 1 } });

      await expect(transport.send({ jsonrpc: "2.0", kind: "call", id: CALL_ID, method: "m" })).rejects.toThrow(/one-way/);
    } finally {
      delete globals.window;
    }
  });
});
