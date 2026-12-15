import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import {
  ALL_FEATURES,
  ALL_WIRE_MODES,
  ClientFeatures,
  PROTOCOL_VERSION,
  callFrame,
  eventFrame,
  legacyNegotiated,
  readNegotiateAnswer,
  supports,
  type ClientFeature,
} from "./dialect.js";
import {
  MAX_SEQ,
  OpAccepted,
  OpError,
  OpReader,
  buildOpFrame,
  isTerminal,
  parseOpStatus,
  type WireOpFrame,
} from "./op.js";

/**
 * The pure half of wire v1: the dialect decision, the two acceptance shapes, the
 * authoritative status read and the op channel's seq clock. None of it needs a
 * socket, which is the point — these are the rules that must hold whatever the
 * transport does.
 *
 * The last block reads the SAME golden vectors the Rust crate validates against
 * (packages/plana/tests/fixtures/wire/golden.json), so a field name that drifts on
 * one side of the language boundary fails here.
 */

function opFrame(seq: number, phase: WireOpFrame["phase"], extra: Partial<WireOpFrame> = {}): WireOpFrame {
  return {
    jsonrpc: "2.0",
    kind: "op",
    op_id: "b4e1c2d3-4567-4abc-8def-012345678901",
    phase,
    seq,
    method: "rescue.diagnose",
    ...(phase === "error" ? { error: { code: -32603, message: "boom" } } : {}),
    ...extra,
  };
}

describe("the declared capability set", () => {
  it("defaults to kind + op + client-events and never to event-fanout", () => {
    const declared = ClientFeatures.defaultDeclared();
    expect(ClientFeatures.names(declared)).toEqual(["kind", "op", "client-events"]);
    expect(declared.has("event-fanout")).toBe(false);
  });

  it("lets op and reverse-call imply kind on the wire", () => {
    const normalized = ClientFeatures.normalize(ClientFeatures.of("op"));
    expect(ClientFeatures.names(normalized)).toEqual(["kind", "op"]);
    expect(ClientFeatures.names(ClientFeatures.normalize(ClientFeatures.of("event-fanout")))).toEqual([
      "event-fanout",
    ]);
  });

  it("ignores capability names this build does not know", () => {
    const parsed = ClientFeatures.fromNames(["kind", "future-feature", 7, null]);
    expect(ClientFeatures.names(parsed)).toEqual(["kind"]);
  });
});

describe("the dialect decision", () => {
  function answer(server: ClientFeature[], echo: ClientFeature[], wire_mode: "legacy" | "dual" | "strict") {
    return readNegotiateAnswer({
      protocol_version: PROTOCOL_VERSION,
      features: server,
      client_features: echo,
      wire_mode,
    });
  }

  it("needs the server's announcement, the client's declaration and a non-legacy mode", () => {
    const both = answer(["kind", "op"], ["kind", "op"], "dual");
    expect(both?.dialect).toBe("kind");
    expect(both !== null && supports(both, "op")).toBe(true);

    // The server recorded nothing for this peer: legacy, however many features the
    // instance lists.
    expect(answer(["kind", "op"], [], "dual")?.dialect).toBe("legacy");
    // A legacy-configured server answers in the legacy shape.
    expect(answer(["kind", "op"], ["kind", "op"], "legacy")?.dialect).toBe("legacy");
    // A server that never heard of kind is legacy for this client.
    expect(answer([], ["kind", "op"], "dual")?.dialect).toBe("legacy");
  });

  it("refuses an answer from another protocol revision", () => {
    expect(
      readNegotiateAnswer({ protocol_version: 2, features: ["kind"], client_features: ["kind"], wire_mode: "dual" }),
    ).toBeNull();
  });

  it("claims nothing on the legacy fallback", () => {
    const fallback = legacyNegotiated(ClientFeatures.of("kind", "op", "event-fanout"));
    expect(fallback.dialect).toBe("legacy");
    expect(supports(fallback, "kind")).toBe(false);
    expect(supports(fallback, "event-fanout")).toBe(false);
  });

  it("reads client-events from the client half alone", () => {
    // The server never announces the inbound direction, so requiring its half would
    // refuse events the peer accepts.
    const negotiated = answer(["kind"], ["kind", "client-events"], "dual");
    expect(negotiated !== null && supports(negotiated, "client-events")).toBe(true);
  });
});

