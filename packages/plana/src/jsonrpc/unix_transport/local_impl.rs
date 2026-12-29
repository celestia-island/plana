use anyhow::{bail, Context, Result};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    time::Instant,
};

use tracing::{debug, info};

use crate::jsonrpc::types::*;
use crate::jsonrpc::unix_socket::platform;

#[derive(Debug, Clone, Copy)]
pub enum TimeoutPolicy {
    Default,
    Persistent,
    Indefinite,
    Deadline(Instant),
}

/// The read half of a local byte stream.
///
/// A blanket trait: any `AsyncRead + Unpin + Send + Sync + 'static` is a
/// `ReadHalf`, which covers the two backends plana uses (a Unix-domain socket's
/// owned half and an `interprocess` local socket) and nothing else has to opt
/// in. The transport's protocol logic never sees which one it has.
///
/// `Sync` is part of the bound so that `JsonRpcTransport` / `JsonRpcReceiver`
/// keep the `Sync` the pre-`LocalStream` versions had; the bound cannot be
/// added to the trait object afterwards without breaking every caller that
/// holds one behind an `Arc`.
pub trait ReadHalf: AsyncRead + Unpin + Send + Sync + 'static {}
impl<T: AsyncRead + Unpin + Send + Sync + 'static> ReadHalf for T {}

/// The write half of a local byte stream; see [`ReadHalf`].
pub trait WriteHalf: AsyncWrite + Unpin + Send + Sync + 'static {}
impl<T: AsyncWrite + Unpin + Send + Sync + 'static> WriteHalf for T {}

/// One connected byte stream, already split into its halves.
pub trait LocalStream: Sized {
    type Read: ReadHalf;
    type Write: WriteHalf;
    /// Split the stream, consuming it.
    fn into_halves(self) -> (Self::Read, Self::Write);
}

#[cfg(unix)]
impl LocalStream for tokio::net::UnixStream {
    type Read = tokio::net::unix::OwnedReadHalf;
    type Write = tokio::net::unix::OwnedWriteHalf;
    fn into_halves(self) -> (Self::Read, Self::Write) {
        self.into_split()
    }
}

/// A local socket shared between its two halves.
/// `interprocess` deprecates its own `split()` in favour of exactly this: the stream lives in an `Arc` and
/// each half borrows it, which is also what keeps named pipes from reporting a
/// shutdown when one half drops.
pub struct SharedLocal(interprocess::local_socket::tokio::Stream);

/// Read half of a shared [`interprocess`] local socket; see [`LocalStream`].
pub struct SharedRead(std::sync::Arc<SharedLocal>);

/// Write half of a shared [`interprocess`] local socket; see [`LocalStream`].
pub struct SharedWrite(std::sync::Arc<SharedLocal>);

impl AsyncRead for SharedRead {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut &self.0 .0), cx, buf)
    }
}

impl AsyncWrite for SharedWrite {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(std::pin::Pin::new(&mut &self.0 .0), cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_flush(std::pin::Pin::new(&mut &self.0 .0), cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_shutdown(std::pin::Pin::new(&mut &self.0 .0), cx)
    }
}

impl LocalStream for interprocess::local_socket::tokio::Stream {
    type Read = SharedRead;
    type Write = SharedWrite;
    fn into_halves(self) -> (Self::Read, Self::Write) {
        let shared = std::sync::Arc::new(SharedLocal(self));
        (
            SharedRead(std::sync::Arc::clone(&shared)),
            SharedWrite(shared),
        )
    }
}

pub struct JsonRpcTransport {
    lines: Lines<BufReader<Box<dyn ReadHalf>>>,
    write: Box<dyn WriteHalf>,
}

pub struct JsonRpcSender {
    write: Box<dyn WriteHalf>,
}

pub struct JsonRpcReceiver {
    lines: Lines<BufReader<Box<dyn ReadHalf>>>,
}

impl JsonRpcTransport {
    /// Build a transport from any local stream, Unix-domain or named pipe.
    pub fn new<S: LocalStream>(stream: S) -> Self {
        let (read, write) = stream.into_halves();
        let reader = BufReader::new(Box::new(read) as Box<dyn ReadHalf>);
        Self {
            lines: reader.lines(),
            write: Box::new(write),
        }
    }

