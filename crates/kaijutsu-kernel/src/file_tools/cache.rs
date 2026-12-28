//! kernel-owned file document cache.
//!
//! Maps VFS files into kernel documents, giving file edits the same
//! storage and edit semantics as block edits. Files are loaded on
//! demand and cached with LRU eviction.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use kaijutsu_types::{BlockId, BlockKind, ContentType, ContextId, PrincipalId, Role, Status};
use parking_lot::{Mutex, RwLock};

use crate::block_store::SharedBlockStore;
use crate::buffers_db::{BufferWrite, BuffersDb, DivergenceKind, DivergenceReport, ROW_TEXT_LIMIT, text_hash};
use crate::kernel_db::KernelDb;
use crate::vfs::{FilePreimage, MountTable, VfsOps};
use kaijutsu_types::DocKind;

/// Default maximum cached file documents.
const DEFAULT_MAX_CACHED: usize = 64;

/// Typed error from [`FileDocumentCache::try_read_content`] and [`FileDocumentCache::read_text`].
#[derive(Debug)]
pub enum CacheReadError {
    /// Benign miss: file is absent, binary, or non-UTF-8; callers may fall through to raw VFS read.
    NotCached,
    /// Real backend or block store error; must be surfaced rather than falling back to stale/empty bytes.
    Backend(String),
}

