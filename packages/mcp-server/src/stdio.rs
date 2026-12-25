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
//!   `tools/call` items are in flight at a time (default
//!   [`DEFAULT_MAX_IN_FLIGHT_CALLS`] = 8). A message is **charged per item**: a
//!   single `tools/call` takes one permit and a batch takes one per
//!   `tools/call` item in it, taken together (`acquire_many`) before anything
//!   runs. Every other request (`initialize`, `ping`, the list methods,
//!   malformed input, a batch without `tools/call`) is answered inline by the
//!   reader without a permit and without a task, so a slow call never blocks
//!   them and the task count never exceeds the permit count plus the fixed
//!   loop tasks. A message that cannot get all its permits is refused at once
//!   with `-32001` (`BUSY`) instead of queueing — queueing would stall the
//!   reader, and with it the `ping` behind the queue. The busy answer follows
//!   JSON-RPC's shapes: a request gets one error object with its own `id`, a
//!   batch gets one error object **per item that has an id** inside an array,
//!   and a notification (no id) gets nothing. A `tools/call` whose params are
//!   malformed still takes its permit: charging happens before dispatch.
//!   The consuming harness retries a busy call the way it retries an
//!   `agent_busy` turn.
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

/// Default upper bound on the bytes of one busy-refusal line: 64 KiB. A
/// refusal that would be larger (a batch with many id-bearing `tools/call`
/// items refused at once) is answered by a single `-32001` object with a
/// null id instead of one object per item, so a refused batch can never
/// amplify its input.
pub const DEFAULT_MAX_BUSY_BYTES: usize = 64 * 1024;

/// Bounds of the stdio loop; [`StdioConfig::default`] carries the defaults
/// [`DEFAULT_MAX_LINE_BYTES`], [`DEFAULT_MAX_IN_FLIGHT_CALLS`] and
/// [`DEFAULT_MAX_BUSY_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdioConfig {
    /// Maximum bytes of one input line, before the newline.
    pub max_line_bytes: usize,
    /// Maximum `tools/call` items dispatched at once (each takes one permit).
    pub max_in_flight_calls: usize,
    /// Maximum bytes of one busy-refusal line before it collapses to a
    /// single `-32001` object (default [`DEFAULT_MAX_BUSY_BYTES`]).
    pub max_busy_bytes: usize,
}

impl Default for StdioConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_in_flight_calls: DEFAULT_MAX_IN_FLIGHT_CALLS,
            max_busy_bytes: DEFAULT_MAX_BUSY_BYTES,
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
    let max_busy_bytes = config.max_busy_bytes;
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
            // Batch admission runs before any permit is taken: an over-cap
            // batch answers one -32600 whether the leg is busy or not.
            if let Some(refusal) = server.admit_message(&message) {
                if responses.send(refusal.to_string()).await.is_err() {
                    break;
                }
                continue;
            }
            let permits = permits_needed(&message);
            if permits == 0 {
                if let Some(response) = server.handle_message(&message).await
                    && responses.send(response.to_string()).await.is_err()
                {
                    break;
                }
                continue;
            }
            // Charged per item, taken together: the batch either gets every
            // permit it needs or none, so a batch never waits on itself.
            let Ok(permits) = calls.clone().try_acquire_many_owned(permits as u32) else {
                if let Some(line) = busy_line(&message, max_busy_bytes)
                    && responses.send(line).await.is_err()
                {
                    break;
                }
                continue;
            };
            let server = server.clone();
            let responses = responses.clone();
            tokio::spawn(async move {
                // The permits live as long as the task: released when it ends.
                let _permits = permits;
                let response = server.handle_message(&message).await;
                if let Some(response) = response {
                    let _ = responses.send(response.to_string()).await;
                }
            });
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

/// How many in-flight permits a message needs: one per `tools/call` item
/// (a single message is a one-item batch for this purpose), nothing for
/// anything else.
fn permits_needed(message: &serde_json::Value) -> usize {
    match message.as_array() {
        Some(items) => items
            .iter()
            .filter(|item| crate::server::is_call(item))
            .count(),
        None => usize::from(crate::server::is_call(message)),
    }
}

