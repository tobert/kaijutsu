//! Local filesystem backend.
//!
//! Provides access to real filesystem paths, with path security
//! to prevent escaping the root directory.

use async_trait::async_trait;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tokio::fs;

use crate::vfs::error::{VfsError, VfsResult};
use crate::vfs::ops::{FilePreimage, VfsOps};
use crate::vfs::types::{DirEntry, FileAttr, FileType, SetAttr, StatFs};

/// Symlink hops chased while resolving a dangling link before giving up.
pub(crate) const MAX_LINK_HOPS: usize = 40;

/// Longest file name component the host accepts.
const NAME_MAX: usize = 255;

/// What identifies a file's contents at one moment: (dev, ino, ctime, len).
#[derive(Debug, PartialEq, Eq)]
struct Stamp(u64, u64, i64, i64, u64);

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self(meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec(), meta.len())
    }
}

// Serialize local VFS mutations to the same resolved name while the
// replacement samples its preimage and commits. Writers outside the VFS do
// not share these locks.
static LOCAL_MUTATIONS: [tokio::sync::Mutex<()>; 128] =
    [const { tokio::sync::Mutex::const_new(()) }; 128];
static LOCAL_INODE_MUTATIONS: [tokio::sync::Mutex<()>; 128] =
    [const { tokio::sync::Mutex::const_new(()) }; 128];

fn mutation_slot(path: &Path) -> usize {
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    hash.finish() as usize % LOCAL_MUTATIONS.len()
}

/// Local filesystem backend.
///
/// All operations are relative to `root`. For example, if `root` is
/// `/home/ann/project`, then `read("src/main.rs")` reads
/// `/home/ann/project/src/main.rs`.
///
/// Path security is enforced: attempts to escape via `..` are blocked.
#[derive(Debug, Clone)]
pub struct LocalBackend {
    root: PathBuf,
    read_only: bool,
    opaque: bool,
    workspace: bool,
    /// When true (`/config` trees), writes walk every directory beneath `root`
    /// with `openat` + `O_DIRECTORY | O_NOFOLLOW` and operate on the leaf via
    /// the verified parent descriptor (`O_NOFOLLOW` / `renameat` / `unlinkat`).
    no_symlinks: bool,
}

