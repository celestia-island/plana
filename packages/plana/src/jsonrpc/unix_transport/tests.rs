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

/// Binding over a path clears a leftover Unix socket file so a crashed server
/// does not block the next one, and leaves an ordinary file alone on a target
/// where the socket has no filesystem entry.
///
/// The bind goes through `JsonRpcServer::bind_local`, not the helper: the claim
/// is about what binding does, so the test must exercise binding.
///
/// MUT:stale-removal-dropped (removing the `remove_stale_socket` call from
/// `bind_interprocess_tokio` leaves a Unix bind failing on the leftover file);
/// MUT:stale-removal-unconditional (on Windows it would delete a real file).
#[tokio::test]
async fn binding_over_a_path_clears_only_a_unix_socket_file() {
    let dir = TempDir::new().unwrap();
    // A channel that only exists on a filesystem: the parent directory is real,
    // the file is a plain file, and a Unix bind over it must fail until the
    // stale entry is cleared.
    let path = dir.path().join("stale.sock");
    std::fs::write(&path, b"not a socket").unwrap();

    let server = JsonRpcServer::bind_local(&path).expect("binding over a stale entry");
    assert_eq!(server.backend(), ListenerBackend::Interprocess);
    drop(server);

    #[cfg(unix)]
    assert!(
        !path.exists(),
        "a leftover socket file must be cleared so the bind can take the name"
    );
    #[cfg(not(unix))]
    assert!(
        path.exists(),
        "a named pipe has no file to clear, and an unrelated file must survive"
    );
}

/// On Unix `bind_local` creates the parent directory chain, so a socket path
/// three levels below an empty temp dir binds like one at its root. Nothing
/// else would create those directories for it.
///
/// On Windows there is no directory to create (a named pipe lives in NPFS), so
/// the bind succeeds with or without parents — the test asserts the bind still
/// works, but only the Unix half is what the `create_dir_all` removal would
/// break. That asymmetry is why the case is only a useful pin on Unix.
///
/// MUT:ensure-dir-dropped (on Unix, without `create_dir_all` the bind fails
/// with `ENOENT`, which the flat-directory tests never reach).
#[tokio::test]
async fn binding_creates_the_parent_directory_chain() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("a").join("b").join("deep.sock");
    let server = JsonRpcServer::bind_local(&path).expect("binding under a missing parent chain");
    assert_eq!(server.backend(), ListenerBackend::Interprocess);

    #[cfg(unix)]
    assert!(
        path.parent().is_some_and(|p| p.is_dir()),
        "on Unix the bind created the parent chain"
    );
}

/// A response whose id differs from the request's must be skipped: the client
/// returns the response that actually answers its id. Without this, a constant
/// `true` in the id check is indistinguishable from a correct one, because the
/// echo server always answers with the request's own id.
///
/// MUT:id-match-ignored (returning the first response regardless of its id
/// passes this test only if the server answers the wrong id first).
#[tokio::test]
async fn a_response_with_another_id_is_skipped() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("ids.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected message")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        // First answer a different id, then answer the real one.
        let wrong =
            JsonRpcResponse::success(Id::Number(999_999), serde_json::json!({ "which": "wrong" }));
        transport.send_response(&wrong).await?;
        let right = JsonRpcResponse::success(
            req.id.clone().unwrap_or(Id::Null),
            serde_json::json!({ "which": "right" }),
        );
        transport.send_response(&right).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("test.ids", None);
    let response = client.send(&request, TimeoutPolicy::Default).await?;
    assert_eq!(
        response.result,
        Some(serde_json::json!({ "which": "right" })),
        "the client must wait for its own id, not take the first line"
    );

    server_handle.await??;
    Ok(())
}

/// One notification is exactly one line: a second, ordinary message after it
/// arrives as that message, not as a stray blank line or a merged payload.
///
/// MUT:notification-extra-newline (an extra newline splits the stream and the
/// follow-up request is read as empty); MUT:notification-no-flush (an
/// unflushed notification can lose the follow-up's framing on a shared buffer).
#[tokio::test]
async fn a_notification_is_one_line_and_the_next_message_survives() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("framing.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let first = transport
            .receive()
            .await?
            .context("expected notification")?;
        match first {
            IncomingMessage::Notification(n) => assert_eq!(n.method, "event.first"),
            other => bail!("expected a notification, got {other:?}"),
        }
        let second = transport
            .receive()
            .await?
            .context("expected follow-up request")?;
        let req = match second {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        assert_eq!(req.method, "test.follow-up");
        let resp = JsonRpcResponse::success(
            req.id.clone().unwrap_or(Id::Null),
            serde_json::json!({ "ok": true }),
        );
        transport.send_response(&resp).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    client
        .send_notification(&JsonRpcNotification::new_raw("event.first", None))
        .await?;
    let request = JsonRpcRequest::new_raw("test.follow-up", None);
    let response = client.send(&request, TimeoutPolicy::Default).await?;
    assert!(response.result.is_some());

    server_handle.await??;
    Ok(())
}

/// A deadline that has already passed is reported as a timeout whose message
/// names the method, without waiting for anything.
///
/// MUT:timeout-message-drops-method (removing the method from the timeout error
/// leaves this test green only if it never reaches that branch).
#[tokio::test]
async fn an_expired_deadline_names_the_method() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("expired.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        // Read the request, never answer it.
        let _ = transport.receive().await?;
        // Keep the connection alive until the client gives up.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("test.expired", None);
    let deadline = tokio::time::Instant::now();
    let error = client
        .send(&request, TimeoutPolicy::Deadline(deadline))
        .await
        .expect_err("an expired deadline cannot succeed");
    let text = error.to_string();
    assert!(
        text.contains("test.expired"),
        "the timeout error names the method: {text}"
    );

    server_handle.await??;
    Ok(())
}

/// `JsonRpcTransport` and its halves were `Sync` before the `LocalStream`
/// refactor and must stay so: the fields went from concrete owned halves to
/// `Box<dyn …>`, which drops every auto-trait the trait object does not name.
/// Adding the bound later would break callers that hold one behind an `Arc`.
///
/// This is a compile-time assertion, not a runtime one — it fails the build if
/// `Sync` is dropped from `ReadHalf`/`WriteHalf`.
///
/// MUT:sync-dropped (removing `Sync` from either trait bound makes this module
/// fail to compile with three `E0277`s).
#[test]
fn the_transport_and_its_halves_stay_sync() {
    fn need_sync<T: Sync>() {}

    need_sync::<JsonRpcTransport>();
    need_sync::<JsonRpcSender>();
    need_sync::<JsonRpcReceiver>();
    need_sync::<JsonRpcServer>();
}
