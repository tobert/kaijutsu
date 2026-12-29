//! MountBackend: Routes file ops through kaijutsu's MountTable.
//!
//! Delegates filesystem operations to the kaijutsu kernel's `MountTable`
//! (which routes to `LocalBackend` for real files) and tool dispatch to
//! the context's MCP broker binding.
//!
//! # Architecture
//!
//! ```text
//! MountBackend (implements kaish KernelBackend)
//! ├── File ops → MountTable → LocalBackend → real filesystem
//! └── Tool discovery/calls → KaijutsuBackend → MCP broker
//! ```

use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use kaish_opentelemetry::baggage::BaggageExt;

use kaish_kernel::backend::ConflictError;
use kaish_kernel::tools::{ToolArgs, ToolCtx};
use kaish_kernel::vfs::{AccountId, DirEntry, DirEntryKind};
use kaish_kernel::{
    BackendError, BackendResult, KernelBackend, PatchOp, ReadRange, ToolInfo, ToolResult, WriteMode,
};
use kaijutsu_types::PrincipalId;

use crate::file_tools::path::resolve_str;
use crate::file_tools::cache::BufferMark;
use crate::file_tools::{CacheReadError, FileDocumentCache};
use crate::vfs::{ConfigWrites, FilePreimage, FileType, MountTable, Reach, SetAttr, VfsError, VfsOps};

use super::kaish_backend::KaijutsuBackend;
use super::workbench::{MAX_TEXT_BYTES, WriteRecorder};

pub(crate) const WORKBENCH_BAGGAGE: &str = "kaijutsu-workbench-call";

// A shell backend outlives individual executions and is shared by kaish forks.
// Kaish carries the call's baggage across pipeline and background tasks.
pub(crate) type WorkbenchCalls = dashmap::DashMap<String, WriteRecorder>;

// Keep a shell append or patch's read, flush, and observation in order across
// callers sharing a workspace. LocalBackend separately sequences disk writes.
static WORKSPACE_MUTATIONS: [tokio::sync::Mutex<()>; 64] =
    [const { tokio::sync::Mutex::const_new(()) }; 64];
static WORKSPACE_INODE_MUTATIONS: [tokio::sync::Mutex<()>; 64] =
    [const { tokio::sync::Mutex::const_new(()) }; 64];

struct WorkspaceMutation {
    _name: tokio::sync::MutexGuard<'static, ()>,
    _inode: Option<tokio::sync::MutexGuard<'static, ()>>,
}

/// Routes file *content* operations through the shared
/// `FileDocumentCache` and directory/metadata/tool operations through
/// kaijutsu's `MountTable`.
///
/// This is what makes kaish "shell scripting on the same documents":
/// a `cat`/`read`/`write`/`edit` from the shell hits the same kernel document
/// the MCP `builtin.file` tools use, keyed by the canonical absolute path.
/// Binary files (not representable as document text) fall through to the raw
/// `MountTable`; that fallthrough is a deliberate type distinction, not a
/// silent error-swallow.
pub struct MountBackend {
    /// Kaijutsu kernel's VFS mount table — directory/metadata ops and the
    /// binary-file fallback path.
    mount_table: Arc<MountTable>,
    /// Shared file-document cache — one cached view of text file content
    /// across both the kaish and MCP surfaces. Disk is the source of truth;
    /// the cache reconciles against it. See `docs/storage.md`.
    file_cache: Arc<FileDocumentCache>,
    /// Adapter for context-visible broker tools.
    docs_tools: Arc<KaijutsuBackend>,
    /// Performer whose contextual shell invoked this backend. File-cache
    /// mutations retain that input actor rather than the cache hydrator.
    actor: PrincipalId,
    pub(crate) workbench_calls: WorkbenchCalls,
    /// The scripts this run may read, by path and bytes; `None` reads any.
    scripts: parking_lot::RwLock<Option<Vec<crate::council::programs::JudgedFile>>>,
    /// When true, every mutating op is refused structurally with
    /// `PermissionDenied` *before* it can reach the shared mount table or the
    /// document cache — the invariant for `ShellPolicy::ReadOnly`.
    /// Reads (real files and kernel documents) still pass through. This gates the
    /// real-FS + `FileDocumentCache` surface; the kaish-VFS `/v/docs` mount
    /// is gated separately by wrapping it in
    /// [`super::read_only_fs::ReadOnlyFs`] (it doesn't route through here).
    read_only: bool,
    /// What this shell may change under `/config`: the performer's reach, or
    /// every tree for a person and the rc lifecycle (`vfs::config_writes`).
    /// Consulted by the same gate as `read_only`, before the file cache or
    /// the mount table sees the change.
    config_writes: ConfigWrites,
}

impl MountBackend {
    /// Hold script reads to `scripts`, or with `None` to nothing.
    pub(crate) fn hold_scripts(&self, scripts: Option<Vec<crate::council::programs::JudgedFile>>) {
        *self.scripts.write() = scripts;
    }

    /// Create a new writable MountBackend whose `/config` reach is
    /// `config_writes`.
    pub fn new(
        mount_table: Arc<MountTable>,
        docs_tools: Arc<KaijutsuBackend>,
        file_cache: Arc<FileDocumentCache>,
        actor: PrincipalId,
        config_writes: ConfigWrites,
    ) -> Self {
        Self {
            mount_table,
            file_cache,
            docs_tools,
            actor,
            workbench_calls: WorkbenchCalls::new(),
            scripts: Default::default(),
            read_only: false,
            config_writes,
        }
    }

    /// Create a read-only MountBackend: reads pass through, every mutation is
    /// refused at this boundary regardless of whether the underlying mount is
    /// writable. Used to materialize a read-only shell over the
    /// *shared* mount table without exposing a write path.
    pub fn new_read_only(
        mount_table: Arc<MountTable>,
        docs_tools: Arc<KaijutsuBackend>,
        file_cache: Arc<FileDocumentCache>,
        actor: PrincipalId,
    ) -> Self {
        Self {
            mount_table,
            file_cache,
            docs_tools,
            actor,
            workbench_calls: WorkbenchCalls::new(),
            scripts: Default::default(),
            read_only: true,
            // Every write is refused before this is consulted.
            config_writes: ConfigWrites::Open,
        }
    }

    /// The entry `lstat(2)` would report for `path`, named `name`: a final
    /// symlink stays a link and carries its own target, unresolved.
    async fn lstat_entry(&self, path: &Path, name: &str) -> crate::vfs::VfsResult<DirEntry> {
        let attr = self.mount_table.getattr(path).await?;
        let mut entry = file_attr_to_dir_entry(name, &attr);
        if attr.kind == FileType::Symlink {
            entry.symlink_target = Some(self.mount_table.readlink(path).await?);
        }
        Ok(entry)
    }

    /// Take a write whose flush failed back out of the file cache
    /// (`FileDocumentCache::roll_back_failed_write`) and return the error to
    /// report. A rollback that cannot happen leaves the text in the buffer as
    /// unsaved work, and the error says so.
    fn roll_back_failed_flush(
        &self,
        key: &str,
        before: Option<BufferMark>,
        written: &str,
        flush_err: crate::file_tools::cache::FlushError,
    ) -> BackendError {
        match self.file_cache.roll_back_failed_write(key, before, written, self.actor) {
            Ok(()) => BackendError::Io(flush_err.to_string()),
            Err(e) => {
                tracing::warn!("{key}: rollback after a failed flush: {e}");
                BackendError::Io(format!("{flush_err}. The rollback did not happen: {e}"))
            }
        }
    }

    /// The single write gate every mutating op consults. Returns
    /// `Err(PermissionDenied)` when this backend is read-only, the `/config`
    /// refusal when `path` reaches a tree outside this shell's
    /// [`ConfigWrites`], `Ok(())` otherwise — so the op refuses by
    /// construction rather than relying on the underlying mount's own
    /// (possibly writable) policy.
    async fn deny_if_read_only(&self, op: &str, path: &Path, reach: Reach) -> BackendResult<()> {
        if self.read_only {
            return Err(BackendError::PermissionDenied(format!(
                "{op} {}: read-only shell (no writes)",
                path.display()
            )));
        }
        self.config_writes.check(&self.mount_table, path, reach).await.map_err(vfs_to_backend)
    }

    /// Canonicalize an (already absolute) backend path into the cache key form,
    /// so the kaish surface and the MCP surface address one kernel document per
    /// real file. Rejects `..`-escapes above root (untrusted input → refuse,
    /// never silently clamp).
    fn cache_key(&self, path: &Path) -> BackendResult<String> {
        resolve_str(Path::new("/"), &path.to_string_lossy())
            .map_err(|e| BackendError::PermissionDenied(e.to_string()))
    }

    fn workbench_recorder(&self) -> Option<WriteRecorder> {
        let context = kaish_opentelemetry::Context::current();
        let call = context.baggage().get(WORKBENCH_BAGGAGE)?.as_str();
        self.workbench_calls.get(call).map(|entry| entry.value().clone())
    }

    async fn workspace_path(&self, key: &str) -> Option<PathBuf> {
        let path = Path::new(key);
        let (mount, fs) = self.mount_table.owner_of(path).await?;
        if !fs.is_workspace() {
            return None;
        }
        Some(fs.real_root()?.join(path.strip_prefix(mount).ok()?))
    }

    async fn lock_workspace_path(&self, key: &str) -> Option<WorkspaceMutation> {
        let path = self.workspace_path(key).await?;
        let mut hash = DefaultHasher::new();
        path.hash(&mut hash);
        let slot = hash.finish() as usize % WORKSPACE_MUTATIONS.len();
        // Lock the name first. A writer creating a missing file takes the
        // same lock as a writer that reaches that name after creation.
        let name = WORKSPACE_MUTATIONS[slot].lock().await;
        let inode = if let Ok(metadata) = tokio::fs::metadata(&path).await && metadata.is_file() {
            let mut hash = DefaultHasher::new();
            (metadata.dev(), metadata.ino()).hash(&mut hash);
            let slot = hash.finish() as usize % WORKSPACE_INODE_MUTATIONS.len();
            Some(WORKSPACE_INODE_MUTATIONS[slot].lock().await)
        } else {
            None
        };
        Some(WorkspaceMutation { _name: name, _inode: inode })
    }

    async fn write_text(&self, key: &str, text: &str, workspace: bool) -> BackendResult<()> {
        let recording = workspace && self.workbench_recorder().is_some();
        let before = self.file_cache.mark_buffer(key).map_err(BackendError::Io)?;
        self.file_cache.create_or_replace(key, text, self.actor).await.map_err(BackendError::Io)?;
        self.file_cache.mark_dirty(key).map_err(BackendError::Io)?;
        // Flush before reporting a change so failed writes leave no diff.
        let preimage = if recording && text.len() <= MAX_TEXT_BYTES
            && !text.as_bytes().contains(&0)
        {
            self.file_cache.flush_one_with_preimage(key, text, MAX_TEXT_BYTES).await
        } else {
            self.file_cache.flush_one(key).await.map(|()| FilePreimage::Unavailable)
        };
        let preimage = preimage.map_err(|e| self.roll_back_failed_flush(key, before, text, e))?;
        if recording && let Some(recorder) = self.workbench_recorder() {
            match preimage {
                FilePreimage::Unavailable => recorder.unavailable(key.to_owned()).await,
                FilePreimage::Missing => recorder.observe(key.to_owned(), None, text.to_owned()).await,
                FilePreimage::Text(before) if before != text => {
                    recorder.observe(key.to_owned(), Some(before), text.to_owned()).await;
                }
                FilePreimage::Text(_) => {}
            }
        }
        Ok(())
    }