impl LocalBackend {
    /// Create a new local filesystem rooted at the given path.
    ///
    /// The root is canonicalized at construction time to handle symlinks
    /// (e.g. macOS `/tmp` → `/private/tmp`).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = root.into();
        let root = root.canonicalize().unwrap_or(root);
        Self {
            root,
            read_only: false,
            opaque: false,
            workspace: false,
            no_symlinks: false,
        }
    }

    /// Create a read-only local filesystem.
    pub fn read_only(root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = root.into();
        let root = root.canonicalize().unwrap_or(root);
        Self {
            root,
            read_only: true,
            opaque: false,
            workspace: false,
            no_symlinks: false,
        }
    }

    /// Enforce descriptor-safe, symlink-refusing mutations beneath `root`
    /// (matching `authority.rs::open_beneath`). Used for `/config` mounts.
    pub fn config_safe(mut self) -> Self {
        self.no_symlinks = true;
        self
    }

    /// Set whether this filesystem is read-only.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Mark this mount opaque to ambient sweeps (`opaque_to_sweeps`). The mount stays directly readable (`kj ls`,
    /// SFTP, an explicit dive); only the FSN backdrop/world walk stops at
    /// this node instead of descending. Intended for host directories whose
    /// listing is a live view of kernel-process state rather than a real
    /// tree — `/dev/fd` on macOS reflects the calling process's own open
    /// file descriptors and races `readdir`+`lstat` into stray `EBADF`s
    /// (live-caught 2026-07-22).
    pub fn opaque(mut self, opaque: bool) -> Self {
        self.opaque = opaque;
        self
    }

    /// Mark this host mount as a workspace.
    pub fn workspace(mut self) -> Self {
        self.workspace = true;
        self
    }

    async fn lock_mutation(&self, path: &Path) -> Option<tokio::sync::MutexGuard<'static, ()>> {
        if self.is_workspace() {
            Some(LOCAL_MUTATIONS[mutation_slot(path)].lock().await)
        } else {
            None
        }
    }

    // Call this after the name lock. Hard links under different names can
    // still change the same file contents in place.
    async fn lock_inode(&self, path: &Path) -> Option<tokio::sync::MutexGuard<'static, ()>> {
        if !self.is_workspace() {
            return None;
        }
        let metadata = fs::metadata(path).await.ok()?;
        if !metadata.is_file() {
            return None;
        }
        let mut hash = DefaultHasher::new();
        (metadata.dev(), metadata.ino()).hash(&mut hash);
        let slot = hash.finish() as usize % LOCAL_INODE_MUTATIONS.len();
        Some(LOCAL_INODE_MUTATIONS[slot].lock().await)
    }

    async fn lock_rename(&self, from: &Path, to: &Path) -> (
        Option<tokio::sync::MutexGuard<'static, ()>>,
        Option<tokio::sync::MutexGuard<'static, ()>>,
    ) {
        if !self.is_workspace() {
            return (None, None);
        }
        let from = mutation_slot(from);
        let to = mutation_slot(to);
        let first = LOCAL_MUTATIONS[from.min(to)].lock().await;
        let second = if from != to { Some(LOCAL_MUTATIONS[from.max(to)].lock().await) } else { None };
        (Some(first), second)
    }

    /// Get the root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Canonicalize the deepest ancestor that exists and append the rest
    /// literally.
    ///
    /// A component that does not exist cannot be a symlink, so canonical
    /// containment on the existing prefix is containment on the whole path.
    /// Resolving only the immediate parent is not enough: when the parent is
    /// itself missing, an intermediate symlink never gets resolved, the
    /// containment check sees a path the kernel will not use, and a create
    /// walks through the link and lands outside the root.
    ///
    /// A dangling link canonicalizes as an error, so it joins the literal tail
    /// and the operation fails on it rather than traversing it.
    pub(crate) fn canonicalize_deepest_existing(full: &Path) -> PathBuf {
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cursor = full.to_path_buf();
        loop {
            if let Ok(resolved) = cursor.canonicalize() {
                let mut out = resolved;
                for part in tail.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            let Some(name) = cursor.file_name().map(|n| n.to_os_string()) else {
                return full.to_path_buf();
            };
            let Some(parent) = cursor.parent().map(|p| p.to_path_buf()) else {
                return full.to_path_buf();
            };
            if parent.as_os_str().is_empty() {
                return full.to_path_buf();
            }
            tail.push(name);
            cursor = parent;
        }
    }

    /// The host file `full` names, following links. A link whose target is
    /// missing canonicalizes as itself, so it is chased by hand: a create
    /// through it lands on the target. A chain that cannot be followed to its
    /// end is an error naming `asked`.
    pub(crate) fn follow_links(full: &Path, asked: &Path) -> VfsResult<PathBuf> {
        let mut current = Self::canonicalize_deepest_existing(full);
        let mut hops = 0;
        while let Ok(meta) = std::fs::symlink_metadata(&current) {
            if !meta.file_type().is_symlink() {
                break;
            }
            hops += 1;
            if hops > MAX_LINK_HOPS {
                return Err(VfsError::permission_denied(format!("{}: too many symbolic links", asked.display())));
            }
            let target = std::fs::read_link(&current).map_err(VfsError::from)?;
            let next = match current.parent() {
                Some(parent) => parent.join(target),
                None => target,
            };
            current = Self::canonicalize_deepest_existing(&next);
        }
        Ok(current)
    }

    /// Refuse a path that climbs above the mount root — lexically, before any
    /// I/O touches it.
    ///
    /// The containment check after resolution compares path *components*, so an
    /// un-normalized `<root>/../sibling` "starts with" `<root>` and passes it.
    /// Resolution only normalizes when the parent already exists, so a path
    /// with a missing parent reaches that check un-normalized and escapes.
    ///
    /// A `..` that stays inside the root is fine; only a net climb above it is
    /// refused.
    fn reject_lexical_escape(path: &Path) -> VfsResult<()> {
        let mut depth: isize = 0;
        for component in path.components() {
            match component {
                std::path::Component::ParentDir => {
                    depth -= 1;
                    if depth < 0 {
                        return Err(VfsError::path_escapes_root(format!(
                            "{} climbs above the mount root",
                            path.display()
                        )));
                    }
                }
                std::path::Component::Normal(_) => depth += 1,
                std::path::Component::CurDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {}
            }
        }
        Ok(())
    }

    /// A `..` that follows a missing name survives resolution, and nothing
    /// can say where it leads: creating the missing parents would create
    /// them inside a link's target and then climb beside it. The host answers
    /// such a path `ENOENT`, so refuse it before any I/O.
    pub(crate) fn refuse_unresolved_parent(resolved: &Path, asked: &Path) -> VfsResult<()> {
        if resolved.components().any(|c| c == std::path::Component::ParentDir) {
            return Err(VfsError::not_found(asked.display().to_string()));
        }
        Ok(())
    }

    /// Resolve a relative path to an absolute path within the root.
    ///
    /// Returns an error if the path escapes the root (via `..`).
    ///
    /// Canonicalization runs on the blocking pool. The lexical `..` rejection
    /// and the containment comparison need no I/O and stay here, but
    /// canonicalizing is a chain of blocking syscalls whose length depends on
    /// how many trailing components are missing, so the whole chain goes over
    /// in one `spawn_blocking` rather than one hop per component. Both
    /// canonical paths come back from the same closure, so the comparison is
    /// over values computed together. Every VFS op pays that round trip:
    /// there is no fast path, since even an already-canonical existing path
    /// canonicalizes the path and the root to compare them.
    async fn resolve(&self, path: &Path) -> VfsResult<PathBuf> {
        // Strip leading slash if present
        let path = path.strip_prefix("/").unwrap_or(path);
        Self::reject_lexical_escape(path)?;

        // Handle empty path (root)
        if path.as_os_str().is_empty() {
            return Ok(self.root.clone());
        }

        // Join with root
        let full = self.root.join(path);
        let root = self.root.clone();

        let (canonical, canonical_root) = tokio::task::spawn_blocking(move || {
            // Canonicalize to resolve symlinks and ..
            // For non-existent paths, we need to check parent
            let canonical = Self::canonicalize_deepest_existing(&full);
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            (canonical, canonical_root)
        })
        .await
        .map_err(|e| VfsError::other(format!("resolve: blocking task join failed: {e}")))?;

        Self::refuse_unresolved_parent(&canonical, path)?;
        // Verify we haven't escaped the root
        if !canonical.starts_with(&canonical_root) {
            return Err(VfsError::path_escapes_root(format!(
                "{} is not under {}",
                canonical.display(),
                canonical_root.display()
            )));
        }

        Ok(canonical)
    }

    /// Resolve without following a final-component symlink — lstat semantics.
    ///
    /// [`Self::resolve`] canonicalizes the whole path, so a path naming a
    /// symlink comes back as the target it points at. An operation that acts on
    /// the *link* must use this instead, or it acts on the target: deleting one
    /// name in the composed rc tree would take the shared script every other
    /// context type links to.
    ///
    /// The parent is still canonicalized, so `..` cannot escape the root.
    async fn resolve_nofollow(&self, path: &Path) -> VfsResult<PathBuf> {
        let path = path.strip_prefix("/").unwrap_or(path);
        Self::reject_lexical_escape(path)?;
        if path.as_os_str().is_empty() {
            return Ok(self.root.clone());
        }
        let full = self.root.join(path);
        let parent = full
            .parent()
            .ok_or_else(|| VfsError::invalid_path("no parent"))?
            .to_path_buf();
        let filename = full
            .file_name()
            .ok_or_else(|| VfsError::invalid_path("no filename"))?
            .to_os_string();
        let root = self.root.clone();

        let (resolved, canonical_root) = tokio::task::spawn_blocking(move || {
            let resolved = Self::canonicalize_deepest_existing(&parent).join(&filename);
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            (resolved, canonical_root)
        })
        .await
        .map_err(|e| VfsError::other(format!("resolve_nofollow: blocking task join failed: {e}")))?;

        Self::refuse_unresolved_parent(&resolved, path)?;
        if !resolved.starts_with(&canonical_root) {
            return Err(VfsError::path_escapes_root(format!(
                "{} is not under {}",
                resolved.display(),
                canonical_root.display()
            )));
        }
        Ok(resolved)
    }

    /// Refuse an operation aimed at the mount root itself.
    ///
    /// `rmdir("")`, `rmdir("/")` and `rmdir(".")` all resolve to the root, and
    /// an empty root would then be removed — taking the mount with it.
    /// `MemoryBackend` has always refused this; one helper, used by every
    /// operation that removes or moves a name, keeps the two backends from
    /// disagreeing again.
    ///
    /// A path is the root when it names no ordinary component: `..` alone is
    /// already refused by [`Self::reject_lexical_escape`].
    fn refuse_mount_root(path: &Path) -> VfsResult<()> {
        let path = path.strip_prefix("/").unwrap_or(path);
        let names_something = path
            .components()
            .any(|c| matches!(c, std::path::Component::Normal(_)));
        if names_something {
            Ok(())
        } else {
            Err(VfsError::permission_denied("cannot remove the mount root"))
        }
    }

    /// Check if write operations are allowed.
    fn check_writable(&self) -> VfsResult<()> {
        if self.read_only {
            Err(VfsError::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// Validate `path` as strictly relative beneath `root` with only normal
    /// components (no `..`, `.`, or root escape), returning `(parents, leaf)`.
    fn config_components(path: &Path) -> VfsResult<(Vec<std::ffi::OsString>, std::ffi::OsString)> {
        use std::path::Component;
        let mut parts: Vec<std::ffi::OsString> = Vec::new();
        for c in path.components() {
            match c {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => parts.push(name.to_os_string()),
                Component::ParentDir => {
                    return Err(VfsError::permission_denied(format!(
                        "{}: parent traversal is refused on descriptor-safe /config writes",
                        path.display()
                    )));
                }
                Component::Prefix(_) => {
                    return Err(VfsError::permission_denied(format!(
                        "{}: invalid prefix on descriptor-safe /config writes",
                        path.display()
                    )));
                }
            }
        }
        let leaf = parts.pop().ok_or_else(|| {
            VfsError::permission_denied(format!("{}: cannot mutate mount root", path.display()))
        })?;
        Ok((parts, leaf))
    }

    /// Open the parent directory of `path` beneath `root` without following any
    /// symlink component (`openat` + `O_DIRECTORY | O_NOFOLLOW`), matching
    /// `authority.rs::open_beneath`.
    fn open_parent_beneath(
        root: &Path,
        path: &Path,
        create_parents: bool,
    ) -> VfsResult<(rustix::fd::OwnedFd, std::ffi::CString)> {
        use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
        use rustix::io::Errno;
        use std::os::unix::ffi::OsStrExt;

        let (parents, leaf) = Self::config_components(path)?;
        let denied = |component: &std::ffi::OsStr, errno: Errno| match errno {
            Errno::LOOP | Errno::NOTDIR => VfsError::permission_denied(format!(
                "'{}' is a symlink or not a real directory; /config writes never follow symlinks",
                component.to_string_lossy()
            )),
            e => VfsError::from(std::io::Error::from(e)),
        };
        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = open(root, dir_flags, Mode::empty()).map_err(|e| denied(root.as_os_str(), e))?;
        for seg in &parents {
            let name = std::ffi::CString::new(seg.as_bytes()).map_err(|_| {
                VfsError::permission_denied("path component contains NUL byte")
            })?;
            dir = match openat(&dir, name.as_c_str(), dir_flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) if create_parents => {
                    mkdirat(&dir, name.as_c_str(), Mode::from_raw_mode(0o755))
                        .map_err(|e| denied(seg, e))?;
                    openat(&dir, name.as_c_str(), dir_flags, Mode::empty())
                        .map_err(|e| denied(seg, e))?
                }
                Err(e) => return Err(denied(seg, e)),
            };
        }
        let leaf_c = std::ffi::CString::new(leaf.as_bytes()).map_err(|_| {
            VfsError::permission_denied("path component contains NUL byte")
        })?;
        Ok((dir, leaf_c))
    }

    /// Descriptor-safe atomic file replacement beneath `root`: opens parent
    /// directories with `O_NOFOLLOW`, refuses a symlink leaf, writes and syncs
    /// a temp file via `openat(O_CREAT|O_EXCL|O_NOFOLLOW)`, and commits via
    /// `renameat` on the same verified parent descriptor.
    fn replace_file_beneath(
        root: &Path,
        path: &Path,
        data: &[u8],
        before_commit: impl FnOnce(),
    ) -> VfsResult<()> {
        use rustix::fs::{AtFlags, FileType, Mode, OFlags, fsync, openat, renameat, statat, unlinkat};
        use rustix::io::Errno;
        use std::io::Write;

        let (dir, leaf) = Self::open_parent_beneath(root, path, true)?;
        let existing_mode = match statat(&dir, leaf.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let kind = FileType::from_raw_mode(st.st_mode);
                if kind == FileType::Symlink {
                    return Err(VfsError::permission_denied(format!(
                        "{}: refusing to write through a symlink in /config",
                        path.display()
                    )));
                }
                if kind != FileType::RegularFile {
                    let fd = openat(
                        &dir,
                        leaf.as_c_str(),
                        OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|e| VfsError::from(std::io::Error::from(e)))?;
                    let mut file = std::fs::File::from(fd);
                    before_commit();
                    return file.write_all(data).map_err(VfsError::from);
                }
                Some(st.st_mode & 0o7777)
            }
            Err(Errno::NOENT) => None,
            Err(e) => return Err(VfsError::from(std::io::Error::from(e))),
        };
        let lossy = leaf.to_string_lossy();
        let mut keep = lossy.len().min(NAME_MAX - 37);
        while !lossy.is_char_boundary(keep) {
            keep -= 1;
        }
        let temp_name = format!(".{}.kj-{}", &lossy[..keep], uuid::Uuid::new_v4().simple());
        let temp = std::ffi::CString::new(temp_name).map_err(|_| VfsError::permission_denied("invalid temp name"))?;
        let mode = Mode::from_raw_mode(existing_mode.unwrap_or(0o644));
        let fd = openat(
            &dir,
            temp.as_c_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )
        .map_err(|e| VfsError::from(std::io::Error::from(e)))?;
        let written = (|| -> VfsResult<()> {
            let mut file = std::fs::File::from(fd);
            file.write_all(data).map_err(VfsError::from)?;
            file.sync_all().map_err(VfsError::from)?;
            drop(file);
            before_commit();
            renameat(&dir, temp.as_c_str(), &dir, leaf.as_c_str())
                .map_err(|e| VfsError::from(std::io::Error::from(e)))
        })();
        if written.is_err() {
            let _ = unlinkat(&dir, temp.as_c_str(), AtFlags::empty());
        }
        written?;
        if let Err(e) = fsync(&dir) {
            tracing::warn!(path = %path.display(), error = %e, "directory sync failed after replacing /config file");
        }
        Ok(())
    }

    /// Convert std::fs::Metadata to FileAttr.
    /// The blocking body of [`VfsOps::write_all`]; `target` is already
    /// resolved, so a live link has become its target and a link still here
    /// is dangling.
    ///
    /// `before_commit` runs once the temporary file is durable, just before
    /// the rename that makes it the file.
    fn replace_file(target: &Path, data: &[u8], before_commit: impl FnOnce()) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mode = match std::fs::symlink_metadata(target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} is a dangling link; refusing to write through it", target.display()),
                ));
            }
            Ok(meta) if !meta.is_file() => {
                let mut file = std::fs::OpenOptions::new().write(true).open(target)?;
                before_commit();
                return file.write_all(data);
            }
            Ok(meta) => Some(meta.permissions().mode() & 0o7777),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", target.display()),
            ));
        };
        std::fs::create_dir_all(parent)?;
        // The temporary name must stay within NAME_MAX (255 bytes) even when
        // the target's name is at the limit: ".", ".kj-", and 32 hex digits
        // take 37 bytes.
        let lossy = name.to_string_lossy();
        let mut keep = lossy.len().min(NAME_MAX - 37);
        while !lossy.is_char_boundary(keep) {
            keep -= 1;
        }
        let temp = parent.join(format!(".{}.kj-{}", &lossy[..keep], uuid::Uuid::new_v4().simple()));

        let written = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&temp)?;
            if let Some(mode) = mode {
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            file.write_all(data)?;
            file.sync_all()?;
            before_commit();
            std::fs::rename(&temp, target)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written?;
        // The file is replaced and visible. A directory sync that fails only
        // leaves the rename not yet durable, so the write still succeeded.
        if let Err(e) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
            tracing::warn!(path = %target.display(), error = %e, "directory sync failed after replacing file");
        }
        Ok(())
    }

    /// Identity and content stamp of a file: `None` when absent.
    fn stamp(target: &Path) -> Option<Stamp> {
        let meta = std::fs::symlink_metadata(target).ok()?;
        Some(Stamp::of(&meta))
    }

    // Samples the preimage, then commits. A file with one name is replaced
    // through `replace_file`, so a failed write leaves the earlier file whole.
    // A file with other hard links is rewritten in place, so every name sees
    // the update; that rewrite can leave the file truncated if it fails.
    // `target` is already resolved: a live link has become its target and a
    // link still here is dangling, which `replace_file` refuses.
    //
    // The returned preimage is `Unavailable` when the file changed between the
    // sample and the commit, since the sampled text no longer describes what
    // was replaced. `before_commit` runs after the data is staged, just before
    // the commit.
    fn write_mounted_file(
        target: &Path, data: &[u8], capture: Option<usize>, before_commit: impl FnOnce(),
    ) -> std::io::Result<FilePreimage> {
        let meta = std::fs::symlink_metadata(target);
        let (mut before, sampled) = match (&meta, capture) {
            (Ok(meta), Some(limit)) if meta.is_file() => Self::read_text_preimage(target, meta, limit),
            (Err(e), Some(_)) if e.kind() == std::io::ErrorKind::NotFound => (FilePreimage::Missing, None),
            _ => (FilePreimage::Unavailable, None),
        };
        let mut unchanged = true;
        let commit = || {
            before_commit();
            unchanged = Self::stamp(target) == sampled;
        };
        match meta {
            Ok(meta) if meta.is_file() && meta.nlink() > 1 => {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new().write(true).open(target)?;
                commit();
                file.set_len(0)?;
                file.write_all(data)?;
                file.sync_all()?;
            }
            _ => Self::replace_file(target, data, commit)?,
        }
        if !unchanged {
            before = FilePreimage::Unavailable;
        }
        Ok(before)
    }

    /// The preimage text with the stamp it was read at, or `Unavailable`.
    fn read_text_preimage(
        path: &Path, expected: &std::fs::Metadata, limit: usize,
    ) -> (FilePreimage, Option<Stamp>) {
        use std::io::Read;
        use rustix::fs::{Mode, OFlags, open};

        let file: std::fs::File = match open(
            path, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty(),
        ) {
            Ok(fd) => fd.into(),
            Err(_) => return (FilePreimage::Unavailable, None),
        };
        let read = || {
            let metadata = file.metadata().ok()?;
            if !metadata.is_file() || metadata.len() > limit as u64
                || (metadata.dev(), metadata.ino()) != (expected.dev(), expected.ino())
            {
                return None;
            }
            let mut bytes = Vec::new();
            file.take((limit as u64).saturating_add(1)).read_to_end(&mut bytes).ok()?;
            let current = std::fs::symlink_metadata(path).ok()?;
            if (metadata.dev(), metadata.ino(), metadata.ctime(), metadata.ctime_nsec(), metadata.len())
                != (current.dev(), current.ino(), current.ctime(), current.ctime_nsec(), current.len())
                || bytes.len() as u64 != metadata.len() || bytes.contains(&0)
            {
                return None;
            }
            Some((String::from_utf8(bytes).ok()?, Stamp::of(&metadata)))
        };
        match read() {
            Some((text, stamp)) => (FilePreimage::Text(text), Some(stamp)),
            None => (FilePreimage::Unavailable, None),
        }
    }

    fn metadata_to_attr(meta: &std::fs::Metadata) -> FileAttr {
        let kind = if meta.is_dir() {
            FileType::Directory
        } else if meta.file_type().is_symlink() {
            FileType::Symlink
        } else {
            FileType::File
        };

        let mtime = meta
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        // Host files have no version counter, so derive the coherence stamp from
        // mtime-nanos: it advances with every external edit (which is exactly
        // when the cache must reload) and matches the pre-generation behaviour
        // that compared mtime directly. Nanosecond host mtime resolution makes
        // same-stamp collisions vanishingly rare in practice.
        let generation = mtime
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);

        FileAttr {
            size: meta.len(),
            kind,
            perm: meta.permissions().mode(),
            mtime,
            generation,
            atime: meta.accessed().ok(),
            ctime: meta.created().ok(),
            nlink: Some(meta.nlink() as u32),
            blocks: Some(meta.blocks()),
            uid: Some(meta.uid()),
            gid: Some(meta.gid()),
        }
    }
}

