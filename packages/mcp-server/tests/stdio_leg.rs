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
    // The M over the cap are refused at once with their own ids, and the
    // ping behind the flood is answered inline while the N calls are blocked;
    // the relative order of those M+1 lines is the scheduler's, so they are
    // collected and matched by id.
    let mut answered = Vec::new();
    for _ in 0..M + 1 {
        answered.push(h.recv().await);
    }
    for id in N + 1..=N + M {
        let refusal = answered
            .iter()
            .find(|r| r["id"].as_u64() == Some(id as u64))
            .unwrap_or_else(|| panic!("no busy answer for id {id}: {answered:?}"));
        assert_eq!(refusal["error"]["code"], BUSY_CODE);
        assert!(
            refusal["error"]["message"]
                .as_str()
                .unwrap()
                .contains("retry"),
            "{refusal}"
        );
    }
    let ping = answered
        .iter()
        .find(|r| r["id"] == 100)
        .expect("the ping answers");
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

/// A batch with N `tools/call` items is charged N permits at once: with the
/// cap at N the batch is admitted and holds every permit (its items run one
/// after the other), so a single call sent while it is blocked is refused
/// busy with its own id, and exactly N calls complete once released.
/// MUT:batch-item-charge
#[tokio::test]
async fn a_batch_of_calls_takes_one_permit_per_call() {
    const N: usize = 3;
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
    let calls: Vec<String> = (1..=N)
        .map(|id| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
            )
        })
        .collect();
    h.send(&format!("[{}]", calls.join(","))).await;
    // The batch holds all N permits (charged before any item runs): one more
    // single call cannot get a permit and is refused busy with its own id.
    h.send(r#"{"jsonrpc":"2.0","id":50,"method":"tools/call","params":{"name":"slow"}}"#)
        .await;
    let busy = h.recv().await;
    assert_eq!(busy["id"], 50);
    assert_eq!(busy["error"]["code"], BUSY_CODE);
    assert_eq!(completed.load(Ordering::SeqCst), 0, "nothing released yet");
    release.add_permits(N);
    // The batch answers as ONE array line: one entry per item, ids matched.
    let line = h.recv().await;
    let answers = line.as_array().expect("a batch answers one array line");
    let mut done: Vec<u64> = Vec::new();
    for answer in answers {
        assert_eq!(answer["result"]["content"][0]["text"], "released");
        done.push(answer["id"].as_u64().unwrap());
    }
    done.sort_unstable();
    assert_eq!(done, (1..=N as u64).collect::<Vec<_>>());
    assert_eq!(completed.load(Ordering::SeqCst), N);
    h.finish().await;
}

