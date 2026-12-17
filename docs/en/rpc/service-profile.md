# The PLANA service profile — strict WebSocket JSON-RPC 2.0

Status: **draft** (implemented by `plana-rpc-server`, conformance suite in
`packages/rpc-server/tests/conformance.rs`)

This document defines the wire profile that hosted celestia services expose
and that third parties may reimplement. The protocol and the
[`plana-rpc-server`] framework are open; hosted instances (for example
`gateway.celestia.world`) are celestia's own deployments of it.

The profile is a *narrow* dialect of JSON-RPC 2.0: everything a client can
do is a request/response call, the heartbeat, and — once the connection
declared the matching feature — a client `event` frame (`client-events`) or
a client `op` frame (`op`). There is no batch input, and no server-initiated
stream other than what a handler pushes on an established connection. Every
frame is one of the four wire shapes defined in §1.1; `protocol_version`
stays `1` and capabilities are negotiated as feature names.

## 1. Envelope

- The envelope is JSON-RPC 2.0 as canonically defined in
  `plana::jsonrpc` (`packages/plana/src/jsonrpc/types.rs`) — the single canonical
  definition across the fleet. `"jsonrpc": "2.0"` is required on every
  frame.
- One JSON object per WebSocket **text** frame. Binary frames are a
  protocol violation (close code `1003`).
- A `call` carries a UUID `id`: version 4 or 7, lowercase and hyphenated
  (`Uuid::parse_str` plus a round-trip string comparison). UUID v7 is the
  canonical client format (time-ordered, lexicographically sortable). A
  numeric `id` is legal only on the legacy shapes of §1.1; a kind `call` or
  `reply` requires a UUID string, and `strict` never emits a legacy frame at
  all, so a frame-level refusal that concerns a non-UUID id is answered with
  `id: null` there.
- A request with `id` MUST be answered exactly once by a response echoing
  the id (success carries `result`; failure carries `error` and no
  `result`).
- Error responses to unparseable frames carry `"id": null`
  (JSON-RPC 2.0 mandate). The wire narrows that: a `reply` may carry a null
  id only when its `error.code` is `-32700` or `-32600`, so a frame-level
  refusal echoes the sender's id when the id is a legal reply id and answers
  `null` otherwise (`strict` normalizes a legacy-shaped id to `null` rather
  than emit a legacy frame).

### 1.1 Wire frames and negotiated capabilities

A peer speaks the four frame shapes defined in `plana::jsonrpc::wire`
(`packages/plana/src/jsonrpc/wire.rs`). Every frame carries `kind`
(`call` / `reply` / `event` / `op`) and `jsonrpc`; the other members are
per kind:

| Frame | Required | Forbidden |
|---|---|---|
| `call` | `id` (UUID v4/v7), non-empty `method` | `op_id`, `phase`, `seq`, `ref`, `result`, `error`, `expires_in`, `expires_at` |
| `reply` | `id` (UUID v4/v7, or null on a `-32700`/`-32600` error); exactly one of `result` / `error` — unless it is an op acceptance, which carries `op_id` + `expires_in` and neither `result` nor `error` | `method`, `params`, `phase`, `seq`, `ref`; on an acceptance also `result` and `error`; without `op_id` also `expires_in` and `expires_at` |
| `event` | non-empty `method` | `id`, `op_id`, `phase`, `seq`, `ref`, `result`, `error`, `expires_in`, `expires_at` |
| `op` | `op_id` (UUID v4/v7), `phase`, `seq` (1..=2^53-1), non-empty `method` | `id`, `expires_in`, `expires_at`; per phase: `progress`/`ask`/`input` forbid `result`, `error`, `ref`; `answer` requires `ref` (the seq of an outstanding `ask`, 1..=2^53-1) and forbids `result`/`error`; `done` forbids `error`, `params`, `ref`; `error` requires `error` and forbids `result`, `params`, `ref` |

An `op`-accepting `reply` carries `expires_in` in `1..=86400` seconds and an
optional positive safe-integer `expires_at` (Unix epoch milliseconds).
Presence is checked, not only value: an explicit `null` in a forbidden
member is refused like any other value, because the parser reads the raw
key set before it maps the frame.

The six `op` phases are `progress` / `input` / `ask` / `answer` / `done` /
`error`. A client may originate `input` and `answer` only; a server may
originate `progress`, `ask`, `done` and `error` only. `done` and `error` are
terminal: a channel ends with exactly one terminal frame.