#[async_trait]
impl VfsOps for LocalBackend {
    /// `lstat`, not `stat`: a symlink reports as a symlink, whether or not it
    /// resolves. Resolving with [`Self::resolve`] first would follow the final
    /// component, leaving `symlink_metadata` to describe the *target* — so a
    /// working link came back as its target's type and only a dangling one
    /// came back as a link. Callers dispatch on `is_dir()`, so that split
    /// decided whether a directory link was removed as a link or as a
    /// directory.
    async fn getattr(&self, path: &Path) -> VfsResult<FileAttr> {
        let full_path = self.resolve_nofollow(path).await?;
        let meta = fs::symlink_metadata(&full_path)
            .await
            .map_err(VfsError::from)?;
        Ok(Self::metadata_to_attr(&meta))
    }

    async fn readdir(&self, path: &Path) -> VfsResult<Vec<DirEntry>> {
        let full_path = self.resolve(path).await?;
        let mut entries = Vec::new();
        let mut dir = fs::read_dir(&full_path).await.map_err(VfsError::from)?;

        while let Some(entry) = dir.next_entry().await.map_err(VfsError::from)? {
            let file_type = entry.file_type().await.map_err(VfsError::from)?;
            let kind = if file_type.is_dir() {
                FileType::Directory
            } else if file_type.is_symlink() {
                FileType::Symlink
            } else {
                FileType::File
            };

            entries.push(DirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                kind,
            });
        }

        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        let full_path = self.resolve(path).await?;
        let mut file = fs::File::open(&full_path).await.map_err(VfsError::from)?;

        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(VfsError::from)?;

        // `size` is client-supplied; never allocate more than the file can yield.
        let remaining = file
            .metadata()
            .await
            .map_err(VfsError::from)?
            .len()
            .saturating_sub(offset);
        let mut buffer = vec![0u8; u64::from(size).min(remaining) as usize];
        let bytes_read = file.read(&mut buffer).await.map_err(VfsError::from)?;
        buffer.truncate(bytes_read);