/// The busy answer keeps JSON-RPC's shapes: a notification-form `tools/call`
/// that cannot get a permit gets **no output at all**, a batch that cannot get
/// its permits answers one **array** with one `-32001` object per id-bearing
/// item (ids matched), and an all-notification batch gets nothing. The eight
/// default permits are held first and the test waits until all eight calls are
/// really in flight, so the later messages cannot race for a permit.
/// MUT:busy-shape
#[tokio::test]
async fn busy_refusals_follow_jsonrpc_shapes() {
    let release = Arc::new(Semaphore::new(0));
    let server = server(release.clone());
    let in_flight = server.handler().in_flight.clone();
    let (to_server, server_reads) = duplex(64 * 1024);
    let (server_writes, from_server) = duplex(64 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server,
        server_reads,
        server_writes,
        StdioConfig::default(),
    ));
    let mut h = Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    };
    for id in 1..=8 {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    timeout(Duration::from_secs(10), async {
        while in_flight.load(Ordering::SeqCst) < 8 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the 8 calls reach the handler");
    // A notification-form call: no id → no output.
    h.send(r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"slow"}}"#)
        .await;
    // A batch with two id-bearing calls and one notification call: one array
    // line, one error per id-bearing item.
    h.send(r#"[{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"slow"}},{"jsonrpc":"2.0","method":"tools/call","params":{"name":"slow"}},{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"slow"}}]"#)
        .await;
    // An all-notification batch: no output either.
    h.send(r#"[{"jsonrpc":"2.0","method":"tools/call","params":{"name":"slow"}}]"#)
        .await;
    // A ping behind all of that still answers inline.
    h.send(r#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#).await;
    let mut seen = Vec::new();
    for _ in 0..2 {
        seen.push(h.recv().await);
    }
    assert!(
        !seen
            .iter()
            .any(|r| r["id"].is_null() && r["error"]["code"] == BUSY_CODE),
        "no id-less busy object: {seen:?}"
    );
    assert!(
        timeout(Duration::from_millis(300), h.recv_inner())
            .await
            .is_err(),
        "nothing else was written for the two id-less messages"
    );
    let ping = seen
        .iter()
        .find(|r| r["id"] == 99)
        .expect("the ping answers");
    assert_eq!(ping["result"], json!({}));
    let batch = seen
        .iter()
        .find(|r| r.is_array())
        .expect("the refused batch answers an array");
    let items = batch.as_array().unwrap();
    assert_eq!(items.len(), 2, "one error per id-bearing item: {batch}");
    let ids: Vec<Value> = items.iter().map(|item| item["id"].clone()).collect();
    assert!(
        ids.contains(&json!(20)) && ids.contains(&json!(21)),
        "{ids:?}"
    );
    assert!(items.iter().all(|item| item["error"]["code"] == BUSY_CODE));
    release.add_permits(8);
    for _ in 0..8 {
        let answer = h.recv().await;
        assert_eq!(answer["result"]["content"][0]["text"], "released");
    }
    h.finish().await;
}
/// Amplification probe: a ~1 MiB line of minimal `tools/call` items (the
/// reviewer's `amp n=28888` shape) is a batch far over `max_batch_items`,
/// so it answers ONE `-32600` object both on an idle leg and on a leg whose
/// permits are all held — the busy path never sees it. Output is a few
/// hundred bytes against ~1 MiB of input, and the session keeps serving.
/// MUT:admit-before-permits
#[tokio::test]
async fn a_megabyte_batch_of_calls_answers_one_refusal_idle_or_busy() {
    let mut items = String::from("[");
    let mut n = 0;
    while items.len() < 1024 * 1024 - 64 {
        if n > 0 {
            items.push(',');
        }
        items.push_str(&format!(r#"{{"method":"tools/call","id":{n}}}"#));
        n += 1;
    }
    items.push(']');
    assert!(
        items.len() < 1024 * 1024,
        "fixture must fit the default line cap"
    );
    let input_bytes = items.len();
    assert!(n > 28_000, "the probe shape: {n} items");

    // Idle leg (a wide pipe: the line is ~1 MiB).
    let (to_server, server_reads) = duplex(4 * 1024 * 1024);
    let (server_writes, from_server) = duplex(4 * 1024 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server(Arc::new(Semaphore::new(0))),
        server_reads,
        server_writes,
        StdioConfig::default(),
    ));
    let mut h = Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    };
    h.send(&items).await;
    let refusal = h.recv().await;
    assert!(refusal.is_object(), "one object, not an array: {refusal}");
    assert_eq!(refusal["error"]["code"], -32600);
    assert!(refusal["id"].is_null());
    assert!(
        refusal.to_string().len() < 1024,
        "{}",
        refusal.to_string().len()
    );
    h.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).await;
    assert_eq!(h.recv().await["result"], json!({}), "the session continues");
    h.finish().await;

    // Busy leg: all 8 permits held first.
    let release = Arc::new(Semaphore::new(0));
    let server = server(release.clone());
    let in_flight = server.handler().in_flight.clone();
    let (to_server, server_reads) = duplex(4 * 1024 * 1024);
    let (server_writes, from_server) = duplex(4 * 1024 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server,
        server_reads,
        server_writes,
        StdioConfig::default(),
    ));
    let mut h = Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    };
    for id in 1..=8 {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    timeout(Duration::from_secs(10), async {
        while in_flight.load(Ordering::SeqCst) < 8 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the 8 calls reach the handler");
    h.send(&items).await;
    let refusal = h.recv().await;
    assert!(refusal.is_object(), "one object, not an array: {refusal}");
    assert_eq!(refusal["error"]["code"], -32600, "not a busy answer");
    assert!(
        refusal.to_string().len() < 1024,
        "{} B for {input_bytes} B in",
        refusal.to_string().len()
    );
    release.add_permits(8);
    for _ in 0..8 {
        let answer = h.recv().await;
        assert_eq!(answer["result"]["content"][0]["text"], "released");
    }
    h.finish().await;
}

/// A 65-call batch over the call cap answers ONE `-32600` on a busy leg too,
/// and a 64-call batch (at the cap, over the 8 permits) answers one bounded
/// busy object instead of 64 per-item ones. MUT:admit-before-permits
#[tokio::test]
async fn over_cap_batches_answer_one_refusal_even_when_busy() {
    let release = Arc::new(Semaphore::new(0));
    let server = server(release.clone());
    let in_flight = server.handler().in_flight.clone();
    let (to_server, server_reads) = duplex(1024 * 1024);
    let (server_writes, from_server) = duplex(1024 * 1024);
    let task = tokio::spawn(run_stdio_on_with_config(
        server,
        server_reads,
        server_writes,
        StdioConfig::default(),
    ));
    let mut h = Harness {
        to_server,
        from_server: BufReader::new(from_server),
        task,
    };
    for id in 1..=8 {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    timeout(Duration::from_secs(10), async {
        while in_flight.load(Ordering::SeqCst) < 8 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the 8 calls reach the handler");
    let calls = |ids: std::ops::Range<u64>| {
        ids.map(|id| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"echo"}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",")
    };
    // 65 calls: over max_batch_calls → one -32600 (admission runs first).
    h.send(&format!("[{}]", calls(100..165))).await;
    let over = h.recv().await;
    assert!(over.is_object(), "{over}");
    assert_eq!(over["error"]["code"], -32600);
    // 64 calls: admitted, then all-or-nothing permits fail → one bounded
    // busy line (per-item array or its collapsed form), never 64 lines;
    // see MUT:admit-before-permits.
    h.send(&format!("[{}]", calls(200..264))).await;
    let busy = h.recv().await;
    assert!(
        busy.to_string().len() <= 64 * 1024,
        "{}",
        busy.to_string().len()
    );
    let codes = match busy.as_array() {
        Some(items) => items
            .iter()
            .map(|i| i["error"]["code"].clone())
            .collect::<Vec<_>>(),
        None => vec![busy["error"]["code"].clone()],
    };
    assert!(
        !codes.is_empty() && codes.iter().all(|c| *c == BUSY_CODE),
        "{codes:?}"
    );
    assert!(
        timeout(Duration::from_millis(300), h.recv_inner())
            .await
            .is_err(),
        "no further lines for the refused batch"
    );
    release.add_permits(8);
    for _ in 0..8 {
        let answer = h.recv().await;
        assert_eq!(answer["result"]["content"][0]["text"], "released");
    }
    h.finish().await;
}

/// All-or-nothing: a batch needing N permits is not admitted when only M < N
/// are free, and it takes none of them — the M free permits are still there
/// for M single calls afterwards. MUT:batch-item-charge
#[tokio::test]
async fn a_batch_short_of_permits_takes_none() {
    const N: usize = 4;
    const M: usize = 2;
    let config = StdioConfig {
        max_in_flight_calls: N,
        ..StdioConfig::default()
    };
    let release = Arc::new(Semaphore::new(0));
    let server = server(release.clone());
    let (to_server, server_reads) = duplex(1024 * 1024);
    let (server_writes, from_server) = duplex(1024 * 1024);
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
    // Hold N - M = 2 permits with single blocked calls.
    for id in 1..=N - M {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    // A batch of N calls: only M are free → refused whole, taking nothing.
    let batch: Vec<String> = (10..10 + N)
        .map(|id| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
            )
        })
        .collect();
    h.send(&format!("[{}]", batch.join(","))).await;
    let busy = h.recv().await;
    assert!(
        busy.is_array(),
        "the refused batch answers an array: {busy}"
    );
    assert_eq!(busy.as_array().unwrap().len(), N);
    // The M free permits are untouched: M single calls are admitted (they
    // take the last permits and block), a further one is refused busy.
    for id in 20..20 + M {
        h.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"slow"}}}}"#
        ))
        .await;
    }
    h.send(r#"{"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"slow"}}"#)
        .await;
    let refused = h.recv().await;
    assert_eq!(refused["id"], 99);
    assert_eq!(refused["error"]["code"], BUSY_CODE);
    release.add_permits(N);
    for _ in 0..N {
        let answer = h.recv().await;
        assert_eq!(
            answer["result"]["content"][0]["text"], "released",
            "{answer}"
        );
    }
    assert!(
        timeout(Duration::from_millis(300), h.recv_inner())
            .await
            .is_err(),
        "exactly N calls ran, nothing else"
    );
    h.finish().await;
}