    /// The bytes a shell read returns. Document-backs nothing: an ordinary
    /// read of a file creates no kernel document, and an open or unsaved
    /// buffer still shadows disk (`FileDocumentCache::read_text`).
    async fn read_served(&self, path: &Path, range: Option<ReadRange>) -> BackendResult<Vec<u8>> {
        // A stored object is read only after the read is decided and
        // recorded (`docs/operating.md`, "Stored objects").
        if let Some(hash) = crate::vfs::cas_object_at(path) {
            self.docs_tools.admit_cas_read(&hash.to_string()).map_err(|stop| match stop {
                crate::kernel_db::CasReadStop::Refused(why) => BackendError::PermissionDenied(format!("{}: {why}", path.display())),
                crate::kernel_db::CasReadStop::NotFound(_) => BackendError::NotFound(path.display().to_string()),
                crate::kernel_db::CasReadStop::Unrecorded(why) => BackendError::Io(format!("{}: {why}", path.display())),
            })?;
        }
        // Only writable mounts can hold a buffer that shadows disk; a
        // read-only/OS path goes straight through the VFS.
        if self.mount_table.is_writable(path).await {
            let key = self.cache_key(path)?;
            match self.file_cache.read_text(&key).await {
                Ok(text) => return Ok(apply_range(text.into_bytes(), range)),
                Err(CacheReadError::NotCached) => {
                    // Missing or binary: fall through to a raw read so `cat`
                    // on a binary or absent file still works as expected.
                }
                Err(CacheReadError::Backend(e)) => {
                    // A real store error: refuse to serve stale disk bytes
                    // in its place — that would be silent data corruption.
                    return Err(BackendError::Io(e));
                }
            }
        }
        if !self.mount_table.exists(path).await {
            return Err(BackendError::NotFound(path.display().to_string()));
        }
        let data = self
            .mount_table
            .read_all(path)
            .await
            .map_err(vfs_to_backend)?;
        Ok(apply_range(data, range))
    }

    /// Emit the read event for bytes about to be returned to the shell.
    async fn log_read(&self, path: &Path, range: Option<String>, served: &[u8]) {
        if !crate::file_read_event::enabled() {
            return;
        }
        let identity = self.docs_tools.shell_identity();
        let generation = self.mount_table.getattr(path).await.ok().map(|a| a.generation);
        crate::file_read_event::emit(&crate::file_read_event::FileRead {
            route: crate::file_read_event::ReadRoute::Shell,
            path: &path.display().to_string(),
            served,
            range,
            performer: Some(identity.performer),
            requester: Some(identity.requester),
            context: self.docs_tools.current_context(),
            generation,
        });
    }

    fn log_mutation(&self, operation: &str, path: &Path, destination: Option<&Path>) {
        let identity = self.docs_tools.shell_identity();
        let (destination, target) = if operation == "symlink" {
            (None, destination)
        } else {
            (destination, None)
        };
        tracing::info!(target: "kaijutsu_kernel::shell_file",
            operation = %operation, path = %path.display(),
            destination = %destination.unwrap_or(Path::new("")).display(),
            target = %target.unwrap_or(Path::new("")).display(),
            context = %identity.context, session = %identity.session,
            requester = %identity.requester, performer = %identity.performer,
            "shell file operation completed");
    }

    /// Write straight to the VFS, honoring `WriteMode`, without touching the
    /// document cache. Used for read-only/OS mounts (so the VFS rejects cleanly)
    /// and for binary content on writable mounts.
    async fn raw_write(&self, path: &Path, content: &[u8], mode: WriteMode) -> BackendResult<()> {
        match mode {
            WriteMode::CreateNew => {
                if self.mount_table.exists(path).await {
                    return Err(BackendError::AlreadyExists(path.display().to_string()));
                }
                self.mount_table
                    .create(path, 0o644)
                    .await
                    .map_err(vfs_to_backend)?;
                self.mount_table
                    .write(path, 0, content)
                    .await
                    .map_err(vfs_to_backend)?;
                Ok(())
            }
            WriteMode::UpdateOnly => {
                if !self.mount_table.exists(path).await {
                    return Err(BackendError::NotFound(path.display().to_string()));
                }
                self.mount_table
                    .write_all(path, content)
                    .await
                    .map_err(vfs_to_backend)
            }
            WriteMode::Overwrite | WriteMode::Truncate => self
                .mount_table
                .write_all(path, content)
                .await
                .map_err(vfs_to_backend),
            _ => Err(BackendError::InvalidOperation(
                "unsupported write mode".into(),
            )),
        }
    }

    /// Append straight to the VFS without touching the cache.
    async fn raw_append(&self, path: &Path, content: &[u8]) -> BackendResult<()> {
        let attr = self.mount_table.getattr(path).await.map_err(vfs_to_backend)?;
        self.mount_table
            .write(path, attr.size, content)
            .await
            .map_err(vfs_to_backend)?;
        Ok(())
    }
}

/// A `ReadRange` as the read event records it.
fn describe_range(r: &ReadRange) -> String {
    match (r.start_line, r.end_line, r.offset, r.limit) {
        (Some(s), Some(e), _, _) => format!("lines {s}-{e}"),
        (_, _, off, lim) => format!("bytes {}+{}", off.unwrap_or(0), lim.map_or("end".to_string(), |l| l.to_string())),
    }
}

/// Apply a `ReadRange` to a byte buffer (line- or offset-based windowing).
fn apply_range(data: Vec<u8>, range: Option<ReadRange>) -> Vec<u8> {
    match range {
        None => data,
        Some(range) => {
            if let (Some(start), Some(end)) = (range.start_line, range.end_line) {
                let text = String::from_utf8_lossy(&data);
                let lines: Vec<&str> = text.lines().collect();
                let start = (start.saturating_sub(1)).min(lines.len());
                let end = end.min(lines.len());
                let selected: Vec<&str> = lines[start..end].to_vec();
                selected.join("\n").into_bytes()
            } else if let Some(off) = range.offset {
                let off = off as usize;
                if off >= data.len() {
                    Vec::new()
                } else if let Some(lim) = range.limit {
                    let end = (off + lim as usize).min(data.len());
                    data[off..end].to_vec()
                } else {
                    data[off..].to_vec()
                }
            } else {
                data
            }
        }
    }
}

/// Convert a `VfsError` to a `BackendError`.
fn vfs_to_backend(err: VfsError) -> BackendError {
    match err {
        VfsError::NotFound(msg) => BackendError::NotFound(msg),
        VfsError::AlreadyExists(msg) => BackendError::AlreadyExists(msg),
        VfsError::PermissionDenied(msg) => BackendError::PermissionDenied(msg),
        VfsError::ReadOnly => BackendError::ReadOnly,
        // kaish's `ReadOnly` carries no text, and kaish prints the path
        // itself; `InvalidOperation` keeps the mount list intact through
        // builtins, `cp`, and redirects.
        VfsError::ReadOnlyMount(refusal) => BackendError::InvalidOperation(refusal.reason()),
        VfsError::ConfigReadOnly(refusal) => BackendError::InvalidOperation(refusal.reason()),
        VfsError::NotADirectory(msg) => BackendError::NotDirectory(msg),
        VfsError::IsADirectory(msg) => BackendError::IsDirectory(msg),
        VfsError::DirectoryNotEmpty(msg) => {
            BackendError::Io(format!("directory not empty: {}", msg))
        }
        VfsError::PathEscapesRoot(msg) => BackendError::PermissionDenied(msg),
        VfsError::InvalidPath(msg) => BackendError::InvalidOperation(msg),
        VfsError::NoMountPoint(msg) => BackendError::NotFound(msg),
        VfsError::CrossDeviceLink => BackendError::InvalidOperation("cross-device link".into()),
        VfsError::Io(e) => BackendError::Io(e.to_string()),
        other => BackendError::Io(other.to_string()),
    }
}

/// Convert a kaijutsu `FileAttr` to a kaish `DirEntry`. Links, blocks,
/// owner, and group pass through only when the backend reports them, so
/// `ls -l` prints `?` rather than a made-up value. Owner and group carry
/// numeric IDs; kaish prints the number when an `AccountId` has no name.
fn file_attr_to_dir_entry(name: &str, attr: &crate::vfs::FileAttr) -> DirEntry {
    let kind = match attr.kind {
        FileType::File => DirEntryKind::File,
        FileType::Directory => DirEntryKind::Directory,
        FileType::Symlink => DirEntryKind::Symlink,
    };
    DirEntry {
        name: name.to_string(),
        kind,
        size: attr.size,
        modified: Some(attr.mtime),
        permissions: Some(attr.perm),
        symlink_target: None,
        links: attr.nlink.map(u64::from),
        blocks: attr.blocks,
        owner: attr.uid.map(|id| AccountId { id, name: None }),
        group: attr.gid.map(|id| AccountId { id, name: None }),
    }
}

/// Convert a kaijutsu `DirEntry` to a kaish `DirEntry` that carries only a
/// name and kind, for an entry whose attributes are refused.
fn kj_dir_entry_to_kaish(entry: &crate::vfs::DirEntry) -> DirEntry {
    let kind = match entry.kind {
        FileType::File => DirEntryKind::File,
        FileType::Directory => DirEntryKind::Directory,
        FileType::Symlink => DirEntryKind::Symlink,
    };
    DirEntry {
        name: entry.name.clone(),
        kind,
        size: 0,
        modified: None,
        permissions: None,
        symlink_target: None,
        links: None,
        blocks: None,
        owner: None,
        group: None,
    }
}

/// Links `stat` follows before it refuses, matching Linux's `MAXSYMLINKS`.
const MAX_SYMLINK_HOPS: usize = 40;