        Ok(buffer)
    }

    /// Read the whole file, following symlinks. Overridden because the trait
    /// default sizes the read from `getattr`, which here is lstat-like
    /// (`symlink_metadata`) and reports the *link-path* length for a symlink —
    /// the default would then cap the followed read at that size and truncate a
    /// link to a longer file. `resolve` canonicalizes (follows the link) and we
    /// read to EOF, so the size comes from the real target. A dangling link
    /// fails loud here (canonicalize errors), not as truncated/empty content.
    async fn read_all(&self, path: &Path) -> VfsResult<Vec<u8>> {
        let full_path = self.resolve(path).await?;
        fs::read(&full_path).await.map_err(VfsError::from)
    }

    /// Reads the link itself, so the final component is never followed — and
    /// containment covers the whole path, not just a literal `..` in its
    /// text. The hand-rolled check this replaces only ran when the path
    /// *spelled* a `..`, so an intermediate link pointing outside the mount
    /// carried the read out of it with no `..` and no race.
    async fn readlink(&self, path: &Path) -> VfsResult<PathBuf> {
        let full_path = self.resolve_nofollow(path).await?;
        fs::read_link(&full_path).await.map_err(VfsError::from)
    }

    async fn write(&self, path: &Path, offset: u64, data: &[u8]) -> VfsResult<u32> {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};

        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            let data_owned = data.to_vec();
            return tokio::task::spawn_blocking(move || -> VfsResult<u32> {
                use rustix::fs::{Mode, OFlags, openat};
                use std::io::{Seek, SeekFrom, Write};
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, false)?;
                let fd = openat(
                    &dir,
                    leaf.as_c_str(),
                    OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| match e {
                    rustix::io::Errno::LOOP => VfsError::permission_denied(format!(
                        "{}: refusing to write through a symlink in /config",
                        path_owned.display()
                    )),
                    other => VfsError::from(std::io::Error::from(other)),
                })?;
                let mut file = std::fs::File::from(fd);
                file.seek(SeekFrom::Start(offset)).map_err(VfsError::from)?;
                file.write_all(&data_owned).map_err(VfsError::from)?;
                file.flush().map_err(VfsError::from)?;
                Ok(data_owned.len() as u32)
            })
            .await
            .map_err(|e| VfsError::other(format!("write: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve(path).await?;
        let _guard = self.lock_mutation(&full_path).await;
        let _inode = self.lock_inode(&full_path).await;

        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&full_path)
            .await
            .map_err(VfsError::from)?;

        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(VfsError::from)?;

        file.write_all(data).await.map_err(VfsError::from)?;
        // Await the host write; Tokio may accept bytes into its own buffer first.
        file.flush().await.map_err(VfsError::from)?;

        Ok(data.len() as u32)
    }

    /// Replaces the whole file, so a write that fails partway leaves the
    /// earlier contents on disk. The bytes go to a temporary file in the same
    /// directory, which takes the old file's mode, is synced, and is renamed
    /// over the target. A write through a link replaces the link's target.
    ///
    /// A device or FIFO is written where it is: it has no contents to lose.
    /// A directory the kernel cannot write fails the write, even when the file
    /// itself is writable, because the temporary file has nowhere to go.
    /// Replacing a file detaches it from its other hard links.
    async fn write_all(&self, path: &Path, data: &[u8]) -> VfsResult<()> {
        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            let data = data.to_vec();
            return tokio::task::spawn_blocking(move || {
                Self::replace_file_beneath(&root, &path_owned, &data, || {})
            })
            .await
            .map_err(|e| VfsError::other(format!("write_all: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve(path).await?;
        let guard = self.lock_mutation(&full_path).await;
        let data = data.to_vec();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            Self::replace_file(&full_path, &data, || {})
        })
        .await
        .map_err(|e| VfsError::other(format!("write_all: blocking task join failed: {e}")))?
        .map_err(VfsError::from)
    }

    async fn write_all_with_preimage(
        &self, path: &Path, data: &[u8], limit: Option<usize>,
    ) -> VfsResult<FilePreimage> {
        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            let data = data.to_vec();
            return tokio::task::spawn_blocking(move || -> VfsResult<FilePreimage> {
                use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
                use std::io::Read;
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, true)?;
                let before = match (statat(&dir, leaf.as_c_str(), AtFlags::SYMLINK_NOFOLLOW), limit) {
                    (Ok(st), Some(limit)) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                        && (st.st_size as u64) <= limit as u64 =>
                    {
                        match openat(&dir, leaf.as_c_str(), OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
                            Ok(fd) => {
                                let mut bytes = Vec::new();
                                let ok = std::fs::File::from(fd).take((limit as u64).saturating_add(1)).read_to_end(&mut bytes).is_ok();
                                if ok && !bytes.contains(&0) {
                                    String::from_utf8(bytes).map(FilePreimage::Text).unwrap_or(FilePreimage::Unavailable)
                                } else {
                                    FilePreimage::Unavailable
                                }
                            }
                            Err(_) => FilePreimage::Unavailable,
                        }
                    }
                    (Err(rustix::io::Errno::NOENT), Some(_)) => FilePreimage::Missing,
                    _ => FilePreimage::Unavailable,
                };
                Self::replace_file_beneath(&root, &path_owned, &data, || {})?;
                Ok(before)
            })
            .await
            .map_err(|e| VfsError::other(format!("write_all: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve(path).await?;
        let lexical = self.root.join(path.strip_prefix("/").unwrap_or(path));
        let capture = limit.filter(|_| self.is_workspace() && full_path == lexical);
        let guard = self.lock_mutation(&full_path).await;
        let inode = self.lock_inode(&full_path).await;
        let data = data.to_vec();
        tokio::task::spawn_blocking(move || {
            let _guards = (guard, inode);
            Self::write_mounted_file(&full_path, &data, capture, || {})
        })
            .await
            .map_err(|e| VfsError::other(format!("write_all: blocking task join failed: {e}")))?
            .map_err(VfsError::from)
    }

    async fn create(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            return tokio::task::spawn_blocking(move || -> VfsResult<FileAttr> {
                use rustix::fs::{Mode, OFlags, openat};
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, true)?;
                let fd = openat(
                    &dir,
                    leaf.as_c_str(),
                    OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::from_raw_mode(mode),
                )
                .map_err(|e| VfsError::from(std::io::Error::from(e)))?;
                let meta = std::fs::File::from(fd).metadata().map_err(VfsError::from)?;
                Ok(Self::metadata_to_attr(&meta))
            })
            .await
            .map_err(|e| VfsError::other(format!("create: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve(path).await?;
        let _guard = self.lock_mutation(&full_path).await;

        // Ensure parent directory exists
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).await.map_err(VfsError::from)?;
        }

        // Create file with specified mode. `tokio::fs::OpenOptions` has a
        // direct `mode()` (unix) and `create_new()`, so this needs no
        // `spawn_blocking` of its own.
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&full_path)
            .await
            .map_err(VfsError::from)?;

        let meta = file.metadata().await.map_err(VfsError::from)?;
        Ok(Self::metadata_to_attr(&meta))
    }

    async fn mkdir(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            return tokio::task::spawn_blocking(move || -> VfsResult<FileAttr> {
                use rustix::fs::{Mode, OFlags, mkdirat, openat};
                use rustix::io::Errno;
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, true)?;
                match mkdirat(&dir, leaf.as_c_str(), Mode::from_raw_mode(mode)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(VfsError::from(std::io::Error::from(e))),
                }
                let fd = openat(
                    &dir,
                    leaf.as_c_str(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| match e {
                    Errno::LOOP | Errno::NOTDIR => VfsError::permission_denied(format!(
                        "{}: refusing symlink directory in /config",
                        path_owned.display()
                    )),
                    other => VfsError::from(std::io::Error::from(other)),
                })?;
                let meta = std::fs::File::from(fd).metadata().map_err(VfsError::from)?;
                Ok(Self::metadata_to_attr(&meta))
            })
            .await
            .map_err(|e| VfsError::other(format!("mkdir: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve(path).await?;
        let _guard = self.lock_mutation(&full_path).await;

        // `tokio::fs::DirBuilder` has a direct `mode()` (unix), so this
        // needs no `spawn_blocking` of its own either.
        fs::DirBuilder::new()
            .mode(mode)
            .recursive(true)
            .create(&full_path)
            .await
            .map_err(VfsError::from)?;

        let meta = fs::metadata(&full_path).await.map_err(VfsError::from)?;
        Ok(Self::metadata_to_attr(&meta))
    }

    async fn unlink(&self, path: &Path) -> VfsResult<()> {
        self.check_writable()?;
        Self::refuse_mount_root(path)?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            return tokio::task::spawn_blocking(move || -> VfsResult<()> {
                use rustix::fs::{AtFlags, unlinkat};
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, false)?;
                unlinkat(&dir, leaf.as_c_str(), AtFlags::empty())
                    .map_err(|e| VfsError::from(std::io::Error::from(e)))
            })
            .await
            .map_err(|e| VfsError::other(format!("unlink: blocking task join failed: {e}")))?;
        }
        // NOT `resolve()` — it canonicalizes the final component, so deleting a
        // symlink would delete what it points at.
        let full_path = self.resolve_nofollow(path).await?;
        let _guard = self.lock_mutation(&full_path).await;
        fs::remove_file(&full_path).await.map_err(VfsError::from)
    }

    /// Removes the directory named, never what a link points at. `resolve`
    /// would canonicalize a directory link to its target and remove that,
    /// leaving the link behind; on the composed rc tree removing one context
    /// type's link would take the directory every other type shares. A
    /// `rmdir` aimed at a symlink fails (`ENOTDIR`), which is the POSIX
    /// answer — remove the link with `unlink`.
    async fn rmdir(&self, path: &Path) -> VfsResult<()> {
        self.check_writable()?;
        Self::refuse_mount_root(path)?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            return tokio::task::spawn_blocking(move || -> VfsResult<()> {
                use rustix::fs::{AtFlags, unlinkat};
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, false)?;
                unlinkat(&dir, leaf.as_c_str(), AtFlags::REMOVEDIR)
                    .map_err(|e| VfsError::from(std::io::Error::from(e)))
            })
            .await
            .map_err(|e| VfsError::other(format!("rmdir: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve_nofollow(path).await?;
        let _guard = self.lock_mutation(&full_path).await;
        fs::remove_dir(&full_path).await.map_err(VfsError::from)
    }

    /// Moves the names given, never what they point at. `resolve` would
    /// canonicalize both ends, so renaming a symlink moved its *target* and
    /// left the link behind — the same defect `unlink`, `rmdir` and
    /// `getattr` carried, in the operation that also has a destination.
    ///
    /// There is deliberately no identity fast-path. `fs::rename` on one name
    /// spelled two ways is already a POSIX no-op that keeps the file; a guard
    /// that compared the two spellings itself would have to fold `..` exactly
    /// as the kernel does, and one that drops those components instead turns
    /// a self-rename into a destination-clearing move.
    async fn rename(&self, from: &Path, to: &Path) -> VfsResult<()> {
        self.check_writable()?;
        Self::refuse_mount_root(from)?;
        Self::refuse_mount_root(to)?;
        if self.no_symlinks {
            let root = self.root.clone();
            let from_owned = from.to_path_buf();
            let to_owned = to.to_path_buf();
            return tokio::task::spawn_blocking(move || -> VfsResult<()> {
                use rustix::fs::renameat;
                let (from_dir, from_leaf) = Self::open_parent_beneath(&root, &from_owned, false)?;
                let (to_dir, to_leaf) = Self::open_parent_beneath(&root, &to_owned, true)?;
                renameat(&from_dir, from_leaf.as_c_str(), &to_dir, to_leaf.as_c_str())
                    .map_err(|e| VfsError::from(std::io::Error::from(e)))
            })
            .await
            .map_err(|e| VfsError::other(format!("rename: blocking task join failed: {e}")))?;
        }
        let from_path = self.resolve_nofollow(from).await?;
        let to_path = self.resolve_nofollow(to).await?;
        let _guards = self.lock_rename(&from_path, &to_path).await;

        // Ensure parent of destination exists
        if let Some(parent) = to_path.parent() {
            fs::create_dir_all(parent).await.map_err(VfsError::from)?;
        }

        fs::rename(&from_path, &to_path)
            .await
            .map_err(VfsError::from)
    }

    async fn truncate(&self, path: &Path, size: u64) -> VfsResult<()> {
        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            return tokio::task::spawn_blocking(move || -> VfsResult<()> {
                use rustix::fs::{Mode, OFlags, openat};
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, false)?;
                let fd = openat(
                    &dir,
                    leaf.as_c_str(),
                    OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| match e {
                    rustix::io::Errno::LOOP => VfsError::permission_denied(format!(
                        "{}: refusing to truncate through a symlink in /config",
                        path_owned.display()
                    )),
                    other => VfsError::from(std::io::Error::from(other)),
                })?;
                std::fs::File::from(fd).set_len(size).map_err(VfsError::from)
            })
            .await
            .map_err(|e| VfsError::other(format!("truncate: blocking task join failed: {e}")))?;
        }
        let full_path = self.resolve(path).await?;
        let _guard = self.lock_mutation(&full_path).await;
        let _inode = self.lock_inode(&full_path).await;

        let file = fs::OpenOptions::new()
            .write(true)
            .open(&full_path)
            .await
            .map_err(VfsError::from)?;

        file.set_len(size).await.map_err(VfsError::from)
    }

    async fn setattr(&self, path: &Path, attr: SetAttr) -> VfsResult<FileAttr> {
        self.check_writable()?;
        if self.no_symlinks {
            let root = self.root.clone();
            let path_owned = path.to_path_buf();
            tokio::task::spawn_blocking(move || -> VfsResult<()> {
                use rustix::fs::{AtFlags, Mode, OFlags, fstat, openat, statat};
                let (dir, leaf) = Self::open_parent_beneath(&root, &path_owned, false)?;
                if attr.uid.is_some() || attr.gid.is_some() {
                    let st = statat(&dir, leaf.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
                        .map_err(|e| VfsError::from(std::io::Error::from(e)))?;
                    if attr.changes_owner(Some(st.st_uid), Some(st.st_gid)) {
                        return Err(VfsError::permission_denied(format!(
                            "{}: changing the owner or group is not supported",
                            path_owned.display()
                        )));
                    }
                }
                let fd = openat(
                    &dir,
                    leaf.as_c_str(),
                    OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| match e {
                    rustix::io::Errno::LOOP => VfsError::permission_denied(format!(
                        "{}: refusing to modify attributes through a symlink in /config",
                        path_owned.display()
                    )),
                    other => VfsError::from(std::io::Error::from(other)),
                })?;
                let file = std::fs::File::from(fd);
                if let Some(size) = attr.size {
                    file.set_len(size).map_err(VfsError::from)?;
                }
                if let Some(perm) = attr.perm {
                    file.set_permissions(std::fs::Permissions::from_mode(perm))
                        .map_err(VfsError::from)?;
                }
                if attr.mtime.is_some() || attr.atime.is_some() {
                    let mut times = std::fs::FileTimes::new();
                    if let Some(mtime) = attr.mtime {
                        times = times.set_modified(mtime);
                    }
                    if let Some(atime) = attr.atime {
                        times = times.set_accessed(atime);
                    }
                    file.set_times(times).map_err(VfsError::from)?;
                }
                let _ = fstat(&file);
                Ok(())
            })
            .await
            .map_err(|e| VfsError::other(format!("setattr: blocking task join failed: {e}")))??;
            return self.getattr(path).await;
        }
        let full_path = self.resolve(path).await?;
        let _guard = self.lock_mutation(&full_path).await;
        let _inode = self.lock_inode(&full_path).await;

        // Owner and group cannot be changed here. Refuse before anything else
        // is applied, so no part of a refused request takes effect.
        if attr.uid.is_some() || attr.gid.is_some() {
            let held = fs::metadata(&full_path).await.map_err(VfsError::from)?;
            if attr.changes_owner(Some(held.uid()), Some(held.gid())) {
                return Err(VfsError::permission_denied(format!(
                    "{}: changing the owner or group is not supported",
                    path.display()
                )));
            }
        }

        // Handle size
        if let Some(size) = attr.size {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&full_path)
                .await
                .map_err(VfsError::from)?;
            file.set_len(size).await.map_err(VfsError::from)?;
        }

        // Handle permissions
        if let Some(perm) = attr.perm {
            let permissions = std::fs::Permissions::from_mode(perm);
            fs::set_permissions(&full_path, permissions)
                .await
                .map_err(VfsError::from)?;
        }

        // Handle times via std's stable `File::set_times`/`FileTimes` — mtime
        // is load-bearing for `FileDocumentCache` staleness detection, so a
        // no-op here silently breaks cache coherence (the cache would keep
        // serving a stale snapshot after an explicit setattr). tokio::fs has
        // no async wrapper for set_times; run the syscall on the blocking
        // pool the way tokio's own fs ops do internally.
        if attr.mtime.is_some() || attr.atime.is_some() {
            let full_path = full_path.clone();
            let mtime = attr.mtime;
            let atime = attr.atime;
            tokio::task::spawn_blocking(move || {
                let file = std::fs::OpenOptions::new().write(true).open(&full_path)?;
                let mut times = std::fs::FileTimes::new();
                if let Some(mtime) = mtime {
                    times = times.set_modified(mtime);
                }
                if let Some(atime) = atime {
                    times = times.set_accessed(atime);
                }
                file.set_times(times)
            })
            .await
            .map_err(|e| VfsError::other(format!("setattr: blocking task join failed: {e}")))?
            .map_err(VfsError::from)?;
        }

        self.getattr(path).await
    }

    /// `path` is the link to create, `target` is the text it will hold.
    /// Resolved without following the final component: the name being created
    /// is a name, not something to chase.
    async fn symlink(&self, path: &Path, target: &Path) -> VfsResult<FileAttr> {
        self.check_writable()?;
        if self.no_symlinks {
            return Err(VfsError::permission_denied(format!(
                "{}: symlinks are refused in /config trees",
                path.display()
            )));
        }
        let full_path = self.resolve_nofollow(path).await?;
        let _guard = self.lock_mutation(&full_path).await;

        // Ensure parent directory exists
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).await.map_err(VfsError::from)?;
        }

        std::os::unix::fs::symlink(target, &full_path).map_err(VfsError::from)?;

        self.getattr(path).await
    }

    async fn link(&self, oldpath: &Path, newpath: &Path) -> VfsResult<FileAttr> {
        self.check_writable()?;
        if self.no_symlinks {
            return Err(VfsError::permission_denied(format!(
                "{}: hard links are refused in /config trees",
                newpath.display()
            )));
        }
        // A hard link gives a file a second name, and callers judge the
        // source by the name they were given: following a link here would
        // name a file they never judged.
        let old_full = self.resolve_nofollow(oldpath).await?;
        if fs::symlink_metadata(&old_full).await.map_err(VfsError::from)?.file_type().is_symlink() {
            return Err(VfsError::permission_denied(format!(
                "{}: a symbolic link cannot be hard linked; link the file it names",
                oldpath.display()
            )));
        }
        let new_full = self.resolve(newpath).await?;
        let _guards = self.lock_rename(&old_full, &new_full).await;

        // Ensure parent of new path exists
        if let Some(parent) = new_full.parent() {
            fs::create_dir_all(parent).await.map_err(VfsError::from)?;
        }

        fs::hard_link(&old_full, &new_full)
            .await
            .map_err(VfsError::from)?;

        self.getattr(newpath).await
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn opaque_to_sweeps(&self) -> bool {
        self.opaque
    }

    async fn statfs(&self) -> VfsResult<StatFs> {
        #[cfg(unix)]
        {
            use rustix::fs::statvfs;

            let stat = statvfs(&self.root).map_err(|e| VfsError::from(std::io::Error::from(e)))?;

            Ok(StatFs {
                blocks: stat.f_blocks,
                bfree: stat.f_bfree,
                bavail: stat.f_bavail,
                files: stat.f_files,
                ffree: stat.f_ffree,
                bsize: stat.f_bsize as u32,
                namelen: stat.f_namemax as u32,
                frsize: stat.f_frsize as u32,
            })
        }

        #[cfg(not(unix))]
        {
            Ok(StatFs::default())
        }
    }

    fn real_root(&self) -> Option<PathBuf> {
        // Root is canonicalized at construction; a 1:1 host-directory view.
        Some(self.root.clone())
    }

    fn is_workspace(&self) -> bool {
        self.workspace && !self.read_only
    }

    async fn real_path(&self, path: &Path) -> VfsResult<Option<PathBuf>> {
        // Strip leading slash if present
        let path = path.strip_prefix("/").unwrap_or(path);
        let full = self.root.join(path);

        // Use dunce for clean canonical paths (no \\?\ on Windows)
        let canonical = dunce::canonicalize(&full).map_err(VfsError::from)?;

        // Security check: ensure path is under root
        let canonical_root = dunce::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        if !canonical.starts_with(&canonical_root) {
            return Err(VfsError::PermissionDenied(format!(
                "path escapes mount root: {}",
                path.display()
            )));
        }

        Ok(Some(canonical))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn setup() -> (LocalBackend, TempDir) {
        let dir = TempDir::new().unwrap();
        let backend = LocalBackend::new(dir.path());
        (backend, dir)
    }

    /// A huge client-chosen `size` must not size the buffer.
    #[tokio::test]
    async fn read_with_huge_size_returns_only_the_file() {
        let (backend, _dir) = setup().await;
        backend.create(Path::new("small.txt"), 0o644).await.unwrap();
        backend.write(Path::new("small.txt"), 0, b"hello").await.unwrap();
        let data = backend.read(Path::new("small.txt"), 1, u32::MAX).await.unwrap();
        assert_eq!(data, b"ello");
        let past = backend.read(Path::new("small.txt"), 99, u32::MAX).await.unwrap();
        assert!(past.is_empty());
    }

    #[tokio::test]
    async fn test_create_and_read() {
        let (backend, _dir) = setup().await;

        backend.create(Path::new("test.txt"), 0o644).await.unwrap();
        backend
            .write(Path::new("test.txt"), 0, b"hello world")
            .await
            .unwrap();

        let data = backend.read(Path::new("test.txt"), 0, 100).await.unwrap();
        assert_eq!(data, b"hello world");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn write_reports_the_host_failure_before_returning() {
        let backend = LocalBackend::new("/dev");
        let error = backend.write(Path::new("full"), 0, b"must reach the host").await
            .expect_err("buffered acceptance must not hide a failed host write");
        assert!(error.to_string().contains("No space left"), "{error}");
    }

    /// `write_all` puts a new file in place of the old one and never rewrites
    /// the old one's bytes, so a write that fails partway leaves the earlier
    /// contents on disk. A reader that opened the old file keeps reading the
    /// old contents. Falsified by truncating and rewriting in place.
    #[tokio::test]
    async fn write_all_replaces_the_file_instead_of_rewriting_it() {
        use std::io::{Read, Seek};
        let (backend, dir) = setup().await;
        std::fs::write(dir.path().join("notes.txt"), b"earlier contents").unwrap();
        let mut earlier = std::fs::File::open(dir.path().join("notes.txt")).unwrap();

        backend.write_all(Path::new("notes.txt"), b"new").await.unwrap();

        let mut seen = String::new();
        earlier.rewind().unwrap();
        earlier.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "earlier contents", "the old file was rewritten in place");
        assert_eq!(std::fs::read(dir.path().join("notes.txt")).unwrap(), b"new");
    }

    /// The replacement keeps the file's mode, and the temporary file does not
    /// outlive the write.
    #[tokio::test]
    async fn write_all_keeps_the_mode_and_leaves_no_temporary_file() {
        let (backend, dir) = setup().await;
        let script = dir.path().join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();

        backend.write_all(Path::new("run.sh"), b"#!/bin/sh\necho hi\n").await.unwrap();

        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("run.sh")]);
    }

    /// A new file appears whole, with its missing parents created, as before.
    #[tokio::test]
    async fn write_all_creates_a_missing_file_and_its_parents() {
        let (backend, dir) = setup().await;
        backend.write_all(Path::new("a/b/new.txt"), b"fresh").await.unwrap();
        assert_eq!(std::fs::read(dir.path().join("a/b/new.txt")).unwrap(), b"fresh");
    }

    /// Through a live link the target is replaced and the link stays a link.
    #[tokio::test]
    async fn write_all_through_a_link_replaces_the_target() {
        let (backend, dir) = setup().await;
        std::fs::write(dir.path().join("target.txt"), b"old").unwrap();
        std::os::unix::fs::symlink("target.txt", dir.path().join("link")).unwrap();

        backend.write_all(Path::new("link"), b"new").await.unwrap();

        assert!(std::fs::symlink_metadata(dir.path().join("link")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(dir.path().join("target.txt")).unwrap(), b"new");
    }

    /// A device has no contents to lose and cannot be renamed over, so it is
    /// written where it is: `/dev/full` reports its own failure, not one from
    /// creating a temporary file in `/dev`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn write_all_writes_a_device_in_place() {
        let backend = LocalBackend::new("/dev");
        backend.write_all(Path::new("null"), b"discarded").await.unwrap();
        let error = backend.write_all(Path::new("full"), b"must reach the host").await
            .expect_err("/dev/full refuses every write");
        assert!(error.to_string().contains("No space left"), "{error}");
    }

    #[tokio::test]
    async fn test_partial_read() {
        let (backend, _dir) = setup().await;

        backend.create(Path::new("test.txt"), 0o644).await.unwrap();
        backend
            .write(Path::new("test.txt"), 0, b"hello world")
            .await
            .unwrap();

        let data = backend.read(Path::new("test.txt"), 6, 5).await.unwrap();
        assert_eq!(data, b"world");
    }

    #[tokio::test]
    async fn test_mkdir_and_readdir() {
        let (backend, _dir) = setup().await;

        backend.mkdir(Path::new("subdir"), 0o755).await.unwrap();
        backend
            .create(Path::new("subdir/file.txt"), 0o644)
            .await
            .unwrap();
        backend.create(Path::new("root.txt"), 0o644).await.unwrap();

        let entries = backend.readdir(Path::new("")).await.unwrap();
        let names: Vec<_> = entries.iter().map(|e| &e.name).collect();
        assert!(names.contains(&&"subdir".to_string()));
        assert!(names.contains(&&"root.txt".to_string()));
    }

    #[tokio::test]
    async fn test_read_only() {
        let (mut backend, _dir) = setup().await;
        backend.set_read_only(true);

        let result = backend.create(Path::new("test.txt"), 0o644).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_opaque_defaults_false_and_is_settable() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!LocalBackend::new(dir.path()).opaque_to_sweeps());
        assert!(LocalBackend::new(dir.path()).opaque(true).opaque_to_sweeps());
    }

    /// A `readdir` on a directory that was never created — not even its
    /// parent — must report the typed `VfsError::NotFound`, not
    /// `VfsError::Io` wrapping `ENOENT`. This is the exact shape
    /// `rc::load_scripts` matches on to treat "no rc
    /// directory for this (type, verb)" as zero scripts rather than a
    /// failure; a host-backed mount reporting absence any other way defeats
    /// that match silently.
    #[tokio::test]
    async fn readdir_on_a_directory_with_no_ancestor_reports_typed_not_found() {
        let (backend, _dir) = setup().await;

        let result = backend.readdir(Path::new("nonexistent-type/create")).await;

        assert!(
            matches!(result, Err(VfsError::NotFound(_))),
            "expected VfsError::NotFound, got {result:?}"
        );
    }

    /// `statfs` builds its error by hand rather than through `?`, so it is
    /// the one place a host `ENOENT` can miss the `From<io::Error>`
    /// normalization and surface as `VfsError::Io`. A backend whose root has
    /// gone away must report absence the same way every other path does.
    #[tokio::test]
    async fn statfs_on_a_missing_root_reports_typed_not_found() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path().join("never-created");
        let backend = LocalBackend::new(&root);

        let result = backend.statfs().await;

        assert!(
            matches!(result, Err(VfsError::NotFound(_))),
            "expected VfsError::NotFound, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_path_escape_blocked() {
        let (backend, _dir) = setup().await;

        let result = backend.read(Path::new("../../../etc/passwd"), 0, 100).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_symlink() {
        let (backend, _dir) = setup().await;

        backend
            .create(Path::new("target.txt"), 0o644)
            .await
            .unwrap();
        backend
            .write(Path::new("target.txt"), 0, b"content")
            .await
            .unwrap();

        backend
            .symlink(Path::new("link.txt"), Path::new("target.txt"))
            .await
            .unwrap();

        let target = backend.readlink(Path::new("link.txt")).await.unwrap();
        assert_eq!(target, Path::new("target.txt"));
    }

    /// `read_all` through a symlink must return the *target's* full content, not
    /// truncate to the link-path length. The trait default sizes from `getattr`
    /// (lstat — link-path bytes), so a link to a longer file would read short;
    /// the override reads to EOF after following. Regression for that bug.
    #[tokio::test]
    async fn read_all_follows_symlink_without_truncating() {
        let (backend, _dir) = setup().await;
        // Body deliberately much longer than the link path ("l.txt" = 5 bytes).
        let body = b"this body is far longer than the link path name";
        backend.create(Path::new("target.txt"), 0o644).await.unwrap();
        backend.write(Path::new("target.txt"), 0, body).await.unwrap();
        backend
            .symlink(Path::new("l.txt"), Path::new("target.txt"))
            .await
            .unwrap();

        let got = backend.read_all(Path::new("l.txt")).await.unwrap();
        assert_eq!(got, body, "read_all truncated a followed symlink");
    }

    /// A path whose parent does not exist must not escape the mount root.
    ///
    /// `resolve`'s missing-parent fallback returns an un-normalized
    /// `root.join(path)`, and `Path::starts_with` compares components — so
    /// `<root>/../sibling` "starts with" `<root>` and passes containment. The
    /// fallback's own comment claims it "will fail on actual operation", but
    /// `create` calls `create_dir_all` on the parent first, so the write lands
    /// beside the root instead of failing.
    ///
    /// Falsified by removing the lexical `..` refusal from `resolve`.
    #[tokio::test]
    async fn a_missing_parent_cannot_escape_the_root_via_dotdot() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let backend = LocalBackend::new(&root);

        let result = backend
            .create(Path::new("../sibling/escaped.txt"), 0o644)
            .await;

        assert!(
            result.is_err(),
            "a `..` path with a missing parent must be refused"
        );
        assert!(
            !tmp.path().join("sibling").exists(),
            "create escaped the mount root and made a directory beside it"
        );
    }

    /// A missing parent reached THROUGH a symlink must not escape either.
    ///
    /// The lexical `..` refusal closes one escape; this is the other. When the
    /// parent does not exist, resolution appends the whole remainder to the
    /// root literally, so an intermediate symlink is never resolved and the
    /// component-wise containment check sees an inside-the-root path. `create`
    /// then `create_dir_all`s through the link, outside the root.
    ///
    /// Falsified by resolving a missing parent to a literal `root.join(path)`
    /// instead of canonicalizing the deepest ancestor that does exist.
    #[tokio::test]
    async fn a_symlinked_intermediate_cannot_escape_when_the_parent_is_missing() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let backend = LocalBackend::new(&root);

        let result = backend
            .create(Path::new("link/newdir/escaped.txt"), 0o644)
            .await;

        assert!(
            !outside.join("newdir").exists(),
            "created a directory outside the root through a symlinked intermediate"
        );
        assert!(result.is_err(), "the escape must be refused, not merely contained");
    }

    /// A DANGLING final link must not become a write target outside the root.
    ///
    /// `canonicalize` fails on a dangling link, so resolution puts it in the
    /// literal tail and containment sees an inside-the-root path. Whether that
    /// is exploitable is decided by the syscall: an `O_CREAT` without
    /// `O_EXCL` would follow the dangling chain and create the target outside.
    /// `create` uses `create_new` (`O_EXCL`) and `write`/`truncate` pass no
    /// `O_CREAT`, so every writing path here refuses instead of following.
    ///
    /// Pins that pairing. Falsified by relaxing `create_new` to `create`.
    #[tokio::test]
    async fn a_dangling_final_link_is_never_written_through() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        // Dangling: `outside/evil` does not exist yet.
        std::os::unix::fs::symlink("../outside/evil", root.join("link")).unwrap();
        let backend = LocalBackend::new(&root);

        let created = backend.create(Path::new("link"), 0o644).await;
        let written = backend.write_all(Path::new("link"), b"pwned").await;

        assert!(
            !outside.join("evil").exists(),
            "followed a dangling link and created the target outside the root"
        );
        assert!(created.is_err(), "create through a dangling link must refuse");
        assert!(written.is_err(), "write_all through a dangling link must refuse");
    }

    /// `unlink` on a symlink removes the LINK, never what it points at.
    ///
    /// `resolve()` canonicalizes the final component, so routing a delete
    /// through it hands `remove_file` the target's real path. The composed rc
    /// tree links many per-type names at one shared script, so deleting one
    /// link that way would take the script every other context type depends on.
    ///
    /// Falsified by routing `unlink` back through `resolve()`.
    #[tokio::test]
    async fn unlink_removes_the_link_not_its_target() {
        let (backend, dir) = setup().await;
        backend.create(Path::new("target.txt"), 0o644).await.unwrap();
        backend.write(Path::new("target.txt"), 0, b"keep me").await.unwrap();
        backend
            .symlink(Path::new("link.txt"), Path::new("target.txt"))
            .await
            .unwrap();

        backend.unlink(Path::new("link.txt")).await.unwrap();

        assert!(
            std::fs::symlink_metadata(dir.path().join("link.txt")).is_err(),
            "the link itself must be gone"
        );
        assert!(
            dir.path().join("target.txt").exists(),
            "unlink followed the link and deleted its target"
        );
    }

    #[tokio::test]
    async fn test_rename() {
        let (backend, _dir) = setup().await;

        backend.create(Path::new("old.txt"), 0o644).await.unwrap();
        backend
            .write(Path::new("old.txt"), 0, b"content")
            .await
            .unwrap();

        backend
            .rename(Path::new("old.txt"), Path::new("new.txt"))
            .await
            .unwrap();

        assert!(backend.getattr(Path::new("old.txt")).await.is_err());
        let data = backend.read(Path::new("new.txt"), 0, 100).await.unwrap();
        assert_eq!(data, b"content");
    }

    #[tokio::test]
    async fn test_truncate() {
        let (backend, _dir) = setup().await;

        backend.create(Path::new("test.txt"), 0o644).await.unwrap();
        backend
            .write(Path::new("test.txt"), 0, b"hello world")
            .await
            .unwrap();

        backend.truncate(Path::new("test.txt"), 5).await.unwrap();

        let data = backend.read(Path::new("test.txt"), 0, 100).await.unwrap();
        assert_eq!(data, b"hello");
    }

    #[tokio::test]
    async fn setattr_actually_sets_mtime() {
        // Regression: setattr used to open the file and discard the handle
        // without ever calling a timestamp syscall — a no-op dressed as
        // success. mtime is load-bearing for FileDocumentCache staleness
        // detection, so this must actually move the file's mtime.
        let (backend, _dir) = setup().await;
        backend.create(Path::new("test.txt"), 0o644).await.unwrap();

        let before = backend
            .getattr(Path::new("test.txt"))
            .await
            .unwrap()
            .mtime;
        let target = before + std::time::Duration::from_secs(3600);

        let mut attr = SetAttr::new();
        attr.mtime = Some(target);
        backend
            .setattr(Path::new("test.txt"), attr)
            .await
            .unwrap();

        let after = backend
            .getattr(Path::new("test.txt"))
            .await
            .unwrap()
            .mtime;
        assert_eq!(after, target, "setattr must actually set mtime, not no-op");
    }

    #[tokio::test]
    async fn test_hard_link() {
        let (backend, _dir) = setup().await;

        backend
            .create(Path::new("original.txt"), 0o644)
            .await
            .unwrap();
        backend
            .write(Path::new("original.txt"), 0, b"shared content")
            .await
            .unwrap();

        backend
            .link(Path::new("original.txt"), Path::new("linked.txt"))
            .await
            .unwrap();

        let data = backend.read(Path::new("linked.txt"), 0, 100).await.unwrap();
        assert_eq!(data, b"shared content");

        // Both should show nlink >= 2
        let attr = backend.getattr(Path::new("original.txt")).await.unwrap();
        assert!(attr.nlink.is_some_and(|n| n >= 2), "{:?}", attr.nlink);
    }

    #[tokio::test]
    async fn test_real_path() {
        let (backend, dir) = setup().await;

        // Create a file
        std::fs::write(dir.path().join("test.txt"), "hello").unwrap();

        // Resolve it
        let real = backend.real_path(Path::new("test.txt")).await.unwrap();
        assert!(real.is_some());
        let real = real.unwrap();
        assert!(real.is_absolute());
        assert!(real.ends_with("test.txt"));
    }

    #[tokio::test]
    async fn test_real_path_escape_prevention() {
        let (backend, _dir) = setup().await;

        // Attempt escape
        let result = backend.real_path(Path::new("../etc/passwd")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_real_path_nonexistent() {
        let (backend, _dir) = setup().await;

        // Non-existent path should error (can't canonicalize)
        let result = backend.real_path(Path::new("nonexistent.txt")).await;
        assert!(result.is_err());
    }

    // Part 4a: Path security tests

    #[tokio::test]
    async fn test_path_with_parent_dir_rejected() {
        let (backend, _dir) = setup().await;

        // Create a test file to ensure parent exists (for clearer error)
        backend.create(Path::new("test.txt"), 0o644).await.unwrap();

        // Attempt to escape via ..
        let result = backend.read(Path::new("../secret.txt"), 0, 100).await;
        assert!(result.is_err());

        // Verify the error is PathEscapesRoot
        match result {
            Err(VfsError::PathEscapesRoot(_)) => {} // Expected
            other => panic!("Expected PathEscapesRoot, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_normal_paths_succeed() {
        let (backend, _dir) = setup().await;

        // Create nested directory structure
        backend
            .mkdir(Path::new("subdir/nested"), 0o755)
            .await
            .unwrap();
        backend
            .create(Path::new("subdir/nested/file.txt"), 0o644)
            .await
            .unwrap();
        backend
            .write(Path::new("subdir/nested/file.txt"), 0, b"content")
            .await
            .unwrap();

        // Normal paths should work fine
        let data = backend
            .read(Path::new("subdir/nested/file.txt"), 0, 100)
            .await
            .unwrap();
        assert_eq!(data, b"content");

        // Root-level file
        backend.create(Path::new("root.txt"), 0o644).await.unwrap();
        backend
            .write(Path::new("root.txt"), 0, b"root")
            .await
            .unwrap();
        let data = backend.read(Path::new("root.txt"), 0, 100).await.unwrap();
        assert_eq!(data, b"root");
    }

    // ── The symlink/containment family ──────────────────────────────────
    //
    // These mirror the rows `kaish_vfs::conformance` pins for the same
    // resolver shape, which both trees shipped from a common ancestor. The
    // policy each operation follows is stated on the operation itself. The composed
    // rc tree, which links shared scripts, makes the follow/no-follow split
    // load-bearing.

    /// `rmdir` on the mount root removes the mount itself when it happens to
    /// be empty. `MemoryBackend` refuses this explicitly, so the two backends
    /// disagreed; this pins the refusal on both spellings of "the root".
    #[tokio::test]
    async fn rmdir_refuses_the_mount_root() {
        let (backend, dir) = setup().await;

        for spelling in ["", "/", ".", "/."] {
            let r = backend.rmdir(Path::new(spelling)).await;
            assert!(
                r.is_err(),
                "rmdir({spelling:?}) must refuse the mount root, got {r:?}"
            );
        }
        assert!(dir.path().exists(), "the mount root must survive");
    }

    /// Same rule for `unlink`: the root is not a name this backend will
    /// remove, whatever it is spelled as.
    #[tokio::test]
    async fn unlink_refuses_the_mount_root() {
        let (backend, dir) = setup().await;

        for spelling in ["", "/", "."] {
            assert!(
                backend.unlink(Path::new(spelling)).await.is_err(),
                "unlink({spelling:?}) must refuse the mount root"
            );
        }
        assert!(dir.path().exists(), "the mount root must survive");
    }

    /// `getattr` is `lstat`, not `stat`. It reads `symlink_metadata`, but it
    /// used to resolve the path *following* the final component first — so a
    /// working link reported its target's type and only a dangling link came
    /// back as a symlink. That split is what let a directory link be removed
    /// as a directory.
    #[tokio::test]
    async fn getattr_reports_a_working_symlink_as_a_symlink() {
        let (backend, _dir) = setup().await;
        backend.mkdir(Path::new("realdir"), 0o755).await.unwrap();
        backend.create(Path::new("realfile"), 0o644).await.unwrap();
        backend.symlink(Path::new("dirlink"), Path::new("realdir")).await.unwrap();
        backend.symlink(Path::new("filelink"), Path::new("realfile")).await.unwrap();

        let dl = backend.getattr(Path::new("dirlink")).await.unwrap();
        assert_eq!(dl.kind, FileType::Symlink, "a working directory link is a symlink, not a directory");
        assert!(!dl.is_dir(), "is_dir() decides remove's dispatch — it must not say directory here");

        let fl = backend.getattr(Path::new("filelink")).await.unwrap();
        assert_eq!(fl.kind, FileType::Symlink, "a working file link is a symlink");

        // The targets themselves still report their own types.
        assert!(backend.getattr(Path::new("realdir")).await.unwrap().is_dir());
        assert_eq!(backend.getattr(Path::new("realfile")).await.unwrap().kind, FileType::File);
    }

    /// `rmdir` acts on the name it is given. Through a directory link it used
    /// to canonicalize to the target and remove *that*, leaving the link
    /// dangling — on the composed rc tree, removing one context type's link
    /// would take the shared directory every other type points at.
    #[tokio::test]
    async fn rmdir_through_a_directory_symlink_spares_the_target() {
        let (backend, _dir) = setup().await;
        backend.mkdir(Path::new("target"), 0o755).await.unwrap();
        backend.symlink(Path::new("link"), Path::new("target")).await.unwrap();

        // POSIX: rmdir on a symlink is ENOTDIR. Either way the target lives.
        let r = backend.rmdir(Path::new("link")).await;
        assert!(r.is_err(), "rmdir on a symlink must not succeed, got {r:?}");
        assert!(
            backend.getattr(Path::new("target")).await.unwrap().is_dir(),
            "the target directory must survive an rmdir aimed at the link"
        );
        assert_eq!(
            backend.getattr(Path::new("link")).await.unwrap().kind,
            FileType::Symlink,
            "and the link must survive too"
        );
    }

    /// `readlink` joined the raw path and checked only for a literal `..`,
    /// so an *intermediate* symlink pointing outside the root carried the
    /// read straight out of the mount. No race and no `..` required.
    #[tokio::test]
    async fn readlink_refuses_a_path_that_leaves_the_root_through_an_intermediate_link() {
        let (backend, _dir) = setup().await;
        let outside = TempDir::new().unwrap();
        std::os::unix::fs::symlink("/secret", outside.path().join("host-link")).unwrap();

        // An in-root name pointing at a directory outside the mount.
        std::os::unix::fs::symlink(outside.path(), _dir.path().join("out")).unwrap();

        let r = backend.readlink(Path::new("out/host-link")).await;
        assert!(
            r.is_err(),
            "readlink must not follow an intermediate link out of the mount, got {r:?}"
        );
    }

    /// The in-root case still works — containment is the rule, not a blanket
    /// refusal of links.
    #[tokio::test]
    async fn readlink_reads_an_in_root_link() {
        let (backend, _dir) = setup().await;
        backend.create(Path::new("target.txt"), 0o644).await.unwrap();
        backend.mkdir(Path::new("sub"), 0o755).await.unwrap();
        backend.symlink(Path::new("sub/link"), Path::new("../target.txt")).await.unwrap();

        assert_eq!(
            backend.readlink(Path::new("sub/link")).await.unwrap(),
            Path::new("../target.txt"),
            "readlink returns the link's own target text"
        );
    }

    /// Renaming a name onto itself keeps the file. Trivially true here
    /// because there is no identity fast-path to get wrong — pinned so that
    /// adding one has to keep it true.
    #[tokio::test]
    async fn rename_to_itself_keeps_the_file() {
        let (backend, _dir) = setup().await;
        backend.mkdir(Path::new("d"), 0o755).await.unwrap();
        backend.create(Path::new("d/file"), 0o644).await.unwrap();
        backend.write(Path::new("d/file"), 0, b"keep me").await.unwrap();

        backend.rename(Path::new("d/file"), Path::new("d/file")).await.unwrap();

        assert_eq!(backend.read_all(Path::new("d/file")).await.unwrap(), b"keep me");
    }

    /// The same rename spelled with a `..` that folds back to the same file.
    /// An identity guard that *drops* `..` instead of folding it reads this
    /// as a move between two different names and clears the destination —
    /// which is the source.
    #[tokio::test]
    async fn rename_to_itself_spelled_with_dotdot_keeps_the_file() {
        let (backend, _dir) = setup().await;
        backend.mkdir(Path::new("d"), 0o755).await.unwrap();
        backend.create(Path::new("d/file"), 0o644).await.unwrap();
        backend.write(Path::new("d/file"), 0, b"keep me").await.unwrap();

        backend.rename(Path::new("d/../d/file"), Path::new("d/file")).await.unwrap();

        assert_eq!(
            backend.read_all(Path::new("d/file")).await.unwrap(),
            b"keep me",
            "a self-rename spelled with .. must not clear the file"
        );
    }

    /// `rename` moves the link, not the file the link points at.
    #[tokio::test]
    async fn rename_moves_the_link_not_its_target() {
        let (backend, _dir) = setup().await;
        backend.create(Path::new("target.txt"), 0o644).await.unwrap();
        backend.write(Path::new("target.txt"), 0, b"target body").await.unwrap();
        backend.symlink(Path::new("link"), Path::new("target.txt")).await.unwrap();

        backend.rename(Path::new("link"), Path::new("moved")).await.unwrap();

        assert_eq!(
            backend.getattr(Path::new("moved")).await.unwrap().kind,
            FileType::Symlink,
            "the link moved"
        );
        assert_eq!(
            backend.read_all(Path::new("target.txt")).await.unwrap(),
            b"target body",
            "the target stayed where it was"
        );
        assert!(
            backend.getattr(Path::new("link")).await.is_err(),
            "the old link name is gone"
        );
    }

    /// Neither end of a rename may be the mount root.
    #[tokio::test]
    async fn rename_refuses_the_root() {
        let (backend, _dir) = setup().await;
        backend.create(Path::new("f"), 0o644).await.unwrap();

        assert!(backend.rename(Path::new(""), Path::new("f")).await.is_err());
        assert!(backend.rename(Path::new("f"), Path::new("/")).await.is_err());
        assert!(backend.rename(Path::new("f"), Path::new(".")).await.is_err());
    }

    /// `resolve` must yield its worker rather than run its canonicalize
    /// syscalls inline. A resolve that canonicalizes inline has no await
    /// point at all, so a loop of resolves on a one-worker runtime never
    /// returns control to the scheduler and nothing else on that runtime is
    /// ever polled.
    ///
    /// This is not a "resolve returns the right path" test; that passes
    /// either way. The other task counts how many times it is polled while
    /// the loop runs, so the assertion is a count and not a deadline: no
    /// amount of machine load can turn a pass into a failure, and the test
    /// always terminates.
    ///
    /// Goes red if `resolve`'s `spawn_blocking` is removed.
    #[test]
    fn resolve_does_not_starve_the_single_worker() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = TempDir::new().unwrap();
        let backend = LocalBackend::new(dir.path());
        std::fs::write(dir.path().join("f"), b"x").unwrap();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let polls = rt.block_on(async {
            let done = Arc::new(AtomicBool::new(false));
            let polls = Arc::new(AtomicUsize::new(0));

            let burst_done = Arc::clone(&done);
            let burst = tokio::spawn(async move {
                for _ in 0..2_000 {
                    backend.resolve(Path::new("f")).await.unwrap();
                }
                burst_done.store(true, Ordering::Relaxed);
            });

            let counted = Arc::clone(&polls);
            let watcher = tokio::spawn(async move {
                while !done.load(Ordering::Relaxed) {
                    counted.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            });

            burst.await.unwrap();
            watcher.await.unwrap();
            polls.load(Ordering::Relaxed)
        });

        assert!(
            polls > 0,
            "the second task was never polled while resolve() looped on the \
             single worker: resolve is canonicalizing inline instead of on \
             the blocking pool"
        );
    }

    #[tokio::test]
    async fn setattr_refuses_a_change_of_owner_it_cannot_make() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), "four").unwrap();
        let backend = LocalBackend::new(dir.path());
        let held = backend.getattr(Path::new("f")).await.unwrap();
        let (uid, gid) = (held.uid.unwrap(), held.gid.unwrap());

        for (uid, gid) in [(Some(uid + 1), None), (None, Some(gid + 1))] {
            let mut attr = SetAttr::new().with_size(0);
            (attr.uid, attr.gid) = (uid, gid);
            let result = backend.setattr(Path::new("f"), attr).await;
            assert!(result.is_err(), "uid {uid:?} gid {gid:?} reported success");
            assert_eq!(std::fs::read_to_string(dir.path().join("f")).unwrap(), "four", "nothing else changed");
        }
        // The owner the file already has, as a client echoing attributes sends.
        let mut attr = SetAttr::new();
        (attr.uid, attr.gid) = (Some(uid), Some(gid));
        backend.setattr(Path::new("f"), attr).await.unwrap();
    }

    /// `chown` over a mounted SFTP filesystem sends `u32::MAX` for the side
    /// it leaves alone, which `chown(2)` reads as "no change".
    #[tokio::test]
    async fn setattr_reads_the_largest_id_as_leave_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), "four").unwrap();
        let backend = LocalBackend::new(dir.path());
        let held = backend.getattr(Path::new("f")).await.unwrap();
        for (uid, gid) in [(Some(u32::MAX), held.gid), (held.uid, Some(u32::MAX))] {
            let mut attr = SetAttr::new();
            (attr.uid, attr.gid) = (uid, gid);
            backend.setattr(Path::new("f"), attr).await.unwrap_or_else(|e| panic!("uid {uid:?} gid {gid:?}: {e}"));
        }
    }
}

