//! VFS error types.

use std::io;
use thiserror::Error;

/// VFS error type.
#[derive(Debug, Error)]
pub enum VfsError {
    /// File or directory not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// Path already exists.
    #[error("already exists: {0}")]
    AlreadyExists(String),

    /// Permission denied.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// Filesystem is read-only. A backend's own refusal; `MountTable`
    /// replaces it with [`VfsError::ReadOnlyMount`].
    #[error("filesystem is read-only")]
    ReadOnly,

    /// A write refused under a read-only mount, naming the mount and listing
    /// where kaijutsu can write (`docs/mounts.md`, "When a write is refused").
    #[error("{0}")]
    ReadOnlyMount(Box<ReadOnlyMount>),

    /// A write under `/config` refused for a character that is not a person
    /// (`vfs::config_writes`).
    #[error("{0}")]
    ConfigReadOnly(Box<ConfigReadOnly>),

    /// Expected a directory.
    #[error("not a directory: {0}")]
    NotADirectory(String),

    /// Expected a file.
    #[error("is a directory: {0}")]
    IsADirectory(String),

    /// Directory not empty.
    #[error("directory not empty: {0}")]
    DirectoryNotEmpty(String),

    /// Path escapes root (security violation).
    #[error("path escapes root: {0}")]
    PathEscapesRoot(String),

    /// Invalid path.
    #[error("invalid path: {0}")]
    InvalidPath(String),

    /// No mount point for path.
    #[error("no mount point for path: {0}")]
    NoMountPoint(String),

    /// Not a symbolic link.
    #[error("not a symbolic link: {0}")]
    NotASymlink(String),

    /// Cross-device link.
    #[error("cross-device link")]
    CrossDeviceLink,

    /// Too many symbolic links.
    #[error("too many symbolic links")]
    TooManySymlinks,

    /// File name too long.
    #[error("file name too long")]
    NameTooLong,

    /// I/O error other than "not found" (see the `From<io::Error>` impl
    /// below — a not-found `io::Error` is normalized to [`VfsError::NotFound`]
    /// before it ever reaches this variant).
    #[error("I/O error: {0}")]
    Io(io::Error),

    /// A `/r` client share's session is gone (never registered, or the
    /// channel dropped — `docs/slash-r.md`). Distinct from [`VfsError::Io`]
    /// so callers can tell "somebody's laptop went away" from a genuine
    /// local I/O fault: a half-written file plus a vanished mount beats a
    /// hung `cp`.
    #[error("/r share {0}: session disconnected")]
    ShareDisconnected(String),

    /// A `/r` client share's wire op exceeded its deadline
    /// (`docs/slash-r.md` "Every remote op gets a timeout") — a hung laptop
    /// must not park a kernel task forever. Distinct from
    /// [`VfsError::ShareDisconnected`]: the session may still be alive, this
    /// one op just didn't answer in time.
    #[error("/r share {0}: operation timed out")]
    ShareTimeout(String),

    /// Other error.
    #[error("{0}")]
    Other(String),
}

impl VfsError {
    /// Whether this error means "the caller may not look here" — either the
    /// VFS's own [`VfsError::PermissionDenied`] or a host-backend
    /// [`VfsError::Io`] carrying `EACCES`/`EPERM`. The snapshot walker
    /// (`MountTable::snapshot`) branches on this: an unreadable directory is
    /// real information to *render* (a denied seam, `docs/scenes/vfs.md`
    /// "truth seams"), not a reason to fail a whole walk — host `/etc` alone
    /// carries a dozen root-only directories.
    pub fn is_permission_denied(&self) -> bool {
        match self {
            VfsError::PermissionDenied(_) => true,
            VfsError::Io(e) => e.kind() == io::ErrorKind::PermissionDenied,
            _ => false,
        }
    }

