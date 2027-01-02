//! Dev-mode static file server with hot-reload.
//!
//! Provides `DevFileServer` — a self-contained axum service that serves
//! files from a directory and watches for changes using `notify`.
//! When vite rebuilds the frontend, the next request automatically picks
//! up the new files. No process restart needed.

mod cache;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use notify::Watcher;

use cache::Cache;

pub struct DevFileServerConfig {
    pub root_dir: PathBuf,
    /// When true, unknown paths fall back to `index.html` (SPA mode).
    pub spa_fallback: bool,
}

pub struct DevFileServer {
    root: PathBuf,
    canonical_root: PathBuf,
    spa: bool,
    cache: Arc<Cache>,
}

impl DevFileServer {
    pub fn new(config: DevFileServerConfig) -> Self {
        let cache = Arc::new(Cache::new(&config.root_dir));
        let canonical_root = std::fs::canonicalize(&config.root_dir)
            .map(|p| strip_verbatim_prefix(&p))
            .unwrap_or_else(|_| canonicalize_or_clean(&config.root_dir));
        let s = Self {
            root: config.root_dir,
            canonical_root,
            spa: config.spa_fallback,
            cache,
        };
        s.spawn_watcher();
        s
    }

    fn spawn_watcher(&self) {
        let root = self.root.clone();
        let canonical_root = self.canonical_root.clone();
        let cache = self.cache.clone();

        std::thread::spawn(move || {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut watcher =
                notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                    if let Ok(e) = res {
                        let _ = tx.send(e);
                    }
                })
                .ok();

            if let Some(ref mut w) = watcher {
                let _ = w.watch(&root, notify::RecursiveMode::Recursive);
            }

            for event in rx {
                for path in &event.paths {
                    let rel = path
                        .strip_prefix(&root)
                        .ok()
                        .or_else(|| path.strip_prefix(&canonical_root).ok());
                    if let Some(rel) = rel {
                        let key = rel.to_string_lossy().replace('\\', "/");
                        if !key.is_empty() {
                            cache.invalidate(&key);
                        }
                    }
                }
            }
        });
    }

    pub fn into_router(self) -> Router {
        let cache = self.cache.clone();
        let spa = self.spa;

        Router::new().fallback(axum::routing::any(move |req: Request<Body>| {
            let cache = cache.clone();
            async move {
                let path = req.uri().path().trim_start_matches('/');
                serve_file(&cache, path, spa).await
            }
        }))
    }
}

async fn serve_file(cache: &Cache, path: &str, spa: bool) -> Response {
    let Some(key) = normalize_request_path(path) else {
        let mut resp = Response::new(Body::from("Not Found"));
        *resp.status_mut() = StatusCode::NOT_FOUND;
        return resp;
    };

    if let Some(resp) = cache.get(key) {
        return resp;
    }

    // Try with trailing index.html for directory paths
    let index_key = format!("{}/index.html", key.trim_end_matches('/'));
    if let Some(resp) = cache.get(&index_key) {
        return resp;
    }

    // SPA fallback — serve index.html for unknown paths that look like routes
    if spa
        && !path.contains('.')
        && let Some(resp) = cache.get("index.html")
    {
        return resp;
    }

    let mut resp = Response::new(Body::from("Not Found"));
    *resp.status_mut() = StatusCode::NOT_FOUND;
    resp
}

