//! Guard for host mounts: character authority files are host-only.
//!
//! `<rc host root>/<character>/authority.toml`, and the grant of `/config`
//! writes beside it, `config-writes.toml`, are read by the kernel straight
//! from the host. No context, shell, `kj` verb, file tool or editor may read,
//! write, list, stat, rename onto, delete or link to it through the VFS, so the
//! file cannot be edited by the character it constrains.
//!
//! Every host mount the server installs is wrapped, because the same file is
//! reachable through any mount whose root contains the rc tree (`/`, `~/src`,
//! `/tmp`) or sits inside it. The guard judges the *resolved* host path, not
//! the virtual spelling: a symlink or `..` that lands on a protected file is
//! refused too. A mount disjoint from the rc tree is a pass-through, decided
//! once at construction. A hard link cannot be recognised after the fact, so
//! `link` refuses to create one from a protected file.

use async_trait::async_trait;
use std::path::{Component, Path, PathBuf};

use super::LocalBackend;
use crate::vfs::error::{VfsError, VfsResult};
use crate::vfs::ops::{FilePreimage, VfsOps};
use crate::vfs::types::{DirEntry, FileAttr, MountKind, SetAttr, StatFs};

/// File name that is protected at any depth of at least one directory below
/// the rc host root.
const AUTHORITY_FILE: &str = "authority.toml";

/// The host-only grant of `/config` writes, protected the same way
/// (`vfs::config_writes`).
const CONFIG_WRITES_FILE: &str = crate::vfs::config_writes::CONFIG_WRITES_FILE;

/// Any ASCII-case spelling counts: a case-insensitive host opens
/// `Authority.toml` as the file itself.
fn is_authority_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| n.eq_ignore_ascii_case(AUTHORITY_FILE) || n.eq_ignore_ascii_case(CONFIG_WRITES_FILE))
}

/// Symlink hops chased while resolving a dangling link before failing closed.
const MAX_LINK_HOPS: usize = 40;

/// Wraps a [`LocalBackend`] and refuses character authority files.
#[derive(Debug)]
pub struct AuthorityGuard {
    inner: LocalBackend,
    judge: Judge,
    /// False when the mount cannot reach the rc tree: every op passes through.
    active: bool,
}

/// Whether the final path component is followed when resolving.
#[derive(Clone, Copy, PartialEq)]
enum Resolve {
    /// The operation acts on what the final component points at.
    Follow,
    /// The operation acts on the name itself (lstat, unlink, rename, mkdir).
    Name,
}

/// The host-path arithmetic, cloneable into blocking tasks.
#[derive(Debug, Clone)]
struct Judge {
    /// Canonical host root of the mount.
    root: PathBuf,
    /// Canonical host root of the rc tree.
    rc: PathBuf,
    /// The kernel's own state, refused at and below each path
    /// ([`AuthorityGuard::with_kernel_state`]).
    state: Vec<PathBuf>,
    /// Paths inside `state` that stay served: the `/config` trees, when the
    /// state directory holds them.
    served: Vec<PathBuf>,
}

impl Judge {
    /// Canonical host path `path` (mount-relative) resolves to. A path that
    /// cannot be resolved is an error, never a path to judge.
    fn resolve(&self, path: &Path, mode: Resolve) -> VfsResult<PathBuf> {
        let resolved = self.follow(path, mode)?;
        LocalBackend::refuse_unresolved_parent(&resolved, path)?;
        Ok(resolved)
    }

    fn follow(&self, path: &Path, mode: Resolve) -> VfsResult<PathBuf> {
        let rel = path.strip_prefix("/").unwrap_or(path);
        let full = self.root.join(rel);
        match mode {
            Resolve::Name => match (full.parent(), full.file_name()) {
                (Some(parent), Some(name)) => {
                    Ok(LocalBackend::canonicalize_deepest_existing(parent).join(name))
                }
                _ => Ok(full),
            },
            Resolve::Follow => {
                let mut current = LocalBackend::canonicalize_deepest_existing(&full);
                let mut hops = 0;
                // A dangling link canonicalizes as itself; chase it by hand so
                // a create through it cannot land on a protected name.
                while let Ok(meta) = std::fs::symlink_metadata(&current) {
                    if !meta.file_type().is_symlink() {
                        break;
                    }
                    hops += 1;
                    if hops > MAX_LINK_HOPS {
                        return Err(VfsError::permission_denied(format!(
                            "{}: too many symbolic links",
                            path.display()
                        )));
                    }
                    let target = std::fs::read_link(&current).map_err(VfsError::from)?;
                    let next = match current.parent() {
                        Some(parent) => parent.join(target),
                        None => target,
                    };
                    current = LocalBackend::canonicalize_deepest_existing(&next);
                }
                Ok(current)
            }
        }
    }

    /// `path` joined under the mount root and normalised without touching the
    /// filesystem: `.` dropped, `..` pops (never above the root).
    fn lexical(&self, path: &Path) -> PathBuf {
        let mut out = self.root.clone();
        let floor = out.components().count();
        for c in path.components() {
            match c {
                Component::Normal(n) => out.push(n),
                Component::ParentDir if out.components().count() > floor => {
                    out.pop();
                }
                _ => {}
            }
        }
        out
    }

    /// Inside the rc tree, rc root included.
    fn in_rc(&self, host: &Path) -> bool {
        host.starts_with(&self.rc)
    }

    /// At or below a kernel state path and not inside a served tree.
    fn is_state(&self, host: &Path) -> bool {
        self.state.iter().any(|dir| host.starts_with(dir)) && !self.served.iter().any(|tree| host.starts_with(tree))
    }

    /// Moving `host` would carry kernel state with it.
    fn holds_state(&self, host: &Path) -> bool {
        self.state.iter().any(|dir| dir.starts_with(host))
    }

