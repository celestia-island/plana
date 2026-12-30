use anyhow::{Context, Result};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use interprocess::local_socket::traits::tokio::Stream as TokioLocalStreamTrait;
#[cfg(unix)]
use interprocess::local_socket::GenericFilePath;
#[cfg(not(unix))]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::{prelude::*, ListenerOptions, Stream as LocalSocketStream};
pub use interprocess::local_socket::{
    traits::Listener as InterprocessAccept, Listener as InterprocessListener,
    ListenerNonblockingMode, Stream as InterprocessStream,
};
#[cfg(unix)]
use tracing::warn;
use tracing::{debug, info};

const SOCKET_PERMS: u32 = 0o777;

/// Convert a socket path into a local-socket name for this platform.
///
/// On Unix a local socket **is** a filesystem path, so the path is used as-is.
///
/// On Windows a local socket is a **named pipe**, which lives in NPFS, not on a
/// filesystem. `GenericFilePath` refuses anything that is not already
/// `\\HOSTNAME\pipe\NAME`: `NamedPipe::map` returns `Unsupported: not a named
/// pipe path` otherwise, so a filesystem-looking path such as
/// `/run/entelecheia/x.sock` can never be mapped with it.
///
/// The pipe name is derived from **the whole path**, not just its file name:
/// two sockets that differ only in their directory (`/run/a/x.sock` and
/// `/run/b/x.sock`) are distinct sockets on Unix and must stay distinct here,
/// or two instances sharing a constant leaf name would race for one pipe. The
/// leaf is kept for readability and an eight-hex digest of the full path is
/// appended to keep them apart. `GenericNamespaced` prepends `\\.\pipe\`.
pub(crate) fn socket_name(path: &Path) -> Result<interprocess::local_socket::Name<'_>> {
    #[cfg(unix)]
    {
        path.to_fs_name::<GenericFilePath>()
            .with_context(|| format!("failed to convert path to socket name: {}", path.display()))
    }

    #[cfg(not(unix))]
    {
        use sha2::{Digest, Sha256};

        let leaf = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("socket path has no file name: {}", path.display()))?;

        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        let mut tag = String::with_capacity(8);
        for byte in &digest[..4] {
            use std::fmt::Write as _;
            let _ = write!(tag, "{byte:02x}");
        }

        let leaf = leaf.to_string_lossy();
        let pipe = format!("{leaf}-{tag}");

        pipe.to_ns_name::<GenericNamespaced>()
            .with_context(|| format!("failed to convert path to pipe name: {}", path.display()))
    }
}
/// Prepare the directory a Unix-domain socket will live in.
///
/// A named pipe lives in NPFS, not on a filesystem, so there is no directory to
/// create on Windows — and the workspace's socket paths are Unix-shaped
/// (`/run/entelecheia/…`), which on Windows would only create a stray
/// drive-root directory. The Windows arm therefore does nothing.
pub fn ensure_socket_dir(socket_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create socket dir {}", parent.display()))?;

            chmod_recursive(parent, SOCKET_PERMS);
        }
    }

    #[cfg(not(unix))]
    let _ = socket_path;

    Ok(())
}

/// Remove a leftover socket **file** before binding over the same name.
///
/// Only a Unix-domain socket leaves a filesystem entry; a named pipe does not,
/// and removing `socket_path` on Windows would delete an unrelated file that
/// merely shares the path. So the removal is Unix-only.
#[cfg(unix)]
pub fn remove_stale_socket(socket_path: &Path) {
    if socket_path.exists() {
        if let Err(e) = std::fs::remove_file(socket_path) {
            warn!(
                path = %socket_path.display(),
                error = %e,
                "failed to remove stale socket file"
            );
        }
    }
}

/// A named pipe has no filesystem entry to clean up; see the Unix version.
#[cfg(not(unix))]
pub fn remove_stale_socket(_socket_path: &Path) {}

pub fn chmod_socket(socket_path: &Path) {
    chmod_recursive(socket_path, SOCKET_PERMS);
}

/// Set the socket file's mode to an explicit value (the hardened bind's 0o600).
#[cfg(unix)]
pub(crate) fn chmod_socket_to(socket_path: &Path, mode: u32) {
    chmod_recursive(socket_path, mode);
}

#[cfg(unix)]
pub async fn bind_tokio(socket_path: &Path) -> Result<tokio::net::UnixListener> {
    ensure_socket_dir(socket_path)?;
    remove_stale_socket(socket_path);

    let listener = tokio::net::UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind Unix socket {}", socket_path.display()))?;

    chmod_socket(socket_path);

    info!(path = %socket_path.display(), "Unix socket bound (tokio)");
    Ok(listener)
}

/// Bind a local socket with the async `interprocess` backend and return its
/// listener. This is the one path that works on every target: Unix-domain
/// sockets on Unix, named pipes on Windows. The same filesystem-looking path is
/// accepted on both; `socket_name` is what turns it into the right kind of
/// name per platform (mapping the path through `to_fs_name` alone would reject
/// every such path on Windows).
pub fn bind_interprocess_tokio(
    socket_path: &Path,
) -> Result<interprocess::local_socket::tokio::Listener> {
    ensure_socket_dir(socket_path)?;
    remove_stale_socket(socket_path);

    let name = socket_name(socket_path)?;

    let listener = ListenerOptions::new()
        .name(name)
        .create_tokio()
        .with_context(|| {
            format!(
                "failed to create LocalSocket listener at {}",
                socket_path.display()
            )
        })?;

    chmod_socket(socket_path);

    info!(path = %socket_path.display(), "Local socket bound (interprocess, tokio)");
    Ok(listener)
}

