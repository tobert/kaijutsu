//! Who may change the `/config` trees through the VFS.
//!
//! The mount table is shared by every caller and knows none of them, so the
//! rule lives in a value each caller-facing surface carries: the shell backend,
//! the file tools, the editor's save, SFTP, the RPC `Vfs` capability and
//! `kj cp`. Each consults [`ConfigWrites::check`] before a mutation reaches the
//! mount table or the file cache.
//!
//! A person (a live root character; over SSH, only with their `user` key), the
//! rc lifecycle and the kernel itself write wherever the mounts allow. Every
//! other character reads `/config` and writes only under the paths a person
//! lists in its host-only grant file, `rc/<character>/config-writes.toml`
//! (`docs/character-authority.md`, "Config writes"). The check judges the path as named and the host file it
//! resolves to, so a link or a second mount over the same host directory
//! (`/tmp`, `~/src`, `--rw-mount`) does not reach a tree the name avoids.

use std::path::{Component, Path, PathBuf};

use super::error::{ConfigReadOnly, VfsError, VfsResult};
use super::mount::MountTable;

/// The host-only grant file, beside `authority.toml` in a character's rc
/// directory.
pub const CONFIG_WRITES_FILE: &str = "config-writes.toml";

/// Asks a connection's `/config` reach at the moment of a mutating call, so a
/// key role demotion or `config-writes.toml` edit takes effect on sessions
/// that are already open.
pub type ConfigReach = std::sync::Arc<dyn Fn() -> ConfigWrites + Send + Sync>;

/// What a caller may change under `/config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWrites {
    /// A person, the rc lifecycle, or the kernel's own work: the mounts decide.
    Open,
    /// A character that is not a person. `/config` is read-only to it except
    /// at and below each of `paths` (VFS paths under `/config`).
    Character { name: String, paths: Vec<PathBuf> },
    /// The character's grant file could not be used: `/config` is read-only to
    /// it, and each refusal says why.
    Unusable { name: String, reason: String },
}

/// Whether the final path component is followed when resolving the host file
/// an operation changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// The operation changes what the name points at (write, create, truncate).
    Follow,
    /// The operation changes the name itself (unlink, rename, mkdir, symlink).
    Name,
}

impl ConfigWrites {
    /// Refuse a change at `path` (a VFS path) that lands in a `/config` tree
    /// outside this caller's grants. `Ok` for anything else.
    pub async fn check(&self, vfs: &MountTable, path: &Path, reach: Reach) -> VfsResult<()> {
        let (name, paths, unusable) = match self {
            ConfigWrites::Open => return Ok(()),
            ConfigWrites::Character { name, paths } => (name, paths.as_slice(), None),
            ConfigWrites::Unusable { name, reason } => (name, &[][..], Some(reason)),
        };
        let targets = vfs.config_targets(path, reach).await?;
        Self::judge(name, paths, unusable, path, targets)
    }

    fn judge(
        name: &str, paths: &[PathBuf], unusable: Option<&String>, path: &Path, targets: Vec<(PathBuf, PathBuf)>,
    ) -> VfsResult<()> {
        for (target, tree) in targets {
            if !paths.iter().any(|grant| target.starts_with(grant)) {
                return Err(Self::refusal(name, unusable, path, &tree));
            }
        }
        Ok(())
    }

    fn refusal(name: &str, unusable: Option<&String>, path: &Path, tree: &Path) -> VfsError {
        VfsError::ConfigReadOnly(Box::new(ConfigReadOnly {
            path: path.display().to_string(),
            tree: tree.display().to_string(),
            character: name.to_string(),
            unusable: unusable.cloned(),
        }))
    }

    /// Refuse making a symlink or hard link at `link` inside a `/config`
    /// tree, granted or not, for any caller whose reach is not
    /// [`ConfigWrites::Open`]. A link a character places in a tree could be
    /// swapped between this check and the write it later aims at.
    pub async fn check_link(&self, vfs: &MountTable, link: &Path) -> VfsResult<()> {
        let (name, unusable) = match self {
            ConfigWrites::Open => return Ok(()),
            ConfigWrites::Character { name, .. } => (name, None),
            ConfigWrites::Unusable { name, reason } => (name, Some(reason)),
        };
        match vfs.config_targets(link, Reach::Name).await?.into_iter().next() {
            Some((_, tree)) => Err(Self::refusal(name, unusable, link, &tree)),
            None => Ok(()),
        }
    }