Frame validation failures answer `-32600` plus a machine-readable
`data.reason` taken from the wire enum (`FrameReason`, serialized
snake_case); `-32700` stays the parse error. The vocabulary is `parse`,
`invalid_shape`, `batch_not_supported`, `transport_unsupported`,
`missing_kind`, `unknown_kind`, `jsonrpc_version`, `id_missing`,
`id_not_uuid`, `id_forbidden`, `method_missing`, `method_forbidden`,
`params_forbidden`, `result_and_error`, `result_missing`, `result_forbidden`,
`error_required`, `error_forbidden`, `op_id_missing`, `op_id_invalid`,
`op_id_forbidden`, `phase_missing`, `phase_unknown`, `phase_forbidden`,
`seq_missing`, `seq_invalid`, `seq_forbidden`, `ref_required`,
`ref_invalid`, `ref_forbidden`, `expires_required`, `expires_invalid`,
`expires_forbidden`, `terminal_violation`, `kind_method_mismatch`,
`direction_violation`. Two of them — `terminal_violation` and
`kind_method_mismatch` — exist in the enum but have no producer in this
revision; a conformant peer must still be able to read them.

Capabilities are negotiated per connection, never by a version bump:
`rpc.negotiate {"protocol_version": 1, "features": [...]}` records the
peer's feature set (`kind`, `op`, `event-fanout`, `client-events`,
`reverse-call`) and answers the four members `protocol_version`,
`features`, `client_features` and `wire_mode` — the server set, the
recorded echo and the configured dialect. An unknown feature name answers
`-32602` (a typo must not read as "unsupported"), and so does a
`protocol_version` other
than `1`. Declaring `op` or `reverse-call` also implies `kind` on both
sides: those paths send kind frames. A second handshake on the same
connection merges into the first.

The instance announces `kind` and `op` always, and `event-fanout` only when
it actually mounts the broadcast hub (§8.3); `reverse-call` is not
announced by any server in this revision. The reference clients declare
`kind`, `op` and `client-events` by default and leave `event-fanout` to the
caller, because declaring it changes what the server may push.

The three wire modes are `legacy`, `dual` (the default) and `strict`. In
`dual` the server accepts both shapes and emits `kind` frames only to peers
that declared `kind`; the dialect follows the connection's declaration, not
the shape of the individual request — a peer that declared `kind` receives a
kind reply even for a legacy-shaped request, provided that request's id is a
UUID. A reply that would not be a legal kind frame — a legacy id, a null id
on a non-parse error — falls back to the legacy shape. `legacy` always
answers the pre-wire shape, and `strict` requires `kind` and refuses a legacy frame
with `-32600` + `data.reason = "missing_kind"`. A legacy frame that pairs
contradictory JSON-RPC members is refused in `dual` and `legacy` with `-32600` +
`data.reason = "invalid_shape"` instead of being read twice.

Inbound `event` and `op` frames require the declared `client-events` /
`op` feature: a kind frame without it is answered `-32600` +
`data.reason = "direction_violation"`, while a pre-wire notification from
a peer that never declared the feature is dropped silently (the behaviour
old clients already had, kept so a working client does not turn into an
error loop). The heartbeat is a control frame and is exempt from the gate
in both dialects (§5).

## 2. Transports

| Transport | Address | Notes |
|---|---|---|
| WebSocket | `GET {path}` upgrade | primary; one logical session per connection |
| HTTP POST | same `{path}` | fallback for degraded environments (mirrors `@celestia-island/plana-rpc-client`); single request object in, single response object out; handler notifications are dropped |

HTTP status mapping on the POST fallback: `200` for every answered call
(including JSON-RPC application errors), `400` for a body that is not a
valid frame (including batch input), `401` when the connection auth hook
denies. The connection cap is a WebSocket admission rule — the upgrade is
refused with HTTP `429` and a `-32050` body — and the one-shot POST
transport holds no connection slot. The reply mirrors the inbound dialect
(a legacy request gets a legacy response) and a `strict` instance always
answers kind frames.

The transport carries **calls only**: a well-formed `event`, `op` or
`reply` frame is answered `200` with `-32600` + a `data.reason` of
`transport_unsupported`, and so is `rpc.negotiate` (capabilities are
connection state). The same boundary exists per method: `op.attach`,
`op.detach`, `event.subscribe` and `event.unsubscribe` need connection
state and answer `transport_unsupported` on POST. A client may refuse them
locally instead of spending the round trip.

