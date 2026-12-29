//! `Tree`: one directory confined with Linux `openat2(BENEATH | NO_SYMLINKS |
//! NO_XDEV)`, so symlink swaps, `..` escapes and mount crossings fail closed at
//! the OS boundary. Also the kernel's typed file calls, which reach the trees
//! through the mount table (`mounts.rs`).

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Result, bail, ensure};
use kaish_kernel::vfs::DirEntry;
use kaish_kernel::{BackendError, KernelBackend, WriteMode};
use kaijutsu_types::kaishd::{
    FileEditMode, FileEditOutcome, FileEditReply, FileEditRequest, FileReadOutcome, FileReadReply,
    FileReadRequest, FileWriteOutcome, FileWriteReply, FileWriteRequest, MAX_ARTIFACT_CHUNK_BYTES,
    ReadArtifactOutcome, ReadArtifactReply, ReadArtifactRequest, Reject, RejectReason,
    fnv1a_line_hash,
};

use crate::mounts::Workspace;

pub(crate) const MAX_READ_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 2000;

/// One directory opened as a dirfd. Every operation resolves strictly beneath
/// it, on its own filesystem, without following a symlink.
pub(crate) struct Tree {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    root: File,
    path: PathBuf,
    /// A file with a second link is refused where writes are allowed: the
    /// other name may lie outside the tree.
    single_link: bool,
}

