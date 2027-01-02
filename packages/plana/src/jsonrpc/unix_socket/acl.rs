//! Optional hardening for the local-socket listeners and streams in [`super::platform`].
//!
//! Provenance (SySL-1.0 §2.3): AI-generated — GLM-5.4 (zai-coding-cn) driven by the
//! demiurge agent in DeepSeek Harness, 2026-12-31; reviewed by the committer.
//! Permission model (2027-01-02): AI-generated — GLM-5.4 (zai-coding-cn) driven by the
//! 流浪者 agent in DeepSeek Harness; the user approved "default 0o600, explicit
//! relaxation for a shared container volume" the same day.
//!
//! Nothing here changes [`super::platform`]'s own bind, which keeps binding its
//! 0o777 directory and 0o777 socket and creating its named pipe with the default
//! security descriptor. The opt-in binds ([`bind_interprocess_with`],
//! [`bind_interprocess_tokio_with`]) let the caller choose:
//!
//! - **Default ([`BindOptions::default`]): the socket ends 0o600** (2027-01-02; it was
//!   0o777 before). The mode is set *at* the bind through `interprocess`' socket mode
//!   option, so the socket never exists wider; where that option is not implemented
//!   the bind falls back to the platform bind and chmods 0o600 right after it.
//!   The directory is left to the platform default (0o777): others may see the
//!   socket, not open it.
//! - `BindOptions::unix_private` (Unix only) additionally creates the socket's directory
//!   0o700 *before* binding, so there is no window in which another uid can even reach
//!   the path. Use it only with a directory dedicated to this socket: a directory that
//!   already exists wider than 0o700 is refused rather than narrowed (narrowing a shared
//!   parent would lock its other users out), the error names the mode, and the caller
//!   either makes the directory 0o700 first or lets the bind create it. It never takes
//!   the fallback road: where the socket mode option is missing, it fails.
//! - `BindOptions::unix_shared` (Unix only) is the **explicit relaxation** for a socket
//!   on a volume two containers share: the caller names the socket mode and the
//!   directory mode (both plain permission bits, owner read/write required), and the
//!   bind creates the directory with that mode, refuses a directory that already
//!   exists wider, binds the socket with the socket mode and logs a warning that
//!   names both modes — a wider socket is a decision the log must show. It is refused
//!   together with `unix_private`; the two are opposite answers to one question.
//! - `BindOptions::windows_security_descriptor` (Windows only) hands the named pipe a
//!   security descriptor the caller built. The SDDL string is the caller's business:
//!   `interprocess` takes a `SecurityDescriptor`, and building one from SDDL takes a
//!   wide-string facility plana does not carry a dependency for. `None` leaves the
//!   default descriptor in place.
//! - [`PeerIdentityExt::peer_identity`] reads who sits on the other end of an accepted
//!   or connected stream: the pid wherever `interprocess` can report one, the euid and
//!   egid on Unix.
//!
//! `interprocess` 2.4 gates the socket mode option to Linux, Android and FreeBSD and
//! answers `Unsupported` everywhere else; `unix_private` fails there rather than
//! binding a wider socket, the default and shared modes fall back to bind-then-chmod.

use anyhow::{Context, Result};
use std::path::Path;

use interprocess::local_socket::traits::StreamCommon;
#[cfg(unix)]
use interprocess::os::unix::local_socket::ListenerOptionsExt as UnixListenerOptionsExt;
#[cfg(windows)]
use interprocess::os::windows::local_socket::ListenerOptionsExt as WindowsListenerOptionsExt;
#[cfg(windows)]
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use tracing::{info, warn};

