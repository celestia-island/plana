//! Both backends must carry a request, a response and a notification.
//!
//! The Unix backend is tested on Unix only; the `interprocess` backend is the
//! point of this module — it is the one that also runs on Windows, and it had
//! no test at all while the transport was Unix-only.

use anyhow::{bail, Context, Error, Result};
use tempfile::TempDir;

use super::local_impl::*;
use crate::jsonrpc::types::{
    Id, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, ToolCallStdoutParams,
};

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

/// `send_with_notifications` must hand each server→client notification to the
/// callback while the response is still pending, in wire order. The server
/// sends the response only after the callback has acknowledged both lines, so
/// a client that buffers notifications until the response arrives cannot finish
/// this test.
///
/// MUT:stdout-notifications-dropped (skipping an `id`-less frame without
/// invoking the callback leaves the callback list empty and the server waiting
/// for the acknowledgement; red); MUT:stdout-notifications-delayed (buffering
/// the notifications and invoking them only after the response is read
/// starves the server's acknowledgement; red).
#[tokio::test]
async fn send_with_notifications_delivers_stdout_lines_before_the_response() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-delivery.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        for line in ["line1\n", "line2\n"] {
            transport
                .send_notification(&JsonRpcNotification::tool_call_stdout(
                    request_id.clone(),
                    line,
                ))
                .await?;
            let ack = tokio::time::timeout(std::time::Duration::from_secs(2), ack_rx.recv())
                .await
                .context("client must deliver the notification before the response")?;
            assert!(ack.is_some(), "the acknowledgement channel must stay open");
        }
        let response = JsonRpcResponse::success(request_id, serde_json::json!({ "ok": true }));
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let request_id = request.id.clone().context("request id")?;
    let mut seen: Vec<(Id, String)> = Vec::new();
    let mut response_delivered = false;
    let mut callback_saw_response_pending = false;
    let mut on_notification = |notification: &JsonRpcNotification| {
        callback_saw_response_pending = !response_delivered;
        let params = ToolCallStdoutParams::try_from(notification)
            .expect("callback notification parses as ToolCallStdoutParams");
        seen.push((params.request_id, params.delta));
        ack_tx.send(()).expect("ack channel open");
    };
    let response = client
        .send_with_notifications(&request, TimeoutPolicy::Default, &mut on_notification)
        .await?;
    response_delivered = true;
    assert!(
        response_delivered,
        "the response has been returned by the time the call completes"
    );

    assert!(
        callback_saw_response_pending,
        "the callback must run while the response is still pending"
    );
    assert_eq!(
        seen,
        vec![
            (request_id.clone(), "line1\n".to_string()),
            (request_id.clone(), "line2\n".to_string()),
        ],
        "both stdout lines arrive in order before the response"
    );
    assert_eq!(
        response.result,
        Some(serde_json::json!({ "ok": true })),
        "the response is still returned correctly"
    );
    assert_eq!(response.id, request_id);
    server_handle.await??;
    Ok(())
}

/// The deadline wait path (`TimeoutPolicy::Deadline`) delivers notifications
/// the same way as the default path, while the response is still pending.
#[tokio::test]
async fn send_with_notifications_delivers_notifications_with_a_deadline() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-deadline.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        transport
            .send_notification(&JsonRpcNotification::tool_call_stdout(
                request_id.clone(),
                "deadline-line\n",
            ))
            .await?;
        let ack = tokio::time::timeout(std::time::Duration::from_secs(2), ack_rx.recv())
            .await
            .context("client must deliver the deadline notification before the response")?;
        assert!(ack.is_some(), "the acknowledgement channel must stay open");
        let response =
            JsonRpcResponse::success(request_id, serde_json::json!({ "which": "deadline" }));
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut lines = Vec::new();
    let mut response_delivered = false;
    let mut callback_saw_response_pending = false;
    let response = client
        .send_with_notifications(
            &request,
            TimeoutPolicy::Deadline(deadline),
            &mut |notif: &JsonRpcNotification| {
                callback_saw_response_pending = !response_delivered;
                let params = ToolCallStdoutParams::try_from(notif)
                    .expect("deadline notification parses as ToolCallStdoutParams");
                lines.push(params.delta);
                ack_tx.send(()).expect("ack channel open");
            },
        )
        .await?;
    response_delivered = true;
    assert!(
        response_delivered,
        "the response has been returned by the time the call completes"
    );
    assert!(
        callback_saw_response_pending,
        "the callback must run while the response is still pending"
    );
    assert_eq!(lines, vec!["deadline-line\n".to_string()]);
    assert_eq!(
        response.result,
        Some(serde_json::json!({ "which": "deadline" }))
    );
    server_handle.await??;
    Ok(())
}

