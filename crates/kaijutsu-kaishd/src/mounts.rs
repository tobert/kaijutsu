//! The workspace as a mount table on kaish's `VfsRouter`.
//!
//! Each mount is a host directory at its own path: read-write, read-only, or
//! hidden. The longest matching mount owns a path, and a path no mount covers
//! does not exist. Shell commands and the kernel's typed file calls go through
//! the same router.
//!
//! A mount covers one filesystem. A read-only `/` therefore leaves out `/proc`
//! and `/sys`, and a separately mounted `/home` needs a mount of its own.
//!
//! This governs kaish. A program an `exec` command starts sees the host's
//! filesystem as the daemon's account does.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use kaish_kernel::tools::{ToolArgs, ToolCtx};
use kaish_kernel::vfs::{DirEntry, Filesystem, MountInfo, VfsRouter};
use kaish_kernel::{
    BackendError, BackendResult, KernelBackend, LocalBackend, PatchOp, ReadRange, ToolInfo,
    ToolResult, WriteMode,
};
use kaish_types::PathAccess;
use kaijutsu_types::kaishd::normalize_rel_cwd;

use crate::workspace::Tree;

const MAX_LINK_HOPS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    ReadOnly,
    ReadWrite,
    Hidden,
}

/// The mounts an operator asked for beside the root.
#[derive(Debug, Default)]
pub(crate) struct MountSpec {
    pub(crate) read_only: Vec<PathBuf>,
    pub(crate) read_write: Vec<PathBuf>,
    pub(crate) hidden: Vec<PathBuf>,
}

struct Mount {
    path: PathBuf,
    access: Access,
    /// `None` when hidden.
    tree: Option<Arc<Tree>>,
}

pub(crate) struct Workspace {
    root: Arc<Tree>,
    mounts: Vec<Mount>,
    writable: Table,
    read_only: Table,
    pub(crate) deny_git: bool,
}

impl Workspace {
    /// A workspace of `root` alone, read-write.
    #[cfg(test)]
    pub(crate) fn open(root: &Path, deny_git: bool) -> Result<Self> {
        Self::with_mounts(root, &MountSpec::default(), deny_git)
    }

    /// `root` is mounted read-write, and is where commands start and stay.
    pub(crate) fn with_mounts(root: &Path, spec: &MountSpec, deny_git: bool) -> Result<Self> {
        let root_path = root.canonicalize().with_context(|| format!("--root '{}'", root.display()))?;
        let mut wanted: Vec<(PathBuf, Access)> = vec![(root_path.clone(), Access::ReadWrite)];
        for (flag, paths, access) in [
            ("--rw", &spec.read_write, Access::ReadWrite),
            ("--ro", &spec.read_only, Access::ReadOnly),
        ] {
            for path in paths {
                ensure!(path.is_absolute(), "{flag} '{}' must be an absolute path", path.display());
                let path = path.canonicalize().with_context(|| format!("{flag} '{}'", path.display()))?;
                wanted.push((path, access));
            }
        }
        for path in &spec.hidden {
            ensure!(path.is_absolute(), "--hide '{}' must be an absolute path", path.display());
            // The name is hidden whether or not it exists yet, and so is what
            // it points to.
            wanted.push((fold(Path::new("/"), path), Access::Hidden));
            let target = real_target(path).with_context(|| format!("--hide '{}'", path.display()))?;
            wanted.push((target, Access::Hidden));
        }

        let mut mounts: Vec<Mount> = Vec::new();
        for (path, access) in wanted {
            if let Some(same) = mounts.iter().find(|m| m.path == path) {
                ensure!(
                    same.access == access,
                    "'{}' is given both as {:?} and as {access:?}",
                    path.display(),
                    same.access
                );
                continue;
            }
            let tree = match access {
                Access::Hidden => None,
                _ => Some(Arc::new(
                    Tree::open(&path, access == Access::ReadWrite)
                        .with_context(|| format!("open mount '{}'", path.display()))?,
                )),
            };
            mounts.push(Mount { path, access, tree });
        }
        let root = mounts[0].tree.clone().context("the root is a visible mount")?;
        Ok(Self {
            writable: Table::new(&mounts, true),
            read_only: Table::new(&mounts, false),
            root,
            mounts,
            deny_git,
        })
    }