/// The mode the opt-in binds give a Unix socket when the caller asks for nothing.
pub const DEFAULT_SOCKET_MODE: u32 = 0o600;
/// The directory mode [`BindOptions::unix_private`] creates and requires.
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// What a caller asks [`bind_interprocess_with`] or [`bind_interprocess_tokio_with`]
/// for beyond the defaults of [`super::platform`].
#[derive(Debug, Default)]
pub struct BindOptions {
    /// Windows: the security descriptor for the named pipe.
    #[cfg(windows)]
    pub windows_security_descriptor: Option<SecurityDescriptor>,
    /// Unix: directory 0o700 before the bind, socket file 0o600 at the bind. A
    /// directory that already exists wider than 0o700 is refused, not narrowed.
    /// Supported where `interprocess` supports the socket mode option (Linux,
    /// Android, FreeBSD); the bind answers `Unsupported` elsewhere and fails.
    ///
    /// Exclusive with [`Self::unix_shared`]: the bind refuses a request that sets both.
    pub unix_private: bool,
    /// Unix: the explicit relaxation for a shared container volume — the socket and
    /// directory modes the caller chose. Exclusive with [`Self::unix_private`].
    pub unix_shared: Option<SharedModes>,
}

/// The two permission bits a [`BindOptions::unix_shared`] bind applies: the socket
/// file's mode and the mode of the directory the bind creates around it.
///
/// Built through [`SharedModes::new`], which refuses anything but plain permission
/// bits and anything that would lock the owner out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedModes {
    /// The socket file's mode (owner read/write required; no setuid/setgid/sticky).
    pub socket: u32,
    /// The directory's mode (owner read/execute required; no setuid/setgid/sticky).
    pub dir: u32,
}

impl SharedModes {
    /// Validate the two modes: plain permission bits only, owner keeps read/write on
    /// the socket and read/execute on the directory.
    pub const fn new(socket: u32, dir: u32) -> Result<Self, SharedModesError> {
        if socket & !0o777 != 0 || dir & !0o777 != 0 {
            return Err(SharedModesError::SpecialBits);
        }
        if socket & 0o600 != 0o600 {
            return Err(SharedModesError::OwnerCannotReadWrite { mode: socket });
        }
        if dir & 0o500 != 0o500 {
            return Err(SharedModesError::OwnerCannotTraverse { mode: dir });
        }
        Ok(Self { socket, dir })
    }
}

/// Why a [`SharedModes`] pair was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedModesError {
    /// A setuid, setgid or sticky bit was set; only plain permission bits apply to a socket.
    SpecialBits,
    /// The socket mode leaves the owner without read or write.
    OwnerCannotReadWrite { mode: u32 },
    /// The directory mode leaves the owner without read or execute.
    OwnerCannotTraverse { mode: u32 },
}

impl std::fmt::Display for SharedModesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpecialBits => {
                write!(
                    f,
                    "only plain permission bits apply (no setuid/setgid/sticky)"
                )
            }
            Self::OwnerCannotReadWrite { mode } => {
                write!(
                    f,
                    "socket mode {mode:o} leaves the owner without read/write"
                )
            }
            Self::OwnerCannotTraverse { mode } => {
                write!(
                    f,
                    "directory mode {mode:o} leaves the owner without read/execute"
                )
            }
        }
    }
}

impl std::error::Error for SharedModesError {}

impl BindOptions {
    /// Hardening for a Unix-domain socket in a directory of its own.
    #[cfg(unix)]
    #[must_use]
    pub const fn unix_private() -> Self {
        Self {
            unix_private: true,
            unix_shared: None,
        }
    }

    /// The explicit relaxation for a socket on a volume two containers share: the
    /// socket gets `socket` and the directory the bind creates gets `dir`. Refused
    /// together with [`Self::unix_private`], and refused by the bind (not narrowed)
    /// when the directory already exists wider than `dir`.
    #[cfg(unix)]
    pub fn unix_shared(socket: u32, dir: u32) -> Result<Self, SharedModesError> {
        Ok(Self {
            unix_private: false,
            unix_shared: Some(SharedModes::new(socket, dir)?),
        })
    }

    /// Windows: bind the named pipe with `security_descriptor` instead of the
    /// default descriptor.
    #[cfg(windows)]
    #[must_use]
    pub const fn windows_security_descriptor(security_descriptor: SecurityDescriptor) -> Self {
        Self {
            windows_security_descriptor: Some(security_descriptor),
            unix_private: false,
            unix_shared: None,
        }
    }
}