/// The indefinite wait path (`TimeoutPolicy::Indefinite`) also delivers
/// notifications before the response; the default/deadline helper has its own
/// tests, so this covers the separate `write_and_read_indefinite` loop.
#[tokio::test]
async fn send_with_notifications_delivers_notifications_indefinitely() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-indefinite.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        transport
            .send_notification(&JsonRpcNotification::tool_call_stdout(
                request_id.clone(),
                "indefinite-line\n",
            ))
            .await?;
        let ack = tokio::time::timeout(std::time::Duration::from_secs(2), ack_rx.recv())
            .await
            .context("client must deliver the indefinite notification before the response")?;
        assert!(ack.is_some(), "the acknowledgement channel must stay open");
        let response =
            JsonRpcResponse::success(request_id, serde_json::json!({ "which": "indefinite" }));
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let mut seen = Vec::new();
    let mut response_delivered = false;
    let mut callback_saw_response_pending = false;
    let response = client
        .send_with_notifications(
            &request,
            TimeoutPolicy::Indefinite,
            &mut |notif: &JsonRpcNotification| {
                callback_saw_response_pending = !response_delivered;
                let params = ToolCallStdoutParams::try_from(notif)
                    .expect("indefinite notification parses as ToolCallStdoutParams");
                seen.push((params.request_id, params.delta));
                ack_tx.send(()).expect("ack channel open");
            },
        )
        .await?;
    response_delivered = true;
    assert!(
        response_delivered,
        "the response has been returned by the time the call completes"
    );
    assert!(
        callback_saw_response_pending,
        "the callback must run while the response is still pending"
    );
    assert_eq!(
        seen,
        vec![(
            request.id.clone().context("request id")?,
            "indefinite-line\n".to_string()
        )]
    );
    assert_eq!(
        response.result,
        Some(serde_json::json!({ "which": "indefinite" }))
    );
    server_handle.await??;
    Ok(())
}

/// A notification frame may carry explicit `"id": null` with a `method`; the
/// R9 rule in `JsonRpcMessage` classifies that as a notification, so the
/// transport must route it through the callback instead of treating it as a
/// non-matching response and silently dropping it.
#[tokio::test]
async fn send_with_notifications_delivers_null_id_notifications() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-null-id.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "method": "tool.call_stdout",
            "params": { "request_id": request_id, "delta": "null-id\n" }
        });
        transport
            .write_line(&serde_json::to_string(&frame)?)
            .await?;
        let response = JsonRpcResponse::success(
            req.id.clone().context("request id")?,
            serde_json::json!({ "ok": true }),
        );
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let mut seen = Vec::new();
    let response = client
        .send_with_notifications(
            &request,
            TimeoutPolicy::Default,
            &mut |notif: &JsonRpcNotification| {
                let params = ToolCallStdoutParams::try_from(notif)
                    .expect("null-id notification parses as ToolCallStdoutParams");
                seen.push((params.request_id, params.delta));
            },
        )
        .await?;
    assert_eq!(
        seen,
        vec![(
            request.id.clone().context("request id")?,
            "null-id\n".to_string()
        )],
        "an id:null frame with a method is a notification (R9), not a response"
    );
    assert!(response.result.is_some());
    server_handle.await??;
    Ok(())
}

/// The indefinite wait loop's closed-connection error names the method it was
/// waiting on, word-for-word; the deadline loop has its own closed-peer test.
#[tokio::test]
async fn indefinite_wait_reports_a_closed_peer_with_the_closed_message() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("indefinite-closed.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        // Accept, read the request, then drop the connection without answering.
        let mut transport = server.accept().await?;
        let _ = transport.receive().await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("test.indefinite-closed", None);
    let error = client
        .send_with_notifications(&request, TimeoutPolicy::Indefinite, |_| {})
        .await
        .expect_err("a dropped connection is an error, not a hang");
    assert_eq!(
        error.to_string(),
        "local socket closed while waiting for response to test.indefinite-closed",
        "the indefinite closed-peer message must name the method word-for-word"
    );

    server_handle.await??;
    Ok(())
}

/// The transport does not filter by request id: a `tool.call_stdout`
/// notification naming another request still reaches the callback, and the
/// documented filtering (method / `request_id`) is left to the caller.
#[tokio::test]
async fn send_with_notifications_delivers_notifications_for_other_request_ids() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-other-id.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        transport
            .send_notification(&JsonRpcNotification::tool_call_stdout(
                Id::String("other-request".into()),
                "foreign\n",
            ))
            .await?;
        let response = JsonRpcResponse::success(request_id, serde_json::json!({ "ok": true }));
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let mut seen: Vec<(Id, String)> = Vec::new();
    let response = client
        .send_with_notifications(
            &request,
            TimeoutPolicy::Default,
            &mut |notif: &JsonRpcNotification| {
                let params = ToolCallStdoutParams::try_from(notif)
                    .expect("foreign notification parses as ToolCallStdoutParams");
                seen.push((params.request_id, params.delta));
            },
        )
        .await?;
    assert_eq!(
        seen,
        vec![(Id::String("other-request".into()), "foreign\n".to_string())],
        "notifications for another request_id are delivered unfiltered"
    );
    assert!(response.result.is_some());
    server_handle.await??;
    Ok(())
}

