//! Newline-delimited JSON-RPC transport over a **local socket**.
//!
//! One implementation, two backends, chosen by which constructor the caller
//! uses:
//!
//! - [`JsonRpcTransport::connect`] / [`JsonRpcServer::bind`] — the platform's
//!   local socket. On Unix that is `tokio`'s Unix-domain socket directly; on
//!   Windows it forwards to the explicit pair below.
//! - [`JsonRpcTransport::connect_local`] / [`JsonRpcServer::bind_local`] —
//!   `interprocess` directly: a Unix-domain socket on Unix and a **named pipe
//!   on Windows**. Use this pair when the caller wants to say so explicitly.
//!
//! The framing, correlation, timeout and notification logic is shared; the
//! backends differ only in the byte stream they hand over, through
//! [`LocalStream`]. Before this existed the module had no Windows leg at all:
//! `unix_transport` re-exported a stub whose every constructor returned an
//! error, because the only Windows consumer (the scriptum TUI) used a
//! WebSocket instead. A second consumer with no WebSocket to fall back on
//! needs the pipe, so the stub is gone.
//!
//! Waiting for a response with [`JsonRpcTransport::send`] skips `id`-less
//! notification frames; [`JsonRpcTransport::send_with_notifications`] hands
//! each of them to a caller callback while it waits. Split callers use
//! [`JsonRpcReceiver::receive`] to drain notifications themselves.

pub mod local_impl;
pub use local_impl::{
    IncomingMessage, JsonRpcReceiver, JsonRpcSender, JsonRpcServer, JsonRpcTransport,
    ListenerBackend, LocalStream, ReadHalf, SharedLocal, SharedRead, SharedWrite, TimeoutPolicy,
    WriteHalf,
};

#[cfg(test)]
mod tests;