/// The Unix permission shape one bind resolved from its [`BindOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnixMode {
    /// Socket 0o600, directory left to the platform default.
    Default,
    /// Socket 0o600, directory 0o700 created (or already exactly that) before the bind.
    Private,
    /// The caller's explicit modes.
    Shared(SharedModes),
}

impl UnixMode {
    fn socket(self) -> u32 {
        match self {
            Self::Default | Self::Private => DEFAULT_SOCKET_MODE,
            Self::Shared(modes) => modes.socket,
        }
    }
}

/// The Unix mode a request resolves to; `None` off Unix.
fn unix_mode(options: &BindOptions) -> Result<Option<UnixMode>> {
    #[cfg(not(unix))]
    {
        let _ = options;
        Ok(None)
    }
    #[cfg(unix)]
    {
        match (options.unix_private, options.unix_shared) {
            (true, Some(_)) => anyhow::bail!(
                "unix_private and unix_shared are exclusive: a socket is either private or explicitly shared"
            ),
            (true, None) => Ok(Some(UnixMode::Private)),
            (false, Some(modes)) => Ok(Some(UnixMode::Shared(modes))),
            (false, None) => Ok(Some(UnixMode::Default)),
        }
    }
}

/// [`super::platform::bind_interprocess`] with the caller's [`BindOptions`].
pub fn bind_interprocess_with(
    socket_path: &Path,
    options: BindOptions,
) -> Result<interprocess::local_socket::Listener> {
    let mode = unix_mode(&options)?;
    prepare_dir(socket_path, mode)?;
    super::platform::remove_stale_socket(socket_path);

    let listener = match listener_options(socket_path, &options)?.create_sync() {
        Ok(listener) => listener,
        Err(error) if fallback_to_platform_bind(&error, mode) => {
            warn!(path = %socket_path.display(), %error, "socket mode option unsupported here; binding then chmodding");
            super::platform::bind_interprocess(socket_path)?
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to create LocalSocket listener at {}",
                    socket_path.display()
                )
            })
        }
    };

    finish_socket(socket_path, mode);
    info!(path = %socket_path.display(), "Local socket bound (interprocess, hardened)");
    Ok(listener)
}

/// [`super::platform::bind_interprocess_tokio`] with the caller's [`BindOptions`].
pub fn bind_interprocess_tokio_with(
    socket_path: &Path,
    options: BindOptions,
) -> Result<interprocess::local_socket::tokio::Listener> {
    let mode = unix_mode(&options)?;
    prepare_dir(socket_path, mode)?;
    super::platform::remove_stale_socket(socket_path);

    let listener = match listener_options(socket_path, &options)?.create_tokio() {
        Ok(listener) => listener,
        Err(error) if fallback_to_platform_bind(&error, mode) => {
            warn!(path = %socket_path.display(), %error, "socket mode option unsupported here; binding then chmodding");
            super::platform::bind_interprocess_tokio(socket_path)?
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to create LocalSocket listener at {}",
                    socket_path.display()
                )
            })
        }
    };

    finish_socket(socket_path, mode);
    info!(path = %socket_path.display(), "Local socket bound (interprocess, tokio, hardened)");
    Ok(listener)
}

/// Whether a creation failure means "this platform has no socket mode option" and the
/// mode in play may still be reached by chmodding after a plain bind. `Private` never
/// takes that road: its promise is that the socket never exists wider, and a chmod
/// after the fact would break it.
fn fallback_to_platform_bind(error: &std::io::Error, mode: Option<UnixMode>) -> bool {
    #[cfg(not(unix))]
    {
        let _ = (error, mode);
        false
    }
    #[cfg(unix)]
    {
        matches!(mode, Some(UnixMode::Default | UnixMode::Shared(_)))
            && error.kind() == std::io::ErrorKind::Unsupported
    }
}