/// Connect to a local socket with the async `interprocess` backend. Works on
/// every target; see [`bind_interprocess_tokio`].
pub async fn connect_interprocess_tokio(
    socket_path: &Path,
) -> Result<interprocess::local_socket::tokio::Stream> {
    let name = socket_name(socket_path)?;

    let stream = interprocess::local_socket::tokio::Stream::connect(name)
        .await
        .with_context(|| format!("failed to connect to {}", socket_path.display()))?;

    // A per-call path for the dispatch client (one connect per request): a
    // log line per connect would be noise at INFO on every command execution.
    debug!(path = %socket_path.display(), "Connected to local socket (interprocess, tokio)");
    Ok(stream)
}

#[cfg(unix)]
pub async fn connect_tokio(socket_path: &Path) -> Result<tokio::net::UnixStream> {
    let stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("failed to connect to Unix socket {}", socket_path.display()))?;
    debug!(path = %socket_path.display(), "Connected to Unix socket (tokio)");
    Ok(stream)
}

pub fn bind_interprocess(socket_path: &Path) -> Result<interprocess::local_socket::Listener> {
    ensure_socket_dir(socket_path)?;
    remove_stale_socket(socket_path);

    let name = socket_name(socket_path)?;

    let listener = ListenerOptions::new()
        .name(name)
        .create_sync()
        .with_context(|| {
            format!(
                "failed to create LocalSocket listener at {}",
                socket_path.display()
            )
        })?;

    chmod_socket(socket_path);

    info!(path = %socket_path.display(), "Local socket bound (interprocess)");
    Ok(listener)
}

pub fn connect_interprocess(socket_path: &Path) -> Result<interprocess::local_socket::Stream> {
    let name = socket_name(socket_path)?;

    let stream = LocalSocketStream::connect(name)
        .with_context(|| format!("failed to connect to {}", socket_path.display()))?;

    debug!(path = %socket_path.display(), "Connected to local socket (interprocess)");
    Ok(stream)
}

#[cfg(unix)]
fn chmod_recursive(path: &Path, mode: u32) {
    if let Ok(metadata) = std::fs::metadata(path) {
        let mut perms = metadata.permissions();
        perms.set_mode(mode);
        if let Err(e) = std::fs::set_permissions(path, perms) {
            warn!(
                path = %path.display(),
                error = %e,
                mode = format!("{:#o}", mode),
                "failed to set permissions"
            );
        }
    }
}

#[cfg(not(unix))]
fn chmod_recursive(_path: &Path, _mode: u32) {
    // A named pipe has no file mode; its access control is the pipe's own ACL,
    // which `interprocess` applies when the listener is created. Nothing to do.
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The name mapping is the one part of the Windows leg that a Linux bench
    /// can check: it is a pure function over a path, and the two platforms map
    /// the same path differently on purpose.
    ///
    /// On Unix the socket is the path itself. On Windows it is a pipe name
    /// derived from the file name — `GenericFilePath` would refuse the path
    /// outright (`Unsupported: not a named pipe path`), which is why the
    /// mapping is split at all.
    ///
    /// MUT:pipe-name-from-full-path (mapping the whole path instead of its
    /// leaf yields a pipe name containing `/` and drive punctuation);
    /// MUT:generic-file-path-on-windows (the pre-fix code, which errors for
    /// every filesystem path on Windows).
    #[test]
    fn a_socket_path_maps_to_the_platform_name() {
        let path = Path::new("/run/entelecheia/entelecheia-log.sock");

        #[cfg(unix)]
        {
            let name = socket_name(path).expect("a Unix socket path maps to itself");
            assert!(name.is_path(), "on Unix the socket is a filesystem path");
            assert!(
                !name.is_namespaced(),
                "the path namespace is not used on Unix"
            );
        }

        #[cfg(not(unix))]
        {
            let name = socket_name(path).expect("a filesystem-looking path maps to a pipe name");
            assert!(
                name.is_namespaced(),
                "on Windows the socket is a pipe in the namespaced NPFS, got {name:?}"
            );
            let rendered = format!("{name:?}");
            assert!(
                rendered.contains("entelecheia-log.sock"),
                "the pipe name keeps the path's leaf for readability: {rendered}"
            );
        }
    }

    /// Two paths that differ only in their directory are distinct sockets, and
    /// must stay distinct on Windows too. The workspace's socket files use
    /// constant leaf names (`entelecheia-log.sock`), so collapsing the directory
    /// would make two instances race for one pipe.
    ///
    /// MUT:leaf-only-pipe-name (deriving the name from `file_name` alone maps
    /// both paths to one name).
    #[test]
    fn sockets_in_different_directories_do_not_share_a_name() {
        let a = Path::new("/run/entelecheia/entelecheia-log.sock");
        let b = Path::new("/run/other/entelecheia-log.sock");
        let name_a = socket_name(a).expect("first path maps");
        let name_b = socket_name(b).expect("second path maps");
        assert_ne!(
            name_a, name_b,
            "distinct paths must not collapse to one socket"
        );
    }
    /// A path with no file name cannot become a pipe name on Windows; on Unix
    /// it is a perfectly good relative path, so the refusal is platform-scoped.
    #[test]
    fn a_socket_path_without_a_leaf_is_refused_only_where_it_must_be() {
        let path = Path::new("/");

        #[cfg(unix)]
        assert!(socket_name(path).is_ok(), "`/` is a valid Unix socket path");

        #[cfg(not(unix))]
        assert!(
            socket_name(path).is_err(),
            "a path with no file name has no pipe name to derive"
        );
    }
}
