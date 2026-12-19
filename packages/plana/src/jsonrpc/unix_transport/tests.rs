//! Both backends must carry a request, a response and a notification.
//!
//! The Unix backend is tested on Unix only; the `interprocess` backend is the
//! point of this module — it is the one that also runs on Windows, and it had
//! no test at all while the transport was Unix-only.

use anyhow::{bail, Context, Error, Result};
use tempfile::TempDir;

use super::local_impl::*;
use crate::jsonrpc::types::{Id, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};

/// The backend that works on every target is the one under test here.
///
/// MUT:local-socket-bind-ignored (a `bind_local` that falls back to the Unix
/// path leaves this red on Windows and hides the pipe behind a socket path).
#[tokio::test]
async fn interprocess_backend_carries_a_request_and_a_response() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("echo.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;
    assert_eq!(
        server.backend(),
        ListenerBackend::Interprocess,
        "bind_local must listen on the interprocess backend, not fall back to the Unix socket"
    );

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected message")?;
        if let IncomingMessage::Request(req) = msg {
            let resp = JsonRpcResponse::success(
                req.id.clone().unwrap_or(Id::Null),
                serde_json::json!({ "echo": &req.method }),
            );
            transport.send_response(&resp).await?;
        }
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("test.echo", Some(serde_json::json!({ "data": 42 })));
    let response = client.send(&request, TimeoutPolicy::Default).await?;

    assert!(response.result.is_some(), "the response carries a result");
    assert!(response.error.is_none(), "and no error");

    server_handle.await??;
    Ok(())
}

#[tokio::test]
async fn interprocess_backend_carries_a_notification() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("notif.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected message")?;
        match msg {
            IncomingMessage::Notification(notif) => assert_eq!(notif.method, "event.test"),
            IncomingMessage::Request(req) => assert_eq!(req.method, "event.test"),
            other => bail!("expected request or notification, got {other:?}"),
        }
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let notif =
        JsonRpcNotification::new_raw("event.test", Some(serde_json::json!({ "msg": "hello" })));
    client.send_notification(&notif).await?;

    server_handle.await??;
    Ok(())
}

/// The same two round trips over the Unix-domain socket, where it exists. The
/// point is that both backends produce the same behaviour from one shared
/// implementation.
#[cfg(unix)]
#[tokio::test]
async fn unix_backend_carries_a_request_and_a_response() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("echo-unix.sock");
    let server = JsonRpcServer::bind(&socket_path).await?;
    assert!(socket_path.exists(), "the socket file is there");

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected message")?;
        if let IncomingMessage::Request(req) = msg {
            let resp = JsonRpcResponse::success(
                req.id.clone().unwrap_or(Id::Null),
                serde_json::json!({ "echo": &req.method }),
            );
            transport.send_response(&resp).await?;
        }
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("test.echo", Some(serde_json::json!({ "data": 42 })));
    let response = client.send(&request, TimeoutPolicy::Default).await?;
    assert!(response.result.is_some());
    assert!(response.error.is_none());

    server_handle.await??;
    Ok(())
}

/// A closed peer is reported as a closed peer, not as a hang or a parse error:
/// the call returns an error naming the method.
#[tokio::test]
async fn a_closed_peer_reports_the_method_it_was_waiting_on() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("closed.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        // Accept, then drop the connection without answering.
        let _transport = server.accept().await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("test.no-answer", None);
    let outcome = client.send(&request, TimeoutPolicy::Default).await;

    let error = outcome.expect_err("a dropped connection is an error, not a hang");
    let text = error.to_string();
    assert!(
        text.contains("test.no-answer"),
        "the error names the method: {text}"
    );

    server_handle.await??;
    Ok(())
}

/// A stale Unix socket file is cleared before binding so a crashed server does
/// not block the next one. A named pipe has no such file, and on Windows the
/// same path may be an unrelated file: binding must not delete it.
///
/// MUT:stale-removal-unconditional (removing the `cfg(unix)` gate would delete
/// a real file on Windows that happens to share the socket path).
#[test]
fn binding_over_a_path_clears_only_a_unix_socket_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stale.sock");
    std::fs::write(&path, b"not a socket").unwrap();
    assert!(path.exists());

    #[cfg(unix)]
    {
        crate::jsonrpc::unix_socket::platform::remove_stale_socket(&path);
        assert!(
            !path.exists(),
            "a leftover socket file must be cleared on Unix"
        );
    }
    #[cfg(not(unix))]
    {
        crate::jsonrpc::unix_socket::platform::remove_stale_socket(&path);
        assert!(
            path.exists(),
            "a named pipe has no file to clear, and an unrelated file must survive"
        );
    }
}