describe("an acceptance in either wire shape", () => {
  const opId = "b4e1c2d3-4567-4abc-8def-012345678901";

  it("collapses the kind reply and the legacy result into one handle", () => {
    const kindShape = { kind: "reply", op_id: opId, expires_in: 1800, expires_at: 1_700_000_000_000 };
    const legacyShape = { result: { op_id: opId, expires_in: 1800 } };
    const fromKind = OpAccepted.parse(kindShape, "slow.upstream");
    const fromLegacy = OpAccepted.parse(legacyShape.result, "slow.upstream");
    expect(fromKind).toEqual({ opId, method: "slow.upstream", expiresIn: 1800, expiresAt: 1_700_000_000_000 });
    expect(fromLegacy).toEqual({ opId, method: "slow.upstream", expiresIn: 1800 });
    expect(OpAccepted.toValue(fromKind!)).toEqual({
      op_id: opId,
      expires_in: 1800,
      expires_at: 1_700_000_000_000,
    });
  });

  it("does not read a plain result that merely carries an op_id as a long task", () => {
    expect(OpAccepted.parse({ op_id: "x" }, "m")).toBeNull();
    expect(OpAccepted.parse({ op_id: "x", expires_in: 0 }, "m")).toBeNull();
    expect(OpAccepted.parse({ result: 1 }, "m")).toBeNull();
  });
});

describe("the authoritative status read", () => {
  it("separates the outcome from the channel bookkeeping", () => {
    const status = parseOpStatus({
      op_id: "abc",
      status: "pending",
      method: "slow.upstream",
      expires_in: 300,
      cancel_requested: false,
      attached: true,
      pending_asks: [2],
      next_seq: 4,
      input_bytes: 17,
    });
    expect(status?.outcome.status).toBe("pending");
    expect(status?.channel).toEqual({ attached: true, pendingAsks: [2], nextSeq: 4, inputBytes: 17 });

    // The legacy ops.result answer carries no channel fields.
    const legacy = parseOpStatus({
      op_id: "abc",
      status: "completed",
      method: "slow.upstream",
      expires_in: 300,
      cancel_requested: false,
      result: { done: true },
    });
    expect(legacy?.outcome.status).toBe("completed");
    expect(legacy?.channel).toBeUndefined();
  });
});

describe("the op channel's seq clock", () => {
  it("reports a replay once and then resynchronizes", async () => {
    const reader = new OpReader(8);
    reader.push(opFrame(1, "progress"));
    reader.push(opFrame(1, "progress"));
    reader.push(opFrame(2, "progress"));
    await expect(reader.next()).resolves.toMatchObject({ phase: "progress", seq: 1 });
    await expect(reader.next()).rejects.toMatchObject({ kind: "seq_replayed", expected: 2, got: 1 });
    // The violation is reported once: a caller that reads on is not wedged.
    await expect(reader.next()).resolves.toMatchObject({ phase: "progress", seq: 2 });
  });

  it("reports a skip as a gap", async () => {
    const reader = new OpReader(8);
    reader.push(opFrame(1, "progress"));
    reader.push(opFrame(3, "progress"));
    await expect(reader.next()).resolves.toMatchObject({ seq: 1 });
    await expect(reader.next()).rejects.toMatchObject({ kind: "seq_gap", expected: 2, got: 3 });
  });

  it("delivers the terminal frame once and then answers ended", async () => {
    const reader = new OpReader(8);
    reader.push(opFrame(1, "done", { result: { ok: true } }));
    reader.push(opFrame(2, "progress"));
    const done = await reader.next();
    expect(done !== null && isTerminal(done)).toBe(true);
    await expect(reader.next()).rejects.toMatchObject({ kind: "ended" });
  });

  it("accepts a first frame past seq 1 (a session rebuilt for a live op)", async () => {
    const reader = new OpReader(8);
    reader.push(opFrame(7, "ask", { params: { q: 1 } }));
    await expect(reader.next()).resolves.toMatchObject({ phase: "ask", seq: 7 });
    // ... and then holds the chain it has seen.
    reader.push(opFrame(9, "progress"));
    await expect(reader.next()).rejects.toMatchObject({ kind: "seq_gap", expected: 8, got: 9 });
  });

  it("reports a lagged buffer and resumes from whatever survived", async () => {
    const reader = new OpReader(2);
    for (let seq = 1; seq <= 6; seq++) reader.push(opFrame(seq, "progress"));
    await expect(reader.next()).rejects.toMatchObject({ kind: "lagged" });
    const survivor = await reader.next();
    expect(survivor !== null && survivor.seq >= 5).toBe(true);
  });
});