    pub(crate) fn root_path(&self) -> &Path {
        self.root.path()
    }

    /// The paths writes are allowed in.
    pub(crate) fn writable_paths(&self) -> impl Iterator<Item = &Path> {
        self.mounts.iter().filter(|m| m.access == Access::ReadWrite).map(|m| m.path.as_path())
    }

    /// The visible mount that shows `path` or something beneath it, if any.
    pub(crate) fn exposes(&self, path: &Path) -> Option<&Path> {
        let beneath = self.mounts.iter().find(|m| m.access != Access::Hidden && m.path.starts_with(path));
        let covering = self
            .mounts
            .iter()
            .filter(|m| path.starts_with(&m.path))
            .max_by_key(|m| m.path.components().count())
            .filter(|m| m.access != Access::Hidden);
        beneath.or(covering).map(|m| m.path.as_path())
    }

    /// This workspace as kaish sees it. With `read_only`, no mount accepts a write.
    pub(crate) fn backend(&self, read_only: bool) -> MountedBackend {
        let table = if read_only { &self.read_only } else { &self.writable }.clone();
        MountedBackend {
            base: self.root_path().to_path_buf(),
            local: LocalBackend::new(Arc::clone(&table.vfs)),
            vfs: table.vfs,
            visible: table.visible,
        }
    }

    /// `path` as an absolute path without `.` or `..`, taken from the root
    /// when relative.
    pub(crate) fn absolute(&self, path: &Path) -> PathBuf {
        fold(self.root_path(), path)
    }

    /// The root-relative form of `path` (`""` for the root itself).
    pub(crate) fn resolve_to_rel(&self, path: &Path) -> Result<String, String> {
        let outside = || {
            format!("path '{}' is outside workspace root '{}'", path.display(), self.root_path().display())
        };
        let abs = self.absolute(path);
        let rel = abs.strip_prefix(self.root_path()).map_err(|_| outside())?;
        rel.to_str().map(str::to_string).ok_or_else(|| "non-UTF-8 path component".to_string())
    }

    pub(crate) fn rel_to_abs(&self, rel: &str) -> Result<PathBuf, String> {
        let norm = normalize_rel_cwd(rel)?;
        Ok(if norm.is_empty() { self.root_path().to_path_buf() } else { self.root_path().join(norm) })
    }

    /// The path a caller in `rel_cwd` means by `raw`.
    pub(crate) fn resolve_user_path(&self, rel_cwd: &str, raw: &str) -> Result<PathBuf, String> {
        if raw.contains('\0') {
            return Err("NUL byte in path".into());
        }
        Ok(fold(&self.rel_to_abs(rel_cwd)?, Path::new(raw)))
    }

    /// How replies name `abs`: relative inside the root, absolute elsewhere.
    pub(crate) fn shown(&self, abs: &Path) -> String {
        self.resolve_to_rel(abs).unwrap_or_else(|_| abs.display().to_string())
    }
}