    /// [`Self::check`] for a host path a verb writes without the VFS
    /// (`kj block cat --out`): the file it lands on, following links, or its
    /// parent when it does not exist yet.
    pub async fn check_host(&self, vfs: &MountTable, host: &Path) -> VfsResult<()> {
        let (name, paths, unusable) = match self {
            ConfigWrites::Open => return Ok(()),
            ConfigWrites::Character { name, paths } => (name, paths.as_slice(), None),
            ConfigWrites::Unusable { name, reason } => (name, &[][..], Some(reason)),
        };
        let targets = vfs.config_host_targets(&absolute(host), Reach::Follow).await?;
        Self::judge(name, paths, unusable, host, targets)
    }

    /// [`Self::check`] for both names of a rename or link.
    pub async fn check_pair(&self, vfs: &MountTable, from: &Path, to: &Path) -> VfsResult<()> {
        use super::VfsOps;
        self.check(vfs, from, Reach::Name).await?;
        self.check(vfs, to, Reach::Name).await?;
        // Moving a link into a tree places it there, as making one would.
        if !matches!(self, ConfigWrites::Open) && vfs.getattr(from).await.is_ok_and(|attr| attr.is_symlink()) {
            self.check_link(vfs, to).await?;
        }
        Ok(())
    }

    /// Gate a raw connection-level mutation (`Vfs.{write, create}` or a
    /// mutating forward SFTP op). Verified `OwnerUserKey` / kernel callers
    /// (`ConfigWrites::Open`) follow the mounts; any other caller is allowed
    /// only at a `/config` target explicitly granted in `config-writes.toml`,
    /// never outside `/config` where no host write grant covers the path.
    pub async fn check_raw_mutation(&self, vfs: &MountTable, path: &Path, reach: Reach) -> VfsResult<()> {
        let (name, paths, unusable) = match self {
            ConfigWrites::Open => return Ok(()),
            ConfigWrites::Character { name, paths } => (name, paths.as_slice(), None),
            ConfigWrites::Unusable { name, reason } => (name, &[][..], Some(reason)),
        };
        let targets = vfs.config_targets(path, reach).await?;
        if targets.is_empty() {
            return Err(match unusable {
                Some(reason) => VfsError::permission_denied(format!(
                    "{}: raw writes are restricted to the person's user key or an explicit host write grant ({reason})",
                    path.display()
                )),
                None => VfsError::permission_denied(format!(
                    "{}: raw writes are restricted to the person's user key or an explicit host write grant \
                     (rc/{name}/{CONFIG_WRITES_FILE})",
                    path.display()
                )),
            });
        }
        Self::judge(name, paths, unusable, path, targets)
    }

    /// [`Self::check_raw_mutation`] for both names of a rename.
    pub async fn check_raw_pair(&self, vfs: &MountTable, from: &Path, to: &Path) -> VfsResult<()> {
        use super::VfsOps;
        self.check_raw_mutation(vfs, from, Reach::Name).await?;
        self.check_raw_mutation(vfs, to, Reach::Name).await?;
        if !matches!(self, ConfigWrites::Open) && vfs.getattr(from).await.is_ok_and(|attr| attr.is_symlink()) {
            self.check_raw_link(vfs, to).await?;
        }
        Ok(())
    }

    /// Refuse symlink or hard-link creation on raw connection surfaces for any
    /// caller whose reach is not [`ConfigWrites::Open`].
    pub async fn check_raw_link(&self, vfs: &MountTable, link: &Path) -> VfsResult<()> {
        if matches!(self, ConfigWrites::Open) {
            return Ok(());
        }
        self.check_link(vfs, link).await?;
        Err(VfsError::permission_denied(format!(
            "{}: link creation over raw VFS/SFTP is restricted to the person's user key",
            link.display()
        )))
    }
}

/// The kernel's mount table as one caller sees it: reads pass through, and
/// every mutation meets the caller's [`ConfigWrites`] first. For surfaces that
/// speak [`VfsOps`](super::VfsOps) to a connection (forward SFTP).
///
/// Read-only reverse shares (`/r`, `kaijutsu-share`) are separate from this
/// type and never write to the kernel's mounts.
pub struct ScopedVfs {
    inner: std::sync::Arc<MountTable>,
    reach: ConfigReach,
    /// When true (forward SFTP sessions), mutations outside `/config` also
    /// require verified `OwnerUserKey` (`ConfigWrites::Open`).
    restrict_raw: bool,
}

impl ScopedVfs {
    /// Wrap `inner` with a fixed [`ConfigWrites`] snapshot (unit tests).
    pub fn new(inner: std::sync::Arc<MountTable>, writes: ConfigWrites) -> Self {
        Self { inner, reach: std::sync::Arc::new(move || writes.clone()), restrict_raw: false }
    }