## 3. Allowed HTTP surface (everything else is RPC)

Only these are exempt from the RPC-only rule:

1. **Probes** — `GET /api/health` (engine health body), healthz/readyz/ping,
   network descriptors. Load balancers and malkuth info-landings speak
   HTTP, not RPC.
2. **Credential-forwarding login** — OAuth `authorize`/`callback` browser
   redirects (HTTP 302 flows cannot ride a WS the browser hasn't opened
   yet). The callback hands the SPA a one-shot ticket; the SPA opens the
   socket and mints its session via an RPC (e.g. `rescue.open_session`).
   Credentials never appear in JS-readable bodies or URLs beyond the
   single-use ticket.
3. **Special protocols** — MQTT or other non-HTTP listeners occupy
   separate ports/paths by explicit deployment decision; they are not part
   of this profile.

## 4. Method naming

`lowercase.dotted` namespaces for service RPC (`rescue.open_session`,
`device.register`, `enrollment.mint`). The `Sync.*` / `Base.*` PascalCase
catalog belongs to the entelecheia workspace-sync dialect and is not used
for new service surfaces. The reserved notification names are
`Base.Heartbeat` / `Base.HeartbeatAck` (kept for client-compatibility with
`plana-rpc-client`'s default protocol).

The framework installs these built-in methods; a service may override any
of them in its own method map or deny it through the request guard — with one
exception: `rpc.negotiate` never reaches either, because the dispatcher answers
it before the method map and before the guard:

| Method | Purpose |
|---|---|
| `rpc.negotiate` | per-connection capability handshake (§1.1) |
| `op.status` | authoritative op state and outcome (§8.2) |
| `op.cancel` | best-effort cancellation request |
| `op.attach` / `op.detach` | bind / release the connection that receives an op's frames |
| `ops.result` | legacy collection alias: the outcome shape only |
| `ops.cancel` | legacy alias of `op.cancel`, same answer shape |
| `event.subscribe` / `event.unsubscribe` | join / leave a broadcast topic (§8.3) |

`ops.settled {op_id, status}` is not a method a client calls: it is the
advisory settlement notification pushed on the push lane (§8.1).

## 5. Heartbeat and liveness

- The client sends `Base.Heartbeat` (no id) at its cadence
  (plana-rpc-client default: 15s). The frame is rendered in the negotiated
  dialect: a `kind: "event"` frame with `method: "Base.Heartbeat"` on a
  kind connection, and a bare notification on a legacy one. It is never
  hand-built — a bare notification on a kind connection is a legacy frame
  (counted as such, and refused by `strict` with `missing_kind`), which is
  exactly what keeps a healthy client from looking like a dead one.
- The heartbeat is a **control frame, not application traffic**: it is
  accepted in either dialect without the `client-events` feature, because
  refusing a heartbeat is how a healthy connection reads as dead. Every
  other client event is gated (§1.1).
- The server answers `Base.HeartbeatAck` on the **control lane** — a
  priority queue that overtakes any backlog on the reply and push lanes, so
  a saturated reply lane cannot read as a dead connection. The ack follows
  the peer's dialect: a `kind` event for a peer that negotiated `kind`, the
  legacy notification otherwise.
- Any inbound frame resets the idle timer (WebSocket Ping/Pong included). No
  inbound frame within the idle window (default 45s ≈ 3× cadence) ⇒ server
  closes with code `4000`.

## 6. Close codes

| Code | Meaning |
|---|---|
| 1000 | normal closure |
| 1003 | binary frame on a text-only profile |
| 1008 | connection-level policy violation |
| 1011 | unexpected server failure |
| 4000 | idle/heartbeat timeout |

## 7. Error codes

Standard JSON-RPC (`-32700`/`-32600`/`-32601`/`-32602`/`-32603`) and the plana
fleet extension codes (`plana::jsonrpc::error_codes`, notably `-32005`
AUTH_ERROR). This profile adds:

| Code | Meaning |
|---|---|
| `-32050` | connection cap reached (body of the refused WebSocket upgrade, HTTP 429) |
| `-32051` | a dispatch that declared a deferred op and then outlived the stall limit; `data` carries `stalled`, `op_id`, `expires_in`, `expires_at` and `limit_ms` (see §8) |
| `-32052` | deferred op id is unknown: never issued, evicted by the server's retention cap, or owned by another principal (`data.reason = "unknown_op_id"`; it can therefore arrive **before** the id's window elapses) |
| `-32053` | deferred op id was issued and its validity window has elapsed (`data.reason = "op_id_expired"`) |
| `-32054` | capacity: one of the four shapes in the table below |
| `-32055` | a worker honoured `op.cancel` and abandoned the operation (deferred outcome error) |
| `-32056` | op phase violation: an `op` frame does not match the channel state (`data.reason = "phase_violation"` plus a `data.detail` from the table below) |