/// Join a symlink target onto the link's directory and remove `.` and `..`
/// without touching the filesystem. An absolute target replaces `base`.
fn lexical_join(base: &Path, target: &Path) -> PathBuf {
    use std::path::Component;
    let mut joined = PathBuf::from("/");
    for component in base.join(target).components() {
        match component {
            Component::ParentDir => { joined.pop(); }
            Component::Normal(name) => joined.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    joined
}

/// Extract the filename from a path, defaulting to the full path string.
fn path_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

#[async_trait]
impl KernelBackend for MountBackend {
    // =========================================================================
    // File Operations
    // =========================================================================

    /// A script kaish reads to run it must be one the gate read, byte for
    /// byte, when the run is held to what was judged.
    async fn read_with_purpose(
        &self,
        path: &Path,
        range: Option<ReadRange>,
        purpose: kaish_kernel::backend::ReadPurpose,
    ) -> BackendResult<Vec<u8>> {
        let bytes = self.read(path, range).await?;
        if purpose != kaish_kernel::backend::ReadPurpose::Script {
            return Ok(bytes);
        }
        let Some(read) = self.scripts.read().clone() else { return Ok(bytes) };
        let name = crate::council::programs::resolve("/", &path.to_string_lossy());
        let of_path: Vec<_> = read.iter().filter(|script| script.path == name).collect();
        let why = match of_path.as_slice() {
            [] => "this script was not read when the command was judged",
            read if read.iter().any(|script| script.sha256 == crate::council::programs::sha256_of(&bytes)) => return Ok(bytes),
            _ => "this script changed since the command was judged",
        };
        let how = match of_path.is_empty() {
            true => " If the command changes PATH, set PATH in its own call first, or run the script by its path.",
            false => "",
        };
        Err(BackendError::PermissionDenied(format!("{name}: {why}, so it did not run. Send the command again to have it judged.{how}")))
    }

    async fn read(&self, path: &Path, range: Option<ReadRange>) -> BackendResult<Vec<u8>> {
        let window = range.as_ref().map(describe_range);
        let served = self.read_served(path, range).await?;
        self.log_read(path, window, &served).await;
        Ok(served)
    }

    async fn write(&self, path: &Path, content: &[u8], mode: WriteMode) -> BackendResult<()> {
        self.deny_if_read_only("write", path, Reach::Follow).await?;
        // Read-only / OS mounts never touch the cache: let the VFS reject the
        // write cleanly rather than poison the cache with an un-flushable edit.
        if !self.mount_table.is_writable(path).await {
            return self.raw_write(path, content, mode).await.inspect(|_| self.log_mutation("write", path, None));
        }

        let key = self.cache_key(path)?;
        let workspace = self.lock_workspace_path(&key).await;

        // Binary content can't live in a document's text: write raw and
        // drop any cached text doc so a later read reloads fresh.
        let text = match std::str::from_utf8(content) {
            Ok(t) => t,
            Err(_) => {
                self.raw_write(path, content, mode).await?;
                // Best-effort: the disk write already landed, so a refusal
                // here (an open editor session pins this path's entry) must
                // not fail the whole write. It leaves a stale text shadow
                // behind a live pinned session and logs the refusal; a pinned
                // entry is never dropped out from under its session.
                if let Err(e) = self.file_cache.invalidate(&key) {
                    tracing::warn!("mount_backend write (binary): {e}");
                }
                if workspace.is_some() && let Some(recorder) = self.workbench_recorder() {
                    recorder.unavailable(key).await;
                }
                self.log_mutation("write", path, None);
                return Ok(());
            }
        };

        match mode {
            WriteMode::CreateNew => {
                if self.file_cache.exists(&key).await {
                    return Err(BackendError::AlreadyExists(path.display().to_string()));
                }
            }
            WriteMode::UpdateOnly => {
                if !self.file_cache.exists(&key).await {
                    return Err(BackendError::NotFound(path.display().to_string()));
                }
            }
            WriteMode::Overwrite | WriteMode::Truncate => {}
            _ => {
                return Err(BackendError::InvalidOperation(
                    "unsupported write mode".into(),
                ));
            }
        }

        self.write_text(&key, text, workspace.is_some()).await?;
        self.log_mutation("write", path, None);
        Ok(())
    }

    async fn append(&self, path: &Path, content: &[u8]) -> BackendResult<()> {
        self.deny_if_read_only("append", path, Reach::Follow).await?;
        if !self.mount_table.is_writable(path).await {
            return self.raw_append(path, content).await.inspect(|_| self.log_mutation("append", path, None));
        }

        let key = self.cache_key(path)?;
        let workspace = self.lock_workspace_path(&key).await;
        let suffix = match std::str::from_utf8(content) {
            Ok(s) => s,
            Err(_) => {
                self.raw_append(path, content).await?;
                // See write()'s binary-content arm: best-effort, a refusal
                // (pinned entry, C) leaves a stale shadow rather than
                // failing an append that already landed on disk.
                if let Err(e) = self.file_cache.invalidate(&key) {
                    tracing::warn!("mount_backend append (binary): {e}");
                }
                if workspace.is_some() && let Some(recorder) = self.workbench_recorder() {
                    recorder.unavailable(key).await;
                }
                self.log_mutation("append", path, None);
                return Ok(());
            }
        };
        // Append onto current document content.
        // NotCached = new file or binary; treat as empty (correct for append-to-new).
        // Backend = real store error; refuse — unwrap_or_default() here would
        // silently wipe the file by appending `suffix` onto "" and overwriting.
        let existing = match self.file_cache.try_read_content(&key).await {
            Ok(text) => text,
            Err(CacheReadError::NotCached) => String::new(),
            Err(CacheReadError::Backend(e)) => {
                return Err(BackendError::Io(format!(
                    "append {}: cannot read current content (would wipe file): {}",
                    path.display(),
                    e
                )));
            }
        };
        let combined = format!("{existing}{suffix}");
        self.write_text(&key, &combined, workspace.is_some()).await?;
        self.log_mutation("append", path, None);
        Ok(())
    }

    async fn patch(&self, path: &Path, ops: &[PatchOp]) -> BackendResult<()> {
        self.deny_if_read_only("patch", path, Reach::Follow).await?;
        // Writable mounts apply through the document cache (source of truth);
        // read-only/OS paths read+write straight through the VFS (which rejects
        // the write cleanly).
        let writable = self.mount_table.is_writable(path).await;
        let key = self.cache_key(path)?;
        let workspace = self.lock_workspace_path(&key).await;
        let original = if writable {
            // For patch on a writable mount, both NotCached and Backend are
            // errors: we can't safely apply patch ops without the current content.
            // NotCached means the file is absent or binary — patching it is a
            // caller mistake; surface NotFound so the caller gets a clear signal.
            match self.file_cache.try_read_content(&key).await {
                Ok(t) => t,
                Err(CacheReadError::NotCached) => {
                    return Err(BackendError::NotFound(path.display().to_string()));
                }
                Err(CacheReadError::Backend(e)) => {
                    return Err(BackendError::Io(e));
                }
            }
        } else {
            let bytes = self
                .mount_table
                .read_all(path)
                .await
                .map_err(vfs_to_backend)?;
            String::from_utf8_lossy(&bytes).to_string()
        };

        // Compute the WHOLE batch against an in-memory String first — no
        // storage call happens until every op (including every `expected` CAS
        // precondition) has validated, and every offset lands on a UTF-8 char
        // boundary. See `compute_patch_op`'s doc: op N's CAS failure must not
        // leave ops 1..N-1 durably applied, and a mid-char byte offset is an
        // error (`check_byte_boundary`), never a panic.
        let mut text = original.clone();
        for op in ops {
            text = compute_patch_op(op, &text)?;
        }

        if writable {
            self.write_text(&key, &text, workspace.is_some()).await?;
            self.log_mutation("patch", path, None);
            Ok(())
        } else {
            self.mount_table
                .write_all(path, text.as_bytes())
                .await
                .map_err(vfs_to_backend)
                .inspect(|_| self.log_mutation("patch", path, None))
        }
    }

    // =========================================================================
    // Directory Operations
    // =========================================================================

    /// List a directory with each entry's attributes, as `lstat` reports
    /// them, because `ls -l` reads sizes, times, and link targets from these
    /// entries. An entry that vanishes after `readdir` is skipped. An entry whose
    /// attributes are refused keeps only its name and kind.
    async fn list(&self, path: &Path) -> BackendResult<Vec<DirEntry>> {
        let entries = self
            .mount_table
            .readdir(path)
            .await
            .map_err(vfs_to_backend)?;
        let mut listed = Vec::with_capacity(entries.len());
        for entry in &entries {
            let child = path.join(&entry.name);
            if let Some(hash) = crate::vfs::cas_object_at(&child) {
                match self.docs_tools.can_read_cas_hash(&hash.to_string()) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => return Err(BackendError::Io(e)),
                }
            }
            match self.lstat_entry(&child, &entry.name).await {
                Ok(listed_entry) => listed.push(listed_entry),
                Err(e) if e.is_not_found() => continue,
                Err(e) if e.is_permission_denied() => listed.push(kj_dir_entry_to_kaish(entry)),
                Err(e) => return Err(vfs_to_backend(e)),
            }
        }
        Ok(listed)
    }

    /// Follow a final symlink, as `stat(2)` does. Each target resolves in
    /// the kernel namespace: an absolute target names a kernel path, and a
    /// relative one resolves against the link's directory. A dangling link
    /// is not found; more than `MAX_SYMLINK_HOPS` links refuse.
    /// Checks `/v/cas` artifact authorization on EVERY symlink hop.
    async fn stat(&self, path: &Path) -> BackendResult<DirEntry> {
        let mut current = path.to_path_buf();
        for _ in 0..=MAX_SYMLINK_HOPS {
            if let Some(hash) = crate::vfs::cas_object_at(&current) {
                match self.docs_tools.authorize_cas_hash(&hash.to_string()) {
                    Ok(crate::kernel_db::CasHashAuth::Allowed) => {}
                    Ok(crate::kernel_db::CasHashAuth::ReadsCasOff) => {
                        return Err(BackendError::PermissionDenied(format!(
                            "{}: stored object reads are disabled",
                            current.display()
                        )));
                    }
                    Ok(crate::kernel_db::CasHashAuth::ArtifactDenied) => {
                        return Err(BackendError::NotFound(path.display().to_string()));
                    }
                    Err(e) => return Err(BackendError::Io(e)),
                }
            }
            let attr = self
                .mount_table
                .getattr(&current)
                .await
                .map_err(vfs_to_backend)?;
            if attr.kind != FileType::Symlink {
                return Ok(file_attr_to_dir_entry(&path_name(path), &attr));
            }
            let target = self
                .mount_table
                .readlink(&current)
                .await
                .map_err(vfs_to_backend)?;
            let base = current.parent().unwrap_or(Path::new("/"));
            current = lexical_join(base, &target);
        }
        Err(BackendError::InvalidOperation(format!(
            "{}: more than {MAX_SYMLINK_HOPS} levels of symbolic links",
            path.display()
        )))
    }

    /// Report a final symlink as a link, as `lstat(2)` does, with its
    /// target.
    async fn lstat(&self, path: &Path) -> BackendResult<DirEntry> {
        if let Some(hash) = crate::vfs::cas_object_at(path) {
            match self.docs_tools.authorize_cas_hash(&hash.to_string()) {
                Ok(crate::kernel_db::CasHashAuth::Allowed) => {}
                Ok(crate::kernel_db::CasHashAuth::ReadsCasOff) => {
                    return Err(BackendError::PermissionDenied(format!(
                        "{}: stored object reads are disabled",
                        path.display()
                    )));
                }
                Ok(crate::kernel_db::CasHashAuth::ArtifactDenied) => {
                    return Err(BackendError::NotFound(path.display().to_string()));
                }
                Err(e) => return Err(BackendError::Io(e)),
            }
        }
        self.lstat_entry(path, &path_name(path)).await.map_err(vfs_to_backend)
    }

    async fn mkdir(&self, path: &Path) -> BackendResult<()> {
        self.deny_if_read_only("mkdir", path, Reach::Name).await?;
        self.mount_table
            .mkdir(path, 0o755)
            .await
            .map_err(vfs_to_backend)?;
        self.log_mutation("mkdir", path, None);
        Ok(())
    }

    async fn set_mtime(&self, path: &Path, mtime: std::time::SystemTime) -> BackendResult<()> {
        self.deny_if_read_only("touch", path, Reach::Follow).await?;
        // `touch` on an existing file routes through the VFS — never escape to
        // the host via a real-path. A read-only mount's `setattr` rejects
        // cleanly (the VFS error maps to a BackendError), satisfying the
        // "virtual/read-only mounts reject rather than silently succeed"
        // contract.
        self.mount_table
            .setattr(path, SetAttr::new().with_mtime(mtime))
            .await
            .map_err(vfs_to_backend)?;
        // `file_cache` is left to its own freshness check: dropping the entry
        // here could lose an unflushed edit. A host file's generation is its
        // mtime, so the next access compares content and finds it unchanged;
        // the memory backend does not advance generation for a new mtime.
        self.log_mutation("set_mtime", path, None);
        Ok(())
    }

    async fn remove(&self, path: &Path, recursive: bool) -> BackendResult<()> {
        self.deny_if_read_only("remove", path, Reach::Name).await?;
        // `getattr` does not follow a final link, so a link to a directory
        // is unlinked and its target is never walked, even with `recursive`.
        let attr = self
            .mount_table
            .getattr(path)
            .await
            .map_err(vfs_to_backend)?;
        let result = if !attr.is_dir() {
            self.mount_table.unlink(path).await.map_err(vfs_to_backend)
        } else if recursive {
            self.remove_recursive(path).await
        } else {
            self.mount_table.rmdir(path).await.map_err(vfs_to_backend)
        };
        result.inspect(|_| self.log_mutation("remove", path, None))
    }

    async fn exists(&self, path: &Path) -> bool {
        if let Some(hash) = crate::vfs::cas_object_at(path) {
            match self.docs_tools.can_read_cas_hash(&hash.to_string()) {
                Ok(true) => {}
                Ok(false) | Err(_) => return false,
            }
        }
        self.mount_table.exists(path).await
    }

    async fn rename(&self, from: &Path, to: &Path) -> BackendResult<()> {
        self.deny_if_read_only("rename", from, Reach::Name).await?;
        self.deny_if_read_only("rename", to, Reach::Name).await?;
        self.config_writes.check_pair(&self.mount_table, from, to).await.map_err(vfs_to_backend)?;
        // Marked before the await as well as after it: a read that runs while
        // the rename is in flight and sees the moved file reloads it, instead
        // of serving the old text until the rename returns. A failed rename
        // costs one extra reload.
        let key = self.cache_key(to).ok();
        if let Some(key) = &key {
            self.file_cache.recheck_disk_on_next_read(key);
        }
        self.mount_table
            .rename(from, to)
            .await
            .map_err(vfs_to_backend)?;
        // The destination's name now holds the source's content. A moved file
        // carries the generation stamp it arrived with — its mtime, for a host
        // file — which can be *lower* than the stamp of the content it just
        // displaced, so the cache's "the stamp advanced" test cannot see the
        // replacement. Mark the destination for the in-place reload instead:
        // only a clean entry is marked (an unsaved buffer keeps its text), and
        // the entry, its block, and any editor pin survive. The source needs
        // nothing — its name is gone, and the cache rechecks a vanished path.
        if let Some(key) = &key {
            self.file_cache.recheck_disk_on_next_read(key);
        }
        self.log_mutation("rename", from, Some(to));
        Ok(())
    }

    async fn read_link(&self, path: &Path) -> BackendResult<PathBuf> {
        self.mount_table
            .readlink(path)
            .await
            .map_err(vfs_to_backend)
    }

    async fn symlink(&self, target: &Path, link: &Path) -> BackendResult<()> {
        self.deny_if_read_only("symlink", link, Reach::Name).await?;
        // No link inside a tree for a character, granted or not: it could be
        // swapped between a later write's check and that write.
        self.config_writes.check_link(&self.mount_table, link).await.map_err(vfs_to_backend)?;
        self.mount_table
            .symlink(link, target)
            .await
            .map_err(vfs_to_backend)?;
        self.log_mutation("symlink", link, Some(target));
        Ok(())
    }

    // =========================================================================
    // Tool Dispatch
    // =========================================================================

    async fn call_tool(
        &self,
        name: &str,
        args: ToolArgs,
        ctx: &mut dyn ToolCtx,
    ) -> BackendResult<ToolResult> {
        // MCP metadata carries no effect contract. Read-only inspection uses
        // filesystem builtins and classified `kj` reads; arbitrary tools need
        // the writable shell even when a context's binding permits them.
        if self.read_only {
            if self.docs_tools.get_tool(name).await?.is_none() {
                return Err(BackendError::ToolNotFound(name.to_string()));
            }
            return Err(BackendError::PermissionDenied(format!(
                "{name}: MCP calls are unavailable in a read-only shell; use shell",
            )));
        }
        self.docs_tools.call_tool(name, args, ctx).await
    }

    async fn list_tools(&self) -> BackendResult<Vec<ToolInfo>> {
        self.docs_tools.list_tools().await
    }

    async fn get_tool(&self, name: &str) -> BackendResult<Option<ToolInfo>> {
        self.docs_tools.get_tool(name).await
    }

    // =========================================================================
    // Backend Information
    // =========================================================================

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn backend_type(&self) -> &str {
        "mount"
    }

    fn mounts(&self) -> Vec<kaish_kernel::vfs::MountInfo> {
        // Report the real mount table. `kaish-tools-git` pairs each mount's
        // path with `resolve_real_path` to find the mount containing a
        // repository and use its real root as the discovery ceiling.
        self.mount_table
            .list_mounts_sync()
            .into_iter()
            .map(|mount| kaish_kernel::vfs::MountInfo {
                path: mount.path,
                read_only: mount.read_only,
                resident_bytes: None,
            })
            .collect()
    }

    fn walk_boundaries(&self) -> Vec<PathBuf> {
        // Workspace mounts walk through; kernel trees stop a walk.
        self.mount_table.walk_boundaries()
    }

    fn resolve_real_path(&self, path: &Path) -> Option<PathBuf> {
        // The subprocess seam: kaish calls this (sync) to turn the shell's
        // VFS cwd into a real host cwd before spawning an external command —
        // a `None` here disables external exec for that call. Structural
        // resolution via the mount table's sync path (longest-prefix owner +
        // `real_root`); virtual cwds (/v/*, document mounts) correctly yield None.
        self.mount_table.resolve_real_path_sync(path)
    }
}

impl MountBackend {
    /// Recursively remove a directory and all its contents.
    async fn remove_recursive(&self, path: &Path) -> BackendResult<()> {
        let entries = self
            .mount_table
            .readdir(path)
            .await
            .map_err(vfs_to_backend)?;

        for entry in &entries {
            let child = path.join(&entry.name);
            if entry.kind == FileType::Directory {
                // Recurse into subdirectory using Box::pin for async recursion
                Box::pin(self.remove_recursive(&child)).await?;
            } else {
                self.mount_table
                    .unlink(&child)
                    .await
                    .map_err(vfs_to_backend)?;
            }
        }

        self.mount_table.rmdir(path).await.map_err(vfs_to_backend)
    }
}

// =============================================================================
// PatchOp helpers
// =============================================================================
//
// The one `PatchOp` implementation, owned by `MountBackend` (the backend kaish
// scripts against). `KaijutsuBackend::patch` refuses with `InvalidOperation`.

/// Ensure a wire BYTE offset lands on a UTF-8 char boundary in `content`.
///
/// `PatchOp::Insert`/`Delete`/`Replace` offsets are BYTES by the kaish-types
/// contract ("Insert content at byte offset", "Delete bytes …"), and the
/// in-memory mirror ops in [`compute_patch_op`] (`insert_str`,
/// `replace_range`) panic — rather than failing gracefully — on a
/// non-boundary index. Every offset is checked here before it reaches them,
/// so a mid-char offset is a loud `BackendError`, never a panic partway
/// through a batch: the pre-fix path spliced text at a bogus position and
/// then panicked in the byte mirror's `replace_range`, leaving the file
/// corrupted behind the crash.
fn check_byte_boundary(content: &str, byte: usize, what: &str) -> BackendResult<()> {
    if byte > content.len() || !content.is_char_boundary(byte) {
        return Err(BackendError::Io(format!(
            "patch {what}: byte offset {byte} is not a char boundary in {}-byte content",
            content.len()
        )));
    }
    Ok(())
}

/// Compute the result of applying one patch op to `current_content` — pure,
/// no storage access, no side effects. `patch()` folds every op in a batch
/// through this over an in-memory `String`, so every op (including every
/// `expected` CAS precondition, and every byte boundary) is validated before
/// anything is committed — see `patch()`'s doc for why (`3cb3ed4f`: a CAS
/// failure on op N must not leave ops 1..N-1 committed).
///
/// Byte-domain throughout: offsets are wire BYTES (kaish-types contract) and
/// the mirror ops below operate on that domain directly. There is no
/// char-indexed storage call in here at all.
fn compute_patch_op(op: &PatchOp, current_content: &str) -> BackendResult<String> {
    match op {
        PatchOp::Insert { offset, content } => {
            check_byte_boundary(current_content, *offset, "insert")?;
            let mut result = current_content.to_string();
            result.insert_str(*offset, content);
            Ok(result)
        }
        PatchOp::Delete {
            offset,
            len,
            expected,
        } => {
            // Validate boundaries BEFORE the CAS check: a bogus offset
            // should report as the boundary error it is, not as a
            // misleading conflict against the empty string `.get()` yields.
            check_byte_boundary(current_content, *offset, "delete")?;
            check_byte_boundary(current_content, offset + len, "delete")?;
            if let Some(exp) = expected {
                let actual = current_content.get(*offset..*offset + *len).unwrap_or("");
                if actual != exp {
                    return Err(BackendError::Conflict(ConflictError {
                        location: format!("offset {}", offset),
                        expected: exp.clone(),
                        actual: actual.to_string(),
                    }));
                }
            }
            let mut result = current_content.to_string();
            result.replace_range(*offset..*offset + *len, "");
            Ok(result)
        }
        PatchOp::Replace {
            offset,
            len,
            content,
            expected,
        } => {
            check_byte_boundary(current_content, *offset, "replace")?;
            check_byte_boundary(current_content, offset + len, "replace")?;
            if let Some(exp) = expected {
                let actual = current_content.get(*offset..*offset + *len).unwrap_or("");
                if actual != exp {
                    return Err(BackendError::Conflict(ConflictError {
                        location: format!("offset {}", offset),
                        expected: exp.clone(),
                        actual: actual.to_string(),
                    }));
                }
            }
            let mut result = current_content.to_string();
            result.replace_range(*offset..*offset + *len, content);
            Ok(result)
        }
        PatchOp::InsertLine { line, content } => {
            // Line starts always sit on char boundaries (see line_to_byte_offset),
            // so no boundary check is needed here.
            let line_offset = line_to_byte_offset(current_content, *line);
            let mut result = current_content.to_string();
            result.insert_str(line_offset, &format!("{}\n", content));
            Ok(result)
        }
        PatchOp::DeleteLine { line, expected } => {
            let (start, end) = line_range(current_content, *line);
            let actual_line = current_content.get(start..end).unwrap_or("");

            if let Some(exp) = expected
                && actual_line.trim_end_matches('\n') != exp.trim_end_matches('\n')
            {
                return Err(BackendError::Conflict(ConflictError {
                    location: format!("line {}", line),
                    expected: exp.clone(),
                    actual: actual_line.to_string(),
                }));
            }

            let mut result = current_content.to_string();
            result.replace_range(start..end, "");
            Ok(result)
        }
        PatchOp::ReplaceLine {
            line,
            content,
            expected,
        } => {
            let (start, end) = line_range(current_content, *line);
            let actual_line = current_content.get(start..end).unwrap_or("");

            if let Some(exp) = expected
                && actual_line.trim_end_matches('\n') != exp.trim_end_matches('\n')
            {
                return Err(BackendError::Conflict(ConflictError {
                    location: format!("line {}", line),
                    expected: exp.clone(),
                    actual: actual_line.to_string(),
                }));
            }

            let replacement = format!("{}\n", content);
            let mut result = current_content.to_string();
            result.replace_range(start..end, &replacement);
            Ok(result)
        }
        PatchOp::Append { content } => Ok(format!("{}{}", current_content, content)),
    }
}

/// Get byte offset for a 1-indexed line number.
///
/// Kept LOCAL — deliberately NOT replaced by the shared
/// `block_tools/translate` helpers — because the semantics differ in two
/// load-bearing ways that are part of the kaish `PatchOp` line contract:
/// this is **1-indexed** (kaish-types: "line number (1-indexed)") where
/// translate.rs is 0-indexed, and this **clamps** a beyond-EOF line to
/// end-of-content where translate.rs errors. Swapping would silently change
/// the kaish patch surface. Outputs are BYTE offsets, consumed directly by
/// `compute_patch_op`'s byte-domain mirror ops — no char projection happens
/// here; `patch()` is the one place that projects byte to char, once, when
/// it commits the whole batch's result as a single splice.
fn line_to_byte_offset(content: &str, line: usize) -> usize {
    if line <= 1 {
        return 0;
    }

    let mut offset = 0;
    let mut current_line = 1;
    for (i, c) in content.char_indices() {
        if current_line >= line {
            return i;
        }
        if c == '\n' {
            current_line += 1;
        }
        offset = i + c.len_utf8();
    }
    offset
}

/// Get byte range for a 1-indexed line (includes newline if present).
fn line_range(content: &str, line: usize) -> (usize, usize) {
    let start = line_to_byte_offset(content, line);
    let mut end = start;

    for (i, c) in content[start..].char_indices() {
        end = start + i + c.len_utf8();
        if c == '\n' {
            return (start, end);
        }
    }

    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaish_kernel::tools::ExecContext;
    use crate::Kernel as KaijutsuKernel;
    use crate::block_store::shared_block_store;
    use crate::file_tools::FileDocumentCache;
    use crate::kernel_db::KernelDb;
    use crate::vfs::backends::{LocalBackend, MemoryBackend};
    use kaijutsu_types::PrincipalId;

    /// A fresh temporary `KernelDb` for tests that don't otherwise need one —
    /// `FileDocumentCache` requires a handle to back its durable swap-file
    /// marker (docs/storage.md), even when the test never exercises it.
    fn test_kernel_db() -> Arc<parking_lot::Mutex<KernelDb>> {
        Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()))
    }

    /// Create a test MountBackend with a MemoryBackend mounted at /tmp.
    async fn test_mount_backend() -> MountBackend {
        test_mount_backend_as(PrincipalId::system()).await
    }

    async fn test_mount_backend_as(performer: PrincipalId) -> MountBackend {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-mount").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;

        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));

        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer, reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));

        MountBackend::new(mount_table, docs, file_cache, performer, ConfigWrites::Open)
    }

    /// A shell read of a `/v/cas` object is decided by the shell's performer
    /// and recorded with its context; a performer whose reads are off gets
    /// no bytes, and that refusal is recorded too.
    #[tokio::test(flavor = "current_thread")]
    async fn shell_reads_of_stored_objects_are_recorded_and_follow_the_switch() {
        use kaijutsu_cas::ContentStore;
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-cas-read").await);
        let hash = kernel.cas().store(b"stored bytes", "application/octet-stream").unwrap();
        let reader = PrincipalId::new();
        kernel.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            principal_id: reader, name: "reader".into(), created_at: 0, retired_at: None, handoff_ctx: None,
            root: false, root_ctx: None, rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
        }).unwrap();
        let sid = kaijutsu_types::SessionId::new();
        let context = kaijutsu_types::ContextId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, context);
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount(kaijutsu_types::paths::CAS_ROOT, crate::vfs::CasFs::new(kernel.cas().clone())).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let identity = crate::runtime::context_shell::ShellIdentity {
            requester: reader, performer: reader, reviewer: None, context, session: sid,
        };
        let docs = Arc::new(KaijutsuBackend::new(blocks, kernel.clone(), identity, session_contexts));
        let backend = MountBackend::new(mount_table, docs, file_cache, reader, ConfigWrites::Open);
        let path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());

        assert_eq!(backend.read(Path::new(&path), None).await.unwrap(), b"stored bytes");
        kernel.kernel_db().lock().set_character_reads_cas(reader, false).unwrap();
        let refused = backend.read(Path::new(&path), None).await.unwrap_err();
        assert!(matches!(refused, BackendError::PermissionDenied(ref why) if why.contains("does not read stored objects")), "{refused:?}");

        let reads = kernel.kernel_db().lock().cas_reads(Some(reader), None, 10).unwrap();
        let seen: Vec<_> = reads.iter().map(|r| (r.route.as_str(), r.hash.clone(), r.context, r.allowed)).collect();
        let hash = Some(hash.to_string());
        assert_eq!(seen, [("shell", hash.clone(), Some(context), false), ("shell", hash, Some(context), true)]);
        backend.list(Path::new(kaijutsu_types::paths::CAS_ROOT)).await.unwrap();
        assert_eq!(kernel.kernel_db().lock().cas_reads(None, None, 10).unwrap().len(), 2, "a listing of shards is not an object read");
    }

    /// A shell read, stat, exists, or shard listing under `/v/cas` MUST deny
    /// or hide a private artifact digest outside its granted scope.
    #[tokio::test(flavor = "current_thread")]
    async fn shell_v_cas_denies_private_artifact_across_scopes() {
        use kaijutsu_cas::ContentStore;
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-cas-priv").await);
        let hash = kernel.cas().store(b"top secret", "text/plain").unwrap();
        let owner = PrincipalId::new();
        let outsider = PrincipalId::new();
        let ctx_owner = kaijutsu_types::ContextId::new();
        let ctx_other = kaijutsu_types::ContextId::new();
        {
            let db = kernel.kernel_db().lock();
            for (p, name) in [(owner, "owner"), (outsider, "outsider")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    principal_id: p, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None,
                    root: false, root_ctx: None, rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
                }).unwrap();
            }
            db.create_artifact(crate::kernel_db::PutArtifactParams {
                artifact_id: None,
                subject: "Private shell artifact".into(),
                filename: None,
                retention_class: crate::kernel_db::RetentionClass::SessionWork,
                content_hash: hash.to_string(),
                mime_type: "text/plain".into(),
                size_bytes: 10,
                note: None,
                request_key: None,
                origin: crate::kernel_db::NewArtifactOrigin {
                    actor_id: owner,
                    requester_id: owner,
                    context_id: Some(ctx_owner),
                    block_key: None,
                    turn_id: None,
                    tool_call_key: None,
                    source_kind: crate::kernel_db::ArtifactSourceKind::Put,
                    source_path: None,
                },
            }).unwrap();
        }
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount(kaijutsu_types::paths::CAS_ROOT, crate::vfs::CasFs::new(kernel.cas().clone())).await;
        let path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());
        let shard_path = format!("{}/{}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());

        let make_backend = |p: PrincipalId, ctx: kaijutsu_types::ContextId| {
            let sid = kaijutsu_types::SessionId::new();
            let sc = crate::runtime::context_engine::session_context_map();
            sc.insert(sid, ctx);
            let fc = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
            let docs = Arc::new(KaijutsuBackend::new(
                blocks.clone(),
                kernel.clone(),
                crate::runtime::context_shell::ShellIdentity {
                    requester: p, performer: p, reviewer: None, context: ctx, session: sid,
                },
                sc,
            ));
            MountBackend::new(mount_table.clone(), docs, fc, p, ConfigWrites::Open)
        };

        let owner_b = make_backend(owner, ctx_owner);
        let outsider_b = make_backend(outsider, ctx_other);

        // Owning context reads fine.
        assert_eq!(owner_b.read(Path::new(&path), None).await.unwrap(), b"top secret");
        assert!(owner_b.exists(Path::new(&path)).await);

        // Outsider context gets opaque NotFound on read & stat, false on exists, and hidden in shard listing.
        assert!(matches!(outsider_b.read(Path::new(&path), None).await, Err(BackendError::NotFound(_))));
        assert!(matches!(outsider_b.stat(Path::new(&path)).await, Err(BackendError::NotFound(_))));
        assert!(!outsider_b.exists(Path::new(&path)).await);
        let listed = outsider_b.list(Path::new(&shard_path)).await.unwrap();
        assert!(!listed.iter().any(|e| e.name == hash.as_str()), "shard listing must hide private hash");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn successful_shell_file_mutations_are_logged() {
        let performer = PrincipalId::new();
        let backend = test_mount_backend_as(performer).await;
        let (logs, _guard) = crate::test_logs::capture_logs();
        let from = Path::new("/tmp/observed.txt");
        let to = Path::new("/tmp/moved.txt");
        backend.write(from, b"private payload", WriteMode::Overwrite).await.unwrap();
        backend.append(from, b"more").await.unwrap();
        backend.rename(from, to).await.unwrap();
        assert!(backend.rename(from, to).await.is_err());
        let text = logs.text();
        assert!(text.contains("operation=write"), "{text}");
        assert!(text.contains("operation=append"), "{text}");
        assert_eq!(text.matches("operation=rename").count(), 1, "{text}");
        assert!(text.contains("/tmp/observed.txt") && text.contains("/tmp/moved.txt"), "{text}");
        assert!(text.contains(&performer.to_string()), "{text}");
        assert!(!text.contains("private payload"), "{text}");
    }

    /// A MountBackend over a `/tmp` whose writes the test can fail, with the
    /// file cache and its swap-marker database exposed.
    async fn faulty_mount_backend() -> (
        MountBackend,
        Arc<FileDocumentCache>,
        Arc<parking_lot::Mutex<KernelDb>>,
        Arc<crate::vfs::backends::faulty::Faults>,
    ) {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-faulty").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());
        let mount_table = Arc::new(MountTable::new());
        let (vfs_backend, faults) = crate::vfs::backends::faulty::FaultyBackend::new();
        mount_table.mount("/tmp", vfs_backend).await;
        let db = test_kernel_db();
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), db.clone()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache.clone(), PrincipalId::system(), ConfigWrites::Open);
        (backend, file_cache, db, faults)
    }

    /// A writable MountBackend over a real host directory, with its file cache
    /// exposed. Host files derive their generation from mtime, which is exactly
    /// the stamp a rename moves from one name to another.
    async fn local_mount_backend(dir: &Path) -> (MountBackend, Arc<FileDocumentCache>) {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-local-rename").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount(dir.to_str().unwrap(), LocalBackend::new(dir)).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache.clone(), PrincipalId::system(), ConfigWrites::Open);
        (backend, file_cache)
    }

    /// The cache key a path is stored under, spelled the way `MountBackend`
    /// spells it.
    fn cache_key(path: &Path) -> String {
        resolve_str(Path::new("/"), &path.to_string_lossy()).expect("a cache key")
    }

    /// Set a file's mtime. A test that cares which of two files carries the
    /// newer stamp sets it here, instead of trusting two `write`s to land in
    /// different mtime ticks.
    fn set_mtime(path: &Path, mtime: std::time::SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open the file for a mtime change")
            .set_modified(mtime)
            .expect("set the mtime");
    }

    /// A write, append, or patch whose flush fails takes its text back out
    /// of the cache: no swap marker is left to recover it as unsaved work,
    /// and the next write is not refused as an unacknowledged swap.
    #[tokio::test]
    async fn a_failed_flush_leaves_no_swap_and_the_next_write_lands() {
        let (backend, cache, db, faults) = faulty_mount_backend().await;
        let file = Path::new("/tmp/flush.txt");
        backend.write(file, b"one\n", WriteMode::Overwrite).await.unwrap();

        faults.fail_writes(true);
        assert!(backend.write(file, b"two\n", WriteMode::Overwrite).await.is_err());
        assert!(backend.append(file, b"more\n").await.is_err());
        faults.fail_writes(false);

        assert!(db.lock().list_dirty_file_buffers().unwrap().is_empty(), "no swap marker may survive a rolled-back flush");
        let text = cache.try_read_content("/tmp/flush.txt").await.unwrap();
        assert!(!text.contains("two") && !text.contains("more"), "a failed write must not stay in the cache: {text:?}");
        backend.write(file, b"three\n", WriteMode::Overwrite).await.expect("the next write must land");
        assert_eq!(backend.read(file, None).await.unwrap(), b"three\n");
    }

    /// A shell write onto a dirty buffer records its text in `buffers.db`; when
    /// its flush fails and the write is rolled back, the row goes back to the
    /// unsaved text it held before.
    #[tokio::test]
    async fn a_rolled_back_write_restores_the_unsaved_text_in_buffers_db() {
        let (backend, cache, _db, faults) = faulty_mount_backend().await;
        let file = Path::new("/tmp/unsaved.txt");
        backend.write(file, b"disk\n", WriteMode::Overwrite).await.unwrap();
        cache.create_or_replace("/tmp/unsaved.txt", "unsaved\n", PrincipalId::system()).await.unwrap();
        cache.mark_dirty("/tmp/unsaved.txt").unwrap();
        let row = || cache.buffers_for_test().lock().get("/tmp/unsaved.txt").unwrap().and_then(|r| r.text);
        assert_eq!(row().as_deref(), Some("unsaved\n"));

        faults.fail_writes(true);
        assert!(backend.write(file, b"two\n", WriteMode::Overwrite).await.is_err());
        faults.fail_writes(false);

        assert_eq!(row().as_deref(), Some("unsaved\n"), "the failed write must not stay in buffers.db");
        assert_eq!(cache.try_read_content("/tmp/unsaved.txt").await.unwrap(), "unsaved\n");
    }

    /// Under an editor pin, a failed flush still takes its text back, so the
    /// session's next `:w` cannot write it.
    #[tokio::test]
    async fn a_failed_flush_under_a_pin_takes_its_text_back() {
        let (backend, cache, db, faults) = faulty_mount_backend().await;
        let file = Path::new("/tmp/pinned.txt");
        backend.write(file, b"one\n", WriteMode::Overwrite).await.unwrap();
        cache.pin("/tmp/pinned.txt", 1).unwrap();

        faults.fail_writes(true);
        assert!(backend.write(file, b"two\n", WriteMode::Overwrite).await.is_err());
        faults.fail_writes(false);

        assert!(db.lock().get_dirty_file_buffer("/tmp/pinned.txt").unwrap().is_none());
        match cache.flush_one_guarded("/tmp/pinned.txt", false).await {
            Ok(()) | Err(crate::file_tools::cache::FlushError::DiskChanged { .. }) => {}
            Err(e) => panic!("the session's :w failed: {e}"),
        }
        assert_ne!(backend.read(file, None).await.unwrap(), b"two\n", "the failed write must never reach disk");
    }

    #[tokio::test]
    async fn test_write_and_read() {
        let backend = test_mount_backend().await;

        backend
            .write(
                Path::new("/tmp/test.txt"),
                b"hello world",
                WriteMode::Overwrite,
            )
            .await
            .unwrap();

        let data = backend
            .read(Path::new("/tmp/test.txt"), None)
            .await
            .unwrap();
        assert_eq!(data, b"hello world");
    }

    #[tokio::test]
    async fn writes_attribute_file_documents_to_the_contextual_performer() {
        let performer = PrincipalId::new();
        let backend = test_mount_backend_as(performer).await;
        let path = Path::new("/tmp/attributed.txt");

        backend
            .write(path, b"performed", WriteMode::Overwrite)
            .await
            .expect("contextual shell write");

        assert_eq!(
            backend
                .file_cache
                .block_store()
                .get(crate::file_tools::cache::file_context_id("/tmp/attributed.txt"))
                .expect("file document")
                .doc
                .principal_id(),
            performer,
            "the shell performer owns its file mutation"
        );
    }

    #[tokio::test]
    async fn test_create_new_fails_if_exists() {
        let backend = test_mount_backend().await;

        backend
            .write(Path::new("/tmp/exists.txt"), b"data", WriteMode::Overwrite)
            .await
            .unwrap();

        let result = backend
            .write(Path::new("/tmp/exists.txt"), b"new", WriteMode::CreateNew)
            .await;
        assert!(matches!(result, Err(BackendError::AlreadyExists(_))));
    }

    #[tokio::test]
    async fn test_list_directory() {
        let backend = test_mount_backend().await;

        backend
            .write(Path::new("/tmp/a.txt"), b"a", WriteMode::Overwrite)
            .await
            .unwrap();
        backend
            .write(Path::new("/tmp/b.txt"), b"b", WriteMode::Overwrite)
            .await
            .unwrap();

        let entries = backend.list(Path::new("/tmp")).await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"a.txt"));
        assert!(names.contains(&"b.txt"));
    }

    #[tokio::test]
    async fn test_stat_file() {
        let backend = test_mount_backend().await;

        backend
            .write(Path::new("/tmp/stat.txt"), b"12345", WriteMode::Overwrite)
            .await
            .unwrap();

        let info = backend.stat(Path::new("/tmp/stat.txt")).await.unwrap();
        assert!(info.is_file());
        assert_eq!(info.size, 5);
    }

    #[tokio::test]
    async fn test_mkdir_and_remove() {
        let backend = test_mount_backend().await;

        backend.mkdir(Path::new("/tmp/subdir")).await.unwrap();
        assert!(backend.exists(Path::new("/tmp/subdir")).await);

        backend
            .remove(Path::new("/tmp/subdir"), false)
            .await
            .unwrap();
        assert!(!backend.exists(Path::new("/tmp/subdir")).await);
    }

    #[tokio::test]
    async fn test_tool_dispatch_not_found() {
        let backend = test_mount_backend().await;
        let mut ctx = ExecContext::with_backend(Arc::new(backend) as Arc<dyn KernelBackend>);

        // Re-create for the call
        let backend2 = test_mount_backend().await;
        let args = ToolArgs::new();
        let result = backend2.call_tool("nonexistent-tool", args, &mut ctx).await;
        assert!(matches!(result, Err(BackendError::ToolNotFound(_))));
    }

    /// `stat` follows a final symlink, as `stat(2)` does, so `cd link` enters
    /// a linked directory. `lstat` reports the link itself, which removal
    /// relies on to remove the link and spare its target.
    #[tokio::test]
    async fn stat_follows_a_symlink_and_lstat_keeps_it() {
        let backend = test_mount_backend().await;
        backend.mkdir(Path::new("/tmp/real")).await.unwrap();
        backend.write(Path::new("/tmp/real/kept.txt"), b"kept", WriteMode::Overwrite).await.unwrap();
        backend.symlink(Path::new("/tmp/real"), Path::new("/tmp/absolute")).await.unwrap();
        backend.symlink(Path::new("real"), Path::new("/tmp/relative")).await.unwrap();
        backend.mkdir(Path::new("/tmp/sub")).await.unwrap();
        backend.symlink(Path::new("../relative"), Path::new("/tmp/sub/chain")).await.unwrap();

        for link in ["/tmp/absolute", "/tmp/relative", "/tmp/sub/chain"] {
            let followed = backend.stat(Path::new(link)).await.unwrap();
            assert!(followed.is_dir(), "{link}: stat follows to the directory");
            assert_eq!(followed.name, path_name(Path::new(link)), "{link}: the entry keeps the name asked for");
            assert!(backend.lstat(Path::new(link)).await.unwrap().is_symlink(), "{link}: lstat keeps the link");
        }

        backend.symlink(Path::new("/tmp/nowhere"), Path::new("/tmp/dangling")).await.unwrap();
        assert!(backend.stat(Path::new("/tmp/dangling")).await.is_err(), "a dangling link has no target to stat");
        assert!(backend.lstat(Path::new("/tmp/dangling")).await.unwrap().is_symlink());

        backend.symlink(Path::new("/tmp/loop-b"), Path::new("/tmp/loop-a")).await.unwrap();
        backend.symlink(Path::new("/tmp/loop-a"), Path::new("/tmp/loop-b")).await.unwrap();
        assert!(backend.stat(Path::new("/tmp/loop-a")).await.is_err(), "a link cycle refuses rather than spinning");

        backend.remove(Path::new("/tmp/absolute"), false).await.unwrap();
        backend.remove(Path::new("/tmp/relative"), true).await.unwrap();
        assert!(backend.lstat(Path::new("/tmp/absolute")).await.is_err(), "the link is gone");
        assert!(backend.stat(Path::new("/tmp/real/kept.txt")).await.unwrap().is_file(), "the target is spared");
    }

    /// `ls -l <dir>` reads sizes from `list`, so each entry must carry the
    /// size `stat` reports, binary files included.
    #[tokio::test]
    async fn list_reports_entry_sizes() {
        let backend = test_mount_backend().await;
        backend.mkdir(Path::new("/tmp/media")).await.unwrap();
        let video = vec![0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', 0xff, 0xfe];
        backend.write(Path::new("/tmp/media/clip.mp4"), &video, WriteMode::Overwrite).await.unwrap();
        backend.write(Path::new("/tmp/media/notes.txt"), b"hello", WriteMode::Overwrite).await.unwrap();

        let entries = backend.list(Path::new("/tmp/media")).await.unwrap();
        for (name, expected) in [("clip.mp4", video.len() as u64), ("notes.txt", 5)] {
            let stat = backend.stat(&Path::new("/tmp/media").join(name)).await.unwrap();
            assert_eq!(stat.size, expected, "{name}: stat size");
            let listed = entries.iter().find(|e| e.name == name).expect(name);
            assert_eq!(listed.size, expected, "{name}: list size");
        }
    }

    /// `ls -l` and `stat` print each entry's link count, 512-byte blocks,
    /// owner, group, and a symlink's target. A host file reports what the
    /// host's `lstat` says, with numeric IDs; a backend with no such facts
    /// reports none, so kaish prints `?` instead of a made-up value.
    #[tokio::test]
    async fn host_entries_report_links_blocks_and_owner_and_synthetic_ones_report_none() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("a.txt"), b"hello\n").unwrap();
        std::fs::hard_link(dir.join("a.txt"), dir.join("b.txt")).unwrap();
        std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
        let meta = std::fs::symlink_metadata(dir.join("a.txt")).unwrap();
        assert_eq!(meta.nlink(), 2, "the fixture's hard link");

        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-host-details").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount(dir.to_str().unwrap(), LocalBackend::new(dir)).await;
        mount_table.mount("/mem", MemoryBackend::new()).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache, PrincipalId::system(), ConfigWrites::Open);

        let owner = Some(AccountId { id: meta.uid(), name: None });
        let group = Some(AccountId { id: meta.gid(), name: None });
        let listed = backend.list(dir).await.unwrap();
        let from_list = listed.iter().find(|e| e.name == "a.txt").expect("a.txt is listed");
        for (how, entry) in [("stat", &backend.stat(&dir.join("a.txt")).await.unwrap()), ("list", from_list)] {
            assert_eq!(entry.links, Some(2), "{how}: the host's link count");
            assert_eq!(entry.blocks, Some(meta.blocks()), "{how}: the host's 512-byte blocks");
            assert_eq!(entry.owner, owner, "{how}: the host's uid");
            assert_eq!(entry.group, group, "{how}: the host's gid");
            assert_eq!(entry.symlink_target, None, "{how}: a file has no target");
        }
        let link_from_list = listed.iter().find(|e| e.name == "link").expect("link is listed");
        for (how, entry) in [("lstat", &backend.lstat(&dir.join("link")).await.unwrap()), ("list", link_from_list)] {
            assert!(entry.is_symlink(), "{how}: {entry:?}");
            assert_eq!(entry.symlink_target.as_deref(), Some(Path::new("a.txt")), "{how}: the link's own target");
        }
        assert_eq!(backend.stat(&dir.join("link")).await.unwrap().symlink_target, None, "stat follows the link");

        backend.write(Path::new("/mem/m.txt"), b"hello\n", WriteMode::Overwrite).await.unwrap();
        backend.mkdir(Path::new("/mem/d")).await.unwrap();
        let listed = backend.list(Path::new("/mem")).await.unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");
        for entry in listed.iter().chain([&backend.stat(Path::new("/mem/m.txt")).await.unwrap()]) {
            assert_eq!(
                (entry.links, entry.blocks, &entry.owner, &entry.group),
                (None, None, &None, &None),
                "{}: a memory backend has no links, blocks, or owner to report",
                entry.name
            );
        }
    }

    /// A backend whose block store persists to a real database, with files
    /// placed straight on the mount so no write has touched the cache.
    async fn backend_with_files(
        files: &[(&str, &str)],
    ) -> (MountBackend, Arc<parking_lot::Mutex<KernelDb>>, kaijutsu_types::ContextId, PrincipalId) {
        let db = test_kernel_db();
        let ws = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let blocks = crate::block_store::shared_block_store_with_db(db.clone(), ws, PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-read-event").await);
        let sid = kaijutsu_types::SessionId::new();
        let context = kaijutsu_types::ContextId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, context);
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;
        for (path, text) in files {
            mount_table.write_all(Path::new(path), text.as_bytes()).await.unwrap();
        }
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), db.clone()));
        let performer = PrincipalId::new();
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer, reviewer: None, context, session: sid },
            session_contexts,
        ));
        (MountBackend::new(mount_table, docs, file_cache, performer, ConfigWrites::Open), db, context, performer)
    }

    /// Reading files does not make them kernel state: no document row appears,
    /// and each read says so once in telemetry.
    #[tokio::test(flavor = "current_thread")]
    async fn shell_reads_mint_no_documents_and_each_emits_one_read_event() {
        let names: Vec<String> = (0..5).map(|i| format!("/tmp/f{i}.txt")).collect();
        let files: Vec<(&str, String)> = names.iter().map(|n| (n.as_str(), format!("text of {n}\n"))).collect();
        let borrowed: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
        let (backend, db, context, performer) = backend_with_files(&borrowed).await;
        let before = db.lock().list_documents().unwrap().len();
        let (captured, _guard) = crate::file_read_event::capture::install();

        for (name, text) in &files {
            let bytes = backend.read(Path::new(name), None).await.unwrap();
            assert_eq!(bytes, text.as_bytes());
        }

        assert_eq!(db.lock().list_documents().unwrap().len(), before, "a read must not persist a document");
        let events = captured.events();
        assert_eq!(events.len(), files.len(), "{events:?}");
        let first = &events[0];
        assert_eq!(first["route"], "shell");
        assert_eq!(first["path"], files[0].0);
        assert_eq!(first["size"], files[0].1.len().to_string());
        assert_eq!(first["content_hash"], kaijutsu_cas::ContentHash::from_data(files[0].1.as_bytes()).to_string());
        assert_eq!(first["performer"], performer.to_hex());
        assert_eq!(first["requester"], PrincipalId::system().to_hex());
        assert_eq!(first["context"], context.to_hex());
        assert!(!first.contains_key("range"), "{first:?}");
    }

    /// The event names the context the session has joined now, not the one the
    /// shell was built in.
    #[tokio::test(flavor = "current_thread")]
    async fn a_shell_read_event_carries_the_sessions_current_context() {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-read-context").await);
        let sid = kaijutsu_types::SessionId::new();
        let built_in = kaijutsu_types::ContextId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, built_in);
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;
        mount_table.write_all(Path::new("/tmp/c.txt"), b"x").await.unwrap();
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let performer = PrincipalId::new();
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer, reviewer: None, context: built_in, session: sid },
            session_contexts.clone(),
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache, performer, ConfigWrites::Open);
        let (captured, _guard) = crate::file_read_event::capture::install();

        let switched = kaijutsu_types::ContextId::new();
        session_contexts.insert(sid, switched);
        backend.read(Path::new("/tmp/c.txt"), None).await.unwrap();

        let events = captured.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["context"], switched.to_hex());
    }

    /// A ranged read hashes the window it served and says which window.
    #[tokio::test(flavor = "current_thread")]
    async fn a_ranged_shell_read_hashes_the_served_window_and_records_the_range() {
        let (backend, _db, _context, _performer) = backend_with_files(&[("/tmp/r.txt", "a\nb\nc\nd\n")]).await;
        let (captured, _guard) = crate::file_read_event::capture::install();
        let range = ReadRange { start_line: Some(2), end_line: Some(3), offset: None, limit: None };
        let served = backend.read(Path::new("/tmp/r.txt"), Some(range)).await.unwrap();
        assert_eq!(served, b"b\nc");
        let events = captured.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["size"], "3");
        assert_eq!(events[0]["content_hash"], kaijutsu_cas::ContentHash::from_data(b"b\nc").to_string());
        assert_eq!(events[0]["range"], "lines 2-3");
    }

    /// A buffer with unsaved text shadows disk for a shell read, and reading
    /// it adds no document of its own.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dirty_buffer_reads_back_its_unsaved_text_through_the_shell() {
        let (backend, db, _context, _performer) = backend_with_files(&[("/tmp/d.txt", "disk\n")]).await;
        backend.file_cache.create_or_replace("/tmp/d.txt", "unsaved\n", PrincipalId::system()).await.unwrap();
        backend.file_cache.mark_dirty("/tmp/d.txt").unwrap();
        let documents = db.lock().list_documents().unwrap().len();
        let served = backend.read(Path::new("/tmp/d.txt"), None).await.unwrap();
        assert_eq!(served, b"unsaved\n");
        assert_eq!(db.lock().list_documents().unwrap().len(), documents);
    }

    #[tokio::test]
    async fn test_backend_type() {
        let backend = test_mount_backend().await;
        assert_eq!(backend.backend_type(), "mount");
    }

    /// The reason this whole change exists: a write from the kaish surface and
    /// a read from the MCP surface address one kernel document. We exercise both
    /// directions over a single shared `FileDocumentCache`.
    #[tokio::test]
    async fn kaish_and_mcp_share_one_kernel_document() {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-xsurface").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());

        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache.clone(), PrincipalId::system(), ConfigWrites::Open);

        // kaish surface writes a file...
        backend
            .write(Path::new("/tmp/shared.rs"), b"fn main() {}", WriteMode::Overwrite)
            .await
            .unwrap();

        // ...and the MCP surface (same shared cache) sees it immediately.
        assert_eq!(
            file_cache.try_read_content("/tmp/shared.rs").await.unwrap(),
            "fn main() {}"
        );

        // An edit through the cache (the MCP `edit` path) is visible back
        // through a kaish read — including before any flush to disk.
        file_cache
            .create_or_replace("/tmp/shared.rs", "fn main() { /* edited */ }", PrincipalId::system())
            .await
            .unwrap();
        let via_kaish = backend.read(Path::new("/tmp/shared.rs"), None).await.unwrap();
        assert_eq!(
            String::from_utf8(via_kaish).unwrap(),
            "fn main() { /* edited */ }"
        );

        // Different spellings of the same path resolve to the same document.
        let via_relative_key = backend
            .read(Path::new("/tmp/./shared.rs"), None)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(via_relative_key).unwrap(),
            "fn main() { /* edited */ }"
        );
    }

    /// A shell `mv` over a cached destination serves what was moved onto it.
    ///
    /// The moved file carries the stamp it arrived with — its mtime — which can
    /// sit *below* the stamp of the content it displaced, so the cache's "the
    /// stamp advanced" test cannot see the replacement and would keep serving
    /// the old destination bytes (`docs/issues.md`, "2.2 File Caching").
    #[tokio::test]
    async fn renaming_an_older_file_over_a_cached_destination_serves_the_moved_content() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (backend, _cache) = local_mount_backend(dir).await;
        let src = dir.join("older.txt");
        let dst = dir.join("newer.txt");

        backend.write(&src, b"moved in", WriteMode::Overwrite).await.unwrap();
        set_mtime(&src, std::time::SystemTime::now() - std::time::Duration::from_secs(120));
        backend.write(&dst, b"was here", WriteMode::Overwrite).await.unwrap();
        assert_eq!(backend.read(&dst, None).await.unwrap(), b"was here", "the destination is cached first");

        backend.rename(&src, &dst).await.unwrap();

        assert_eq!(
            backend.read(&dst, None).await.unwrap(),
            b"moved in",
            "the destination must serve what was renamed onto it"
        );
        assert!(
            matches!(backend.read(&src, None).await, Err(BackendError::NotFound(_))),
            "the old name is gone, not a cached copy of the moved file"
        );
    }

    /// The same with the two stamps *equal*: a rename that leaves the
    /// destination's generation exactly where the cache recorded it is
    /// invisible to a `>` comparison, and must still serve the moved bytes.
    #[tokio::test]
    async fn renaming_over_a_cached_destination_at_the_same_stamp_serves_the_moved_content() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (backend, _cache) = local_mount_backend(dir).await;
        let src = dir.join("source.txt");
        let dst = dir.join("destination.txt");

        backend.write(&src, b"moved in", WriteMode::Overwrite).await.unwrap();
        backend.write(&dst, b"was here", WriteMode::Overwrite).await.unwrap();
        assert_eq!(backend.read(&dst, None).await.unwrap(), b"was here", "the destination is cached first");
        let dst_stamp = std::fs::metadata(&dst).unwrap().modified().unwrap();
        set_mtime(&src, dst_stamp);

        backend.rename(&src, &dst).await.unwrap();

        assert_eq!(
            backend.read(&dst, None).await.unwrap(),
            b"moved in",
            "an unchanged stamp is still a replaced file"
        );
    }

    /// A destination holding unsaved work keeps it. The moved content is what
    /// disk holds; the buffer is not on disk, and the W12 `:w` guard — not a
    /// rename in another surface — owns the decision to overwrite it.
    #[tokio::test]
    async fn renaming_over_a_dirty_destination_keeps_its_unsaved_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (backend, cache) = local_mount_backend(dir).await;
        let src = dir.join("source.txt");
        let dst = dir.join("destination.txt");

        backend.write(&src, b"moved in", WriteMode::Overwrite).await.unwrap();
        backend.write(&dst, b"was here", WriteMode::Overwrite).await.unwrap();
        assert_eq!(backend.read(&dst, None).await.unwrap(), b"was here", "the destination is cached first");
        let key = cache_key(&dst);
        cache
            .create_or_replace(&key, "unsaved edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty(&key).unwrap();

        backend.rename(&src, &dst).await.unwrap();

        assert_eq!(
            backend.read(&dst, None).await.unwrap(),
            b"unsaved edit",
            "a rename must never re-read an unsaved buffer away"
        );
    }

    /// A clean destination an editor session pins: the rename must not drop the
    /// entry (the pin protects it), and the read that follows still serves the
    /// moved content — the entry reloads in place rather than being evicted.
    #[tokio::test]
    async fn renaming_over_a_pinned_destination_keeps_the_pin_and_serves_the_moved_content() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (backend, cache) = local_mount_backend(dir).await;
        let src = dir.join("source.txt");
        let dst = dir.join("destination.txt");

        backend.write(&src, b"moved in", WriteMode::Overwrite).await.unwrap();
        backend.write(&dst, b"was here", WriteMode::Overwrite).await.unwrap();
        assert_eq!(backend.read(&dst, None).await.unwrap(), b"was here", "the destination is cached first");
        let key = cache_key(&dst);
        cache.pin(&key, 7).unwrap();

        backend.rename(&src, &dst).await.unwrap();

        assert_eq!(
            backend.read(&dst, None).await.unwrap(),
            b"moved in",
            "a pinned destination still serves what was renamed onto it"
        );
        let refusal = cache.invalidate(&key).expect_err("the session still holds the pin");
        assert!(refusal.contains(&key), "the refusal names the path: {refusal}");
    }

    /// On a host mount, `stat` follows a link to a directory and a recursive
    /// remove of the link removes the link alone: the target's files stay.
    #[tokio::test]
    async fn host_symlink_to_a_directory_stats_as_one_and_removes_as_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/kept.txt"), b"kept").unwrap();
        std::os::unix::fs::symlink("real", dir.join("relative")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("absolute")).unwrap();

        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-host-link").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount(dir.to_str().unwrap(), LocalBackend::new(dir)).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache, PrincipalId::system(), ConfigWrites::Open);

        for link in ["relative", "absolute"] {
            let link = dir.join(link);
            assert!(backend.stat(&link).await.unwrap().is_dir(), "{}: stat follows", link.display());
            assert!(backend.lstat(&link).await.unwrap().is_symlink(), "{}: lstat keeps the link", link.display());
            backend.remove(&link, true).await.unwrap();
            assert!(std::fs::symlink_metadata(&link).is_err(), "{}: the link is removed", link.display());
            assert_eq!(std::fs::read(dir.join("real/kept.txt")).unwrap(), b"kept", "{}: the target's file stays", link.display());
        }
    }

    /// Read-only / OS mounts pass through the VFS and never touch the document
    /// cache: reads work, writes are rejected cleanly, and a rejected write
    /// must NOT leave a phantom edit that a later read would serve.
    #[tokio::test]
    async fn readonly_mount_passes_through_and_does_not_poison() {
        // tempfile: unique + RAII-cleaned (no leaked `/tmp` dir across runs, and
        // no cross-process collision on a pid-named dir). Held to end of scope.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("ro.txt"), b"on-disk").unwrap();

        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-ro").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());

        let mount_table = Arc::new(MountTable::new());
        mount_table
            .mount(dir.to_str().unwrap(), LocalBackend::read_only(dir))
            .await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache, PrincipalId::system(), ConfigWrites::Open);

        let file = dir.join("ro.txt");

        // Read passes through.
        assert_eq!(backend.read(&file, None).await.unwrap(), b"on-disk");

        // Write is rejected (read-only) — the exact error variant depends on the
        // backend, but it must fail.
        let w = backend
            .write(&file, b"tampered", WriteMode::Overwrite)
            .await;
        assert!(w.is_err(), "write to a read-only mount must fail");

        // And the rejected write must not have poisoned anything: a fresh read
        // still returns the on-disk content, not the phantom edit.
        assert_eq!(backend.read(&file, None).await.unwrap(), b"on-disk");
    }

    /// `new_read_only` is the structural read-only *mode* (for the toolie's
    /// `ShellPolicy::ReadOnly`): it refuses every mutation regardless of whether the
    /// underlying mount is writable, while reads — including kernel-owned text —
    /// still pass through. This is the gate that lets the toolie inspect a
    /// live, *writable* project tree without a write path. Distinct from
    /// `readonly_mount_passes_through_and_does_not_poison`, which exercises a
    /// per-mount read-only *backend* under a writable MountBackend.
    #[tokio::test]
    async fn read_only_mode_refuses_writes_over_a_writable_mount() {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-ro-mode").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());

        // A genuinely writable mount — the read-only behaviour must come from
        // the backend mode, NOT from the mount being read-only.
        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));

        // Seed a file through a writable backend sharing the same cache/mount.
        let writable = MountBackend::new(mount_table.clone(), docs.clone(), file_cache.clone(), PrincipalId::system(), ConfigWrites::Open);
        writable
            .write(Path::new("/tmp/seed.txt"), b"seeded", WriteMode::Overwrite)
            .await
            .unwrap();

        // The read-only backend over the SAME (writable) mount table.
        let ro = MountBackend::new_read_only(mount_table, docs, file_cache, PrincipalId::system());
        assert!(ro.read_only(), "read_only() must report the mode");

        // Reads pass through (kernel-owned text included).
        assert_eq!(ro.read(Path::new("/tmp/seed.txt"), None).await.unwrap(), b"seeded");
        assert!(ro.list(Path::new("/tmp")).await.is_ok(), "listing is a read");

        // Every mutation is refused with PermissionDenied — by construction,
        // before reaching the (writable) mount.
        let w = ro.write(Path::new("/tmp/new.txt"), b"x", WriteMode::Overwrite).await;
        assert!(matches!(w, Err(BackendError::PermissionDenied(_))), "write: {w:?}");
        let a = ro.append(Path::new("/tmp/seed.txt"), b"x").await;
        assert!(matches!(a, Err(BackendError::PermissionDenied(_))), "append: {a:?}");
        let m = ro.mkdir(Path::new("/tmp/d")).await;
        assert!(matches!(m, Err(BackendError::PermissionDenied(_))), "mkdir: {m:?}");
        let r = ro.remove(Path::new("/tmp/seed.txt"), false).await;
        assert!(matches!(r, Err(BackendError::PermissionDenied(_))), "remove: {r:?}");
        let mv = ro.rename(Path::new("/tmp/seed.txt"), Path::new("/tmp/moved.txt")).await;
        assert!(matches!(mv, Err(BackendError::PermissionDenied(_))), "rename: {mv:?}");

        // The refused mutations changed nothing.
        assert_eq!(ro.read(Path::new("/tmp/seed.txt"), None).await.unwrap(), b"seeded");
    }

    #[tokio::test]
    async fn test_append() {
        let backend = test_mount_backend().await;

        backend
            .write(Path::new("/tmp/append.txt"), b"hello", WriteMode::Overwrite)
            .await
            .unwrap();

        backend
            .append(Path::new("/tmp/append.txt"), b" world")
            .await
            .unwrap();

        let data = backend
            .read(Path::new("/tmp/append.txt"), None)
            .await
            .unwrap();
        assert_eq!(data, b"hello world");
    }

    /// Regression: a Backend error during `append`'s pre-read must NOT wipe the
    /// file by appending `suffix` onto "" and overwriting. Mapping a real backend
    /// failure to an empty string with `read_content(...).unwrap_or_default()`
    /// would truncate the file to just the appended suffix.
    ///
    /// This test MUST FAIL on code that uses `unwrap_or_default()` on the read
    /// (or any variant that silently falls back to empty on a Backend error).
    #[tokio::test]
    async fn append_backend_error_does_not_wipe_file() {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-append-nowipe").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());

        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table, docs, file_cache.clone(), PrincipalId::system(), ConfigWrites::Open);

        // Write the initial file content through the backend.
        backend
            .write(Path::new("/tmp/nowipe.txt"), b"keep me", WriteMode::Overwrite)
            .await
            .unwrap();

        // Verify the file is readable before we induce the fault.
        assert_eq!(
            backend.read(Path::new("/tmp/nowipe.txt"), None).await.unwrap(),
            b"keep me"
        );

        // Destroy the kernel document from the block store to simulate a Backend
        // error on the next read — the in-memory cache entry still points to
        // the now-gone context_id.
        let ctx_id = crate::file_tools::cache::file_context_id("/tmp/nowipe.txt");
        file_cache
            .block_store()
            .delete_document(ctx_id)
            .expect("setup: delete_document must succeed");

        // Append must FAIL (Backend error) rather than wipe the file.
        let result = backend.append(Path::new("/tmp/nowipe.txt"), b" suffix").await;
        assert!(
            result.is_err(),
            "append over a broken block store must fail, not silently wipe the file"
        );

        // The underlying VFS file must still contain the original content.
        // A wiping append would leave only " suffix".
        let raw = backend
            .mount_table
            .read_all(Path::new("/tmp/nowipe.txt"))
            .await
            .unwrap();
        assert_eq!(
            raw, b"keep me",
            "file must not be wiped by a failed append: got {:?}",
            String::from_utf8_lossy(&raw)
        );
    }

    /// Regression: a Backend error during `read` must return `Err`, NOT fall
    /// through to serve stale on-disk bytes. A blanket `if let Ok(text) =
    /// read_content(...)` would silently serve disk content when the block
    /// store was broken.
    ///
    /// This test MUST FAIL on code that uses `if let Ok(text) = read_content`
    /// (or any pattern that falls through on ALL errors, not just NotCached).
    #[tokio::test]
    async fn read_backend_error_does_not_serve_stale_disk_bytes() {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = Arc::new(KaijutsuKernel::new_ephemeral("test-read-nostalefallback").await);
        let sid = kaijutsu_types::SessionId::new();
        let session_contexts = crate::runtime::context_engine::session_context_map();
        session_contexts.insert(sid, kaijutsu_types::ContextId::new());

        let mount_table = Arc::new(MountTable::new());
        mount_table.mount("/tmp", MemoryBackend::new()).await;
        let file_cache = Arc::new(FileDocumentCache::new(blocks.clone(), mount_table.clone(), test_kernel_db()));
        let docs = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel,
            crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: crate::runtime::context_engine::SessionContextExt::current(&session_contexts, &sid).expect("fixture context"), session: sid }, session_contexts,
        ));
        let backend = MountBackend::new(mount_table.clone(), docs, file_cache.clone(), PrincipalId::system(), ConfigWrites::Open);

        // Write the file through the backend so it's in the document cache AND on disk.
        backend
            .write(Path::new("/tmp/stale.txt"), b"doc-content", WriteMode::Overwrite)
            .await
            .unwrap();

        // Destroy the kernel document to force a Backend error on next read.
        let ctx_id = crate::file_tools::cache::file_context_id("/tmp/stale.txt");
        file_cache
            .block_store()
            .delete_document(ctx_id)
            .expect("setup: delete_document must succeed");

        // A Backend error must return Err, never fall through to the stale
        // "doc-content" on disk.
        let result = backend.read(Path::new("/tmp/stale.txt"), None).await;
        assert!(
            result.is_err(),
            "read must return Err on a Backend error, not serve stale disk bytes"
        );
    }

    // ── compute_patch_op × multibyte content (byte-vs-char offset regression) ──
    //
    // This file's `patch()` is the only caller of `compute_patch_op` and
    // `check_byte_boundary`. `compute_patch_op` is pure (no storage),
    // so these call it directly; the batch-atomicity property below can only
    // be observed through `backend.patch()`.

    #[test]
    fn test_line_to_byte_offset() {
        let content = "line 1\nline 2\nline 3";

        assert_eq!(line_to_byte_offset(content, 1), 0);
        assert_eq!(line_to_byte_offset(content, 2), 7); // "line 1\n" = 7 bytes
        assert_eq!(line_to_byte_offset(content, 3), 14); // "line 1\nline 2\n" = 14 bytes
    }

    #[test]
    fn test_line_range() {
        let content = "line 1\nline 2\nline 3";

        assert_eq!(line_range(content, 1), (0, 7)); // "line 1\n"
        assert_eq!(line_range(content, 2), (7, 14)); // "line 2\n"
        assert_eq!(line_range(content, 3), (14, 20)); // "line 3" (no trailing newline)
    }

    #[test]
    fn patch_insert_line_after_multibyte_line() {
        let content = "改善 → done\nsecond";

        // 1-indexed: line 2 = before "second". `compute_patch_op` stays in
        // the byte domain throughout, so this pins the correct line-split
        // result rather than a char/byte mismatch landing in the wrong place.
        let result = compute_patch_op(
            &PatchOp::InsertLine {
                line: 2,
                content: "INSERTED".into(),
            },
            content,
        )
        .expect("insert line after a multibyte line must succeed");
        assert_eq!(result, "改善 → done\nINSERTED\nsecond");
    }

    #[test]
    fn patch_delete_line_with_multibyte_before() {
        let content = "改善 → done\nDELETE ME\nkeep";

        let result = compute_patch_op(
            &PatchOp::DeleteLine {
                line: 2,
                expected: Some("DELETE ME".into()),
            },
            content,
        )
        .expect("delete line after a multibyte line must not trip bounds");
        assert_eq!(result, "改善 → done\nkeep");
    }

    #[test]
    fn patch_replace_line_with_multibyte_before() {
        let content = "→ arrows ✅\nold\ntail";

        let result = compute_patch_op(
            &PatchOp::ReplaceLine {
                line: 2,
                content: "new".into(),
                expected: Some("old".into()),
            },
            content,
        )
        .expect("replace line after a multibyte line must succeed");
        assert_eq!(result, "→ arrows ✅\nnew\ntail");
    }

    /// Pins the byte-offset ruling for the positional ops: `PatchOp::Replace`'s
    /// wire `offset`/`len` are BYTES (kaish-types contract; the CAS check
    /// byte-slices). `compute_patch_op` stays in that byte domain end to end
    /// — the char projection only happens once `patch()` commits the whole
    /// batch's result.
    #[test]
    fn patch_byte_replace_with_multibyte_before() {
        let content = "改善X";

        // Bytes 6..7 = "X" (改善 = 6 bytes); chars 2..3 — pins that the byte
        // offset itself, not a char projection, is what's checked and used.
        let result = compute_patch_op(
            &PatchOp::Replace {
                offset: 6,
                len: 1,
                content: "Y".into(),
                expected: Some("X".into()),
            },
            content,
        )
        .expect("byte-offset replace after multibyte prefix must succeed");
        assert_eq!(result, "改善Y");
    }

    /// A wire byte offset that lands MID-CHAR is a loud error, not a panic —
    /// `check_byte_boundary` rejects it before the mirror ops
    /// (`insert_str`/`replace_range`) ever see it, since those panic rather
    /// than error on a non-boundary index.
    #[test]
    fn patch_byte_offset_mid_char_fails_loud() {
        let content = "改善";

        let err = compute_patch_op(
            &PatchOp::Replace {
                offset: 1,
                len: 1,
                content: "z".into(),
                expected: None,
            },
            content,
        )
        .expect_err("mid-char byte offset must be rejected");
        assert!(
            err.to_string().contains("char boundary"),
            "error should name the boundary problem: {err}"
        );
    }

    // ── batch atomicity + boundary safety through the real `patch()` path ──
    //
    // `patch()` computes every op in a batch against an in-memory `String`
    // via `compute_patch_op` (pure, no storage) and commits once, only after
    // the whole batch has succeeded: a CAS failure on op N must not leave ops
    // 1..N-1 durably applied.

    #[tokio::test]
    async fn patch_batch_cas_failure_leaves_content_untouched() {
        let backend = test_mount_backend().await;
        let path = Path::new("/tmp/atomic.txt");
        backend
            .write(path, b"abcdef", WriteMode::Overwrite)
            .await
            .unwrap();

        // op1 would succeed alone (its CAS matches "abc"). op2's `expected`
        // does not match what op1 actually produces at that offset ("def",
        // not "MISMATCH") — the whole batch must fail, and op1 must not have
        // been left applied.
        let ops = vec![
            PatchOp::Replace {
                offset: 0,
                len: 3,
                content: "XXX".into(),
                expected: Some("abc".into()),
            },
            PatchOp::Replace {
                offset: 3,
                len: 3,
                content: "YYY".into(),
                expected: Some("MISMATCH".into()),
            },
        ];

        let err = backend
            .patch(path, &ops)
            .await
            .expect_err("mid-batch CAS mismatch must fail the whole patch");
        assert!(
            matches!(err, BackendError::Conflict(_)),
            "expected a Conflict error, got {err:?}"
        );

        let content = backend.read(path, None).await.unwrap();
        assert_eq!(
            content, b"abcdef",
            "a failed batch must leave the file byte-identical — op1 must not have landed"
        );
    }

    #[tokio::test]
    async fn patch_successful_multi_op_batch_uses_progressive_offsets() {
        let backend = test_mount_backend().await;
        let path = Path::new("/tmp/progressive.txt");
        backend
            .write(path, b"abcdefghij", WriteMode::Overwrite)
            .await
            .unwrap();

        // op2 and op3's offsets are against the content AFTER the prior op,
        // not the original.
        //   "abcdefghij"
        // → "XYZdefghij"      (op1: replace [0..3) "abc" -> "XYZ")
        // → "XYZ123defghij"   (op2: insert "123" at byte 3)
        // → "XYZ123ghij"      (op3: delete [6..9) "def")
        let ops = vec![
            PatchOp::Replace {
                offset: 0,
                len: 3,
                content: "XYZ".into(),
                expected: Some("abc".into()),
            },
            PatchOp::Insert {
                offset: 3,
                content: "123".into(),
            },
            PatchOp::Delete {
                offset: 6,
                len: 3,
                expected: Some("def".into()),
            },
        ];

        backend
            .patch(path, &ops)
            .await
            .expect("a fully valid multi-op batch must apply every op");

        let content = backend.read(path, None).await.unwrap();
        assert_eq!(content, b"XYZ123ghij");
    }

    #[tokio::test]
    async fn patch_multibyte_multi_op_batch_char_vs_byte_splice() {
        let backend = test_mount_backend().await;
        let path = Path::new("/tmp/multibyte-batch.txt");
        let original = "改善 → done";
        backend
            .write(path, original.as_bytes(), WriteMode::Overwrite)
            .await
            .unwrap();

        // op1 replaces the arrow (multibyte) itself; op2's offset is
        // computed against the content AFTER op1, not the original.
        let arrow_offset = original.find('→').unwrap();
        let arrow_len = '→'.len_utf8();
        let after_op1 = {
            let mut s = original.to_string();
            s.replace_range(arrow_offset..arrow_offset + arrow_len, "=>");
            s
        };
        let append_offset = after_op1.len();

        let ops = vec![
            PatchOp::Replace {
                offset: arrow_offset,
                len: arrow_len,
                content: "=>".into(),
                expected: Some("→".into()),
            },
            PatchOp::Insert {
                offset: append_offset,
                content: " 改善".into(),
            },
        ];

        backend
            .patch(path, &ops)
            .await
            .expect("multibyte multi-op batch must apply cleanly");

        let expected = format!("{} 改善", after_op1);
        let content = backend.read(path, None).await.unwrap();
        assert_eq!(content, expected.as_bytes());
    }

    /// A patch op with a byte offset inside a multi-byte char must return a
    /// typed error through the real `patch()` path, never panic — the live
    /// counterpart to `patch_byte_offset_mid_char_fails_loud` above, which
    /// pins the same property on the pure `compute_patch_op`.
    #[tokio::test]
    async fn patch_mid_char_byte_offset_errors_not_panics() {
        let backend = test_mount_backend().await;
        let path = Path::new("/tmp/mid-char.txt");
        backend
            .write(path, "改善".as_bytes(), WriteMode::Overwrite)
            .await
            .unwrap();

        let ops = vec![PatchOp::Replace {
            offset: 1,
            len: 1,
            content: "z".into(),
            expected: None,
        }];
        let err = backend
            .patch(path, &ops)
            .await
            .expect_err("a byte offset inside a multi-byte char must error, not panic");
        assert!(
            err.to_string().contains("char boundary"),
            "expected a boundary error, got {err}"
        );

        // The file must be untouched — the boundary check runs before any
        // commit.
        let content = backend.read(path, None).await.unwrap();
        assert_eq!(content, "改善".as_bytes());
    }
}