    /// Connect to the platform's local socket for this path.
    ///
    /// The name is kept on every target because callers use it without a `cfg`
    /// gate: on Unix it is `tokio`'s Unix-domain socket, on Windows a named pipe
    /// derived from the path. [`JsonRpcTransport::connect_local`] is the explicit
    /// form of the same call.
    pub async fn connect(socket_path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            let stream = platform::connect_tokio(socket_path).await?;
            Ok(Self::new(stream))
        }

        #[cfg(not(unix))]
        {
            Self::connect_local(socket_path).await
        }
    }

    /// Connect over an `interprocess` local socket: a Unix-domain socket on
    /// Unix, a named pipe on Windows. Prefer this over [`JsonRpcTransport::connect`]
    /// when the caller means "the local socket, whatever the platform calls it".
    pub async fn connect_local(socket_path: &Path) -> Result<Self> {
        let stream = platform::connect_interprocess_tokio(socket_path).await?;
        Ok(Self::new(stream))
    }

    pub fn split(self) -> (JsonRpcSender, JsonRpcReceiver) {
        (
            JsonRpcSender { write: self.write },
            JsonRpcReceiver { lines: self.lines },
        )
    }

    /// Send `request` and wait for the matching response, dropping every
    /// notification frame read on the way: it delegates to
    /// [`Self::send_with_notifications`] with a noop callback. Use
    /// `send_with_notifications` when the notifications are needed.
    ///
    /// Relative to the released 0.17.0 `send`, the only differences are the
    /// R9 null-id notification shape and the debug text: 0.17.0 parses an
    /// `id: null` + `method` frame on the response path and skips it as an id
    /// mismatch (`Response ID mismatch, waiting`), while this `send` hands it
    /// to the noop callback (`Delivered notification (no id)`). Both keep
    /// waiting for and return the matching response.
    pub async fn send(
        &mut self,
        request: &JsonRpcRequest,
        policy: TimeoutPolicy,
    ) -> Result<JsonRpcResponse> {
        self.send_with_notifications(request, policy, |_| {}).await
    }