`-32054` is one code with four shapes, each distinguishable by `data`:

| Shape | `data` |
|---|---|
| deferred registry at its pending cap | `{"pending", "max_pending"}` (no `reason`) |
| op registry at its retention bound, every entry live | `{"reason": "op_registry_full", "max_entries"}` |
| op input budget or input queue exhausted | `{"reason": "op_input_capacity", "detail"}` with `detail` = `op_input_bytes` / `op_input_queue` |
| event-hub subscription budget exhausted | `{"reason": "hub_capacity", "max_topics"}` |

The `-32056` `data.detail` vocabulary is `method_mismatch`, `server_phase`,
`seq_replayed`, `ref_missing`, `no_outstanding_ask`, `not_attached` and
`op_terminal`. Ownership is judged before any content rule, so a frame from
a connection that is not attached to the op reports `not_attached` whatever
method or phase it names.

Two more `data.reason` values can appear on a `-32600`: `op_frame_refused`
(§8.2) and `feature_required` (§8.3). `-32602` carries `topic_empty` or
`topic_too_long` (with `max_topic_len`) for a bad event topic; a topic
payload of the wrong shape answers `-32602` without a `reason`.

Application errors SHOULD carry a stable machine-readable string in
`error.data.code` (e.g. `"quota_exhausted"`) alongside the human message.

## 8. Limits, stalls, cancellation

- Max concurrent connections: 100 by default (scepter parity); excess
  upgrades refused with HTTP 429 + `-32050` before the handshake.
