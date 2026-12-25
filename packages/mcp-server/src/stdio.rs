//! The stdio transport: newline-delimited JSON-RPC on a pair of byte streams.
//!
//! A harness spawns the server as a child process, writes one JSON-RPC
//! message per line to its stdin and reads one response per line from its
//! stdout. Nothing but responses goes to stdout, and nothing is written for a
//! notification. Each
//! request is dispatched in its own task, so a long `tools/call` never
//! delays the answer to a `ping` behind it; responses are written as they
//! complete, correlated by `id`.

use std::{io, sync::Arc};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    sync::mpsc,
};

use crate::handler::McpHandler;
use crate::server::McpServer;

/// Responses waiting for the writer are bounded, so a flood of input cannot
/// grow the queue without limit; in-flight dispatches apply backpressure to
/// their own completion only.
const RESPONSE_QUEUE: usize = 64;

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

/// [`run_stdio`] on an arbitrary pair of streams (the test surface).
pub async fn run_stdio_on<H, R, W>(server: Arc<McpServer<H>>, input: R, output: W) -> io::Result<()>
where
    H: McpHandler,
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (responses, mut pending) = mpsc::channel::<String>(RESPONSE_QUEUE);
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(input).lines();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let server = server.clone();
            let responses = responses.clone();
            tokio::spawn(async move {
                if let Some(response) = server.handle_line(&line).await {
                    // A closed channel means the writer has failed; its
                    // error is reported by the loop below.
                    let _ = responses.send(response).await;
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