    /// Send `request` and wait for the matching response, delivering each
    /// server→client notification read while waiting to `on_notification`.
    ///
    /// A notification-shaped frame — the `id` key absent, or `"id": null`
    /// together with a `method` — that parses as a [`JsonRpcNotification`] is
    /// handed to the callback and the wait continues; one that does not parse
    /// is skipped with `Skipping notification (no id)`. For legal JSON-RPC 2.0
    /// frames the notification shape matches the R9 rule in [`JsonRpcMessage`];
    /// a malformed frame carrying `result`/`error` is a Response in
    /// `JsonRpcMessage` (which checks those first) but takes the notification
    /// path here when `id` is null and a `method` is present. A frame with an
    /// `id` (other than the null-with-method notification shape) is parsed as
    /// the response and returned when it matches `request`'s id.
    ///
    /// The callback receives **every** notification on the wire, not only
    /// `tool.call_stdout`: filtering by method (e.g.
    /// [`crate::jsonrpc::types::TOOL_CALL_STDOUT_METHOD`]) and by
    /// `request_id` is the caller's job, so notifications belonging to other
    /// requests are delivered, not dropped here.
    ///
    /// The callback is invoked synchronously from inside the wait loop: a
    /// panic unwinds out of this call, leaving a matching response that has
    /// already arrived in the socket for the next read. Callback time counts
    /// toward the deadline budget. A callback that tries to borrow `self`
    /// again to call `send` / `send_with_notifications` is rejected at compile
    /// time. Re-locking a `Mutex` the caller already holds is different: that
    /// is a runtime deadlock, not a compile-time rejection, so a caller must
    /// not hold such a lock across the callback.
    ///
    /// `on_notification` is a generic `F: FnMut(&JsonRpcNotification)`, not a
    /// `dyn` trait object: pass a closure by value (`|n| { ... }`) or a
    /// `&mut` closure. The returned future is `Send` whenever the callback is
    /// `Send`, so spawned callers can await it.
    ///
    /// Only the unsplit [`JsonRpcTransport`] exposes this wait loop; the
    /// split [`JsonRpcSender`] / [`JsonRpcReceiver`] pair has no `send` and
    /// split callers drain notifications through [`JsonRpcReceiver::receive`].
    pub async fn send_with_notifications<F>(
        &mut self,
        request: &JsonRpcRequest,
        policy: TimeoutPolicy,
        mut on_notification: F,
    ) -> Result<JsonRpcResponse>
    where
        F: FnMut(&JsonRpcNotification),
    {
        match policy {
            TimeoutPolicy::Indefinite => {
                let started_at = Instant::now();
                debug!(started_at = ?started_at, policy = "Indefinite", "JSON-RPC send initiated");
                self.write_and_read_indefinite(request, started_at, &mut on_notification)
                    .await
            }
            TimeoutPolicy::Default => {
                let started_at = Instant::now();
                let deadline = started_at + Duration::from_secs(60);
                debug!(started_at = ?started_at, deadline = ?deadline, policy = "Default", "JSON-RPC send initiated");
                self.write_and_read_with_deadline(
                    request,
                    started_at,
                    deadline,
                    &mut on_notification,
                )
                .await
            }
            TimeoutPolicy::Persistent => {
                let started_at = Instant::now();
                let secs = plana_config::deployment::value("plana.jsonrpc_persistent_timeout_secs")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(30);
                let deadline = started_at + Duration::from_secs(secs);
                debug!(started_at = ?started_at, deadline = ?deadline, policy = "Persistent", "JSON-RPC send initiated");
                self.write_and_read_with_deadline(
                    request,
                    started_at,
                    deadline,
                    &mut on_notification,
                )
                .await
            }
            TimeoutPolicy::Deadline(deadline) => {
                let started_at = Instant::now();
                debug!(started_at = ?started_at, deadline = ?deadline, policy = "Deadline", "JSON-RPC send initiated");
                self.write_and_read_with_deadline(
                    request,
                    started_at,
                    deadline,
                    &mut on_notification,
                )
                .await
            }
        }
    }

    async fn write_request(&mut self, request: &JsonRpcRequest) -> Result<()> {
        let mut json = serde_json::to_string(request)?;
        json.push('\n');
        self.write.write_all(json.as_bytes()).await?;
        self.write.flush().await?;
        Ok(())
    }

    fn check_id_match(request_id: &Option<Id>, response: &JsonRpcResponse) -> bool {
        Some(&response.id) == request_id.as_ref()
    }