- Frame/message budgets: 1 MiB / 4 MiB by default.
- A handler running longer than the stall limit (default 8s, below the
  client's 10s ack window) is **cancelled** and answered with a structured
  stall error: a request that declared a deferred op answers `-32051` with
  `data.stalled=true` **and** the op handle it can still collect
  (`data.op_id` / `data.expires_in` / `data.expires_at`); a request that
  stalled without deferring keeps `-32603` + `data.stalled=true` and
  `data.limit_ms`. The late result never reaches the wire.
  ⇒ **Handlers must be cancellation-safe.**
- **The stall limit is a liveness guard measured in seconds, never an
  upstream budget.** It kills a wedged or runaway dispatch; it does not
  bound how long an upstream may take, and raising it is not the fix for a
  slow upstream. Any handler whose upstream can outlive it — payment and
  settlement requests, provider callbacks, LLM calls, anything metered or
  state-changing — MUST answer immediately with a deferred op reference
  (§8.1). A stall during a state-changing dispatch is the worst case of
  all: the upstream can complete **after** the dispatch was cancelled, so
  money or quota is spent with nothing returned to the caller.
- Batch input (JSON arrays) is rejected with `-32600` +
  `data.reason="batch_not_supported"` (v1).
- Outbound traffic rides three lanes: **control** (heartbeat acks, close —
  unbounded and drained first), **reply** (call responses — bounded at 64
  by default, and a response that waits past its send budget, 2s, declares
  the connection wedged and tears it down so a client that stops reading
  cannot pin a connection slot), and **push** (events, op frames,
  server-initiated calls — bounded at 256 by default, and a full lane drops
  the frame and counts it, so a slow client can never block the reply path
  or a worker settling an op).

### 8.1 Deferred operations

The profile's answer to upstream latency it does not own: a handler answers
**now** and the caller collects later.

- **Immediate answer.** A deferred-capable handler answers a kind `reply`
  carrying `op_id` (a UUID v4), `expires_in` and `expires_at`, and no
  `result`; the legacy shape answers the same three fields inside `result`.
  `op_id` is a random UUID — unguessable and never a counter — because the id
  is a bearer value for whoever is allowed to collect it.
- **Ownership.** An acceptance records the authenticated subject (the
  *principal*) and the connection that began it; `op.status`, `op.cancel`,
  `op.attach` and `op.detach` resolve it through that record, so an id the
  server did not issue, or one owned by another principal, is `-32052` —
  indistinguishable from an id that never existed. A reconnect by the same
  principal may attach; a different subject may not take the channel over.
  A deployment that configures no principal hook puts every connection on
  the anonymous principal, which means any client of that server that knows
  the id can collect it: per-subject isolation is a decision a service makes
  by configuring the hook (§9), not a property of the id.
- **Validity window.** `expires_in` is the **remaining** validity measured
  from creation, and the intended band for client-facing ids is **10–30
  minutes** (default 30). The window is anchored at creation, not at
  settlement, so a client that reconnects inside the window still collects.
  A deployment may configure 1ms–24h; the registry advertises whatever it
  was configured with, so the band is a contract each deployment publishes.
- **Collection.** `op.status {op_id}` → the outcome shape — `op_id`,
  `status`, `method`, `expires_in`, `cancel_requested`, and `result` /
  `error` — plus the channel bookkeeping `attached`, `pending_asks`,
  `next_seq` and `input_bytes`. `status` is one of `pending` / `completed` /
  `failed`, with exactly one of `result` / `error` once terminal.
  `ops.result {op_id}` is the legacy alias and answers the outcome shape
  only. Collection is **non-destructive**: a settled outcome stays
  collectable until the window elapses, so a lost response frame cannot
  cost the caller the outcome. An id that was never issued answers
  `-32052`, as does one evicted early by the server's retention cap; an id
  whose window elapsed answers `-32053` (and is then gone).
- **Cancellation.** `op.cancel {op_id}` → `op_id`, `status` and
  `cancel_requested`. Best-effort by design: it records a flag the worker
  may observe (it needs no scheduler), and a worker that honours it settles
  the operation with `-32055`. Cancelling an already settled operation is a
  valid answer with `cancel_requested: false`.
- **Settlement notification.** `ops.settled {op_id, status}` is pushed on
  the push lane when the originating (or re-attached) connection is still
  open. It is **advisory — never the authoritative path**: it carries no
  payload, is enqueued without waiting, and is dropped silently when the
  connection is gone or its push lane is saturated (a slow client must
  never be able to stall the worker that settled the operation). Clients
  therefore always fall back to `op.status`. It is also unordered with
  respect to the response that carries the `op_id` (an immediately-settling
  worker can overtake it), so a client must ignore announcements for ids it
  does not know.
- **Worker failure is still an answer.** A worker that returns an error
  settles the operation as `failed`; a worker that **panics** is caught and
  settled as `-32603` with a fixed message stating that the worker panicked
  (the panic payload is never echoed). A deferred operation never lingers in
  `pending` because its worker died.
- **Boundness.** A server caps pending operations (`-32054` when the cap is
  reached), bounds the op registry at the same retained-entry number and
  prunes expired entries, so neither table nor a disconnected client can
  grow without limit. Three caveats belong to the contract: the bound is on
  **entries**, not bytes (a settled outcome keeps its payload until
  collected or expired); the caps are **server-global** (a caller that wants
  per-caller fairness uses the request guard); and a full op registry
  **refuses rather than evicts** — a live op is never dropped to make room.
  When the retention cap is reached the oldest settled entries are evicted,
  which is the one case where an uncollected outcome can vanish before its
  window elapses (the id then answers `-32052`).

### 8.2 The op channel

An accepted op is a bidirectional channel, not a pair of calls. Its
authority is the server's op registry (`PendingOps` in
`packages/rpc-server/src/wire.rs`), which owns the acceptance record — op
id, method, principal, attached connection, window — and the channel state:
the next server `seq`, the outstanding `ask` seqs, the bytes accepted so
far, and whether the channel already ended. An entry outlives settlement, so
`op.status` stays authoritative even when the terminal frame was dropped on
a saturated push lane.

- **Server frames.** `progress` / `ask` / `done` / `error` carry a strictly
  increasing `seq` (starting at 1) and the accepted `method`. `ask` records
  its seq as outstanding; the terminal frame goes out exactly once, with the
  real seq, and no later frame is pushed.
