//! JSON-RPC server module — SSE transport and network detection.
//!
//! This module is the server-side counterpart to a JSON-RPC client layer:
//! SSE event streaming and RPC handler dispatch.
//!
//! ## Architecture
//! - [`sse`] — Server-Sent Events handler with keep-alive heartbeat
//! - [`network`] — request transport/geolocation detection
//!   ([`detect_network`]) for populating connection metadata
//! - [`geo`] — the offline `GET /geo/self` endpoint a frontend asks its own
//!   origin for, instead of calling a third-party locator

pub mod geo;
pub mod network;
pub mod sse;

// The type lives in protocol_core (feature-independent ts-rs anchor);
// re-exported here so the geo module's consumers keep one import path.
pub use crate::protocol_core::http::GeoSelfResponse;
pub use network::detect_network;