    /// Wrap `inner` for a live forward SFTP session: re-reads `reach` on
    /// every mutating call and restricts all mutations to verified
    /// `OwnerUserKey` or an explicit host write grant in `config-writes.toml`.
    pub fn live(inner: std::sync::Arc<MountTable>, reach: ConfigReach) -> Self {
        Self { inner, reach, restrict_raw: true }
    }

    fn current(&self) -> ConfigWrites {
        (self.reach)()
    }

    async fn check(&self, path: &Path, reach: Reach) -> VfsResult<()> {
        let writes = self.current();
        if self.restrict_raw {
            writes.check_raw_mutation(&self.inner, path, reach).await
        } else {
            writes.check(&self.inner, path, reach).await
        }
    }

    async fn check_pair(&self, from: &Path, to: &Path) -> VfsResult<()> {
        let writes = self.current();
        if self.restrict_raw {
            writes.check_raw_pair(&self.inner, from, to).await
        } else {
            writes.check_pair(&self.inner, from, to).await
        }
    }

    async fn check_link(&self, link: &Path) -> VfsResult<()> {
        let writes = self.current();
        if self.restrict_raw {
            writes.check_raw_link(&self.inner, link).await
        } else {
            writes.check_link(&self.inner, link).await
        }
    }
}

#[async_trait::async_trait]
impl super::VfsOps for ScopedVfs {
    async fn getattr(&self, path: &Path) -> VfsResult<super::FileAttr> {
        self.inner.getattr(path).await
    }
    async fn readdir(&self, path: &Path) -> VfsResult<Vec<super::DirEntry>> {
        self.inner.readdir(path).await
    }
    async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        self.inner.read(path, offset, size).await
    }
    async fn readlink(&self, path: &Path) -> VfsResult<PathBuf> {
        self.inner.readlink(path).await
    }
    async fn write(&self, path: &Path, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.check(path, Reach::Follow).await?;
        self.inner.write(path, offset, data).await
    }
    async fn create(&self, path: &Path, mode: u32) -> VfsResult<super::FileAttr> {
        self.check(path, Reach::Follow).await?;
        self.inner.create(path, mode).await
    }
    async fn mkdir(&self, path: &Path, mode: u32) -> VfsResult<super::FileAttr> {
        self.check(path, Reach::Name).await?;
        self.inner.mkdir(path, mode).await
    }
    async fn unlink(&self, path: &Path) -> VfsResult<()> {
        self.check(path, Reach::Name).await?;
        self.inner.unlink(path).await
    }
    async fn rmdir(&self, path: &Path) -> VfsResult<()> {
        self.check(path, Reach::Name).await?;
        self.inner.rmdir(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> VfsResult<()> {
        self.check_pair(from, to).await?;
        self.inner.rename(from, to).await
    }
    async fn truncate(&self, path: &Path, size: u64) -> VfsResult<()> {
        self.check(path, Reach::Follow).await?;
        self.inner.truncate(path, size).await
    }
    async fn setattr(&self, path: &Path, attr: super::SetAttr) -> VfsResult<super::FileAttr> {
        self.check(path, Reach::Follow).await?;
        self.inner.setattr(path, attr).await
    }
    async fn symlink(&self, path: &Path, target: &Path) -> VfsResult<super::FileAttr> {
        self.check_link(path).await?;
        self.inner.symlink(path, target).await
    }
    async fn link(&self, oldpath: &Path, newpath: &Path) -> VfsResult<super::FileAttr> {
        // A hard link shares the file: a name outside a tree would write a
        // tree's file, and a name inside one could later be swapped.
        self.check_link(oldpath).await?;
        self.check_link(newpath).await?;
        self.inner.link(oldpath, newpath).await
    }
    fn read_only(&self) -> bool {
        false
    }
    async fn statfs(&self) -> VfsResult<super::StatFs> {
        self.inner.statfs().await
    }
    async fn real_path(&self, path: &Path) -> VfsResult<Option<PathBuf>> {
        self.inner.real_path(path).await
    }
    async fn read_all(&self, path: &Path) -> VfsResult<Vec<u8>> {
        self.inner.read_all(path).await
    }
    async fn write_all(&self, path: &Path, data: &[u8]) -> VfsResult<()> {
        self.check(path, Reach::Follow).await?;
        self.inner.write_all(path, data).await
    }
    async fn write_all_with_preimage(
        &self, path: &Path, data: &[u8], limit: Option<usize>,
    ) -> VfsResult<super::FilePreimage> {
        self.check(path, Reach::Follow).await?;
        self.inner.write_all_with_preimage(path, data, limit).await
    }
    fn open_read_stream<'a>(
        &'a self,
        path: &'a Path,
    ) -> futures::stream::BoxStream<'a, VfsResult<bytes::Bytes>> {
        self.inner.open_read_stream(path)
    }
}