- **Client frames.** `input` and `answer` only, each with its own strictly
  increasing `seq`; `answer` must name an outstanding `ask` in `ref`; the
  frame's `method` must equal the accepted method; and the per-op input
  budget (1 MiB of `params` by default) plus a bounded input queue (64
  frames) bound what a caller can hand its worker.
- **Refusal policy — owner versus stranger.** A violation by the *attached
  owner* (phase direction, replayed `seq`, an unknown `ask`, a method
  mismatch, or exhausted input capacity) ends the channel: the op is
  settled as failed and the registry emits the one terminal `error` frame
  with its real seq (`-32056`, or `-32054` with a reason of
  `op_input_capacity`). A frame from a connection that does not own the
  channel (unknown id, expired id, another principal, not attached) is a
  stranger's frame: it is answered with a plain `-32600` reply on the
  sender's own lane and the real channel is left untouched. An op frame has
  no id to correlate, so that reply carries `id: null` — legal only on an
  invalid-request answer — with a `data` object of `reason`
  (`op_frame_refused`), `code`, `detail` and `registry_reason`: the
  registry's own code (`-32052` / `-32053` / `-32056`), its `detail`, and its
  `reason` string. A frame for an op whose terminal frame
  already went out is dropped without an answer, because a second terminal
  frame would itself be a wire violation.