/// Where `path` leads once its links are followed, whether or not the end exists.
fn real_target(path: &Path) -> io::Result<PathBuf> {
    let mut path = fold(Path::new("/"), path);
    for _ in 0..MAX_LINK_HOPS {
        match path.canonicalize() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            answer => return answer,
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return Ok(path) };
        match path.read_link() {
            Ok(target) => path = fold(parent, &target),
            Err(_) => return Ok(real_target(parent)?.join(name)),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

/// `path` from `base`, with `.` and `..` resolved by name.
fn fold(base: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in base.join(path).components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

/// The mounts as kaish routes them, and the visible ones by path.
#[derive(Clone)]
struct Table {
    vfs: Arc<VfsRouter>,
    visible: Arc<Vec<(PathBuf, Arc<MountFs>)>>,
}

impl Table {
    fn new(mounts: &[Mount], allow_writes: bool) -> Self {
        let mut vfs = VfsRouter::new();
        let mut visible = Vec::new();
        for mount in mounts {
            match &mount.tree {
                Some(tree) => {
                    let fs = Arc::new(MountFs {
                        tree: Arc::clone(tree),
                        writable: allow_writes && mount.access == Access::ReadWrite,
                    });
                    vfs.mount_arc(&mount.path, fs.clone());
                    visible.push((mount.path.clone(), fs));
                }
                None => vfs.mount(&mount.path, HiddenFs { path: mount.path.clone() }),
            }
        }
        Self { vfs: Arc::new(vfs), visible: Arc::new(visible) }
    }
}

/// One visible mount.
struct MountFs {
    tree: Arc<Tree>,
    writable: bool,
}

impl MountFs {
    fn rel<'a>(&self, path: &'a Path) -> io::Result<&'a str> {
        path.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 path"))
    }

    fn named(&self, path: &Path, error: io::Error) -> io::Error {
        let shown = self.tree.path().join(path);
        match error.kind() {
            // Not this mount's to show; the router then looks for a mount beneath.
            io::ErrorKind::CrossesDevices => io::Error::new(
                io::ErrorKind::NotFound,
                format!("{}: on another filesystem than the mount '{}'", shown.display(), self.tree.path().display()),
            ),
            kind => io::Error::new(kind, format!("{}: {error}", shown.display())),
        }
    }

    fn write_rel<'a>(&self, path: &'a Path) -> io::Result<&'a str> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{}: read-only mount", self.tree.path().join(path).display()),
            ));
        }
        self.rel(path)
    }
}

#[async_trait]
impl Filesystem for MountFs {
    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.tree.read_span(self.rel(path)?, 0, None).map_err(|e| self.named(path, e))
    }

    async fn read_range(&self, path: &Path, range: Option<ReadRange>) -> io::Result<Vec<u8>> {
        match range {
            Some(r) if r.offset.is_some() || r.limit.is_some() => self
                .tree
                .read_span(self.rel(path)?, r.offset.unwrap_or(0), r.limit)
                .map_err(|e| self.named(path, e)),
            Some(r) => Ok(r.apply(&self.read(path).await?)),
            None => self.read(path).await,
        }
    }

    async fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.tree.write_bytes_confined(self.write_rel(path)?, data, false, false).map_err(|e| self.named(path, e))
    }

    async fn append(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.tree.write_bytes_confined(self.write_rel(path)?, data, false, true).map_err(|e| self.named(path, e))
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.tree.list_rel(self.rel(path)?).map_err(|e| self.named(path, e))
    }

    async fn stat(&self, path: &Path) -> io::Result<DirEntry> {
        self.tree.stat_rel(self.rel(path)?).map_err(|e| self.named(path, e))
    }

    async fn mkdir(&self, path: &Path) -> io::Result<()> {
        self.tree.mkdir_all_confined(self.write_rel(path)?).map_err(|e| self.named(path, e))
    }

    async fn remove(&self, path: &Path) -> io::Result<()> {
        self.tree.remove_confined(self.write_rel(path)?).map_err(|e| self.named(path, e))
    }

    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.tree.rename_confined(self.write_rel(from)?, self.write_rel(to)?).map_err(|e| self.named(from, e))
    }

    async fn set_mtime(&self, path: &Path, mtime: SystemTime) -> io::Result<()> {
        self.tree.set_modified(self.write_rel(path)?, mtime).map_err(|e| self.named(path, e))
    }

    async fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.tree.read_link_rel(self.rel(path)?).map_err(|e| self.named(path, e))
    }

    fn read_only(&self) -> bool {
        !self.writable
    }

    fn real_path(&self, path: &Path) -> Option<PathBuf> {
        // A builtin that takes a real path opens it without this mount, so a
        // path the mount would refuse gets none. A missing one may be created.
        match self.tree.stat_rel(path.to_str()?) {
            Ok(entry) if entry.is_symlink() => return None,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        Some(if path.as_os_str().is_empty() { self.tree.path().to_path_buf() } else { self.tree.path().join(path) })
    }
}

/// A path that is present and refuses everything.
struct HiddenFs {
    path: PathBuf,
}

impl HiddenFs {
    fn refuse<T>(&self) -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: hidden by this provider", self.path.display()),
        ))
    }
}

