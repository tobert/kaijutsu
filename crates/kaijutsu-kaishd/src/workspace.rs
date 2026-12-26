//! Linux `openat2(BENEATH | NO_SYMLINKS | NO_XDEV)` workspace confinement.
//!
//! All filesystem reads/stats/listings (and Wave 3 writes) resolve strictly
//! beneath the opened workspace root dirfd so symlink swaps, `..` escapes, and
//! mount crossings fail closed at the OS boundary.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Result, bail, ensure};
use kaish_kernel::vfs::DirEntry;

pub(crate) const MAX_READ_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Workspace {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    root: File,
    path: PathBuf,
    pub(crate) deny_git: bool,
}

impl Workspace {
    pub(crate) fn open(path: &Path, deny_git: bool) -> Result<Self> {
        let path = path.canonicalize()?;
        let root = Self::directory(&path)?;
        Ok(Self {
            root,
            path,
            deny_git,
        })
    }

    pub(crate) fn root_path(&self) -> &Path {
        &self.path
    }

    /// Map a kaish VFS path onto a normalized workspace-relative path (`""` for root).
    /// Returns `Err` if the path escapes the workspace root.
    pub(crate) fn resolve_to_rel(&self, path: &Path) -> Result<String, String> {
        let mut stack: Vec<String> = Vec::new();
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.path.join(path)
        };
        for comp in abs.components() {
            match comp {
                Component::RootDir => stack.clear(),
                Component::CurDir => {}
                Component::ParentDir => {
                    stack.pop();
                }
                Component::Normal(s) => {
                    let text = s
                        .to_str()
                        .ok_or_else(|| "non-UTF-8 path component".to_string())?;
                    if text.contains('\0') {
                        return Err("NUL byte in path".into());
                    }
                    stack.push(text.to_string());
                }
                Component::Prefix(_) => return Err("unsupported path prefix".into()),
            }
        }