describe("registry codes map onto the op vocabulary", () => {
  it("recognizes unknown, expired and phase violations, wrapped or bare", () => {
    expect(OpError.fromRpc({ code: -32052, message: "unknown" }).kind).toBe("unknown");
    expect(OpError.fromRpc({ code: -32053, message: "expired" }).kind).toBe("expired");
    expect(
      OpError.fromRpc({ code: -32056, message: "violation", data: { detail: "seq_replayed" } }),
    ).toMatchObject({ kind: "phase_violation", detail: "seq_replayed" });
    // A stranded op frame has no call id: -32600 with the registry code kept in
    // data.code.
    expect(
      OpError.fromRpc({
        code: -32600,
        message: "refused",
        data: { reason: "op_frame_refused", code: -32056, detail: "not_attached" },
      }),
    ).toMatchObject({ kind: "phase_violation", detail: "not_attached" });
    // Anything else stays a call-level failure.
    expect(OpError.fromRpc({ code: -32603, message: "boom" }).kind).toBe("rpc");
  });
});

describe("shared golden vectors", () => {
  const vectors = JSON.parse(
    readFileSync(new URL("../../plana/tests/fixtures/wire/golden.json", import.meta.url), "utf8"),
  ) as { cases: Array<{ name: string; frame: Record<string, unknown> }> };
  const golden = (name: string): Record<string, unknown> => {
    const found = vectors.cases.find((entry) => entry.name === name);
    if (!found) throw new Error(`the golden vector ${name} is missing`);
    return found.frame;
  };

  it("builds the same call, event and op frames the Rust side validates", () => {
    expect(callFrame("0193f0c2-1111-7abc-8def-0123456789ab", "rescue.diagnose", { x: 1 })).toEqual(
      golden("call"),
    );
    expect(eventFrame("Sync.AgentPatch", { a: 1 })).toEqual(golden("event"));
    const input = golden("op_input_valid");
    expect(
      buildOpFrame(String(input.op_id), "input", Number(input.seq), String(input.method), {
        params: input.params,
      }),
    ).toEqual(input);
    const answer = golden("op_answer");
    expect(
      buildOpFrame(String(answer.op_id), "answer", Number(answer.seq), String(answer.method), {
        params: answer.params,
        ref: Number(answer.ref),
      }),
    ).toEqual(answer);
  });

  it("reads the golden acceptance and status frames", () => {
    const accepted = OpAccepted.parse(golden("reply_op"), "rescue.diagnose");
    expect(accepted).toMatchObject({ opId: "b4e1c2d3-4567-4abc-8def-012345678901", expiresIn: 1800 });
    expect(accepted?.expiresAt).toBe(1_700_000_000_000);
    expect(MAX_SEQ).toBe(Number.MAX_SAFE_INTEGER);
  });
});

describe("the shared capability vocabulary", () => {
  // The handshake names features and wire modes that both languages must agree
  // on. They live in the golden fixture for exactly that reason: a rename on
  // either side turns one of these red instead of drifting.
  const fixture = JSON.parse(
    readFileSync(new URL("../../plana/tests/fixtures/wire/golden.json", import.meta.url), "utf8"),
  ) as {
    vocabulary: {
      protocolVersion: number;
      features: string[];
      wireModes: string[];
      opPhases: string[];
    };
  };

  it("agrees with the fixture on the protocol version and the feature names", () => {
    const vocabulary = fixture.vocabulary;
    expect(vocabulary.protocolVersion).toBe(PROTOCOL_VERSION);
    expect([...vocabulary.features].sort()).toEqual([...ALL_FEATURES].sort());
  });

  it("agrees with the fixture on the wire modes and the op phases", () => {
    const vocabulary = fixture.vocabulary;
    expect([...vocabulary.wireModes].sort()).toEqual([...ALL_WIRE_MODES].sort());
    expect([...vocabulary.opPhases].sort()).toEqual([
      "answer",
      "ask",
      "done",
      "error",
      "input",
      "progress",
    ]);
  });
});
