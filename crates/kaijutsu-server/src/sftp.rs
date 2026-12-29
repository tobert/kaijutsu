//! SFTP adapter over the kernel VFS.
//!
//! Bridges `russh_sftp::server::Handler` onto the kernel's [`VfsOps`] mount
//! tree over SSH. Unlike Cap'n Proto RPC (`!Send` on a `LocalSet`), SFTP
//! handler futures are `Send` and run sequentially per session on the ambient
//! tokio runtime, so `handles` needs no interior mutability.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use kaijutsu_kernel::kernel_db::{ArtifactReader, CasHashAuth, CasRead, CasReadRoute, CasReadStop, KernelDb};
use kaijutsu_kernel::{
    DirEntry, FileAttr, FileType, SetAttr, StatFs, VfsError, VfsOps,
};
use kaijutsu_types::PrincipalId;

use russh_sftp::extensions::{
    self, FsyncExtension, HardlinkExtension, Statvfs, StatvfsExtension,
};
use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File, FileAttributes, Handle, Name, OpenFlags, Packet, Status,
    StatusCode, Version,
};
use russh_sftp::server::{Handler, StatusReply};

/// `posix-rename@openssh.com` is the OpenSSH extension sshfs uses for an
/// overwrite-on-exists rename; russh-sftp has no constant for it.
const POSIX_RENAME: &str = "posix-rename@openssh.com";

/// Cap on a single `READ`'s byte count, so a client can't ask us to allocate
/// (and frame) an unbounded buffer. 256 KiB matches common SFTP read windows.
const MAX_READ_LEN: u32 = 256 * 1024;

/// Symlink-follow hop limit for `STAT` (loop protection).
const MAX_SYMLINK_HOPS: usize = 16;

/// Directory entries returned per `READDIR` reply. Bounds the `Name` packet size
/// (a single all-entries reply would exceed the SSH channel max packet for a
/// large directory and disconnect the client) and the per-call `getattr` cost.
const READDIR_CHUNK: usize = 64;

/// Cap on simultaneously-open handles per session.
const MAX_OPEN_HANDLES: usize = 1024;

/// Wire payload of `posix-rename@openssh.com`: two SSH strings, same layout as
/// [`HardlinkExtension`]. Defined locally because russh-sftp ships no struct for
/// this extension.
#[derive(serde::Deserialize)]
struct PosixRenameExtension {
    oldpath: String,
    newpath: String,
}

/// An open file handle with access mode and open-time `generation` for TOCTOU checks.
struct OpenFile {
    path: PathBuf,
    /// Whether this handle permits reads (gates `read`).
    read: bool,
    /// Whether this handle was opened for writing (gates `write`/`fsetstat`).
    write: bool,
    /// APPEND mode: every write is forced to the current end-of-file, ignoring
    /// the client-supplied offset (SFTPv3 `SSH_FXF_APPEND`).
    append: bool,
    /// Content `generation` last observed through this handle — the TOCTOU
    /// re-verify anchor, captured at open and refreshed after each write.
    generation: u64,
}

/// An open directory handle emitted in bounded chunks so a large directory does
/// not exceed the SSH channel max-packet limit (`DirEntry` cached; attrs fetched per chunk).
struct OpenDir {
    path: PathBuf,
    entries: Vec<DirEntry>,
    cursor: usize,
    /// Synthetic `.`/`..` are emitted once, in the first chunk (sshfs expects
    /// them even when the backend's `readdir` omits them).
    dots_sent: bool,
}

enum HandleEntry {
    File(OpenFile),
    Dir(OpenDir),
}

/// Per-connection SFTP session bound to the authenticated principal.
pub struct SftpSession {
    principal: PrincipalId,
    /// Opaque per-session id for trace correlation.
    session_id: String,
    /// The mount table as this connection's principal sees it: `/config`
    /// writes meet its reach (`kaijutsu_kernel::vfs::ScopedVfs`).
    vfs: Arc<dyn VfsOps>,
    /// Decides and records each open of a stored object under `/v/cas`.
    kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    /// Live verified `OwnerUserKey` standing check (re-reads `auth.db`).
    is_owner_key: Arc<dyn Fn() -> bool + Send + Sync>,
    handles: HashMap<String, HandleEntry>,
    next_handle: u64,
}

impl SftpSession {
    pub fn new(principal: PrincipalId, vfs: Arc<dyn VfsOps>, kernel_db: Arc<parking_lot::Mutex<KernelDb>>) -> Self {
        Self::with_owner_key_check(principal, vfs, kernel_db, Arc::new(|| false))
    }

    pub fn with_owner_key_check(
        principal: PrincipalId,
        vfs: Arc<dyn VfsOps>,
        kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
        is_owner_key: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            principal,
            session_id: uuid::Uuid::now_v7().to_string(),
            vfs,
            kernel_db,
            is_owner_key,
            handles: HashMap::new(),
            next_handle: 0,
        }
    }

    fn artifact_reader(&self) -> ArtifactReader {
        ArtifactReader {
            requester: self.principal,
            performer: self.principal,
            context: None,
            owner_user_key: (self.is_owner_key)(),
        }
    }

    /// Decide and record a read of the stored object at `path`, if it names
    /// one, by this session's principal (`docs/operating.md`, "Stored
    /// objects"). SFTP names no context. Each open is one read.
    fn admit_cas_read(&self, path: &Path) -> Result<(), StatusReply> {
        let Some(hash) = kaijutsu_kernel::vfs::cas_object_at(path) else { return Ok(()) };
        let hash = hash.to_string();
        let reader = self.artifact_reader();
        let read = CasRead {
            requester: reader.requester,
            performer: reader.performer,
            context: None,
            hash: Some(&hash),
            route: CasReadRoute::Sftp,
            owner_user_key: reader.owner_user_key,
        };
        self.kernel_db.lock().cas_read_allowed(&read).map_err(|stop| match stop {
            CasReadStop::Refused(why) => StatusReply::new(StatusCode::PermissionDenied).with_message(why),
            CasReadStop::NotFound(why) => StatusReply::new(StatusCode::NoSuchFile).with_message(why),
            CasReadStop::Unrecorded(why) => StatusReply::new(StatusCode::Failure).with_message(why),
        })
    }

    /// Non-recording authorization check for `stat`/`lstat`/`fstat`/`readdir`/`read`
    /// on `/v/cas` paths. Maps `ArtifactDenied` opaquely to `NoSuchFile` and
    /// `ReadsCasOff` to `PermissionDenied`. Fails closed on DB error.
    fn require_cas_path_readable(&self, path: &Path) -> Result<(), StatusReply> {
        let Some(hash) = kaijutsu_kernel::vfs::cas_object_at(path) else { return Ok(()) };
        let reader = self.artifact_reader();
        match self.kernel_db.lock().authorize_cas_hash(hash.as_str(), &reader) {
            Ok(CasHashAuth::Allowed) => Ok(()),
            Ok(CasHashAuth::ReadsCasOff) => Err(
                StatusReply::new(StatusCode::PermissionDenied)
                    .with_message("stored object reads are disabled for this character"),
            ),
            Ok(CasHashAuth::ArtifactDenied) => Err(
                StatusReply::new(StatusCode::NoSuchFile).with_message("no such file"),
            ),
            Err(e) => Err(
                StatusReply::new(StatusCode::Failure)
                    .with_message(format!("artifact authorization failed: {e}")),
            ),
        }
    }

    fn can_read_cas_path(&self, path: &Path) -> Result<bool, StatusReply> {
        let Some(hash) = kaijutsu_kernel::vfs::cas_object_at(path) else { return Ok(true) };
        let reader = self.artifact_reader();
        self.kernel_db
            .lock()
            .can_read_cas_hash(hash.as_str(), &reader)
            .map_err(|e| StatusReply::new(StatusCode::Failure).with_message(format!("artifact authorization failed: {e}")))
    }

    /// Fail loud if this session is at its open-handle ceiling, so a client
    /// that opens without closing can't exhaust memory.
    fn handle_capacity_denied(&self) -> Option<StatusReply> {
        if self.handles.len() >= MAX_OPEN_HANDLES {
            Some(StatusReply::new(StatusCode::Failure).with_message("too many open handles"))
        } else {
            None
        }
    }

    /// Allocate a fresh opaque handle string for an open file/dir.
    fn alloc_handle(&mut self, entry: HandleEntry) -> String {
        let id = self.next_handle;
        self.next_handle += 1;
        let key = format!("h{id}");
        self.handles.insert(key.clone(), entry);
        key
    }

    /// Follow symlinks (`STAT` semantics, bounded by [`MAX_SYMLINK_HOPS`]);
    /// checks `/v/cas` authorization on EVERY hop so a symlink pointing to a
    /// private artifact digest cannot bypass `stat`.
    async fn getattr_following(&self, path: &Path) -> Result<FileAttr, StatusReply> {
        let mut cur = path.to_path_buf();
        for _ in 0..MAX_SYMLINK_HOPS {
            self.require_cas_path_readable(&cur)?;
            let attr = self.vfs.getattr(&cur).await.map_err(reply)?;
            if !attr.is_symlink() {
                return Ok(attr);
            }
            let target = self.vfs.readlink(&cur).await.map_err(reply)?;
            cur = if target.is_absolute() {
                canonicalize(&target.to_string_lossy())
            } else {
                // A relative target resolves against the link's parent.
                let parent = cur.parent().unwrap_or(Path::new("/"));
                canonicalize(&parent.join(&target).to_string_lossy())
            };
        }
        Err(reply(VfsError::TooManySymlinks))
    }
}

