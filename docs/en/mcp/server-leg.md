# The PLANA MCP server leg — a stateless Model Context Protocol endpoint

Status: **active** (implemented by `plana-mcp-server`; the executable form
of this document is `packages/mcp-server/tests/`).
中文版：[server-leg.md](../../zh-Hans/mcp/server-leg.md)

`plana-mcp-server` lets any celestia service expose its verbs as Model
Context Protocol (MCP) tools, so an external agent harness (Claude Code,
Codex, OpenCode, DSH, …) can drive the service as an execution backend. The
crate is the protocol and transport leg only: it owns JSON-RPC 2.0 dispatch,
protocol-version negotiation and two transports, all on one tool-handler
contract. The tool set belongs to the embedding service.

## 1. Handler contract

A service implements `McpHandler`: `list_tools()` returns the advertised
`ToolSpec`s and `call_tool(name, arguments)` runs one. The dispatcher consults
`list_tools()` before every `tools/call`, so an unknown tool is a protocol
error rather than a call into the handler; keep the list cheap.

A `ToolSpec` carries `name`, `description`, `inputSchema`, and an optional
`annotations` object (MCP `ToolAnnotations`, camelCase: `title`,
`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`; unset
hints are omitted). The hints are advisory — a client uses them to place a
confirmation or to treat a tool as retryable — and are not a boundary.

Errors travel on two channels and stay distinguishable to the client:

| failure | wire shape |
| --- | --- |
| protocol: unknown method, unknown tool, malformed params, bad JSON | JSON-RPC `error` object (`-32601`, `-32602`, `-32600`, `-32700`) |
| tool: the handler returns `ToolError` | a **successful** result: `{ "content": [{ "type": "text", "text": "…" }], "isError": true }` |

A third channel is the transport's own limit, in the reserved
implementation-defined range: `-32000` on a stdio line over the configured
maximum and `-32001` on a `tools/call` refused by the stdio in-flight cap.

## 2. Methods

| method | result |
| --- | --- |
| `initialize` | `protocolVersion` (§3), `capabilities.tools.listChanged = false`, `serverInfo` from `ServerInfo`, `instructions` when configured |
| `ping` | `{}` |
| `tools/list` | `{ "tools": [ToolSpec…] }` |
| `tools/call` | `{ "content": [...], "isError"? }` |
| `prompts/list` · `resources/list` · `resources/templates/list` | `{ "prompts": [] }` · `{ "resources": [] }` · `{ "resourceTemplates": [] }` — answered empty because some harnesses (OpenCode) call them unconditionally |
| a JSON-RPC batch array | item-by-item dispatch → one array of answers, or no answer when every item was a notification (§3, batch rule) |
| any `notifications/*` | no response |
| anything else | `-32601` |

Rules: the request `id` is echoed verbatim (string or number) on every answer
to a request; a `null` or absent `id` is a notification and gets no reply —
from the dispatcher and from the stdio leg's `Busy` refusal alike; `jsonrpc`
must be exactly `"2.0"`; a scalar (non-object) message answers `-32600` with
`id: null`. The
server keeps no state between calls — `initialize` may be repeated, skipped or
interleaved with calls.

## 3. Protocol version negotiation

The server holds a `VersionSet`. **Without `with_versions`** each transport has
its own default set: stdio `{2024-11-05, 2025-03-26}`, Streamable HTTP
`{2025-03-26}` (`2024-11-05` had no Streamable HTTP transport — its HTTP form
was HTTP+SSE, which this leg does not serve, so an HTTP client asking for it is
answered `2025-03-26`). A server's `with_versions`, or the HTTP leg's
`with_versions`, overrides the set.

`initialize` is answered with the highest supported revision that is not above
the requested one; when every supported revision is above the request (a
request older than the oldest revision), the oldest supported revision is
answered:

| client asks | server answers (stdio default) | server answers (HTTP default) |
| --- | --- | --- |
| `2024-11-05` | `2024-11-05` | `2025-03-26` |
| `2025-03-26` | `2025-03-26` | `2025-03-26` |
| `2025-11-25` (what DSH and OpenCode ask for) | `2025-03-26` — the newest supported revision, never an error | `2025-03-26` |
| absent | `2025-03-26` | `2025-03-26` |
| older than every supported revision | `2024-11-05` | `2025-03-26` |

Revisions compare as strings (`YYYY-MM-DD` sorts chronologically); the set does
not validate the date shape. A newer revision joins the default set only after
a live harness has run against it.

**Batch rule.** A batch array is accepted or refused by the newest supported
revision of the server (`VersionSet::batching_allowed`, i.e. newest <
`2025-06-18`): with the default sets (`2024-11-05` / `2025-03-26`) an array is a
JSON-RPC batch — each item is dispatched and the answers come back as one
array, or nothing when every item was a notification; a server whose newest
revision is `2025-06-18` or later refuses the array with one `-32600` (batching
was removed in that revision). An empty batch answers `-32600`; a non-object
batch element answers its own `-32600` inside the array.

**Batch caps.** A batch is also refused whole — one `-32600` before any item
runs — when it has more than `BatchLimits::max_batch_items` items (default
`DEFAULT_MAX_BATCH_ITEMS` = 64) or more than `max_batch_calls` `tools/call`
items (default 64); `McpServer::with_batch_limits` changes both. A refused
batch answers nothing when every item is a notification; an **empty** batch is
always refused, whatever the revision. A dispatched batch materialises all its
answers at once, so its peak memory is bounded by `max_batch_items` × the size
of one answer — the reason for the cap. 64 keeps that product small for any
tool table while leaving room for every real harness batch (none of the
harnesses tried sends more than a handful of items). On stdio the cap runs
**before** any in-flight permit is taken, so an over-cap batch answers the same
single `-32600` whether the leg is busy or not; there `max_batch_calls` is a
defensive bound only — the 8 permits are exhausted long before 64 calls, and a
batch that passes the cap but cannot get its permits is answered busy (next
section).