/// `path` made absolute against the process's working directory, as
/// `std::fs` would read it.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path` canonicalized, or its parent canonicalized and the name joined when
/// it does not exist yet.
pub(crate) fn canonical_or_parent(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(path) => path,
        Err(_) => match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) => dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).join(name),
            _ => path.to_path_buf(),
        },
    }
}

/// The refusal for a path at or below the kernel's own state.
pub(crate) fn kernel_state_refusal(path: &Path) -> VfsError {
    VfsError::permission_denied(format!(
        "{} is the kernel's own state (its databases, keys and stored objects); the VFS does not serve it. \
         Read and change kernel state with `kj`; a person administers keys with the server CLI",
        path.display()
    ))
}

/// The kernel's state paths, and the `/config` tree roots a layout may keep
/// inside them (still served, as `AuthorityGuard` serves them).
async fn state_and_served(vfs: &MountTable) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let served = vfs.config_trees().await.into_iter().filter_map(|(_, root)| root).collect::<Vec<_>>();
    let served = tokio::task::spawn_blocking(move || served.iter().map(|p| canonical_or_parent(p)).collect())
        .await
        .unwrap_or_default();
    (vfs.kernel_state(), served)
}

/// Whether `host` (as given and resolved) is at or below the kernel's state
/// and outside every served `/config` tree.
fn in_kernel_state(state: &[PathBuf], served: &[PathBuf], host: &Path, resolved: &Path) -> bool {
    [host, resolved].iter().any(|p| {
        state.iter().any(|dir| p.starts_with(dir)) && !served.iter().any(|root| p.starts_with(root))
    })
}

/// Whether `host` or `resolved` (the path as given and with links followed)
/// names a character's host-only grant file, `authority.toml` or
/// `config-writes.toml`, in any letter case. No caller's reach or grants
/// admit one through a verb.
pub fn is_host_only_grant(host: &Path, resolved: &Path) -> bool {
    [host, resolved].iter().any(|p| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.eq_ignore_ascii_case("authority.toml") || n.eq_ignore_ascii_case(CONFIG_WRITES_FILE)
        })
    })
}

/// Refuse a host path a verb reads without the VFS (`kj cas put`) when it
/// resolves, following links, at or below the kernel's own state
/// ([`MountTable::kernel_state`]), or to a character's host-only
/// `authority.toml` or `config-writes.toml`. For every caller.
pub async fn refuse_host_read(vfs: &MountTable, host: &Path) -> VfsResult<()> {
    let (state, served) = state_and_served(vfs).await;
    let host = absolute(host);
    let shown = host.clone();
    let (in_state, host_only) = tokio::task::spawn_blocking(move || {
        let resolved = resolve_host(&host, Reach::Follow)?;
        let host_only = is_host_only_grant(&host, &resolved);
        VfsResult::Ok((in_kernel_state(&state, &served, &host, &resolved), host_only))
    })
    .await
    .map_err(|e| VfsError::other(format!("judging {} failed, so it was not read: {e}", shown.display())))??;
    if in_state {
        return Err(kernel_state_refusal(&shown));
    }
    if host_only {
        return Err(VfsError::permission_denied(format!(
            "{} is a character's host-only grant file; it is read on the host, not by a verb",
            shown.display()
        )));
    }
    Ok(())
}

/// Refuse a host path a verb writes without the VFS (`kj cas get --out`):
/// the kernel's own state and a character's host-only grant file for every
/// caller, and a `/config` tree outside `writes`. Links are followed and a
/// missing leaf is judged by its parent.
pub async fn refuse_host_write(vfs: &MountTable, writes: &ConfigWrites, host: &Path) -> VfsResult<()> {
    let (state, served) = state_and_served(vfs).await;
    let abs = absolute(host);
    let shown = abs.clone();
    let (in_state, host_only) = tokio::task::spawn_blocking(move || {
        let resolved = resolve_host(&abs, Reach::Follow)?;
        let in_state =
            in_kernel_state(&state, &served, &abs, &resolved) || state.iter().any(|dir| dir.starts_with(&resolved));
        VfsResult::Ok((in_state, is_host_only_grant(&abs, &resolved)))
    })
    .await
    .map_err(|e| VfsError::other(format!("judging {} failed, so nothing was written: {e}", shown.display())))??;
    if in_state {
        return Err(kernel_state_refusal(&shown));
    }
    // Before any grant: no reach, and no grant, lets a verb write a grant file.
    if host_only {
        return Err(VfsError::permission_denied(format!(
            "{} is a character's host-only grant file; it is changed on the host, not by a verb",
            shown.display()
        )));
    }
    writes.check_host(vfs, host).await
}