    /// Decode one line read while waiting for the response to `request_id`.
    ///
    /// - notification-shaped (`id` absent, or `"id": null` with a `method`;
    ///   for legal JSON-RPC 2.0 frames this matches the R9 rule in
    ///   [`JsonRpcMessage`]) + parses as [`JsonRpcNotification`] → deliver it
    ///   to `on_notification` and keep waiting (`Ok(None)`);
    /// - notification-shaped + unparseable → keep skipping it like the old
    ///   wait loop did (`Ok(None)` after the debug log);
    /// - any other frame with an `id` → parse as [`JsonRpcResponse`];
    ///   `Ok(Some(response))` only when the id matches, `Ok(None)` otherwise.
    fn classify_waiting_frame<F>(
        value: serde_json::Value,
        request_id: &Option<Id>,
        method: &str,
        on_notification: &mut F,
    ) -> Result<Option<JsonRpcResponse>>
    where
        F: FnMut(&JsonRpcNotification),
    {
        // For legal JSON-RPC 2.0 frames this agrees with `JsonRpcMessage`'s R9
        // classification. A malformed frame that carries `result`/`error` is a
        // Response in `JsonRpcMessage` (checked first) but takes the
        // notification path here when `id` is null and a `method` is present.
        let id_absent = value.get("id").is_none();
        let id_null_with_method = value.get("id").is_some_and(serde_json::Value::is_null)
            && value.get("method").is_some();
        if id_absent || id_null_with_method {
            match serde_json::from_value::<JsonRpcNotification>(value) {
                Ok(notification) => {
                    on_notification(&notification);
                    debug!(method = %method, notification = %notification.method, "Delivered notification (no id)");
                }
                Err(e) => {
                    debug!(method = %method, error = %e, "Skipping notification (no id)");
                }
            }
            return Ok(None);
        }
        let response: JsonRpcResponse = serde_json::from_value(value)?;
        if Self::check_id_match(request_id, &response) {
            return Ok(Some(response));
        }
        debug!(method = %method, "Response ID mismatch, waiting");
        Ok(None)
    }

    async fn write_and_read_indefinite<F>(
        &mut self,
        request: &JsonRpcRequest,
        started_at: Instant,
        on_notification: &mut F,
    ) -> Result<JsonRpcResponse>
    where
        F: FnMut(&JsonRpcNotification),
    {
        let request_id = request.id.clone();
        let method = request.method.clone();
        self.write_request(request).await?;
        debug!(method = %method, started_at = ?started_at, "Sent, waiting indefinitely");

        loop {
            match self.lines.next_line().await {
                Ok(Some(line)) => {
                    let value: serde_json::Value = serde_json::from_str(&line)
                        .with_context(|| format!("Failed to parse JSON-RPC message: {}", line))?;
                    if let Some(response) = Self::classify_waiting_frame(
                        value,
                        &request_id,
                        &method,
                        &mut *on_notification,
                    )? {
                        let elapsed = started_at.elapsed();
                        debug!(method = %method, ?elapsed, "Received matching response");
                        return Ok(response);
                    }
                }
                Ok(None) => {
                    bail!(
                        "local socket closed while waiting for response to {}",
                        method
                    );
                }
                Err(e) => {
                    bail!("local socket read error waiting for {}: {}", method, e);
                }
            }
        }
    }

    async fn write_and_read_with_deadline<F>(
        &mut self,
        request: &JsonRpcRequest,
        started_at: Instant,
        deadline: Instant,
        on_notification: &mut F,
    ) -> Result<JsonRpcResponse>
    where
        F: FnMut(&JsonRpcNotification),
    {
        let request_id = request.id.clone();
        let method = request.method.clone();
        self.write_request(request).await?;
        debug!(method = %method, started_at = ?started_at, deadline = ?deadline, "Sent, waiting with deadline");

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let elapsed = started_at.elapsed();
                bail!(
                    "JSON-RPC request '{}' timed out: started={:?} deadline={:?} elapsed={:?}",
                    method,
                    started_at,
                    deadline,
                    elapsed
                );
            }