    /// Whether this error means "there is no such entry" — the VFS's own
    /// [`VfsError::NotFound`] or a host-backend [`VfsError::Io`] carrying
    /// `ENOENT`. The snapshot walker skips a CHILD that vanishes between its
    /// parent's `readdir` and its own `getattr` (live pseudo-filesystems —
    /// `/proc` — churn mid-walk; a gone entry is the tree changing, not a
    /// fault; live-caught 2026-07-12 on an exiting PID).
    pub fn is_not_found(&self) -> bool {
        match self {
            VfsError::NotFound(_) => true,
            VfsError::Io(e) => e.kind() == io::ErrorKind::NotFound,
            _ => false,
        }
    }

    /// The wire-safe classification of this error.
    ///
    /// Every variant maps to something a caller can act on, so this is a
    /// total match with no catch-all: adding a `VfsError` variant should
    /// fail to compile here rather than silently become [`Io`].
    ///
    /// [`Io`]: kaijutsu_types::VfsErrorKind::Io
    pub fn kind(&self) -> kaijutsu_types::VfsErrorKind {
        use kaijutsu_types::VfsErrorKind as K;
        match self {
            // A path with no mount point is absent in the only sense the
            // caller can act on, so it joins NotFound rather than getting
            // a kind nobody would branch on.
            VfsError::NotFound(_) | VfsError::NoMountPoint(_) => K::NotFound,
            // An escaping path is refused, not missing — saying NotFound
            // would invite the caller to create it.
            VfsError::PermissionDenied(_) | VfsError::PathEscapesRoot(_) => K::PermissionDenied,
            VfsError::ReadOnly | VfsError::ReadOnlyMount(_) | VfsError::ConfigReadOnly(_) => K::ReadOnly,
            VfsError::NotADirectory(_) => K::NotADirectory,
            VfsError::IsADirectory(_) => K::IsADirectory,
            VfsError::DirectoryNotEmpty(_) => K::NotEmpty,
            VfsError::AlreadyExists(_) => K::AlreadyExists,
            VfsError::InvalidPath(_) | VfsError::NotASymlink(_) => K::InvalidPath,
            VfsError::CrossDeviceLink => K::CrossDevice,
            VfsError::TooManySymlinks => K::TooManySymlinks,
            VfsError::NameTooLong => K::NameTooLong,
            VfsError::ShareDisconnected(_) => K::Disconnected,
            VfsError::ShareTimeout(_) => K::TimedOut,
            // A host error carries its own meaning; recover the two that
            // matter rather than flattening every `Io` to `Io`.
            VfsError::Io(e) => match e.kind() {
                io::ErrorKind::NotFound => K::NotFound,
                io::ErrorKind::PermissionDenied => K::PermissionDenied,
                _ => K::Io,
            },
            VfsError::Other(_) => K::Io,
        }
    }

    /// Create a NotFound error.
    pub fn not_found(path: impl Into<String>) -> Self {
        Self::NotFound(path.into())
    }

    /// Create an AlreadyExists error.
    pub fn already_exists(path: impl Into<String>) -> Self {
        Self::AlreadyExists(path.into())
    }

    /// Create a PermissionDenied error.
    pub fn permission_denied(path: impl Into<String>) -> Self {
        Self::PermissionDenied(path.into())
    }

    /// Create a NotADirectory error.
    pub fn not_a_directory(path: impl Into<String>) -> Self {
        Self::NotADirectory(path.into())
    }

    /// Create an IsADirectory error.
    pub fn is_a_directory(path: impl Into<String>) -> Self {
        Self::IsADirectory(path.into())
    }

    /// Create a DirectoryNotEmpty error.
    pub fn directory_not_empty(path: impl Into<String>) -> Self {
        Self::DirectoryNotEmpty(path.into())
    }

    /// Create a PathEscapesRoot error.
    pub fn path_escapes_root(path: impl Into<String>) -> Self {
        Self::PathEscapesRoot(path.into())
    }

    /// Create an InvalidPath error.
    pub fn invalid_path(path: impl Into<String>) -> Self {
        Self::InvalidPath(path.into())
    }

    /// Create a NoMountPoint error.
    pub fn no_mount_point(path: impl Into<String>) -> Self {
        Self::NoMountPoint(path.into())
    }

