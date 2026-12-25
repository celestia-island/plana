//! The stdio leg end to end, over real duplex pipes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use plana_mcp_server::{
    BUSY_CODE, CallToolResult, LINE_TOO_LONG_CODE, McpHandler, McpServer, ServerInfo, StdioConfig,
    ToolError, ToolSpec, run_stdio_on_with_config,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
    sync::Semaphore,
    time::{Duration, timeout},
};

/// `echo` answers at once; `slow` takes one permit from `release` (so it
/// blocks until the test opens the gate) while the counters record how many
/// slow calls were in flight at once and how many completed.
struct Fixture {
    release: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    max_seen: Arc<AtomicUsize>,
    completed: Arc<AtomicUsize>,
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
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_seen.fetch_max(now, Ordering::SeqCst);
                let permit = self
                    .release
                    .acquire()
                    .await
                    .expect("the release gate stays open");
                permit.forget();
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                self.completed.fetch_add(1, Ordering::SeqCst);
                Ok(CallToolResult::text("released"))
            }
        }
    }
}

fn server(release: Arc<Semaphore>) -> Arc<McpServer<Fixture>> {
    Arc::new(McpServer::new(
        ServerInfo::new("stdio", "0.0.1"),
        Fixture {
            release,
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_seen: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(0)),
        },
    ))
}

/// A client pipe pair plus the server task handle.
struct Harness {
    to_server: tokio::io::DuplexStream,
    from_server: BufReader<tokio::io::DuplexStream>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn spawn_with_config(release: Arc<Semaphore>, config: StdioConfig) -> Harness {
    let (to_server, server_reads) = duplex(64 * 1024);
    let (server_writes, from_server) = duplex(64 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server(release),
        server_reads,
        server_writes,
        config,
    ));
    Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    }
}

fn spawn(release: Arc<Semaphore>) -> Harness {
    spawn_with_config(release, StdioConfig::default())
}

impl Harness {
    async fn send(&mut self, line: &str) {
        self.to_server.write_all(line.as_bytes()).await.unwrap();
        self.to_server.write_all(b"\n").await.unwrap();
    }

    async fn send_bytes(&mut self, bytes: &[u8]) {
        self.to_server.write_all(bytes).await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        timeout(Duration::from_secs(10), self.recv_inner())
            .await
            .expect("the server must answer within 10s")
    }

    async fn recv_inner(&mut self) -> Value {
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

/// The light requests answer inline, the `tools/call` answer comes from its
/// own task, so responses are collected and matched by id rather than by
/// arrival order.
#[tokio::test]
async fn handshakes_lists_and_calls_over_ndjson_then_drains_on_eof() {
    let mut h = spawn(Arc::new(Semaphore::new(0)));
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#).await;
    h.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    h.send("").await;
    h.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
        .await;
    h.send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"x":1}}}"#).await;
    h.send("{ not json").await;
    let mut responses = Vec::new();
    for _ in 0..4 {
        responses.push(h.recv().await);
    }
    let by_id = |id: u64| {
        responses
            .iter()
            .find(|response| response["id"] == id)
            .unwrap_or_else(|| panic!("no response for id {id}: {responses:?}"))
    };
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(by_id(2)["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(by_id(3)["result"]["content"][0]["text"], r#"{"x":1}"#);
    let garbage = responses
        .iter()
        .find(|response| response["id"].is_null())
        .expect("the unparseable line answers with a null id");
    assert_eq!(garbage["error"]["code"], -32700);
    h.finish().await;
}

/// A long `tools/call` must not hold the answer to a `ping` written behind
/// it: dispatch is per request, responses go out as they complete.
/// MUT:stdio-concurrent
#[tokio::test]
async fn a_slow_call_does_not_delay_the_ping_behind_it() {
    let release = Arc::new(Semaphore::new(0));
    let mut h = spawn(release.clone());
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slow"}}"#)
        .await;
    h.send(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    let first = h.recv().await;
    assert_eq!(
        first["id"], 2,
        "the ping answers while the call is still blocked"
    );
    assert_eq!(first["result"], json!({}));
    release.add_permits(1);
    let second = h.recv().await;
    assert_eq!(second["id"], 1);
    assert_eq!(second["result"]["content"][0]["text"], "released");
    h.finish().await;
}

/// A line over the configured maximum is drained and answered `-32000`
/// (`id: null`); the session continues, and a line at the limit is still
/// served (the negative control in the other direction). MUT:line-limit
#[tokio::test]
async fn a_line_over_the_limit_is_answered_and_the_session_continues() {
    let config = StdioConfig {
        max_line_bytes: 72,
        ..StdioConfig::default()
    };
    let mut h = spawn_with_config(Arc::new(Semaphore::new(0)), config);
    let giant = "x".repeat(1000);
    h.send(&giant).await;
    let refusal = h.recv().await;
    assert_eq!(refusal["error"]["code"], LINE_TOO_LONG_CODE);
    assert_eq!(refusal["id"], Value::Null);
    assert!(
        refusal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("72 bytes"),
        "{refusal}"
    );
    // The session is still alive: a line within the limit is served.
    let normal = r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{"p":"1234567890"}}"#;
    assert!(
        normal.len() <= 72 && normal.len() > 40,
        "the negative control must be at, not over, the limit: {}",
        normal.len()
    );
    h.send(normal).await;
    let answered = h.recv().await;
    assert_eq!(answered["id"], 7);
    assert_eq!(answered["result"], json!({}));
    h.finish().await;
}

/// The default limit (1 MiB) refuses a 2 MiB line and keeps serving.
/// MUT:line-limit
#[tokio::test]
async fn a_giant_line_is_refused_at_the_default_limit() {
    let mut h = spawn(Arc::new(Semaphore::new(0)));
    h.send(&"x".repeat(2 * 1024 * 1024)).await;
    let refusal = h.recv().await;
    assert_eq!(refusal["error"]["code"], LINE_TOO_LONG_CODE);
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).await;
    assert_eq!(h.recv().await["result"], json!({}));
    h.finish().await;
}

