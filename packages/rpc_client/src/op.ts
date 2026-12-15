/**
 * The client side of the op channel: one `OpSession` per accepted long task.
 *
 * A handler that answers with an op handle (`op_id` + `expires_in`) has accepted
 * the work; the answer itself carries no result. From then on the client either
 * reads the channel the connection pushes (kind `op` frames: `progress`, `ask`,
 * `done`, `error`) or — authoritative, always available — asks `op.status`.
 *
 * Two properties shape this module. **The push lane is at most once**, so
 * `awaitDone` falls back to `op.status` whenever the channel cannot answer.
 * **`seq` is the channel's own clock**: a repeat or a skip is a protocol defect the
 * reader reports (once) rather than silently reordering, and the client's own seq is
 * assigned per op because the server settles a live op as failed on a replay.
 *
 * A connection that settled on the legacy dialect has no op channel: such a session
 * still collects its outcome (`ops.result`) and answers a typed `OpError` for every
 * channel operation instead of dropping the request.
 */

import type { RpcClient } from "./client.js";
import {
  OP_ATTACH_METHOD,
  OP_CANCEL_METHOD,
  OP_DETACH_METHOD,
  OP_STATUS_METHOD,
  OPS_CANCEL_METHOD,
  OPS_RESULT_METHOD,
  supports,
  type ClientFeature,
} from "./dialect.js";

/** The JSON-RPC error object as it rides on the wire. */
export interface JsonRpcErrorLike {
  readonly code: number;
  readonly message: string;
  readonly data?: unknown;
}

/** Every phase the op channel carries. The first four travel server → client, the
 * last two client → server. */
export type OpPhase = "progress" | "ask" | "done" | "error" | "input" | "answer";

/** The largest `seq` / `ref` the wire admits (2^53 - 1). */
export const MAX_SEQ = Number.MAX_SAFE_INTEGER;

/** One `kind: "op"` frame, as built for the wire. */
export interface WireOpFrame {
  jsonrpc: "2.0";
  kind: "op";
  op_id: string;
  phase: OpPhase;
  seq: number;
  method: string;
  params?: unknown;
  ref?: number;
  result?: unknown;
  error?: JsonRpcErrorLike;
}

/** Build a client-originated op frame (`input` or `answer`). */
export function buildOpFrame(
  opId: string,
  phase: "input" | "answer",
  seq: number,
  method: string,
  extras: { params?: unknown; ref?: number },
): WireOpFrame {
  const frame: WireOpFrame = { jsonrpc: "2.0", kind: "op", op_id: opId, phase, seq, method };
  if (extras.params !== undefined) frame.params = extras.params;
  if (extras.ref !== undefined) frame.ref = extras.ref;
  return frame;
}

/**
 * One accepted long task: the handle a deferred-capable call answered with. The two
 * wire shapes (a kind reply carrying `op_id` on the frame, and the legacy
 * `result:{op_id, expires_in}`) collapse into this one value; `RpcClient.call`
 * normalizes both, so `OpAccepted.parse` is all a caller needs.
 */
export interface OpAccepted {
  /** The opaque client-facing handle. */
  readonly opId: string;
  /** The method whose handler deferred the work: every op frame echoes it, and the
   * server refuses a frame that names another one. */
  readonly method: string;
  /** Remaining validity in seconds, measured from the acceptance. */
  readonly expiresIn: number;
  /** Absolute expiry, in Unix epoch milliseconds, when the server sent one. */
  readonly expiresAt?: number;
}

