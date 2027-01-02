use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use axum::body::Body;
use axum::http::header;
use axum::response::Response;

const MIME_MAP: &[(&str, &str)] = &[
    ("html", "text/html; charset=utf-8"),
    ("htm", "text/html; charset=utf-8"),
    ("css", "text/css; charset=utf-8"),
    ("js", "application/javascript; charset=utf-8"),
    ("mjs", "application/javascript; charset=utf-8"),
    ("json", "application/json; charset=utf-8"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("svg", "image/svg+xml"),
    ("ico", "image/x-icon"),
    ("webp", "image/webp"),
    ("glb", "model/gltf-binary"),
    ("wasm", "application/wasm"),
    ("woff2", "font/woff2"),
    ("woff", "font/woff"),
    ("ttf", "font/ttf"),
    ("txt", "text/plain; charset=utf-8"),
    ("xml", "application/xml"),
    ("webmanifest", "application/manifest+json"),
];

struct CachedFile {
    content: Vec<u8>,
    content_type: &'static str,
}

pub(crate) fn resolve_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    MIME_MAP
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|(_, ct)| *ct)
        .unwrap_or("application/octet-stream")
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

fn read_regular_file_within_root(canonical_root: &Path, full_path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(full_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if let Ok(canon) = fs::canonicalize(full_path) {
        if !canon.starts_with(canonical_root) {
            return None;
        }
        return fs::read(&canon).ok();
    }
    fs::read(full_path).ok()
}

pub struct Cache {
    canonical_root: PathBuf,
    files: RwLock<Option<HashMap<String, CachedFile>>>,
}

impl Cache {
    pub fn new(root: &Path) -> Self {
        let canonical_root = fs::canonicalize(root)
            .map(|p| canonicalize_or_clean(&p))
            .unwrap_or_else(|_| canonicalize_or_clean(root));
        let files = Self::scan(&canonical_root);
        tracing::info!(
            "[dev-server] cached {} files from {}",
            files.len(),
            root.display()
        );
        Self {
            canonical_root,
            files: RwLock::new(Some(files)),
        }
    }

    fn scan(root: &Path) -> HashMap<String, CachedFile> {
        let mut map = HashMap::new();
        let mut stack = vec![root.to_path_buf()];

        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    match fs::canonicalize(&path) {
                        Ok(canon) if canon.starts_with(root) => stack.push(canon),
                        Ok(_) => {
                            tracing::warn!(
                                "[dev-server] skipping symlinked dir outside root: {}",
                                path.display()
                            );
                        }
                        Err(_) => {
                            if canonicalize_or_clean(&path).starts_with(root) {
                                stack.push(path);
                            } else {
                                tracing::warn!(
                                    "[dev-server] skipping symlinked dir outside root: {}",
                                    path.display()
                                );
                            }
                        }
                    }
                } else if meta.is_file()
                    && let Ok(rel) = path.strip_prefix(root)
                    && let Some(content) = read_regular_file_within_root(root, &path)
                {
                    let key = rel.to_string_lossy().replace('\\', "/");
                    let content_type = resolve_mime(&path);
                    map.insert(
                        key,
                        CachedFile {
                            content,
                            content_type,
                        },
                    );
                }
            }
        }

        map
    }

    fn read_files(&self) -> RwLockReadGuard<'_, Option<HashMap<String, CachedFile>>> {
        self.files.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_files(&self) -> RwLockWriteGuard<'_, Option<HashMap<String, CachedFile>>> {
        self.files.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<Response> {
        let guard = self.read_files();
        let map = guard.as_ref()?;
        let file = map.get(key)?;
        Some(file.to_response())
    }

    pub fn invalidate(&self, key: &str) {
        let mut guard = self.write_files();
        if let Some(map) = guard.as_mut() {
            let path = Path::new(key);
            if path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                map.remove(key);
                return;
            }

            let full_path = self.canonical_root.join(path);
            if let Some(content) = read_regular_file_within_root(&self.canonical_root, &full_path) {
                let content_type = resolve_mime(path);
                map.insert(
                    key.to_string(),
                    CachedFile {
                        content,
                        content_type,
                    },
                );
            } else {
                map.remove(key);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn poison_lock_for_test(self: &Arc<Self>) {
        let cache = Arc::clone(self);
        let _ = std::thread::spawn(move || {
            let _guard = cache.files.write().unwrap();
            panic!("intentional poison");
        })
        .join();
    }
}

impl CachedFile {
    pub fn to_response(&self) -> Response {
        let mut resp = Response::new(Body::from(self.content.clone()));

        // Set cache headers: short cache in dev mode
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("public, max-age=1"),
        );
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(self.content_type),
        );

        resp
    }
}