/// A line that is not UTF-8 answers `-32700` with a null id and is skipped;
/// the session continues. MUT:utf8-line
#[tokio::test]
async fn an_invalid_utf8_line_answers_a_parse_error_and_the_session_continues() {
    let mut h = spawn(Arc::new(Semaphore::new(0)));
    h.send_bytes(b"{\"x\":\"\xff\xfe\"}\n").await;
    let refusal = h.recv().await;
    assert_eq!(refusal["error"]["code"], -32700);
    assert_eq!(refusal["id"], Value::Null);
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).await;
    assert_eq!(h.recv().await["result"], json!({}));
    h.finish().await;
}

/// Flooding with N+M slow calls: at most N are dispatched at once (the
/// counting stub proves the cap), the M over the cap are refused at once with
/// `-32001` (not queued), a `ping` behind them is still answered inline, and
/// the N accepted calls all complete once released. MUT:in-flight-cap
#[tokio::test]
async fn a_flood_of_slow_calls_is_capped_and_the_overflow_is_refused() {
    const N: usize = 3;
    const M: usize = 4;
    let config = StdioConfig {
        max_in_flight_calls: N,
        ..StdioConfig::default()
    };
    let release = Arc::new(Semaphore::new(0));
    let server = server(release.clone());
    let max_seen = server.handler().max_seen.clone();
    let completed = server.handler().completed.clone();
    let (to_server, server_reads) = duplex(64 * 1024);
    let (server_writes, from_server) = duplex(64 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server,
        server_reads,
        server_writes,
        config,
    ));
    let mut h = Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    };
    for id in 1..=N + M {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    h.send(r#"{"jsonrpc":"2.0","id":100,"method":"ping"}"#)
        .await;
    // The M over the cap are refused immediately, in order, with the request id.
    for id in N + 1..=N + M {
        let refusal = h.recv().await;
        assert_eq!(refusal["id"], id);
        assert_eq!(refusal["error"]["code"], BUSY_CODE);
        assert!(
            refusal["error"]["message"]
                .as_str()
                .unwrap()
                .contains("retry"),
            "{refusal}"
        );
    }
    // The ping behind the flood is answered while the N calls are blocked.
    let ping = h.recv().await;
    assert_eq!(ping["id"], 100);
    assert_eq!(ping["result"], json!({}));
    release.add_permits(N);
    let mut done = Vec::new();
    for _ in 0..N {
        let answer = h.recv().await;
        assert_eq!(answer["result"]["content"][0]["text"], "released");
        done.push(answer["id"].as_u64().unwrap());
    }
    done.sort_unstable();
    assert_eq!(
        done,
        (1..=N as u64).collect::<Vec<_>>(),
        "exactly the N accepted calls answered"
    );
    assert!(
        max_seen.load(Ordering::SeqCst) <= N,
        "in flight never exceeds the cap: max_seen={}",
        max_seen.load(Ordering::SeqCst)
    );
    assert_eq!(completed.load(Ordering::SeqCst), N);
    h.finish().await;
}

/// The other direction: M slow calls below the cap all complete (no refusal).
/// MUT:in-flight-cap
#[tokio::test]
async fn slow_calls_within_the_cap_all_complete() {
    const N: usize = 3;
    const M: usize = 2;
    let config = StdioConfig {
        max_in_flight_calls: N,
        ..StdioConfig::default()
    };
    let release = Arc::new(Semaphore::new(0));
    let server = server(release.clone());
    let completed = server.handler().completed.clone();
    let (to_server, server_reads) = duplex(64 * 1024);
    let (server_writes, from_server) = duplex(64 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server,
        server_reads,
        server_writes,
        config,
    ));
    let mut h = Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    };
    for id in 1..=M {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    h.send(r#"{"jsonrpc":"2.0","id":100,"method":"ping"}"#)
        .await;
    let ping = h.recv().await;
    assert_eq!(ping["id"], 100);
    release.add_permits(M);
    let mut done = Vec::new();
    for _ in 0..M {
        let answer = h.recv().await;
        assert_eq!(answer["result"]["content"][0]["text"], "released");
        done.push(answer["id"].as_u64().unwrap());
    }
    done.sort_unstable();
    assert_eq!(done, (1..=M as u64).collect::<Vec<_>>());
    assert_eq!(completed.load(Ordering::SeqCst), M);
    h.finish().await;
}