export const OpAccepted = {
  /**
   * Read an accepted op out of either wire shape.
   *
   * Both require an `op_id` and a positive `expires_in`: a result object that
   * merely happens to carry an `op_id` key is not an acceptance, and guessing would
   * turn a normal answer into a phantom long task.
   */
  parse(value: unknown, method: string): OpAccepted | null {
    const object = asRecord(value);
    if (!object) return null;
    const opId = object.op_id;
    if (typeof opId !== "string" || opId === "") return null;
    const expiresIn = object.expires_in;
    if (typeof expiresIn !== "number" || !Number.isSafeInteger(expiresIn) || expiresIn <= 0) {
      return null;
    }
    const expiresAt = object.expires_at;
    const hasExpiry = typeof expiresAt === "number" && Number.isSafeInteger(expiresAt) && expiresAt > 0;
    return { opId, method, expiresIn, ...(hasExpiry ? { expiresAt } : {}) };
  },

  /** The normalized object shape a call answers with, whichever dialect produced
   * it: `{op_id, expires_in, expires_at?}`. */
  toValue(accepted: OpAccepted): Record<string, unknown> {
    const value: Record<string, unknown> = {
      op_id: accepted.opId,
      expires_in: accepted.expiresIn,
    };
    if (accepted.expiresAt !== undefined) value.expires_at = accepted.expiresAt;
    return value;
  },
};

/** Lifecycle of a deferred operation. */
export type OpOutcomeStatus = "pending" | "completed" | "failed";

/** The outcome half of an `op.status` answer. */
export interface OpOutcome {
  readonly opId: string;
  readonly status: OpOutcomeStatus;
  readonly method: string;
  readonly expiresIn: number;
  readonly cancelRequested: boolean;
  /** Present iff `status == "completed"`. */
  readonly result?: unknown;
  /** Present iff `status == "failed"`. */
  readonly error?: JsonRpcErrorLike;
}

/** The channel bookkeeping `op.status` adds to the outcome. Absent on the legacy
 * `ops.result` fallback: that method answers the outcome only, because a pre-wire
 * server has no channel to report on. */
export interface OpChannelStatus {
  /** True when a connection is bound to the channel — the client has to `attach`
   * after reconnecting before it can send input or answers. */
  readonly attached: boolean;
  /** Ask seqs the server issued and the client has not answered yet. */
  readonly pendingAsks: readonly number[];
  /** The seq the next server-originated frame will carry. */
  readonly nextSeq: number;
  /** Input / answer payload bytes accepted for this op so far. */
  readonly inputBytes: number;
}

/** The authoritative status read. */
export interface OpStatus {
  readonly outcome: OpOutcome;
  /** Channel bookkeeping; absent when the answer came from `ops.result`. */
  readonly channel?: OpChannelStatus;
}

/** True once the operation can no longer change state. */
export function isSettled(outcome: OpOutcome): boolean {
  return outcome.status !== "pending";
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return null;
  return value as Record<string, unknown>;
}

function asError(value: unknown): JsonRpcErrorLike | undefined {
  const object = asRecord(value);
  if (!object || typeof object.code !== "number" || typeof object.message !== "string") {
    return undefined;
  }
  return { code: object.code, message: object.message, data: object.data };
}

/** Read one `op.status` / `ops.result` answer; `null` when it is unreadable. */
export function parseOpStatus(value: unknown): OpStatus | null {
  const object = asRecord(value);
  if (!object) return null;
  const opId = object.op_id;
  const status = object.status;
  if (typeof opId !== "string" || opId === "") return null;
  if (status !== "pending" && status !== "completed" && status !== "failed") return null;
  const error = asError(object.error);
  const outcome: OpOutcome = {
    opId,
    status,
    method: typeof object.method === "string" ? object.method : "",
    expiresIn: typeof object.expires_in === "number" ? object.expires_in : 0,
    cancelRequested: object.cancel_requested === true,
    ...(object.result !== undefined ? { result: object.result } : {}),
    ...(error ? { error } : {}),
  };
  const attached = object.attached;
  const nextSeq = object.next_seq;
  const inputBytes = object.input_bytes;
  const pendingAsks = object.pending_asks;
  if (
    typeof attached !== "boolean" ||
    typeof nextSeq !== "number" ||
    typeof inputBytes !== "number" ||
    !Array.isArray(pendingAsks)
  ) {
    return { outcome };
  }
  return {
    outcome,
    channel: {
      attached,
      pendingAsks: pendingAsks.filter((seq): seq is number => typeof seq === "number"),
      nextSeq,
      inputBytes,
    },
  };
}

/**
 * One server-originated frame of the op channel.
 *
 * The terminal variants (`done`, `error`) arrive exactly once — unless the push
 * lane dropped them, which is why the outcome is read from `op.status` rather than
 * from the frame.
 */
