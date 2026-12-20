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
        for (target, tree) in vfs.config_targets(path, reach).await {
            if !paths.iter().any(|grant| target.starts_with(grant)) {
                return Err(VfsError::ConfigReadOnly(Box::new(ConfigReadOnly {
                    path: path.display().to_string(),
                    tree: tree.display().to_string(),
                    character: name.clone(),
                    unusable: unusable.cloned(),
                })));
            }
        }
        Ok(())
    }

    /// [`Self::check`] for both names of a rename or link.
    pub async fn check_pair(&self, vfs: &MountTable, from: &Path, to: &Path) -> VfsResult<()> {
        self.check(vfs, from, Reach::Name).await?;
        self.check(vfs, to, Reach::Name).await
    }
}

/// The kernel's mount table as one caller sees it: reads pass through, and
/// every mutation meets the caller's [`ConfigWrites`] first. For surfaces that
/// speak [`VfsOps`](super::VfsOps) to a connection (SFTP).
pub struct ScopedVfs {
    inner: std::sync::Arc<MountTable>,
    writes: ConfigWrites,
}

impl ScopedVfs {
    pub fn new(inner: std::sync::Arc<MountTable>, writes: ConfigWrites) -> Self {
        Self { inner, writes }
    }

    async fn check(&self, path: &Path, reach: Reach) -> VfsResult<()> {
        self.writes.check(&self.inner, path, reach).await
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
        self.writes.check_pair(&self.inner, from, to).await?;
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
        self.check(path, Reach::Name).await?;
        self.inner.symlink(path, target).await
    }
    async fn link(&self, oldpath: &Path, newpath: &Path) -> VfsResult<super::FileAttr> {
        // A hard link shares the file: a name outside a tree would write it.
        self.check(oldpath, Reach::Follow).await?;
        self.check(newpath, Reach::Name).await?;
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

/// Symlink hops chased while resolving a dangling link before giving up.
const MAX_LINK_HOPS: usize = 40;

/// The host file `host` names, following links. With [`Reach::Name`] only the
/// parent is resolved. A dangling link is chased by hand, so a create through
/// it is judged where it would land.
pub(crate) fn resolve_host(host: &Path, reach: Reach) -> PathBuf {
    use super::backends::LocalBackend;
    if reach == Reach::Name {
        return match (host.parent(), host.file_name()) {
            (Some(parent), Some(name)) => LocalBackend::canonicalize_deepest_existing(parent).join(name),
            _ => host.to_path_buf(),
        };
    }
    let mut current = LocalBackend::canonicalize_deepest_existing(host);
    for _ in 0..MAX_LINK_HOPS {
        let Ok(meta) = std::fs::symlink_metadata(&current) else { break };
        if !meta.file_type().is_symlink() {
            break;
        }
        let Ok(target) = std::fs::read_link(&current) else { break };
        let next = match current.parent() {
            Some(parent) => parent.join(target),
            None => target,
        };
        current = LocalBackend::canonicalize_deepest_existing(&next);
    }
    current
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
}