/// Lexical path normalization to `/` for routing into `MountTable`.
/// Authoritative symlink/escape enforcement lives in each backend's `resolve`.
fn canonicalize(raw: &str) -> PathBuf {
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c.to_os_string()),
        }
    }
    let mut p = PathBuf::from("/");
    for c in out {
        p.push(c);
    }
    p
}

/// Map a [`VfsError`] to an SFTPv3 [`StatusCode`]; `Eof` is returned at read call sites.
fn status_for(err: &VfsError) -> StatusCode {
    match err {
        VfsError::NotFound(_) | VfsError::NoMountPoint(_) => StatusCode::NoSuchFile,
        VfsError::PermissionDenied(_)
        | VfsError::ReadOnly
        | VfsError::ReadOnlyMount(_)
        | VfsError::ConfigReadOnly(_)
        | VfsError::PathEscapesRoot(_) => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

/// Build a fail-loud [`StatusReply`] carrying the VFS error text, so a client
/// (and our logs) see *why* an op failed rather than a bare code.
fn reply(err: VfsError) -> StatusReply {
    status_for(&err).with_message(err.to_string())
}

/// Extract the permission bits (low 12) an attr packet carries, or `default`.
/// The wire `permissions` field also encodes the file-type mode bits, so it is
/// masked before use as a create/mkdir mode.
fn perm_from_attrs(attrs: &FileAttributes, default: u32) -> u32 {
    attrs.permissions.map(|p| p & 0o7777).unwrap_or(default)
}

/// Translate a wire [`FileAttributes`] into a kernel [`SetAttr`]. Times arrive
/// as `u32` Unix seconds; `permissions` is masked to the permission bits.
fn set_attr_from(attrs: &FileAttributes) -> SetAttr {
    let mut set = SetAttr::new();
    set.size = attrs.size;
    set.perm = attrs.permissions.map(|p| p & 0o7777);
    set.uid = attrs.uid;
    set.gid = attrs.gid;
    set.atime = attrs
        .atime
        .map(|t| UNIX_EPOCH + Duration::from_secs(t as u64));
    set.mtime = attrs
        .mtime
        .map(|t| UNIX_EPOCH + Duration::from_secs(t as u64));
    set
}

/// Seconds since the Unix epoch, saturating — SFTPv3 attrs carry a `u32` time.
fn unix_secs(t: SystemTime) -> u32 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// Convert kernel [`FileAttr`] into the wire [`FileAttributes`], encoding the
/// file *type* into the Unix mode bits alongside the permission bits (clients
/// read `S_IFDIR`/`S_IFLNK`/`S_IFREG` to render `ls -l` type columns).
fn to_attributes(attr: &FileAttr) -> FileAttributes {
    let mut fa = FileAttributes::empty();
    fa.size = Some(attr.size);
    fa.uid = attr.uid;
    fa.gid = attr.gid;
    fa.permissions = Some(attr.perm);
    match attr.kind {
        FileType::File => fa.set_regular(true),
        FileType::Directory => fa.set_dir(true),
        FileType::Symlink => fa.set_symlink(true),
    }
    fa.atime = attr.atime.map(unix_secs);
    fa.mtime = Some(unix_secs(attr.mtime));
    fa
}

/// Build a directory listing `File` (name + `ls -l` longname) from a kernel
/// [`DirEntry`] and its [`FileAttr`].
fn dir_file(entry: &DirEntry, attr: &FileAttr) -> File {
    File::new(entry.name.clone(), to_attributes(attr))
}

impl Handler for SftpSession {
    type Error = StatusReply;

    fn unimplemented(&self) -> Self::Error {
        StatusReply::new(StatusCode::OpUnsupported)
    }

    #[tracing::instrument(
        name = "sftp.init",
        level = "info",
        skip_all,
        fields(sftp.session = %self.session_id, sftp.user = %self.principal.short())
    )]
    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        // Advertise the OpenSSH extensions stock clients depend on. sshfs in
        // particular *refuses to write* without `statvfs@openssh.com` and uses
        // `posix-rename@openssh.com` for atomic overwrite-renames.
        let mut ext = HashMap::new();
        ext.insert(extensions::STATVFS.to_string(), "2".to_string());
        ext.insert(POSIX_RENAME.to_string(), "1".to_string());
        ext.insert(extensions::HARDLINK.to_string(), "1".to_string());
        ext.insert(extensions::FSYNC.to_string(), "1".to_string());
        Ok(Version {
            version: russh_sftp::protocol::VERSION,
            extensions: ext,
        })
    }

    #[tracing::instrument(name = "sftp.realpath", level = "debug", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let resolved = canonicalize(&path);
        log::debug!(
            "sftp realpath {:?} -> {} ({})",
            path,
            resolved.display(),
            self.principal.short()
        );
        Ok(Name {
            id,
            files: vec![File::dummy(resolved.to_string_lossy().into_owned())],
        })
    }

    #[tracing::instrument(name = "sftp.stat", level = "debug", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        // STAT follows symlinks to the final target, checking `/v/cas` auth on every hop.
        let path = canonicalize(&path);
        let attr = self.getattr_following(&path).await?;
        Ok(Attrs {
            id,
            attrs: to_attributes(&attr),
        })
    }

    #[tracing::instrument(name = "sftp.lstat", level = "debug", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        // LSTAT does not follow the final symlink; getattr is lstat-shaped.
        let path = canonicalize(&path);
        self.require_cas_path_readable(&path)?;
        let attr = self.vfs.getattr(&path).await.map_err(reply)?;
        Ok(Attrs {
            id,
            attrs: to_attributes(&attr),
        })
    }

    #[tracing::instrument(name = "sftp.fstat", level = "debug", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.handle = %handle))]
    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        let path = match self.handles.get(&handle) {
            Some(HandleEntry::File(f)) => f.path.clone(),
            Some(HandleEntry::Dir(d)) => d.path.clone(),
            None => return Err(StatusReply::new(StatusCode::Failure).with_message("bad handle")),
        };
        self.require_cas_path_readable(&path)?;
        let attr = self.vfs.getattr(&path).await.map_err(reply)?;
        Ok(Attrs {
            id,
            attrs: to_attributes(&attr),
        })
    }

    #[tracing::instrument(
        name = "sftp.opendir",
        level = "debug",
        skip_all,
        fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path)
    )]
    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        if let Some(denied) = self.handle_capacity_denied() {
            return Err(denied);
        }
        let path = canonicalize(&path);
        // Hold only the lightweight DirEntry list; per-entry attrs are resolved
        // chunk-by-chunk in readdir, not all up front. Filter private artifact
        // hashes under `/v/cas` so listings never leak private digests.
        let raw_entries = self.vfs.readdir(&path).await.map_err(reply)?;
        let mut entries = Vec::with_capacity(raw_entries.len());
        for entry in raw_entries {
            let child = path.join(&entry.name);
            if self.can_read_cas_path(&child)? {
                entries.push(entry);
            }
        }
        let handle = self.alloc_handle(HandleEntry::Dir(OpenDir {
            path,
            entries,
            cursor: 0,
            dots_sent: false,
        }));
        Ok(Handle { id, handle })
    }

    #[tracing::instrument(
        name = "sftp.readdir",
        level = "debug",
        skip_all,
        fields(
            sftp.session = %self.session_id,
            sftp.user = %self.principal.short(),
            sftp.handle = %handle,
            sftp.entries = tracing::field::Empty,
        )
    )]
    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        // Carve out chunk and advance cursor before awaiting getattr below.
        let (dir_path, batch, include_dots) = match self.handles.get_mut(&handle) {
            Some(HandleEntry::Dir(dir)) => {
                let include_dots = !dir.dots_sent;
                dir.dots_sent = true;
                let start = dir.cursor;
                let end = (start + READDIR_CHUNK).min(dir.entries.len());
                let batch = dir.entries[start..end].to_vec();
                dir.cursor = end;
                // Nothing left to emit (and dots already sent on a prior call).
                if batch.is_empty() && !include_dots {
                    return Err(StatusReply::new(StatusCode::Eof));
                }
                (dir.path.clone(), batch, include_dots)
            }
            _ => {
                return Err(StatusReply::new(StatusCode::Failure).with_message("bad dir handle"));
            }
        };

        // Build File entries, one getattr per entry.
        let mut files = Vec::with_capacity(batch.len() + 2);
        if include_dots {
            let dir_attrs = to_attributes(&FileAttr::directory(0o755));
            files.push(File::new(".".to_string(), dir_attrs.clone()));
            files.push(File::new("..".to_string(), dir_attrs));
        }
        for entry in &batch {
            let child = dir_path.join(&entry.name);
            // Re-verify `/v/cas` authorization at `readdir` time so grants
            // revoked after `opendir` stop surfacing immediately.
            if !self.can_read_cas_path(&child)? {
                continue;
            }
            let attr = match self.vfs.getattr(&child).await {
                Ok(a) => a,
                Err(e) => {
                    log::debug!("sftp readdir getattr {} failed: {e}", child.display());
                    stub_attr(entry.kind)
                }
            };
            files.push(dir_file(entry, &attr));
        }
        tracing::Span::current().record("sftp.entries", files.len());
        Ok(Name { id, files })
    }

    #[tracing::instrument(
        name = "sftp.open",
        level = "info",
        skip_all,
        fields(
            sftp.session = %self.session_id,
            sftp.user = %self.principal.short(),
            sftp.path = %filename,
            sftp.write = tracing::field::Empty,
            sftp.created = tracing::field::Empty,
        )
    )]
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if let Some(denied) = self.handle_capacity_denied() {
            return Err(denied);
        }
        let path = canonicalize(&filename);

        // APPEND implies write access (a client may WRITE on a READ|APPEND
        // handle), so it counts as a write open alongside WRITE/CREATE/TRUNCATE.
        let wants_write =
            pflags.intersects(OpenFlags::WRITE | OpenFlags::APPEND | OpenFlags::CREATE | OpenFlags::TRUNCATE);
        tracing::Span::current().record("sftp.write", wants_write);
        let readable = pflags.contains(OpenFlags::READ) || !wants_write;
        // Decide and record `/v/cas` authorization BEFORE probing `vfs.getattr`
        // so existence of private artifact objects is never leaked prior to
        // authz and refusals are recorded even before VFS metadata is touched.
        if readable {
            self.admit_cas_read(&path)?;
        }

        // Probe current state once. Rejecting a directory open happens *before*
        // any mutation — truncating or creating over a directory is nonsense
        // and could error or corrupt the backend mid-op.
        let existing = self.vfs.getattr(&path).await.ok();
        if let Some(attr) = &existing
            && attr.is_dir()
        {
            return Err(StatusReply::new(StatusCode::Failure).with_message("is a directory"));
        }

        let generation = if wants_write {
            match &existing {
                Some(_) => {
                    // O_EXCL: CREATE|EXCLUDE must fail if the file already exists.
                    if pflags.contains(OpenFlags::CREATE) && pflags.contains(OpenFlags::EXCLUDE) {
                        return Err(StatusReply::new(StatusCode::Failure)
                            .with_message("file already exists"));
                    }
                    if pflags.contains(OpenFlags::TRUNCATE) {
                        self.vfs.truncate(&path, 0).await.map_err(reply)?;
                    }
                    // Re-read: truncate advanced the generation.
                    self.vfs.getattr(&path).await.map_err(reply)?.generation
                }
                None => {
                    if !pflags.contains(OpenFlags::CREATE) {
                        return Err(StatusReply::new(StatusCode::NoSuchFile)
                            .with_message("no such file"));
                    }
                    let mode = perm_from_attrs(&attrs, 0o644);
                    tracing::Span::current().record("sftp.created", true);
                    self.vfs.create(&path, mode).await.map_err(reply)?.generation
                }
            }
        } else {
            // Read-only open: the file must already exist.
            match existing {
                Some(attr) => attr.generation,
                None => {
                    return Err(StatusReply::new(StatusCode::NoSuchFile)
                        .with_message("no such file"));
                }
            }
        };

        let handle = self.alloc_handle(HandleEntry::File(OpenFile {
            // A pure-read open still records read access; a write open may also
            // be readable (the client set READ alongside WRITE).
            read: readable,
            write: wants_write,
            append: pflags.contains(OpenFlags::APPEND),
            path,
            generation,
        }));
        Ok(Handle { id, handle })
    }

    #[tracing::instrument(
        name = "sftp.write",
        level = "debug",
        skip_all,
        fields(
            sftp.session = %self.session_id,
            sftp.user = %self.principal.short(),
            sftp.handle = %handle,
            sftp.offset = offset,
            sftp.bytes = data.len(),
            sftp.append = tracing::field::Empty,
        )
    )]
    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        // Pull the path + the generation we last observed through this handle,
        // without holding the handle-map borrow across the VFS awaits.
        let (path, expected, append) = match self.handles.get(&handle) {
            Some(HandleEntry::File(f)) if f.write => (f.path.clone(), f.generation, f.append),
            Some(HandleEntry::File(_)) => {
                return Err(StatusReply::new(StatusCode::PermissionDenied)
                    .with_message("handle not open for writing"));
            }
            _ => return Err(StatusReply::new(StatusCode::Failure).with_message("bad file handle")),
        };
        tracing::Span::current().record("sftp.append", append);

        // TOCTOU check: verify content generation matches open-time value (detects rename-replace).
        let attr = self.vfs.getattr(&path).await.map_err(reply)?;
        if attr.generation != expected {
            return Err(StatusReply::new(StatusCode::Failure).with_message(
                "file changed underneath the open handle (possible rename-replace); write refused",
            ));
        }

        // APPEND forces the write to the current end-of-file, ignoring the
        // client-supplied offset (SSH_FXF_APPEND).
        let write_offset = if append { attr.size } else { offset };
        self.vfs
            .write(&path, write_offset, &data)
            .await
            .map_err(reply)?;

        // Refresh generation after our own write (narrow race with concurrent unlink+create accepted).
        let new_gen = self.vfs.getattr(&path).await.map_err(reply)?.generation;
        if let Some(HandleEntry::File(f)) = self.handles.get_mut(&handle) {
            f.generation = new_gen;
        }
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.mkdir", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = canonicalize(&path);
        let mode = perm_from_attrs(&attrs, 0o755);
        self.vfs.mkdir(&path, mode).await.map_err(reply)?;
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.rmdir", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        let path = canonicalize(&path);
        self.vfs.rmdir(&path).await.map_err(reply)?;
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.remove", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %filename))]
    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        let path = canonicalize(&filename);
        self.vfs.unlink(&path).await.map_err(reply)?;
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.rename", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.from = %oldpath, sftp.to = %newpath))]
    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        let from = canonicalize(&oldpath);
        let to = canonicalize(&newpath);
        // Base SFTPv3 RENAME must FAIL if the destination exists — overwrite is
        // the posix-rename@openssh.com extension's job (handled in `extended`).
        // Don't rely on backend rename semantics for this.
        if self.vfs.exists(&to).await {
            return Err(StatusReply::new(StatusCode::Failure).with_message("destination exists"));
        }
        self.vfs.rename(&from, &to).await.map_err(reply)?;
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.setstat", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = canonicalize(&path);
        self.vfs
            .setattr(&path, set_attr_from(&attrs))
            .await
            .map_err(reply)?;
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.fsetstat", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.handle = %handle))]
    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        // fsetstat mutates; it must honor the same write-open gate and TOCTOU
        // guard as `write` (a setattr(size=…) truncates). A read-only handle
        // must not be a back door to truncation. Directory handles carry no
        // generation, so they skip the guard (a dir setstat is metadata-only).
        let (path, expected) = match self.handles.get(&handle) {
            Some(HandleEntry::File(f)) if f.write => (f.path.clone(), Some(f.generation)),
            Some(HandleEntry::File(_)) => {
                return Err(StatusReply::new(StatusCode::PermissionDenied)
                    .with_message("handle not open for writing"));
            }
            Some(HandleEntry::Dir(d)) => (d.path.clone(), None),
            None => return Err(StatusReply::new(StatusCode::Failure).with_message("bad handle")),
        };

        if let Some(expected) = expected {
            let current = self.vfs.getattr(&path).await.map_err(reply)?.generation;
            if current != expected {
                return Err(StatusReply::new(StatusCode::Failure).with_message(
                    "file changed underneath the open handle (possible rename-replace); setstat refused",
                ));
            }
        }

        let size_changed = attrs.size.is_some();
        self.vfs
            .setattr(&path, set_attr_from(&attrs))
            .await
            .map_err(reply)?;

        // A size change is a content mutation that advances generation; refresh
        // the anchor. A pure mtime/perm setstat does not bump it, so leave the
        // anchor untouched there (re-reading would be a needless getattr).
        if size_changed && expected.is_some() {
            let new_gen = self.vfs.getattr(&path).await.map_err(reply)?.generation;
            if let Some(HandleEntry::File(f)) = self.handles.get_mut(&handle) {
                f.generation = new_gen;
            }
        }
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.symlink", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.link = %linkpath, sftp.target = %targetpath))]
    async fn symlink(
        &mut self,
        id: u32,
        linkpath: String,
        targetpath: String,
    ) -> Result<Status, Self::Error> {
        let link = canonicalize(&linkpath);
        // The target is stored verbatim (it may be relative); only the link
        // location is canonicalized.
        self.vfs
            .symlink(&link, Path::new(&targetpath))
            .await
            .map_err(reply)?;
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.readlink", level = "debug", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.path = %path))]
    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let path = canonicalize(&path);
        let target = self.vfs.readlink(&path).await.map_err(reply)?;
        Ok(Name {
            id,
            files: vec![File::dummy(target.to_string_lossy().into_owned())],
        })
    }

    #[tracing::instrument(
        name = "sftp.read",
        level = "debug",
        skip_all,
        fields(
            sftp.session = %self.session_id,
            sftp.user = %self.principal.short(),
            sftp.handle = %handle,
            sftp.offset = offset,
            sftp.req_len = len,
            sftp.bytes = tracing::field::Empty,
            sftp.eof = tracing::field::Empty,
        )
    )]
    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let path = match self.handles.get(&handle) {
            Some(HandleEntry::File(f)) if f.read => f.path.clone(),
            Some(HandleEntry::File(_)) => {
                return Err(StatusReply::new(StatusCode::PermissionDenied)
                    .with_message("handle not open for reading"));
            }
            _ => return Err(StatusReply::new(StatusCode::Failure).with_message("bad file handle")),
        };
        // Re-verify `/v/cas` authorization on every read chunk so grant
        // revocation or `--no-cas` takes effect on already-open handles.
        self.require_cas_path_readable(&path)?;
        // Cap the request so a client can't make us allocate an unbounded buffer.
        let len = len.min(MAX_READ_LEN);
        let data = self.vfs.read(&path, offset, len).await.map_err(reply)?;
        if data.is_empty() {
            // No bytes at this offset == end of file. The explicit Eof is what
            // tells the client to stop reading; omitting it hangs the transfer.
            tracing::Span::current().record("sftp.eof", true);
            return Err(StatusReply::new(StatusCode::Eof));
        }
        tracing::Span::current().record("sftp.bytes", data.len());
        // One event per opened file, at its first window: a bulk copy reads
        // in 256 KiB windows and would otherwise emit thousands. The window
        // is recorded as the range. SFTP names no context, and the session
        // knows only the authenticated principal, which is both requester
        // and performer here.
        if offset == 0 {
            kaijutsu_kernel::file_read_event::emit(&kaijutsu_kernel::file_read_event::FileRead {
                route: kaijutsu_kernel::file_read_event::ReadRoute::Sftp,
                path: &path.display().to_string(),
                served: &data,
                range: Some(format!("bytes 0+{}", data.len())),
                performer: Some(self.principal),
                requester: Some(self.principal),
                context: None,
                generation: None,
            });
        }
        Ok(Data { id, data })
    }

    #[tracing::instrument(name = "sftp.close", level = "debug", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.handle = %handle))]
    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        if self.handles.remove(&handle).is_none() {
            return Err(StatusReply::new(StatusCode::Failure).with_message("bad handle"));
        }
        Ok(ok_status(id))
    }

    #[tracing::instrument(name = "sftp.extended", level = "info", skip_all, fields(sftp.session = %self.session_id, sftp.user = %self.principal.short(), sftp.request = %request))]
    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        match request.as_str() {
            // Overwrite-on-exists rename. Plain SFTPv3 RENAME fails if the
            // target exists; sshfs needs this for atomic replace.
            POSIX_RENAME => {
                let ext: PosixRenameExtension = decode_ext(data)?;
                let from = canonicalize(&ext.oldpath);
                let to = canonicalize(&ext.newpath);
                // Best-effort overwrite: remove an existing destination first,
                // then rename. (A future slice can make this atomic in the VFS.)
                // The source must exist before the destination is touched, and
                // renaming a path onto itself changes nothing.
                self.vfs.getattr(&from).await.map_err(reply)?;
                if from == to {
                    return Ok(Packet::Status(ok_status(id)));
                }
                if self.vfs.exists(&to).await {
                    self.vfs.unlink(&to).await.map_err(reply)?;
                }
                self.vfs.rename(&from, &to).await.map_err(reply)?;
                Ok(Packet::Status(ok_status(id)))
            }
            extensions::HARDLINK => {
                let ext: HardlinkExtension = decode_ext(data)?;
                let old = canonicalize(&ext.oldpath);
                let new = canonicalize(&ext.newpath);
                self.vfs.link(&old, &new).await.map_err(reply)?;
                Ok(Packet::Status(ok_status(id)))
            }
            // Every vfs.write is synchronous write-through, so there is nothing
            // buffered to flush — fsync is a success no-op. We still validate the
            // handle so a bad handle fails loud.
            extensions::FSYNC => {
                let ext: FsyncExtension = decode_ext(data)?;
                if !self.handles.contains_key(&ext.handle) {
                    return Err(StatusReply::new(StatusCode::Failure).with_message("bad handle"));
                }
                Ok(Packet::Status(ok_status(id)))
            }
            extensions::STATVFS => {
                let ext: StatvfsExtension = decode_ext(data)?;
                let path = canonicalize(&ext.path);
                // Path must resolve, but statfs itself is filesystem-wide.
                self.vfs.getattr(&path).await.map_err(reply)?;
                let stat = self.vfs.statfs().await.map_err(reply)?;
                let bytes = russh_sftp::ser::to_bytes(&to_statvfs(&stat, self.vfs.read_only()))
                    .map_err(|e| {
                        StatusReply::new(StatusCode::Failure)
                            .with_message(format!("statvfs encode: {e}"))
                    })?;
                Ok(Packet::ExtendedReply(ExtendedReply {
                    id,
                    data: bytes.to_vec(),
                }))
            }
            other => Err(StatusReply::new(StatusCode::OpUnsupported)
                .with_message(format!("unsupported extension: {other}"))),
        }
    }
}

