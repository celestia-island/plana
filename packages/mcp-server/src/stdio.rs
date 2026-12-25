//! The stdio transport: newline-delimited JSON-RPC on a pair of byte streams.
//!
//! A harness spawns the server as a child process, writes one JSON-RPC
//! message per line to its stdin and reads one response per line from its
//! stdout. Nothing but responses goes to stdout, and nothing is written for a
//! notification; responses are written as they complete, correlated by `id`.
//!
//! # Bounds
//!
//! The loop is bounded on both sides of the input:
//!
//! - **Line length** — at most [`StdioConfig::max_line_bytes`] bytes per line
//!   (default [`DEFAULT_MAX_LINE_BYTES`] = 1 MiB). The reader keeps at most
//!   one buffer chunk plus the line prefix, so a giant unterminated line
//!   cannot grow memory without bound. An over-long line is drained to its
//!   newline and answered `-32000` (`LINE_TOO_LONG`); the session
//!   continues. 1 MiB is orders of magnitude above a `tools/call` envelope
//!   and below any per-process memory concern.
//! - **Concurrent calls** — at most [`StdioConfig::max_in_flight_calls`]
//!   `tools/call` messages (a batch counts as one) are dispatched at a time
//!   (default [`DEFAULT_MAX_IN_FLIGHT_CALLS`] = 8). Every other request
//!   (`initialize`, `ping`, list, malformed input) is answered inline by the
//!   reader without a permit and without a task, so a slow call never blocks
//!   them and the task count never exceeds the permit count plus the fixed
//!   loop tasks. One call over the cap is refused immediately with `-32001`
//!   (`BUSY`) instead of queueing — queueing would stall the reader, and
//!   with it the `ping` behind the queue. The consuming harness retries a
//!   busy call the way it retries an `agent_busy` turn.
//! - **Bad bytes** — a line that is not UTF-8 is answered `-32700`
//!   (`id: null`) and skipped; only a real I/O error ends the session.

use std::io;
use std::sync::Arc;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
};
use tokio::sync::{Semaphore, mpsc};

use crate::handler::McpHandler;
use crate::server::McpServer;

/// Responses waiting for the writer are bounded, so a flood of input cannot
/// grow the queue without limit.
const RESPONSE_QUEUE: usize = 64;

/// Default maximum bytes of one input line, before the newline: 1 MiB.
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Default cap on `tools/call` messages in flight at once.
pub const DEFAULT_MAX_IN_FLIGHT_CALLS: usize = 8;

/// JSON-RPC server error code for a line over the configured maximum.
/// In the implementation-defined range `-32000..=-32099`: the line may have
/// been well-formed JSON, so this is the leg's limit, not a protocol error.
pub const LINE_TOO_LONG_CODE: i64 = -32000;

/// JSON-RPC server error code for a `tools/call` refused by the in-flight
/// cap, and the matching `Busy` constant name for callers.
pub const BUSY_CODE: i64 = -32001;

/// Bounds of the stdio loop; [`StdioConfig::default`] carries the defaults
/// [`DEFAULT_MAX_LINE_BYTES`] and [`DEFAULT_MAX_IN_FLIGHT_CALLS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdioConfig {
    /// Maximum bytes of one input line, before the newline.
    pub max_line_bytes: usize,
    /// Maximum `tools/call` messages dispatched at once.
    pub max_in_flight_calls: usize,
}

impl Default for StdioConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_in_flight_calls: DEFAULT_MAX_IN_FLIGHT_CALLS,
        }
    }
}

/// Run the stdio loop on the process's stdin and stdout until stdin closes.
///
/// Returns when stdin reaches EOF **and** every in-flight request has been
/// answered. Startup does no work beyond reading the first line, so a
/// harness that spawns the process and immediately sends `initialize` is
/// answered as soon as it writes.
pub async fn run_stdio<H>(server: Arc<McpServer<H>>) -> io::Result<()>
where
    H: McpHandler,
{
    run_stdio_on(server, tokio::io::stdin(), tokio::io::stdout()).await
}

/// [`run_stdio`] on an arbitrary pair of streams (the test surface), with the
/// default [`StdioConfig`].
pub async fn run_stdio_on<H, R, W>(server: Arc<McpServer<H>>, input: R, output: W) -> io::Result<()>
where
    H: McpHandler,
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    run_stdio_on_with_config(server, input, output, StdioConfig::default()).await
}