    fn is_authority(&self, host: &Path) -> bool {
        let Ok(rel) = host.strip_prefix(&self.rc) else { return false };
        // Character names may contain `/`, so any depth below the rc root counts.
        rel.components().count() >= 2
            && rel.components().all(|c| matches!(c, Component::Normal(_)))
            && rel.file_name().is_some_and(is_authority_name)
    }

    /// A directory below the rc root, where `authority.toml` is hidden.
    fn hides_authority(&self, host: &Path) -> bool {
        host != self.rc && host.starts_with(&self.rc)
    }

    /// Moving this name would move authority files out from under the guard:
    /// the rc root, any ancestor of it, or a directory under it holding one
    /// at any depth.
    fn holds_authority(&self, host: &Path) -> bool {
        if self.rc.starts_with(host) {
            return true;
        }
        self.hides_authority(host) && Self::contains_authority(host, false, 0)
    }

    /// A symlink that is not known to point at an existing non-directory.
    fn is_risky_link(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
            && !std::fs::metadata(path).is_ok_and(|m| !m.is_dir())
    }

    /// Whether `dir` (not followed through links) holds an `authority.toml`
    /// anywhere below it, or with `links` a symlink that could lead to a
    /// directory. Unreadable directories count as holding one.
    fn contains_authority(dir: &Path, links: bool, depth: usize) -> bool {
        if depth > MAX_LINK_HOPS {
            return true;
        }
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return true };
        for entry in entries {
            let Ok(entry) = entry else { return true };
            let Ok(kind) = entry.file_type() else { return true };
            if kind.is_dir() {
                if Self::contains_authority(&entry.path(), links, depth + 1) {
                    return true;
                }
            } else if is_authority_name(&entry.file_name()) || (links && Self::is_risky_link(&entry.path())) {
                return true;
            }
        }
        false
    }
}

impl AuthorityGuard {
    /// Guard `inner`, protecting `<rc_host_root>/<dir>/authority.toml`.
    pub fn new(inner: LocalBackend, rc_host_root: impl AsRef<Path>) -> Self {
        let rc_host_root = rc_host_root.as_ref();
        let rc = rc_host_root.canonicalize().unwrap_or_else(|_| rc_host_root.to_path_buf());
        let root = inner.root().to_path_buf();
        let active = root.starts_with(&rc) || rc.starts_with(&root);
        Self { inner, judge: Judge { root, rc, state: Vec::new(), served: Vec::new() }, active }
    }

    /// Also refuse the kernel's own state, for read and write, at and below
    /// each of `state`: the data directory (`kernel.db`, CAS objects, the
    /// index), the directory holding `auth.db` and the host key, and the
    /// database files by name. The kernel opens them directly; no caller
    /// reaches them through the VFS. Paths under `served` (the `/config`
    /// trees, when a test or a small install keeps them inside the data
    /// directory) stay served. Names stay visible in their parent's listing.
    pub fn with_kernel_state(
        mut self, state: impl IntoIterator<Item = PathBuf>, served: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        let canonical = |path: PathBuf| crate::vfs::config_writes::canonical_or_parent(&path);
        for path in state {
            let path = canonical(path);
            self.active |= path.starts_with(&self.judge.root) || self.judge.root.starts_with(&path);
            self.judge.state.push(path);
        }
        self.judge.served.extend(served.into_iter().map(canonical));
        self
    }

    fn refusal(path: &Path) -> VfsError {
        VfsError::permission_denied(format!(
            "{} is a character authority file; it is edited on the host, not through the VFS",
            path.display()
        ))
    }

    fn state_refusal(path: &Path) -> VfsError {
        crate::vfs::config_writes::kernel_state_refusal(path)
    }