fn listener_options<'a>(
    socket_path: &'a Path,
    options: &BindOptions,
) -> Result<interprocess::local_socket::ListenerOptions<'a>> {
    let name = super::platform::socket_name(socket_path)?;
    let builder = interprocess::local_socket::ListenerOptions::new().name(name);
    #[cfg(unix)]
    let builder = {
        // Set at the bind itself, so the socket never exists wider than asked. Not
        // pinnable at the unit level: the post-bind chmod below masks whatever mode
        // the bind produced. The no-window property rests on interprocess applying
        // this with an fchmod *before* the bind (c_wrappers.rs), read and reviewed,
        // not on a test.
        let socket_mode = unix_mode(options)?.map_or(DEFAULT_SOCKET_MODE, UnixMode::socket);
        builder.mode(socket_mode)
    };
    #[cfg(windows)]
    let builder = match options.windows_security_descriptor {
        Some(descriptor) => builder.security_descriptor(descriptor),
        None => builder,
    };
    Ok(builder)
}

/// Create (or accept) the socket's directory at the mode the request implies.
///
/// `None` (non-Unix) and [`UnixMode::Default`] leave the directory to the platform
/// default. `Private` creates 0o700 and refuses a directory that already exists
/// wider. `Shared` creates the caller's directory mode and likewise refuses one that
/// already exists wider than asked — a wider directory is never narrowed, a shared
/// parent would lose its other users.
fn prepare_dir(socket_path: &Path, mode: Option<UnixMode>) -> Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (socket_path, mode);
        // A named pipe lives in NPFS: no directory to prepare. The default path's
        // `ensure_socket_dir` is a no-op here too.
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let Some(parent) = socket_path.parent() else {
            return Ok(());
        };
        let Some(mode) = mode else { return Ok(()) };
        let dir_mode = match mode {
            UnixMode::Default => return super::platform::ensure_socket_dir(socket_path),
            UnixMode::Private => PRIVATE_DIR_MODE,
            UnixMode::Shared(modes) => modes.dir,
        };
        let existed = std::fs::symlink_metadata(parent).is_ok();
        if existed {
            // Never narrow a directory the caller did not make theirs: a shared
            // parent (`/tmp`, `/run`) would silently lose its other users. Refuse.
            let actual = std::fs::metadata(parent)
                .with_context(|| format!("failed to stat socket dir {}", parent.display()))?
                .permissions()
                .mode()
                & 0o777;
            if actual & !dir_mode != 0 {
                anyhow::bail!(
                    "socket dir {} already exists with mode {actual:o}; make it {dir_mode:o} or let the bind create it",
                    parent.display()
                );
            }
        }
        // DirBuilder's mode is only ever narrowed by the umask, so a directory it
        // creates is never wider than asked, not even between create and chmod.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(dir_mode)
            .create(parent)
            .with_context(|| format!("failed to create socket dir {}", parent.display()))?;
        // The umask narrows what DirBuilder and the socket bind actually produce; a
        // shared request names its modes exactly, so restate them (chmod ignores the
        // umask). The private and default modes have no group or other bits to lose.
        if let UnixMode::Shared(modes) = mode {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(modes.dir))
                .with_context(|| format!("failed to chmod socket dir {}", parent.display()))?;
        }
        if let UnixMode::Shared(modes) = mode {
            warn!(
                path = %parent.display(),
                socket_mode = format!("{:o}", modes.socket),
                dir_mode = format!("{:o}", modes.dir),
                "Local socket directory bound wider than private by explicit request"
            );
        }
        Ok(())
    }
}

