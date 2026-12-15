/**
 * The one error type every call path rejects with.
 *
 * Lives in its own module (rather than beside `RpcClient`) so the dialect, op and
 * event modules can construct it without importing the client itself — the client
 * is the module that imports them, and a cycle there would evaluate a class binding
 * mid-definition. `client.ts` re-exports it, so the public import path is
 * unchanged.
 */

export type RpcErrorKind =
  | "transport"
  | "timeout"
  | "forbidden"
  | "rpc"
  | "unsupported";

export class RpcError extends Error {
  readonly kind: RpcErrorKind;
  readonly method: string;
  /**
   * The JSON-RPC error code from the wire envelope, when the server sent one
   * (-32002 authz denial, -32001 not-found gate, -32032 rate limit, the op
   * registry's -32052..-32056, ...). Absent for transport/timeout failures that
   * never produced an envelope. Consumers branch on `kind` first; this field is
   * the machine-readable half of the failure — the message string is prose and
   * only the desktop gateway prefixes the code into it, so web-side
   * string-matching on messages is structurally blind (the reason this field
   * exists — see chest ledger L67).
   */
  readonly code?: number;
  /**
   * The wire `error.data` payload, verbatim. The structured half of a refusal:
   * `reason` / `detail` / `feature` (below) are its documented members, and the
   * rest stays inspectable for whatever a service adds.
   */
  readonly data?: unknown;

  constructor(kind: RpcErrorKind, method: string, message: string, code?: number, data?: unknown) {
    super(message);
    this.name = "RpcError";
    this.kind = kind;
    this.method = method;
    this.code = code;
    this.data = data;
  }

  /** The machine-readable `data.reason` the server attached, when it did:
   * `feature_required`, `transport_unsupported`, `topic_empty`,
   * `topic_too_long`, `hub_capacity`, `op_frame_refused`, ... */
  get reason(): string | undefined {
    return this.#dataField("reason");
  }

  /** The stable `data.detail` sub-reason, when the server attached one
   * (`seq_replayed`, `not_attached`, `server_disabled`, `client_not_declared`, ...). */
  get detail(): string | undefined {
    return this.#dataField("detail");
  }

  /** The capability a `feature_required` refusal is about. */
  get feature(): string | undefined {
    return this.#dataField("feature");
  }

  #dataField(field: string): string | undefined {
    const data = this.data;
    if (data === null || typeof data !== "object" || Array.isArray(data)) return undefined;
    const value = (data as Record<string, unknown>)[field];
    return typeof value === "string" ? value : undefined;
  }
}