export type OpEvent =
  | { readonly phase: "progress"; readonly seq: number; readonly params?: unknown }
  | { readonly phase: "ask"; readonly seq: number; readonly params?: unknown }
  | { readonly phase: "done"; readonly seq: number; readonly result?: unknown }
  | { readonly phase: "error"; readonly seq: number; readonly error: JsonRpcErrorLike };

/** True for the two terminal phases. */
export function isTerminal(event: OpEvent): boolean {
  return event.phase === "done" || event.phase === "error";
}

/** Everything that can go wrong while driving an op channel. */
export type OpErrorKind =
  | "ended"
  | "seq_replayed"
  | "seq_gap"
  | "lagged"
  | "unsupported"
  | "unknown_method"
  | "unknown"
  | "expired"
  | "phase_violation"
  | "protocol"
  | "deadline"
  | "rpc";

export interface OpErrorFields {
  readonly expected?: number;
  readonly got?: number;
  readonly skipped?: number;
  readonly feature?: ClientFeature;
  readonly detail?: string;
  readonly deadlineMs?: number;
  readonly cause?: unknown;
}

const OPS_UNKNOWN = -32052;
const OPS_EXPIRED = -32053;
const PHASE_VIOLATION = -32056;

export class OpError extends Error {
  readonly kind: OpErrorKind;
  readonly expected?: number;
  readonly got?: number;
  readonly skipped?: number;
  readonly feature?: ClientFeature;
  readonly detail?: string;
  readonly deadlineMs?: number;

  constructor(kind: OpErrorKind, message: string, fields: OpErrorFields = {}) {
    super(message);
    this.name = "OpError";
    this.kind = kind;
    this.expected = fields.expected;
    this.got = fields.got;
    this.skipped = fields.skipped;
    this.feature = fields.feature;
    this.detail = fields.detail;
    this.deadlineMs = fields.deadlineMs;
    if (fields.cause !== undefined) (this as { cause?: unknown }).cause = fields.cause;
  }

  /**
   * Map a call-level error onto the op vocabulary, recognizing the registry codes
   * both bare (`-32052` / `-32056` on a status or cancel call) and wrapped in the
   * sender-lane refusal a stranded op frame gets (`-32600` +
   * `data.reason = "op_frame_refused"` + `data.code`).
   */
  static fromRpc(error: unknown): OpError {
    const object = asRecord(error);
    const code = typeof object?.code === "number" ? object.code : undefined;
    const data = asRecord(object?.data);
    const reason = typeof data?.reason === "string" ? data.reason : undefined;
    const detail = typeof data?.detail === "string" ? data.detail : undefined;
    const registry = typeof data?.code === "number" ? data.code : undefined;
    const effective = reason === "op_frame_refused" ? (registry ?? code) : code;
    if (effective === OPS_UNKNOWN) {
      return new OpError("unknown", "the server does not know this op", { cause: error });
    }
    if (effective === OPS_EXPIRED) {
      return new OpError("expired", "the op validity window elapsed", { cause: error });
    }
    if (effective === PHASE_VIOLATION) {
      const subReason = detail ?? reason ?? "phase_violation";
      return new OpError("phase_violation", "op phase violation: " + subReason, {
        detail: subReason,
        cause: error,
      });
    }
    return new OpError("rpc", error instanceof Error ? error.message : String(error), {
      cause: error,
    });
  }
}

function endedError(): OpError {
  return new OpError(
    "ended",
    "the op channel already ended; read the op status for the authoritative state",
  );
}

function eventFromFrame(frame: WireOpFrame): OpEvent {
  const seq = typeof frame.seq === "number" ? frame.seq : 0;
  switch (frame.phase) {
    case "progress":
      return { phase: "progress", seq, ...(frame.params !== undefined ? { params: frame.params } : {}) };
    case "ask":
      return { phase: "ask", seq, ...(frame.params !== undefined ? { params: frame.params } : {}) };
    case "done":
      return { phase: "done", seq, ...(frame.result !== undefined ? { result: frame.result } : {}) };
    case "error":
      return {
        phase: "error",
        seq,
        error: frame.error ?? { code: -32603, message: "op error frame carried no error object" },
      };
    default:
      throw new OpError(
        "protocol",
        "the server sent a client-originated phase " + String(frame.phase) + " on the op channel",
      );
  }
}