#[async_trait]
impl Filesystem for HiddenFs {
    async fn read(&self, _: &Path) -> io::Result<Vec<u8>> {
        self.refuse()
    }
    async fn write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        self.refuse()
    }
    async fn list(&self, _: &Path) -> io::Result<Vec<DirEntry>> {
        self.refuse()
    }
    async fn stat(&self, _: &Path) -> io::Result<DirEntry> {
        self.refuse()
    }
    async fn mkdir(&self, _: &Path) -> io::Result<()> {
        self.refuse()
    }
    async fn remove(&self, _: &Path) -> io::Result<()> {
        self.refuse()
    }
    fn read_only(&self) -> bool {
        true
    }
}

/// kaish's `LocalBackend` over the mount table. It adds three rules: paths are
/// folded before routing, a read follows a symlink through the table, and a
/// directory that holds a mount is not moved or deleted.
pub(crate) struct MountedBackend {
    base: PathBuf,
    local: LocalBackend,
    vfs: Arc<VfsRouter>,
    visible: Arc<Vec<(PathBuf, Arc<MountFs>)>>,
}

impl MountedBackend {
    fn abs(&self, path: &Path) -> PathBuf {
        fold(&self.base, path)
    }

    /// The path a read of `path` lands on. Each link's target is looked up in
    /// the mount table again, so a link cannot show what the table hides.
    async fn follow(&self, path: &Path) -> BackendResult<PathBuf> {
        let mut target = self.abs(path);
        for _ in 0..MAX_LINK_HOPS {
            // Only a path with a link in it fails to stat as something else.
            if self.vfs.lstat(&target).await.is_ok_and(|entry| !entry.is_symlink()) {
                return Ok(target);
            }
            let Some(next) = self.first_link(&target).await else { return Ok(target) };
            target = next;
        }
        Err(BackendError::Io(format!("{}: too many levels of symbolic links", path.display())))
    }

    /// `path` with its first symlink replaced by the link's target.
    async fn first_link(&self, path: &Path) -> Option<PathBuf> {
        let mut at = PathBuf::from("/");
        let mut rest = path.components().skip(1);
        while let Some(name) = rest.next() {
            let parent = at.clone();
            at.push(name);
            if self.vfs.lstat(&at).await.ok()?.is_symlink() {
                let target = self.vfs.read_link(&at).await.ok()?;
                return Some(fold(&parent, &target.join(rest.collect::<PathBuf>())));
            }
        }
        None
    }