    /// Create an Other error.
    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }
}

/// Convert a host `io::Error` into a `VfsError`, normalizing absence at this
/// one chokepoint. Every backend that reports path-not-there via a host
/// syscall (`LocalBackend`'s `resolve`/`readdir`/`read_all`/…, all routed
/// through `.map_err(VfsError::from)`) goes through here, so `ENOENT`
/// surfaces as the same typed [`VfsError::NotFound`] a document- or
/// memory-backed backend already constructs directly — a caller matching on
/// "is this path missing" never has to know which backend it asked.
/// Anything else stays wrapped as [`VfsError::Io`].
impl From<io::Error> for VfsError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound {
            VfsError::NotFound(e.to_string())
        } else {
            VfsError::Io(e)
        }
    }
}

impl kaijutsu_types::IntoErrorPayload for VfsError {
    fn into_error_payload(self) -> kaijutsu_types::ErrorPayload {
        use kaijutsu_types::{ErrorCategory, ErrorPayload, ErrorSeverity};
        let severity = match &self {
            VfsError::PathEscapesRoot(_) => ErrorSeverity::Fatal,
            VfsError::InvalidPath(_) => ErrorSeverity::Error,
            _ => ErrorSeverity::Error,
        };
        let category = match &self {
            VfsError::InvalidPath(_) | VfsError::PathEscapesRoot(_) => ErrorCategory::Validation,
            _ => ErrorCategory::Tool,
        };
        ErrorPayload {
            category,
            severity,
            code: None,
            detail: Some(self.to_string()),
            span: None,
            source_kind: None,
        }
    }
}

/// Convert VfsError to std::io::Error for compatibility.
impl From<VfsError> for io::Error {
    fn from(e: VfsError) -> Self {
        match e {
            VfsError::NotFound(msg) => io::Error::new(io::ErrorKind::NotFound, msg),
            VfsError::AlreadyExists(msg) => io::Error::new(io::ErrorKind::AlreadyExists, msg),
            VfsError::PermissionDenied(msg) => io::Error::new(io::ErrorKind::PermissionDenied, msg),
            VfsError::ReadOnly => {
                io::Error::new(io::ErrorKind::PermissionDenied, "filesystem is read-only")
            }
            VfsError::ReadOnlyMount(refusal) => {
                io::Error::new(io::ErrorKind::PermissionDenied, refusal.to_string())
            }
            VfsError::ConfigReadOnly(refusal) => {
                io::Error::new(io::ErrorKind::PermissionDenied, refusal.to_string())
            }
            VfsError::NotADirectory(msg) => io::Error::new(io::ErrorKind::NotADirectory, msg),
            VfsError::IsADirectory(msg) => io::Error::new(io::ErrorKind::IsADirectory, msg),
            VfsError::DirectoryNotEmpty(msg) => {
                io::Error::new(io::ErrorKind::DirectoryNotEmpty, msg)
            }
            VfsError::PathEscapesRoot(msg) => io::Error::new(io::ErrorKind::PermissionDenied, msg),
            VfsError::InvalidPath(msg) => io::Error::new(io::ErrorKind::InvalidInput, msg),
            VfsError::NoMountPoint(msg) => io::Error::new(io::ErrorKind::NotFound, msg),
            VfsError::NotASymlink(msg) => io::Error::new(io::ErrorKind::InvalidInput, msg),
            VfsError::CrossDeviceLink => io::Error::other("cross-device link"),
            VfsError::TooManySymlinks => io::Error::other("too many symbolic links"),
            VfsError::NameTooLong => {
                io::Error::new(io::ErrorKind::InvalidInput, "file name too long")
            }
            VfsError::Io(e) => e,
            VfsError::ShareDisconnected(msg) => {
                io::Error::new(io::ErrorKind::NotConnected, msg)
            }
            VfsError::ShareTimeout(msg) => io::Error::new(io::ErrorKind::TimedOut, msg),
            VfsError::Other(msg) => io::Error::other(msg),
        }
    }
}