/// Deserialize an extension's SSH-wire payload, failing loud as a `BadMessage`
/// rather than a generic failure (a malformed extension is a protocol error).
fn decode_ext<T: serde::de::DeserializeOwned>(data: Vec<u8>) -> Result<T, StatusReply> {
    russh_sftp::de::from_bytes(&mut Bytes::from(data)).map_err(|e| {
        StatusReply::new(StatusCode::BadMessage).with_message(format!("bad extension payload: {e}"))
    })
}

/// Map kernel [`StatFs`] onto the `statvfs@openssh.com` reply struct.
fn to_statvfs(stat: &StatFs, read_only: bool) -> Statvfs {
    const ST_RDONLY: u64 = 0x1;
    Statvfs {
        block_size: stat.bsize as u64,
        fragment_size: stat.frsize as u64,
        blocks: stat.blocks,
        blocks_free: stat.bfree,
        blocks_avail: stat.bavail,
        inodes: stat.files,
        inodes_free: stat.ffree,
        inodes_avail: stat.ffree,
        fs_id: 0,
        flags: if read_only { ST_RDONLY } else { 0 },
        name_max: stat.namelen as u64,
    }
}

/// A typed-but-empty attribute stub for a directory entry whose `getattr`
/// failed — keeps the entry visible with the right type column.
fn stub_attr(kind: FileType) -> FileAttr {
    match kind {
        FileType::Directory => FileAttr::directory(0o755),
        FileType::Symlink => FileAttr::symlink(0),
        FileType::File => FileAttr::file(0, 0o644),
    }
}

