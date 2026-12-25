//! The stdio leg end to end, over real duplex pipes.

use std::sync::Arc;

use async_trait::async_trait;
use plana_mcp_server::{
    CallToolResult, McpHandler, McpServer, ServerInfo, ToolError, ToolSpec, run_stdio_on,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
    sync::Notify,
    time::{Duration, timeout},
};

/// `echo` answers at once; `slow` waits until the test releases it.
struct Fixture {
    release: Arc<Notify>,
}

#[async_trait]
impl McpHandler for Fixture {
    fn list_tools(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec::new("echo", "Echo.", json!({"type": "object"})),
            ToolSpec::new("slow", "Blocks until released.", json!({"type": "object"})),
        ]
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<CallToolResult, ToolError> {
        match name {
            "echo" => Ok(CallToolResult::json(arguments)),
            _ => {
                self.release.notified().await;
                Ok(CallToolResult::text("released"))
            }
        }
    }
}

fn server(release: Arc<Notify>) -> Arc<McpServer<Fixture>> {
    Arc::new(McpServer::new(
        ServerInfo::new("stdio", "0.0.1"),
        Fixture { release },
    ))
}

/// A client pipe pair plus the server task handle.
struct Harness {
    to_server: tokio::io::DuplexStream,
    from_server: BufReader<tokio::io::DuplexStream>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn spawn(release: Arc<Notify>) -> Harness {
    let (to_server, server_reads) = duplex(64 * 1024);
    let (server_writes, from_server) = duplex(64 * 1024);
    let task = tokio::spawn(run_stdio_on(server(release), server_reads, server_writes));
    Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    }
}

impl Harness {
    async fn send(&mut self, line: &str) {
        self.to_server.write_all(line.as_bytes()).await.unwrap();
        self.to_server.write_all(b"\n").await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.from_server.read_line(&mut line).await.unwrap();
        assert!(n > 0, "the server closed before answering: {line:?}");
        assert!(
            line.ends_with('\n'),
            "every response is one newline-terminated line"
        );
        serde_json::from_str(line.trim()).unwrap()
    }

    async fn finish(self) {
        drop(self.to_server);
        self.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn handshakes_lists_and_calls_over_ndjson_then_drains_on_eof() {
    let mut h = spawn(Arc::new(Notify::new()));
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#).await;
    h.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    h.send("").await;
    h.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
        .await;
    h.send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"x":1}}}"#).await;
    h.send("{ not json").await;
    // Order of completion follows order of writing here (every call is
    // instant), so responses can be read back in sequence.
    let init = h.recv().await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    let list = h.recv().await;
    assert_eq!(list["id"], 2);
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);
    let call = h.recv().await;
    assert_eq!(call["id"], 3);
    assert_eq!(call["result"]["content"][0]["text"], r#"{"x":1}"#);
    let garbage = h.recv().await;
    assert_eq!(garbage["error"]["code"], -32700);
    assert_eq!(garbage["id"], Value::Null);
    // Closing stdin ends the loop cleanly once everything is answered.
    h.finish().await;
}

/// A long `tools/call` must not hold the answer to a `ping` written behind
/// it: dispatch is per request, responses go out as they complete.
/// MUT:stdio-concurrent
#[tokio::test]
async fn a_slow_call_does_not_delay_the_ping_behind_it() {
    let release = Arc::new(Notify::new());
    let mut h = spawn(release.clone());
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slow"}}"#)
        .await;
    h.send(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    // Bounded so a serialised loop fails the test instead of hanging it.
    let first = timeout(Duration::from_secs(10), h.recv())
        .await
        .expect("the ping must answer while the call is still blocked");
    assert_eq!(
        first["id"], 2,
        "the ping answers while the call is still blocked"
    );
    assert_eq!(first["result"], json!({}));
    release.notify_one();
    let second = h.recv().await;
    assert_eq!(second["id"], 1);
    assert_eq!(second["result"]["content"][0]["text"], "released");
    h.finish().await;
}