/// The busy answer for a message that could not get its permits, as one
/// line or none, in JSON-RPC shape: nothing for a notification; one error
/// object with the request's own id; for a batch, one error object per
/// id-bearing item in a single array — unless that array would exceed
/// `max_bytes`, in which case one `-32001` object with a null id replaces it
/// ("batch refused: busy"), so a refused batch never amplifies its input.
/// An all-notification batch gets nothing.
fn busy_line(message: &serde_json::Value, max_bytes: usize) -> Option<String> {
    let busy = |id: serde_json::Value| {
        error_line(
            id,
            BUSY_CODE,
            "Busy: too many concurrent tool calls; retry later",
        )
    };
    let Some(items) = message.as_array() else {
        let single = busy(crate::server::id_of(message));
        return (!crate::server::is_notification(message)).then_some(single);
    };
    let errors: Vec<serde_json::Value> = items
        .iter()
        .filter(|item| !crate::server::is_notification(item))
        .map(|item| {
            serde_json::from_str(&busy(crate::server::id_of(item))).expect("error_line is JSON")
        })
        .collect();
    if errors.is_empty() {
        return None;
    }
    let array = serde_json::Value::Array(errors).to_string();
    if array.len() <= max_bytes {
        return Some(array);
    }
    Some(error_line(
        serde_json::Value::Null,
        BUSY_CODE,
        "Busy: batch refused, too many concurrent tool calls; retry later",
    ))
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

    /// Permits are charged per `tools/call` item: one for a single call, one
    /// per call inside a batch, none for anything else. MUT:batch-item-charge
    #[test]
    fn permits_are_charged_per_tools_call_item() {
        assert_eq!(
            permits_needed(&serde_json::json!({"method": "tools/call"})),
            1
        );
        assert_eq!(permits_needed(&serde_json::json!({"method": "ping"})), 0);
        assert_eq!(
            permits_needed(&serde_json::json!({"method": "tools/list"})),
            0
        );
        assert_eq!(
            permits_needed(&serde_json::json!([
                {"method": "ping"},
                {"method": "tools/call"},
                {"method": "tools/call", "id": 3},
            ])),
            2
        );
        assert_eq!(permits_needed(&serde_json::json!([{"method": "ping"}])), 0);
        assert_eq!(permits_needed(&serde_json::json!("tools/call")), 0);
    }

    /// The busy answer keeps JSON-RPC's shapes: nothing for a notification,
    /// one object with the request's id, an array with one object per id-bearing
    /// item for a batch, nothing for an all-notification batch.
    /// MUT:busy-shape
    /// The busy answer keeps JSON-RPC's shapes: nothing for a notification,
    /// one object with the request's id, an array with one object per
    /// id-bearing item for a batch, nothing for an all-notification batch;
    /// an array over the byte cap collapses to one object with a null id.
    /// MUT:busy-shape
    #[test]
    fn busy_answers_follow_jsonrpc_shapes() {
        let big = DEFAULT_MAX_BUSY_BYTES;
        assert!(busy_line(&serde_json::json!({"method": "tools/call"}), big).is_none());
        assert!(
            busy_line(
                &serde_json::json!({"method": "tools/call", "id": null}),
                big
            )
            .is_none()
        );
        let single =
            busy_line(&serde_json::json!({"method": "tools/call", "id": "a"}), big).unwrap();
        let single: serde_json::Value = serde_json::from_str(&single).unwrap();
        assert_eq!(single["id"], "a");
        assert_eq!(single["error"]["code"], BUSY_CODE);
        let batch = busy_line(
            &serde_json::json!([
                {"method": "tools/call", "id": 1},
                {"method": "tools/call"},
                {"method": "tools/call", "id": 2},
            ]),
            big,
        )
        .unwrap();
        let batch: serde_json::Value = serde_json::from_str(&batch).unwrap();
        let items = batch.as_array().expect("a batch answers an array");
        assert_eq!(items.len(), 2, "one per id-bearing item: {batch}");
        assert_eq!(items[0]["id"], 1);
        assert_eq!(items[1]["id"], 2);
        assert!(items.iter().all(|item| item["error"]["code"] == BUSY_CODE));
        assert!(busy_line(&serde_json::json!([{"method": "tools/call"}]), big).is_none());
    }

    /// A busy answer is bounded in bytes: when the per-item array would exceed
    /// the cap, one `-32001` object with a null id ("batch refused") is
    /// answered instead — a refused batch cannot amplify its input.
    /// MUT:busy-bound
    #[test]
    fn a_busy_batch_over_the_byte_cap_collapses_to_one_object() {
        let items: Vec<serde_json::Value> = (0..3000)
            .map(|id| serde_json::json!({"method": "tools/call", "id": id}))
            .collect();
        let batch = serde_json::Value::Array(items);
        let per_item = busy_line(&batch, usize::MAX).unwrap();
        assert!(
            per_item.len() > DEFAULT_MAX_BUSY_BYTES,
            "fixture must exceed the cap"
        );
        let collapsed = busy_line(&batch, DEFAULT_MAX_BUSY_BYTES).unwrap();
        assert!(
            collapsed.len() <= DEFAULT_MAX_BUSY_BYTES,
            "{}",
            collapsed.len()
        );
        let collapsed: serde_json::Value = serde_json::from_str(&collapsed).unwrap();
        assert!(
            collapsed.is_object(),
            "one object, not an array: {collapsed}"
        );
        assert!(collapsed["id"].is_null());
        assert_eq!(collapsed["error"]["code"], BUSY_CODE);
        assert!(
            collapsed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("batch refused")
        );
    }

    /// The busy path keeps the object-only classification too: a scalar
    /// item in a refused batch is neither a call nor a notification, so it
    /// gets its own `-32001` object instead of being dropped as a
    /// notification would be. MUT:scalar-batch-busy
    #[test]
    fn a_scalar_item_in_a_refused_batch_gets_its_own_busy_object() {
        let batch = serde_json::json!([
            {"method": "tools/call", "id": 1},
            "a scalar",
            42,
            {"method": "tools/call"},
        ]);
        let line = busy_line(&batch, usize::MAX).unwrap();
        let answers: serde_json::Value = serde_json::from_str(&line).unwrap();
        let items = answers.as_array().expect("an array");
        assert_eq!(
            items.len(),
            3,
            "the two scalars and the id-bearing call: {answers}"
        );
        assert!(items[0]["id"] == 1);
        assert!(items[1]["id"].is_null() && items[2]["id"].is_null());
        assert!(items.iter().all(|item| item["error"]["code"] == BUSY_CODE));
    }

    /// The busy byte cap is inclusive at exactly the cap: a busy array of
    /// exactly `DEFAULT_MAX_BUSY_BYTES` bytes is answered as the array; one
    /// byte more collapses to a single `-32001` object. MUT:busy-cap-boundary
    #[test]
    fn the_busy_byte_cap_is_inclusive_at_exactly_the_cap() {
        // One busy object is a fixed-shape JSON line; the array adds two
        // brackets and one comma per join. Measure two items once and solve
        // for the count and the padding instead of re-serialising in a loop.
        let one = |id: String| serde_json::json!({"method": "tools/call", "id": id});
        let measure = |items: &[serde_json::Value]| {
            busy_line(&serde_json::Value::Array(items.to_vec()), usize::MAX)
                .unwrap()
                .len()
        };
        let cap = DEFAULT_MAX_BUSY_BYTES;
        let per_item = (measure(&[one("x".to_owned()), one("y".to_owned())]) - 2) / 2;
        // n items of a 1-char id: the largest count whose array stays under
        // the cap (the per-item division rounds, so step down until it fits).
        let mut n = (cap.saturating_sub(2)) / per_item;
        let build = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|k| {
                    one(if k + 1 == n {
                        "z".to_owned()
                    } else {
                        "x".to_owned()
                    })
                })
                .collect()
        };
        while measure(&build(n)) > cap {
            n -= 1;
        }
        let items = build(n);
        let base = measure(&items);
        let pad = cap - base; // extra chars on the last id land exactly on the cap
        let mut exact = items.clone();
        exact[n - 1] = one(format!("{}z", "p".repeat(pad)));
        let exact_line = busy_line(&serde_json::Value::Array(exact.clone()), usize::MAX).unwrap();
        assert_eq!(exact_line.len(), cap, "the array is exactly at the cap");
        let at_cap = busy_line(&serde_json::Value::Array(exact), cap).unwrap();
        let at_cap: serde_json::Value = serde_json::from_str(&at_cap).unwrap();
        assert!(
            at_cap.is_array(),
            "exactly at the cap is NOT collapsed: {at_cap}"
        );
        let mut over = items;
        over[n - 1] = one(format!("{}z", "p".repeat(pad + 1)));
        let over_line = busy_line(&serde_json::Value::Array(over), cap).unwrap();
        assert!(over_line.len() <= cap, "{}", over_line.len());
        let over: serde_json::Value = serde_json::from_str(&over_line).unwrap();
        assert!(
            over.is_object() && over["id"].is_null(),
            "one byte over collapses: {over}"
        );
    }

    /// The default busy bound is exactly 64 KiB (2^16 bytes): the value the
    /// docs and the inclusive-cap test rely on. MUT:busy-cap-constant
    #[test]
    fn the_default_busy_bound_is_exactly_64_kib() {
        assert_eq!(DEFAULT_MAX_BUSY_BYTES, 64 * 1024);
        assert_eq!(DEFAULT_MAX_BUSY_BYTES, 1 << 16);
        assert_eq!(
            StdioConfig::default().max_busy_bytes,
            DEFAULT_MAX_BUSY_BYTES
        );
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