            match tokio::time::timeout(remaining, self.lines.next_line()).await {
                Ok(Ok(Some(line))) => {
                    let value: serde_json::Value = serde_json::from_str(&line)
                        .with_context(|| format!("Failed to parse JSON-RPC message: {}", line))?;
                    if let Some(response) = Self::classify_waiting_frame(
                        value,
                        &request_id,
                        &method,
                        &mut *on_notification,
                    )? {
                        let elapsed = started_at.elapsed();
                        debug!(method = %method, ?elapsed, "Received matching response");
                        return Ok(response);
                    }
                }
                Ok(Ok(None)) => {
                    bail!(
                        "local socket closed while waiting for response to {}",
                        method
                    );
                }
                Ok(Err(e)) => {
                    bail!("local socket read error waiting for {}: {}", method, e);
                }
                Err(_) => {
                    let elapsed = started_at.elapsed();
                    bail!(
                        "JSON-RPC request '{}' timed out: started={:?} deadline={:?} elapsed={:?}",
                        method,
                        started_at,
                        deadline,
                        elapsed
                    );
                }
            }
        }
    }

    pub async fn send_notification(&mut self, notification: &JsonRpcNotification) -> Result<()> {
        let mut json = serde_json::to_string(notification)?;
        json.push('\n');
        self.write.write_all(json.as_bytes()).await?;
        self.write.flush().await?;
        debug!(method = %notification.method, "Sent JSON-RPC notification");
        Ok(())
    }

    pub async fn receive(&mut self) -> Result<Option<IncomingMessage>> {
        match self.lines.next_line().await? {
            Some(line) => {
                if line.trim().is_empty() {
                    return Ok(None);
                }
                let msg: JsonRpcMessage = serde_json::from_str(&line)
                    .with_context(|| format!("Failed to parse JSON-RPC message: {}", line))?;

                Ok(Some(match msg {
                    JsonRpcMessage::Request(req) => IncomingMessage::Request(req),
                    JsonRpcMessage::Notification(notif) => IncomingMessage::Notification(notif),
                    JsonRpcMessage::Response(resp) => IncomingMessage::Response(resp),
                }))
            }
            None => Ok(None),
        }
    }

    pub async fn send_response(&mut self, response: &JsonRpcResponse) -> Result<()> {
        let mut json = serde_json::to_string(response)?;
        json.push('\n');
        self.write.write_all(json.as_bytes()).await?;
        self.write.flush().await?;
        debug!("Sent JSON-RPC response");
        Ok(())
    }

    /// Flush the write half.
    ///
    /// This is **not** a half-close of the peer's read side on every backend:
    /// `interprocess` implements `AsyncWrite::poll_shutdown` as a successful
    /// no-op on both its `Unix` and `Windows` streams (`"Flushing and shutdown
    /// are always successful no-ops"` in `local_socket/tokio/stream`), so a
    /// peer reading a local socket will not observe EOF after this call. Drop
    /// the transport to close the connection.
    pub async fn shutdown(&mut self) -> Result<()> {
        self.write.shutdown().await?;
        Ok(())
    }

    /// Read one non-blank line, for callers that frame the stream themselves.
    ///
    /// Convenience only: nothing in this crate or its dependants calls it, so it
    /// carries no test. A blank line reads as `None` — the framing is one JSON
    /// object per line, and a trailing newline is not a payload.
    pub async fn read_line(&mut self) -> Result<Option<String>> {
        match self.lines.next_line().await {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    return Ok(None);
                }
                Ok(Some(line))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn write_line(&mut self, line: &str) -> Result<()> {
        let mut buf = line.to_string();
        if !buf.ends_with('\n') {
            buf.push('\n');
        }
        self.write.write_all(buf.as_bytes()).await?;
        self.write.flush().await?;
        Ok(())
    }
}

#[derive(Debug)]
pub enum IncomingMessage {
    Request(JsonRpcRequest),
    Notification(JsonRpcNotification),
    Response(JsonRpcResponse),
}

impl JsonRpcSender {
    pub async fn send_raw(&mut self, text: &str) -> Result<()> {
        let mut buf = text.to_string();
        buf.push('\n');
        self.write.write_all(buf.as_bytes()).await?;
        self.write.flush().await?;
        Ok(())
    }

    pub async fn send_response(&mut self, response: &JsonRpcResponse) -> Result<()> {
        let json = serde_json::to_string(response)?;
        self.send_raw(&json).await
    }

    pub async fn send_notification(&mut self, notification: &JsonRpcNotification) -> Result<()> {
        let json = serde_json::to_string(notification)?;
        self.send_raw(&json).await
    }