    async fn judge<T: Send + 'static>(
        &self, f: impl FnOnce(&Judge) -> VfsResult<T> + Send + 'static,
    ) -> VfsResult<T> {
        let judge = self.judge.clone();
        tokio::task::spawn_blocking(move || f(&judge))
            .await
            .map_err(|e| VfsError::other(format!("authority guard: join failed: {e}")))?
    }

    /// Refuse `path` when it resolves to a protected file.
    async fn check(&self, path: &Path, mode: Resolve) -> VfsResult<()> {
        if !self.active {
            return Ok(());
        }
        let owned = path.to_path_buf();
        let (authority, state) = self
            .judge(move |j| {
                let (named, resolved) = (j.lexical(&owned), j.resolve(&owned, mode)?);
                Ok((
                    j.is_authority(&named) || j.is_authority(&resolved),
                    j.is_state(&named) || j.is_state(&resolved),
                ))
            })
            .await?;
        if authority {
            Err(Self::refusal(path))
        } else if state {
            Err(Self::state_refusal(path))
        } else {
            Ok(())
        }
    }

    /// Refuse moving a name that carries authority files with it.
    async fn check_rename_source(&self, path: &Path) -> VfsResult<()> {
        if !self.active {
            return Ok(());
        }
        let owned = path.to_path_buf();
        let (authority, state) = self
            .judge(move |j| {
                let source = j.resolve(&owned, Resolve::Name)?;
                Ok((j.holds_authority(&source), j.holds_state(&source)))
            })
            .await?;
        if authority {
            Err(Self::refusal(&path.join(AUTHORITY_FILE)))
        } else if state {
            Err(Self::state_refusal(path))
        } else {
            Ok(())
        }
    }

    /// A rename into the rc tree may not bring an authority file, or a link
    /// that could lead to a directory, with it.
    async fn check_rename_into_rc(&self, from: &Path, to: &Path) -> VfsResult<()> {
        if !self.active {
            return Ok(());
        }
        let (owned_from, to) = (from.to_path_buf(), to.to_path_buf());
        let refused = self
            .judge(move |j| {
                let dest = j.resolve(&to, Resolve::Name)?;
                if !(j.in_rc(&j.lexical(&to)) || j.in_rc(&dest)) {
                    return Ok(false);
                }
                let src = j.resolve(&owned_from, Resolve::Name)?;
                Ok(Judge::is_risky_link(&src) || Judge::contains_authority(&src, true, 0))
            })
            .await?;
        if refused {
            Err(VfsError::permission_denied(format!(
                "{}: cannot be moved into the rc tree; it carries a character authority file or a link that could reach one",
                from.display()
            )))
        } else {
            Ok(())
        }
    }

    /// A link inside the rc tree must point at an existing non-directory.
    async fn check_symlink(&self, path: &Path, target: &Path) -> VfsResult<()> {
        if !self.active {
            return Ok(());
        }
        let (owned, target) = (path.to_path_buf(), target.to_path_buf());
        let refused = self
            .judge(move |j| {
                let at = j.resolve(&owned, Resolve::Name)?;
                if !(j.in_rc(&j.lexical(&owned)) || j.in_rc(&at)) {
                    return Ok(false);
                }
                let dest = match at.parent() {
                    Some(parent) => parent.join(&target),
                    None => target.clone(),
                };
                Ok(std::fs::metadata(&dest).map_or(true, |m| m.is_dir()))
            })
            .await?;
        if refused {
            Err(VfsError::permission_denied(format!(
                "{}: a link inside the rc tree must point at an existing file, not a directory",
                path.display()
            )))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl VfsOps for AuthorityGuard {
    async fn getattr(&self, path: &Path) -> VfsResult<FileAttr> {
        self.check(path, Resolve::Name).await?;
        self.inner.getattr(path).await
    }

    async fn readdir(&self, path: &Path) -> VfsResult<Vec<DirEntry>> {
        if !self.active {
            return self.inner.readdir(path).await;
        }
        let owned = path.to_path_buf();
        let (hide, state) = self
            .judge(move |j| {
                let (named, resolved) = (j.lexical(&owned), j.resolve(&owned, Resolve::Follow)?);
                Ok((j.hides_authority(&named) || j.hides_authority(&resolved), j.is_state(&named) || j.is_state(&resolved)))
            })
            .await?;
        if state {
            return Err(Self::state_refusal(path));
        }
        let mut entries = self.inner.readdir(path).await?;
        if hide {
            entries.retain(|e| !is_authority_name(std::ffi::OsStr::new(&e.name)));
        }
        Ok(entries)
    }

    async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        self.check(path, Resolve::Follow).await?;
        self.inner.read(path, offset, size).await
    }

    async fn readlink(&self, path: &Path) -> VfsResult<PathBuf> {
        self.check(path, Resolve::Name).await?;
        self.inner.readlink(path).await
    }

    async fn write(&self, path: &Path, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.check(path, Resolve::Follow).await?;
        self.inner.write(path, offset, data).await
    }

    async fn create(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
        self.check(path, Resolve::Follow).await?;
        self.inner.create(path, mode).await
    }

    async fn mkdir(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
        self.check(path, Resolve::Name).await?;
        self.inner.mkdir(path, mode).await
    }

    async fn unlink(&self, path: &Path) -> VfsResult<()> {
        self.check(path, Resolve::Name).await?;
        self.inner.unlink(path).await
    }

    async fn rmdir(&self, path: &Path) -> VfsResult<()> {
        self.check(path, Resolve::Name).await?;
        self.inner.rmdir(path).await
    }

    async fn rename(&self, from: &Path, to: &Path) -> VfsResult<()> {
        self.check(from, Resolve::Name).await?;
        self.check(to, Resolve::Name).await?;
        self.check_rename_source(from).await?;
        self.check_rename_into_rc(from, to).await?;
        self.inner.rename(from, to).await
    }

    async fn truncate(&self, path: &Path, size: u64) -> VfsResult<()> {
        self.check(path, Resolve::Follow).await?;
        self.inner.truncate(path, size).await
    }

    async fn setattr(&self, path: &Path, attr: SetAttr) -> VfsResult<FileAttr> {
        self.check(path, Resolve::Follow).await?;
        self.inner.setattr(path, attr).await
    }

    async fn symlink(&self, path: &Path, target: &Path) -> VfsResult<FileAttr> {
        self.check(path, Resolve::Name).await?;
        self.check_symlink(path, target).await?;
        self.inner.symlink(path, target).await
    }

    async fn link(&self, oldpath: &Path, newpath: &Path) -> VfsResult<FileAttr> {
        self.check(oldpath, Resolve::Follow).await?;
        self.check(newpath, Resolve::Name).await?;
        self.inner.link(oldpath, newpath).await
    }

    fn read_only(&self) -> bool {
        self.inner.read_only()
    }

    async fn statfs(&self) -> VfsResult<StatFs> {
        self.inner.statfs().await
    }

    fn opaque_to_sweeps(&self) -> bool {
        self.inner.opaque_to_sweeps()
    }

    async fn real_path(&self, path: &Path) -> VfsResult<Option<PathBuf>> {
        self.check(path, Resolve::Follow).await?;
        self.inner.real_path(path).await
    }

    /// The mount's root directory, never a protected file.
    fn real_root(&self) -> Option<PathBuf> {
        self.inner.real_root()
    }

    fn is_workspace(&self) -> bool {
        self.inner.is_workspace()
    }

    fn mount_kind(&self) -> MountKind {
        self.inner.mount_kind()
    }

    async fn read_all(&self, path: &Path) -> VfsResult<Vec<u8>> {
        self.check(path, Resolve::Follow).await?;
        self.inner.read_all(path).await
    }

    async fn write_all(&self, path: &Path, data: &[u8]) -> VfsResult<()> {
        self.check(path, Resolve::Follow).await?;
        self.inner.write_all(path, data).await
    }

    async fn write_all_with_preimage(
        &self, path: &Path, data: &[u8], limit: Option<usize>,
    ) -> VfsResult<FilePreimage> {
        self.check(path, Resolve::Follow).await?;
        self.inner.write_all_with_preimage(path, data, limit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MountTable;
    use kaijutsu_types::paths::RC_ROOT;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    /// An rc tree with two characters, mounted through the guard like production.
    async fn rc() -> (MountTable, TempDir) {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for c in ["claude", "kohai"] {
            std::fs::create_dir_all(root.join(c).join("create")).unwrap();
            std::fs::write(root.join(c).join(AUTHORITY_FILE), "secret = true\n").unwrap();
            std::fs::write(root.join(c).join("rc.toml"), "ok\n").unwrap();
            std::fs::write(root.join(c).join("create/S10-x.kai"), "echo\n").unwrap();
            std::fs::write(root.join(c).join("create").join(AUTHORITY_FILE), "nested\n").unwrap();
        }
        let table = MountTable::new();
        table.mount(RC_ROOT, AuthorityGuard::new(LocalBackend::new(root), root)).await;
        (table, dir)
    }

    fn p(rel: &str) -> PathBuf {
        PathBuf::from(format!("{RC_ROOT}/{rel}"))
    }

    fn assert_refused<T: std::fmt::Debug>(r: VfsResult<T>, what: &str) {
        match r {
            Err(e) => {
                assert!(e.is_permission_denied(), "{what}: wrong error kind: {e:?}");
                assert!(e.to_string().contains("character authority file"), "{what}: {e}");
            }
            Ok(v) => panic!("{what}: was allowed: {v:?}"),
        }
    }

    #[tokio::test]
    async fn refuses_read_stat_and_readlink() {
        let (t, _d) = rc().await;
        let f = p("claude/authority.toml");
        assert_refused(t.read(&f, 0, 100).await, "read");
        assert_refused(t.read_all(&f).await, "read_all");
        assert_refused(t.getattr(&f).await, "getattr");
        assert_refused(t.readlink(&f).await, "readlink");
        assert_refused(t.real_path(&f).await, "real_path");
        assert!(!t.exists(&f).await, "exists must say no");
    }

    #[tokio::test]
    async fn refuses_every_mutation_of_the_file() {
        let (t, d) = rc().await;
        let f = p("claude/authority.toml");
        assert_refused(t.write(&f, 0, b"x").await, "write");
        assert_refused(t.write_all(&f, b"x").await, "write_all");
        assert_refused(t.write_all_with_preimage(&f, b"x", None).await, "write_all_with_preimage");
        assert_refused(t.create(&f, 0o644).await, "create");
        assert_refused(t.truncate(&f, 0).await, "truncate");
        assert_refused(t.setattr(&f, SetAttr::default()).await, "setattr");
        assert_refused(t.unlink(&f).await, "unlink");
        assert_refused(t.mkdir(&f, 0o755).await, "mkdir");
        assert_refused(t.symlink(&f, Path::new("rc.toml")).await, "symlink at");
        assert_refused(t.link(&p("claude/rc.toml"), &f).await, "link onto");
        assert_refused(t.link(&f, &p("claude/copy")).await, "link from");
        assert_eq!(
            std::fs::read_to_string(d.path().join("claude/authority.toml")).unwrap(),
            "secret = true\n"
        );
        assert!(!d.path().join("claude/copy").exists());
    }

    #[tokio::test]
    async fn refuses_rename_onto_and_from() {
        let (t, d) = rc().await;
        let f = p("claude/authority.toml");
        assert_refused(t.rename(&p("claude/rc.toml"), &f).await, "rename onto");
        assert_refused(t.rename(&f, &p("claude/moved")).await, "rename from");
        assert_refused(t.rename(&f, &p("kohai/authority.toml")).await, "rename to another character");
        assert_eq!(std::fs::read_to_string(d.path().join("claude/rc.toml")).unwrap(), "ok\n");
    }

    #[tokio::test]
    async fn refuses_moving_a_character_directory_with_its_file() {
        let (t, d) = rc().await;
        assert_refused(t.rename(&p("claude"), &p("elsewhere")).await, "rename dir");
        assert!(d.path().join("claude/authority.toml").exists());
        // a directory without an authority file moves freely
        std::fs::create_dir(d.path().join("lib")).unwrap();
        t.rename(&p("lib"), &p("lib2")).await.unwrap();
    }

    #[tokio::test]
    async fn listing_omits_the_file_but_keeps_the_rest() {
        let (t, _d) = rc().await;
        let names: Vec<_> = t.readdir(&p("claude")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["create", "rc.toml"]);
        let nested: Vec<_> = t.readdir(&p("claude/create")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(nested, ["S10-x.kai"]);
    }

    #[tokio::test]
    async fn other_names_stay_usable_and_nested_authority_files_are_protected() {
        let (t, _d) = rc().await;
        assert_eq!(t.read_all(&p("claude/rc.toml")).await.unwrap(), b"ok\n");
        t.write_all(&p("claude/create/S10-x.kai"), b"new\n").await.unwrap();
        t.create(&p("claude/create/S20-y.kai"), 0o644).await.unwrap();
        t.rename(&p("claude/create/S20-y.kai"), &p("claude/create/S21-y.kai")).await.unwrap();
        t.unlink(&p("claude/create/S21-y.kai")).await.unwrap();
        // a file named authority.toml directly under the rc root is no character's
        t.write_all(&p("authority.toml"), b"top\n").await.unwrap();
        // any deeper one is protected (character names may contain `/`)
        assert_refused(t.read_all(&p("claude/create/authority.toml")).await, "nested read");
        assert_refused(t.write_all(&p("claude/create/deep/authority.toml"), b"x").await, "deep write");
        // a new character directory can hold its other files
        t.write_all(&p("newchar/rc.toml"), b"n\n").await.unwrap();
    }

    /// The grant of `/config` writes is host-only like `authority.toml`, so
    /// no character can write its own grant, whatever its `/config` reach.
    #[tokio::test]
    async fn the_config_writes_grant_is_host_only_too() {
        let (t, d) = rc().await;
        let f = p("claude/config-writes.toml");
        assert_refused(t.write_all(&f, b"version = 1\nwrite = [\"/config\"]\n").await, "create the grant");
        std::fs::write(d.path().join("claude/config-writes.toml"), "version = 1\n").unwrap();
        assert_refused(t.read_all(&f).await, "read the grant");
        assert_refused(t.write_all(&f, b"version = 1\nwrite = [\"/config\"]\n").await, "rewrite the grant");
        assert_refused(t.unlink(&f).await, "remove the grant");
        assert_refused(t.write_all(&p("claude/Config-Writes.toml"), b"x").await, "case variant");
        let names: Vec<_> = t.readdir(&p("claude")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert!(!names.iter().any(|n| n == "config-writes.toml"), "{names:?}");
        assert_eq!(std::fs::read_to_string(d.path().join("claude/config-writes.toml")).unwrap(), "version = 1\n");
    }

    /// The kernel's state directory is refused at and below, by every route
    /// and spelling, except a `/config` tree kept inside it; its name stays
    /// in its parent's listing.
    #[tokio::test]
    async fn the_kernel_state_is_never_served() {
        let d = TempDir::new().unwrap();
        let data = d.path().join("data");
        std::fs::create_dir_all(data.join("kernel")).unwrap();
        std::fs::create_dir_all(data.join("config/kernel")).unwrap();
        for name in ["kernel/kernel.db", "kernel/kernel.db-wal", "auth.db", "host_key", "config/kernel/gate.toml"] {
            std::fs::write(data.join(name), "bytes").unwrap();
        }
        std::fs::write(d.path().join("notes.txt"), "bytes").unwrap();
        symlink(data.join("kernel/kernel.db"), d.path().join("alias")).unwrap();
        symlink(&data, d.path().join("dir-alias")).unwrap();
        let rc = d.path().join("rc");
        std::fs::create_dir_all(&rc).unwrap();
        let t = MountTable::new();
        t.mount("/host", AuthorityGuard::new(LocalBackend::new(d.path()), &rc)
            .with_kernel_state([data.clone()], [data.join("config/kernel")])).await;
        let refused = |r: VfsResult<Vec<u8>>, what: &str| match r {
            Err(e) => assert!(e.is_permission_denied() && e.to_string().contains("kernel's own state"), "{what}: {e}"),
            Ok(_) => panic!("{what}: was served"),
        };
        for path in ["/host/data/kernel/kernel.db", "/host/data/kernel/kernel.db-wal", "/host/data/auth.db",
            "/host/data/host_key", "/host/alias", "/host/dir-alias/auth.db", "/host/data/kernel/../auth.db",
            "/host/./data/auth.db", "/host//data/auth.db", "/host/data/config/../auth.db"] {
            refused(t.read_all(Path::new(path)).await, path);
        }
        assert!(t.readdir(Path::new("/host/data")).await.is_err(), "the state directory does not list");
        assert!(t.getattr(Path::new("/host/data/kernel")).await.is_err(), "stat");
        assert!(t.write_all(Path::new("/host/data/kernel/new.db"), b"x").await.is_err(), "write");
        assert!(t.unlink(Path::new("/host/data/auth.db")).await.is_err(), "unlink");
        assert!(t.rename(Path::new("/host/data"), Path::new("/host/moved")).await.is_err(), "move the directory");
        assert!(t.rename(Path::new("/host/notes.txt"), Path::new("/host/data/notes.txt")).await.is_err(), "move into it");
        assert_eq!(t.read_all(Path::new("/host/data/config/kernel/gate.toml")).await.unwrap(), b"bytes", "a tree inside stays served");
        assert_eq!(t.read_all(Path::new("/host/notes.txt")).await.unwrap(), b"bytes");
        let names: Vec<_> = t.readdir(Path::new("/host")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert!(names.iter().any(|n| n == "data"), "names stay visible: {names:?}");
        assert_eq!(std::fs::read_to_string(data.join("auth.db")).unwrap(), "bytes");
        assert!(data.exists());
    }

    #[tokio::test]
    async fn a_slashed_character_name_is_protected_at_every_level() {
        let (t, d) = rc().await;
        let dir = d.path().join("audio/harbor");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(AUTHORITY_FILE), "secret\n").unwrap();
        std::fs::write(dir.join("rc.toml"), "ok\n").unwrap();
        let f = p("audio/harbor/authority.toml");
        assert_refused(t.read_all(&f).await, "read");
        assert_refused(t.getattr(&f).await, "stat");
        assert_refused(t.write_all(&f, b"x").await, "write");
        assert_refused(t.unlink(&f).await, "unlink");
        let names: Vec<_> = t.readdir(&p("audio/harbor")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["rc.toml"]);
        assert_refused(t.rename(&p("audio"), &p("audio2")).await, "rename audio/");
        assert_refused(t.rename(&p("audio/harbor"), &p("harbor")).await, "rename audio/harbor");
        assert_eq!(std::fs::read_to_string(dir.join(AUTHORITY_FILE)).unwrap(), "secret\n");
        t.write_all(&p("audio/harbor/rc.toml"), b"r2\n").await.unwrap();
    }

    /// The guard refuses what it cannot resolve; it does not count on the
    /// backend under it to do so.
    #[test]
    fn the_judge_refuses_a_path_it_cannot_resolve() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let judge = Judge { root: root.clone(), rc: root.join("rc"), state: Vec::new(), served: Vec::new() };
        for mode in [Resolve::Follow, Resolve::Name] {
            for path in ["missing/../file", "a/missing/../../file"] {
                assert!(judge.resolve(Path::new(path), mode).is_err(), "{path}");
            }
        }
    }

    /// A `..` after a name that does not exist cannot be resolved, so no
    /// operation may act on it: through a link, the host would create the
    /// missing directory inside the link's target and land beside it, outside
    /// the mount.
    #[tokio::test]
    async fn dotdot_after_a_missing_name_leaves_no_way_out_of_the_mount() {
        let (t, rc) = rc().await;
        let work = TempDir::new().unwrap();
        std::fs::write(work.path().join("mine"), "m\n").unwrap();
        symlink(rc.path().join("claude"), work.path().join("link")).unwrap();
        t.mount("/work", AuthorityGuard::new(LocalBackend::new(work.path()), rc.path())).await;
        let out = Path::new("/work/link/missing/../authority.toml");

        assert!(t.write_all(out, b"x").await.is_err(), "write_all");
        assert!(t.write_all_with_preimage(out, b"x", None).await.is_err(), "write_all_with_preimage");
        assert!(t.create(Path::new("/work/link/missing/../made"), 0o644).await.is_err(), "create");
        assert!(t.mkdir(Path::new("/work/link/missing/../made-dir"), 0o755).await.is_err(), "mkdir");
        assert!(t.symlink(Path::new("/work/link/missing/../made-link"), Path::new("rc.toml")).await.is_err(), "symlink");
        assert!(t.rename(Path::new("/work/mine"), Path::new("/work/link/missing/../moved")).await.is_err(), "rename");
        assert!(t.link(Path::new("/work/mine"), Path::new("/work/link/missing/../hard")).await.is_err(), "link");

        assert_eq!(std::fs::read_to_string(rc.path().join("claude/authority.toml")).unwrap(), "secret = true\n");
        let mut names: Vec<_> = std::fs::read_dir(rc.path().join("claude"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["authority.toml", "create", "rc.toml"]);
    }

    #[tokio::test]
    async fn dotdot_spellings_are_judged_by_resolved_path() {
        let (t, _d) = rc().await;
        assert_refused(t.read_all(&p("kohai/../claude/authority.toml")).await, "dotdot");
        assert_refused(t.read_all(&p("claude/create/../authority.toml")).await, "inner dotdot");
        assert_refused(t.read_all(&p("claude/./authority.toml")).await, "curdir");
        assert_refused(t.read_all(&p("claude//authority.toml")).await, "double slash");
    }

    #[tokio::test]
    async fn a_symlink_in_the_tree_cannot_reach_the_file() {
        let (t, d) = rc().await;
        let root = d.path();
        symlink("../claude/authority.toml", root.join("kohai/x")).unwrap();
        symlink("claude", root.join("alias")).unwrap();
        symlink("authority.toml", root.join("claude/dangling-ok")).unwrap();
        symlink("authority.toml", root.join("claude/fresh")).unwrap();
        std::fs::remove_file(root.join("claude/authority.toml")).unwrap();

        assert_refused(t.read_all(&p("kohai/x")).await, "read through link");
        assert_refused(t.read(&p("kohai/x"), 0, 10).await, "read through link");
        assert_refused(t.write_all(&p("kohai/x"), b"owned").await, "write through link");
        assert_refused(t.write_all(&p("alias/authority.toml"), b"owned").await, "write through dir link");
        assert_refused(t.create(&p("alias/authority.toml"), 0o644).await, "create through dir link");
        assert_refused(t.create(&p("claude/fresh"), 0o644).await, "create through dangling link");
        assert_refused(t.write_all(&p("claude/fresh"), b"owned").await, "write through dangling link");
        assert!(!root.join("claude/authority.toml").exists(), "nothing was created on the host");
        let names: Vec<_> = t.readdir(&p("alias")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert!(!names.iter().any(|n| n == AUTHORITY_FILE));

        // the link itself is just a name: it can be removed
        t.unlink(&p("kohai/x")).await.unwrap();
        assert!(std::fs::symlink_metadata(root.join("kohai/x")).is_err());
    }

    #[tokio::test]
    async fn a_missing_parent_behind_a_link_is_still_judged() {
        let (t, d) = rc().await;
        symlink(".", d.path().join("self")).unwrap();
        assert_refused(t.write_all(&p("self/fresh/authority.toml"), b"x").await, "missing parent");
        assert!(!d.path().join("fresh").exists());
    }

    #[tokio::test]
    async fn a_symlink_cycle_fails_closed() {
        let (t, d) = rc().await;
        symlink("b", d.path().join("a")).unwrap();
        symlink("a", d.path().join("b")).unwrap();
        assert!(t.write_all(&p("a"), b"x").await.is_err());
    }

    /// `<tmp>/cfg/rc/<character>/...` plus unrelated files, for mounts that
    /// are not the rc tree itself.
    fn host_tree() -> TempDir {
        let dir = TempDir::new().unwrap();
        let rc = dir.path().join("cfg/rc");
        for c in ["claude", "kohai"] {
            std::fs::create_dir_all(rc.join(c)).unwrap();
            std::fs::write(rc.join(c).join(AUTHORITY_FILE), "secret = true\n").unwrap();
            std::fs::write(rc.join(c).join("rc.toml"), "ok\n").unwrap();
        }
        std::fs::write(dir.path().join("cfg/other.txt"), "other\n").unwrap();
        std::fs::write(dir.path().join("note.txt"), "note\n").unwrap();
        dir
    }

    fn rc_of(dir: &TempDir) -> PathBuf {
        dir.path().join("cfg/rc")
    }

    #[tokio::test]
    async fn a_read_only_root_mount_refuses_and_hides_the_file() {
        let d = host_tree();
        let t = MountTable::new();
        t.mount("/", AuthorityGuard::new(LocalBackend::read_only(d.path()), rc_of(&d))).await;
        let f = Path::new("/cfg/rc/claude/authority.toml");
        assert_refused(t.read(f, 0, 100).await, "read");
        assert_refused(t.read_all(f).await, "read_all");
        assert_refused(t.getattr(f).await, "getattr");
        assert_refused(t.real_path(f).await, "real_path");
        assert_refused(t.read_all(Path::new("/cfg/rc/kohai/../claude/authority.toml")).await, "dotdot");
        let names: Vec<_> = t.readdir(Path::new("/cfg/rc/claude")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["rc.toml"]);
        assert_eq!(t.read_all(Path::new("/cfg/rc/claude/rc.toml")).await.unwrap(), b"ok\n");
        assert_eq!(t.read_all(Path::new("/note.txt")).await.unwrap(), b"note\n");
        assert!(t.real_path(Path::new("/note.txt")).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_workspace_mount_above_the_rc_root_cannot_touch_the_file() {
        let d = host_tree();
        let t = MountTable::new();
        t.mount("/w", AuthorityGuard::new(LocalBackend::new(d.path()).workspace(), rc_of(&d))).await;
        let f = Path::new("/w/cfg/rc/claude/authority.toml");
        assert_refused(t.write_all(f, b"x").await, "write_all");
        assert_refused(t.write(f, 0, b"x").await, "write");
        assert_refused(t.write_all_with_preimage(f, b"x", None).await, "write_all_with_preimage");
        assert_refused(t.create(f, 0o644).await, "create");
        assert_refused(t.unlink(f).await, "unlink");
        assert_refused(t.rename(Path::new("/w/note.txt"), f).await, "rename onto");
        assert_refused(t.rename(f, Path::new("/w/moved")).await, "rename from");
        // moving the character dir, the rc root or an ancestor would carry the file away
        assert_refused(t.rename(Path::new("/w/cfg/rc/claude"), Path::new("/w/c2")).await, "rename char dir");
        assert_refused(t.rename(Path::new("/w/cfg/rc"), Path::new("/w/rc2")).await, "rename rc root");
        assert_refused(t.rename(Path::new("/w/cfg"), Path::new("/w/cfg2")).await, "rename ancestor");
        assert_eq!(
            std::fs::read_to_string(rc_of(&d).join("claude/authority.toml")).unwrap(),
            "secret = true\n"
        );
        // everything else is served as before
        t.write_all(Path::new("/w/note.txt"), b"n2\n").await.unwrap();
        t.write_all(Path::new("/w/cfg/rc/claude/rc.toml"), b"r2\n").await.unwrap();
        t.create(Path::new("/w/cfg/rc/claude/S10.kai"), 0o644).await.unwrap();
        t.rename(Path::new("/w/cfg/other.txt"), Path::new("/w/cfg/other2.txt")).await.unwrap();
        t.unlink(Path::new("/w/cfg/other2.txt")).await.unwrap();
        let names: Vec<_> = t.readdir(Path::new("/w/cfg/rc/claude")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["S10.kai", "rc.toml"]);
    }

    #[tokio::test]
    async fn a_mount_inside_a_character_directory_refuses_its_file() {
        let d = host_tree();
        let t = MountTable::new();
        t.mount("/c", AuthorityGuard::new(LocalBackend::new(rc_of(&d).join("claude")), rc_of(&d))).await;
        let f = Path::new("/c/authority.toml");
        assert_refused(t.read_all(f).await, "read");
        assert_refused(t.write_all(f, b"x").await, "write");
        assert_refused(t.unlink(f).await, "unlink");
        let names: Vec<_> = t.readdir(Path::new("/c")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["rc.toml"]);
        t.write_all(Path::new("/c/rc.toml"), b"r2\n").await.unwrap();
        assert_refused(t.write_all(Path::new("/c/sub/authority.toml"), b"x").await, "nested");
        t.write_all(Path::new("/c/sub/other.toml"), b"deep\n").await.unwrap();
    }

    #[tokio::test]
    async fn a_disjoint_mount_is_a_pass_through() {
        let d = host_tree();
        let other = TempDir::new().unwrap();
        std::fs::create_dir(other.path().join("x")).unwrap();
        std::fs::write(other.path().join("x/authority.toml"), "mine\n").unwrap();
        let guard = AuthorityGuard::new(LocalBackend::new(other.path()), rc_of(&d));
        assert!(!guard.active, "decided at construction");
        let t = MountTable::new();
        t.mount("/o", guard).await;
        assert_eq!(t.read_all(Path::new("/o/x/authority.toml")).await.unwrap(), b"mine\n");
        t.write_all(Path::new("/o/x/authority.toml"), b"edited\n").await.unwrap();
        let names: Vec<_> = t.readdir(Path::new("/o/x")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["authority.toml"]);
    }

    /// A directory holding an authority file, outside the rc tree.
    fn outside_with_authority() -> TempDir {
        let out = TempDir::new().unwrap();
        std::fs::write(out.path().join(AUTHORITY_FILE), "planted = true\n").unwrap();
        out
    }

    fn assert_denied<T: std::fmt::Debug>(r: VfsResult<T>, what: &str) {
        match r {
            Err(e) => assert!(e.is_permission_denied(), "{what}: wrong error kind: {e:?}"),
            Ok(v) => panic!("{what}: was allowed: {v:?}"),
        }
    }

    #[tokio::test]
    async fn a_symlink_to_a_directory_cannot_be_made_in_the_rc_tree() {
        let (t, d) = rc().await;
        let out = outside_with_authority();
        // a fresh character name, and a character whose directory was emptied away
        assert_denied(t.symlink(&p("fresh"), out.path()).await, "symlink at fresh name");
        std::fs::remove_dir_all(d.path().join("kohai")).unwrap();
        assert_denied(t.symlink(&p("kohai"), out.path()).await, "symlink over removed dir");
        assert_denied(t.symlink(&p("claude/sub"), out.path()).await, "symlink nested");
        assert_denied(t.symlink(&p("dangling"), Path::new("/nonexistent-c0ffee")).await, "dangling");
        assert!(std::fs::symlink_metadata(d.path().join("fresh")).is_err());
        assert!(std::fs::symlink_metadata(d.path().join("kohai")).is_err());
        // a link to a regular file, like the shipped rc seeds, is fine
        t.symlink(&p("claude/create/S11-x.kai"), Path::new("S10-x.kai")).await.unwrap();
    }

    #[tokio::test]
    async fn an_ancestor_symlink_planted_on_the_host_is_judged_lexically() {
        let (t, d) = rc().await;
        let out = outside_with_authority();
        std::fs::write(out.path().join("rc.toml"), "ok\n").unwrap();
        symlink(out.path(), d.path().join("ghost")).unwrap();
        let f = p("ghost/authority.toml");
        assert_refused(t.read_all(&f).await, "read_all");
        assert_refused(t.read(&f, 0, 10).await, "read");
        assert_refused(t.getattr(&f).await, "getattr");
        assert_refused(t.write_all(&f, b"x").await, "write_all");
        assert_refused(t.unlink(&f).await, "unlink");
        assert_refused(t.create(&f, 0o644).await, "create");
        // the backend may refuse the listing itself; if it answers, the file is hidden
        // The backend refuses to list through the escaping link; any other
        // outcome must at least hide the file.
        match t.readdir(&p("ghost")).await {
            Ok(entries) => assert!(!entries.iter().any(|e| e.name == AUTHORITY_FILE), "listing shows the file"),
            Err(e) => assert!(matches!(e, VfsError::PathEscapesRoot(_)), "listing failed for the wrong reason: {e:?}"),
        }
        assert_eq!(std::fs::read_to_string(out.path().join(AUTHORITY_FILE)).unwrap(), "planted = true\n");
    }

    /// The names a case-insensitive host folds onto `authority.toml`.
    const VARIANTS: [&str; 3] = ["Authority.toml", "AUTHORITY.TOML", "authority.TOML"];

    #[tokio::test]
    async fn a_case_variant_of_the_authority_file_is_protected_too() {
        let (t, d) = rc().await;
        for v in VARIANTS {
            let f = p(&format!("claude/{v}"));
            assert_refused(t.create(&f, 0o644).await, &format!("create {v}"));
            assert_refused(t.write_all(&f, b"x").await, &format!("write_all {v}"));
            assert_refused(t.rename(&p("claude/rc.toml"), &f).await, &format!("rename onto {v}"));
            assert_refused(t.unlink(&f).await, &format!("unlink {v}"));
            assert!(!d.path().join("claude").join(v).exists(), "{v} was created on the host");
        }
        assert_eq!(std::fs::read_to_string(d.path().join("claude/rc.toml")).unwrap(), "ok\n");
    }

    #[tokio::test]
    async fn listing_hides_case_variants() {
        let (t, d) = rc().await;
        for (i, v) in VARIANTS.iter().enumerate() {
            std::fs::write(d.path().join("kohai").join(v), format!("v{i}\n")).unwrap();
        }
        let names: Vec<_> = t.readdir(&p("kohai")).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["create", "rc.toml"]);
    }

    #[tokio::test]
    async fn a_directory_carrying_a_case_variant_cannot_be_renamed_into_the_rc_tree() {
        let d = host_tree();
        let t = MountTable::new();
        t.mount("/w", AuthorityGuard::new(LocalBackend::new(d.path()).workspace(), rc_of(&d))).await;
        let evil = d.path().join("stash/evil");
        std::fs::create_dir_all(&evil).unwrap();
        std::fs::write(evil.join("Authority.toml"), "planted\n").unwrap();
        assert_denied(t.rename(Path::new("/w/stash/evil"), Path::new("/w/cfg/rc/newchar")).await, "case variant");
        assert!(!rc_of(&d).join("newchar").exists());
    }

    #[tokio::test]
    async fn a_directory_with_an_authority_file_cannot_be_renamed_into_the_rc_tree() {
        let d = host_tree();
        let t = MountTable::new();
        t.mount("/w", AuthorityGuard::new(LocalBackend::new(d.path()).workspace(), rc_of(&d))).await;
        let evil = d.path().join("stash/evil");
        std::fs::create_dir_all(evil.join("deep")).unwrap();
        std::fs::write(evil.join("deep").join(AUTHORITY_FILE), "planted\n").unwrap();
        std::fs::create_dir_all(d.path().join("stash/plain")).unwrap();
        symlink(&evil, d.path().join("stash/lnk")).unwrap();
        let e = Path::new("/w/stash/evil");
        assert_denied(t.rename(e, Path::new("/w/cfg/rc/newchar")).await, "to a character");
        assert_denied(t.rename(e, Path::new("/w/cfg/rc/audio/host")).await, "to a nested character");
        assert_denied(t.rename(Path::new("/w/stash/lnk"), Path::new("/w/cfg/rc/viaLink")).await, "symlinked dir");
        assert!(!rc_of(&d).join("newchar").exists());
        assert!(!rc_of(&d).join("audio").exists());
        assert!(std::fs::symlink_metadata(rc_of(&d).join("viaLink")).is_err());
        // a directory with nothing to carry still moves in
        t.rename(Path::new("/w/stash/plain"), Path::new("/w/cfg/rc/plain2")).await.unwrap();
    }
}