fn finish_socket(socket_path: &Path, mode: Option<UnixMode>) {
    #[cfg(not(unix))]
    {
        let _ = (socket_path, mode);
    }
    #[cfg(unix)]
    {
        match mode {
            Some(UnixMode::Shared(modes)) => {
                super::platform::chmod_socket_to(socket_path, modes.socket)
            }
            // Default and Private both end 0o600; on the fallback road this chmod is
            // what makes it so, on the mode() road it restates what the bind did.
            Some(UnixMode::Default | UnixMode::Private) | None => {
                super::platform::chmod_socket_to(socket_path, DEFAULT_SOCKET_MODE)
            }
        }
    }
}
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
        pid: creds.pid().and_then(|pid| u32::try_from(pid).ok()),
        #[cfg(unix)]
        euid: creds.euid(),
        #[cfg(unix)]
        egid: creds.egid(),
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
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()))
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn the_platform_bind_keeps_its_0777_directory_and_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("default.sock");
        let _listener = super::super::platform::bind_interprocess(&path).expect("default bind");
        assert_eq!(
            mode_of(dir.path()),
            0o777,
            "the platform default directory stays 0o777"
        );
        assert_eq!(
            mode_of(&path),
            0o777,
            "the platform default socket stays 0o777; the opt-in binds are where the caller chooses"
        );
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
    fn a_private_bind_refuses_a_directory_that_already_exists_wide() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("existing");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.join("s.sock");
        let error = bind_interprocess_with(&path, BindOptions::unix_private())
            .expect_err("a wide existing directory is refused, never narrowed");
        let message = format!("{error:#}");
        assert!(
            message.contains("already exists with mode 777"),
            "{message}"
        );
        assert_eq!(mode_of(&dir), 0o777, "the directory is left as it was");
        assert!(!path.exists(), "no socket is created on refusal");
    }

    #[test]
    fn a_private_bind_refuses_a_directory_that_is_only_group_accessible() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("group");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        let path = dir.join("s.sock");
        let error = bind_interprocess_with(&path, BindOptions::unix_private())
            .expect_err("group-wide is still wider than 0o700");
        assert!(format!("{error:#}").contains("already exists with mode 750"));
        assert_eq!(mode_of(&dir), 0o750);
        assert!(!path.exists());
    }

    #[test]
    fn a_private_bind_accepts_a_directory_that_is_already_private() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("private");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("s.sock");
        let _listener =
            bind_interprocess_with(&path, BindOptions::unix_private()).expect("private bind");
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(&path), 0o600);
    }

    // mutate: default-bind-0600 — set DEFAULT_SOCKET_MODE back to 0o777 and both
    // default tests below fail on the socket's mode.
    #[test]
    fn default_options_through_the_with_bind_give_a_0600_socket() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("default.sock");
        let _listener =
            bind_interprocess_with(&path, BindOptions::default()).expect("default bind");
        assert_eq!(
            mode_of(root.path()),
            0o777,
            "the directory is left to the platform default"
        );
        assert_eq!(
            mode_of(&path),
            0o600,
            "a socket nobody chose to share is owner-only"
        );
    }

    #[tokio::test]
    async fn default_options_through_the_tokio_with_bind_give_a_0600_socket() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("default.sock");
        let _listener =
            bind_interprocess_tokio_with(&path, BindOptions::default()).expect("default bind");
        assert_eq!(mode_of(root.path()), 0o777);
        assert_eq!(mode_of(&path), 0o600);
    }

    // mutate: shared-bind-modes — ignore `unix_shared` (treat it like the default) and
    // the next two tests fail: the directory comes out 0o777 instead of 0o770 and the
    // socket 0o600 instead of 0o660.
    #[test]
    fn a_shared_bind_applies_the_callers_modes_to_the_directory_and_the_socket() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("shared").join("s.sock");
        let options = BindOptions::unix_shared(0o660, 0o770).expect("plain modes");
        let _listener = bind_interprocess_with(&path, options).expect("shared bind");
        assert_eq!(mode_of(path.parent().unwrap()), 0o770);
        assert_eq!(mode_of(&path), 0o660);
    }

    #[tokio::test]
    async fn a_shared_tokio_bind_applies_the_callers_modes_too() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("shared").join("s.sock");
        let options = BindOptions::unix_shared(0o666, 0o777).expect("plain modes");
        let _listener = bind_interprocess_tokio_with(&path, options).expect("shared bind");
        assert_eq!(mode_of(path.parent().unwrap()), 0o777);
        assert_eq!(mode_of(&path), 0o666);
    }

    #[test]
    fn a_shared_bind_refuses_a_directory_that_already_exists_wider_than_asked() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("existing");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.join("s.sock");
        let options = BindOptions::unix_shared(0o660, 0o750).expect("plain modes");
        let error = bind_interprocess_with(&path, options)
            .expect_err("a directory wider than the shared dir mode is refused, never narrowed");
        let message = format!("{error:#}");
        assert!(
            message.contains("already exists with mode 777") && message.contains("make it 750"),
            "{message}"
        );
        assert_eq!(mode_of(&dir), 0o777, "the directory is left as it was");
        assert!(!path.exists());
    }

    #[test]
    fn a_shared_bind_accepts_a_directory_that_already_exists_at_exactly_the_asked_mode() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shared");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        let path = dir.join("s.sock");
        let options = BindOptions::unix_shared(0o660, 0o770).expect("plain modes");
        let _listener = bind_interprocess_with(&path, options).expect("shared bind");
        assert_eq!(mode_of(&dir), 0o770);
        assert_eq!(mode_of(&path), 0o660);
    }

    #[test]
    fn shared_modes_refuse_special_bits_and_modes_that_lock_the_owner_out() {
        assert_eq!(
            SharedModes::new(0o1660, 0o770),
            Err(SharedModesError::SpecialBits)
        );
        assert_eq!(
            SharedModes::new(0o660, 0o1770),
            Err(SharedModesError::SpecialBits)
        );
        assert_eq!(
            SharedModes::new(0o060, 0o770),
            Err(SharedModesError::OwnerCannotReadWrite { mode: 0o060 })
        );
        assert_eq!(
            SharedModes::new(0o660, 0o600),
            Err(SharedModesError::OwnerCannotTraverse { mode: 0o600 })
        );
        assert!(SharedModes::new(0o660, 0o770).is_ok());
        assert_eq!(
            SharedModesError::OwnerCannotReadWrite { mode: 0o060 }.to_string(),
            "socket mode 60 leaves the owner without read/write"
        );
    }

    #[test]
    fn private_and_shared_are_refused_together() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("both").join("s.sock");
        let options = BindOptions {
            unix_private: true,
            unix_shared: Some(SharedModes::new(0o660, 0o770).expect("plain modes")),
        };
        let error = bind_interprocess_with(&path, options)
            .expect_err("opposite answers to one question cannot both be set");
        assert!(
            format!("{error:#}").contains("unix_private and unix_shared are exclusive"),
            "{error:#}"
        );
        assert!(!path.exists(), "no socket is created on refusal");
    }
    #[test]
    fn a_stale_file_at_the_socket_path_is_replaced_by_the_bind() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("private");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("stale.sock");
        std::fs::write(&path, b"not a socket").unwrap();
        let _listener =
            bind_interprocess_with(&path, BindOptions::unix_private()).expect("bind over stale");
        assert!(std::fs::metadata(&path).unwrap().file_type().is_socket());
        assert_eq!(mode_of(&path), 0o600);
    }

    #[tokio::test]
    async fn a_stale_file_at_the_socket_path_is_replaced_by_the_tokio_bind() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("private");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("stale.sock");
        std::fs::write(&path, b"not a socket").unwrap();
        let _listener = bind_interprocess_tokio_with(&path, BindOptions::unix_private())
            .expect("bind over stale");
        assert!(std::fs::metadata(&path).unwrap().file_type().is_socket());
    }

    /// Whether this platform reports a peer pid at all: std's `UCred` and
    /// `interprocess`' credentials answer `None` for it on Apple and the BSDs.
    fn peer_pid_is_reported() -> bool {
        cfg!(any(target_os = "linux", target_os = "android"))
    }

    #[tokio::test]
    async fn both_ends_of_a_private_loopback_see_our_pid_and_uid() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("private").join("s.sock");
        let listener = bind_interprocess_tokio_with(&path, BindOptions::unix_private())
            .expect("private tokio bind");
        assert_eq!(
            mode_of(&path),
            0o600,
            "the tokio private bind leaves a 0o600 socket"
        );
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
            if peer_pid_is_reported() {
                assert_eq!(identity.pid, Some(std::process::id()), "{identity:?}");
            }
            assert!(
                identity.euid.is_some() && identity.egid.is_some(),
                "{identity:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_tokio_unix_stream_reports_the_peer_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("u.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        for stream in [&server, &client] {
            let identity = stream.peer_identity().expect("peer identity");
            if peer_pid_is_reported() {
                assert_eq!(identity.pid, Some(std::process::id()), "{identity:?}");
            }
            assert!(identity.euid.is_some(), "{identity:?}");
        }
    }
}