/**
 * The reader half of one op channel: seq bookkeeping over the frames the client
 * routes to it.
 *
 * Split out from `OpSession` so the ordering rules are testable without a
 * connection: the sequence checks are the part that must not depend on a socket
 * behaving.
 */
export class OpReader {
  /** The seq the next server frame must carry; `0` means "unknown, accept whatever
   * arrives next" (after a replay, a gap or a local overflow). */
  #expected = 0;
  /** True once a terminal frame was delivered. The channel is over. */
  #terminal = false;
  #closed = false;
  #dropped = 0;
  #queue: WireOpFrame[] = [];
  #waiter: ((frame: WireOpFrame | null) => void) | null = null;
  /** Serializes readers: one `next()` in flight at a time. */
  #readChain: Promise<void> = Promise.resolve();
  /** Reads currently queued or waiting on this channel. */
  #reading = 0;

  /** True while somebody is already reading: a second waiter would queue behind
   * them, and an abandoned one would swallow a frame. */
  get busy(): boolean {
    return this.#reading > 0;
  }

  constructor(private readonly capacity = 256) {}

  /** True when nothing more can be read (a terminal frame was delivered, or the
   * reader was closed). */
  get done(): boolean {
    return this.#terminal || this.#closed;
  }

  /** Record one routed frame. At most once: a full buffer drops the oldest frame and
   * reports the drop on the next read. */
  push(frame: WireOpFrame): void {
    if (this.done) return;
    const waiter = this.#waiter;
    if (waiter) {
      this.#waiter = null;
      waiter(frame);
      return;
    }
    if (this.#queue.length >= Math.max(1, this.capacity)) {
      this.#queue.shift();
      this.#dropped += 1;
    }
    this.#queue.push(frame);
  }

  /** Resolve any pending read with "the channel is gone". */
  close(): void {
    this.#closed = true;
    const waiter = this.#waiter;
    this.#waiter = null;
    waiter?.(null);
  }

  /**
   * Read the next channel frame, or `null` when `timeoutMs` elapses first.
   *
   * `seq` is validated strictly against the channel's own ordering: a repeat
   * answers `seq_replayed`, a skip `seq_gap`, and both report the violation once and
   * let the session resynchronize on the following frame. A terminal frame is
   * delivered once; afterwards this answers `ended` — the authoritative state is
   * `OpSession.status`.
   */
  async next(timeoutMs?: number): Promise<OpEvent | null> {
    // The whole read is serialized, not just the wait: a reader that queued
    // behind another must re-check the buffer when its turn comes, or a batch
    // that landed in the same tick is skipped and the order inverts.
    this.#reading += 1;
    const chained = this.#readChain.then(() => this.#nextOnce(timeoutMs));
    this.#readChain = chained.then(
      () => undefined,
      () => undefined,
    );
    return chained.finally(() => {
      this.#reading -= 1;
    });
  }

  async #nextOnce(timeoutMs?: number): Promise<OpEvent | null> {
    if (this.done) throw endedError();
    if (this.#dropped > 0) {
      const skipped = this.#dropped;
      this.#dropped = 0;
      // Frames are gone: the seq chain cannot be checked any more, so it restarts
      // from whatever arrives next.
      this.#expected = 0;
      throw new OpError("lagged", "the local op buffer dropped " + skipped + " frames", { skipped });
    }
    let frame = this.#queue.shift();
    if (frame === undefined) {
      frame = (await this.#awaitFrame(timeoutMs)) ?? undefined;
      if (frame === undefined) {
        if (this.#closed) throw endedError();
        return null;
      }
    }
    return this.#accept(frame);
  }

  /** Wait for the next frame; callers are already serialized by `next`. */
  #awaitFrame(timeoutMs?: number): Promise<WireOpFrame | null> {
    return this.#awaitFrameOnce(timeoutMs);
  }

  #awaitFrameOnce(timeoutMs?: number): Promise<WireOpFrame | null> {
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const done = (frame: WireOpFrame | null): void => {
        if (timer !== null) {
          clearTimeout(timer);
          timer = null;
        }
        if (this.#waiter === done) this.#waiter = null;
        resolve(frame);
      };
      if (timeoutMs !== undefined) timer = setTimeout(() => done(null), Math.max(0, timeoutMs));
      this.#waiter = done;
    });
  }

  #accept(frame: WireOpFrame): OpEvent {
    const seq = typeof frame.seq === "number" ? frame.seq : 0;
    if (this.#expected !== 0 && seq !== this.#expected) {
      const expected = this.#expected;
      // Report the violation once, then accept the next frame whatever its seq: a
      // caller that needs the truth has `op.status`.
      this.#expected = 0;
      throw new OpError(
        seq < expected ? "seq_replayed" : "seq_gap",
        seq < expected
          ? "the op channel replayed seq " + seq + " after seq " + (expected - 1)
          : "the op channel delivered seq " + seq + " where seq " + expected + " was due",
        { expected, got: seq },
      );
    }
    const event = eventFromFrame(frame);
    this.#expected = seq + 1;
    if (isTerminal(event)) this.#terminal = true;
    return event;
  }
}

