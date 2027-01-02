//! Compile-time static asset embedding with axum serving.
//!
//! ## Quick start
//!
//! ```ignore
//! use include_dir::include_dir;
//! use plana_assets::AssetServer;
//!
//! static WEBUI: include_dir::Dir<'static> = include_dir!("dist/webui");
//!
//! let app = Router::new()
//!     .merge(AssetServer::new(&WEBUI).with_spa_fallback().into_router());
//! ```
//!
//! - `GET /`            → `dist/webui/index.html`
//! - `GET /assets/x.js` → `dist/webui/assets/x.js`
//! - `GET /app`         → `dist/webui/index.html` (SPA fallback)

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path as AxumPath, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use include_dir::Dir;

const INDEX_HTML: &str = "index.html";
const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";

/// An axum-compatible static file server backed by an embedded directory.
pub struct AssetServer {
    root: &'static Dir<'static>,
    spa_fallback: bool,
    cache_control: Option<HeaderValue>,
}

impl AssetServer {
    /// Create a new server for the given embedded directory tree.
    pub fn new(root: &'static Dir<'static>) -> Self {
        Self {
            root,
            spa_fallback: false,
            cache_control: None,
        }
    }

    /// Serve `index.html` for any path that does not match a real file.
    pub fn with_spa_fallback(mut self) -> Self {
        self.spa_fallback = true;
        self
    }

    /// Set a `Cache-Control` header value for all responses (e.g. `"no-store"`).
    ///
    /// Non-ASCII / control characters (such as CR/LF) are rejected and fall back
    /// to `no-store` so header injection is impossible and router construction
    /// never panics.
    pub fn with_cache_control(mut self, value: &str) -> Self {
        let parsed =
            HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static("no-store"));
        self.cache_control = Some(parsed);
        self
    }

    /// Convert into an axum [`Router`] that handles `/` and `/{*path}`.
    pub fn into_router(self) -> Router {
        let state = Arc::new(self);
        Router::new()
            .route("/", get(root_handler))
            .route("/{*path}", get(path_handler))
            .with_state(state)
    }
}

/// Content-type for a file path (extension matched ASCII case-insensitively).
fn mime_for(path: &str) -> &'static str {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => HTML_CONTENT_TYPE,
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "glb" => "model/gltf-binary",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "webmanifest" => "application/manifest+json",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

/// Whether a request path carries a traversal, backslash, NUL, or drive prefix.
fn has_forbidden_segment(path: &str) -> bool {
    path.contains('\\')
        || path.contains('\0')
        || path
            .split('/')
            .any(|segment| segment == ".." || segment.contains(':'))
}

/// Whether a missing path should fall back to `index.html` in SPA mode.
///
/// - Traversal / malformed paths (`..`, backslashes, drive prefixes) never fall back.
/// - Asset paths under `assets/` or `/api/` routes never fall back, even when
///   the missing segment has no file extension.
/// - Paths containing a dot (versioned routes like `/v1.0/settings` excluded only
///   when they have a known asset file extension, or ordinary missing file paths
///   with a dot in the final segment) stay 404 unless the path looks like a route.
fn should_spa_fallback(path: &str) -> bool {
    let normalized = path.trim_matches('/');
    if normalized.is_empty() || has_forbidden_segment(normalized) {
        return false;
    }
    if normalized == "api"
        || normalized.starts_with("api/")
        || normalized == "assets"
        || normalized.starts_with("assets/")
    {
        return false;
    }
    let last_segment = normalized.rsplit('/').next().unwrap_or(normalized);
    !last_segment.contains('.')
}

fn insert_headers(
    resp: &mut Response,
    content_type: &'static str,
    cache_control: Option<&HeaderValue>,
) {
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(cc) = cache_control {
        resp.headers_mut().insert(header::CACHE_CONTROL, cc.clone());
    }
}

fn serve_file(
    dir: &'static Dir<'static>,
    path: &str,
    cache_control: Option<&HeaderValue>,
) -> Option<Response> {
    let normalized = path.trim_matches('/');
    if normalized.is_empty() || has_forbidden_segment(normalized) {
        return None;
    }
    let file = dir
        .get_file(normalized)
        .or_else(|| dir.get_file(format!("{normalized}/{INDEX_HTML}")))?;
    let ct = mime_for(file.path().to_str().unwrap_or(normalized));
    let mut resp = Response::new(Body::from(file.contents().to_vec()));
    insert_headers(&mut resp, ct, cache_control);
    Some(resp)
}

