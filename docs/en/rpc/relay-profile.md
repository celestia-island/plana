# The PLANA relay extension — chains over the service profile

Status: **active** (core in `plana-rpc-client::relay` + JS twin in
`@celestia-island/plana-rpc-client`; Tauri battery in `plana-tauri`.
中文版：[relay-profile.md](../../zh-Hans/rpc/relay-profile.md))

This document extends — never replaces —
[the service profile](service-profile.md). The service profile defines
one hop: a client talking to a server. The relay extension defines what
happens when parties must communicate **through** one another: a webview
through its host process, a host through a gateway, a gateway through
the next relay. Chains of any length compose; the profile below is the
single-hop contract every link implements.

## 1. Topology

A chain A₀ → A₁ → … → Aₙ (n ≥ 2). Roles are positional:

- **Edge** (A₀): the UI/client — webview, egui surface, CLI. Speaks pure
  JSON-RPC and addresses the far end *as if direct* (reverse-proxy
  illusion).
- **Relay** (any interior Aᵢ): a host process — Tauri backend, egui
  host, daemon, gateway. Each relay independently routes every frame:
  local / forward / deny.
- **Upstream** (Aₙ): a service-profile server — **or another relay**.
  That substitution is what makes 4-, 5- and N-party chains work: the
  extension standardizes only the hop; chains compose.

## 2. The two channels

**Edge channel** (any adjacent pair): one transport trait with three
operations — `call` for the request/response pair (`call` → `reply`),
`send` for the one-way frames (`event`, and every `op` frame), and
`listen` for the inbound lane. Every message is a whole wire frame
(`plana::jsonrpc::Frame`) plus the relay extension member: the two
channels differ in whether an answer is owed, never in what a frame
carries, so an `op` frame keeps its `op_id` / `phase` / `seq` / `ref`
across a hop. The channel is deliberately transport-agnostic: Tauri
invoke/events, egui channels, stdio and in-process connections are
interchangeable adapters over the one contract (`EdgeTransport` in the
Rust core — `call`, `send`, `listen`; same-named interface in the JS
twin).

Three rules make the lanes safe to implement separately. `call` carries a
`call` or a `reply` and refuses anything else; `send` carries an `event`
or an `op` and likewise refuses the other pair — a frame on the wrong lane
is an error (`WrongLane`), never a silent routing decision. `call`
resolves with the whole reply frame, correlated to the request's `id`: an
answer whose `kind` is not `reply`, or whose `id` differs, is refused
(`Uncorrelated`). And `listen` hands out whole frames, so a subscriber
tells an `event` from an `op` — and reads the op's `op_id` / `phase` /
`seq` — without a second lookup.

An edge message is flat JSON: the frame's own members with `relay` beside
them, which is where the extension belongs
(`{"jsonrpc":"2.0","kind":"op","op_id":…,"phase":"progress",…,"relay":{"hops":1}}`).
Parsing runs the wire rules (`Frame::parse_value` in `WireMode::Strict`),
so a frame that breaks them is refused at the channel boundary rather than
by whichever far end happens to look; an explicit `relay: null` reads as
absent.

**Upstream channel** (relay → server): the service profile verbatim —
WebSocket + HTTP POST fallback, capability negotiation, heartbeat, close
codes, the three outbound lanes. The relay extension adds no server-side
grammar.

## 3. Routing — per hop, three outcomes

Every inbound frame routes by its method's leading dotted namespace:

1. **Local** — the `relay` namespace (reserved) or an app-mounted local
   namespace (e.g. `flasher.*` privileged disk I/O, which never rides a
   forwarding path).
2. **Forward** — longest-prefix **whitelist** match maps the namespace
   onto a named endpoint opened via `relay.conn.open`. Ties resolve to
   the latest edit.
3. **Deny** — unlisted namespaces answer `-32601`. Relays never guess an
   endpoint.

A method with no dot has no namespace and therefore routes nowhere (deny).
Together these are the reverse proxy (the edge sees the server's method
surface unchanged) and the forward proxy (the relay applies its own
whitelist and proxy policy to outbound traffic) the extension is named
for.

## 4. The reserved `relay.*` namespace

Structurally unforwardable: a routing table rejects any entry whose
first segment is `relay`, so no configuration edit can pull
system-control methods onto a server connection. Pre-standardized
surface (mount what applies; latest mount wins):

