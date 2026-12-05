//! The gate's CLOSED direction, in a process that installs no configuration.
//!
//! Every unit test in `rpc_server::geo` shares one binary, and the armed
//! fixture there is a process-global `OnceLock` — once it installs, no test
//! in that binary can observe "nothing installed" again. This file is its
//! own process precisely so the default-OFF promise can be pinned through
//! the REAL production router and the REAL predicate: no store, no lookup
//! database, and `/geo/self` must answer a bare, readable 404.
//!
//! MUT:geo-self-gate-forced-open — forcing `is_enabled` to always-true turns
//! this test red (review-verified mutation: the record never observes the
//! closed state, so the endpoint would silently grow on every deployment).

#![cfg(feature = "rpc-server")]

use axum::body::Body;
use axum::http::StatusCode;
use tower::ServiceExt;

#[tokio::test]
async fn a_fresh_deployment_answers_a_bare_readable_404() {
    let app = plana::jsonrpc::rpc_axum_router(Default::default());
    let request = axum::http::Request::builder()
        .uri("/geo/self")
        .header("X-Forwarded-For", "203.0.113.7")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    // Readable, not opaque: the origin header is there so a browser shows
    // the 404 instead of a CORS failure...
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .expect("readable 404"),
        "*"
    );
    // ...and nothing else leaks: no cache directive, no credentials, no
    // body, no classification.
    assert!(response.headers().get("cache-control").is_none());
    assert!(response
        .headers()
        .get("access-control-allow-credentials")
        .is_none());
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert!(body.is_empty(), "404 body must be empty: {body:?}");
}