/** The call params every op-channel method takes. */
function opParams(opId: string): Record<string, unknown> {
  return { op_id: opId };
}

/** Timed out inside `awaitDone` while waiting for one status read. */
class DeadlineHit extends Error {}

/** The largest delay `setTimeout` honours (a signed 32-bit millisecond count). */
const MAX_TIMER_MS = 2_147_483_647;

function withTimeout<T>(work: Promise<T>, ms: number): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    // setTimeout takes a signed 32-bit delay: anything larger fires on the next
    // tick, which turned a 30-day deadline into an immediate failure. Clamp to
    // the largest delay the runtime honours (the wait is still bounded by the
    // caller's own re-checks).
    const delay = Math.min(Math.max(0, ms), MAX_TIMER_MS);
    const timer = setTimeout(() => reject(new DeadlineHit()), delay);
    work.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error: unknown) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function sleepFor(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function isChannelNoise(error: unknown): boolean {
  if (!(error instanceof OpError)) return false;
  return (
    error.kind === "ended" ||
    error.kind === "lagged" ||
    error.kind === "seq_replayed" ||
    error.kind === "seq_gap"
  );
}

/** True for the call failures that mean "the link is down": the op itself is still
 * alive on the server, so collection keeps trying until the deadline. */
function isTransportTrouble(error: unknown): boolean {
  const object = asRecord(error);
  if (!object) return false;
  const kind = object.kind;
  if (kind === "transport" || kind === "timeout") return true;
  return isTransportTrouble(object.cause);
}

/**
 * A live handle on one accepted op.
 *
 * Created by `RpcClient.op`; every session for the same op shares one frame reader
 * (there is exactly one logical consumer per channel — `next` serializes callers)
 * and one outbound seq counter, which the client keeps per op so a rebuilt session
 * continues where its predecessor stopped.
 */
export class OpSession {
  readonly #client: RpcClient;
  readonly #opId: string;
  readonly #method: string | undefined;
  readonly #reader: OpReader;

  /** @internal Build through `RpcClient.op` / `RpcClient.opWithMethod`. */
  constructor(client: RpcClient, opId: string, method: string | undefined, reader: OpReader) {
    this.#client = client;
    this.#opId = opId;
    this.#method = method;
    this.#reader = reader;
  }

  /** The op handle. */
  get opId(): string {
    return this.#opId;
  }

  /**
   * The method whose handler deferred the work, when known.
   *
   * `op.attach` / `op.status` only need the handle, but every op frame the client
   * sends must name the accepted method, so a session built for an id this client
   * did not accept carries `undefined` and refuses to send input until it is
   * rebuilt with `RpcClient.opWithMethod`.
   */
  get method(): string | undefined {
    return this.#method;
  }

  /** Read the next channel frame (see `OpReader.next`). */
  async next(): Promise<OpEvent> {
    const event = await this.#reader.next();
    if (event === null) throw endedError();
    return event;
  }

  /** The authoritative status read (`op.status`, or `ops.result` on a legacy
   * connection). */
  async status(): Promise<OpStatus> {
    const method = this.#channelUsable ? OP_STATUS_METHOD : OPS_RESULT_METHOD;
    return this.#readStatus(method);
  }

  /** Request best-effort cancellation (`op.cancel`, or the `ops.cancel` alias on a
   * legacy connection). The flag is advisory: the worker may finish anyway. */
  async cancel(): Promise<{ opId: string; status: OpOutcomeStatus; cancelRequested: boolean }> {
    const method = this.#channelUsable ? OP_CANCEL_METHOD : OPS_CANCEL_METHOD;
    let value: unknown;
    try {
      value = await this.#client.call<unknown>(method, opParams(this.#opId));
    } catch (error) {
      throw OpError.fromRpc(error);
    }
    const object = asRecord(value);
    if (!object || typeof object.op_id !== "string") {
      throw new OpError("protocol", method + " answered an unreadable result");
    }
    const status = object.status;
    return {
      opId: object.op_id,
      status: status === "completed" || status === "failed" ? status : "pending",
      cancelRequested: object.cancel_requested === true,
    };
  }

  /** Bind this connection to the op (WebSocket only, same principal). Required after
   * a reconnect before `sendInput` or `answer` can work: the op channel belongs to a
   * connection, and a fresh one starts detached. */
  async attach(): Promise<OpStatus> {
    return this.#channelCall(OP_ATTACH_METHOD);
  }

  /** Release this connection from the op. The worker keeps running and the outcome
   * stays collectable through `status`. */
  async detach(): Promise<OpStatus> {
    return this.#channelCall(OP_DETACH_METHOD);
  }

  /**
   * Send additional input (`input` frame) and return its client seq.
   *
   * The seq is strictly increasing per op and the counter outlives the sessions
   * (the server refuses a replay with `-32056`, and a refused frame ends the
   * channel). The method must be known: it is echoed on every op frame. An op frame
   * has no correlating id, so this resolves once the frame is on the wire.
   */
  async sendInput(params?: unknown): Promise<number> {
    return this.#sendFrame("input", undefined, params);
  }

  /** Answer the `ask` that carried `askSeq`, and return the frame's client seq.
   * `askSeq` is the `ref` of the answer: the server refuses an answer naming no
   * outstanding ask (or one already answered) with `-32056` `no_outstanding_ask`. */
  async answer(askSeq: number, params?: unknown): Promise<number> {
    return this.#sendFrame("answer", askSeq, params);
  }

  /**
   * Wait for the op to settle and return its outcome.
   *
   * The terminal frame is notification, not proof (delivery on the push lane is at
   * most once), so this also polls `status` on the client's op-poll cadence and
   * answers as soon as either says the op is settled — the outcome always comes from
   * the authoritative read. A **settled failure is a value, not an error**: a
   * resolved outcome with `status: "failed"` carries the worker's error, while a
   * rejection means collection itself failed.
   */
  async awaitDone(deadlineMs: number): Promise<OpOutcome> {
    const started = Date.now();
    const end = started + Math.max(0, deadlineMs);
    const atDeadline = (): OpError =>
      new OpError("deadline", "the op did not settle within " + deadlineMs + "ms", { deadlineMs });
    if (!Number.isFinite(end) || end <= started) throw atDeadline();
    const cadence = this.#client.opPoll;
    let delay = cadence.initial;
    let firstPass = true;
    for (;;) {
      const remaining = end - Date.now();
      if (remaining <= 0) throw atDeadline();
      // One predicate, one place: whether this round actually waited on the
      // channel. Three separate guards (legacy / reader done / reader busy)
      // kept letting a fourth case through, each time as an RTT-speed
      // `op.status` storm.
      let waited = false;
      const canWait =
        !firstPass && this.#channelUsable && !this.#reader.done && !this.#reader.busy;
      if (canWait) {
        try {
          const wait = Math.min(remaining, delay);
          // Racing is safe here: `canWait` proved nobody else owns the channel,
          // so a lost race cannot strand another reader's frame. A read already
          // in flight would swallow one (an `ask` lost that way strands the
          // worker), which is why `busy` skips the channel entirely.
          waited = true;
          const event = await Promise.race([
            this.#reader.next(wait),
            sleepFor(wait).then(() => null),
          ]);
          if (event !== null && isTerminal(event)) return (await this.status()).outcome;
        } catch (error) {
          // The channel cannot answer (a gap, a dropped frame, a terminal frame
          // already consumed): fall through to the authoritative read.
          if (!isChannelNoise(error)) throw error;
        }
      }
      firstPass = false;
      const left = end - Date.now();
      if (left <= 0) throw atDeadline();
      try {
        const status = await withTimeout(this.status(), left);
        if (isSettled(status.outcome)) return status.outcome;
      } catch (error) {
        if (error instanceof DeadlineHit) throw atDeadline();
        // Transport trouble: the op is still alive on the server, so keep trying.
        if (!isTransportTrouble(error)) {
          throw error instanceof OpError ? error : OpError.fromRpc(error);
        }
      }
      // Pacing: a wait on the channel *is* this round's sleep. Any round that
      // did not wait must sleep here, whatever the reason it could not.
      if (!waited) {
        const pause = Math.min(delay, Math.max(0, end - Date.now()));
        if (pause > 0) await sleepFor(pause);
      }
      delay = Math.min(delay * cadence.factor, cadence.max);
    }
  }

  async #readStatus(method: string): Promise<OpStatus> {
    let value: unknown;
    try {
      value = await this.#client.call<unknown>(method, opParams(this.#opId));
    } catch (error) {
      throw OpError.fromRpc(error);
    }
    const status = parseOpStatus(value);
    if (!status) throw new OpError("protocol", method + " answered an unreadable status");
    return status;
  }

  async #channelCall(method: string): Promise<OpStatus> {
    this.#requireChannel();
    return this.#readStatus(method);
  }

  async #sendFrame(
    phase: "input" | "answer",
    askRef: number | undefined,
    params: unknown,
  ): Promise<number> {
    this.#requireChannel();
    const method = this.#method;
    if (method === undefined || method === "") {
      throw new OpError(
        "unknown_method",
        "no accepted method is known for op " +
          this.#opId +
          "; rebuild the session with opWithMethod",
      );
    }
    if (askRef !== undefined && (!Number.isSafeInteger(askRef) || askRef < 1 || askRef > MAX_SEQ)) {
      throw new OpError("protocol", "an answer needs a valid ask ref, got " + String(askRef));
    }
    const seq = this.#client.nextOpSeq(this.#opId);
    if (!Number.isSafeInteger(seq) || seq < 1 || seq > MAX_SEQ) {
      throw new OpError(
        "protocol",
        "the client seq counter for op " + this.#opId + " left the wire range",
      );
    }
    const frame = buildOpFrame(this.#opId, phase, seq, method, {
      params,
      ...(askRef !== undefined ? { ref: askRef } : {}),
    });
    try {
      // Validate before the frame reaches the socket: a shape the wire would refuse
      // must not end a live channel.
      JSON.stringify(frame);
      this.#client.sendOpFrame(frame);
    } catch (error) {
      if (error instanceof OpError) throw error;
      throw OpError.fromRpc(error);
    }
    return seq;
  }

  /** True when this connection serves the op channel: the kind dialect (op frames
   * are always kind frames) plus both ends' `op` declaration. */
  get #channelUsable(): boolean {
    const negotiated = this.#client.negotiated;
    return this.#client.dialect === "kind" && negotiated !== null && supports(negotiated, "op");
  }

  #requireChannel(): void {
    if (this.#channelUsable) return;
    const negotiated = this.#client.negotiated;
    throw new OpError(
      "unsupported",
      "the op channel needs the kind dialect and the op feature (" +
        (negotiated === null
          ? "no connection has completed a handshake yet"
          : "the connection settled on the " + negotiated.dialect + " dialect") +
        ")",
      { feature: "op" },
    );
  }
}