/// [`run_stdio_on`] with explicit bounds.
pub async fn run_stdio_on_with_config<H, R, W>(
    server: Arc<McpServer<H>>,
    input: R,
    output: W,
    config: StdioConfig,
) -> io::Result<()>
where
    H: McpHandler,
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (responses, mut pending) = mpsc::channel::<String>(RESPONSE_QUEUE);
    let calls = Arc::new(Semaphore::new(config.max_in_flight_calls));
    let max_line_bytes = config.max_line_bytes;
    let reader = tokio::spawn(async move {
        let mut input = BufReader::new(input);
        while let Some(frame) = read_frame(&mut input, max_line_bytes).await? {
            let bytes = match frame {
                Frame::TooLong => {
                    let refusal = error_line(
                        serde_json::Value::Null,
                        LINE_TOO_LONG_CODE,
                        &format!(
                            "Line too long: the line exceeds the configured maximum of {max_line_bytes} bytes"
                        ),
                    );
                    if responses.send(refusal).await.is_err() {
                        break;
                    }
                    continue;
                }
                Frame::Line(bytes) => bytes,
            };
            let Ok(text) = String::from_utf8(bytes) else {
                let refusal = error_line(
                    serde_json::Value::Null,
                    plana::jsonrpc::error_codes::PARSE_ERROR,
                    "Parse error: the line is not valid UTF-8",
                );
                if responses.send(refusal).await.is_err() {
                    break;
                }
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(message) => message,
                Err(e) => {
                    let refusal = error_line(
                        serde_json::Value::Null,
                        plana::jsonrpc::error_codes::PARSE_ERROR,
                        &format!("Parse error: {e}"),
                    );
                    if responses.send(refusal).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            if is_heavy(&message) {
                let Ok(permit) = calls.clone().try_acquire_owned() else {
                    let refusal = error_line(
                        message
                            .get("id")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                        BUSY_CODE,
                        "Busy: too many concurrent tool calls; retry later",
                    );
                    if responses.send(refusal).await.is_err() {
                        break;
                    }
                    continue;
                };
                let server = server.clone();
                let responses = responses.clone();
                tokio::spawn(async move {
                    let response = server.handle_message(&message).await;
                    if let Some(response) = response {
                        let _ = responses.send(response.to_string()).await;
                    }
                    drop(permit);
                });
            } else if let Some(response) = server.handle_message(&message).await
                && responses.send(response.to_string()).await.is_err()
            {
                break;
            }
        }
        drop(responses);
        Ok::<(), io::Error>(())
    });
    let mut writer = BufWriter::new(output);
    while let Some(response) = pending.recv().await {
        writer.write_all(response.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
    }
    reader.await.map_err(io::Error::other)??;
    Ok(())
}

/// One frame off the input: a line at most `max` bytes long, or a line that
/// was longer than `max` and has been drained to its newline.
#[derive(Debug)]
enum Frame {
    Line(Vec<u8>),
    TooLong,
}

/// Read one line with a hard cap on its length.
///
/// The reader never holds more than the line prefix (at most `max` bytes)
/// plus one buffer chunk: once the cap is crossed the rest of the line is
/// consumed and discarded until the newline (or EOF), and [`Frame::TooLong`]
/// is returned. A trailing unterminated line at EOF is still a line.
async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> io::Result<Option<Frame>> {
    let mut line: Vec<u8> = Vec::new();
    let mut overflowed = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if overflowed {
                Some(Frame::TooLong)
            } else if line.is_empty() {
                None
            } else {
                Some(Frame::Line(line))
            });
        }
        if let Some(newline) = chunk.iter().position(|&byte| byte == b'\n') {
            let piece = &chunk[..newline];
            if !overflowed {
                if line.len() + piece.len() > max {
                    overflowed = true;
                } else {
                    line.extend_from_slice(piece);
                }
            }
            reader.consume(newline + 1);
            return Ok(Some(if overflowed {
                Frame::TooLong
            } else {
                Frame::Line(line)
            }));
        }
        let taken = chunk.len();
        if !overflowed {
            if line.len() + taken > max {
                overflowed = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        reader.consume(taken);
    }
}

/// Whether a message is a tool call (or a batch containing one): the only
/// requests that may block, and the only ones that need an in-flight permit.
fn is_heavy(message: &serde_json::Value) -> bool {
    let is_call = |value: &serde_json::Value| {
        value.get("method").and_then(serde_json::Value::as_str) == Some("tools/call")
    };
    match message.as_array() {
        Some(items) => items.iter().any(is_call),
        None => is_call(message),
    }
}

fn error_line(id: serde_json::Value, code: i64, message: &str) -> String {
    serde_json::json!({
        "jsonrpc": plana::jsonrpc::JSONRPC_VERSION,
        "id": id,
        "error": { "code": code, "message": message }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handler with no tools, for the loop-level tests.
    struct Noop;

    #[async_trait::async_trait]
    impl McpHandler for Noop {
        fn list_tools(&self) -> Vec<crate::handler::ToolSpec> {
            Vec::new()
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: serde_json::Value,
        ) -> Result<crate::handler::CallToolResult, crate::handler::ToolError> {
            Err(crate::handler::ToolError::from("noop"))
        }
    }

    fn bytes_input(bytes: &'static [u8]) -> BufReader<&'static [u8]> {
        BufReader::new(bytes)
    }

    /// A normal line is returned whole; an over-long line is drained to its
    /// newline and reported `TooLong`; the next line is read normally.
    /// MUT:line-limit
    #[tokio::test]
    async fn read_frame_caps_a_line_and_drains_the_rest() {
        let mut input = bytes_input(b"abc\n0123456789\nnext\n");
        match read_frame(&mut input, 4).await.unwrap() {
            Some(Frame::Line(line)) => assert_eq!(line, b"abc"),
            other => panic!("expected the short line, got {other:?}"),
        }
        match read_frame(&mut input, 4).await.unwrap() {
            Some(Frame::TooLong) => {}
            other => panic!("expected TooLong, got {other:?}"),
        }
        match read_frame(&mut input, 4).await.unwrap() {
            Some(Frame::Line(line)) => assert_eq!(line, b"next"),
            other => panic!("expected the line after the drained one, got {other:?}"),
        }
        assert!(read_frame(&mut input, 4).await.unwrap().is_none(), "EOF");
    }

    /// The cap is inclusive: a line of exactly `max` bytes is a line, one byte
    /// more is drained as `TooLong`; a trailing unterminated line counts too.
    /// MUT:line-limit
    #[tokio::test]
    async fn read_frame_boundaries() {
        // Exactly at the limit is accepted; one byte over is not.
        let mut input = bytes_input(b"1234\n");
        match read_frame(&mut input, 4).await.unwrap() {
            Some(Frame::Line(line)) => assert_eq!(line, b"1234"),
            other => panic!("expected the exact-limit line, got {other:?}"),
        }
        let mut input = bytes_input(b"12345\n");
        assert!(matches!(
            read_frame(&mut input, 4).await.unwrap(),
            Some(Frame::TooLong)
        ));
        // A trailing unterminated line is still a line; an over-long one is TooLong.
        let mut input = bytes_input(b"tail");
        match read_frame(&mut input, 4).await.unwrap() {
            Some(Frame::Line(line)) => assert_eq!(line, b"tail"),
            other => panic!("expected the trailing line, got {other:?}"),
        }
        let mut input = bytes_input(b"too-long-tail");
        assert!(matches!(
            read_frame(&mut input, 4).await.unwrap(),
            Some(Frame::TooLong)
        ));
        let mut empty = bytes_input(b"");
        assert!(read_frame(&mut empty, 4).await.unwrap().is_none());
    }

    /// A giant line is held at most one buffer chunk; `read_frame` returns
    /// promptly after the drain instead of buffering the whole input.
    /// MUT:line-limit
    #[tokio::test]
    async fn read_frame_does_not_buffer_a_giant_line() {
        let mut giant = vec![b'x'; 500_000];
        giant.extend_from_slice(b"\nok\n");
        let mut input = BufReader::new(&giant[..]);
        assert!(matches!(
            read_frame(&mut input, 64).await.unwrap(),
            Some(Frame::TooLong)
        ));
        match read_frame(&mut input, 64).await.unwrap() {
            Some(Frame::Line(line)) => assert_eq!(line, b"ok"),
            other => panic!("expected the line after the giant one, got {other:?}"),
        }
    }

    #[test]
    fn is_heavy_only_for_tool_calls_and_batches_with_one() {
        assert!(is_heavy(&serde_json::json!({"method": "tools/call"})));
        assert!(!is_heavy(&serde_json::json!({"method": "ping"})));
        assert!(!is_heavy(&serde_json::json!({"method": "tools/list"})));
        assert!(is_heavy(&serde_json::json!([
            {"method": "ping"},
            {"method": "tools/call"}
        ])));
        assert!(!is_heavy(&serde_json::json!([{"method": "ping"}])));
        assert!(!is_heavy(&serde_json::json!("tools/call")));
    }

    /// An I/O error still ends the loop with an error (only bad bytes are
    /// skipped).
    #[tokio::test]
    async fn a_read_error_surfaces_from_the_loop() {
        struct FailingReader;
        impl AsyncRead for FailingReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Err(io::Error::other("simulated read failure")))
            }
        }
        let server = Arc::new(McpServer::new(
            crate::protocol::ServerInfo::new("io", "0"),
            Noop,
        ));
        let (output, _sink) = tokio::io::duplex(64);
        let error = run_stdio_on(server, FailingReader, output)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("simulated read failure"),
            "{error}"
        );
    }
}
