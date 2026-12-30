//! Optional hardening for the local-socket listeners and streams in [`super::platform`].
//!
//! Provenance (SySL-1.0 §2.3): AI-generated — GLM-5.4 (zai-coding-cn) driven by the
//! demiurge agent in DeepSeek Harness, 2026-12-31; reviewed by the committer.
//!
//! Nothing here changes the default paths. [`super::platform`] keeps binding its
//! 0o777 directory and 0o777 socket and creating its named pipe with the default
//! security descriptor; a caller that wants more opts in per call:
//!
//! - `BindOptions::windows_security_descriptor` (Windows only) hands the named pipe a security
//!   descriptor the caller built. The SDDL string is the caller's business:
//!   `interprocess` takes a `SecurityDescriptor`, and building one from SDDL takes a
//!   wide-string facility plana does not carry a dependency for. `None` leaves the
//!   default descriptor in place.
//! - [`BindOptions::unix_private`] creates the socket's directory 0o700 *before*
//!   binding and asks the listener for a 0o600 socket file, so there is no window in
//!   which another uid can reach the socket. The default path binds 0o777 and chmods
//!   after the fact. Use it only with a directory dedicated to this socket: an existing
//!   directory is narrowed to 0o700, which locks every other uid out of whatever else
//!   lives there. The 0o600 comes from `interprocess`' socket mode option, which it
//!   applies with an `fchmod` before the bind; `interprocess` supports that option on
//!   Linux, FreeBSD 14.3 and newer, and OpenBSD, and answers `Unsupported` everywhere
//!   else, so the bind fails there instead of binding a wider socket.
//! - [`PeerIdentityExt::peer_identity`] reads who sits on the other end of an accepted
//!   or connected stream: the pid wherever `interprocess` can report one, the euid and
//!   egid on Unix.

use anyhow::{Context, Result};
use std::path::Path;

use interprocess::local_socket::traits::StreamCommon;
#[cfg(unix)]
use interprocess::os::unix::local_socket::ListenerOptionsExt as UnixListenerOptionsExt;
#[cfg(windows)]
use interprocess::os::windows::local_socket::ListenerOptionsExt as WindowsListenerOptionsExt;
#[cfg(windows)]
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use tracing::info;

/// What a caller asks [`bind_interprocess_with`] or [`bind_interprocess_tokio_with`]
/// for beyond the defaults of [`super::platform`].
#[derive(Debug, Default)]
pub struct BindOptions {
    /// Windows: the security descriptor for the named pipe.
    #[cfg(windows)]
    pub windows_security_descriptor: Option<SecurityDescriptor>,
    /// Unix: directory 0o700 before the bind, socket file 0o600 at the bind.
    /// Supported where `interprocess` supports the socket mode option (Linux,
    /// FreeBSD 14.3+, OpenBSD); the bind answers `Unsupported` elsewhere.
    pub unix_private: bool,
}

impl BindOptions {
    /// Hardening for a Unix-domain socket in a directory of its own.
    #[cfg(unix)]
    #[must_use]
    pub const fn unix_private() -> Self {
        Self { unix_private: true }
    }

    /// Windows: bind the named pipe with `security_descriptor` instead of the
    /// default descriptor.
    #[cfg(windows)]
    #[must_use]
    pub const fn windows_security_descriptor(security_descriptor: SecurityDescriptor) -> Self {
        Self {
            windows_security_descriptor: Some(security_descriptor),
            unix_private: false,
        }
    }
}

/// [`super::platform::bind_interprocess`] with the caller's [`BindOptions`].
pub fn bind_interprocess_with(
    socket_path: &Path,
    options: BindOptions,
) -> Result<interprocess::local_socket::Listener> {
    let private = options.unix_private;
    prepare_dir(socket_path, private)?;
    super::platform::remove_stale_socket(socket_path);

    let listener = listener_options(socket_path, options)?
        .create_sync()
        .with_context(|| {
            format!(
                "failed to create LocalSocket listener at {}",
                socket_path.display()
            )
        })?;

    finish_socket(socket_path, private);
    info!(path = %socket_path.display(), "Local socket bound (interprocess, hardened)");
    Ok(listener)
}

/// [`super::platform::bind_interprocess_tokio`] with the caller's [`BindOptions`].
pub fn bind_interprocess_tokio_with(
    socket_path: &Path,
    options: BindOptions,
) -> Result<interprocess::local_socket::tokio::Listener> {
    let private = options.unix_private;
    prepare_dir(socket_path, private)?;
    super::platform::remove_stale_socket(socket_path);

    let listener = listener_options(socket_path, options)?
        .create_tokio()
        .with_context(|| {
            format!(
                "failed to create LocalSocket listener at {}",
                socket_path.display()
            )
        })?;

    finish_socket(socket_path, private);
    info!(path = %socket_path.display(), "Local socket bound (interprocess, tokio, hardened)");
    Ok(listener)
}

fn listener_options(
    socket_path: &Path,
    options: BindOptions,
) -> Result<interprocess::local_socket::ListenerOptions<'_>> {
    let name = super::platform::socket_name(socket_path)?;
    let builder = interprocess::local_socket::ListenerOptions::new().name(name);
    #[cfg(unix)]
    let builder = if options.unix_private {
        // Set at the bind itself, so the socket never exists wider than 0o600.
        builder.mode(0o600)
    } else {
        builder
    };
    #[cfg(windows)]
    let builder = match options.windows_security_descriptor {
        Some(descriptor) => builder.security_descriptor(descriptor),
        None => builder,
    };
    Ok(builder)
}