fn serve_index(
    dir: &'static Dir<'static>,
    cache_control: Option<&HeaderValue>,
) -> Option<Response> {
    let file = dir.get_file(INDEX_HTML)?;
    let mut resp = Response::new(Body::from(file.contents().to_vec()));
    insert_headers(&mut resp, HTML_CONTENT_TYPE, cache_control);
    Some(resp)
}

async fn root_handler(State(state): State<Arc<AssetServer>>) -> Response {
    serve_index(state.root, state.cache_control.as_ref())
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "index.html not found").into_response())
}

async fn path_handler(
    State(state): State<Arc<AssetServer>>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let cache_control = state.cache_control.as_ref();
    if let Some(resp) = serve_file(state.root, &path, cache_control) {
        return resp;
    }
    if state.spa_fallback
        && should_spa_fallback(&path)
        && let Some(resp) = serve_index(state.root, cache_control)
    {
        return resp;
    }
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use include_dir::Dir;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("future unexpectedly yielded Pending"),
        }
    }

    fn embedded_fixture() -> &'static Dir<'static> {
        static FIXTURE: Dir<'static> =
            include_dir::include_dir!("$CARGO_MANIFEST_DIR/test_fixture");
        &FIXTURE
    }

    fn get_resp(server: AssetServer, uri: &str) -> Response {
        let state = Arc::new(server);
        if uri == "/" {
            block_on_ready(root_handler(State(state)))
        } else {
            let path = uri.trim_start_matches('/').to_string();
            block_on_ready(path_handler(State(state), AxumPath(path)))
        }
    }

    async fn body_bytes(resp: Response) -> Vec<u8> {
        block_on_ready(axum::body::to_bytes(resp.into_body(), 1024 * 1024))
            .unwrap()
            .to_vec()
    }

    #[test]
    fn mime_for_handles_all_known_extensions_and_case_folding() {
        assert_eq!(mime_for("index.html"), HTML_CONTENT_TYPE);
        assert_eq!(mime_for("INDEX.HTML"), HTML_CONTENT_TYPE);
        assert_eq!(mime_for("legacy.HtM"), HTML_CONTENT_TYPE);
        assert_eq!(mime_for("app.css"), "text/css");
        assert_eq!(mime_for("app.CSS"), "text/css");
        assert_eq!(mime_for("app.js"), "text/javascript");
        assert_eq!(mime_for("app.MJS"), "text/javascript");
        assert_eq!(mime_for("data.json"), "application/json");
        assert_eq!(mime_for("logo.PNG"), "image/png");
        assert_eq!(mime_for("photo.JPG"), "image/jpeg");
        assert_eq!(mime_for("photo.JPEG"), "image/jpeg");
        assert_eq!(mime_for("anim.gif"), "image/gif");
        assert_eq!(mime_for("icon.SVG"), "image/svg+xml");
        assert_eq!(mime_for("favicon.ico"), "image/x-icon");
        assert_eq!(mime_for("hero.webp"), "image/webp");
        assert_eq!(mime_for("model.GLB"), "model/gltf-binary");
        assert_eq!(mime_for("font.woff"), "font/woff");
        assert_eq!(mime_for("font.WOFF2"), "font/woff2");
        assert_eq!(mime_for("font.ttf"), "font/ttf");
        assert_eq!(mime_for("mod.WASM"), "application/wasm");
        assert_eq!(mime_for("robots.txt"), "text/plain");
        assert_eq!(mime_for("feed.xml"), "application/xml");
        assert_eq!(mime_for("site.webmanifest"), "application/manifest+json");
        assert_eq!(mime_for("doc.pdf"), "application/pdf");
        assert_eq!(mime_for("archive.zip"), "application/zip");
        assert_eq!(mime_for("clip.mp4"), "video/mp4");
        assert_eq!(mime_for("clip.webm"), "video/webm");
        assert_eq!(mime_for("unknown.xyz"), "application/octet-stream");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }

    #[test]
    fn with_cache_control_parses_valid_and_falls_back_on_header_injection() {
        let valid = AssetServer::new(embedded_fixture()).with_cache_control("public, max-age=60");
        assert_eq!(
            valid.cache_control.as_ref().unwrap(),
            &HeaderValue::from_static("public, max-age=60")
        );

        let injected =
            AssetServer::new(embedded_fixture()).with_cache_control("public\r\nX-Evil: 1");
        assert_eq!(
            injected.cache_control.as_ref().unwrap(),
            &HeaderValue::from_static("no-store")
        );
    }

    #[test]
    fn root_serves_index_html_with_headers_and_404_when_missing() {
        static EMPTY: Dir<'static> =
            include_dir::include_dir!("$CARGO_MANIFEST_DIR/test_fixture/no_index_root");
        let empty: &'static Dir<'static> = &EMPTY;
        let missing = get_resp(AssetServer::new(empty), "/");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let server = AssetServer::new(embedded_fixture()).with_cache_control("no-cache");
        let resp = get_resp(server, "/");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            HTML_CONTENT_TYPE
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let body = block_on_ready(body_bytes(resp));
        assert_eq!(body, b"<!doctype html><title>fixture</title>\n");
    }

    #[test]
    fn exact_file_serves_resolved_mime_and_cache_control() {
        let server = AssetServer::new(embedded_fixture()).with_cache_control("max-age=3600");
        let resp = get_resp(server, "/APP.JS");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "max-age=3600"
        );
        let txt = get_resp(AssetServer::new(embedded_fixture()), "/notes.txt");
        assert_eq!(txt.status(), StatusCode::OK);
        assert_eq!(
            txt.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        assert_eq!(block_on_ready(body_bytes(txt)), b"body-content\n");
    }

    #[test]
    fn directory_path_resolves_nested_index_html() {
        let resp = get_resp(AssetServer::new(embedded_fixture()), "/sub");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            HTML_CONTENT_TYPE
        );
        let body = block_on_ready(axum::body::to_bytes(resp.into_body(), 1024)).unwrap();
        assert!(
            body.as_ref()
                .starts_with(b"<!doctype html><title>sub</title>")
        );
        let nested = get_resp(AssetServer::new(embedded_fixture()), "/sub/APP.JS"); // nested
        assert_eq!(nested.status(), StatusCode::OK);
        assert_eq!(
            nested.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript"
        );
    }

    #[test]
    fn traversal_paths_never_fallback_to_spa_index() {
        let server = AssetServer::new(embedded_fixture()).with_spa_fallback();
        for bad in [
            "/../secret",
            "/a/../../etc/passwd",
            "/..\\secret",
            "/C:/Windows/win.ini",
            "/api/v1/missing",
            "/api",
            "/assets/missing",
            "/assets/sub/missing",
        ] {
            let resp = get_resp(
                AssetServer::new(embedded_fixture()).with_spa_fallback(),
                bad,
            );
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "path {bad} must return 404 even with spa_fallback=true"
            );
        }
        // Direct serve_file also refuses traversal
        assert!(serve_file(server.root, "../lib.rs", None).is_none());
        assert!(serve_file(server.root, "a\\lib.rs", None).is_none());
    }

    #[test]
    fn spa_fallback_serves_index_for_routes_and_404_for_missing_files() {
        let route = get_resp(
            AssetServer::new(embedded_fixture()).with_spa_fallback(),
            "/dashboard/settings",
        );
        assert_eq!(route.status(), StatusCode::OK);
        assert_eq!(
            route.headers().get(header::CONTENT_TYPE).unwrap(),
            HTML_CONTENT_TYPE
        );

        let missing_asset = get_resp(
            AssetServer::new(embedded_fixture()).with_spa_fallback(),
            "/missing.js",
        );
        assert_eq!(missing_asset.status(), StatusCode::NOT_FOUND);

        let no_spa = get_resp(AssetServer::new(embedded_fixture()), "/dashboard/settings");
        assert_eq!(no_spa.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn should_spa_fallback_rules() {
        assert!(should_spa_fallback("dashboard"));
        assert!(should_spa_fallback("v1.0/settings"));
        assert!(!should_spa_fallback(""));
        assert!(!should_spa_fallback("/"));
        assert!(!should_spa_fallback("missing.js"));
        assert!(!should_spa_fallback("assets/chunk"));
        assert!(!should_spa_fallback("api/users"));
        assert!(!should_spa_fallback("api"));
        assert!(!should_spa_fallback("../secret"));
    }

    #[test]
    fn into_router_registers_root_and_wildcard_routes() {
        let _router: Router = AssetServer::new(embedded_fixture())
            .with_spa_fallback()
            .with_cache_control("no-store")
            .into_router();
    }
}