    /// The visible mount that owns `path`, and the path inside it.
    fn owner<'a>(&self, path: &'a Path) -> Option<(&MountFs, &'a Path)> {
        let mounts = self.vfs.list_mounts();
        let owner =
            mounts.iter().filter(|m| path.starts_with(&m.path)).max_by_key(|m| m.path.components().count())?;
        let (at, fs) = self.visible.iter().find(|(at, _)| *at == owner.path)?;
        Some((fs, path.strip_prefix(at).ok()?))
    }

    /// Moving or deleting a directory would carry the mounts beneath it along.
    fn holds_no_mount(&self, path: &Path) -> BackendResult<()> {
        match self.vfs.list_mounts().iter().find(|m| m.path.starts_with(path)) {
            Some(mount) => Err(BackendError::PermissionDenied(format!(
                "{}: holds the mount '{}'",
                path.display(),
                mount.path.display()
            ))),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl KernelBackend for MountedBackend {
    async fn read(&self, path: &Path, range: Option<ReadRange>) -> BackendResult<Vec<u8>> {
        self.local.read(&self.follow(path).await?, range).await
    }

    async fn write(&self, path: &Path, content: &[u8], mode: WriteMode) -> BackendResult<()> {
        let path = self.abs(path);
        // `Filesystem` has no exclusive create, and `LocalBackend` checks
        // before it writes. The kernel's `O_EXCL` leaves no gap between the two.
        if matches!(mode, WriteMode::CreateNew)
            && let Some((fs, rel)) = self.owner(&path)
        {
            fs.tree
                .write_bytes_confined(fs.write_rel(rel)?, content, true, false)
                .map_err(|e| fs.named(rel, e))?;
            return Ok(());
        }
        self.local.write(&path, content, mode).await
    }

    async fn append(&self, path: &Path, content: &[u8]) -> BackendResult<()> {
        self.local.append(&self.abs(path), content).await
    }

    async fn patch(&self, path: &Path, ops: &[PatchOp]) -> BackendResult<()> {
        self.local.patch(&self.abs(path), ops).await
    }

    async fn list(&self, path: &Path) -> BackendResult<Vec<DirEntry>> {
        let path = self.follow(path).await?;
        let mut entries = self.local.list(&path).await?;
        // A mount on another filesystem is missing from its parent's listing.
        for (at, _) in self.visible.iter().filter(|(at, _)| at.parent() == Some(path.as_path())) {
            let name = at.file_name().unwrap_or_default().to_string_lossy();
            if !entries.iter().any(|entry| entry.name == name) {
                entries.push(DirEntry::directory(name));
            }
        }
        Ok(entries)
    }

    async fn stat(&self, path: &Path) -> BackendResult<DirEntry> {
        let mut entry = self.local.stat(&self.follow(path).await?).await?;
        if let Some(name) = self.abs(path).file_name() {
            entry.name = name.to_string_lossy().into_owned();
        }
        Ok(entry)
    }

    async fn lstat(&self, path: &Path) -> BackendResult<DirEntry> {
        self.local.lstat(&self.abs(path)).await
    }

    async fn stat_write_parent(&self, path: &Path) -> BackendResult<DirEntry> {
        self.local.stat_write_parent(&self.abs(path)).await
    }

    async fn mkdir(&self, path: &Path) -> BackendResult<()> {
        self.local.mkdir(&self.abs(path)).await
    }

    async fn set_mtime(&self, path: &Path, mtime: SystemTime) -> BackendResult<()> {
        self.local.set_mtime(&self.abs(path), mtime).await
    }

    async fn remove(&self, path: &Path, recursive: bool) -> BackendResult<()> {
        let path = self.abs(path);
        self.holds_no_mount(&path)?;
        self.local.remove(&path, recursive).await
    }

    async fn exists(&self, path: &Path) -> bool {
        self.stat(path).await.is_ok()
    }

    async fn rename(&self, from: &Path, to: &Path) -> BackendResult<()> {
        let (from, to) = (self.abs(from), self.abs(to));
        self.holds_no_mount(&from)?;
        self.holds_no_mount(&to)?;
        self.local.rename(&from, &to).await
    }

    async fn read_link(&self, path: &Path) -> BackendResult<PathBuf> {
        self.local.read_link(&self.abs(path)).await
    }

    async fn symlink(&self, _target: &Path, link: &Path) -> BackendResult<()> {
        Err(BackendError::PermissionDenied(format!("symlink {}: this provider creates no symlinks", link.display())))
    }

    async fn canonicalize(&self, path: &Path, allow_missing_final: bool) -> BackendResult<PathBuf> {
        let target = self.follow(path).await?;
        if !allow_missing_final {
            self.local.lstat(&target).await?;
        }
        Ok(target)
    }

    async fn call_tool(&self, name: &str, _: ToolArgs, _: &mut dyn ToolCtx) -> BackendResult<ToolResult> {
        Err(BackendError::ToolNotFound(name.to_string()))
    }

    async fn list_tools(&self) -> BackendResult<Vec<ToolInfo>> {
        Ok(Vec::new())
    }

    async fn get_tool(&self, _: &str) -> BackendResult<Option<ToolInfo>> {
        Ok(None)
    }

    fn read_only(&self) -> bool {
        self.local.read_only()
    }

    async fn path_access(&self, path: &Path) -> BackendResult<PathAccess> {
        self.local.path_access(&self.follow(path).await?).await
    }

    fn backend_type(&self) -> &str {
        "kaishd-mounts"
    }

    fn mounts(&self) -> Vec<MountInfo> {
        self.vfs.list_mounts()
    }

    fn resolve_real_path(&self, path: &Path) -> Option<PathBuf> {
        self.vfs.resolve_real_path(&self.abs(path))
    }
}
