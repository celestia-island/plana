//! One-shot HTTP POST fallback transport (`http://` only).
//!
//! Mirrors the degraded transport of the TS client: a single JSON-RPC
//! request object POSTed to the same path the WebSocket upgrades on, one
//! response object back. No connection reuse, no notifications. Intended
//! for probes and tooling; interactive consumers should use
//! [`crate::RpcClient`].

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use plana::jsonrpc::wire::Frame;
use plana::jsonrpc::{Id, JsonRpcResponse};

use crate::dialect::{
    EVENT_SUBSCRIBE_METHOD, EVENT_UNSUBSCRIBE_METHOD, NEGOTIATE_METHOD, OP_ATTACH_METHOD,
    OP_DETACH_METHOD,
};
use crate::RpcError;

/// The methods that only exist on a WebSocket connection.
///
/// Each of them needs connection state the POST transport does not have: a
/// subscription's fan-out lane, an op channel's attachment, or the handshake
/// slot a negotiate records into. The server refuses them too (`-32600`
/// `transport_unsupported`, or `method not found` for the handshake); refusing
/// here makes the boundary explicit and spends no round trip on a request that
/// cannot succeed.
const WS_ONLY_METHODS: [&str; 5] = [
    EVENT_SUBSCRIBE_METHOD,
    EVENT_UNSUBSCRIBE_METHOD,
    OP_ATTACH_METHOD,
    OP_DETACH_METHOD,
    NEGOTIATE_METHOD,
];

/// Refuse a WebSocket-only method on the one-shot POST transport.
fn reject_ws_only(method: &str) -> Result<(), RpcError> {
    if WS_ONLY_METHODS.contains(&method) {
        return Err(RpcError::Unsupported {
            method: method.to_string(),
            detail: "it needs a WebSocket connection; the HTTP transport carries plain calls only"
                .to_string(),
        });
    }
    Ok(())
}

/// POST one JSON-RPC request and return its `result`.
///
/// Application-level failures (a JSON-RPC `error` object) map to
/// [`RpcError::Rpc`]; transport-level problems map to
/// [`RpcError::Transport`]. A WebSocket-only method ([`WS_ONLY_METHODS`]) is
/// refused locally with [`RpcError::Unsupported`]. Only plaintext `http://`
/// URLs are supported in this release.
pub async fn post_rpc(
    url: &str,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, RpcError> {
    let response = post_rpc_raw(url, method, params, timeout).await?;
    match response.error {
        Some(err) => Err(err.into()),
        None => Ok(response.result.unwrap_or(serde_json::Value::Null)),
    }
}

/// Same as [`post_rpc`] but returns the whole response envelope.
pub async fn post_rpc_raw(
    url: &str,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<JsonRpcResponse, RpcError> {
    reject_ws_only(method)?;
    let (host, port, path) = parse_http_url(url)?;

    // The POST transport has no handshake, so it cannot know which shape the
    // server reads. It sends the wire-v1 shape: a `strict` server requires
    // `kind`, and `dual`/`legacy` servers parse it too (`parse_value` admits
    // kind frames in every mode; a legacy server simply answers in the legacy
    // shape, which the response reader accepts).
    let Id::String(id) = Id::new_uuid() else {
        unreachable!("new_uuid always builds a string id")
    };
    let request = Frame::call(id, method.to_string(), Some(params));
    let body = serde_json::to_string(&request).map_err(|e| RpcError::Transport(e.to_string()))?;

    let io = async {
        let mut stream = tokio::net::TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| RpcError::Transport(e.to_string()))?;

        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(|e| RpcError::Transport(e.to_string()))?;
        stream
            .write_all(body.as_bytes())
            .await
            .map_err(|e| RpcError::Transport(e.to_string()))?;

        // Read until the header terminator, then until Content-Length is
        // satisfied. Connection: close makes a short read the error signal.
        let mut raw: Vec<u8> = Vec::with_capacity(1024);
        let mut chunk = [0u8; 4096];
        loop {
            let header_end = find_header_end(&raw);
            if let Some(header_end) = header_end {
                let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
                let content_length = parse_content_length(&headers)
                    .ok_or_else(|| RpcError::Transport("response missing Content-Length".into()))?;
                if raw.len() >= header_end + 4 + content_length {
                    let body = raw[header_end + 4..header_end + 4 + content_length].to_vec();
                    return Ok((headers, body));
                }
            }
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| RpcError::Transport(e.to_string()))?;
            if n == 0 {
                return Err(RpcError::Transport("connection closed mid-response".into()));
            }
            raw.extend_from_slice(&chunk[..n]);
        }
    };

    let (headers, body) = tokio::time::timeout(timeout, io)
        .await
        .map_err(|_| RpcError::Timeout(timeout))??;

    let status = headers.lines().next().unwrap_or_default().to_string();
    if !status.contains("200") {
        return Err(RpcError::Transport(format!(
            "unexpected status line: {status}"
        )));
    }

    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| RpcError::Transport(format!("malformed response body: {e}")))?;
    serde_json::from_value::<JsonRpcResponse>(normalize_reply(value))
        .map_err(|e| RpcError::Transport(format!("malformed response body: {e}")))
}

/// Fold a kind `reply` into the response shape callers already read.
///
/// A wire-v1 acceptance carries its handle at the frame level
/// (`kind: "reply", op_id, expires_in`), while the legacy shape puts it in
/// `result`. The POST transport has no session to route a frame to, so it
/// presents both as `result`, which is what every existing caller expects.
fn normalize_reply(value: serde_json::Value) -> serde_json::Value {
    let is_kind_reply = value.get("kind").and_then(serde_json::Value::as_str) == Some("reply");
    if !is_kind_reply {
        return value;
    }
    let Some(op_id) = value.get("op_id").and_then(serde_json::Value::as_str) else {
        // A plain reply: only the envelope differs from the legacy shape.
        let mut folded = value.clone();
        if let Some(object) = folded.as_object_mut() {
            object.remove("kind");
        }
        return folded;
    };
    let mut result = serde_json::json!({ "op_id": op_id });
    for field in ["expires_in", "expires_at"] {
        if let Some(found) = value.get(field) {
            result[field] = found.clone();
        }
    }
    serde_json::json!({
        "jsonrpc": value.get("jsonrpc").cloned().unwrap_or(serde_json::Value::Null),
        "id": value.get("id").cloned().unwrap_or(serde_json::Value::Null),
        "result": result,
    })
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), RpcError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| RpcError::Transport("only http:// URLs are supported".into()))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|_| RpcError::Transport("invalid port".into()))?,
        ),
        None => (authority.to_string(), 80),
    };
    Ok((host, port, path))
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> Option<usize> {
    for line in headers.lines() {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                return value.trim().parse().ok();
            }
        }
    }
    None
}