/// `path` made absolute and normalized without touching the filesystem: `.`
/// dropped, `..` pops (never above `/`).
pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in path.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

/// The host file `host` names, following links. With [`Reach::Name`] only the
/// parent is resolved. A dangling link is chased by hand, so a create through
/// it is judged where it would land. A path that cannot be resolved (a `..`
/// after a missing name) is an error: there is nothing to judge.
pub(crate) fn resolve_host(host: &Path, reach: Reach) -> VfsResult<PathBuf> {
    use super::backends::LocalBackend;
    let resolved = match (reach, host.parent(), host.file_name()) {
        (Reach::Name, Some(parent), Some(name)) => LocalBackend::canonicalize_deepest_existing(parent).join(name),
        (Reach::Name, ..) => host.to_path_buf(),
        _ => LocalBackend::follow_links(host, host)?,
    };
    LocalBackend::refuse_unresolved_parent(&resolved, host)?;
    Ok(resolved)
}

/// Parse a grant file's text into the VFS paths it lists.
pub fn parse_grants(text: &str) -> Result<Vec<PathBuf>, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        version: u32,
        #[serde(default)]
        write: Vec<String>,
    }
    let raw: Raw = toml::from_str(text).map_err(|e| e.message().to_string())?;
    if raw.version != 1 {
        return Err(format!("version {} is not supported; expected 1", raw.version));
    }
    let root = Path::new(kaijutsu_types::paths::CONFIG_NAMESPACE_ROOT);
    raw.write
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let path = Path::new(entry);
            let plain = path.is_absolute()
                && path.components().skip(1).all(|c| matches!(c, Component::Normal(_)));
            if !plain || !path.starts_with(root) {
                return Err(format!(
                    "write entry {} '{entry}' is not an absolute path under {} without '.' or '..'",
                    index + 1,
                    root.display()
                ));
            }
            Ok(path.components().collect())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::backends::{LocalBackend, MemoryBackend};
    use crate::vfs::VfsOps;

    fn agent(paths: &[&str]) -> ConfigWrites {
        ConfigWrites::Character { name: "kohai".into(), paths: paths.iter().map(PathBuf::from).collect() }
    }

    /// `/config/rc` and `/config/kernel` on host directories, plus a writable
    /// `/work` mount whose host directory holds the config root, as when a
    /// config root lives under `~/src` or `/tmp`.
    async fn table() -> (MountTable, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["config/rc/kohai/create", "config/kernel", "other"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::fs::write(dir.path().join("config/rc/kohai/create/S00.kai"), "echo hi\n").unwrap();
        let t = MountTable::new();
        t.mount("/config/rc", LocalBackend::new(dir.path().join("config/rc"))).await;
        t.mount("/config/kernel", LocalBackend::new(dir.path().join("config/kernel"))).await;
        t.mount("/work", LocalBackend::new(dir.path())).await;
        t.mount("/scratch", MemoryBackend::new()).await;
        (t, dir)
    }

    #[tokio::test]
    async fn a_character_without_grants_is_refused_every_config_tree_and_nothing_else() {
        let (t, _dir) = table().await;
        let w = agent(&[]);
        for path in ["/config/rc/kohai/create/S00.kai", "/config/rc/new.kai", "/config/kernel/gate.toml"] {
            let err = w.check(&t, Path::new(path), Reach::Follow).await.expect_err(path);
            assert_eq!(err.kind(), kaijutsu_types::VfsErrorKind::ReadOnly, "{err}");
            let text = err.to_string();
            assert!(text.starts_with(&format!("{path}: ")), "{text}");
            assert!(text.contains("read-only for kohai"), "{text}");
            assert!(text.contains("rc/kohai/config-writes.toml"), "{text}");
        }
        w.check(&t, Path::new("/scratch/x"), Reach::Follow).await.unwrap();
        w.check(&t, Path::new("/work/other/x"), Reach::Follow).await.unwrap();
        ConfigWrites::Open.check(&t, Path::new("/config/kernel/gate.toml"), Reach::Follow).await.unwrap();
    }

    #[tokio::test]
    async fn another_mount_over_the_config_host_directory_is_refused_too() {
        let (t, dir) = table().await;
        let w = agent(&[]);
        let err = w.check(&t, Path::new("/work/config/kernel/gate.toml"), Reach::Follow).await.unwrap_err();
        assert!(err.to_string().contains("/config/kernel is read-only for kohai"), "{err}");
        // A link outside the tree that lands inside it.
        std::os::unix::fs::symlink(dir.path().join("config/rc/kohai/create/S00.kai"), dir.path().join("other/link")).unwrap();
        assert!(w.check(&t, Path::new("/work/other/link"), Reach::Follow).await.is_err());
        // Removing the link itself changes only `/work/other`.
        w.check(&t, Path::new("/work/other/link"), Reach::Name).await.unwrap();
        // Removing or moving a directory above a tree takes the tree with it.
        for above in ["/work/config", "/work"] {
            let err = w.check(&t, Path::new(above), Reach::Name).await.expect_err(above);
            assert!(err.to_string().contains("read-only for kohai"), "{err}");
        }
        // `..` cannot climb out of the name's check.
        assert!(w.check(&t, Path::new("/scratch/../config/rc/x"), Reach::Name).await.is_err());
    }

    #[tokio::test]
    async fn a_grant_admits_its_path_and_below_and_only_there() {
        let (t, dir) = table().await;
        let w = agent(&["/config/rc/kohai"]);
        w.check(&t, Path::new("/config/rc/kohai/create/S00.kai"), Reach::Follow).await.unwrap();
        w.check(&t, Path::new("/config/rc/kohai/fork/S10.kai"), Reach::Name).await.unwrap();
        assert!(w.check(&t, Path::new("/config/rc/kohaiX/S10.kai"), Reach::Name).await.is_err());
        assert!(w.check(&t, Path::new("/config/rc/lib/x.kai"), Reach::Name).await.is_err());
        assert!(w.check(&t, Path::new("/config/kernel/gate.toml"), Reach::Name).await.is_err());
        // A link inside the grant that leads out of it is judged at its target.
        std::fs::create_dir_all(dir.path().join("config/rc/lib")).unwrap();
        std::fs::write(dir.path().join("config/rc/lib/shared.kai"), "x").unwrap();
        std::os::unix::fs::symlink("../../lib/shared.kai", dir.path().join("config/rc/kohai/create/S05.kai")).unwrap();
        let err = w.check(&t, Path::new("/config/rc/kohai/create/S05.kai"), Reach::Follow).await.unwrap_err();
        assert!(err.to_string().contains("/config/rc is read-only for kohai"), "{err}");
        // The grant reaches through another mount's name for the same file.
        w.check(&t, Path::new("/work/config/rc/kohai/create/S00.kai"), Reach::Follow).await.unwrap();
        let both = w.check_pair(&t, Path::new("/config/rc/kohai/create/S00.kai"), Path::new("/config/rc/lib/S00.kai")).await;
        assert!(both.is_err(), "a rename out of the grant is refused");
    }

    #[tokio::test]
    async fn an_unusable_grant_file_refuses_and_says_why() {
        let (t, _dir) = table().await;
        let w = ConfigWrites::Unusable { name: "kohai".into(), reason: "version 2 is not supported".into() };
        let err = w.check(&t, Path::new("/config/rc/kohai/x"), Reach::Name).await.unwrap_err();
        assert!(err.to_string().contains("version 2 is not supported"), "{err}");
        // A refusal changes nothing on the host.
        assert!(t.read_all(Path::new("/config/rc/kohai/x")).await.is_err());
    }

    /// A character may not make, or move in, a link anywhere inside a
    /// `/config` tree, even under its grant: a link it placed could be
    /// swapped between a later write's check and the write. Hard links into
    /// or out of a tree are refused the same way. A person still links.
    ///
    /// Falsified by checking `symlink` with `check(Reach::Name)` again, or by
    /// dropping the link branch of `check_pair`.
    #[tokio::test]
    async fn a_character_makes_no_link_inside_a_tree_even_under_a_grant() {
        let (t, dir) = table().await;
        let t = std::sync::Arc::new(t);
        std::fs::write(dir.path().join("other/loose.txt"), "loose").unwrap();
        std::os::unix::fs::symlink(dir.path().join("other/loose.txt"), dir.path().join("other/a-link")).unwrap();
        let granted = ScopedVfs::new(t.clone(), agent(&["/config/rc/kohai"]));
        let err = granted.symlink(Path::new("/config/rc/kohai/create/S09.kai"), Path::new("/work/other/loose.txt")).await.unwrap_err();
        assert!(err.to_string().contains("read-only for kohai"), "{err}");
        for (old, new) in [
            ("/work/other/loose.txt", "/config/rc/kohai/create/S08.kai"),
            ("/config/rc/kohai/create/S00.kai", "/work/other/hard.kai"),
        ] {
            assert!(granted.link(Path::new(old), Path::new(new)).await.is_err(), "{old} -> {new}");
        }
        // Through `/work`, the same host directory: a rename the host allows.
        let err = granted.rename(Path::new("/work/other/a-link"), Path::new("/work/config/rc/kohai/create/S07.kai")).await.unwrap_err();
        assert!(err.to_string().contains("read-only for kohai"), "{err}");
        // A plain file still moves under the grant, and nothing was linked.
        granted.rename(Path::new("/config/rc/kohai/create/S00.kai"), Path::new("/config/rc/kohai/create/S06.kai")).await.unwrap();
        for name in ["S09.kai", "S08.kai", "S07.kai"] {
            assert!(std::fs::symlink_metadata(dir.path().join("config/rc/kohai/create").join(name)).is_err(), "{name}");
        }
        assert!(!dir.path().join("other/hard.kai").exists());
        let person = ScopedVfs::new(t.clone(), ConfigWrites::Open);
        person.symlink(Path::new("/config/rc/kohai/create/S09.kai"), Path::new("S06.kai")).await.unwrap();
    }

    /// The trees are whatever is mounted under `/config`, not a list of
    /// names: a tree added to `CONFIG_TREES` and mounted is read-only to
    /// characters with no change to this module.
    #[tokio::test]
    async fn a_newly_mounted_config_tree_is_covered_without_code_changes() {
        let (t, dir) = table().await;
        std::fs::create_dir_all(dir.path().join("config/skills")).unwrap();
        t.mount("/config/skills", LocalBackend::new(dir.path().join("config/skills"))).await;
        let w = agent(&[]);
        for path in ["/config/skills/draw.md", "/work/config/skills/draw.md"] {
            let err = w.check(&t, Path::new(path), Reach::Follow).await.expect_err(path);
            assert!(err.to_string().contains("/config/skills is read-only for kohai"), "{err}");
        }
        agent(&["/config/skills"]).check(&t, Path::new("/config/skills/draw.md"), Reach::Follow).await.unwrap();
    }

    /// A `..` after a missing name leaves nothing to judge, so the judgment
    /// refuses it itself rather than leaving it to whoever opens the path.
    #[tokio::test]
    async fn a_host_path_that_cannot_be_resolved_is_refused() {
        let (t, dir) = table().await;
        std::os::unix::fs::symlink(dir.path().join("config/rc/kohai"), dir.path().join("other/link")).unwrap();
        for tail in ["other/link/missing/../authority.toml", "other/missing/../plain.txt", "other/missing/.."] {
            let host = dir.path().join(tail);
            for writes in [&agent(&[]), &ConfigWrites::Open] {
                assert!(refuse_host_write(&t, writes, &host).await.is_err(), "write {tail}");
            }
            assert!(refuse_host_read(&t, &host).await.is_err(), "read {tail}");
            assert!(agent(&[]).check_host(&t, &host).await.is_err(), "check_host {tail}");
        }
    }

    /// A host path a verb writes without the VFS is judged like a VFS write:
    /// a tree's host file by any spelling or link, a missing leaf by its
    /// parent; and the kernel's own state is refused to every caller,
    /// persons included, except a `/config` tree kept inside it.
    #[tokio::test]
    async fn host_paths_meet_the_same_judgment() {
        let (t, dir) = table().await;
        let state = dir.path().join("state");
        std::fs::create_dir_all(state.join("cas")).unwrap();
        t.set_kernel_state([state.clone()]);
        std::os::unix::fs::symlink(dir.path().join("config/kernel"), dir.path().join("other/cfg")).unwrap();
        std::os::unix::fs::symlink(&state, dir.path().join("other/st")).unwrap();
        let w = agent(&[]);
        for host in [
            dir.path().join("config/kernel/new.toml"),
            dir.path().join("other/../config/kernel/new.toml"),
            dir.path().join("other/cfg/new.toml"),
            dir.path().join("config"),
        ] {
            let err = refuse_host_write(&t, &w, &host).await.expect_err(&host.display().to_string());
            assert!(err.to_string().contains("read-only for kohai"), "{err}");
        }
        refuse_host_write(&t, &ConfigWrites::Open, &dir.path().join("config/kernel/new.toml")).await.unwrap();
        refuse_host_write(&t, &w, &dir.path().join("other/plain.txt")).await.unwrap();
        for host in [state.join("kernel.db"), state.join("cas/../x"), dir.path().join("other/st/kernel.db"), state.clone(), dir.path().to_path_buf()] {
            for writes in [&w, &ConfigWrites::Open] {
                let err = refuse_host_write(&t, writes, &host).await.expect_err(&host.display().to_string());
                assert!(err.to_string().contains("kernel's own state"), "{err}");
            }
        }
        for host in [state.join("kernel.db"), dir.path().join("other/st/kernel.db"),
            dir.path().join("config/rc/kohai/config-writes.toml"), dir.path().join("config/rc/kohai/Authority.TOML")] {
            assert!(refuse_host_read(&t, &host).await.is_err(), "{host:?}");
        }
        refuse_host_read(&t, &dir.path().join("config/rc/kohai/create/S00.kai")).await.unwrap();
        // A `/config` tree kept inside the state directory is still served.
        let inside = state.join("config/kernel");
        std::fs::create_dir_all(&inside).unwrap();
        t.mount("/config/client", LocalBackend::new(state.join("config"))).await;
        refuse_host_write(&t, &ConfigWrites::Open, &inside.join("x.toml")).await.unwrap();
    }

    /// A character's host-only grant files are refused to every host write,
    /// whatever the caller's reach or grants, by name, case variant or link.
    /// An ordinary file beside them is still admitted.
    ///
    /// Falsified by dropping the `host_only` check in `refuse_host_write`.
    #[tokio::test]
    async fn a_host_write_never_lands_on_a_grant_file() {
        let (t, dir) = table().await;
        let rc = dir.path().join("config/rc/kohai");
        std::fs::write(rc.join("authority.toml"), "version = 1\n").unwrap();
        std::fs::write(rc.join(CONFIG_WRITES_FILE), "version = 1\n").unwrap();
        std::os::unix::fs::symlink(rc.join("authority.toml"), dir.path().join("other/innocent")).unwrap();
        std::os::unix::fs::symlink(rc.join(CONFIG_WRITES_FILE), dir.path().join("other/also-innocent")).unwrap();
        let covered = agent(&["/config/rc/kohai"]);
        let callers = [ConfigWrites::Open, covered.clone(), agent(&[])];
        for host in [
            rc.join("authority.toml"),
            rc.join(CONFIG_WRITES_FILE),
            rc.join("Authority.TOML"),
            rc.join("CONFIG-WRITES.toml"),
            dir.path().join("other/innocent"),
            dir.path().join("other/also-innocent"),
            dir.path().join("config/rc/lib/authority.toml"),
        ] {
            for writes in &callers {
                let err = refuse_host_write(&t, writes, &host).await.expect_err(&host.display().to_string());
                assert!(err.to_string().contains("host-only grant file"), "{host:?}: {err}");
            }
        }
        // The fence is narrow: a neighbor the grant covers, and a plain file, still write.
        refuse_host_write(&t, &covered, &rc.join("notes.toml")).await.unwrap();
        refuse_host_write(&t, &covered, &rc.join("create/S00.kai")).await.unwrap();
        refuse_host_write(&t, &ConfigWrites::Open, &rc.join("notes.toml")).await.unwrap();
        refuse_host_write(&t, &agent(&[]), &dir.path().join("other/plain.txt")).await.unwrap();
    }

    #[test]
    fn grants_parse_paths_under_config_and_refuse_anything_else() {
        assert_eq!(
            parse_grants("version = 1\nwrite = [\"/config/rc/kohai\", \"/config/kernel/theme.toml\"]\n").unwrap(),
            [PathBuf::from("/config/rc/kohai"), PathBuf::from("/config/kernel/theme.toml")]
        );
        assert!(parse_grants("version = 1\n").unwrap().is_empty());
        for bad in [
            "version = 2\nwrite = []\n",
            "version = 1\nwrite = [\"/tmp/x\"]\n",
            "version = 1\nwrite = [\"config/rc\"]\n",
            "version = 1\nwrite = [\"/config/rc/../kernel\"]\n",
            "version = 1\nwrite = [\"/configuration\"]\n",
            "version = 1\nwrites = [\"/config/rc\"]\n",
        ] {
            assert!(parse_grants(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_link_that_cannot_be_followed_to_its_end_is_not_judged() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("b", dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink("a", dir.path().join("b")).unwrap();
        let judged = resolve_host(&dir.path().join("a"), Reach::Follow);
        assert!(judged.is_err(), "judged as {judged:?}");
        // The name itself is still judged, so the link can be removed.
        resolve_host(&dir.path().join("a"), Reach::Name).unwrap();
    }
}
