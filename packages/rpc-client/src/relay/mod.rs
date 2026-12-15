//! Relay extension to the service profile — the framework-agnostic core.
//!
//! See `docs/en/rpc/relay-profile.md`. This module standardizes the
//! single-hop contract so chains of any length compose: namespace
//! routing with a whitelist, the reserved `relay.*` system-control
//! namespace, the hop guard, layered proxy resolution, and the edge
//! channel contract (transport-agnostic — Tauri, egui, stdio adapters
//! all implement the same trait). Every edge message is a whole wire
//! frame plus the relay member, on both the request/response and the
//! one-way lane, so an op frame keeps its handle across a hop.

pub mod edge;
pub mod hops;
pub mod host;
pub mod names;
pub mod net;
pub mod proxy;
pub mod router;

pub use edge::{
    EdgeFarEnd, EdgeFrame, EdgeListener, EdgeTransport, MemoryEmitter, MemoryTransport,
    ONE_WAY_LANE, REQUEST_LANE,
};
pub use hops::HopGuard;
pub use host::{BridgeError, BridgeOutcome, LocalHandler, RelayHost, RpcSink};
pub use names::{namespace_of, relay_methods, Namespace, RELAY};
pub use net::{download_client, mirror_ladder};
pub use proxy::{ProxyConfig, ProxyDecision};
pub use router::{ForwardingTable, Route};