| Method | Purpose |
|---|---|
| `relay.net.set_proxy` | Outbound proxy — `scheme` (`http`/`https`/`socks5`), `host`, optional `username`/`password`; empty host = explicitly direct. |
| `relay.net.configure_entrypoint` | Standard login-handshake entrypoint `{url}` — the public front door; inner-layer forwarding is the server's job. |
| `relay.conn.open` | Open/reuse the WebSocket or HTTP long-poll connection to an endpoint; returns the handle forwarding maps onto. |
| `relay.fwd.map` | Add one whitelist entry `{namespacePrefix, endpoint}`. |
| `relay.fwd.list` | List endpoints and the whitelist. |
| `relay.window.minimize` / `relay.window.maximize_toggle` / `relay.window.close` | Host window controls (any host framework implements). |
| `relay.window.state` | Window label + maximized flag for chrome syncing. |

This is why an app's first-run surface is exactly *entrypoint + proxy*:
every other connection fact derives from these primitives.

## 5. Multi-hop envelope

- End-to-end correlation: the JSON-RPC `id` passes verbatim through all
  hops, and the relay member never rewrites it.
- Loop guard: the extension member `relay: {hops, via?}` counts hops;
  each forwarding relay increments it and refuses (with an error) any
  frame whose count has already reached the limit (default 4), rather than
  forwarding it. The guard is evaluated before the forward, and a frame an
  edge originates counts as zero hops (the member is absent on it).
- `via` is a diagnostic trace, never load-bearing: each forwarding hop
  appends its endpoint name and may be dropped without changing behaviour.
- A relay is structurally unable to alter a frame in transit: forwarding
  clones the frame member for member and steps only the relay context, so
  `kind`, `id`, `op_id`, `phase`, `seq`, `ref`, `params`, `result`,
  `error` and `expires_*` arrive unchanged.
- No hop knows its absolute position — each applies the same contract.

## 6. Proxy policy

Per hop, one decision: relay settings override → the deployment
configuration file's `plana.proxy` / `plana.proxy_scheme` /
`plana.proxy_username` / `plana.proxy_password` (the retired
`PLANA_PROXY*` environment names no longer serve them) → **direct**.
Ambient `HTTP(S)_PROXY` is never honored: traffic policy is explicit
configuration. Every dialer on the hop MUST consume the same decision —
the host's `RpcSink` opens its endpoints through the resolved decision, so
WebSocket and HTTP lanes cannot diverge.

The same decision also feeds fetch lanes: `relay::net::download_client`
builds a reqwest client from it (rustls TLS, https-only redirects,
bounded connect/read waits, the proxy applied verbatim, `Direct` =
explicit `no_proxy`), and `relay::net::mirror_ladder` turns a
manifest's `(prefix, regions)` mirror list into the ordered
user → source → mirrors candidate ladder (the WoWSP ordering: prefixes
prepend verbatim, empty-region mirrors are dead configuration and drop
out).

## 7. Packaging

- Protocol core (framework-agnostic): `plana-rpc-client::relay` on
  crates.io and the matching module of
  `@celestia-island/plana-rpc-client` on npm — both ride the packages'
  existing release pipelines.
- Tauri adapter + standard battery (the `bridge_call` command, the
  `bridge_event` notification lane, ready-mounted handlers incl. window
  controls): `plana-tauri` (crates.io; `bridge` feature default, droppable
  for battery-only hosts). The transport contract is the three operations
  of §2, and a host spells them for its framework: the JS twin's Tauri
  adapter drives `call` through a `bridge_call` invoke and `send` through a
  `bridge_send` invoke, while the Tauri crate itself ships the `bridge_call`
  command and the `bridge_event` notification lane — a host that runs the JS
  adapter mounts the invoke pair.
- Framework adapters beyond Tauri (egui, stdio) live with their hosts;
  they implement `EdgeTransport` and, where applicable, the same
  battery hooks.

## 8. Conformance notes

- A relay MUST answer every request exactly once (id correlation), and
  MUST refuse an answer that does not correlate to its request.
- A relay MUST deny rather than guess (`-32601` for unroutable frames).
- A relay MUST NOT forward `relay.*` methods under any configuration.
- A relay MUST enforce the hop limit before forwarding.
- A relay MUST keep a frame intact across a hop: only the `relay` member
  may change, and only by counting the hop.
- A relay MUST keep the lanes apart: an `event` / `op` frame offered to
  `call` (or a `call` / `reply` to `send`) is an error, not a reroute.
- Edge envelopes MAY carry the `relay` extension member; servers on the
  service profile ignore unknown members (their frame parser reads the
  members it knows and refuses only the ones a kind forbids), so upstream
  strictness is unaffected.