#[cfg(unix)]
fn prepare_dir(socket_path: &Path, private: bool) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let Some(parent) = socket_path.parent() else {
        return Ok(());
    };
    if !private {
        return super::platform::ensure_socket_dir(socket_path);
    }
    // DirBuilder's mode is only ever narrowed by the umask, so a directory it
    // creates is never world-accessible, not even between create and chmod.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .with_context(|| format!("failed to create socket dir {}", parent.display()))?;
    // A directory that already existed may be wider: narrow it before the socket does.
    let mut perms = std::fs::metadata(parent)
        .with_context(|| format!("failed to stat socket dir {}", parent.display()))?
        .permissions();
    perms.set_mode(0o700);
    std::fs::set_permissions(parent, perms)
        .with_context(|| format!("failed to chmod socket dir {}", parent.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn prepare_dir(_socket_path: &Path, _private: bool) -> Result<()> {
    // A named pipe lives in NPFS: no directory to prepare. The default path's
    // `ensure_socket_dir` is a no-op here too.
    Ok(())
}

#[cfg(unix)]
fn finish_socket(socket_path: &Path, private: bool) {
    if private {
        super::platform::chmod_socket_to(socket_path, 0o600);
    } else {
        super::platform::chmod_socket(socket_path);
    }
}

#[cfg(not(unix))]
fn finish_socket(_socket_path: &Path, _private: bool) {}

/// Who sits on the other end of a local socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerIdentity {
    /// The peer's process id where the platform reports one.
    pub pid: Option<u32>,
    /// The peer's effective uid (Unix).
    pub euid: Option<u32>,
    /// The peer's effective gid (Unix).
    pub egid: Option<u32>,
}

/// Read the peer's identity off an accepted or connected stream.
pub trait PeerIdentityExt {
    /// The identity in effect when the peer connected (Unix credentials are
    /// those at `connect` time for a client and at `listen` time for a server).
    fn peer_identity(&self) -> std::io::Result<PeerIdentity>;
}

fn identity_of<S: StreamCommon>(stream: &S) -> std::io::Result<PeerIdentity> {
    let creds = stream.peer_creds()?;
    Ok(PeerIdentity {
        pid: creds.pid().map(u32::try_from).transpose().ok().flatten(),
        #[cfg(unix)]
        euid: creds.euid().map(u32::try_from).transpose().ok().flatten(),
        #[cfg(unix)]
        egid: creds.egid().map(u32::try_from).transpose().ok().flatten(),
        #[cfg(not(unix))]
        euid: None,
        #[cfg(not(unix))]
        egid: None,
    })
}

impl PeerIdentityExt for interprocess::local_socket::Stream {
    fn peer_identity(&self) -> std::io::Result<PeerIdentity> {
        identity_of(self)
    }
}

impl PeerIdentityExt for interprocess::local_socket::tokio::Stream {
    fn peer_identity(&self) -> std::io::Result<PeerIdentity> {
        identity_of(self)
    }
}

#[cfg(unix)]
impl PeerIdentityExt for tokio::net::UnixStream {
    fn peer_identity(&self) -> std::io::Result<PeerIdentity> {
        let creds = self.peer_cred()?;
        Ok(PeerIdentity {
            pid: creds.pid().and_then(|pid| u32::try_from(pid).ok()),
            euid: Some(creds.uid()),
            egid: Some(creds.gid()),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()))
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn the_default_bind_keeps_its_0777_directory_and_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("default.sock");
        let _listener = super::super::platform::bind_interprocess(&path).expect("default bind");
        assert_eq!(
            mode_of(dir.path()),
            0o777,
            "the default directory stays 0o777"
        );
        assert_eq!(mode_of(&path), 0o777, "the default socket stays 0o777");
    }

    #[test]
    fn a_private_bind_creates_a_0700_directory_and_a_0600_socket() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("private").join("s.sock");
        let _listener =
            bind_interprocess_with(&path, BindOptions::unix_private()).expect("private bind");
        assert_eq!(mode_of(path.parent().unwrap()), 0o700);
        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn a_private_bind_narrows_a_directory_that_already_exists_wide() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("existing");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.join("s.sock");
        let _listener =
            bind_interprocess_with(&path, BindOptions::unix_private()).expect("private bind");
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(&path), 0o600);
    }

    #[tokio::test]
    async fn both_ends_of_a_private_loopback_see_our_pid_and_uid() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("s.sock");
        let listener = bind_interprocess_tokio_with(&path, BindOptions::unix_private())
            .expect("private tokio bind");
        let client_path = path.clone();
        let client = tokio::spawn(async move {
            super::super::platform::connect_interprocess_tokio(&client_path)
                .await
                .expect("connect")
        });
        let (server, client) = {
            use interprocess::local_socket::traits::tokio::Listener as _;
            let server = listener.accept().await.expect("accept");
            (server, client.await.expect("client task"))
        };
        for stream in [&server, &client] {
            let identity = stream.peer_identity().expect("peer identity");
            assert_eq!(identity.pid, Some(std::process::id()), "{identity:?}");
            assert!(
                identity.euid.is_some() && identity.egid.is_some(),
                "{identity:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_tokio_unix_stream_reports_the_peer_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("u.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        for stream in [&server, &client] {
            let identity = stream.peer_identity().expect("peer identity");
            assert_eq!(identity.pid, Some(std::process::id()), "{identity:?}");
            assert!(identity.euid.is_some(), "{identity:?}");
        }
    }
}