fn normalize_request_path(raw_path: &str) -> Option<&str> {
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some("index.html");
    }
    if trimmed.contains('\\') || trimmed.contains('\0') {
        return None;
    }
    for segment in trimmed.split('/') {
        if segment == ".." || segment.contains(':') {
            return None;
        }
    }
    let p = Path::new(trimmed);
    if p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return None;
    }
    Some(trimmed)
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn canonicalize_or_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use std::fs;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("plana-dev-server-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn strip_prefix_owned(path: &Path) -> PathBuf {
        strip_verbatim_prefix(path)
    }

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("future unexpectedly yielded Pending"),
        }
    }

    fn call_serve(cache: &Cache, uri: &str, spa: bool) -> (StatusCode, String, Vec<u8>) {
        let path = uri.trim_start_matches('/');
        let resp = block_on_ready(serve_file(cache, path, spa));
        let status = resp.status();
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = block_on_ready(axum::body::to_bytes(resp.into_body(), 1024 * 1024))
            .unwrap()
            .to_vec();
        (status, ct, bytes)
    }

    #[test]
    fn scan_and_invalidate_handle_uppercase_and_mixed_case_extensions() {
        let dir = TestDir::new();
        let root = strip_prefix_owned(&dir.path);
        write_file(&root, "app.JS", b"console.log(1);");
        write_file(&root, "index.HTML", b"<h1>hi</h1>");
        write_file(&root, "style.Css", b"body{}");
        write_file(&root, "logo.PNG", b"\x89PNG");
        write_file(&root, "page.HTM", b"<p>htm</p>");

        let cache = Cache::new(&root);
        for (uri, expected_ct) in [
            ("/app.JS", "application/javascript; charset=utf-8"),
            ("/index.HTML", "text/html; charset=utf-8"),
            ("/style.Css", "text/css; charset=utf-8"),
            ("/logo.PNG", "image/png"),
            ("/page.HTM", "text/html; charset=utf-8"),
        ] {
            let (status, ct, _) = call_serve(&cache, uri, false);
            assert_eq!(status, StatusCode::OK, "uri {uri}");
            assert_eq!(ct, expected_ct, "uri {uri}");
        }

        // Invalidate newly added uppercase extension file
        write_file(&root, "NEW.SVG", b"<svg/>");
        cache.invalidate("NEW.SVG");
        let (status, ct, _) = call_serve(&cache, "/NEW.SVG", false);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ct, "image/svg+xml");
    }

    #[test]
    fn path_traversal_attempts_are_rejected_with_404() {
        let parent = TestDir::new();
        fs::write(parent.path.join("secret.txt"), b"top-secret").unwrap();
        let root = parent.path.join("dist");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "index.html", b"ok");
        let cache = Cache::new(&root);

        for uri in [
            "/../secret.txt",
            "/..%2fsecret.txt",
            "/a/../../secret.txt",
            "/./../secret.txt",
            "/%2e%2e/secret.txt",
            "/..\\secret.txt",
            "/a/..",
            "/C:/Windows/win.ini",
        ] {
            let (status, _, body) = call_serve(&cache, uri, false);
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "traversal URI {uri} must return 404, got {status}"
            );
            assert_ne!(
                body, b"top-secret",
                "traversal URI {uri} must never leak parent file"
            );
        }
    }

    #[test]
    fn parent_dir_key_in_cache_invalidate_never_reads_outside_root() {
        let parent = TestDir::new();
        fs::write(parent.path.join("secret.txt"), b"top-secret").unwrap();
        let root = parent.path.join("dist");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "index.html", b"ok");

        let cache = Cache::new(&root);
        cache.invalidate("../secret.txt");
        let (status, _, body) = call_serve(&cache, "/../secret.txt", false);
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(body, b"top-secret");

        cache.invalidate("..\\secret.txt");
        let (status, _, body) = call_serve(&cache, "/../secret.txt", false);
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(body, b"top-secret");
    }

    #[test]
    fn symlink_escaping_root_is_not_cached_or_served() {
        let outside = TestDir::new();
        let secret = outside.path.join("outside.txt");
        fs::write(&secret, b"outside-secret").unwrap();

        let dir = TestDir::new();
        let root = strip_prefix_owned(&dir.path);
        let link_path = root.join("leak.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, &link_path).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&secret, &link_path).unwrap();

        let cache = Cache::new(&root);
        let (status, _, body) = call_serve(&cache, "/leak.txt", false);
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(body, b"outside-secret");

        cache.invalidate("leak.txt");
        let (status, _, body) = call_serve(&cache, "/leak.txt", false);
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(body, b"outside-secret");
    }

    #[test]
    fn spa_fallback_serves_index_for_routes_and_404_for_missing_assets() {
        let dir = TestDir::new();
        let root = strip_prefix_owned(&dir.path);
        write_file(&root, "index.html", b"<html>spa</html>");
        write_file(&root, "assets/main.js", b"export {};");

        let cache = Cache::new(&root);
        let (status, _, body) = call_serve(&cache, "/dashboard/settings", true);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"<html>spa</html>");

        let (status, _, _) = call_serve(&cache, "/missing.js", true);
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn directory_index_and_hot_reload_invalidation() {
        let dir = TestDir::new();
        let root = strip_prefix_owned(&dir.path);
        write_file(&root, "sub/index.html", b"sub-index");

        let cache = Cache::new(&root);
        let (status, _, body) = call_serve(&cache, "/sub", false);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"sub-index");

        // Delete file and invalidate -> 404
        fs::remove_file(root.join("sub/index.html")).unwrap();
        cache.invalidate("sub/index.html");
        let (status, _, _) = call_serve(&cache, "/sub/index.html", false);
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Re-add file and invalidate -> 200 with new content
        write_file(&root, "sub/index.html", b"sub-updated");
        cache.invalidate("sub/index.html");
        let (status, _, body) = call_serve(&cache, "/sub/index.html", false);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"sub-updated");
    }

    #[test]
    fn normalize_request_path_rejects_traversal_and_backslashes() {
        assert_eq!(normalize_request_path(""), Some("index.html"));
        assert_eq!(normalize_request_path("/"), Some("index.html"));
        assert_eq!(
            normalize_request_path("/assets/app.js"),
            Some("assets/app.js")
        );
        assert_eq!(normalize_request_path("///a/b"), Some("a/b"));
        assert_eq!(normalize_request_path("/../etc/passwd"), None);
        assert_eq!(normalize_request_path("/a/../../b"), None);
        assert_eq!(normalize_request_path("/a/.."), None);
        assert_eq!(normalize_request_path("/a\\b"), None);
        assert_eq!(normalize_request_path("/C:/Windows"), None);
        assert_eq!(normalize_request_path("/a\0b"), None);
    }

    #[test]
    fn rwlock_poison_recovery_works() {
        let dir = TestDir::new();
        write_file(&dir.path, "index.html", b"hello");
        let cache = Arc::new(Cache::new(&dir.path));
        cache.poison_lock_for_test();
        assert!(cache.get("index.html").is_some());
        cache.invalidate("index.html");
        assert!(cache.get("index.html").is_some());
    }

    #[test]
    fn watcher_picks_up_file_changes_without_restart() {
        let dir = TestDir::new();
        let root = dir.path.clone();
        write_file(&root, "index.html", b"v1");

        let server = DevFileServer::new(DevFileServerConfig {
            root_dir: root.clone(),
            spa_fallback: false,
        });
        let cache = server.cache.clone();

        let (status, _, body) = call_serve(&cache, "/index.html", false);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"v1");

        // Ensure the notify watcher thread has registered its inotify watch
        // before mutating the file (avoids a startup race on fast CPUs).
        std::thread::sleep(Duration::from_millis(120));

        write_file(&root, "index.html", b"v2");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(resp) = cache.get("index.html") {
                let bytes = block_on_ready(axum::body::to_bytes(resp.into_body(), 1024)).unwrap();
                if bytes.as_ref() == b"v2" {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "watcher did not pick up updated index.html in time"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn dev_file_server_builds_router() {
        let dir = TestDir::new();
        write_file(&dir.path, "index.html", b"ok");
        let server = DevFileServer::new(DevFileServerConfig {
            root_dir: dir.path.clone(),
            spa_fallback: true,
        });
        let _router: axum::Router = server.into_router();
    }
}