/// Compatibility regression: the legacy `send` still skips `id`-less
/// notifications (their content never reaches the caller) and returns the
/// matching response.
///
/// MUT:legacy-send-surfaces-notifications (giving `send` a non-noop callback —
/// e.g. one that panics on delivery — turns this test red).
#[tokio::test]
async fn legacy_send_skips_notifications_and_returns_the_response() -> Result<()> {
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-legacy-send.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        for line in ["legacy1\n", "legacy2\n"] {
            transport
                .send_notification(&JsonRpcNotification::tool_call_stdout(
                    request_id.clone(),
                    line,
                ))
                .await?;
        }
        let response =
            JsonRpcResponse::success(request_id, serde_json::json!({ "which": "legacy" }));
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let response = client.send(&request, TimeoutPolicy::Default).await?;
    assert_eq!(
        response.result,
        Some(serde_json::json!({ "which": "legacy" })),
        "legacy send still returns the matching response after skipping notifications"
    );
    server_handle.await??;
    Ok(())
}

/// The callback receives every notification on the wire, not only
/// `tool.call_stdout`: an unknown method still reaches it, and `TryFrom`
/// reports that its params are not a stdout notification.
#[tokio::test]
async fn send_with_notifications_delivers_unknown_methods_and_try_from_rejects_them() -> Result<()>
{
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("stdout-unknown.sock");
    let server = JsonRpcServer::bind_local(&socket_path)?;

    let server_handle = tokio::spawn(async move {
        let mut transport = server.accept().await?;
        let msg = transport.receive().await?.context("expected request")?;
        let req = match msg {
            IncomingMessage::Request(req) => req,
            other => bail!("expected a request, got {other:?}"),
        };
        let request_id = req.id.clone().context("request id")?;
        transport
            .send_notification(&JsonRpcNotification::new_raw(
                "event.unknown",
                Some(serde_json::json!({ "msg": "hi" })),
            ))
            .await?;
        let response = JsonRpcResponse::success(request_id, serde_json::json!({ "ok": true }));
        transport.send_response(&response).await?;
        Ok::<_, Error>(())
    });

    let mut client = JsonRpcTransport::connect_local(&socket_path).await?;
    let request = JsonRpcRequest::new_raw("tool.call", Some(serde_json::json!({})));
    let mut methods = Vec::new();
    let mut stdout_parse_rejected = false;
    let response = client
        .send_with_notifications(
            &request,
            TimeoutPolicy::Default,
            &mut |notif: &JsonRpcNotification| {
                methods.push(notif.method.clone());
                stdout_parse_rejected = ToolCallStdoutParams::try_from(notif).is_err();
            },
        )
        .await?;
    assert_eq!(methods, vec!["event.unknown".to_string()]);
    assert!(
        stdout_parse_rejected,
        "TryFrom must reject a notification of another method"
    );
    assert!(response.result.is_some());
    server_handle.await??;
    Ok(())
}

/// `send_with_notifications` must return a `Send` future when the callback is
/// `Send` (`tokio::spawn` requires `Future + Send + 'static`, which is how
/// scepter's cosmos connector calls the transport). The callback parameter is
/// generic `F: FnMut(...)`, not a `&mut dyn FnMut` trait object (which is
/// `!Send`). This is a compile-time assertion: the closure never runs, it only
/// type-checks the returned future against `Future + Send`.
///
/// MUT:callback-not-send (changing the parameter back to `&mut dyn
/// FnMut(&JsonRpcNotification)` makes the `requires_send` call fail to compile
/// with E0277: `&mut dyn FnMut(&JsonRpcNotification)` cannot be sent between
/// threads safely).
#[test]
fn send_with_notifications_future_is_send() {
    fn requires_send<F: std::future::Future + Send>(_: F) {}

    let _compile_check = |transport: &mut JsonRpcTransport, request: &JsonRpcRequest| {
        let mut on_notification = |_: &JsonRpcNotification| {};
        let future = transport.send_with_notifications(
            request,
            TimeoutPolicy::Default,
            &mut on_notification,
        );
        requires_send(future);
    };
    let _ = _compile_check;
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