## 4. Transports

**stdio** (`run_stdio`): newline-delimited JSON-RPC on stdin/stdout; stdout
carries responses only, nothing is written for notifications. Responses go out
as they complete, correlated by `id`; the loop ends at EOF after every in-flight
request is answered, and startup does no work beyond reading the first line.
Three bounds:

- **Line length** — one line is at most `max_line_bytes` bytes before the
  newline (default `DEFAULT_MAX_LINE_BYTES` = 1 MiB, far above any `tools/call`
  envelope). The reader holds at most the line prefix plus one buffer chunk; an
  over-long line is drained to its newline and answered `-32000` (id `null`) —
  the session continues.
- **Concurrent calls** — a message is charged one permit per `tools/call` item
  (a single call: one; a batch: one per call item, taken together before
  anything runs) out of `max_in_flight_calls` (default 8). `initialize`,
  `ping`, the list calls, malformed input and a batch without `tools/call` are
  answered inline with no permit and no task, so a slow call never delays them;
  a `tools/call` whose params are malformed still takes its permit (charging
  precedes dispatch). A message that cannot get all its permits is refused at
  once with `-32001` (`Busy`) instead of queueing — queueing would stall the
  reader and the `ping` behind it. The refusal keeps JSON-RPC's shapes: a
  request gets one error object with its own id, a batch gets one array with
  one error object per id-bearing item, a notification gets nothing; and it is
  bounded: a busy array larger than `max_busy_bytes` (default
  `DEFAULT_MAX_BUSY_BYTES` = 64 KiB) collapses to one `-32001` object with a
  null id ("batch refused"), so a refused batch never amplifies its input. The
  consuming harness retries a busy call the way it retries its own `busy`.
- **Bad bytes** — a line that is not UTF-8 is answered `-32700` (id `null`) and
  skipped; only a real I/O error ends the session.

**Streamable HTTP** (`HttpLeg`, the `2025-03-26` wire form): one endpoint;
`POST` answers `200` with a JSON body, a notification (or an all-notification
batch) `202` with no body. Stateless — no `Mcp-Session-Id` is issued, required
or honoured. Mount it with `HttpLeg::new(server, bearer).mount_at("/mcp")` into
any axum `Router`. Every request passes these gates in order:

1. **Admission** — `Bearer::Closed` answers `503` to everything; `Bearer::Open`
   answers a missing or wrong token `401`. Nothing else is looked at first, so
   a closed face answers `503` (and a wrong token `401`) even to a `GET` or an
   over-cap `POST`.
2. **Method** — only `POST`; `GET` and `DELETE` answer `405` with `Allow: POST`.
3. **Origin** — a request without `Origin` is admitted (non-browser MCP clients
   do not send one); a request with `Origin` must name the request's own `Host`
   (default ports normalized) or an origin added with `HttpLeg::allow_origin`;
   otherwise `403`. `Origin: null` is never admitted. This is the MCP
   DNS-rebinding safeguard: it covers browsers (a page on another origin cannot
   drive the endpoint); it is not authentication — the bearer is — and a missing
   `Origin` is not evidence of anything. The allow list is exact origin text, so
   behind a reverse proxy that rewrites `Host` the external origin must be
   listed explicitly.
4. **Body** — read up to `max_body_bytes` (default `DEFAULT_MAX_BODY_BYTES` =
   2 MiB, made explicit by this leg); a larger body answers `413`.
   `HttpLeg::with_max_body_bytes` sets another cap. The leg reads the raw body
   itself, so axum's `DefaultBodyLimit` does not apply to it; a host that puts
   its own limit around the router must keep the two consistent.
5. **Parse / dispatch** — a non-JSON body answers `200` with a `-32700` error
   object (not `400`: MCP does not mandate a status for this); the JSON-RPC
   answer is `200`, a notification `202`.

## 5. Authentication

The stdio leg authenticates nothing: whoever owns the pipe owns the process.
The HTTP leg is guarded by `Bearer`, first in the gate order above:

- `Bearer::Closed` (the default) — no token configured; every request answers
  `503` and nothing is dispatched. The face stays closed until an operator
  opens it.
- `Bearer::Open(token)` — `Authorization: Bearer <token>` is required; a
  missing and a wrong token both answer `401` with `WWW-Authenticate: Bearer`.
  The comparison (`ct_eq`) is constant time over equal-length values and
  returns early on a length mismatch, so the token length leaks (accepted: the
  length is not treated as a secret, and evernight's `ct_eq` is the same shape).

## 6. Not in this leg

Sessions, the SSE answer form and server-initiated streams (including progress
notifications and `list_changed`), progress tokens and cancellation handles — a
`notifications/cancelled` is ignored and an in-flight `tools/call` is never
cancelled by the leg (a consumer polls instead), `elicitation`, resource and
prompt content, structured `outputSchema` results. The `MCP-Protocol-Version`
request header (`2025-06-18`+) is ignored: the leg is stateless and negotiates
from `initialize` / its own set. `server/discover` (`2026-07-28`) is not
implemented: this leg answers the legacy `initialize` shape only. Connection
concurrency, timeouts and invocation rate limiting belong to the host — the leg
caps request bodies and stdio lines, not request rates. Each item is a later
addition once a consumer needs it; the contract is shaped so they fit behind
`McpHandler` without changing the transports. (`McpServer::handle_line` is a
public convenience — parse one line and dispatch — kept for callers that frame
lines themselves; both legs use `handle_message`.)
