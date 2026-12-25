# The PLANA MCP server leg — a stateless Model Context Protocol endpoint

Status: **active** (implemented by `plana-mcp-server`; the executable form
of this document is `packages/mcp-server/tests/`).
中文版：[server-leg.md](../../zh-Hans/mcp/server-leg.md))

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

Errors travel on two channels and stay distinguishable to the client:

| failure | wire shape |
| --- | --- |
| protocol: unknown method, unknown tool, malformed params, bad JSON | JSON-RPC `error` object (`-32601`, `-32602`, `-32600`, `-32700`) |
| tool: the handler returns `ToolError` | a **successful** result: `{ "content": [{ "type": "text", "text": "…" }], "isError": true }` |

## 2. Methods

| method | result |
| --- | --- |
| `initialize` | `protocolVersion` (§3), `capabilities.tools.listChanged = false`, `serverInfo` from `ServerInfo`, `instructions` when configured |
| `ping` | `{}` |
| `tools/list` | `{ "tools": [ToolSpec…] }` |
| `tools/call` | `{ "content": [...], "isError"? }` |
| `prompts/list` · `resources/list` · `resources/templates/list` | `{ "prompts": [] }` · `{ "resources": [] }` · `{ "resourceTemplates": [] }` — answered empty because some harnesses (OpenCode) call them unconditionally |
| any `notifications/*` | no response |
| anything else | `-32601` |

Rules: the request `id` is echoed verbatim (string or number); a `null` or
absent `id` is a notification and gets no reply; `jsonrpc` must be exactly
`"2.0"`; batch arrays are refused with `-32600` (MCP dropped batching in
`2025-06-18`). The server keeps no state between calls — `initialize` may be
repeated, skipped or interleaved with calls.

## 3. Protocol version negotiation

The server holds a `VersionSet` (default `2024-11-05`, `2025-03-26`) and
answers `initialize` with the highest supported revision that is not above the
requested one:

| client asks | server answers |
| --- | --- |
| `2024-11-05` | `2024-11-05` |
| `2025-03-26` | `2025-03-26` |
| `2025-11-25` (what DSH and OpenCode ask for) | `2025-03-26` — the newest supported revision, never an error |
| absent | `2025-03-26` |
| older than every supported revision | `2024-11-05` |

Revisions compare as strings (`YYYY-MM-DD` sorts chronologically). A newer
revision joins the default set only after a live harness has run against it.

## 4. Transports

**stdio** (`run_stdio`): newline-delimited JSON-RPC on stdin/stdout; stdout
carries responses only, nothing is written for notifications. Each request is
dispatched in its own task, so a long `tools/call` never delays the `ping`
behind it. The loop ends at EOF, after every in-flight request is answered;
startup does no work beyond reading the first line.

**Streamable HTTP** (`HttpLeg`, the `2025-03-26` wire form): one `POST`
endpoint; a request answers `200` with a JSON body, a notification answers
`202` with no body, `GET` and `DELETE` answer `405`. Stateless — no
`Mcp-Session-Id` is issued, required or honoured. Mount it with
`HttpLeg::new(server, bearer).mount_at("/mcp")` into any axum `Router`.

## 5. Authentication

The stdio leg authenticates nothing: whoever owns the pipe owns the process.
The HTTP leg is guarded by `Bearer`:

- `Bearer::Closed` (the default) — no token configured; every request answers
  `503` and nothing is dispatched. The face stays closed until an operator
  opens it.
- `Bearer::Open(token)` — `Authorization: Bearer <token>` is required and
  compared in constant time; a missing and a wrong token both answer `401`
  with `WWW-Authenticate: Bearer`.

## 6. Not in this leg

Sessions, the SSE answer form and server-initiated streams, batch input,
`notifications/*` emission (`list_changed`, progress), `elicitation`,
resource and prompt content, structured `outputSchema` results. Each is a
later addition once a consumer needs it; the contract is shaped so they fit
behind `McpHandler` without changing the transports.