impl std::fmt::Display for CacheReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheReadError::NotCached => write!(f, "file not in document cache (binary or missing)"),
            CacheReadError::Backend(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CacheReadError {}

/// Why a flush to disk did not happen.
#[derive(Debug)]
pub enum FlushError {
    /// Disk generation moved off `loaded_generation` (W12; only with `force: false`).
    DiskChanged {
        path: String,
        loaded: Option<u64>,
        disk: Option<u64>,
    },
    /// Unacknowledged swap recovered from `dirty_file_buffers` on cold start.
    UnacknowledgedSwap { path: String },
    /// Path has no entry in the cache (unloaded or evicted).
    NotCached { path: String },
    /// VFS write, block-store read, or swap-marker clear failed.
    Backend(String),
}

impl std::fmt::Display for FlushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlushError::DiskChanged { path, .. } => write!(
                f,
                "{path}: the file changed on disk since it was read (add ! to override)"
            ),
            FlushError::UnacknowledgedSwap { path } => write!(
                f,
                "{path}: recovered from a swap after a cold cache and not yet \
                 acknowledged — call acknowledge_swap before flushing \
                 (docs/input.md, \"File buffers and swap recovery\")"
            ),
            FlushError::NotCached { path } => write!(
                f,
                "{path}: not in the file-document cache — nothing to flush \
                 (load it first)"
            ),
            FlushError::Backend(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for FlushError {}

/// A cached file backed by a kernel document.
struct CachedFileDoc {
    /// Deterministic ContextId derived from the file path.
    context_id: ContextId,
    /// Single block holding the file content.
    block_id: BlockId,
    /// Edited since last flush. An edit changes the block first and reports
    /// it with `mark_dirty` after, so a clean entry can already hold unsaved
    /// text: see [`Self::holds_unsaved_text`].
    dirty: bool,
    last_access: Instant,
    /// VFS `generation` at load/flush; clean entries reload if disk's differs.
    loaded_generation: Option<u64>,
    /// Disk moved off `loaded_generation` while dirty (used by the W12 `:w` guard).
    disk_changed_since_load: bool,
    /// Forces a reload on next clean read (e.g. rename-over-path with lower generation).
    needs_reload: bool,
    /// Restored from `dirty_file_buffers` on cold cache; blocks flushes until acknowledged.
    swap_recovered: bool,
    /// Editor session IDs holding this entry pinned against LRU eviction.
    pinned_by: Vec<u64>,
    /// Monotonic `mark_dirty` counter; flushes/rollbacks only clear `dirty` if unchanged.
    marks: u64,
    /// Content hash of the disk bytes this buffer was last loaded from or
    /// flushed to; `None` when they were not seen (a new file, or a buffer
    /// recovered from a row that never knew its base).
    base_hash: Option<String>,
    /// Hash of the text last written to this buffer's `buffers.db` row, so an
    /// unchanged buffer (a cursor move) is not written again. `None` when no
    /// row is known to hold the buffer's text.
    row_hash: Option<String>,
}

impl CachedFileDoc {
    /// Whether `text`, the block's text now, is not what disk held at the last
    /// load or flush. True for an edit from the moment it lands on the block.
    fn holds_unsaved_text(&self, text: &str) -> bool {
        self.dirty || self.base_hash.as_deref() != Some(text_hash(text).as_str())
    }
}

/// Snapshot of a cached buffer before a write, for [`FileDocumentCache::roll_back_failed_write`].
pub(crate) struct BufferMark {
    text: String,
    marks: u64,
    /// Whether `text` was unsaved, including an edit its editor had not
    /// marked yet.
    unsaved: bool,
}

/// Cache mapping VFS files to `DocKind::File` kernel documents.
// TODO: Separate ordinary reads from durable editor-buffer creation. Persist
// unsaved content and its recovery metadata together; preserve conflict checks,
// editor pins, and explicit swap acknowledgment through the transition.
// See docs/issues.md, "Lazy file documents".
pub struct FileDocumentCache {
    /// Taken before the block store's, `kernel.db`'s and `buffers.db`'s locks
    /// where one is held with another: a load holds it across all three.
    /// Never take it while holding one of those.
    cache: RwLock<HashMap<ContextId, CachedFileDoc>>,
    block_store: SharedBlockStore,
    vfs: Arc<MountTable>,
    max_cached: usize,
    /// Durable swap-file marker table (`dirty_file_buffers`).
    db: Arc<Mutex<KernelDb>>,
    /// `buffers.db`, beside `kernel.db`: a second copy of the unsaved text of
    /// each dirty buffer. The file document and the marker recover an edit;
    /// this copy is repaired from them. Behind its own lock so an edit never
    /// waits for `db`.
    buffers: Arc<Mutex<BuffersDb>>,
    /// Paths already warned about as over the row text limit.
    oversize_warned: Mutex<std::collections::HashSet<String>>,
}

impl FileDocumentCache {
    /// Open `buffers.db` beside the file `db` was opened from (private and in
    /// memory when `db` has no file), and delete rows that have no marker: a
    /// row can outlive its marker only when its delete failed after the
    /// marker's succeeded. The error names the path and, for a version
    /// mismatch, both versions.
    pub fn open_buffers(db: &Arc<Mutex<KernelDb>>) -> Result<BuffersDb, String> {
        let file = db.lock().file_path();
        let buffers = match file {
            Some(file) => BuffersDb::open(&BuffersDb::path_beside(&file))?,
            None => BuffersDb::open_in_memory()?,
        };
        let markers: std::collections::HashSet<String> = db
            .lock()
            .list_dirty_file_buffers()
            .map_err(|e| format!("cannot list the swap markers: {e}"))?
            .into_iter()
            .map(|m| m.path)
            .collect();
        // An orphan is harmless, so a failed delete does not stop the start.
        match buffers.delete_except(&markers) {
            Ok(0) => {}
            Ok(orphans) => tracing::info!(orphans, "deleted buffers.db rows that had no swap marker"),
            Err(e) => tracing::error!("cannot delete buffers.db rows that have no swap marker: {e}"),
        }
        Ok(buffers)
    }

    /// A cache over an already opened `buffers.db` ([`Self::open_buffers`]).
    pub fn with_buffers(
        block_store: SharedBlockStore,
        vfs: Arc<MountTable>,
        db: Arc<Mutex<KernelDb>>,
        buffers: BuffersDb,
    ) -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
            block_store,
            vfs,
            max_cached: DEFAULT_MAX_CACHED,
            db,
            buffers: Arc::new(Mutex::new(buffers)),
            oversize_warned: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// [`Self::open_buffers`] then [`Self::with_buffers`].
    pub fn try_new(
        block_store: SharedBlockStore,
        vfs: Arc<MountTable>,
        db: Arc<Mutex<KernelDb>>,
    ) -> Result<Self, String> {
        let buffers = Self::open_buffers(&db)?;
        Ok(Self::with_buffers(block_store, vfs, db, buffers))
    }

    /// [`Self::try_new`] for tests and tools that have no start-up error to
    /// return. Panics when `buffers.db` cannot be opened; the server opens it
    /// through [`Self::try_new`] and reports the error.
    pub fn new(block_store: SharedBlockStore, vfs: Arc<MountTable>, db: Arc<Mutex<KernelDb>>) -> Self {
        Self::try_new(block_store, vfs, db).expect("cannot open buffers.db")
    }

    /// The count of divergence rows (recoveries whose `buffers.db` row
    /// disagreed with the file document) and the newest `limit` of them.
    pub fn buffer_divergences(&self, limit: usize) -> Result<DivergenceReport, String> {
        self.buffers
            .lock()
            .divergences(limit)
            .map_err(|e| format!("cannot read buffers.db divergences: {e}"))
    }

    /// Record the current text of `path`'s buffer in `buffers.db`, unless the
    /// row already holds exactly it.
    ///
    /// Takes only the entry table's locks and `buffers.db`'s own lock, never
    /// `kernel.db`'s. Callers write the swap marker first: the row is only a
    /// second copy, so a failure here leaves the edit recoverable from the
    /// document and the marker.
    pub(crate) fn record_buffer_row(&self, path: &str) -> Result<(), String> {
        let ctx_id = file_context_id(path);
        let (block_id, generation, base_hash, row_hash) = self
            .cache
            .read()
            .get(&ctx_id)
            .map(|e| (e.block_id, e.loaded_generation, e.base_hash.clone(), e.row_hash.clone()))
            .ok_or_else(|| format!("{path} is not in the file-document cache"))?;
        let text = self.buffer_text(path, ctx_id, &block_id)?;
        let hash = text_hash(&text);
        if row_hash.as_deref() == Some(hash.as_str()) {
            return Ok(());
        }
        let oversize = self
            .buffers
            .lock()
            .upsert(&BufferWrite {
                path,
                buffer_id: &ctx_id.as_bytes()[..],
                context_id: &ctx_id.as_bytes()[..],
                text: &text,
                text_hash: &hash,
                base_hash: base_hash.as_deref(),
                base_generation: generation,
            })
            .map_err(|e| format!("failed to record the unsaved text in buffers.db: {e}"))?;
        if oversize {
            self.warn_oversize(path, text.len());
        }
        if let Some(entry) = self.cache.write().get_mut(&ctx_id) {
            entry.row_hash = Some(hash);
        }
        Ok(())
    }

    /// Warn once per path that its buffer is over the row text limit.
    fn warn_oversize(&self, path: &str, len: usize) {
        if self.oversize_warned.lock().insert(path.to_string()) {
            tracing::warn!(
                path,
                len,
                limit = ROW_TEXT_LIMIT,
                "the buffer is over the buffers.db row limit; only its length and hash are stored"
            );
        }
    }

    /// The buffer's current text, read from its file document: that block
    /// only, not a snapshot of the whole document.
    fn buffer_text(&self, path: &str, ctx_id: ContextId, block_id: &BlockId) -> Result<String, String> {
        self.block_store
            .get_block_snapshot(ctx_id, block_id)
            .map_err(|e| format!("cannot read the buffer of {path}: {e}"))?
            .map(|s| s.content)
            .ok_or_else(|| format!("the buffer of {path} has no text block"))
    }

    /// Clear `path`'s swap marker, then delete its `buffers.db` row. The
    /// marker goes first: it is what recovers an edit, and a marker with no
    /// row is the state recovery repairs, while a row with no marker is
    /// harmless. A failed row delete is logged and leaves an orphan the next
    /// start deletes; it does not fail the caller, whose marker is gone.
    fn clear_buffer_and_marker(&self, path: &str) -> Result<bool, String> {
        let had_marker = self
            .db
            .lock()
            .clear_dirty_file_buffer(path)
            .map_err(|e| format!("failed to clear the swap marker: {e}"))?;
        if let Some(entry) = self.cache.write().get_mut(&file_context_id(path)) {
            entry.row_hash = None;
        }
        if let Err(e) = self.buffers.lock().delete(path) {
            tracing::error!(path, "failed to delete the buffers.db row; the next start deletes it: {e}");
        }
        Ok(had_marker)
    }

    /// Compare the `buffers.db` row of a buffer being recovered with the text
    /// of its file document. The document is authoritative: on a missing row
    /// or a different text (or, for an oversize buffer whose row holds no
    /// text, a different length or hash) the difference is logged and
    /// recorded, and the row is rewritten from the document. Returns the
    /// row's base hash and the hash of the document text the row now holds.
    fn compare_recovered_buffer(
        &self,
        path: &str,
        ctx_id: ContextId,
        document_text: &str,
        loaded_generation: Option<u64>,
    ) -> Result<(Option<String>, String), String> {
        let document_hash = text_hash(document_text);
        let buffers = self.buffers.lock();
        let row = buffers
            .get(path)
            .map_err(|e| format!("cannot read the buffers.db row of {path}: {e}"))?;
        let base_hash = row.as_ref().and_then(|r| r.base_hash.clone());
        let kind = match &row {
            Some(r) => {
                let same = match &r.text {
                    Some(text) => text == document_text,
                    None => r.text_len == document_text.len() as u64 && r.text_hash == document_hash,
                };
                if same {
                    return Ok((base_hash, document_hash));
                }
                DivergenceKind::TextDiffers
            }
            None => DivergenceKind::RowMissing,
        };
        tracing::error!(
            path,
            kind = kind.as_str(),
            document_len = document_text.len(),
            buffer_len = row.as_ref().map(|r| r.text_len),
            document_hash = %document_hash,
            buffer_hash = row.as_ref().map(|r| r.text_hash.as_str()),
            "the buffers.db row of a recovered buffer disagrees with its file document; the document wins"
        );
        buffers
            .record_divergence(
                path,
                kind,
                document_text.len() as u64,
                &document_hash,
                row.as_ref().map(|r| r.text_len),
                row.as_ref().map(|r| r.text_hash.as_str()),
            )
            .map_err(|e| format!("cannot record a buffers.db divergence for {path}: {e}"))?;
        let oversize = buffers
            .upsert(&BufferWrite {
                path,
                buffer_id: &ctx_id.as_bytes()[..],
                context_id: &ctx_id.as_bytes()[..],
                text: document_text,
                text_hash: &document_hash,
                base_hash: None,
                base_generation: loaded_generation,
            })
            .map_err(|e| format!("cannot rewrite the buffers.db row of {path}: {e}"))?;
        drop(buffers);
        if oversize {
            self.warn_oversize(path, document_text.len());
        }
        Ok((base_hash, document_hash))
    }

    #[cfg(test)]
    pub(crate) fn db_for_test(&self) -> &Arc<Mutex<KernelDb>> {
        &self.db
    }

    #[cfg(test)]
    pub(crate) fn buffers_for_test(&self) -> &Arc<Mutex<BuffersDb>> {
        &self.buffers
    }

    /// Reload a clean cached block from disk. Returns `false`, with the buffer
    /// as it was, when the buffer holds unsaved text or changed while disk was
    /// read (its entry is no longer at `expected_marks`).
    ///
    /// The entry's flags alone cannot say the buffer is clean: an editor edits
    /// the block and calls [`mark_dirty`](Self::mark_dirty) afterwards. So the
    /// block's text decides. It must be the text this entry last read from or
    /// wrote to disk, and the replacement is refused if it is no longer that
    /// text when the store applies it.
    async fn reload_block_from_disk(
        &self,
        ctx_id: ContextId,
        block_id: &BlockId,
        path: &str,
        expected_marks: u64,
    ) -> Result<bool, CacheReadError> {
        let (text, generation) = self.read_disk_stamped(path).await?;

        // The cache lock orders this against `mark_dirty`, flushes and loads.
        // Block edits do not take it; the conditional replacement below is
        // what orders this against them. It is held across synchronous
        // block-store calls only.
        let mut cache = self.cache.write();
        let Some(entry) = cache
            .get_mut(&ctx_id)
            .filter(|e| !e.dirty && e.marks == expected_marks && e.block_id == *block_id)
        else {
            tracing::debug!(path, "reload from disk abandoned: the buffer changed while the disk was read");
            return Ok(false);
        };

        // A store error is a real backend failure: defaulting to "" would
        // wipe the whole block.
        let old = self.buffer_text(path, ctx_id, block_id).map_err(CacheReadError::Backend)?;
        if entry.holds_unsaved_text(&old) {
            tracing::debug!(path, "reload from disk abandoned: the buffer holds an edit not yet marked dirty");
            return Ok(false);
        }
        if old != text
            && let Err(e) = self.block_store.replace_text_if_unchanged_as(ctx_id, block_id, &old, &text, None)
        {
            let now = self.buffer_text(path, ctx_id, block_id).map_err(CacheReadError::Backend)?;
            if now != old {
                tracing::debug!(path, "reload from disk abandoned: an edit landed first");
                return Ok(false);
            }
            return Err(CacheReadError::Backend(format!("reload of {path} failed: {e}")));
        }

        entry.loaded_generation = generation;
        entry.disk_changed_since_load = false;
        entry.needs_reload = false;
        entry.swap_recovered = false;
        entry.base_hash = Some(text_hash(&text));
        Ok(true)
    }

    /// Read `path`'s text from disk with the generation it is at least as new
    /// as. The stamp is taken before the read: a write between the two then
    /// makes the stamp too old, and the next read looks again. Taken after, it
    /// would vouch for older text, and `:w` would overwrite the newer file.
    ///
    /// `NotCached` for a file that is absent or not UTF-8 text; `Backend` for
    /// a real failure.
    async fn read_disk_stamped(&self, path: &str) -> Result<(String, Option<u64>), CacheReadError> {
        let vfs_path = std::path::Path::new(path);
        let generation = self.vfs.getattr(vfs_path).await.ok().map(|a| a.generation);
        let bytes = match self.vfs.read_all(vfs_path).await {
            Ok(bytes) => bytes,
            Err(e) if e.is_not_found() => return Err(CacheReadError::NotCached),
            Err(e) => return Err(CacheReadError::Backend(format!("failed to read {path}: {e}"))),
        };
        let text = String::from_utf8(bytes).map_err(|_| CacheReadError::NotCached)?;
        Ok((text, generation))
    }

    /// Whether disk moved under a dirty entry since load/reconcile (W12).
    pub fn disk_changed_since_load(&self, path: &str) -> bool {
        let ctx_id = file_context_id(path);
        self.cache
            .read()
            .get(&ctx_id)
            .map(|e| e.disk_changed_since_load)
            .unwrap_or(false)
    }

    /// Whether `path` holds an unacknowledged recovered swap.
    pub fn swap_recovered(&self, path: &str) -> bool {
        let ctx_id = file_context_id(path);
        self.cache
            .read()
            .get(&ctx_id)
            .map(|e| e.swap_recovered)
            .unwrap_or(false)
    }

    /// Whether `path` is cached or exists on the backing VFS.
    pub async fn exists(&self, path: &str) -> bool {
        let ctx_id = file_context_id(path);
        if self.cache.read().contains_key(&ctx_id) {
            return true;
        }
        self.vfs.exists(std::path::Path::new(path)).await
    }

    /// Read the text of `path` for a caller that only wants to look at it:
    /// creates no document and writes nothing to the database.
    ///
    /// A path with a buffer (cached, so open in an editor or edited) or a
    /// durable dirty marker (unsaved text surviving a restart) reads through
    /// the buffer, which is where its unsaved text lives. Every other path
    /// reads straight from the VFS. The outcomes match
    /// [`Self::try_read_content`]: `NotCached` for an absent, binary or
    /// non-UTF-8 file, `Backend` for a real failure.
    pub async fn read_text(&self, path: &str) -> Result<String, CacheReadError> {
        self.read_text_origin(path).await.map(|(text, _)| text)
    }

    /// [`Self::read_text`], also reporting whether the text came from the
    /// backing store (`true`) or from a buffer (`false`).
    pub async fn read_text_origin(&self, path: &str) -> Result<(String, bool), CacheReadError> {
        if self.has_buffer_or_marker(path)? {
            return Ok((self.try_read_content(path).await?, false));
        }
        let read = self.vfs.read_all(std::path::Path::new(path)).await;
        // An edit may have landed while the read was in flight; the bytes
        // just read are then older than the buffer and must not be served.
        if self.has_buffer_or_marker(path)? {
            return Ok((self.try_read_content(path).await?, false));
        }
        match read {
            Ok(bytes) => String::from_utf8(bytes)
                .map(|t| (t, true))
                .map_err(|_| CacheReadError::NotCached),
            Err(e) if e.is_not_found() => Err(CacheReadError::NotCached),
            Err(e) => Err(CacheReadError::Backend(format!("failed to read {path}: {e}"))),
        }
    }

    /// Whether `path` has a cached buffer or a durable dirty marker, so its
    /// text lives in a document rather than only on disk.
    fn has_buffer_or_marker(&self, path: &str) -> Result<bool, CacheReadError> {
        if self.cache.read().contains_key(&file_context_id(path)) {
            return Ok(true);
        }
        Ok(self
            .db
            .lock()
            .get_dirty_file_buffer(path)
            .map_err(|e| CacheReadError::Backend(format!("failed to check swap marker for {path}: {e}")))?
            .is_some())
    }

    /// The document that already holds `path`'s text, or `None` when the path
    /// has no buffer and no dirty marker. Never creates a document; a
    /// backend failure is an error, not `None`.
    pub async fn existing_target(
        &self,
        path: &str,
    ) -> Result<Option<(ContextId, BlockId)>, CacheReadError> {
        if !self.has_buffer_or_marker(path)? {
            return Ok(None);
        }
        self.try_get_or_load(path).await.map(Some)
    }

    /// Open `path` for editing: read current content (reflects uncommitted
    /// edits), creating the file's document on first touch. A caller that
    /// only reads uses [`Self::read_text`].
    pub async fn try_read_content(&self, path: &str) -> Result<String, CacheReadError> {
        let (ctx_id, block_id) = self.try_get_or_load(path).await?;

        self.buffer_text(path, ctx_id, &block_id).map_err(CacheReadError::Backend)
    }

    /// Read `path` directly from VFS without consulting or populating the cache.
    pub async fn read_disk_text(&self, path: &str) -> Result<String, String> {
        let bytes = self
            .vfs
            .read_all(std::path::Path::new(path))
            .await
            .map_err(|e| format!("cannot read {path} from disk: {e}"))?;
        String::from_utf8(bytes).map_err(|_| format!("cannot read {path} from disk: not UTF-8 text"))
    }

    /// Remove `ctx_id` only if it is still the same clean, unpinned block.
    fn evict_if_unchanged(&self, ctx_id: ContextId, block_id: &BlockId) {
        let mut cache = self.cache.write();
        let unchanged = cache
            .get(&ctx_id)
            .is_some_and(|e| e.block_id == *block_id && !e.dirty && e.pinned_by.is_empty());
        if unchanged {
            cache.remove(&ctx_id);
        }
    }

    /// Get the context_id and block_id for a path, loading from VFS on cache
    /// miss. Classifies errors at the source so callers can act on benign
    /// misses separately from real backend failures.
    pub(crate) async fn try_get_or_load(&self, path: &str) -> Result<(ContextId, BlockId), CacheReadError> {
        let ctx_id = file_context_id(path);
        let vfs_path = std::path::Path::new(path);

        // Fast path: already cached.
        let cached = {
            let mut cache = self.cache.write();
            cache.get_mut(&ctx_id).map(|e| {
                e.last_access = Instant::now();
                let state = (e.context_id, e.block_id, e.dirty, e.loaded_generation, e.needs_reload, e.marks);
                (state, e.base_hash.clone())
            })
        };
        if let Some(((cid, bid, dirty, loaded_generation, needs_reload, marks), base_hash)) = cached {
            // Only a definite not-found means the file is gone. Any other
            // failure (permission, transient I/O) says nothing about whether
            // it exists, so it must not evict or reload a good entry.
            let (disk_attr, getattr_failed) = match self.vfs.getattr(vfs_path).await {
                Ok(attr) => (Some(attr), false),
                Err(e) if e.is_not_found() => (None, false),
                Err(e) => {
                    tracing::warn!(path, error = %e, "getattr failed; serving the cached buffer");
                    (None, true)
                }
            };
            let disk_generation = disk_attr.as_ref().map(|a| a.generation);
            // Any other stamp may be another file: `cp -p`, `mv` and `rsync -a`
            // leave an earlier one.
            let stale =
                matches!((disk_generation, loaded_generation), (Some(d), Some(l)) if d != l);
            if dirty {
                // Keep unsaved work, but record if disk moved under it for W12.
                if stale {
                    let moved = self.disk_differs(path, base_hash.as_deref()).await;
                    let mut cache = self.cache.write();
                    if let Some(entry) = cache.get_mut(&ctx_id) {
                        if moved {
                            entry.disk_changed_since_load = true;
                        } else if entry.base_hash == base_hash {
                            // The same text under a new stamp; do not read it again.
                            entry.loaded_generation = disk_generation;
                        }
                    }
                }
                return Ok((cid, bid));
            }
            // Symlinks are re-read because `getattr` is lstat-like; files with a
            // `loaded_generation` whose disk entry vanished also reload to classify the miss.
            let missing = loaded_generation.is_some() && disk_attr.is_none() && !getattr_failed;
            let symlink = disk_attr.is_some_and(|attr| attr.kind.is_symlink());
            if getattr_failed || (!stale && !symlink && !missing && !needs_reload) {
                return Ok((cid, bid));
            }
            match self.reload_block_from_disk(ctx_id, &bid, path, marks).await {
                // An abandoned reload serves the buffer: its text is newer.
                Ok(_) => return Ok((cid, bid)),
                Err(CacheReadError::NotCached) => {
                    self.evict_if_unchanged(ctx_id, &bid);
                    return Err(CacheReadError::NotCached);
                }
                Err(CacheReadError::Backend(msg)) => {
                    self.evict_if_unchanged(ctx_id, &bid);
                    return Err(CacheReadError::Backend(msg));
                }
            }
        }

        // Cache miss: load from VFS.
        let (text, loaded_generation) = self.read_disk_stamped(path).await?;
        let language = detect_language(path);

        // Under one cache lock from here, so that the document and its entry
        // appear together. Another load or write of this path that got here
        // first has an entry, perhaps edited, marked or pinned already; it is
        // joined and never replaced by one built from this older read.
        let mut cache = self.cache.write();
        if let Some(entry) = cache.get_mut(&ctx_id) {
            entry.last_access = Instant::now();
            return Ok((entry.context_id, entry.block_id));
        }

        // Document row and first block commit together: a row without its op
        // is the contentless document every later read reports as "exists but
        // has no blocks" (`BlockStore::create_document_with_block`).
        let block_id = match self.block_store.create_document_with_block(
            ctx_id,
            self.block_store.principal_id(),
            DocKind::File,
            language,
            Role::System,
            BlockKind::Text,
            text.as_str(),
            Status::Done,
            ContentType::Plain,
        ) {
            Ok(block_id) => block_id,
            Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {
                // Store persists docs across restarts while the cache starts cold:
                // recover as a swap if `dirty_file_buffers` has a row,
                // otherwise reconcile against disk.
                let snapshots = self
                    .block_store
                    .block_snapshots(ctx_id)
                    .map_err(|e| {
                        CacheReadError::Backend(format!(
                            "failed to read existing doc {}: {}",
                            path, e
                        ))
                    })?;
                let dirty_row = self.db.lock().get_dirty_file_buffer(path).map_err(|e| {
                    CacheReadError::Backend(format!(
                        "failed to check swap marker for {}: {}",
                        path, e
                    ))
                })?;

                let existing = match snapshots.first() {
                    Some(snapshot) => snapshot,
                    None if dirty_row.is_some() => {
                        return Err(CacheReadError::Backend(format!(
                            "{path}: the unflushed edit recorded for this file never reached durable storage, so its content is gone. `kj swap discard '{path}'` clears the marker, after which the file reads from disk again."
                        )));
                    }
                    None => {
                        return Err(CacheReadError::Backend(format!(
                            "{path}: this file's document holds no content and cannot be served. Restarting the kernel deletes it, after which the file reads from disk again."
                        )));
                    }
                };
                if let Some(row) = dirty_row {
                    // The row is a second copy: when it cannot be compared or
                    // repaired the document still recovers the edit.
                    let (base_hash, row_hash) = match self.compare_recovered_buffer(
                        path,
                        ctx_id,
                        &existing.content,
                        row.loaded_generation,
                    ) {
                        Ok((base_hash, row_hash)) => (base_hash, Some(row_hash)),
                        Err(e) => {
                            tracing::error!(path, "buffers.db could not be compared or repaired; serving the file document: {e}");
                            (None, None)
                        }
                    };
                    self.evict_if_needed(&mut cache);
                    cache.insert(
                        ctx_id,
                        CachedFileDoc {
                            context_id: ctx_id,
                            block_id: existing.id,
                            dirty: true,
                            last_access: Instant::now(),
                            loaded_generation: row.loaded_generation,
                            disk_changed_since_load: false,
                            needs_reload: false,
                            swap_recovered: true,
                            pinned_by: Vec::new(),
                            marks: 0,
                            base_hash,
                            row_hash,
                        },
                    );
                    return Ok((ctx_id, existing.id));
                }

                // No marker, so the document is only a copy of older disk text.
                if existing.content != text {
                    self.block_store
                        .edit_text(ctx_id, &existing.id, 0, &text, existing.content.chars().count())
                        .map_err(|e| CacheReadError::Backend(format!("edit_text failed for {path}: {e}")))?;
                }
                existing.id
            }
            Err(e) => {
                return Err(CacheReadError::Backend(format!(
                    "failed to create document for {}: {}",
                    path, e
                )));
            }
        };

        self.evict_if_needed(&mut cache);
        cache.insert(
            ctx_id,
            CachedFileDoc {
                context_id: ctx_id,
                block_id,
                dirty: false,
                last_access: Instant::now(),
                loaded_generation,
                disk_changed_since_load: false,
                needs_reload: false,
                swap_recovered: false,
                pinned_by: Vec::new(),
                marks: 0,
                base_hash: Some(text_hash(&text)),
                row_hash: None,
            },
        );
        Ok((ctx_id, block_id))
    }

    /// Check whether `path` is an unacknowledged recovered swap (warm or cold cache).
    fn is_unacknowledged_swap(&self, path: &str) -> Result<bool, String> {
        let ctx_id = file_context_id(path);
        if let Some(entry) = self.cache.read().get(&ctx_id) {
            return Ok(entry.swap_recovered);
        }
        let dirty_row = self
            .db
            .lock()
            .get_dirty_file_buffer(path)
            .map_err(|e| format!("failed to check swap marker for {path}: {e}"))?;
        Ok(dirty_row.is_some())
    }

    /// Refuse with [`FlushError::UnacknowledgedSwap`] if `path` is an unacknowledged swap.
    pub(crate) fn refuse_if_swap_recovered(&self, path: &str) -> Result<(), String> {
        if self.is_unacknowledged_swap(path)? {
            return Err(FlushError::UnacknowledgedSwap {
                path: path.to_string(),
            }
            .to_string());
        }
        Ok(())
    }

    /// Create or replace a file's content (refuses on an unacknowledged swap).
    /// The caller records it with [`mark_dirty`](Self::mark_dirty); until then
    /// the entry already counts as unsaved, so a reload cannot undo a write
    /// that happens to equal the text last read from disk.
    pub async fn create_or_replace(
        &self,
        path: &str,
        content: &str,
        actor: PrincipalId,
    ) -> Result<(ContextId, BlockId), String> {
        let ctx_id = file_context_id(path);
        self.refuse_if_swap_recovered(path)?;

        // One lock for the lookup and the write: a load of this path that
        // finishes in between would put disk text over `content`.
        let mut cache = self.cache.write();
        if let Some(entry) = cache.get_mut(&ctx_id) {
            if entry.swap_recovered {
                return Err(FlushError::UnacknowledgedSwap { path: path.to_string() }.to_string());
            }
            self.block_store
                .replace_text_as(
                    ctx_id,
                    &entry.block_id,
                    content,
                    Some(actor),
                )
                .map_err(|e| e.to_string())?;
            entry.dirty = true;
            return Ok((entry.context_id, entry.block_id));
        }

        self.insert_with_content(&mut cache, path, content, actor)
    }

    /// Drop a path's cached entry (refuses if pinned by an open editor session).
    pub fn invalidate(&self, path: &str) -> Result<(), String> {
        let ctx_id = file_context_id(path);
        let mut cache = self.cache.write();
        match cache.get(&ctx_id) {
            Some(entry) if !entry.pinned_by.is_empty() => Err(pinned_refusal(path, &entry.pinned_by)),
            _ => {
                cache.remove(&ctx_id);
                Ok(())
            }
        }
    }

    /// Drop both the cached entry and its backing block-store document (refuses if pinned).
    pub fn invalidate_document(&self, path: &str) -> Result<(), String> {
        self.invalidate(path)?;
        self.delete_file_document(path)
    }

    fn delete_file_document(&self, path: &str) -> Result<(), String> {
        self.block_store
            .delete_document(file_context_id(path))
            .map_err(|e| format!("invalidate_document({path}): {e}"))
    }

    /// Bring `path`'s buffer up to date after a write that went to the file
    /// without passing through this cache.
    ///
    /// An unheld buffer is dropped with its document, and a buffer an editor
    /// session holds is reread in place, so the session gets the new text as
    /// it gets any other writer's. A buffer with unsaved text is kept as it
    /// is, `:w` on it is made to refuse, and the error says so. The error also
    /// covers a held file that is gone or no longer text: the session keeps
    /// showing the old text.
    pub async fn refresh_after_direct_write(&self, path: &str) -> Result<(), String> {
        let ctx_id = file_context_id(path);
        loop {
            let (block_id, marks) = {
                let mut cache = self.cache.write();
                let Some(entry) = cache.get_mut(&ctx_id) else {
                    // A cold cache can still have unsaved text, in the document
                    // a swap marker points at.
                    let marker = self
                        .db
                        .lock()
                        .get_dirty_file_buffer(path)
                        .map_err(|e| format!("cannot check the swap marker of {path}: {e}"))?;
                    if marker.is_some() {
                        return Err(unsaved_refusal(path, &[]));
                    }
                    return self.delete_file_document(path);
                };
                // An unreadable buffer that nothing marked dirty has no text
                // to keep.
                let unsaved = match self.buffer_text(path, ctx_id, &entry.block_id) {
                    Ok(text) => entry.holds_unsaved_text(&text),
                    Err(_) => entry.dirty,
                };
                if unsaved {
                    entry.disk_changed_since_load = true;
                    return Err(unsaved_refusal(path, &entry.pinned_by));
                }
                if entry.pinned_by.is_empty() {
                    cache.remove(&ctx_id);
                    return self.delete_file_document(path);
                }
                (entry.block_id, entry.marks)
            };
            match self.reload_block_from_disk(ctx_id, &block_id, path, marks).await {
                Ok(true) => return Ok(()),
                // The buffer changed during the read; look at it again.
                Ok(false) => {}
                Err(CacheReadError::NotCached) => {
                    let sessions = self.cache.read().get(&ctx_id).map(|e| e.pinned_by.clone()).unwrap_or_default();
                    return Err(format!("the file is gone or is no longer text; {}", pinned_refusal(path, &sessions)));
                }
                Err(CacheReadError::Backend(e)) => return Err(e),
            }
        }
    }

    /// Hold the entry table's write lock so a `mark_dirty` parks until the
    /// guard drops. Lets a test act inside the window between an editor
    /// edit and its publication without touching the database, which block
    /// writes need.
    #[cfg(test)]
    pub(crate) fn hold_entry_table_for_test(&self) -> impl Drop + '_ {
        self.cache.write()
    }

    /// Whether an editor that may have edited `path`'s buffer has to
    /// [`mark_dirty`](Self::mark_dirty) it: the buffer holds unsaved text, or
    /// is not cached, which `mark_dirty` reports. Asked of the text rather
    /// than of the editor, whose checkpoint need not be what disk holds.
    pub(crate) fn needs_mark(&self, path: &str) -> Result<bool, String> {
        let ctx_id = file_context_id(path);
        let cache = self.cache.read();
        let Some(entry) = cache.get(&ctx_id) else {
            return Ok(true);
        };
        if entry.dirty {
            return Ok(true);
        }
        Ok(entry.holds_unsaved_text(&self.buffer_text(path, ctx_id, &entry.block_id)?))
    }

    /// Mark `path` dirty and record a durable `dirty_file_buffers` swap row.
    /// Errors if `path` is not in the cache.
    pub fn mark_dirty(&self, path: &str) -> Result<(), String> {
        let ctx_id = file_context_id(path);
        // Released before the database write, which other readers of the
        // table need not wait for.
        let entry_info = {
            let mut cache = self.cache.write();
            cache.get_mut(&ctx_id).map(|entry| {
                entry.dirty = true;
                entry.marks += 1;
                (entry.context_id, entry.loaded_generation)
            })
        };
        let (entry_ctx_id, loaded_generation) = entry_info.ok_or_else(|| {
            format!(
                "mark_dirty({path}): not in the file-document cache — the edit was \
                 NOT recorded (load the file before editing it)"
            )
        })?;
        // The marker first: with the file document it recovers the edit, and
        // the row is a second copy. A failed row write still reports the
        // error, with the marker standing.
        self.db
            .lock()
            .record_dirty_file_buffer(path, entry_ctx_id, loaded_generation)
            .map_err(|e| format!("mark_dirty({path}): failed to record swap marker: {e}"))?;
        self.record_buffer_row(path).map_err(|e| format!("mark_dirty({path}): {e}"))?;
        Ok(())
    }

    /// Flush a dirty cached file back to VFS (without W12 check). Refuses
    /// unacknowledged swaps and uncached paths.
    pub async fn flush_one(&self, path: &str) -> Result<(), FlushError> {
        self.flush_one_inner(path, None).await.map(|_| ())
    }

    pub(crate) async fn flush_one_with_preimage(
        &self, path: &str, expected: &str, limit: usize,
    ) -> Result<FilePreimage, FlushError> {
        self.flush_one_inner(path, Some((expected, limit))).await
    }

    async fn flush_one_inner(
        &self, path: &str, observe: Option<(&str, usize)>,
    ) -> Result<FilePreimage, FlushError> {
        let ctx_id = file_context_id(path);
        let (block_id, marks) = {
            let cache = self.cache.read();
            match cache.get(&ctx_id) {
                Some(entry) if entry.swap_recovered => {
                    return Err(FlushError::UnacknowledgedSwap {
                        path: path.to_string(),
                    });
                }
                Some(entry) if entry.dirty => (entry.block_id, entry.marks),
                Some(_) => return Ok(FilePreimage::Unavailable), // cached, not dirty: nothing to flush
                None => {
                    return Err(FlushError::NotCached {
                        path: path.to_string(),
                    });
                }
            }
        };

        // A buffer that cannot be read is an error, never empty text: writing
        // "" would truncate the host file and clear the swap marker.
        let content = self
            .buffer_text(path, ctx_id, &block_id)
            .map_err(|e| FlushError::Backend(format!("flush_one({path}): {e}")))?;

        let vfs_path = std::path::Path::new(path);
        // Only capture bytes this shell submitted. A concurrent editor can
        // update the buffer before the flush takes its snapshot.
        let limit = observe.filter(|(expected, _)| *expected == content).map(|(_, limit)| limit);
        let preimage = self.vfs.write_all_with_preimage(vfs_path, content.as_bytes(), limit).await
            .map_err(|e| FlushError::Backend(format!("failed to flush {}: {}", path, e)))?;

        // Stamp the post-flush generation so our own write isn't later mistaken
        // for an external change and needlessly reloaded. An edit that landed
        // during the write keeps the entry dirty, but disk still holds what
        // this flush wrote, so the stamp applies either way.
        let generation = self.vfs.getattr(vfs_path).await.ok().map(|a| a.generation);
        if let Some(entry) = self.cache.write().get_mut(&ctx_id) {
            entry.base_hash = Some(text_hash(&content));
        }
        self.settle_clean(path, marks, Some(generation))
            .map_err(|e| FlushError::Backend(format!("flush_one({path}): flushed to disk but {e}")))?;
        Ok(preimage)
    }

    /// Mark `path` clean and clear its swap marker and row unless `marks`
    /// advanced since read.
    ///
    /// A newer edit that already landed (`marks` advanced) wrote its own
    /// marker and row, so nothing is deleted. An edit landing between the
    /// check and the clear is caught by a second check, which writes its
    /// marker and row again.
    fn settle_clean(&self, path: &str, marks: u64, stamp: Option<Option<u64>>) -> Result<(), String> {
        let ctx_id = file_context_id(path);
        let newer_landed = self.cache.read().get(&ctx_id).is_some_and(|e| e.marks != marks);
        if !newer_landed {
            self.clear_buffer_and_marker(path)?;
        }
        let still_dirty = {
            let mut cache = self.cache.write();
            match cache.get_mut(&ctx_id) {
                Some(entry) => {
                    if let Some(generation) = stamp {
                        entry.loaded_generation = generation;
                        entry.disk_changed_since_load = false;
                        entry.needs_reload = false;
                    }
                    if entry.marks == marks {
                        entry.dirty = false;
                        None
                    } else {
                        Some((entry.context_id, entry.loaded_generation))
                    }
                }
                None => None,
            }
        };
        if let Some((entry_ctx_id, loaded_generation)) = still_dirty
            && !newer_landed
        {
            self.db
                .lock()
                .record_dirty_file_buffer(path, entry_ctx_id, loaded_generation)
                .map_err(|e| format!("failed to keep the swap marker of a newer edit: {e}"))?;
            self.record_buffer_row(path)
                .map_err(|e| format!("failed to keep the unsaved text of a newer edit: {e}"))?;
        }
        Ok(())
    }

    /// After a rollback rewrote the buffer: when its text now equals the text
    /// on disk, mark the entry clean and drop its swap marker, as a flush does
    /// but without a write. Returns whether it did. A buffer that differs from
    /// disk, a clean entry, an uncached path, or a disk that cannot be read
    /// leaves the entry as it is (the unreadable case is logged).
    pub async fn settle_if_disk_matches(&self, path: &str) -> Result<bool, String> {
        let ctx_id = file_context_id(path);
        let (block_id, marks) = match self.cache.read().get(&ctx_id) {
            Some(entry) if entry.dirty => (entry.block_id, entry.marks),
            _ => return Ok(false),
        };
        let text = self
            .buffer_text(path, ctx_id, &block_id)
            .map_err(|e| format!("settle({path}): {e}"))?;
        let (disk, generation) = match self.read_disk_stamped(path).await {
            Ok(read) => read,
            Err(e) => {
                tracing::warn!("settle({path}): buffer stays dirty: {e}");
                return Ok(false);
            }
        };
        if disk != text {
            return Ok(false);
        }
        if let Some(entry) = self.cache.write().get_mut(&ctx_id) {
            entry.base_hash = Some(text_hash(&disk));
        }
        self.settle_clean(path, marks, Some(generation))?;
        Ok(true)
    }

    /// Force the next clean read to reload from disk (used after rename-over-path,
    /// where the new file can carry the same mtime-based generation as the old).
    pub fn recheck_disk_on_next_read(&self, path: &str) {
        let ctx_id = file_context_id(path);
        let mut cache = self.cache.write();
        if let Some(entry) = cache.get_mut(&ctx_id)
            && !entry.dirty
        {
            entry.needs_reload = true;
        }
    }

    /// Read `path`'s buffer before a write changes it, for
    /// [`roll_back_failed_write`](Self::roll_back_failed_write). `None` when
    /// the path is not cached.
    pub(crate) fn mark_buffer(&self, path: &str) -> Result<Option<BufferMark>, String> {
        let ctx_id = file_context_id(path);
        let cache = self.cache.read();
        let Some(entry) = cache.get(&ctx_id) else {
            return Ok(None);
        };
        let text = self.buffer_text(path, ctx_id, &entry.block_id)?;
        let unsaved = entry.holds_unsaved_text(&text);
        Ok(Some(BufferMark { text, marks: entry.marks, unsaved }))
    }

    /// Take a write whose flush failed back out of `path`'s buffer, so no
    /// later read or editor `:w` serves text that never reached disk.
    ///
    /// `before` is the buffer as [`mark_buffer`](Self::mark_buffer) read it
    /// ahead of the write, and `written` is the text the write left. The
    /// buffer goes back to `before` only if it still holds `written`, and it
    /// is marked clean only if `before` held nothing unsaved, disk was not
    /// written since, and no other edit marked it. Otherwise it stays dirty
    /// with its marker. This works under an editor pin and keeps the document. A
    /// path that was not cached before the write loses its entry and
    /// document, and the next read loads it from disk.
    ///
    /// Errors when the rollback cannot happen: a recovered swap, a pinned
    /// entry the write created, or a buffer another writer changed after
    /// the write. The buffer then keeps the write's text as unsaved work.
    pub(crate) fn roll_back_failed_write(
        &self,
        path: &str,
        before: Option<BufferMark>,
        written: &str,
        actor: PrincipalId,
    ) -> Result<(), String> {
        if self.swap_recovered(path) {
            return Err(format!("{path} is a recovered swap; it stays as it was"));
        }
        let ctx_id = file_context_id(path);
        let Some(before) = before else {
            let only_this_write =
                self.cache.read().get(&ctx_id).is_some_and(|e| e.marks == 1 && e.pinned_by.is_empty());
            if !only_this_write {
                return Err(format!(
                    "another writer opened {path} during the write; its buffer keeps this write's text as unsaved work"
                ));
            }
            self.invalidate_document(path)?;
            self.clear_buffer_and_marker(path)
                .map_err(|e| format!("dropped the buffer of {path} but {e}"))?;
            return Ok(());
        };
        let block_id = self
            .cache
            .read()
            .get(&ctx_id)
            .map(|e| e.block_id)
            .ok_or_else(|| format!("{path} left the file cache during the write"))?;
        self.block_store
            .replace_text_if_unchanged_as(ctx_id, &block_id, written, &before.text, Some(actor))
            .map_err(|e| {
                format!("the buffer of {path} changed after the write, so it keeps this write's text as unsaved work: {e}")
            })?;
        // A flush can fail after its write reached disk; `base_hash` is then
        // the written text, and the restored text is what disk lacks.
        let differs_from_base = self
            .cache
            .read()
            .get(&ctx_id)
            .is_some_and(|e| e.base_hash.as_deref() != Some(text_hash(&before.text).as_str()));
        if before.unsaved || differs_from_base {
            return self
                .mark_dirty(path)
                .map_err(|e| format!("{path}: rolled the buffer back but {e}"));
        }
        // This write's own mark_dirty is the one expected since `before`.
        self.settle_clean(path, before.marks + 1, None)
            .map_err(|e| format!("{path}: rolled the buffer back but {e}"))
    }

    /// Whether the disk holds other text than `base`, the hash of what a
    /// buffer was read from or last wrote. Without a base, or when the disk
    /// cannot be read as text, it counts as different.
    async fn disk_differs(&self, path: &str, base: Option<&str>) -> bool {
        match base {
            Some(base) => self.read_disk_text(path).await.map_or(true, |disk| text_hash(&disk) != base),
            None => true,
        }
    }

    /// Flush a file, refusing with `DiskChanged` (W12) if disk moved since load
    /// unless `force` (`:w!`) is true. Unacknowledged swaps still refuse when forced.
    pub async fn flush_one_guarded(&self, path: &str, force: bool) -> Result<(), FlushError> {
        if force {
            return self.flush_one(path).await;
        }

        let ctx_id = file_context_id(path);
        let entry_info = {
            let cache = self.cache.read();
            cache
                .get(&ctx_id)
                .map(|entry| (entry.loaded_generation, entry.disk_changed_since_load, entry.base_hash.clone()))
        };
        let (loaded_generation, already_flagged, base_hash) = match entry_info {
            Some(info) => info,
            None => return self.flush_one(path).await,
        };

        let vfs_path = std::path::Path::new(path);
        let disk_attr = match self.vfs.getattr(vfs_path).await {
            Ok(attr) => Some(attr),
            Err(e) if e.is_not_found() => None,
            Err(e) => {
                return Err(FlushError::Backend(format!("cannot check {path} on disk before writing it: {e}")));
            }
        };
        // A file this buffer was read from and that is now gone has changed.
        let vanished = disk_attr.is_none() && loaded_generation.is_some();
        let disk_generation = disk_attr.as_ref().map(|a| a.generation);
        // A new stamp alone is not a change (`touch`, a re-copy of the same
        // bytes), and `getattr` stamps a link rather than its target, so both
        // are judged by content.
        let restamped = matches!((disk_generation, loaded_generation), (Some(d), Some(l)) if d != l);
        let symlink = disk_attr.as_ref().is_some_and(|attr| attr.kind.is_symlink());
        let content_moved = (restamped || symlink) && self.disk_differs(path, base_hash.as_deref()).await;
        // The sticky flag keeps a change seen earlier even if the old stamp
        // has since returned.
        let disk_moved = already_flagged || vanished || content_moved;

        if disk_moved {
            let mut cache = self.cache.write();
            if let Some(entry) = cache.get_mut(&ctx_id) {
                entry.disk_changed_since_load = true;
            }
            return Err(FlushError::DiskChanged {
                path: path.to_string(),
                loaded: loaded_generation,
                disk: disk_generation,
            });
        }

        self.flush_one(path).await
    }

    /// Clear `swap_recovered` so a recovered swap can be flushed.
    pub fn acknowledge_swap(&self, path: &str) {
        let ctx_id = file_context_id(path);
        let mut cache = self.cache.write();
        if let Some(entry) = cache.get_mut(&ctx_id) {
            entry.swap_recovered = false;
        }
    }

    /// Discard a recovered swap: drop the document first, then clear its swap row.
    pub fn discard_swap(&self, path: &str) -> Result<(), String> {
        let has_row = self
            .db
            .lock()
            .get_dirty_file_buffer(path)
            .map_err(|e| format!("discard_swap({path}): failed to check swap marker: {e}"))?
            .is_some();
        if !has_row {
            return Err(format!("discard_swap({path}): no swap for this path"));
        }
        self.invalidate_document(path)?;
        self.clear_buffer_and_marker(path)
            .map_err(|e| format!("discard_swap({path}): dropped the buffer but {e}"))?;
        Ok(())
    }

    /// Get the SharedBlockStore (for engines that need direct store access).
    pub fn block_store(&self) -> &SharedBlockStore {
        &self.block_store
    }

    /// Get the VFS mount table.
    pub fn vfs(&self) -> &Arc<MountTable> {
        &self.vfs
    }

    /// Enter `path`, which has no entry, with given content, for a
    /// write-new-file case.
    ///
    /// `actor` is the input writer for an authored write. Hydration calls use
    /// the cache store's loader principal so a read does not borrow a later
    /// caller's mutation identity.
    fn insert_with_content(
        &self,
        cache: &mut HashMap<ContextId, CachedFileDoc>,
        path: &str,
        content: &str,
        actor: PrincipalId,
    ) -> Result<(ContextId, BlockId), String> {
        let ctx_id = file_context_id(path);
        let language = detect_language(path);

        // The kernel block store persists file documents across restarts while
        // this in-memory cache starts cold. So a cache miss does NOT imply the
        // document is new — it may already exist in the store (e.g. after a
        // kernel restart). `create_document_with_block`'s
        // `DocumentAlreadyExists` is that case; fall back to replacing the
        // existing block's content rather than erroring. Any other failure
        // from it (a real DB error,
        // or DocumentDiverged — a persisted row under this path that does not
        // match what we intended to create) is a genuine backend failure and
        // must propagate, matching try_get_or_load's classification.
        let block_id = match self.block_store.create_document_with_block(
            ctx_id,
            actor,
            DocKind::File,
            language,
            Role::System,
            BlockKind::Text,
            content,
            Status::Done,
            ContentType::Plain,
        ) {
            Ok(block_id) => block_id,
            Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {
                // Doc already in the store (cold cache). Replace its block's
                // content atomically under this call's actor.
                let snaps = self
                    .block_store
                    .block_snapshots(ctx_id)
                    .map_err(|e| format!("failed to read existing doc {}: {}", path, e))?;
                match snaps.first() {
                    Some(existing) => {
                        self.block_store
                            .replace_text_as(
                                ctx_id,
                                &existing.id,
                                content,
                                Some(actor),
                            )
                            .map_err(|e| e.to_string())?;
                        existing.id
                    }
                    // A document with no blocks holds no content, and this
                    // call is replacing the content wholesale — give it the
                    // block it is missing rather than refusing. The swap
                    // guard already ran above, so there is no unflushed edit
                    // to lose here.
                    None => self
                        .block_store
                        .insert_block_as(
                            ctx_id,
                            None,
                            None,
                            Role::System,
                            BlockKind::Text,
                            content,
                            Status::Done,
                            ContentType::Plain,
                            Some(actor),
                        )
                        .map_err(|e| {
                            format!("failed to insert first block for {}: {}", path, e)
                        })?,
                }
            }
            Err(e) => {
                return Err(format!("failed to create document for {}: {}", path, e));
            }
        };

        self.evict_if_needed(cache);
        cache.insert(
            ctx_id,
            CachedFileDoc {
                context_id: ctx_id,
                block_id,
                dirty: false,
                last_access: Instant::now(),
                // Not yet on disk; the next flush stamps the real generation.
                loaded_generation: None,
                disk_changed_since_load: false,
                needs_reload: false,
                swap_recovered: false,
                pinned_by: Vec::new(),
                marks: 0,
                // No base: until a flush, the text counts as unsaved.
                base_hash: None,
                row_hash: None,
            },
        );

        Ok((ctx_id, block_id))
    }

    /// Evict oldest clean, unpinned entries when over `max_cached`.
    fn evict_if_needed(&self, cache: &mut HashMap<ContextId, CachedFileDoc>) {
        while cache.len() >= self.max_cached {
            let oldest_clean = cache
                .iter()
                .filter(|(_, e)| !e.dirty && e.pinned_by.is_empty())
                .min_by_key(|(_, e)| e.last_access)
                .map(|(k, _)| *k);

            if let Some(key) = oldest_clean {
                cache.remove(&key);
            } else {
                tracing::warn!(
                    cache_size = cache.len(),
                    max = self.max_cached,
                    "All cached file documents are dirty or pinned — skipping eviction. \
                     Call flush_one() on each dirty entry, or unpin()."
                );
                break;
            }
        }
    }

    /// Pin a cached entry against LRU eviction for `session`. Errors if not cached.
    pub fn pin(&self, path: &str, session: u64) -> Result<(), String> {
        let ctx_id = file_context_id(path);
        let mut cache = self.cache.write();
        match cache.get_mut(&ctx_id) {
            Some(entry) => {
                entry.pinned_by.push(session);
                Ok(())
            }
            None => Err(format!(
                "pin({path}): not in the file-document cache — load it first"
            )),
        }
    }

    /// Release one pin taken by [`pin`](Self::pin).
    pub fn unpin(&self, path: &str, session: u64) {
        let ctx_id = file_context_id(path);
        let mut cache = self.cache.write();
        if let Some(entry) = cache.get_mut(&ctx_id)
            && let Some(i) = entry.pinned_by.iter().position(|s| *s == session)
        {
            entry.pinned_by.swap_remove(i);
        }
    }
}

/// The refusal for invalidating a pinned path: it names the editor sessions
/// holding it, and says the file may be a hidden file of an argument list,
/// which the session's screen does not show.
fn pinned_refusal(path: &str, sessions: &[u64]) -> String {
    format!(
        "{path}: held open by {}, perhaps as a hidden file of an \
         argument list (`:args` lists it) — close the session (`:q`, `ZZ`, or \
         `kj vi quit '<session>'`)",
        name_sessions(sessions)
    )
}

/// The refusal for refreshing a buffer that holds unsaved text, and what ends
/// that state in either direction.
fn unsaved_refusal(path: &str, sessions: &[u64]) -> String {
    let (holder, keep) = if sessions.is_empty() {
        (String::new(), format!("`kj swap discard '{path}'` drops them"))
    } else {
        (
            format!(" in {}", name_sessions(sessions)),
            format!(
                "`:w` there refuses because the file changed; `:w!` writes them over it, and \
                 `:q!` then `kj swap discard '{path}'` drops them"
            ),
        )
    };
    format!("{path}: has unsaved changes{holder}, which were kept. {keep}")
}

/// `editor session 7`, or `editor sessions 7, 9`.
fn name_sessions(sessions: &[u64]) -> String {
    let mut ids: Vec<u64> = sessions.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let noun = if ids.len() == 1 { "session" } else { "sessions" };
    let ids = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(", ");
    format!("editor {noun} {ids}")
}

/// Derive a deterministic ContextId from a file path.
///
/// File documents aren't real contexts, but BlockStore is keyed by ContextId.
/// We use UUIDv5 (namespace: URL) so the same path always maps to the same ID.
///
/// `pub(crate)` so callers elsewhere in the crate (`kernel.rs`'s cache
/// invalidation) can address a path's cache entry without going through the
/// cache's own API.
pub(crate) fn file_context_id(path: &str) -> ContextId {
    let uuid = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("kaijutsu:file:{}", path).as_bytes(),
    );
    ContextId::from_bytes(*uuid.as_bytes())
}