#[cfg(test)]
mod workbench_tests {
    use super::*;

    #[tokio::test]
    async fn workbench_preimage_distinguishes_empty_missing_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path()).workspace();
        let path = Path::new("file");

        assert_eq!(backend.write_all_with_preimage(path, b"", Some(32)).await.unwrap(), FilePreimage::Missing);
        assert_eq!(backend.write_all_with_preimage(path, b"\x00binary", Some(32)).await.unwrap(), FilePreimage::Text(String::new()));
        assert_eq!(backend.write_all_with_preimage(path, b"\xff", Some(32)).await.unwrap(), FilePreimage::Unavailable);
        assert_eq!(backend.write_all_with_preimage(path, b"new", Some(32)).await.unwrap(), FilePreimage::Unavailable);
        assert_eq!(backend.write_all_with_preimage(path, b"final", Some(2)).await.unwrap(), FilePreimage::Unavailable);
        assert_eq!(backend.read_all(path).await.unwrap(), b"final");
    }

    /// A preimage-capturing write replaces the file the way `write_all` does:
    /// a reader holding the old file keeps the old bytes, so a write that
    /// fails partway cannot leave a truncated file. Falsified by truncating
    /// and rewriting in place.
    #[test]
    fn preimage_is_unavailable_when_the_file_changes_before_the_commit() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "sampled").unwrap();

        let stale = LocalBackend::write_mounted_file(&path, b"new", Some(64), || {
            std::fs::write(&path, "host edit").unwrap();
        })
        .unwrap();
        assert_eq!(stale, FilePreimage::Unavailable);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        let steady = LocalBackend::write_mounted_file(&path, b"newer", Some(64), || {}).unwrap();
        assert_eq!(steady, FilePreimage::Text("new".into()));
    }

    #[test]
    fn missing_preimage_is_unavailable_when_the_file_appears_before_the_commit() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("f.txt");
        let before = LocalBackend::write_mounted_file(&path, b"new", Some(64), || {
            std::fs::write(&path, "raced in").unwrap();
        })
        .unwrap();
        assert_eq!(before, FilePreimage::Unavailable);
    }

    #[test]
    fn replacing_a_file_with_a_maximum_length_name_succeeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("é".repeat(127) + "x");
        assert_eq!(path.file_name().unwrap().len(), 255);
        std::fs::write(&path, "old").unwrap();
        LocalBackend::replace_file(&path, b"new", || {}).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[tokio::test]
    async fn preimage_write_replaces_the_file_instead_of_rewriting_it() {
        use std::io::{Read, Seek};
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path()).workspace();
        std::fs::write(dir.path().join("notes.txt"), b"earlier contents").unwrap();
        let mut earlier = std::fs::File::open(dir.path().join("notes.txt")).unwrap();

        let before = backend
            .write_all_with_preimage(Path::new("notes.txt"), b"new", Some(64))
            .await
            .unwrap();

        assert_eq!(before, FilePreimage::Text("earlier contents".to_string()));
        let mut seen = String::new();
        earlier.rewind().unwrap();
        earlier.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "earlier contents", "the old file was rewritten in place");
        assert_eq!(std::fs::read(dir.path().join("notes.txt")).unwrap(), b"new");
    }

    /// The replacement keeps the mode and leaves no temporary file.
    #[tokio::test]
    async fn preimage_write_keeps_the_mode_and_leaves_no_temporary_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path()).workspace();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();

        backend
            .write_all_with_preimage(Path::new("run.sh"), b"#!/bin/sh\necho hi\n", Some(64))
            .await
            .unwrap();

        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("run.sh")]);
    }

    /// Through a live link the target is replaced and the link stays a link.
    #[tokio::test]
    async fn preimage_write_through_a_link_replaces_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path()).workspace();
        std::fs::write(dir.path().join("target.txt"), b"old").unwrap();
        std::os::unix::fs::symlink("target.txt", dir.path().join("link")).unwrap();

        backend
            .write_all_with_preimage(Path::new("link"), b"new", Some(64))
            .await
            .unwrap();

        assert!(std::fs::symlink_metadata(dir.path().join("link")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(dir.path().join("target.txt")).unwrap(), b"new");
    }

    /// A file with another hard link is rewritten in place so both names see
    /// the update.
    #[tokio::test]
    async fn preimage_write_updates_every_hard_link_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path()).workspace();
        std::fs::write(dir.path().join("a.txt"), b"old").unwrap();
        std::fs::hard_link(dir.path().join("a.txt"), dir.path().join("b.txt")).unwrap();

        backend.write_all_with_preimage(Path::new("a.txt"), b"new", Some(64)).await.unwrap();

        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), b"new");
    }

    /// A dangling final link is refused, and the name it points at is never
    /// created, inside the root or outside it.
    #[tokio::test]
    async fn preimage_write_refuses_a_dangling_final_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink("../outside/evil", root.join("link")).unwrap();
        std::os::unix::fs::symlink("absent.txt", root.join("inner")).unwrap();
        let backend = LocalBackend::new(&root).workspace();

        let outer = backend.write_all_with_preimage(Path::new("link"), b"pwned", Some(64)).await;
        let inner = backend.write_all_with_preimage(Path::new("inner"), b"pwned", Some(64)).await;

        assert!(outer.is_err(), "write through a dangling link must refuse");
        assert!(inner.is_err(), "write through a dangling link must refuse");
        assert!(!outside.join("evil").exists());
        assert!(!root.join("absent.txt").exists());
        assert!(std::fs::symlink_metadata(root.join("link")).unwrap().file_type().is_symlink());
    }

    /// Descriptor-safe `/config` writes refuse symlinked intermediate dirs and
    /// symlinked leaves via `openat` + `O_NOFOLLOW`.
    #[tokio::test]
    async fn config_safe_refuses_symlinks_on_writes_and_creates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("config");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"original").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("symdir")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("symfile")).unwrap();
        let backend = LocalBackend::new(&root).config_safe();

        assert!(backend.write_all(Path::new("/symdir/new.txt"), b"evil").await.is_err());
        assert!(backend.write_all(Path::new("/symfile"), b"evil").await.is_err());
        assert!(backend.write(Path::new("/symfile"), 0, b"evil").await.is_err());
        assert!(backend.create(Path::new("/symdir/created.txt"), 0o644).await.is_err());
        assert!(backend.truncate(Path::new("/symfile"), 0).await.is_err());
        assert!(backend.symlink(Path::new("/planted"), Path::new(&outside)).await.is_err());
        assert!(!outside.join("new.txt").exists());
        assert!(!outside.join("created.txt").exists());
        assert_eq!(std::fs::read(outside.join("secret.txt")).unwrap(), b"original");

        // Regular writes beneath root still succeed.
        backend.write_all(Path::new("/sub/ok.txt"), b"good").await.unwrap();
        assert_eq!(std::fs::read(root.join("sub/ok.txt")).unwrap(), b"good");
    }
}
