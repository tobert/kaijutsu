//! Linux `openat2(BENEATH | NO_SYMLINKS | NO_XDEV)` workspace confinement.
//!
//! All filesystem reads, stats, listings, writes, and typed anchored file edits
//! resolve strictly beneath the opened workspace root dirfd so symlink swaps,
//! `..` escapes, and mount crossings fail closed at the OS boundary.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Result, bail, ensure};
use kaish_kernel::vfs::DirEntry;
use kaijutsu_types::kaishd::{
    FileEditMode, FileEditOutcome, FileEditReply, FileEditRequest, FileReadOutcome, FileReadReply,
    FileReadRequest, FileWriteOutcome, FileWriteReply, FileWriteRequest, MAX_ARTIFACT_CHUNK_BYTES,
    ReadArtifactOutcome, ReadArtifactReply, ReadArtifactRequest, Reject, RejectReason,
    fnv1a_line_hash, normalize_rel_cwd,
};

pub(crate) const MAX_READ_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 2000;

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

    /// Resolve a user-supplied path (relative to workspace-relative `cwd`, or
    /// workspace-absolute) to a normalized workspace-relative path.
    pub(crate) fn resolve_user_path(&self, rel_cwd: &str, raw_path: &str) -> Result<String, String> {
        let base_rel = normalize_rel_cwd(rel_cwd)?;
        let candidate = Path::new(raw_path);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else if base_rel.is_empty() {
            self.path.join(candidate)
        } else {
            self.path.join(&base_rel).join(candidate)
        };
        self.resolve_to_rel(&joined)
    }

    /// Join a validated workspace-relative path onto `self.path` for display / kaish cwd.
    pub(crate) fn rel_to_abs(&self, rel: &str) -> Result<PathBuf, String> {
        let norm = normalize_rel_cwd(rel)?;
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
        // Omit `OFlags::TRUNC` at open time so we can verify `is_file() && nlink() == 1`
        // on the opened descriptor before destroying existing bytes.
        let mut flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::CREATE;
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
    pub(crate) fn remove_confined(&self, rel: &str, recursive: bool) -> io::Result<()> {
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
            if recursive {
                for child in self.list_rel(rel)? {
                    let child_rel = format!("{rel}/{}", child.name);
                    self.remove_confined(&child_rel, true)?;
                }
            }
            unlinkat(&parent_dir, name, AtFlags::REMOVEDIR)?;
        } else {
            unlinkat(&parent_dir, name, AtFlags::empty())?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn remove_confined(&self, _: &str, _: bool) -> io::Result<()> {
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

    // ── Typed host-local file operations (Wave 3) ────────────────────────────

    /// Read a confined UTF-8 file with `N:hash→ line` anchors matching `FileToolsServer::read`.
    pub(crate) fn file_read_hashline(&self, req: &FileReadRequest) -> FileReadReply {
        let rel = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(r) if !r.is_empty() => r,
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
        let bytes = match self.read_bytes(&rel, MAX_READ_BYTES) {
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

    /// Anchored or substring edit strictly confined beneath `self.root`.
    /// Rejects stale hashline anchors with `RejectReason::StaleAnchor`.
    pub(crate) fn file_edit_confined(&self, req: &FileEditRequest) -> FileEditReply {
        let rel = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(r) if !r.is_empty() => r,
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

        match &req.mode {
            FileEditMode::OldString {
                old_string,
                replace_all,
            } => {
                if old_string.is_empty() {
                    // Create new or populate empty file.
                    if let Ok(existing) = self.read_bytes(&rel, MAX_READ_BYTES)
                        && !existing.is_empty()
                    {
                        return FileEditReply::Rejected(Reject {
                            reason: RejectReason::InvalidProgram,
                            message: format!("old_string is empty on non-empty file '{rel}'"),
                        });
                    }
                    if let Err(e) =
                        self.write_bytes_confined(&rel, req.new_string.as_bytes(), false, false)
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
                let text = match self
                    .read_bytes(&rel, MAX_READ_BYTES)
                    .and_then(|b| String::from_utf8(b).map_err(|_| io::Error::other("non-UTF-8")))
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
                if let Err(e) = self.write_bytes_confined(&rel, updated.as_bytes(), false, false) {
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
                let text = match self
                    .read_bytes(&rel, MAX_READ_BYTES)
                    .and_then(|b| String::from_utf8(b).map_err(|_| io::Error::other("non-UTF-8")))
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
                if let Err(e) = self.write_bytes_confined(&rel, updated.as_bytes(), false, false) {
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

    pub(crate) fn file_write_confined(&self, req: &FileWriteRequest) -> FileWriteReply {
        let rel = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(r) if !r.is_empty() => r,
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
        if let Err(e) = self.write_bytes_confined(&rel, &req.content, false, false) {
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

    /// Bounded chunked read of a regular single-link workspace file for CAS
    /// artifact staging (strictly confined via `openat2`).
    pub(crate) fn read_artifact_chunk(&self, req: &ReadArtifactRequest) -> ReadArtifactReply {
        use std::io::{Seek, SeekFrom};

        let rel = match self.resolve_user_path(&req.cwd, &req.path) {
            Ok(r) if !r.is_empty() => r,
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
        let mut file = match self.open_file_ro(&rel) {
            Ok(f) => f,
            Err(e) => {
                return ReadArtifactReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: format!("open artifact '{rel}': {e}"),
                });
            }
        };
        let total_bytes = match file.metadata() {
            Ok(m) => m.len(),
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
        if let Err(e) = file.seek(SeekFrom::Start(req.offset)) {
            return ReadArtifactReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: format!("seek artifact '{rel}': {e}"),
            });
        }
        let max_bytes = if req.max_bytes == 0 {
            MAX_ARTIFACT_CHUNK_BYTES
        } else {
            req.max_bytes.min(MAX_ARTIFACT_CHUNK_BYTES)
        };
        let mut data = Vec::new();
        if let Err(e) = file.take(max_bytes as u64).read_to_end(&mut data) {
            return ReadArtifactReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: format!("read artifact '{rel}': {e}"),
            });
        }
        let eof = req.offset.saturating_add(data.len() as u64) >= total_bytes;
        ReadArtifactReply::Ok(ReadArtifactOutcome {
            data,
            total_bytes,
            eof,
            path: rel,
        })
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

        let ws = Workspace::open(dir.path(), false).unwrap();
        let err = ws.write_bytes_confined("link.txt", b"clobbered", false, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
    }
}