        let root_parts: Vec<String> = self
            .path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str().map(|t| t.to_string()),
                _ => None,
            })
            .collect();

        if stack.len() < root_parts.len() || stack[..root_parts.len()] != root_parts[..] {
            return Err(format!(
                "path '{}' is outside workspace root '{}'",
                path.display(),
                self.path.display()
            ));
        }

        Ok(stack[root_parts.len()..].join("/"))
    }

    /// Join a validated workspace-relative path onto `self.path` for display / kaish cwd.
    pub(crate) fn rel_to_abs(&self, rel: &str) -> Result<PathBuf, String> {
        let norm = kaijutsu_types::kaishd::normalize_rel_cwd(rel)?;
        if norm.is_empty() {
            Ok(self.path.clone())
        } else {
            Ok(self.path.join(norm))
        }
    }

    #[cfg(target_os = "linux")]
    fn directory(path: &Path) -> io::Result<File> {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        Ok(File::from(openat2(
            CWD,
            path,
            OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?))
    }

    #[cfg(not(target_os = "linux"))]
    fn directory(_: &Path) -> io::Result<File> {
        Err(io::Error::other(
            "workspace confinement requires Linux openat2",
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn open_file_ro(&self, rel: &str) -> io::Result<File> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
        use std::os::unix::fs::MetadataExt;

        if rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "cannot read workspace root as file",
            ));
        }
        let file = File::from(openat2(
            &self.root,
            rel,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a regular file with one link",
            ));
        }
        Ok(file)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open_file_ro(&self, _: &str) -> io::Result<File> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    pub(crate) fn read_bytes(&self, rel: &str, limit: usize) -> io::Result<Vec<u8>> {
        let cap = limit.min(MAX_READ_BYTES);
        let mut buf = Vec::new();
        self.open_file_ro(rel)?
            .take((cap as u64) + 1)
            .read_to_end(&mut buf)?;
        if buf.len() > cap {
            return Err(io::Error::other(format!(
                "file exceeds read limit ({cap} bytes)"
            )));
        }
        Ok(buf)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn open_dir_ro(&self, rel: &str) -> io::Result<File> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};

        let target = if rel.is_empty() { "." } else { rel };
        Ok(File::from(openat2(
            &self.root,
            target,
            OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open_dir_ro(&self, _: &str) -> io::Result<File> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn stat_rel(&self, rel: &str) -> io::Result<DirEntry> {
        use rustix::fs::{FileType, Mode, OFlags, ResolveFlags, openat2};

        let target = if rel.is_empty() { "." } else { rel };
        let name = if rel.is_empty() {
            self.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("/")
                .to_string()
        } else {
            Path::new(rel)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(rel)
                .to_string()
        };

        // Open with O_PATH | O_NOFOLLOW via openat2(BENEATH | NO_SYMLINKS | NO_XDEV):
        // rejects symlinks anywhere in the path, mount crossings, and root escapes.
        let fd = openat2(
            &self.root,
            target,
            OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        let stat = rustix::fs::fstat(&fd)?;
        let mut entry = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => DirEntry::directory(name),
            FileType::RegularFile => DirEntry::file(name, stat.st_size.max(0) as u64),
            FileType::Symlink => DirEntry::symlink(name, PathBuf::new()),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsupported non-regular filesystem entry",
                ));
            }
        };
        entry.modified = i64::try_from(stat.st_mtime)
            .ok()
            .filter(|&s| s >= 0)
            .map(|s| UNIX_EPOCH + Duration::from_secs(s as u64));
        entry.permissions = Some(stat.st_mode & 0o7777);
        entry.links = Some(stat.st_nlink as u64);
        Ok(entry)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn stat_rel(&self, _: &str) -> io::Result<DirEntry> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn list_rel(&self, rel: &str) -> io::Result<Vec<DirEntry>> {
        let dir_file = self.open_dir_ro(rel)?;
        let mut dir = rustix::fs::Dir::read_from(&dir_file)?;
        let mut entries = Vec::new();
        while let Some(next) = dir.next() {
            let item = next?;
            let Ok(name) = item.file_name().to_str() else {
                continue;
            };
            if name == "." || name == ".." {
                continue;
            }
            let child_rel = if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            };
            // Stat each child via confined openat2; skip symlinks/special files rather than
            // letting a symlink inside a directory break `find` or `ls`.
            if let Ok(entry) = self.stat_rel(&child_rel) {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn list_rel(&self, _: &str) -> io::Result<Vec<DirEntry>> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    /// Best-effort confined `.git/HEAD` reader for `RunOutcome.source_head`.
    pub(crate) fn head_oid(&self) -> Option<String> {
        if self.deny_git {
            return None;
        }
        self.read_head_inner().ok()
    }

    fn read_utf8(&self, rel: &str, limit: usize) -> Result<String> {
        let bytes = self.read_bytes(rel, limit)?;
        Ok(String::from_utf8(bytes)?)
    }

    fn read_head_inner(&self) -> Result<String> {
        let head = self.read_utf8(".git/HEAD", 4096)?;
        let Some(name) = head.trim_end().strip_prefix("ref: ") else {
            return oid(head.trim_end());
        };
        ensure!(
            name.starts_with("refs/heads/")
                && !name.contains("..")
                && name.split('/').all(|s| {
                    !s.is_empty()
                        && !s.starts_with('.')
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                }),
            "unsupported HEAD reference"
        );
        match self.read_utf8(&format!(".git/{name}"), 128) {
            Ok(value) => return oid(value.trim_end()),
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|ioe| ioe.kind() == io::ErrorKind::NotFound) => {}
            Err(e) => return Err(e),
        }
        let packed = self.read_utf8(".git/packed-refs", 1024 * 1024)?;
        for line in packed.lines() {
            if let Some((value, reference)) = line.split_once(' ')
                && reference == name
            {
                return oid(value);
            }
        }
        bail!("HEAD reference not found")
    }
}

fn oid(value: &str) -> Result<String> {
    ensure!(
        matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid HEAD object ID"
    );
    Ok(value.to_ascii_lowercase())
}