impl Tree {
    /// `path` must be canonical.
    pub(crate) fn open(path: &Path, single_link: bool) -> io::Result<Self> {
        Ok(Self { root: Self::directory(path)?, path: path.to_path_buf(), single_link })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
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
        if !meta.is_file() || (self.single_link && meta.nlink() != 1) {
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

    /// Read `len` bytes from `offset`, or to the end. At most `MAX_READ_BYTES`.
    pub(crate) fn read_span(&self, rel: &str, offset: u64, len: Option<u64>) -> io::Result<Vec<u8>> {
        use std::io::{Seek, SeekFrom};
        let mut file = self.open_file_ro(rel)?;
        file.seek(SeekFrom::Start(offset))?;
        let cap = MAX_READ_BYTES as u64;
        let mut buf = Vec::new();
        file.take(len.unwrap_or(cap + 1).min(cap + 1)).read_to_end(&mut buf)?;
        if buf.len() > MAX_READ_BYTES {
            return Err(io::Error::other(format!("read exceeds the limit of {MAX_READ_BYTES} bytes")));
        }
        Ok(buf)
    }

    pub(crate) fn set_modified(&self, rel: &str, mtime: std::time::SystemTime) -> io::Result<()> {
        let file = match self.stat_rel(rel)? {
            entry if entry.is_dir() => self.open_dir_ro(rel)?,
            _ => self.open_file_ro(rel)?,
        };
        file.set_modified(mtime)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn read_link_rel(&self, rel: &str) -> io::Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        let (parent, name) = split_parent(rel)?;
        let dir = self.open_dir_ro(&parent)?;
        let target = rustix::fs::readlinkat(&dir, name, Vec::new())?;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(target.into_bytes())))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn read_link_rel(&self, _: &str) -> io::Result<PathBuf> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    /// Confined write strictly beneath `self.root` via `openat2(BENEATH | NO_SYMLINKS | NO_XDEV)`.
    /// Refuses regular files with `nlink != 1` before truncating so hardlinks
    /// cannot be clobbered across paths.
    #[cfg(target_os = "linux")]
    pub(crate) fn write_bytes_confined(
        &self,
        rel: &str,
        data: &[u8],
        create_new: bool,
        append: bool,
    ) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
        use std::os::unix::fs::MetadataExt;

        if rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "cannot write workspace root as file",
            ));
        }
        if let Some(parent) = Path::new(rel).parent()
            && !parent.as_os_str().is_empty()
        {
            self.mkdir_all_confined(&parent.to_string_lossy())?;
        }
        // `NONBLOCK`, or opening a FIFO waits for a reader.
        // Omit `OFlags::TRUNC` at open time so we can verify `is_file() && nlink() == 1`
        // on the opened descriptor before destroying existing bytes.
        let mut flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::CREATE | OFlags::NONBLOCK;
        if create_new {
            flags |= OFlags::EXCL;
        } else if append {
            flags |= OFlags::APPEND;
        }
        let mut file = File::from(openat2(
            &self.root,
            rel,
            flags,
            Mode::from_raw_mode(0o644),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a regular file with one link",
            ));
        }
        if !create_new && !append {
            file.set_len(0)?;
        }
        file.write_all(data)?;
        file.flush()?;
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn write_bytes_confined(
        &self,
        _: &str,
        _: &[u8],
        _: bool,
        _: bool,
    ) -> io::Result<()> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mkdir_all_confined(&self, rel: &str) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, mkdirat, openat2};

        if rel.is_empty() {
            return Ok(());
        }
        let mut cur_dir = self.open_dir_ro("")?;
        for seg in rel.split('/').filter(|s| !s.is_empty()) {
            match mkdirat(&cur_dir, seg, Mode::from_raw_mode(0o755)) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
            cur_dir = File::from(openat2(
                &cur_dir,
                seg,
                OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )?);
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn mkdir_all_confined(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn remove_confined(&self, rel: &str) -> io::Result<()> {
        use rustix::fs::{AtFlags, unlinkat};

        if rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot remove workspace root",
            ));
        }
        let entry = self.stat_rel(rel)?;
        let (parent_rel, name) = split_parent(rel)?;
        let parent_dir = self.open_dir_ro(&parent_rel)?;
        if entry.is_dir() {
            unlinkat(&parent_dir, name, AtFlags::REMOVEDIR)?;
        } else {
            unlinkat(&parent_dir, name, AtFlags::empty())?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn remove_confined(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn rename_confined(&self, from_rel: &str, to_rel: &str) -> io::Result<()> {
        use rustix::fs::renameat;

        if from_rel.is_empty() || to_rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot rename workspace root",
            ));
        }
        let (from_parent, from_name) = split_parent(from_rel)?;
        let (to_parent, to_name) = split_parent(to_rel)?;
        if !to_parent.is_empty() {
            self.mkdir_all_confined(&to_parent)?;
        }
        let from_dir = self.open_dir_ro(&from_parent)?;
        let to_dir = self.open_dir_ro(&to_parent)?;
        renameat(&from_dir, from_name, &to_dir, to_name)?;
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn rename_confined(&self, _: &str, _: &str) -> io::Result<()> {
        Err(io::Error::other("workspace confinement unavailable"))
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
}

impl Workspace {
    async fn read_text(&self, abs: &Path) -> Result<String, BackendError> {
        let bytes = self.backend(false).read(abs, None).await?;
        String::from_utf8(bytes).map_err(|_| BackendError::InvalidOperation("non-UTF-8".into()))
    }

    async fn write_file(&self, abs: &Path, content: &[u8]) -> Result<(), BackendError> {
        self.backend(false).write(abs, content, WriteMode::Overwrite).await
    }

    // ── Typed host-local file operations ────────────────────────────