    pub async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<()> {
        let json = serde_json::to_string(request)?;
        self.send_raw(&json).await
    }

    /// Flush the write half; see [`JsonRpcTransport::shutdown`] for why this is
    /// not a half-close of the peer's read side on every backend (it is a no-op
    /// in `interprocess`, so drop the sender to close the connection).
    pub async fn shutdown(&mut self) -> Result<()> {
        self.write.shutdown().await?;
        Ok(())
    }
}

impl JsonRpcReceiver {
    pub async fn receive(&mut self) -> Result<Option<IncomingMessage>> {
        match self.lines.next_line().await? {
            Some(line) => {
                if line.trim().is_empty() {
                    return Ok(None);
                }
                let msg: JsonRpcMessage = serde_json::from_str(&line)
                    .with_context(|| format!("Failed to parse JSON-RPC message: {}", line))?;
                Ok(Some(match msg {
                    JsonRpcMessage::Request(req) => IncomingMessage::Request(req),
                    JsonRpcMessage::Notification(notif) => IncomingMessage::Notification(notif),
                    JsonRpcMessage::Response(resp) => IncomingMessage::Response(resp),
                }))
            }
            None => Ok(None),
        }
    }

    pub async fn read_line(&mut self) -> Result<Option<String>> {
        match self.lines.next_line().await? {
            Some(line) if !line.trim().is_empty() => Ok(Some(line)),
            _ => Ok(None),
        }
    }
}

/// Which local-socket backend a [`JsonRpcServer`] listens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerBackend {
    /// `tokio::net::UnixListener` — Unix only.
    Unix,
    /// `interprocess::local_socket::tokio::Listener` — every target.
    Interprocess,
}

pub struct JsonRpcServer {
    listener: ServerListener,
}

enum ServerListener {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    Interprocess(interprocess::local_socket::tokio::Listener),
}

impl JsonRpcServer {
    /// Bind the platform's local socket for this path.
    ///
    /// Kept on every target so a caller that names `bind` still compiles on
    /// Windows; see [`JsonRpcServer::bind_local`] for the explicit form.
    pub async fn bind(socket_path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            let listener = platform::bind_tokio(socket_path).await?;
            Ok(Self {
                listener: ServerListener::Unix(listener),
            })
        }

        #[cfg(not(unix))]
        {
            Self::bind_local(socket_path)
        }
    }

    /// Bind an `interprocess` local socket (named pipe on Windows). Prefer this
    /// over [`JsonRpcServer::bind`] when the caller means "the local socket,
    /// whatever the platform calls it".
    pub fn bind_local(socket_path: &Path) -> Result<Self> {
        let listener = platform::bind_interprocess_tokio(socket_path)?;
        Ok(Self {
            listener: ServerListener::Interprocess(listener),
        })
    }

    /// Which backend this server listens on. A caller that asked for
    /// [`JsonRpcServer::bind_local`] must get [`ListenerBackend::Interprocess`]
    /// — the point of that constructor is that it also runs on Windows, and a
    /// silent fall back to the Unix listener would look identical on Linux.
    #[must_use]
    pub fn backend(&self) -> ListenerBackend {
        match &self.listener {
            #[cfg(unix)]
            ServerListener::Unix(_) => ListenerBackend::Unix,
            ServerListener::Interprocess(_) => ListenerBackend::Interprocess,
        }
    }

    pub async fn accept(&self) -> Result<JsonRpcTransport> {
        match &self.listener {
            #[cfg(unix)]
            ServerListener::Unix(listener) => {
                let (stream, addr) = listener.accept().await?;
                info!(addr = ?addr, "Accepted Unix socket connection");
                Ok(JsonRpcTransport::new(stream))
            }
            ServerListener::Interprocess(listener) => {
                use interprocess::local_socket::traits::tokio::Listener as _;
                let stream = listener.accept().await?;
                info!("Accepted local socket connection");
                Ok(JsonRpcTransport::new(stream))
            }
        }
    }
}