/// VFS result type.
pub type VfsResult<T> = Result<T, VfsError>;

/// Rows a refusal lists in full; a longer mount table keeps only the
/// writable mounts and the refusing one.
pub const REFUSAL_MOUNT_ROWS: usize = 10;

/// One mount as a refused write lists it, like a line of mtab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRow {
    /// The mount point, such as `/app`.
    pub path: String,
    /// Whether kaijutsu mounts it read-only.
    pub read_only: bool,
    /// What serves it.
    pub kind: super::types::MountKind,
}

/// A write refused under a read-only mount, with the mounts it lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyMount {
    /// The path the write named.
    pub path: String,
    /// The mount point that contains `path`.
    pub mount: String,
    /// Whether that mount is read-only as a whole. False when a writable
    /// mount refused this one path.
    pub mount_read_only: bool,
    /// The mounts listed, in path order.
    pub rows: Vec<MountRow>,
    /// Read-only mounts left out of `rows`.
    pub omitted: usize,
}

impl ReadOnlyMount {
    /// The refusal without the path: the cause and the mount list. kaish
    /// prints the path itself (`touch: PATH: ...`), so its text starts here.
    pub fn reason(&self) -> String {
        let mut out = if self.mount_read_only {
            format!("kaijutsu mounts {} read-only.", self.mount)
        } else {
            format!("the mount {} is read-only at this path.", self.mount)
        };
        out.push_str(" Writable mounts are marked rw:");
        let width = self.rows.iter().map(|row| row.path.len()).max().unwrap_or(0);
        for row in &self.rows {
            let access = if row.read_only { "ro" } else { "rw" };
            out.push_str(&format!("\n  {:width$}  {access}  {}", row.path, row.kind));
        }
        if self.omitted > 0 {
            let mounts = if self.omitted == 1 { "mount" } else { "mounts" };
            out.push_str(&format!(
                "\n  {} read-only {mounts} not shown; run kaish-mounts to list every mount",
                self.omitted
            ));
        }
        out
    }
}

impl std::fmt::Display for ReadOnlyMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.reason())
    }
}

/// A write under `/config` refused for a character that is not a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigReadOnly {
    /// The path the write named.
    pub path: String,
    /// The `/config` tree the write would change.
    pub tree: String,
    /// The character refused.
    pub character: String,
    /// Why the character's grant file could not be used, when it could not.
    pub unusable: Option<String>,
}

impl ConfigReadOnly {
    /// The refusal without the path, for callers that print the path
    /// themselves (`touch: PATH: ...`).
    pub fn reason(&self) -> String {
        let name = &self.character;
        let mut out = format!(
            "{} is read-only for {name}; nothing was written. A person grants {name} writes under /config \
             in rc/{name}/config-writes.toml on the host.",
            self.tree
        );
        if let Some(why) = &self.unusable {
            out.push_str(&format!(" That file is unusable, so it grants nothing: {why}"));
        }
        out
    }
}

impl std::fmt::Display for ConfigReadOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.reason())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chokepoint this whole module exists for: a host `ENOENT` must
    /// come out typed as `NotFound`, not wrapped as `Io`, so a caller
    /// matching `VfsError::NotFound(_)` catches a `LocalBackend` miss the
    /// same way it catches a document/memory backend's miss.
    #[test]
    fn not_found_io_error_normalizes_to_typed_not_found() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "no such file or directory");
        let vfs_err: VfsError = io_err.into();
        assert!(
            matches!(vfs_err, VfsError::NotFound(_)),
            "expected VfsError::NotFound, got {vfs_err:?}"
        );
    }

    /// Any other io::ErrorKind still wraps as `Io` — normalization is
    /// specific to "not found", not a blanket erasure of `Io`.
    #[test]
    fn other_io_error_kinds_stay_wrapped_as_io() {
        let io_err = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let vfs_err: VfsError = io_err.into();
        assert!(
            matches!(vfs_err, VfsError::Io(_)),
            "expected VfsError::Io, got {vfs_err:?}"
        );
    }
}