/// Detect programming language from file extension.
fn detect_language(path: &str) -> Option<String> {
    let ext = path.rsplit('.').next()?;
    let lang = match ext {
        "rs" => "rust",
        "py" => "python",
        "js" => "javascript",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        "go" => "go",
        "rb" => "ruby",
        "lua" => "lua",
        "sh" | "bash" => "bash",
        "zsh" => "zsh",
        "c" => "c",
        "cpp" | "cc" | "cxx" => "cpp",
        "h" => "c",
        "hpp" => "cpp",
        "java" => "java",
        "kt" => "kotlin",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "json" => "json",
        "md" => "markdown",
        "html" => "html",
        "css" => "css",
        "sql" => "sql",
        "wgsl" => "wgsl",
        _ => return None,
    };
    Some(lang.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_context_id_deterministic() {
        let id1 = file_context_id("src/main.rs");
        let id2 = file_context_id("src/main.rs");
        assert_eq!(id1, id2, "same path should produce same ContextId");

        let id3 = file_context_id("/mnt/project/lib.rs");
        assert_ne!(
            id1, id3,
            "different paths should produce different ContextIds"
        );
    }

    use crate::block_store::{shared_block_store, shared_block_store_with_db};
    use crate::vfs::backends::MemoryBackend;
    use crate::vfs::{DirEntry, FileAttr, SetAttr, StatFs, VfsError, VfsResult, VfsOps};
    use kaijutsu_types::PrincipalId;
    use std::path::{Path, PathBuf};
    use tokio::sync::Notify;

    fn tmp_db() -> Arc<Mutex<KernelDb>> {
        Arc::new(Mutex::new(KernelDb::temporary().unwrap()))
    }

    async fn tmp_cache() -> (Arc<MountTable>, FileDocumentCache) {
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = FileDocumentCache::new(blocks, vfs.clone(), tmp_db());
        (vfs, cache)
    }

    /// A memory backend whose next `getattr` or `read` can be held mid-flight,
    /// so a test can change a buffer while a reload waits on the VFS. A held
    /// read can also fail on release, to drive the reload's error arm.
    struct PausedRead {
        inner: MemoryBackend,
        next_pause: Mutex<Option<Pause>>,
        holding: Notify,
        release: Notify,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Pause {
        Getattr,
        /// Hold the next `getattr`, then fail it with a non-not-found error.
        GetattrFails,
        ReadFails,
        /// Hold the next `read`, then let it succeed with the file's bytes.
        ReadHeld,
        /// Do the next `read`, then hold its result.
        ReadDone,
    }

    impl PausedRead {
        fn new() -> Self {
            Self {
                inner: MemoryBackend::new(),
                next_pause: Mutex::new(None),
                holding: Notify::new(),
                release: Notify::new(),
            }
        }

        /// Hold the next call of `pause`'s kind until [`release`](Self::release).
        fn pause_next(&self, pause: Pause) {
            *self.next_pause.lock() = Some(pause);
        }

        /// Resolve once the armed call is holding.
        async fn holding(&self) {
            self.holding.notified().await;
        }

        /// Let the held call finish.
        fn release(&self) {
            self.release.notify_one();
        }

        /// Consume the armed pause if it is for `wanted`.
        fn take_pause(&self, wanted: Pause) -> bool {
            let mut next = self.next_pause.lock();
            if *next == Some(wanted) {
                *next = None;
                true
            } else {
                false
            }
        }
    }

    #[async_trait::async_trait]
    impl VfsOps for PausedRead {
        async fn getattr(&self, path: &Path) -> VfsResult<FileAttr> {
            if self.take_pause(Pause::Getattr) {
                self.holding.notify_one();
                self.release.notified().await;
            }
            if self.take_pause(Pause::GetattrFails) {
                self.holding.notify_one();
                self.release.notified().await;
                return Err(VfsError::PermissionDenied("injected getattr failure".into()));
            }
            self.inner.getattr(path).await
        }

        async fn readdir(&self, path: &Path) -> VfsResult<Vec<DirEntry>> {
            self.inner.readdir(path).await
        }

        async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
            if self.take_pause(Pause::ReadHeld) {
                self.holding.notify_one();
                self.release.notified().await;
            }
            if self.take_pause(Pause::ReadFails) {
                self.holding.notify_one();
                self.release.notified().await;
                return Err(VfsError::other("injected read failure"));
            }
            let bytes = self.inner.read(path, offset, size).await;
            if self.take_pause(Pause::ReadDone) {
                self.holding.notify_one();
                self.release.notified().await;
            }
            bytes
        }

        async fn readlink(&self, path: &Path) -> VfsResult<PathBuf> {
            self.inner.readlink(path).await
        }

        async fn write(&self, path: &Path, offset: u64, data: &[u8]) -> VfsResult<u32> {
            self.inner.write(path, offset, data).await
        }

        async fn create(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
            self.inner.create(path, mode).await
        }

        async fn mkdir(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
            self.inner.mkdir(path, mode).await
        }

        async fn unlink(&self, path: &Path) -> VfsResult<()> {
            self.inner.unlink(path).await
        }

        async fn rmdir(&self, path: &Path) -> VfsResult<()> {
            self.inner.rmdir(path).await
        }

        async fn rename(&self, from: &Path, to: &Path) -> VfsResult<()> {
            self.inner.rename(from, to).await
        }

        async fn truncate(&self, path: &Path, size: u64) -> VfsResult<()> {
            self.inner.truncate(path, size).await
        }

        async fn setattr(&self, path: &Path, attr: SetAttr) -> VfsResult<FileAttr> {
            self.inner.setattr(path, attr).await
        }

        async fn symlink(&self, path: &Path, target: &Path) -> VfsResult<FileAttr> {
            self.inner.symlink(path, target).await
        }

        async fn link(&self, oldpath: &Path, newpath: &Path) -> VfsResult<FileAttr> {
            self.inner.link(oldpath, newpath).await
        }

        fn read_only(&self) -> bool {
            self.inner.read_only()
        }

        async fn statfs(&self) -> VfsResult<StatFs> {
            self.inner.statfs().await
        }

        async fn real_path(&self, path: &Path) -> VfsResult<Option<PathBuf>> {
            self.inner.real_path(path).await
        }
    }

    /// A cache over a [`PausedRead`] backend, with both handles the test needs.
    async fn paused_cache() -> (Arc<MountTable>, Arc<PausedRead>, Arc<FileDocumentCache>) {
        let vfs = Arc::new(MountTable::new());
        let backend = Arc::new(PausedRead::new());
        let mounted: Arc<dyn VfsOps> = backend.clone();
        vfs.mount_arc("/tmp", mounted).await;
        let cache = Arc::new(FileDocumentCache::new(
            shared_block_store(PrincipalId::system()),
            vfs.clone(),
            tmp_db(),
        ));
        (vfs, backend, cache)
    }

    /// An edit that lands while a flush is writing an older snapshot stays
    /// dirty with its swap marker: the flush wrote the text before it, and
    /// marking the entry clean would let eviction drop the newer text.
    #[tokio::test]
    async fn an_edit_during_a_flush_stays_dirty() {
        let path = "/tmp/racing.txt";
        let vfs = Arc::new(MountTable::new());
        let (backend, faults) = crate::vfs::backends::faulty::FaultyBackend::new();
        vfs.mount("/tmp", backend).await;
        let cache = Arc::new(FileDocumentCache::new(shared_block_store(PrincipalId::system()), vfs.clone(), tmp_db()));
        let actor = PrincipalId::new();
        cache.create_or_replace(path, "one", actor).await.unwrap();
        cache.mark_dirty(path).unwrap();
        cache.flush_one(path).await.unwrap();

        cache.create_or_replace(path, "two", actor).await.unwrap();
        cache.mark_dirty(path).unwrap();
        faults.pause_next_write();
        let flushing = tokio::spawn({
            let cache = cache.clone();
            async move { cache.flush_one(path).await }
        });
        faults.paused().await;
        cache.create_or_replace(path, "three", actor).await.unwrap();
        cache.mark_dirty(path).unwrap();
        faults.release();
        flushing.await.unwrap().unwrap();

        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"two");
        assert!(
            cache.db.lock().get_dirty_file_buffer(path).unwrap().is_some(),
            "the edit the flush did not write keeps its swap marker"
        );
        cache.flush_one(path).await.unwrap();
        assert_eq!(
            vfs.read_all(std::path::Path::new(path)).await.unwrap(),
            b"three",
            "the next flush must still write the racing edit"
        );
        assert!(cache.db.lock().get_dirty_file_buffer(path).unwrap().is_none());
    }

    #[tokio::test]
    async fn replacement_preserves_the_block_and_attributes_new_and_existing_writes() {
        let creator = PrincipalId::new();
        let db = tmp_db();
        let workspace = db.lock().get_or_create_default_workspace(creator).unwrap();
        let blocks = shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = FileDocumentCache::new(blocks, vfs, db);
        let path = "/tmp/attributed.txt";
        let editor = PrincipalId::new();

        let (context_id, block_id) = cache
            .create_or_replace(path, "first", creator)
            .await
            .expect("create file document");
        assert_eq!(
            cache.block_store().get(context_id).expect("new document").doc.principal_id(),
            creator,
            "a newly authored file has its writer as the live document principal"
        );
        assert_eq!(
            cache.db.lock().get_document(context_id).unwrap().expect("document row").created_by,
            creator,
            "the durable row preserves the new file's creator"
        );
        assert_eq!(block_id.principal_id, creator, "the first block keeps its creator");

        let (same_context, same_block) = cache
            .create_or_replace(path, "second", editor)
            .await
            .expect("replace file document");
        assert_eq!(same_context, context_id);
        assert_eq!(same_block, block_id, "replacement must not recreate the file block");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "second");
        assert_eq!(
            cache.block_store().get(context_id).expect("replaced document").doc.principal_id(),
            editor,
            "the current writer owns the live replacement"
        );
        assert_eq!(
            cache.db.lock().get_document(context_id).unwrap().expect("document row").created_by,
            creator,
            "replacement keeps the original file creator"
        );
    }

    #[tokio::test]
    async fn clean_symlink_reads_refresh_changed_and_missing_targets() {
        let root = tempfile::tempdir().unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/linked", crate::vfs::LocalBackend::new(root.path())).await;
        let cache = FileDocumentCache::new(shared_block_store(PrincipalId::system()), vfs.clone(), tmp_db());
        vfs.write_all(p("/linked/target.md"), b"before").await.unwrap();
        vfs.symlink(p("/linked/view.md"), p("target.md")).await.unwrap();
        assert_eq!(cache.try_read_content("/linked/view.md").await.unwrap(), "before");
        vfs.write_all(p("/linked/target.md"), b"after!").await.unwrap();
        assert_eq!(cache.try_read_content("/linked/view.md").await.unwrap(), "after!");
        vfs.unlink(p("/linked/target.md")).await.unwrap();
        assert!(matches!(cache.try_read_content("/linked/view.md").await, Err(CacheReadError::NotCached)));
    }

    /// A link's stamp does not move when its target is edited, so the guarded
    /// write judges the target by content.
    #[tokio::test]
    async fn guarded_flush_through_a_link_sees_the_target_change() {
        let root = tempfile::tempdir().unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/linked", crate::vfs::LocalBackend::new(root.path())).await;
        let cache = FileDocumentCache::new(shared_block_store(PrincipalId::system()), vfs.clone(), tmp_db());
        vfs.write_all(p("/linked/target.md"), b"before").await.unwrap();
        vfs.symlink(p("/linked/view.md"), p("target.md")).await.unwrap();
        cache.try_read_content("/linked/view.md").await.unwrap();
        cache.create_or_replace("/linked/view.md", "mine", PrincipalId::system()).await.unwrap();
        cache.mark_dirty("/linked/view.md").unwrap();

        vfs.write_all(p("/linked/target.md"), b"theirs").await.unwrap();

        let outcome = cache.flush_one_guarded("/linked/view.md", false).await;
        assert!(matches!(outcome, Err(FlushError::DiskChanged { .. })), "{outcome:?}");
        assert_eq!(vfs.read_all(p("/linked/target.md")).await.unwrap(), b"theirs");
        cache.flush_one_guarded("/linked/view.md", true).await.unwrap();
        assert_eq!(vfs.read_all(p("/linked/target.md")).await.unwrap(), b"mine");
    }

    /// A buffer recovered from a swap with no record of the disk text it came
    /// from cannot vouch for a link's target, so only `:w!` writes it.
    #[tokio::test]
    async fn a_recovered_link_buffer_with_no_base_counts_as_changed() {
        let root = tempfile::tempdir().unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/linked", crate::vfs::LocalBackend::new(root.path())).await;
        let blocks = shared_block_store(PrincipalId::system());
        let db = tmp_db();
        let open = || FileDocumentCache::with_buffers(
            blocks.clone(), vfs.clone(), db.clone(), BuffersDb::open_in_memory().unwrap(),
        );
        vfs.write_all(p("/linked/target.md"), b"before").await.unwrap();
        vfs.symlink(p("/linked/view.md"), p("target.md")).await.unwrap();
        let first = open();
        first.try_read_content("/linked/view.md").await.unwrap();
        first.create_or_replace("/linked/view.md", "mine", PrincipalId::system()).await.unwrap();
        first.mark_dirty("/linked/view.md").unwrap();
        vfs.write_all(p("/linked/target.md"), b"theirs").await.unwrap();

        // A cold cache whose buffers.db lost the row.
        let cache = open();
        assert_eq!(cache.try_read_content("/linked/view.md").await.unwrap(), "mine");
        cache.acknowledge_swap("/linked/view.md");
        let outcome = cache.flush_one_guarded("/linked/view.md", false).await;
        assert!(matches!(outcome, Err(FlushError::DiskChanged { .. })), "{outcome:?}");
        assert_eq!(vfs.read_all(p("/linked/target.md")).await.unwrap(), b"theirs");
        cache.flush_one_guarded("/linked/view.md", true).await.unwrap();
        assert_eq!(vfs.read_all(p("/linked/target.md")).await.unwrap(), b"mine");
    }

    /// The same link with an untouched target writes without complaint.
    #[tokio::test]
    async fn guarded_flush_through_a_link_writes_an_unchanged_target() {
        let root = tempfile::tempdir().unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/linked", crate::vfs::LocalBackend::new(root.path())).await;
        let cache = FileDocumentCache::new(shared_block_store(PrincipalId::system()), vfs.clone(), tmp_db());
        vfs.write_all(p("/linked/target.md"), b"before").await.unwrap();
        vfs.symlink(p("/linked/view.md"), p("target.md")).await.unwrap();
        cache.try_read_content("/linked/view.md").await.unwrap();
        for text in ["first", "second"] {
            cache.create_or_replace("/linked/view.md", text, PrincipalId::system()).await.unwrap();
            cache.mark_dirty("/linked/view.md").unwrap();
            cache.flush_one_guarded("/linked/view.md", false).await.unwrap();
        }
        assert_eq!(vfs.read_all(p("/linked/target.md")).await.unwrap(), b"second");
    }

    fn p(s: &str) -> &std::path::Path {
        std::path::Path::new(s)
    }

    /// A document with no blocks holds no content. Reading it must say what
    /// clears the state, not just that the blocks are missing — and when a
    /// swap marker points at it, must say that the unflushed edit is gone.
    #[tokio::test]
    async fn reading_a_contentless_document_names_the_action_that_clears_it() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/contentless.rs";
        vfs.write_all(p(path), b"on disk").await.unwrap();

        // The shape a dropped first op leaves: a document in the store with
        // no blocks, and a cold cache.
        let ctx_id = file_context_id(path);
        cache
            .block_store()
            .create_document(ctx_id, DocKind::File, None)
            .unwrap();

        let err = cache
            .try_read_content(path)
            .await
            .expect_err("a document with no blocks cannot be served");
        let msg = err.to_string();
        assert!(
            msg.contains("holds no content") && msg.contains("Restarting the kernel"),
            "must name what clears it, got: {msg}"
        );

        // With a swap marker, the same document means lost unflushed work.
        cache
            .db
            .lock()
            .record_dirty_file_buffer(path, ctx_id, None)
            .unwrap();
        let err = cache
            .try_read_content(path)
            .await
            .expect_err("a contentless swap cannot be served either");
        let msg = err.to_string();
        assert!(
            msg.contains("kj swap discard"),
            "must name the verb that clears the marker, got: {msg}"
        );
    }

    /// The write path replaces content wholesale, so a document with no
    /// blocks gets the block it is missing rather than an error.
    #[tokio::test]
    async fn create_or_replace_gives_a_contentless_document_its_first_block() {
        let (_vfs, cache) = tmp_cache().await;
        let path = "/tmp/contentless-write.kai";

        let ctx_id = file_context_id(path);
        cache
            .block_store()
            .create_document(ctx_id, DocKind::File, None)
            .unwrap();

        cache
            .create_or_replace(path, "written anyway", PrincipalId::system())
            .await
            .expect("a contentless document must take a first block, not refuse");
        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "written anyway"
        );
    }

    #[tokio::test]
    async fn create_or_replace_handles_multibyte_when_cached() {
        // Regression: create_or_replace deleted `old_content.len()` (bytes)
        // chars from a kernel block, panicking out-of-bounds when the cached
        // content held multi-byte UTF-8 (the rc stance files: 改善, em-dashes,
        // …). It must delete by CHARACTER count.
        let (_vfs, cache) = tmp_cache().await;

        // First write loads the doc into the cache (new-file path).
        let original = "改善 — the standard we accept …\nline two";
        cache.create_or_replace("/tmp/s.md", original, PrincipalId::system()).await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/s.md").await.unwrap(), original);

        // Replace the now-cached doc with different multi-byte content of a
        // *shorter* char length — the byte-vs-char bug overran here.
        let replacement = "短い";
        cache
            .create_or_replace("/tmp/s.md", replacement, PrincipalId::system())
            .await
            .expect("replace cached multi-byte doc must not panic");
        assert_eq!(
            cache.try_read_content("/tmp/s.md").await.unwrap(),
            replacement
        );
    }

    #[tokio::test]
    async fn create_or_replace_handles_doc_in_store_but_not_cache() {
        // Regression: the block store persists file docs across restarts while
        // this cache starts cold. A cache miss with the doc still in the store
        // must replace its content, not fail the create with "document
        // already exists". `invalidate` reproduces the cold cache.
        let (_vfs, cache) = tmp_cache().await;

        cache.create_or_replace("/tmp/r.kai", "v1", PrincipalId::system()).await.unwrap();
        // Simulate restart: cache entry gone, store doc remains.
        cache.invalidate("/tmp/r.kai").unwrap();

        // Replace through the cold-cache path (with multi-byte, to also cover
        // the char-count delete in the fallback branch).
        cache
            .create_or_replace("/tmp/r.kai", "改善 v2 …", PrincipalId::system())
            .await
            .expect("replace a store-resident doc after a cold cache");
        assert_eq!(cache.try_read_content("/tmp/r.kai").await.unwrap(), "改善 v2 …");
    }

    #[tokio::test]
    async fn create_or_replace_propagates_diverged_document_on_cold_cache() {
        use crate::block_store::{shared_block_store_with_db, BlockStoreError};
        use crate::kernel_db::DocumentRow;

        let db = tmp_db();
        let creator = PrincipalId::system();
        let ws_id = db
            .lock()
            .get_or_create_default_workspace(creator)
            .unwrap();

        let path = "/tmp/diverged.md";
        let ctx_id = file_context_id(path);

        // A document row already persisted at this path's ContextId, but
        // with a DIFFERENT doc_kind than the File document
        // `insert_with_content` is about to create — never inserted
        // into the in-memory BlockStore, only in the DB, the way a document
        // created by a different subsystem sharing the same hash namespace
        // would be found on a cold start.
        db.lock()
            .insert_document(&DocumentRow {
                document_id: ctx_id,
                workspace_id: ws_id,
                doc_kind: DocKind::Conversation,
                language: None,
                path: None,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: creator,
            })
            .unwrap();

        let blocks = shared_block_store_with_db(db.clone(), ws_id, creator);
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = FileDocumentCache::new(blocks, vfs, db);

        let expected_typed = BlockStoreError::DocumentDiverged {
            id: ctx_id,
            detail: format!(
                "doc_kind: persisted={:?} intended={:?}",
                DocKind::Conversation,
                DocKind::File
            ),
        };

        let err = cache
            .create_or_replace(path, "new content", PrincipalId::system())
            .await
            .expect_err("a diverged document must not be treated as a benign already-exists");
        assert_eq!(
            err,
            format!("failed to create document for {}: {}", path, expected_typed),
            "must propagate the typed DocumentDiverged failure, not silently \
             fall through to the already-exists replace path"
        );
    }

    #[tokio::test]
    async fn external_change_invalidates_clean_cache() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/f.txt"), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/f.txt").await.unwrap(), "v1");

        // External writer changes the file — the backend bumps its generation,
        // which is what marks the clean cache entry stale (no mtime fiddling
        // needed; generation is the coherence signal now).
        vfs.write_all(p("/tmp/f.txt"), b"v2").await.unwrap();

        // Clean entry must reload and serve the new content.
        assert_eq!(cache.try_read_content("/tmp/f.txt").await.unwrap(), "v2");
    }

    #[tokio::test]
    async fn dirty_edits_survive_external_change() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/g.txt"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/g.txt").await.unwrap(), "disk-v1");

        // Local uncommitted edit (dirty, not flushed).
        cache.create_or_replace("/tmp/g.txt", "local-edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty("/tmp/g.txt").unwrap();

        // External writer also changes the file (bumps the backend generation).
        vfs.write_all(p("/tmp/g.txt"), b"disk-v2").await.unwrap();

        // Local edits win — we must not clobber uncommitted work with disk state.
        assert_eq!(cache.try_read_content("/tmp/g.txt").await.unwrap(), "local-edit");
    }

    #[tokio::test]
    async fn a_deleted_path_stops_serving_its_cached_text() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/gone.txt";
        vfs.write_all(p(path), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "v1");

        vfs.unlink(p(path)).await.unwrap();

        assert!(
            matches!(cache.try_read_content(path).await, Err(CacheReadError::NotCached)),
            "a deleted path must be a benign miss, never the text it used to hold"
        );
    }

    /// The same for a rename: the old name serves nothing, and the new name
    /// reads the moved content from disk.
    #[tokio::test]
    async fn a_renamed_away_path_stops_serving_its_cached_text() {
        let (vfs, cache) = tmp_cache().await;
        vfs.write_all(p("/tmp/before.txt"), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/before.txt").await.unwrap(), "v1");

        vfs.rename(p("/tmp/before.txt"), p("/tmp/after.txt")).await.unwrap();

        assert!(
            matches!(
                cache.try_read_content("/tmp/before.txt").await,
                Err(CacheReadError::NotCached)
            ),
            "the old name must not serve the moved text"
        );
        assert_eq!(cache.try_read_content("/tmp/after.txt").await.unwrap(), "v1");
    }

    /// A deleted path under an open editor session: reads stop serving the
    /// vanished file, and the pin survives. Dropping the entry would pull the
    /// buffer out from under the session — the same reason
    /// [`FileDocumentCache::invalidate`] refuses a pinned entry.
    #[tokio::test]
    async fn a_deleted_path_keeps_a_pinned_entries_pin_and_stops_serving_it() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/pinned_gone.txt";
        vfs.write_all(p(path), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "v1");
        cache.pin(path, 7).unwrap();

        vfs.unlink(p(path)).await.unwrap();

        assert!(
            matches!(cache.try_read_content(path).await, Err(CacheReadError::NotCached)),
            "a gone path must not serve text, pinned or not"
        );
        let refusal = cache.invalidate(path).expect_err("the session still holds the pin");
        assert!(refusal.contains(path), "the refusal names the path: {refusal}");
    }

    /// The dirty overlay outranks a vanished backing file: unsaved text is
    /// served as-is and never dropped for disk, matching
    /// [`dirty_edits_survive_external_change`].
    #[tokio::test]
    async fn unsaved_edits_survive_their_path_being_deleted() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/dirty_gone.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v1");
        cache.create_or_replace(path, "local-edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        vfs.unlink(p(path)).await.unwrap();

        assert_eq!(cache.try_read_content(path).await.unwrap(), "local-edit");
    }

    /// A missing path is benign, and outranks a broken document: with the file
    /// gone there is nothing to serve, so the caller gets a miss (and falls
    /// through to a raw read) rather than a store error about a document whose
    /// file no longer exists.
    #[tokio::test]
    async fn a_missing_path_is_a_miss_even_when_its_document_is_broken() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/gone_and_broken.txt";
        vfs.write_all(p(path), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "v1");

        cache.block_store().delete_document(file_context_id(path)).unwrap();
        vfs.unlink(p(path)).await.unwrap();

        assert!(
            matches!(cache.try_read_content(path).await, Err(CacheReadError::NotCached)),
            "the file is gone: a benign miss, not the text it used to hold"
        );
    }

    /// The other half of that classification: a path that still exists but
    /// cannot be read as text is a real failure, and must not fall through to
    /// `NotCached` — callers read that as "fall through to a raw read".
    #[tokio::test]
    async fn a_path_that_cannot_be_read_as_text_is_a_backend_failure() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/link_to_dir";
        let dir = "/tmp/real_dir";
        vfs.mkdir(p(dir), 0o755).await.unwrap();
        vfs.write_all(p(path), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "v1");

        // The name now holds a link to a directory: reading it refuses.
        vfs.unlink(p(path)).await.unwrap();
        vfs.symlink(p(path), p(dir)).await.unwrap();

        let err = cache.try_read_content(path).await.expect_err("a link to a directory is not text");
        assert!(
            matches!(err, CacheReadError::Backend(_)),
            "a real VFS failure must not look like a miss: {err:?}"
        );
    }

    /// A recheck's disk read is an await point, so an editor can edit the
    /// buffer while the read waits: the entry that was clean when the read
    /// started may hold unsaved text by the time the read reports its path is
    /// gone. The cleanup must not throw that text, or the running entry, away.
    #[tokio::test]
    async fn a_missing_path_read_that_lands_after_an_edit_keeps_the_unsaved_text() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/race_gone.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v1");
        vfs.unlink(p(path)).await.unwrap();

        // The next `getattr` is this read's freshness check: hold it there.
        backend.pause_next(Pause::Getattr);
        let reading = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.try_read_content(path).await })
        };
        backend.holding().await;

        // The editor edits while the read is in flight.
        cache.create_or_replace(path, "unsaved edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        backend.release();
        let first = reading.await.unwrap();
        assert!(
            matches!(first, Err(CacheReadError::NotCached)),
            "the read still reports the miss it started with: {first:?}"
        );

        // The live buffer survived: the same dirty entry, still flushable —
        // not one that was dropped and later recovered as a cold swap.
        assert_eq!(cache.try_read_content(path).await.unwrap(), "unsaved edit");
        assert!(
            !cache.swap_recovered(path),
            "the running buffer must survive the read, not become a cold swap"
        );
        cache.flush_one(path).await.expect("an unsaved edit must still reach disk");
        assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"unsaved edit");
    }

    /// The same race on the reload's error arm: the disk read fails after the
    /// buffer changed, and that failure must not take the unsaved text with it.
    #[tokio::test]
    async fn a_failed_recheck_that_lands_after_an_edit_keeps_the_unsaved_text() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/race_fails.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v1");
        // A newer disk generation is what puts this read on the reload path.
        vfs.write_all(p(path), b"disk-v2").await.unwrap();

        backend.pause_next(Pause::ReadFails);
        let reading = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.try_read_content(path).await })
        };
        backend.holding().await;

        cache.create_or_replace(path, "unsaved edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        backend.release();
        let first = reading.await.unwrap();
        assert!(
            matches!(first, Err(CacheReadError::Backend(_))),
            "a failed disk read is a real failure, not a miss: {first:?}"
        );

        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "unsaved edit",
            "the dirty buffer outranks a read that never saw disk"
        );
        cache.flush_one(path).await.expect("an unsaved edit must still reach disk");
        assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"unsaved edit");
    }

    /// The success arm of the same race: the disk read succeeds after an
    /// editor edited the buffer, and the reload must not replace that edit
    /// with the disk text.
    #[tokio::test]
    async fn a_successful_recheck_that_lands_after_an_edit_keeps_the_unsaved_text() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/race_succeeds.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v1");
        vfs.write_all(p(path), b"disk-v2").await.unwrap();

        backend.pause_next(Pause::ReadHeld);
        let reading = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.try_read_content(path).await })
        };
        backend.holding().await;

        cache.create_or_replace(path, "unsaved edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        backend.release();
        reading.await.unwrap().expect("the read serves the buffer");

        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "unsaved edit",
            "a reload must not replace text that went dirty while it read disk"
        );
        cache.flush_one(path).await.expect("an unsaved edit must still reach disk");
        assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"unsaved edit");
    }

    /// An editor edits the block and marks the entry dirty as two steps. A
    /// reload that starts or finishes between them sees a clean entry, and
    /// must keep the edit all the same. The marked buffer is then still behind
    /// the disk, so `:w` refuses.
    #[tokio::test]
    async fn an_edit_not_yet_marked_dirty_survives_a_reload() {
        for edit_during_the_read in [false, true] {
            let (vfs, backend, cache) = paused_cache().await;
            let path = "/tmp/unmarked.txt";
            vfs.write_all(p(path), b"disk-v1").await.unwrap();
            let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
            vfs.write_all(p(path), b"disk-v2").await.unwrap();
            let edit = || cache.block_store().edit_text(ctx, &block, 0, "edit ", 0).unwrap();

            if !edit_during_the_read {
                edit();
            }
            backend.pause_next(Pause::ReadHeld);
            let reading = {
                let cache = cache.clone();
                tokio::spawn(async move { cache.try_read_content(path).await })
            };
            backend.holding().await;
            if edit_during_the_read {
                edit();
            }
            backend.release();
            assert_eq!(reading.await.unwrap().unwrap(), "edit disk-v1");

            assert!(cache.needs_mark(path).unwrap());
            cache.mark_dirty(path).unwrap();
            let outcome = cache.flush_one_guarded(path, false).await;
            assert!(matches!(outcome, Err(FlushError::DiskChanged { .. })), "{outcome:?}");
            assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"disk-v2");
            assert_eq!(cache.try_read_content(path).await.unwrap(), "edit disk-v1");
        }
    }

    /// The last moment for that edit: after the reload compared the block's
    /// text and before its replacement applies.
    #[tokio::test]
    async fn an_edit_between_a_reloads_check_and_its_replacement_survives() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/last_moment.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
        vfs.write_all(p(path), b"disk-v2").await.unwrap();

        let editor = cache.block_store().clone();
        cache.block_store().before_next_text_edit(move || {
            editor.edit_text(ctx, &block, 0, "edit ", 0).unwrap();
        });
        assert_eq!(cache.try_read_content(path).await.unwrap(), "edit disk-v1");
    }

    /// A write of the very text last read from disk, over a file that changed
    /// since, is still a write: a reload before its `mark_dirty` must not take
    /// it for an untouched buffer.
    #[tokio::test]
    async fn a_write_equal_to_the_last_read_text_survives_a_reload() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/same_again.txt";
        vfs.write_all(p(path), b"wanted").await.unwrap();
        cache.try_read_content(path).await.unwrap();
        vfs.write_all(p(path), b"someone else's").await.unwrap();

        cache.create_or_replace(path, "wanted", PrincipalId::system()).await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "wanted");
        cache.mark_dirty(path).unwrap();
        cache.flush_one(path).await.unwrap();
        assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"wanted");
    }

    /// Two first loads of one path: the one that finishes last joins the
    /// other's entry, with the edit, mark and pin it gained meanwhile.
    #[tokio::test]
    async fn a_cold_load_that_finishes_late_joins_the_entry_already_there() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/two_loads.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();

        backend.pause_next(Pause::ReadHeld);
        let late = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.try_get_or_load(path).await })
        };
        backend.holding().await;
        let first = cache.try_get_or_load(path).await.unwrap();
        cache.pin(path, 7).unwrap();
        cache.block_store().edit_text(first.0, &first.1, 0, "edit ", 0).unwrap();
        cache.mark_dirty(path).unwrap();
        backend.release();

        assert_eq!(late.await.unwrap().unwrap(), first);
        assert_eq!(cache.try_read_content(path).await.unwrap(), "edit disk-v1");
        cache.invalidate(path).expect_err("the pin is still held");
        cache.flush_one(path).await.unwrap();
        assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"edit disk-v1", "the entry was still dirty");
    }

    /// The file changes just after a load read it. The load must not stamp the
    /// older text with the newer file's generation: a later read has to see
    /// the change.
    #[tokio::test]
    async fn a_file_that_changes_during_a_load_is_not_stamped_as_current() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/moving.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        backend.pause_next(Pause::ReadDone);
        let loading = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.try_read_content(path).await })
        };
        backend.holding().await;
        vfs.write_all(p(path), b"disk-v2").await.unwrap();
        backend.release();
        assert_eq!(loading.await.unwrap().unwrap(), "disk-v1");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v2");
    }

    /// A file written while a rollback compares its buffer with disk is read
    /// again: the settled buffer matched the older text.
    #[tokio::test]
    async fn a_file_that_changes_during_a_settle_is_not_stamped_as_current() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/settling.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        cache.try_read_content(path).await.unwrap();
        cache.mark_dirty(path).unwrap();
        backend.pause_next(Pause::ReadDone);
        let settling = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.settle_if_disk_matches(path).await })
        };
        backend.holding().await;
        vfs.write_all(p(path), b"disk-v2").await.unwrap();
        backend.release();
        assert!(settling.await.unwrap().unwrap(), "the buffer matched what was read");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v2");
    }

    /// A write straight to the file reaches a buffer an editor holds when
    /// nothing in it is unsaved, and drops one nobody holds.
    #[tokio::test]
    async fn a_direct_write_refreshes_a_buffer_with_nothing_unsaved() {
        for pinned in [false, true] {
            let (vfs, cache) = tmp_cache().await;
            let path = "/tmp/direct.txt";
            vfs.write_all(p(path), b"old").await.unwrap();
            let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
            if pinned {
                cache.pin(path, 7).unwrap();
            }
            vfs.write_all(p(path), b"new").await.unwrap();
            cache.refresh_after_direct_write(path).await.unwrap();
            assert_eq!(cache.cache.read().contains_key(&ctx), pinned);
            if pinned {
                assert_eq!(cache.buffer_text(path, ctx, &block).unwrap(), "new", "the held block itself changed");
            }
            assert_eq!(cache.try_read_content(path).await.unwrap(), "new");
        }
    }

    /// Unsaved text survives a write straight to the file, held or not, marked
    /// dirty or not yet, and cannot then be saved over that write by accident.
    #[tokio::test]
    async fn a_direct_write_keeps_unsaved_text_and_reports_it() {
        for (pinned, marked) in [(true, true), (true, false), (false, true)] {
            let (vfs, cache) = tmp_cache().await;
            let path = "/tmp/direct_unsaved.txt";
            vfs.write_all(p(path), b"old").await.unwrap();
            let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
            if pinned {
                cache.pin(path, 7).unwrap();
            }
            cache.block_store().edit_text(ctx, &block, 0, "mine ", 0).unwrap();
            if marked {
                cache.mark_dirty(path).unwrap();
            }
            vfs.write_all(p(path), b"new").await.unwrap();

            let refusal = cache.refresh_after_direct_write(path).await.expect_err("unsaved text is reported");
            assert!(refusal.contains(path) && refusal.contains("unsaved changes"), "{refusal}");
            assert_eq!(refusal.contains("editor session 7"), pinned, "{refusal}");
            if !marked {
                cache.mark_dirty(path).unwrap();
            }
            assert_eq!(cache.try_read_content(path).await.unwrap(), "mine old");
            let outcome = cache.flush_one_guarded(path, false).await;
            assert!(matches!(outcome, Err(FlushError::DiskChanged { .. })), "{outcome:?}");
            assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"new");
        }
    }

    /// The unsaved text of a cold cache is in the document its swap marker
    /// points at, which a direct write must not delete.
    #[tokio::test]
    async fn a_direct_write_keeps_the_document_of_an_unrecovered_swap() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/direct_swap.txt";
        vfs.write_all(p(path), b"old").await.unwrap();
        let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
        cache.block_store().edit_text(ctx, &block, 0, "mine ", 0).unwrap();
        cache.mark_dirty(path).unwrap();
        cache.invalidate(path).unwrap();
        vfs.write_all(p(path), b"new").await.unwrap();

        let refusal = cache.refresh_after_direct_write(path).await.expect_err("the swap is reported");
        assert!(refusal.contains("kj swap discard"), "{refusal}");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "mine old");
        assert!(cache.swap_recovered(path));
    }

    /// An edit that lands while the refresh reads the file is unsaved text
    /// like any other.
    #[tokio::test]
    async fn an_edit_during_a_direct_writes_refresh_is_kept_and_reported() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/direct_race.txt";
        vfs.write_all(p(path), b"old").await.unwrap();
        let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
        cache.pin(path, 7).unwrap();
        vfs.write_all(p(path), b"new").await.unwrap();

        backend.pause_next(Pause::ReadHeld);
        let refreshing = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.refresh_after_direct_write(path).await })
        };
        backend.holding().await;
        cache.block_store().edit_text(ctx, &block, 0, "mine ", 0).unwrap();
        backend.release();

        let refusal = refreshing.await.unwrap().expect_err("the edit is reported");
        assert!(refusal.contains("unsaved changes"), "{refusal}");
        assert_eq!(cache.buffer_text(path, ctx, &block).unwrap(), "mine old");
    }

    /// A `getattr` failure that is not "no such file" says nothing about the
    /// file's existence: the clean cached text is still served and the entry
    /// stays.
    #[tokio::test]
    async fn a_getattr_failure_keeps_serving_the_cached_text() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/getattr_fails.txt";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v1");

        backend.pause_next(Pause::GetattrFails);
        let reading = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.try_read_content(path).await })
        };
        backend.holding().await;
        // The reload, if one wrongly ran, would read this.
        vfs.write_all(p(path), b"other-v2").await.unwrap();
        backend.release();

        assert_eq!(
            reading.await.unwrap().expect("a transient getattr error is not a miss"),
            "disk-v1"
        );
    }

    #[test]
    fn test_detect_language() {
        assert_eq!(detect_language("main.rs"), Some("rust".to_string()));
        assert_eq!(detect_language("app.py"), Some("python".to_string()));
        assert_eq!(detect_language("Cargo.toml"), Some("toml".to_string()));
        assert_eq!(detect_language("noext"), None);
        assert_eq!(detect_language("script.sh"), Some("bash".to_string()));
        // Rhai/RON were removed from the project (project_rhai_removal); their
        // language-ID arms are vestigial. Nothing produces or consumes .ron/.rhai
        // files, so detection must not resurrect them.
        assert_eq!(detect_language("config.ron"), None);
        assert_eq!(detect_language("plugin.rhai"), None);
    }

    /// Regression: a Backend error on `try_read_content` must be returned as
    /// `Err(CacheReadError::Backend(...))`, NOT silently collapsed to
    /// `Err(CacheReadError::NotCached)`. This test MUST FAIL on any code that
    /// flattens Backend into NotCached (e.g. via `unwrap_or(NotCached)`).
    ///
    /// Technique: write a file through the cache to populate the in-memory entry,
    /// then delete the kernel document from the block store so the next
    /// `block_snapshots` call fails — simulating a store inconsistency.
    #[tokio::test]
    async fn try_read_content_backend_error_is_not_swallowed_as_not_cached() {
        let (vfs, cache) = tmp_cache().await;

        // Write through the cache so the kernel document exists.
        vfs.write_all(p("/tmp/backend_err.txt"), b"content")
            .await
            .unwrap();
        assert_eq!(
            cache.try_read_content("/tmp/backend_err.txt").await.unwrap(),
            "content"
        );

        // Destroy the kernel document (simulates store corruption / inconsistency).
        // The cache entry (in-memory) still points to the now-gone context_id.
        let ctx_id = file_context_id("/tmp/backend_err.txt");
        cache
            .block_store
            .delete_document(ctx_id)
            .expect("setup: delete_document must succeed");

        // try_read_content must return Backend, not NotCached.
        // A NotCached result would cause callers to fall through to a raw disk
        // read and silently serve stale on-disk bytes — silent data corruption.
        let err = cache
            .try_read_content("/tmp/backend_err.txt")
            .await
            .expect_err("must fail after block store deletion");
        assert!(
            matches!(err, CacheReadError::Backend(_)),
            "expected Backend, got NotCached — old code swallowed the error"
        );
    }

    /// Regression: `try_read_content` on a binary file (not UTF-8 representable
    /// as document text) must return `NotCached`, not `Backend`. Callers
    /// such as grep fall through to a raw VFS read for binary files and must
    /// not be blocked by a spurious backend error.
    #[tokio::test]
    async fn try_read_content_binary_file_is_not_cached() {
        let (vfs, cache) = tmp_cache().await;

        // Write binary content (invalid UTF-8) directly to the VFS.
        vfs.write_all(p("/tmp/binary.bin"), b"\xff\xfe\x00\x01binary")
            .await
            .unwrap();

        // Must be NotCached — not a backend error. Old code returned an opaque
        // String error that callers couldn't distinguish from a real failure.
        let err = cache
            .try_read_content("/tmp/binary.bin")
            .await
            .expect_err("binary file must not decode as document text");
        assert!(
            matches!(err, CacheReadError::NotCached),
            "binary file must be NotCached, not Backend: {:?}", err
        );
    }

    /// Regression: `try_read_content` on a file that doesn't exist must return
    /// `NotCached` (benign fallthrough), not `Backend`.
    #[tokio::test]
    async fn try_read_content_absent_file_is_not_cached() {
        let (_vfs, cache) = tmp_cache().await;

        let err = cache
            .try_read_content("/tmp/no_such_file_xyz.txt")
            .await
            .expect_err("absent file must fail");
        assert!(
            matches!(err, CacheReadError::NotCached),
            "absent file must be NotCached, not Backend: {:?}", err
        );
    }

    #[tokio::test]
    async fn stale_reload_backend_error_is_not_swallowed_as_not_cached() {
        let (vfs, cache) = tmp_cache().await;

        // Seed a clean cache entry.
        vfs.write_all(p("/tmp/stale_reload.txt"), b"original")
            .await
            .unwrap();
        assert_eq!(
            cache.try_read_content("/tmp/stale_reload.txt").await.unwrap(),
            "original"
        );

        // Advance the disk *generation* so the cached entry looks stale. An
        // external content write bumps the backend's generation; a pure
        // setattr(mtime) deliberately would NOT (it's display-only now), so the
        // staleness signal must come from a real write.
        vfs.write_all(p("/tmp/stale_reload.txt"), b"changed on disk")
            .await
            .unwrap();

        // Break the block store so reload_block_from_disk fails on
        // block_snapshots / edit_text (both hit the store after deletion).
        let ctx_id = file_context_id("/tmp/stale_reload.txt");
        cache
            .block_store
            .delete_document(ctx_id)
            .expect("setup: delete_document must succeed");

        // The stale-reload must surface the store failure as Backend, NOT
        // silently collapse it to NotCached (which would cause append to wipe).
        let err = cache
            .try_read_content("/tmp/stale_reload.txt")
            .await
            .expect_err("stale reload over broken store must fail");
        assert!(
            matches!(err, CacheReadError::Backend(_)),
            "stale-reload backend failure must be Backend, got NotCached — \
             old code swallowed the error and would silently wipe the file: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn stale_document_reconciles_with_newer_disk_on_cold_cache() {
        let (vfs, cache) = tmp_cache().await;

        // Load the document once so it exists in the block store.
        vfs.write_all(p("/tmp/incident.md"), b"stale content")
            .await
            .unwrap();
        assert_eq!(
            cache.try_read_content("/tmp/incident.md").await.unwrap(),
            "stale content"
        );

        // Simulate a kernel restart: drop the in-memory entry, leave the
        // document (and its stale content) in the block store.
        cache.invalidate("/tmp/incident.md").unwrap();

        // A writer that bypasses the cache changes disk directly — exactly
        // what happens while the kernel is down or a sibling process edits
        // the file.
        vfs.write_all(p("/tmp/incident.md"), b"newer content on disk")
            .await
            .unwrap();

        // Cold cache + doc-already-exists must reconcile against disk, not
        // serve the stale pre-existing block.
        assert_eq!(
            cache.try_read_content("/tmp/incident.md").await.unwrap(),
            "newer content on disk",
            "must serve disk content, not the stale pre-existing document"
        );
    }

    /// A reconcile that stamps `loaded_generation` from the wrong read (or
    /// from "current disk gen" without confirming the block was actually
    /// updated) poisons the freshness stamp exactly like the original bug —
    /// the entry looks clean forever after. A *second* external write, after
    /// the reconcile in the test above, must still be visible.
    #[tokio::test]
    async fn reconcile_does_not_poison_loaded_generation() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/incident2.md"), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/incident2.md").await.unwrap(), "v1");

        cache.invalidate("/tmp/incident2.md").unwrap();
        vfs.write_all(p("/tmp/incident2.md"), b"v2").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/incident2.md").await.unwrap(), "v2");

        // A further external write after the reconcile must still be
        // observed — proves loaded_generation tracks real disk state, not a
        // value poisoned during reconcile.
        vfs.write_all(p("/tmp/incident2.md"), b"v3").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/incident2.md").await.unwrap(), "v3");
    }

    #[tokio::test]
    async fn dirty_entry_still_served_but_disk_change_is_recorded() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/dirty.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/dirty.md").await.unwrap(), "disk-v1");

        cache
            .create_or_replace("/tmp/dirty.md", "local-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/dirty.md").unwrap();

        assert!(
            !cache.disk_changed_since_load("/tmp/dirty.md"),
            "nothing has observed a disk move yet"
        );

        vfs.write_all(p("/tmp/dirty.md"), b"disk-v2").await.unwrap();

        assert_eq!(
            cache.try_read_content("/tmp/dirty.md").await.unwrap(),
            "local-edit",
            "a dirty buffer is unsaved work and must still be served"
        );
        assert!(
            cache.disk_changed_since_load("/tmp/dirty.md"),
            "disk moving under a dirty entry must be recorded for the W12 guard"
        );
    }

    #[tokio::test]
    async fn unsaved_edits_survive_a_cold_cache_as_a_recovered_swap() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/swap.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/swap.md").await.unwrap(), "disk-v1");

        // Local uncommitted edit — dirty, never flushed to disk.
        cache
            .create_or_replace("/tmp/swap.md", "unsaved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/swap.md").unwrap();
        assert_eq!(
            cache.try_read_content("/tmp/swap.md").await.unwrap(),
            "unsaved-edit"
        );

        // Simulate a kernel restart: the in-memory entry (and its dirty flag)
        // is gone. Nothing flushed it first — the `dirty_file_buffers` row
        // (in the same `KernelDb` the cache holds) is what survives instead.
        cache.invalidate("/tmp/swap.md").unwrap();

        // The unsaved edit comes back, not disk content — recovered as a
        // swap, not silently discarded.
        assert_eq!(
            cache.try_read_content("/tmp/swap.md").await.unwrap(),
            "unsaved-edit",
            "unsaved edit must survive a cold cache as a recovered swap"
        );
        assert!(
            cache.swap_recovered("/tmp/swap.md"),
            "a recovered swap must be flagged, not served as silently authoritative"
        );
    }

    /// A plain read of an untouched file serves disk and leaves no document
    /// behind; a binary or absent file is a benign miss as before.
    #[tokio::test]
    async fn read_text_creates_no_document_and_keeps_the_miss_outcomes() {
        let db = tmp_db();
        let ws = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let blocks = shared_block_store_with_db(db.clone(), ws, PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = FileDocumentCache::new(blocks, vfs.clone(), db.clone());
        vfs.write_all(p("/tmp/plain.md"), b"disk text").await.unwrap();
        vfs.write_all(p("/tmp/bin.dat"), &[0xff, 0xfe, 0x00]).await.unwrap();
        let before = db.lock().list_documents().unwrap().len();

        assert_eq!(cache.read_text("/tmp/plain.md").await.unwrap(), "disk text");
        assert!(matches!(cache.read_text("/tmp/bin.dat").await, Err(CacheReadError::NotCached)));
        assert!(matches!(cache.read_text("/tmp/absent.md").await, Err(CacheReadError::NotCached)));

        assert_eq!(db.lock().list_documents().unwrap().len(), before);
        assert!(!cache.cache.read().contains_key(&file_context_id("/tmp/plain.md")), "a read leaves no buffer");
    }

    #[tokio::test]
    async fn read_text_serves_a_dirty_buffer_not_disk() {
        let (vfs, cache) = tmp_cache().await;
        vfs.write_all(p("/tmp/live.md"), b"disk-v1").await.unwrap();
        cache.create_or_replace("/tmp/live.md", "unsaved-edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty("/tmp/live.md").unwrap();
        assert_eq!(cache.read_text("/tmp/live.md").await.unwrap(), "unsaved-edit");
    }

    /// An edit that lands while the disk read is in flight is newer than the
    /// bytes read; the plain read must serve the edit, not the pre-edit disk.
    #[tokio::test]
    async fn read_text_serves_an_edit_that_landed_during_the_disk_read() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/read_race.md";
        vfs.write_all(p(path), b"disk-v1").await.unwrap();

        backend.pause_next(Pause::ReadHeld);
        let reading = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.read_text(path).await })
        };
        backend.holding().await;

        cache.create_or_replace(path, "unsaved-edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        backend.release();
        assert_eq!(reading.await.unwrap().unwrap(), "unsaved-edit");
    }

    /// After a restart the cache is cold; the dirty marker and the stored
    /// document are all that remain, and a plain read must still return the
    /// unsaved text rather than disk.
    #[tokio::test]
    async fn read_text_honors_a_dirty_marker_on_a_cold_cache() {
        let (vfs, cache) = tmp_cache().await;
        vfs.write_all(p("/tmp/cold.md"), b"disk-v1").await.unwrap();
        cache.create_or_replace("/tmp/cold.md", "unsaved-edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty("/tmp/cold.md").unwrap();
        cache.invalidate("/tmp/cold.md").unwrap();
        assert!(!cache.cache.read().contains_key(&file_context_id("/tmp/cold.md")));

        assert_eq!(cache.read_text("/tmp/cold.md").await.unwrap(), "unsaved-edit");
    }

    /// Proves the swap-recovery check (above) does not break the
    /// incident fix: a document that is genuinely just a stale mirror (never
    /// dirty, no `dirty_file_buffers` row) must still reconcile against
    /// newer disk content on a cold cache — everything here is set up to
    /// *look* like the swap case (a document already in the store, a cold
    /// cache) except the one thing that actually marks a swap.
    #[tokio::test]
    async fn clean_document_still_reconciles_with_newer_disk_on_cold_cache() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/clean.md"), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/clean.md").await.unwrap(), "v1");
        // Never dirtied — no dirty_file_buffers row.

        cache.invalidate("/tmp/clean.md").unwrap();
        vfs.write_all(p("/tmp/clean.md"), b"v2").await.unwrap();

        assert_eq!(
            cache.try_read_content("/tmp/clean.md").await.unwrap(),
            "v2",
            "a clean document with no swap marker must still reconcile against disk"
        );
        assert!(
            !cache.swap_recovered("/tmp/clean.md"),
            "a reconciled document is not a recovered swap"
        );
    }

    /// Flushing a dirty buffer clears its `dirty_file_buffers` row, so a
    /// later cold load sees no swap marker and reconciles against disk
    /// instead of recovering stale-and-already-flushed content.
    #[tokio::test]
    async fn flush_clears_the_swap_marker_so_a_later_cold_load_reconciles() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/flushed.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/flushed.md").await.unwrap(), "disk-v1");

        cache
            .create_or_replace("/tmp/flushed.md", "saved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/flushed.md").unwrap();
        cache.flush_one("/tmp/flushed.md").await.unwrap();

        // Simulate a restart after the flush. If the marker weren't cleared,
        // this would be (wrongly) treated as a recovered swap.
        cache.invalidate("/tmp/flushed.md").unwrap();
        vfs.write_all(p("/tmp/flushed.md"), b"disk-v2-external")
            .await
            .unwrap();

        assert_eq!(
            cache.try_read_content("/tmp/flushed.md").await.unwrap(),
            "disk-v2-external",
            "a flushed buffer's marker must be cleared, so a later cold load reconciles"
        );
        assert!(!cache.swap_recovered("/tmp/flushed.md"));
    }

    /// A flush whose buffer text cannot be read must fail before it writes:
    /// the host file and its swap marker stay as they were.
    #[tokio::test]
    async fn flush_one_refuses_when_the_buffer_cannot_be_read() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/unreadable.md";

        vfs.write_all(p(path), b"disk-v1").await.unwrap();
        cache
            .create_or_replace(path, "unsaved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty(path).unwrap();
        cache.block_store.delete_document(file_context_id(path)).unwrap();

        let err = cache.flush_one(path).await.expect_err("flush must fail");
        assert!(matches!(err, FlushError::Backend(_)), "got {err:?}");
        assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"disk-v1");
        assert!(
            cache.db.lock().get_dirty_file_buffer(path).unwrap().is_some(),
            "the swap marker must survive a failed flush"
        );
    }

    #[tokio::test]
    async fn flush_one_refuses_an_unacknowledged_swap_then_succeeds_after_ack() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/ack.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/ack.md").await.unwrap(), "disk-v1");

        cache
            .create_or_replace("/tmp/ack.md", "unsaved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/ack.md").unwrap();
        cache.invalidate("/tmp/ack.md").unwrap();

        // Reload recovers the swap.
        assert_eq!(cache.try_read_content("/tmp/ack.md").await.unwrap(), "unsaved-edit");
        assert!(cache.swap_recovered("/tmp/ack.md"));

        let err = cache
            .flush_one("/tmp/ack.md")
            .await
            .expect_err("flush_one must refuse an unacknowledged recovered swap");
        assert!(
            matches!(err, FlushError::UnacknowledgedSwap { .. }),
            "refusal must point at acknowledge_swap, got: {err:?}"
        );
        // Disk must be untouched by the refused flush.
        assert_eq!(
            String::from_utf8(vfs.read_all(p("/tmp/ack.md")).await.unwrap()).unwrap(),
            "disk-v1"
        );

        cache.acknowledge_swap("/tmp/ack.md");
        assert!(!cache.swap_recovered("/tmp/ack.md"));
        cache
            .flush_one("/tmp/ack.md")
            .await
            .expect("flush_one must succeed once the swap is acknowledged");
        assert_eq!(
            String::from_utf8(vfs.read_all(p("/tmp/ack.md")).await.unwrap()).unwrap(),
            "unsaved-edit"
        );
    }

    #[tokio::test]
    async fn create_or_replace_refuses_on_a_recovered_swap_without_mutating_it() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/swap2.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/swap2.md").await.unwrap(), "disk-v1");

        cache
            .create_or_replace("/tmp/swap2.md", "unsaved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/swap2.md").unwrap();
        cache.invalidate("/tmp/swap2.md").unwrap();

        // Reload recovers the swap.
        assert_eq!(
            cache.try_read_content("/tmp/swap2.md").await.unwrap(),
            "unsaved-edit"
        );
        assert!(cache.swap_recovered("/tmp/swap2.md"));

        // A write onto the recovered-but-unacknowledged swap must refuse
        // instead of overwriting it — the same typed error `flush_one`
        // produces for this condition.
        let err = cache
            .create_or_replace("/tmp/swap2.md", "clobbering-write", PrincipalId::system())
            .await
            .expect_err("create_or_replace must refuse a recovered unacknowledged swap");
        assert_eq!(
            err,
            FlushError::UnacknowledgedSwap {
                path: "/tmp/swap2.md".to_string(),
            }
            .to_string(),
            "must carry the same message shape flush_one's refusal uses"
        );

        // The swap's content must be untouched — not the failed write's text.
        assert_eq!(
            cache.try_read_content("/tmp/swap2.md").await.unwrap(),
            "unsaved-edit",
            "a refused write must not have mutated the recovered buffer"
        );
        assert!(
            cache.swap_recovered("/tmp/swap2.md"),
            "still an unacknowledged swap — the refusal did not consume it"
        );
        // The durable marker must still be there — `/v/swap` keeps advertising
        // the (still-intact) unsaved work.
        assert!(
            cache
                .db
                .lock()
                .get_dirty_file_buffer("/tmp/swap2.md")
                .unwrap()
                .is_some(),
            "the dirty_file_buffers row must survive a refused write"
        );
    }

    #[tokio::test]
    async fn create_or_replace_refuses_a_recovered_swap_on_a_cold_cache_with_no_prior_read() {
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let db = tmp_db();
        let cache1 = FileDocumentCache::new(blocks.clone(), vfs.clone(), db.clone());

        vfs.write_all(p("/tmp/cold_swap.md"), b"disk-v1")
            .await
            .unwrap();
        assert_eq!(
            cache1.try_read_content("/tmp/cold_swap.md").await.unwrap(),
            "disk-v1"
        );
        cache1
            .create_or_replace("/tmp/cold_swap.md", "unsaved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache1.mark_dirty("/tmp/cold_swap.md").unwrap();
        // No `invalidate` here — `cache1` is simply dropped, standing in for
        // the kernel process restarting. `cache2` below shares nothing but
        // the durable block store and KernelDb.
        drop(cache1);

        let cache2 = FileDocumentCache::new(blocks, vfs, db);

        // The cold-path call itself: no `try_read_content`/`try_get_or_load` on
        // `cache2` before this — exactly the shape a fresh `write_file`/`kj
        // swap`-adjacent call would take against a just-restarted kernel.
        let err = cache2
            .create_or_replace("/tmp/cold_swap.md", "clobbering-write", PrincipalId::system())
            .await
            .expect_err("a cold create_or_replace must refuse an unacknowledged swap");
        assert_eq!(
            err,
            FlushError::UnacknowledgedSwap {
                path: "/tmp/cold_swap.md".to_string(),
            }
            .to_string(),
            "must carry the same message shape the warm path uses"
        );

        // The recovered swap's content must be untouched.
        assert_eq!(
            cache2.try_read_content("/tmp/cold_swap.md").await.unwrap(),
            "unsaved-edit",
            "a refused cold write must not have mutated the recovered buffer"
        );
        assert!(
            cache2.swap_recovered("/tmp/cold_swap.md"),
            "still an unacknowledged swap after the refusal"
        );
        assert!(
            cache2
                .db
                .lock()
                .get_dirty_file_buffer("/tmp/cold_swap.md")
                .unwrap()
                .is_some(),
            "the dirty_file_buffers row must survive a refused cold write"
        );
    }

    #[tokio::test]
    async fn flush_one_guarded_refuses_when_disk_moved_then_force_overrides() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/w12.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/w12.md").await.unwrap(), "disk-v1");

        cache
            .create_or_replace("/tmp/w12.md", "local-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/w12.md").unwrap();

        // External writer moves disk out from under the buffer.
        vfs.write_all(p("/tmp/w12.md"), b"external-edit")
            .await
            .unwrap();

        let err = cache
            .flush_one_guarded("/tmp/w12.md", false)
            .await
            .expect_err("a plain flush must refuse once disk moved under the buffer");
        assert!(
            matches!(err, FlushError::DiskChanged { .. }),
            "expected DiskChanged, got: {err:?}"
        );
        // The refusal must not touch disk.
        assert_eq!(
            String::from_utf8(vfs.read_all(p("/tmp/w12.md")).await.unwrap()).unwrap(),
            "external-edit"
        );

        // `:w!` overrides.
        cache
            .flush_one_guarded("/tmp/w12.md", true)
            .await
            .expect("force must override the W12 refusal");
        assert_eq!(
            String::from_utf8(vfs.read_all(p("/tmp/w12.md")).await.unwrap()).unwrap(),
            "local-edit"
        );
    }

    /// The non-refusal case: a flush proceeds normally when disk did not move
    /// under the buffer, and clears the swap marker exactly like `flush_one`.
    #[tokio::test]
    async fn flush_one_guarded_allows_a_flush_when_disk_did_not_move() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/w12_ok.md"), b"disk-v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/w12_ok.md").await.unwrap(), "disk-v1");

        cache
            .create_or_replace("/tmp/w12_ok.md", "local-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/w12_ok.md").unwrap();

        cache
            .flush_one_guarded("/tmp/w12_ok.md", false)
            .await
            .expect("flush must succeed when disk did not move");
        assert_eq!(
            String::from_utf8(vfs.read_all(p("/tmp/w12_ok.md")).await.unwrap()).unwrap(),
            "local-edit"
        );

        // Swap marker cleared: a later cold load reconciles against disk
        // instead of recovering a (nonexistent) unacknowledged swap.
        cache.invalidate("/tmp/w12_ok.md").unwrap();
        vfs.write_all(p("/tmp/w12_ok.md"), b"disk-v2-external")
            .await
            .unwrap();
        assert_eq!(
            cache.try_read_content("/tmp/w12_ok.md").await.unwrap(),
            "disk-v2-external"
        );
        assert!(!cache.swap_recovered("/tmp/w12_ok.md"));
    }

    /// Force is not a bypass for rule 4: `:w!` overrides "disk changed," not
    /// "you have not been told about a recovered swap."
    #[tokio::test]
    async fn flush_one_guarded_still_refuses_an_unacknowledged_swap_even_when_forced() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/w12_swap.md"), b"disk-v1")
            .await
            .unwrap();
        assert_eq!(
            cache.try_read_content("/tmp/w12_swap.md").await.unwrap(),
            "disk-v1"
        );

        cache
            .create_or_replace("/tmp/w12_swap.md", "unsaved-edit", PrincipalId::system())
            .await
            .unwrap();
        cache.mark_dirty("/tmp/w12_swap.md").unwrap();
        cache.invalidate("/tmp/w12_swap.md").unwrap();

        // Reload recovers the swap.
        assert_eq!(
            cache.try_read_content("/tmp/w12_swap.md").await.unwrap(),
            "unsaved-edit"
        );
        assert!(cache.swap_recovered("/tmp/w12_swap.md"));

        let err = cache
            .flush_one_guarded("/tmp/w12_swap.md", true)
            .await
            .expect_err("force must not bypass the unacknowledged-swap refusal");
        assert!(
            matches!(err, FlushError::UnacknowledgedSwap { .. }),
            "expected UnacknowledgedSwap even when forced, got: {err:?}"
        );
    }

    // Pinning and eviction

    #[tokio::test]
    async fn mark_dirty_and_flush_one_refuse_a_never_loaded_path() {
        let (_vfs, cache) = tmp_cache().await;

        let err = cache
            .mark_dirty("/tmp/never_loaded.txt")
            .expect_err("mark_dirty on an uncached path must fail, not silently succeed");
        assert!(
            err.contains("never_loaded.txt"),
            "error must name the path: {err}"
        );

        let err = cache
            .flush_one("/tmp/never_loaded.txt")
            .await
            .expect_err("flush_one on an uncached path must fail, not silently succeed");
        assert!(
            matches!(err, FlushError::NotCached { .. }),
            "expected NotCached, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn mark_dirty_and_flush_one_refuse_after_real_eviction() {
        let (vfs, mut cache) = tmp_cache().await;
        cache.max_cached = 2;

        vfs.write_all(p("/tmp/evictee.txt"), b"v1").await.unwrap();
        assert_eq!(cache.try_read_content("/tmp/evictee.txt").await.unwrap(), "v1");

        // Two more clean loads push the cache past cap=2 — evict_if_needed
        // drops the oldest clean entry each time, exactly like an unrelated
        // MCP read/kaish `cat` would in production.
        vfs.write_all(p("/tmp/other1.txt"), b"o1").await.unwrap();
        cache.try_read_content("/tmp/other1.txt").await.unwrap();
        vfs.write_all(p("/tmp/other2.txt"), b"o2").await.unwrap();
        cache.try_read_content("/tmp/other2.txt").await.unwrap();

        assert!(
            !cache
                .cache
                .read()
                .contains_key(&file_context_id("/tmp/evictee.txt")),
            "setup: the target must actually be evicted for this test to mean anything"
        );

        let err = cache
            .mark_dirty("/tmp/evictee.txt")
            .expect_err("mark_dirty on an evicted path must fail, not silently succeed");
        assert!(err.contains("evictee.txt"), "error must name the path: {err}");
        assert!(
            cache
                .db
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .all(|r| r.path != "/tmp/evictee.txt"),
            "a refused mark_dirty must not record a swap row"
        );

        let err = cache
            .flush_one("/tmp/evictee.txt")
            .await
            .expect_err("flush_one on an evicted path must fail, not silently succeed");
        assert!(
            matches!(err, FlushError::NotCached { .. }),
            "expected NotCached, got: {err:?}"
        );
        assert_eq!(
            String::from_utf8(vfs.read_all(p("/tmp/evictee.txt")).await.unwrap()).unwrap(),
            "v1",
            "a refused flush must not touch disk"
        );
    }

    #[tokio::test]
    async fn pin_protects_a_clean_entry_from_eviction_then_unpin_releases_it() {
        let (vfs, mut cache) = tmp_cache().await;
        cache.max_cached = 1;

        vfs.write_all(p("/tmp/pinned.txt"), b"v1").await.unwrap();
        cache.try_read_content("/tmp/pinned.txt").await.unwrap();
        cache.pin("/tmp/pinned.txt", 1).expect("pin a cached entry");

        // A second clean load would normally evict the only slot (cap=1) —
        // the pin must stop it.
        vfs.write_all(p("/tmp/other.txt"), b"o1").await.unwrap();
        cache.try_read_content("/tmp/other.txt").await.unwrap();

        assert!(
            cache
                .cache
                .read()
                .contains_key(&file_context_id("/tmp/pinned.txt")),
            "a pinned entry must survive eviction pressure"
        );
        // mark_dirty succeeding (not NotCached) proves the entry is still
        // the SAME one — not silently evicted and reloaded fresh.
        cache
            .mark_dirty("/tmp/pinned.txt")
            .expect("pinned entry must still be cached");
        cache.flush_one("/tmp/pinned.txt").await.unwrap();

        cache.unpin("/tmp/pinned.txt", 1);

        // With the pin released, one more clean load evicts the
        // now-least-recently-used pinned.txt under the same cap=1 pressure.
        vfs.write_all(p("/tmp/other2.txt"), b"o2").await.unwrap();
        cache.try_read_content("/tmp/other2.txt").await.unwrap();
        assert!(
            !cache
                .cache
                .read()
                .contains_key(&file_context_id("/tmp/pinned.txt")),
            "unpin must restore ordinary LRU eviction"
        );
    }

    #[tokio::test]
    async fn invalidate_and_invalidate_document_refuse_a_pinned_entry() {
        let (vfs, cache) = tmp_cache().await;

        vfs.write_all(p("/tmp/held.txt"), b"v1").await.unwrap();
        cache.try_read_content("/tmp/held.txt").await.unwrap();
        cache.pin("/tmp/held.txt", 7).expect("pin a cached entry");

        let err = cache
            .invalidate("/tmp/held.txt")
            .expect_err("invalidate must refuse a pinned entry");
        assert!(err.contains("/tmp/held.txt"), "error must name the path: {err}");
        assert!(err.contains("editor session 7"), "error must name the session: {err}");
        assert!(err.contains("argument list"), "error must name the hidden-buffer case: {err}");
        assert!(
            cache
                .cache
                .read()
                .contains_key(&file_context_id("/tmp/held.txt")),
            "a refused invalidate must not remove the entry"
        );

        let err = cache
            .invalidate_document("/tmp/held.txt")
            .expect_err("invalidate_document must refuse a pinned entry too");
        assert!(err.contains("/tmp/held.txt"), "error must name the path: {err}");
        assert!(
            cache
                .cache
                .read()
                .contains_key(&file_context_id("/tmp/held.txt")),
            "a refused invalidate_document must not remove the entry"
        );
        assert_eq!(
            cache.try_read_content("/tmp/held.txt").await.unwrap(),
            "v1",
            "the pinned entry's content must be untouched"
        );

        // Once unpinned, both proceed normally.
        cache.unpin("/tmp/held.txt", 7);
        cache
            .invalidate("/tmp/held.txt")
            .expect("invalidate must succeed once unpinned");
        assert!(
            !cache
                .cache
                .read()
                .contains_key(&file_context_id("/tmp/held.txt")),
            "an unpinned invalidate must remove the entry"
        );
    }

    /// A cache over one host directory mounted at `/work`, with `f` holding
    /// `first`.
    async fn host_cache(first: &str) -> (tempfile::TempDir, FileDocumentCache) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("f"), first).unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/work", crate::vfs::LocalBackend::new(root.path())).await;
        let cache = FileDocumentCache::new(shared_block_store(PrincipalId::system()), vfs, tmp_db());
        (root, cache)
    }

    /// Replace `f` with a file stamped before the one it replaces, as `cp -p`,
    /// `mv` and `rsync -a` do.
    fn replace_with_older_file(root: &Path, text: &str) {
        let target = root.join("f");
        let earlier = std::fs::metadata(&target).unwrap().modified().unwrap() - std::time::Duration::from_secs(3600);
        std::fs::write(&target, text).unwrap();
        std::fs::File::options().write(true).open(&target).unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(earlier)).unwrap();
    }

    #[tokio::test]
    async fn a_file_replaced_by_an_older_one_is_read_again() {
        let (root, cache) = host_cache("first\n").await;
        assert_eq!(cache.try_read_content("/work/f").await.unwrap(), "first\n");
        replace_with_older_file(root.path(), "older\n");
        assert_eq!(cache.try_read_content("/work/f").await.unwrap(), "older\n");
    }

    #[tokio::test]
    async fn the_guarded_write_refuses_a_file_replaced_by_an_older_one() {
        let (root, cache) = host_cache("first\n").await;
        cache.try_read_content("/work/f").await.unwrap();
        cache.create_or_replace("/work/f", "edited\n", PrincipalId::system()).await.unwrap();
        cache.mark_dirty("/work/f").unwrap();
        replace_with_older_file(root.path(), "older\n");
        let result = cache.flush_one_guarded("/work/f", false).await;
        assert!(matches!(result, Err(FlushError::DiskChanged { .. })), "{result:?}");
        assert_eq!(std::fs::read_to_string(root.path().join("f")).unwrap(), "older\n");
    }

    #[tokio::test]
    async fn the_guarded_write_does_not_recreate_a_deleted_file() {
        let (vfs, cache) = tmp_cache().await;
        let path = "/tmp/gone.txt";
        vfs.write_all(Path::new(path), b"first\n").await.unwrap();
        cache.try_read_content(path).await.unwrap();
        cache.create_or_replace(path, "edited\n", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();
        vfs.unlink(Path::new(path)).await.unwrap();

        let result = cache.flush_one_guarded(path, false).await;
        assert!(matches!(result, Err(FlushError::DiskChanged { .. })), "{result:?}");
        assert!(!vfs.exists(Path::new(path)).await, "the deleted file came back");
        cache.flush_one_guarded(path, true).await.unwrap();
        assert_eq!(vfs.read_all(Path::new(path)).await.unwrap(), b"edited\n");
    }

    #[tokio::test]
    async fn the_guarded_write_fails_when_the_file_cannot_be_checked() {
        let (vfs, backend, cache) = paused_cache().await;
        let path = "/tmp/unchecked.txt";
        vfs.write_all(Path::new(path), b"first\n").await.unwrap();
        cache.try_read_content(path).await.unwrap();
        cache.create_or_replace(path, "edited\n", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        backend.pause_next(Pause::GetattrFails);
        let flush = tokio::spawn({
            let cache = cache.clone();
            async move { cache.flush_one_guarded(path, false).await }
        });
        backend.holding().await;
        backend.release();
        let result = flush.await.unwrap();
        assert!(matches!(result, Err(FlushError::Backend(_))), "{result:?}");
        assert_eq!(vfs.read_all(Path::new(path)).await.unwrap(), b"first\n");
    }

    /// Eviction takes only clean entries: a dirty one holds the only route to
    /// writing its unsaved text.
    #[tokio::test]
    async fn eviction_passes_over_a_buffer_with_unsaved_text() {
        let (vfs, mut cache) = tmp_cache().await;
        cache.max_cached = 1;
        let path = "/tmp/unsaved.txt";
        vfs.write_all(Path::new(path), b"v1").await.unwrap();
        cache.try_read_content(path).await.unwrap();
        cache.create_or_replace(path, "unsaved", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();

        vfs.write_all(Path::new("/tmp/other.txt"), b"o").await.unwrap();
        cache.try_read_content("/tmp/other.txt").await.unwrap();

        cache.flush_one(path).await.unwrap();
        assert_eq!(vfs.read_all(Path::new(path)).await.unwrap(), b"unsaved");
    }

    /// Give `f` the same text under another stamp, `by` seconds from the old
    /// one, as `touch`, `cp -p`, `rsync -a` and re-extraction do.
    fn restamp(root: &Path, by: i64) {
        let target = root.join("f");
        let old = std::fs::metadata(&target).unwrap().modified().unwrap();
        let shift = std::time::Duration::from_secs(by.unsigned_abs());
        let new = if by < 0 { old - shift } else { old + shift };
        std::fs::File::options().write(true).open(&target).unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(new)).unwrap();
    }

    #[tokio::test]
    async fn a_new_stamp_on_the_same_text_is_not_a_change() {
        for by in [-3600, 3600] {
            let (root, cache) = host_cache("first\n").await;
            cache.try_read_content("/work/f").await.unwrap();
            cache.create_or_replace("/work/f", "edited\n", PrincipalId::system()).await.unwrap();
            cache.mark_dirty("/work/f").unwrap();
            restamp(root.path(), by);
            // A read of the unsaved buffer looks at the disk too.
            assert_eq!(cache.try_read_content("/work/f").await.unwrap(), "edited\n");
            assert!(!cache.disk_changed_since_load("/work/f"), "restamped by {by}s: flagged as changed");
            restamp(root.path(), by);
            cache.flush_one_guarded("/work/f", false).await.unwrap_or_else(|e| panic!("restamped by {by}s: {e}"));
            assert_eq!(std::fs::read_to_string(root.path().join("f")).unwrap(), "edited\n");
        }
    }
}

#[cfg(test)]
mod buffers_tests;