- **Attach and detach.** `op.attach {op_id}` binds the calling connection to
  an op it owns, which is how a reconnected client resumes receiving its
  frames and the advisory settlement announcement; `op.detach {op_id}`
  releases it, and the worker keeps running with the outcome still
  collectable. Both answer the `op.status` shape, both prove ownership
  through the registry before they touch anything, and both are WebSocket
  only (`transport_unsupported` on POST, where an attachment could only
  unbind another connection's channel).
- **Push is at most once.** `op.status` is the authoritative read; a client
  that needs the outcome must be able to fall back to it, and a local buffer
  that lagged is reported rather than papered over.
- **Hosting the registry without the framework.** A service that keeps its
  own WebSocket loop can still embed the op registry: `OutboundHandle::bounded`
  hands it a push lane over a bounded channel the host drains, with the
  server's own lane semantics — `try_send`, drop and count on a full lane
  (`push_dropped`), never a wait — because it is the same code path. The host
  then proves ownership the way the built-ins do (registry lookup before
  `attach`, `DeferredOps::rebind` before the channel moves) and routes `op.*`
  from its own method map.

Both the legacy collection pair and the op surface are served by the
framework itself (`plana-rpc-server`'s built-in method map §4) and are
available on the WS and HTTP POST transports alike; a service may override
a name in its own method map or deny it through the request guard. The wire
shapes are the `plana::jsonrpc::deferred` and `plana::jsonrpc::wire` types;
`plana-rpc-client` exposes them as an `OpSession` (see §11).

### 8.3 Broadcast events

A server may mount a broadcast hub (off by default). A subscription is
**advisory delivery interest**: publishing hands each frame to the
subscriber's push lane with a non-blocking send, and a lane that is full or
gone drops the frame and counts it. Nothing a subscriber must not miss may
depend on the hub — the authoritative path for a long task stays
`op.status`, and a consumer that needs completeness resynchronizes from an
authoritative read instead of waiting for a replay that will not come.

- `event.subscribe {topic}` joins a topic; `event.unsubscribe {topic}`
  leaves it. Both are idempotent: a repeat subscribe refreshes the lane and
  answers the same count, and an unsubscribe for a topic never joined
  answers `removed: false` instead of failing.
- A subscription belongs to `(connection, principal)`, never to the
  connection alone: two subjects sharing a connection never share a
  subscription, and a reconnecting client starts with none — nothing is
  inherited. A closed connection releases every subscription it held.
- The gate has three steps in a fixed order, and each is distinguishable: a
  server that mounts no hub answers `-32600` with a `data.reason` of
  `feature_required` and `detail: "server_disabled"`; the HTTP POST
  transport answers `-32600` + `transport_unsupported`; and a peer that did
  not declare `event-fanout` in `rpc.negotiate` answers `feature_required`
  with `detail: "client_not_declared"`. Both `feature_required` answers
  carry `data.feature = "event-fanout"`; `transport_unsupported` does not.
- The per-connection topic budget (64 by default) refuses an excess
  subscription with `-32054` + `data.reason = "hub_capacity"`.
- A fanned-out frame is an `event` whose `method` **is** the topic and whose
  `params` is the publisher's payload; on a legacy connection the same
  thing arrives as a plain notification. Topics are matched byte for byte
  (no case folding, no normalization), bounded at 128 bytes, and only a
  name that is empty after trimming or too long is refused.

## 9. Authentication model

Three composable layers, all optional per deployment:

1. **Connection auth** (upgrade-time, HTTP 401 on denial): the hook sees
   the raw headers/URI — bearer tokens, one-shot tickets, mTLS identities.
   Produces an opaque per-connection context.
2. **Request guard** (pre-dispatch, JSON-RPC error on denial): method-level
   authorization against the connection context. Fleet convention:
   `-32005` for auth denials. It is also where per-caller fairness belongs,
   because it sees the method being dispatched.
3. **Connection-bound sessions** (recommended for strictly-interactive
   services): session handles live in server memory keyed by connection,
   never serialized to the client — no bearer tokens to leak, no tokens in
   URLs. Reconnect ⇒ re-authenticate. Long-lived credentials belong in
   layer 1, not in session handles.

A fourth, narrower hook sits beside them: the **principal** extractor turns
the connection context into the subject an operation belongs to (a user id,
a tenant, a token fingerprint — whatever the service's auth model calls
it). Op ownership compares principals, never connection ids, so a client
that reconnects keeps access to its own operations. With no hook
configured every connection carries the anonymous principal (§8.1).

## 10. Conformance

An implementation claiming this profile passes the suite in
`packages/rpc-server/tests/conformance.rs` (**15 cases**): request/response
round trip with id echo, UUID v7 ids accepted verbatim, `-32601` for an
unknown method, a handler error mapped with its `data`, parse error with
`id: null` that keeps the connection, batch rejection, heartbeat ack on the
control lane (including control-lane overtake of a busy lane), stall
cancellation, idle close `4000`, upgrade refusal `401`, guard denial
`-32005` without dispatch, HTTP POST fallback on the same method map,
handler-pushed notifications, and a client that stops reading being
disconnected rather than wedging the server.

The wire surface (§1.1, §5, §8.2) is covered by
`packages/rpc-server/tests/wire.rs` (**17 cases**): negotiated `kind` frames
versus the legacy shape per mode, strict legacy refusal and kind answers,
the `-32700`/`-32600` layering, feature-gated client events with the legacy
silent path kept, both heartbeat dialects, op acceptance recording, the
`op` gate, unmatched client replies, HTTP call-only, the `-32051`
stalled-after-deferring answer, a push lane dropping without delaying the
reply lane, an errored handler abandoning its deferred op on both planes,
an expired acceptance retiring itself, and reverse-call replies (acceptance
and plain).

The op channel (§8.1, §8.2) is covered by
`packages/rpc-server/tests/op_channel.rs` (**26 cases**): the full input →
ask → answer → done lifecycle over WS, an answer with no outstanding ask,
a replayed client `seq`, a server phase sent by a client, strangers that
never touch a live op, attach moving the channel to a reconnected
same-principal connection, another principal that cannot frame, collect or
cancel, HTTP that cannot detach, an op begun outside a dispatch that is not
collectable, terminal frames releasing a blocked worker, the registry bound
following the normalized retention (including eviction order, reservations
and refused dispatches), cancel settling with the alias shape preserved,
detach keeping the status authoritative, the input budget, the two answer
shapes, HTTP status collection, and frames for a terminal op being dropped.

The event hub (§8.3) is covered by `packages/rpc-server/tests/hub.rs`
(**8 cases**): idempotent subscribe/unsubscribe, fan-out to the
subscribers of a topic only, principal scoping with drop counting, the
topic budget, a missed subscriber that never delays the publisher, a closed
connection leaving nothing behind, the three-way feature gate, and a
client-event hook reaching the hub.

The deferred-operation contract (§8.1) is covered by
`packages/rpc-server/tests/deferred.rs` (**12 cases**: immediate answer under
a stall limit far below the upstream's duration, repeated collection after
settlement, collection from a second connection and over the HTTP transport,
structured `-32052`/`-32053` and `-32602`, the advisory `ops.settled`
notification, expiry pruning, `-32054` capacity refusal, the `ops.cancel`
flag, a service overriding the built-in collection method, a panicking
worker, and the stall guard itself as a negative control).

On the client side, `packages/rpc-client/tests/wire.rs` (**23 cases**)
covers the negotiated dialect end to end (kind client, legacy client
against a kind server, the handshake disabled, a downgrade to a peer
without it, a strict server, heartbeat rendering per dialect, the POST
transport reaching a strict server), op sessions (input/ask/answer/done,
routing by id, status as the authoritative fallback, re-attach after a
reconnect, shared client sequence, a rebuilt session resuming it, frames
between sessions not lost), and subscriptions (fan-out to the subscription
and the generic notification lane, resubscribe replaying a connection's
forgotten topics, the declaration/hub gate, refusal reasons surfacing, exact
topic matching, and the local refusal of WebSocket-only methods over POST).
`packages/rpc-client/tests/deferred.rs` adds **12 cases** for
`RpcClient::await_op` (notification-first, polling without notifications,
collection across a reconnect, the deadline, unknown/expired ids as
terminal, a failed outcome returned as a value, a degenerate poll cadence
that must not become a busy loop, both absurd extremes, a zero deadline that
issues no read, a dead client that fails fast, and an unreadable
`ops.result` reported as a protocol error). `packages/rpc-client/tests/client.rs`
(**12 cases**) and `packages/rpc-client/tests/transports.rs` (**9 cases**)
cover correlation, timeouts, the heartbeat watchdog, reconnect budgets,
Unix-socket and `wss` dialing; the relay module adds **28 inline cases**.
The TypeScript twin's five suites (`packages/rpc_client/src/*.test.ts`)
carry **74 cases** over the same surface.

## 11. Reference implementations

- **TypeScript client** — `@celestia-island/plana-rpc-client` (npm): layered
  transport with WS + HTTP fallback, pluggable heartbeat (default
  `Base.Heartbeat` notify mode), token refresh on 401, exponential backoff
  reconnect. On every (re)connect it runs `rpc.negotiate` declaring
  `kind` + `op` + `client-events` by default, folds the answer into the
  dialect (client declared `kind` ∧ server announced `kind` ∧ mode ≠
  `legacy`), and treats the server's **echo** as the authority on what the
  connection recorded — a server that omits the echo costs a dialect
  downgrade, never an unreadable frame. Op sessions read the channel with
  `op.status` while it is usable and fall back to `ops.result` when it is not;
  subscriptions replay through `resubscribe`; the
  POST path sends the wire-v1 call shape and refuses WebSocket-only methods
  locally.
- **Rust client** — `plana-rpc-client` (this workspace): persistent WS
  connection with id correlation (UUIDv7), per-call timeouts, heartbeat
  watchdog, exponential-backoff reconnect with a fail-fast `Failed` state,
  notification subscriptions, and a one-shot HTTP POST fallback
  (`http::post_rpc`). It speaks the same handshake and dialect rule, exposes
  `Dialect` / `Negotiated`, an `OpSession` per accepted task (`next`,
  `send_input`, `answer`, `status`, `cancel`, `attach`, `detach`,
  `await_done`), event subscriptions with `resubscribe`, and
  `last_refusal` as the diagnostic breadcrumb for a refused op frame. A
  dialect that cannot carry op frames refuses them with a typed
  `Unsupported` error instead of dropping them.
- **Rust server** — `plana-rpc-server` (this workspace): the framework and
  conformance suite backing §10, including the op registry, the event hub
  and the three-lane writer.

## 12. Private deployment (supported capability)

The profile is deliberately endpoint-agnostic: **no implementation may
hardwire an official host**. Every reference service derives its
endpoints from configuration, so a fully private fleet (intranet-only
factory, air-gapped lab, on-prem servers) composes its own stack:

- an identity source of its choosing behind the connection-auth hook
  (bearer token, one-shot ticket, mTLS — §9);
- `plana-rpc-server` (or any conformant third-party server) at any
  internal address, fronted by plain TCP or an internal reverse proxy;
- `plana-rpc-client` / `@celestia-island/plana-rpc-client` pointed at it
  by URL — ws://, wss://, http(s)://, raw pod addresses all conform.

Living reference: the celestia demo enrollment gateway — an
`evernight-gateway` instance on an intranet pod, whose chest-token
verifier secret is aligned with the demo chest, fronted by an nginx path
lane; the flasher reaches it via `?token=` carriage with no code
differences from the hosted configuration. See
`evernight/packages/gateway` and
`evernight-appliance/packages/flasher/README.md` for the full
self-hosting configuration surface.