    /// Read a confined UTF-8 file with `N:hash→ line` anchors matching `FileToolsServer::read`.
    pub(crate) async fn file_read_hashline(&self, req: &FileReadRequest) -> FileReadReply {
        let abs = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(p) if p != self.root_path() => p,
            Ok(_) => {
                return FileReadReply::Rejected(Reject {
                    reason: RejectReason::InvalidCwd,
                    message: "cannot read workspace root directory as file".into(),
                });
            }
            Err(msg) => {
                return FileReadReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: msg,
                });
            }
        };
        let rel = self.shown(&abs);
        let bytes = match self.backend(false).read(&abs, None).await {
            Ok(b) => b,
            Err(e) => {
                return FileReadReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: format!("read '{rel}': {e}"),
                });
            }
        };
        let text = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(_) => {
                return FileReadReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: format!("read '{rel}': file is not valid UTF-8"),
                });
            }
        };
        let all_lines: Vec<&str> = text.lines().collect();
        let total_lines = all_lines.len() as u32;
        let start_1 = req.offset.max(1) as usize;
        let limit = if req.limit == 0 {
            DEFAULT_READ_LINES
        } else {
            (req.limit as usize).min(DEFAULT_READ_LINES)
        };
        if start_1 > all_lines.len() && !all_lines.is_empty() {
            return FileReadReply::Rejected(Reject {
                reason: RejectReason::InvalidProgram,
                message: format!(
                    "offset {start_1} out of range 1..={} for '{rel}'",
                    all_lines.len()
                ),
            });
        }
        let start_idx = start_1.saturating_sub(1).min(all_lines.len());
        let end_idx = start_idx.saturating_add(limit).min(all_lines.len());
        let truncated = end_idx < all_lines.len();
        let mut out = String::new();
        for (i, line) in all_lines[start_idx..end_idx].iter().enumerate() {
            let line_no = start_idx + i + 1;
            let hash = fnv1a_line_hash(line);
            out.push_str(&format!("{line_no}:{hash}→ {line}\n"));
        }
        FileReadReply::Ok(FileReadOutcome {
            content: out,
            total_lines,
            shown_from: if all_lines.is_empty() {
                0
            } else {
                (start_idx + 1) as u32
            },
            shown_to: end_idx as u32,
            truncated,
            path: rel,
        })
    }

    /// Anchored or substring edit of a file in a writable mount.
    /// Rejects stale hashline anchors with `RejectReason::StaleAnchor`.
    pub(crate) async fn file_edit_confined(&self, req: &FileEditRequest) -> FileEditReply {
        let abs = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(p) if p != self.root_path() => p,
            Ok(_) => {
                return FileEditReply::Rejected(Reject {
                    reason: RejectReason::InvalidCwd,
                    message: "cannot edit workspace root directory".into(),
                });
            }
            Err(msg) => {
                return FileEditReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: msg,
                });
            }
        };
        let rel = self.shown(&abs);

        match &req.mode {
            FileEditMode::OldString {
                old_string,
                replace_all,
            } => {
                if old_string.is_empty() {
                    // Create new or populate empty file.
                    if let Ok(existing) = self.backend(false).read(&abs, None).await
                        && !existing.is_empty()
                    {
                        return FileEditReply::Rejected(Reject {
                            reason: RejectReason::InvalidProgram,
                            message: format!("old_string is empty on non-empty file '{rel}'"),
                        });
                    }
                    if let Err(e) =
                        self.write_file(&abs, req.new_string.as_bytes()).await
                    {
                        return FileEditReply::Rejected(Reject {
                            reason: RejectReason::PolicyDenied,
                            message: format!("write '{rel}': {e}"),
                        });
                    }
                    return FileEditReply::Ok(FileEditOutcome {
                        message: format!("created '{rel}'"),
                        path: rel,
                        lines_changed: req.new_string.lines().count() as u32,
                    });
                }
                let text = match self.read_text(&abs).await
                {
                    Ok(s) => s,
                    Err(e) => {
                        return FileEditReply::Rejected(Reject {
                            reason: RejectReason::PolicyDenied,
                            message: format!("read '{rel}': {e}"),
                        });
                    }
                };
                let count = text.matches(old_string.as_str()).count();
                if count == 0 {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::StaleAnchor,
                        message: format!("old_string not found in '{rel}'"),
                    });
                }
                if count > 1 && !replace_all {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::StaleAnchor,
                        message: format!(
                            "old_string matched {count} times in '{rel}'; pass replace_all or more context"
                        ),
                    });
                }
                let updated = if *replace_all {
                    text.replace(old_string.as_str(), &req.new_string)
                } else {
                    text.replacen(old_string.as_str(), &req.new_string, 1)
                };
                if let Err(e) = self.write_file(&abs, updated.as_bytes()).await {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::PolicyDenied,
                        message: format!("write '{rel}': {e}"),
                    });
                }
                FileEditReply::Ok(FileEditOutcome {
                    message: format!("replaced {count} occurrence(s) in '{rel}'"),
                    path: rel,
                    lines_changed: req.new_string.lines().count().max(1) as u32,
                })
            }
            FileEditMode::Anchor { anchor } => {
                let text = match self.read_text(&abs).await
                {
                    Ok(s) => s,
                    Err(e) => {
                        return FileEditReply::Rejected(Reject {
                            reason: RejectReason::PolicyDenied,
                            message: format!("read '{rel}': {e}"),
                        });
                    }
                };
                let trailing_newline = text.ends_with('\n');
                let lines: Vec<&str> = text.lines().collect();
                let (start_no, start_hash, end_no, end_hash) = match parse_anchor_range(anchor) {
                    Ok(r) => r,
                    Err(msg) => {
                        return FileEditReply::Rejected(Reject {
                            reason: RejectReason::InvalidProgram,
                            message: msg,
                        });
                    }
                };
                if start_no == 0 || end_no < start_no || end_no > lines.len() {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::StaleAnchor,
                        message: format!(
                            "anchor '{anchor}' out of range 1..={} for '{rel}'",
                            lines.len()
                        ),
                    });
                }
                let actual_start = fnv1a_line_hash(lines[start_no - 1]);
                if actual_start != start_hash {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::StaleAnchor,
                        message: format!(
                            "stale anchor on '{rel}' line {start_no}: expected {start_hash}, found {actual_start}; re-read the file before editing"
                        ),
                    });
                }
                let actual_end = fnv1a_line_hash(lines[end_no - 1]);
                if actual_end != end_hash {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::StaleAnchor,
                        message: format!(
                            "stale anchor on '{rel}' line {end_no}: expected {end_hash}, found {actual_end}; re-read the file before editing"
                        ),
                    });
                }

                let mut new_lines: Vec<&str> = Vec::new();
                new_lines.extend_from_slice(&lines[..start_no - 1]);
                if !req.new_string.is_empty() {
                    new_lines.extend(req.new_string.lines());
                }
                new_lines.extend_from_slice(&lines[end_no..]);
                let mut updated = new_lines.join("\n");
                if trailing_newline && !updated.is_empty() {
                    updated.push('\n');
                }
                if let Err(e) = self.write_file(&abs, updated.as_bytes()).await {
                    return FileEditReply::Rejected(Reject {
                        reason: RejectReason::PolicyDenied,
                        message: format!("write '{rel}': {e}"),
                    });
                }
                let changed = (end_no - start_no + 1) as u32;
                FileEditReply::Ok(FileEditOutcome {
                    message: format!("updated lines {start_no}..={end_no} in '{rel}'"),
                    path: rel,
                    lines_changed: changed,
                })
            }
        }
    }

    pub(crate) async fn file_write_confined(&self, req: &FileWriteRequest) -> FileWriteReply {
        let abs = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(p) if p != self.root_path() => p,
            Ok(_) => {
                return FileWriteReply::Rejected(Reject {
                    reason: RejectReason::InvalidCwd,
                    message: "cannot write workspace root directory".into(),
                });
            }
            Err(msg) => {
                return FileWriteReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: msg,
                });
            }
        };
        let rel = self.shown(&abs);
        if let Err(e) = self.write_file(&abs, &req.content).await {
            return FileWriteReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: format!("write '{rel}': {e}"),
            });
        }
        FileWriteReply::Ok(FileWriteOutcome {
            bytes_written: req.content.len() as u64,
            path: rel,
        })
    }

    /// Bounded chunked read of a regular file, for CAS artifact staging.
    pub(crate) async fn read_artifact_chunk(&self, req: &ReadArtifactRequest) -> ReadArtifactReply {
        let abs = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(p) if p != self.root_path() => p,
            Ok(_) => {
                return ReadArtifactReply::Rejected(Reject {
                    reason: RejectReason::InvalidCwd,
                    message: "cannot stage workspace root directory as an artifact".into(),
                });
            }
            Err(msg) => {
                return ReadArtifactReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: msg,
                });
            }
        };
        let rel = self.shown(&abs);
        let backend = self.backend(false);
        let total_bytes = match backend.stat(&abs).await {
            Ok(entry) => entry.size,
            Err(e) => {
                return ReadArtifactReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: format!("stat artifact '{rel}': {e}"),
                });
            }
        };
        if req.offset > total_bytes {
            return ReadArtifactReply::Rejected(Reject {
                reason: RejectReason::InvalidProgram,
                message: format!(
                    "artifact offset {} exceeds total size {} for '{rel}'",
                    req.offset, total_bytes
                ),
            });
        }
        let max_bytes = if req.max_bytes == 0 {
            MAX_ARTIFACT_CHUNK_BYTES
        } else {
            req.max_bytes.min(MAX_ARTIFACT_CHUNK_BYTES)
        };
        let range = kaish_kernel::ReadRange::bytes(req.offset, max_bytes as u64);
        let data = match backend.read(&abs, Some(range)).await {
            Ok(data) => data,
            Err(e) => {
                return ReadArtifactReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: format!("read artifact '{rel}': {e}"),
                });
            }
        };
        let eof = req.offset.saturating_add(data.len() as u64) >= total_bytes;
        ReadArtifactReply::Ok(ReadArtifactOutcome {
            data,
            total_bytes,
            eof,
            path: rel,
        })
    }

    /// Best-effort confined `.git/HEAD` reader for `RunOutcome.source_head`.
    pub(crate) async fn head_oid(&self) -> Option<String> {
        if self.deny_git {
            return None;
        }
        self.read_head_inner().await.ok()
    }

    async fn read_head_inner(&self) -> Result<String> {
        let head = self.read_text(&self.absolute(".git/HEAD".as_ref())).await?;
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
        match self.read_text(&self.absolute(format!(".git/{name}").as_ref())).await {
            Ok(value) => return oid(value.trim_end()),
            Err(BackendError::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        let packed = self.read_text(&self.absolute(".git/packed-refs".as_ref())).await?;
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

fn split_parent(rel: &str) -> io::Result<(String, &str)> {
    match rel.rsplit_once('/') {
        Some((p, n)) => Ok((p.to_string(), n)),
        None => Ok((String::new(), rel)),
    }
}

fn parse_one_anchor(s: &str) -> Result<(usize, String), String> {
    let (num, hash) = s
        .split_once(':')
        .ok_or_else(|| format!("invalid anchor '{s}': expected N:hash"))?;
    let line_no: usize = num
        .parse()
        .map_err(|_| format!("invalid line number in anchor '{s}'"))?;
    if hash.len() != 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid 4-hex hash in anchor '{s}'"));
    }
    Ok((line_no, hash.to_ascii_lowercase()))
}

fn parse_anchor_range(anchor: &str) -> Result<(usize, String, usize, String), String> {
    if let Some((a, b)) = anchor.split_once("..") {
        let (sn, sh) = parse_one_anchor(a)?;
        let (en, eh) = parse_one_anchor(b)?;
        Ok((sn, sh, en, eh))
    } else {
        let (n, h) = parse_one_anchor(anchor)?;
        Ok((n, h.clone(), n, h))
    }
}

fn oid(value: &str) -> Result<String> {
    ensure!(
        matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid HEAD object ID"
    );
    Ok(value.to_ascii_lowercase())
}

#[cfg(all(test, target_os = "linux"))]
mod write_tests {
    use super::*;

    #[test]
    fn write_bytes_confined_refuses_hardlink_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, b"keep-me").unwrap();
        std::fs::hard_link(&target, &link).unwrap();

        let tree = Tree::open(&dir.path().canonicalize().unwrap(), true).unwrap();
        let err = tree.write_bytes_confined("link.txt", b"clobbered", false, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
    }
}