/// A success `SSH_FXP_STATUS` for ops that reply with a bare status.
fn ok_status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".to_string(),
        language_tag: "en-US".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_kernel::{MemoryBackend, MountTable};
    use russh_sftp::protocol::FileAttributes;

    fn test_db() -> Arc<parking_lot::Mutex<KernelDb>> {
        Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()))
    }

    /// Each open of a `/v/cas` object for reading is decided by the session's
    /// principal and recorded with no context; a principal whose reads are
    /// off gets no handle, and the refusal is recorded too. Opening any
    /// other path records nothing.
    #[tokio::test]
    async fn opening_a_stored_object_is_recorded_and_follows_the_switch() {
        use kaijutsu_cas::ContentStore;
        use kaijutsu_kernel::kernel_db::CharacterRow;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path().join("cas")));
        let hash = store.store(b"media", "audio/wav").unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.mount(kaijutsu_types::paths::CAS_ROOT, kaijutsu_kernel::vfs::CasFs::new(store)).await;
        vfs.write_all(Path::new("/tmp/plain.txt"), b"plain").await.unwrap();
        let db = test_db();
        let reader = PrincipalId::new();
        db.lock().insert_character(&CharacterRow {
            principal_id: reader, name: "reader".into(), created_at: 0, retired_at: None, handoff_ctx: None,
            root: false, root_ctx: None, rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
        }).unwrap();
        let mut s = SftpSession::new(reader, vfs, db.clone());
        let path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());

        let h = Handler::open(&mut s, 1, path.clone(), OpenFlags::READ, FileAttributes::empty()).await.expect("open");
        let data = Handler::read(&mut s, 2, h.handle, 0, 64).await.expect("read");
        assert_eq!(data.data, b"media");
        Handler::open(&mut s, 3, "/tmp/plain.txt".into(), OpenFlags::READ, FileAttributes::empty()).await.expect("open plain");

        db.lock().set_character_reads_cas(reader, false).unwrap();
        let refused = Handler::open(&mut s, 4, path, OpenFlags::READ, FileAttributes::empty()).await.expect_err("reads are off");
        assert_eq!(refused.status_code, StatusCode::PermissionDenied);

        let reads = db.lock().cas_reads(None, None, 10).unwrap();
        let seen: Vec<_> = reads.iter().map(|r| (r.performer, r.requester, r.context, r.hash.clone(), r.route.as_str(), r.allowed)).collect();
        let hash = Some(hash.to_string());
        assert_eq!(seen, [
            (reader, reader, None, hash.clone(), "sftp", false),
            (reader, reader, None, hash, "sftp", true),
        ]);
    }

    /// A read that cannot be recorded opens nothing.
    #[tokio::test]
    async fn an_unrecorded_open_of_a_stored_object_fails() {
        use kaijutsu_cas::ContentStore;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path().join("cas")));
        let hash = store.store(b"media", "audio/wav").unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount(kaijutsu_types::paths::CAS_ROOT, kaijutsu_kernel::vfs::CasFs::new(store)).await;
        let db_path = dir.path().join("kernel.db");
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(&db_path).unwrap()));
        rusqlite::Connection::open(&db_path).unwrap().execute_batch(
            "CREATE TRIGGER fail_cas_read BEFORE INSERT ON cas_reads BEGIN SELECT RAISE(ABORT, 'injected record fault'); END;",
        ).unwrap();
        let mut s = SftpSession::new(PrincipalId::new(), vfs, db);
        let path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());
        let failed = Handler::open(&mut s, 1, path, OpenFlags::READ, FileAttributes::empty()).await.expect_err("unrecorded");
        assert_eq!(failed.status_code, StatusCode::Failure);
        let message = failed.error_message.unwrap_or_default();
        assert!(message.contains("not recorded"), "{message}");
    }

    #[tokio::test]
    async fn sftp_denies_private_artifact_raw_hash_and_allows_owner_audit() {
        use kaijutsu_cas::ContentStore;
        use kaijutsu_kernel::kernel_db::{
            ArtifactSourceKind, CharacterRow, NewArtifactOrigin, PutArtifactParams, RetentionClass,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path().join("cas")));
        let hash = store.store(b"private-sftp-bytes", "text/plain").unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount(kaijutsu_types::paths::CAS_ROOT, kaijutsu_kernel::vfs::CasFs::new(store)).await;
        let db = test_db();
        let author = PrincipalId::new();
        let outsider = PrincipalId::new();
        let owner = PrincipalId::new();
        {
            let guard = db.lock();
            for (p, name, root) in [(author, "author", false), (outsider, "outsider", false), (owner, "owner", true)] {
                guard.insert_character(&CharacterRow {
                    principal_id: p, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None,
                    root, root_ctx: None, rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
                }).unwrap();
            }
            guard.create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "SFTP private".into(),
                filename: None,
                retention_class: RetentionClass::SessionWork,
                content_hash: hash.to_string(),
                mime_type: "text/plain".into(),
                size_bytes: 18,
                note: None,
                request_key: None,
                origin: NewArtifactOrigin {
                    actor_id: author,
                    requester_id: author,
                    context_id: Some(kaijutsu_types::ContextId::new()),
                    block_key: None,
                    turn_id: None,
                    tool_call_key: None,
                    source_kind: ArtifactSourceKind::Put,
                    source_path: None,
                },
            }).unwrap();
        }
        let path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());
        let shard = format!("{}/{}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());

        // Outsider gets opaque NoSuchFile on open & stat, and shard readdir hides the hash.
        let mut s_out = SftpSession::new(outsider, vfs.clone(), db.clone());
        let open_err = Handler::open(&mut s_out, 1, path.clone(), OpenFlags::READ, FileAttributes::empty()).await.unwrap_err();
        assert_eq!(open_err.status_code, StatusCode::NoSuchFile);
        let stat_err = Handler::stat(&mut s_out, 2, path.clone()).await.unwrap_err();
        assert_eq!(stat_err.status_code, StatusCode::NoSuchFile);
        let dh = Handler::opendir(&mut s_out, 3, shard.clone()).await.unwrap();
        let names = Handler::readdir(&mut s_out, 4, dh.handle).await.unwrap();
        assert!(!names.files.iter().any(|f| f.filename == hash.as_str()), "readdir must hide private artifact hash");

        // Verified OwnerUserKey can audit via SFTP.
        let mut s_owner = SftpSession::with_owner_key_check(owner, vfs.clone(), db.clone(), Arc::new(|| true));
        let h = Handler::open(&mut s_owner, 5, path.clone(), OpenFlags::READ, FileAttributes::empty()).await.unwrap();
        let data = Handler::read(&mut s_owner, 6, h.handle, 0, 64).await.unwrap();
        assert_eq!(data.data, b"private-sftp-bytes");

        // B3: Symlink pointing into `/v/cas/<ab>/<hash>` is blocked on `stat`!
        vfs.mount("/links", MemoryBackend::new()).await;
        vfs.symlink(Path::new("/links/sneaky"), Path::new(&path)).await.unwrap();
        let link_stat_err = Handler::stat(&mut s_out, 7, "/links/sneaky".into()).await.unwrap_err();
        assert_eq!(link_stat_err.status_code, StatusCode::NoSuchFile);

        // M2: Mid-transfer revocation stops subsequent `read` on an already-open SFTP handle!
        let art_id = db.lock().list_artifacts_for_reader(&ArtifactReader {
            requester: owner,
            performer: owner,
            context: None,
            owner_user_key: true,
        }).unwrap()[0].0.artifact_id.clone();
        let grant = db.lock().create_artifact_grant(
            &art_id,
            kaijutsu_kernel::kernel_db::GrantMode::ThisRevision,
            1,
            kaijutsu_kernel::kernel_db::GrantScope::House,
            "",
            author,
        ).unwrap();
        let h_out = Handler::open(&mut s_out, 8, path, OpenFlags::READ, FileAttributes::empty()).await.unwrap();
        let first_chunk = Handler::read(&mut s_out, 9, h_out.handle.clone(), 0, 4).await.unwrap();
        assert_eq!(first_chunk.data, b"priv");
        db.lock().revoke_artifact_grants(&art_id, Some(grant.grant_id), None, None, author).unwrap();
        let revoked_read = Handler::read(&mut s_out, 10, h_out.handle, 4, 4).await.unwrap_err();
        assert_eq!(revoked_read.status_code, StatusCode::NoSuchFile);
    }

    #[tokio::test]
    async fn write_guard_detects_rename_replace() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/f.txt"), b"orig").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        // Open for write (no truncate) — captures the current generation.
        let h = Handler::open(&mut s, 1, "/f.txt".into(), OpenFlags::WRITE, FileAttributes::empty())
            .await
            .expect("open for write");

        // External replace behind the handle's back: remove + recreate, which
        // advances the per-file generation.
        vfs.unlink(Path::new("/f.txt")).await.unwrap();
        vfs.write_all(Path::new("/f.txt"), b"replacement")
            .await
            .unwrap();

        let err = Handler::write(&mut s, 2, h.handle.clone(), 0, b"X".to_vec())
            .await
            .expect_err("write must be refused after replace");
        assert_eq!(err.status_code, StatusCode::Failure);
        // The replacement file is untouched — no corruption.
        assert_eq!(
            vfs.read_all(Path::new("/f.txt")).await.unwrap(),
            b"replacement"
        );
    }

    #[tokio::test]
    async fn sequential_writes_through_one_handle_succeed() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;

        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        let h = Handler::open(
            &mut s,
            1,
            "/g.txt".into(),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
            FileAttributes::empty(),
        )
        .await
        .expect("open create");

        // Two writes in sequence: the second must not trip the TOCTOU guard on
        // our *own* first write — the anchor refreshes after each write.
        Handler::write(&mut s, 2, h.handle.clone(), 0, b"abc".to_vec())
            .await
            .expect("first write");
        Handler::write(&mut s, 3, h.handle.clone(), 3, b"def".to_vec())
            .await
            .expect("second write");
        Handler::close(&mut s, 4, h.handle).await.expect("close");

        assert_eq!(vfs.read_all(Path::new("/g.txt")).await.unwrap(), b"abcdef");
    }

    #[tokio::test]
    async fn append_writes_at_end_ignoring_offset() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/log.txt"), b"start").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        let h = Handler::open(
            &mut s,
            1,
            "/log.txt".into(),
            OpenFlags::WRITE | OpenFlags::APPEND,
            FileAttributes::empty(),
        )
        .await
        .expect("open append");

        // The client sends offset 0, but APPEND forces the write to EOF.
        Handler::write(&mut s, 2, h.handle, 0, b"-more".to_vec())
            .await
            .expect("append write");
        assert_eq!(
            vfs.read_all(Path::new("/log.txt")).await.unwrap(),
            b"start-more"
        );
    }

    #[tokio::test]
    async fn fsetstat_on_read_handle_is_refused() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/ro.txt"), b"keepme").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        let h = Handler::open(&mut s, 1, "/ro.txt".into(), OpenFlags::READ, FileAttributes::empty())
            .await
            .expect("open read-only");

        // A size=0 fsetstat would truncate — it must be refused on a read handle.
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(0);
        let err = Handler::fsetstat(&mut s, 2, h.handle, attrs)
            .await
            .expect_err("read-only handle must not truncate");
        assert_eq!(err.status_code, StatusCode::PermissionDenied);
        assert_eq!(vfs.read_all(Path::new("/ro.txt")).await.unwrap(), b"keepme");
    }

    #[tokio::test]
    async fn posix_rename_overwrites_existing_target() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/a.txt"), b"aaa").await.unwrap();
        vfs.write_all(Path::new("/b.txt"), b"bbb").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        // posix-rename payload has the same two-SSH-string wire shape as
        // HardlinkExtension, so reuse its serializer to build the bytes.
        let payload: Vec<u8> = HardlinkExtension {
            oldpath: "/a.txt".into(),
            newpath: "/b.txt".into(),
        }
        .try_into()
        .unwrap();

        let packet = Handler::extended(&mut s, 1, POSIX_RENAME.into(), payload)
            .await
            .expect("posix-rename over existing target");
        assert!(matches!(packet, Packet::Status(_)));

        // /b.txt now holds /a.txt's content (plain RENAME would have failed on
        // the existing target); /a.txt is gone.
        assert_eq!(vfs.read_all(Path::new("/b.txt")).await.unwrap(), b"aaa");
        assert!(!vfs.exists(Path::new("/a.txt")).await);
    }

    /// posix-rename onto itself is a no-op, and one from a missing source
    /// fails; neither removes the destination.
    #[tokio::test]
    async fn posix_rename_keeps_the_target_on_self_rename_or_missing_source() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/a.txt"), b"aaa").await.unwrap();
        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        let payload = |from: &str, to: &str| -> Vec<u8> {
            HardlinkExtension { oldpath: from.into(), newpath: to.into() }.try_into().unwrap()
        };

        Handler::extended(&mut s, 1, POSIX_RENAME.into(), payload("/a.txt", "/a.txt"))
            .await
            .expect("self-rename succeeds");
        assert_eq!(vfs.read_all(Path::new("/a.txt")).await.unwrap(), b"aaa");

        let err = Handler::extended(&mut s, 2, POSIX_RENAME.into(), payload("/missing.txt", "/a.txt"))
            .await
            .expect_err("a missing source must fail");
        assert_eq!(err.status_code, StatusCode::NoSuchFile);
        assert_eq!(vfs.read_all(Path::new("/a.txt")).await.unwrap(), b"aaa");
    }

    #[tokio::test]
    async fn readdir_injects_dot_and_dotdot_then_eofs() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/only.txt"), b"x").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs, test_db());
        let h = Handler::opendir(&mut s, 1, "/".into()).await.expect("opendir");

        let first = Handler::readdir(&mut s, 2, h.handle.clone())
            .await
            .expect("first chunk");
        let names: Vec<&str> = first.files.iter().map(|f| f.filename.as_str()).collect();
        assert!(names.contains(&"."), "first chunk carries .");
        assert!(names.contains(&".."), "first chunk carries ..");
        assert!(names.contains(&"only.txt"));

        // Everything fit in one chunk; the next call signals Eof.
        let err = Handler::readdir(&mut s, 3, h.handle)
            .await
            .expect_err("second call is Eof");
        assert_eq!(err.status_code, StatusCode::Eof);
    }

    #[tokio::test]
    async fn open_is_refused_past_the_handle_cap() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/f.txt"), b"x").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs, test_db());
        for i in 0..MAX_OPEN_HANDLES {
            Handler::open(&mut s, i as u32, "/f.txt".into(), OpenFlags::READ, FileAttributes::empty())
                .await
                .expect("open under the cap");
        }
        let err = Handler::open(&mut s, 9999, "/f.txt".into(), OpenFlags::READ, FileAttributes::empty())
            .await
            .expect_err("open past the cap must be refused");
        assert_eq!(err.status_code, StatusCode::Failure);
    }

    #[tokio::test]
    async fn stat_follows_symlink_but_lstat_does_not() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/target.txt"), b"hi").await.unwrap();
        vfs.symlink(Path::new("/link"), Path::new("/target.txt"))
            .await
            .unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs, test_db());
        // LSTAT reports the link itself.
        let l = Handler::lstat(&mut s, 1, "/link".into()).await.unwrap();
        assert!(l.attrs.is_symlink());
        // STAT follows to the regular-file target.
        let st = Handler::stat(&mut s, 2, "/link".into()).await.unwrap();
        assert!(st.attrs.is_regular());
        assert!(!st.attrs.is_symlink());
    }

    #[tokio::test]
    async fn base_rename_refuses_existing_destination() {
        // SFTPv3 RENAME must fail on an existing target; overwrite is
        // posix-rename's job.
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/a.txt"), b"a").await.unwrap();
        vfs.write_all(Path::new("/b.txt"), b"b").await.unwrap();

        let mut s = SftpSession::new(PrincipalId::system(), vfs.clone(), test_db());
        let err = Handler::rename(&mut s, 1, "/a.txt".into(), "/b.txt".into())
            .await
            .expect_err("base rename must refuse an existing destination");
        assert_eq!(err.status_code, StatusCode::Failure);
        assert!(vfs.exists(Path::new("/a.txt")).await);
        assert_eq!(vfs.read_all(Path::new("/b.txt")).await.unwrap(), b"b");
    }

    #[tokio::test]
    async fn read_on_write_only_handle_is_refused() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        let mut s = SftpSession::new(PrincipalId::system(), vfs, test_db());
        // WRITE|CREATE without READ.
        let h = Handler::open(
            &mut s,
            1,
            "/w.txt".into(),
            OpenFlags::WRITE | OpenFlags::CREATE,
            FileAttributes::empty(),
        )
        .await
        .unwrap();
        let err = Handler::read(&mut s, 2, h.handle, 0, 16)
            .await
            .expect_err("write-only handle must refuse read");
        assert_eq!(err.status_code, StatusCode::PermissionDenied);
    }

    #[tokio::test]
    async fn unknown_extension_is_op_unsupported() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        let mut s = SftpSession::new(PrincipalId::system(), vfs, test_db());
        let err = Handler::extended(&mut s, 1, "made-up@example.com".into(), vec![])
            .await
            .expect_err("unknown extension");
        assert_eq!(err.status_code, StatusCode::OpUnsupported);
    }

    #[tokio::test]
    async fn hardlink_surfaces_backend_unsupported_cleanly() {
        // MemoryBackend has no hard links; the extension must surface that as a
        // clean status, not a panic.
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", MemoryBackend::new()).await;
        vfs.write_all(Path::new("/src.txt"), b"x").await.unwrap();
        let mut s = SftpSession::new(PrincipalId::system(), vfs, test_db());
        let payload: Vec<u8> = HardlinkExtension {
            oldpath: "/src.txt".into(),
            newpath: "/link.txt".into(),
        }
        .try_into()
        .unwrap();
        let err = Handler::extended(&mut s, 1, extensions::HARDLINK.into(), payload)
            .await
            .expect_err("memory backend has no hard links");
        assert_eq!(err.status_code, StatusCode::Failure);
    }

    #[test]
    fn canonicalize_roots_relative_paths() {
        assert_eq!(canonicalize("."), PathBuf::from("/"));
        assert_eq!(canonicalize(""), PathBuf::from("/"));
        assert_eq!(canonicalize("/"), PathBuf::from("/"));
        assert_eq!(canonicalize("etc/rc"), PathBuf::from("/etc/rc"));
        assert_eq!(canonicalize("/etc/rc"), PathBuf::from("/etc/rc"));
    }

    #[test]
    fn canonicalize_resolves_dots() {
        assert_eq!(canonicalize("/etc/./rc"), PathBuf::from("/etc/rc"));
        assert_eq!(canonicalize("/etc/rc/../config"), PathBuf::from("/etc/config"));
        assert_eq!(canonicalize("/a/b/c/../../d"), PathBuf::from("/a/d"));
    }

    #[test]
    fn canonicalize_clamps_parent_at_root() {
        assert_eq!(canonicalize("/.."), PathBuf::from("/"));
        assert_eq!(canonicalize("../../etc/passwd"), PathBuf::from("/etc/passwd"));
        assert_eq!(canonicalize("/../../../etc"), PathBuf::from("/etc"));
    }

    #[test]
    fn status_mapping_covers_the_common_errors() {
        assert_eq!(
            status_for(&VfsError::NotFound("x".into())),
            StatusCode::NoSuchFile
        );
        assert_eq!(
            status_for(&VfsError::NoMountPoint("x".into())),
            StatusCode::NoSuchFile
        );
        assert_eq!(status_for(&VfsError::ReadOnly), StatusCode::PermissionDenied);
        assert_eq!(
            status_for(&VfsError::PermissionDenied("x".into())),
            StatusCode::PermissionDenied
        );
        assert_eq!(
            status_for(&VfsError::PathEscapesRoot("x".into())),
            StatusCode::PermissionDenied
        );
        assert_eq!(
            status_for(&VfsError::IsADirectory("x".into())),
            StatusCode::Failure
        );
    }

    #[test]
    fn attributes_encode_file_type_into_mode() {
        let dir = to_attributes(&FileAttr::directory(0o755));
        assert!(dir.is_dir());
        assert!(!dir.is_regular());

        let file = to_attributes(&FileAttr::file(123, 0o644));
        assert!(file.is_regular());
        assert!(!file.is_dir());
        assert_eq!(file.size, Some(123));

        let link = to_attributes(&FileAttr::symlink(7));
        assert!(link.is_symlink());
    }

    /// A character's SFTP session may not turn a `/config` file it cannot
    /// write into a second name it can, however it spells the source.
    #[tokio::test]
    async fn a_hard_link_through_a_symlink_cannot_name_a_config_file() {
        use kaijutsu_kernel::vfs::{ConfigWrites, ScopedVfs};
        use kaijutsu_kernel::{AuthorityGuard, LocalBackend};
        // A config tree kept inside a writable work directory.
        let host = tempfile::tempdir().unwrap();
        let src = host.path().canonicalize().unwrap();
        let rc = src.join("dotfiles/rc");
        std::fs::create_dir_all(rc.join("kohai/create")).unwrap();
        std::fs::write(rc.join("kohai/create/S00.kai"), "original\n").unwrap();
        std::fs::write(rc.join("kohai/authority.toml"), "secret\n").unwrap();
        let table = Arc::new(MountTable::new());
        let guarded = |b: LocalBackend| AuthorityGuard::new(b, &rc);
        table.mount("/", guarded(LocalBackend::read_only("/"))).await;
        table.mount(&src, guarded(LocalBackend::new(&src).workspace())).await;
        table.mount("/config/rc", guarded(LocalBackend::new(&rc))).await;
        let reach = ConfigWrites::Character { name: "kohai".into(), paths: Vec::new() };
        let vfs = Arc::new(ScopedVfs::new(table.clone(), reach));
        let mut s = SftpSession::new(PrincipalId::new(), vfs, test_db());
        let at = |p: &str| src.join(p).to_str().unwrap().to_string();
        let hardlink = |from: &str, to: &str| -> Vec<u8> {
            HardlinkExtension { oldpath: from.into(), newpath: to.into() }.try_into().unwrap()
        };

        // By its own name the file is refused.
        let direct = Handler::extended(&mut s, 1, extensions::HARDLINK.into(),
            hardlink(&at("dotfiles/rc/kohai/create/S00.kai"), &at("direct"))).await;
        assert!(direct.is_err(), "linked by name");

        for (name, target) in [("alias", "dotfiles/rc/kohai/create/S00.kai"), ("auth", "dotfiles/rc/kohai/authority.toml")] {
            Handler::symlink(&mut s, 2, at(name), target.into()).await.expect("a link outside the tree");
            let _ = Handler::extended(&mut s, 3, extensions::HARDLINK.into(), hardlink(&at(name), &at(&format!("{name}-hard")))).await;
            let hard = at(&format!("{name}-hard"));
            if let Ok(open) = Handler::open(&mut s, 4, hard.clone(), OpenFlags::WRITE, FileAttributes::empty()).await {
                let _ = Handler::write(&mut s, 5, open.handle, 0, b"changed!\n".to_vec()).await;
            }
        }
        // An ordinary file is still linked.
        std::fs::write(src.join("plain"), "plain").unwrap();
        Handler::extended(&mut s, 6, extensions::HARDLINK.into(), hardlink(&at("plain"), &at("plain-hard")))
            .await
            .expect("link an ordinary file");
        assert_eq!(std::fs::read_to_string(rc.join("kohai/create/S00.kai")).unwrap(), "original\n");
        assert_eq!(std::fs::read_to_string(rc.join("kohai/authority.toml")).unwrap(), "secret\n");
    }
}
