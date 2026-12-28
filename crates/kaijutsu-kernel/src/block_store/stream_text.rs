//! Pull-based streaming text state, asynchronous `block_chunks` flushing, and
//! `readText` slicing using opaque generation tokens and Unicode scalar
//! (`char`) offsets.
//!
//! Stated exception to "commit, then publish" (`docs/storage.md`, Step 6):
//! streamed deltas append directly to the in-memory `String` without bumping
//! `documents.version`, notify waiting `readText` callers immediately, and
//! flush asynchronously to `block_chunks` (and synchronously ahead of any
//! structural mutation on the same block).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use kaijutsu_types::{BlockId, ContextId, PrincipalId, Role, Status, TextReadRequest, TextReadResponse, TextReadSlice};
use tokio::sync::Notify;

use super::{BlockStore, BlockStoreError, BlockStoreResult, SharedBlockStore};
use crate::flows::BlockFlow;

/// Hard server cap on `readText`'s `waitMs` parameter.
pub const MAX_READ_TEXT_WAIT_MS: u64 = 5_000;

/// Maximum total text bytes returned in one `readText` response (prevents 128
/// gen-mismatch full-block copies from blowing memory on a single RPC).
pub const MAX_READ_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Default periodic flush interval for the background `block_chunks` flusher.
pub const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// Per-block in-memory streaming state.
#[derive(Debug)]
struct BlockStreamState {
    generation: u64,
    last_delta_at: Instant,
    rate_chars_per_sec: f32,
    flushed_byte_len: usize,
}

/// Shared tracker attached to a [`BlockStore`].
pub(crate) struct StreamTracker {
    next_gen: AtomicU64,
    blocks: DashMap<BlockId, BlockStreamState>,
    dirty: DashMap<(ContextId, BlockId), ()>,
    ctx_notify: DashMap<ContextId, Arc<Notify>>,
    flush_notify: Arc<Notify>,
    flush_scheduled: AtomicBool,
}

impl Default for StreamTracker {
    fn default() -> Self {
        // Seed from wall-clock nanoseconds (never 0) so opaque generation
        // tokens do not collide across process restarts.
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| (d.as_nanos() as u64) | 1)
            .unwrap_or(1);
        Self {
            next_gen: AtomicU64::new(seed),
            blocks: DashMap::new(),
            dirty: DashMap::new(),
            ctx_notify: DashMap::new(),
            flush_notify: Arc::new(Notify::new()),
            flush_scheduled: AtomicBool::new(false),
        }
    }
}

impl StreamTracker {
    fn alloc_gen(&self) -> u64 {
        let mut g = self.next_gen.fetch_add(1, Ordering::Relaxed);
        if g == 0 {
            g = self.next_gen.fetch_add(1, Ordering::Relaxed);
        }
        g
    }

    pub(crate) fn current_gen(&self, block_id: &BlockId, current_byte_len: usize) -> u64 {
        if let Some(entry) = self.blocks.get(block_id) {
            return entry.generation;
        }
        let generation = self.alloc_gen();
        self.blocks
            .entry(*block_id)
            .or_insert_with(|| BlockStreamState {
                generation,
                last_delta_at: Instant::now(),
                rate_chars_per_sec: 0.0,
                flushed_byte_len: current_byte_len,
            })
            .generation
    }

    /// Bump a block's generation after a replacement, non-append edit, or
    /// delete so clients holding an older `(gen, have)` re-sync from offset 0.
    pub(crate) fn bump_gen(&self, context_id: ContextId, block_id: &BlockId, flushed_byte_len: usize) {
        let generation = self.alloc_gen();
        self.dirty.remove(&(context_id, *block_id));
        self.blocks.insert(
            *block_id,
            BlockStreamState {
                generation,
                last_delta_at: Instant::now(),
                rate_chars_per_sec: 0.0,
                flushed_byte_len,
            },
        );
        self.notify_context(context_id);
    }

    /// Bump generation for every block belonging to `context_id` (used after a
    /// failed-commit rollback so readers cannot splice stale unflushed tails).
    pub(crate) fn bump_gen_for_context(&self, context_id: ContextId, block_lens: &[(BlockId, usize)]) {
        self.dirty.retain(|(ctx, _), _| *ctx != context_id);
        for (block_id, byte_len) in block_lens {
            let generation = self.alloc_gen();
            self.blocks.insert(
                *block_id,
                BlockStreamState {
                    generation,
                    last_delta_at: Instant::now(),
                    rate_chars_per_sec: 0.0,
                    flushed_byte_len: *byte_len,
                },
            );
        }
        self.notify_context(context_id);
    }

    pub(crate) fn forget_block(&self, context_id: ContextId, block_id: &BlockId) {
        self.dirty.remove(&(context_id, *block_id));
        self.blocks.remove(block_id);
        self.notify_context(context_id);
    }

    pub(crate) fn forget_context(&self, context_id: ContextId) {
        self.dirty.retain(|(ctx, _), _| *ctx != context_id);
        self.blocks.retain(|id, _| id.context_id != context_id);
        self.ctx_notify.remove(&context_id);
    }

    pub(crate) fn notifier(&self, context_id: ContextId) -> Arc<Notify> {
        self.ctx_notify
            .entry(context_id)
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    pub(crate) fn notify_context(&self, context_id: ContextId) {
        if let Some(n) = self.ctx_notify.get(&context_id) {
            n.notify_waiters();
        }
    }

    fn record_delta(
        &self,
        context_id: ContextId,
        block_id: BlockId,
        delta: &str,
        byte_len_before: usize,
    ) -> u64 {
        let now = Instant::now();
        let delta_chars = delta.chars().count() as f32;
        let generation = self.alloc_gen();
        let mut entry = self.blocks.entry(block_id).or_insert_with(|| BlockStreamState {
            generation,
            last_delta_at: now,
            rate_chars_per_sec: 0.0,
            flushed_byte_len: byte_len_before,
        });
        let dt = now.duration_since(entry.last_delta_at).as_secs_f32().max(0.001);
        let inst_rate = delta_chars / dt;
        entry.rate_chars_per_sec = if entry.rate_chars_per_sec == 0.0 {
            inst_rate
        } else {
            0.7 * entry.rate_chars_per_sec + 0.3 * inst_rate
        };
        entry.last_delta_at = now;
        let out_gen = entry.generation;
        drop(entry);
        self.dirty.insert((context_id, block_id), ());
        if !self.flush_scheduled.swap(true, Ordering::AcqRel) {
            self.flush_notify.notify_one();
        }
        self.notify_context(context_id);
        out_gen
    }

    pub(crate) fn clear_flush_scheduled(&self) {
        self.flush_scheduled.store(false, Ordering::Release);
    }

    pub(crate) fn take_dirty_for_context(&self, context_id: ContextId) -> Vec<BlockId> {
        let ids: Vec<BlockId> = self
            .dirty
            .iter()
            .filter(|entry| entry.key().0 == context_id)
            .map(|entry| entry.key().1)
            .collect();
        for id in &ids {
            self.dirty.remove(&(context_id, *id));
        }
        ids
    }

    pub(crate) fn take_all_dirty(&self) -> Vec<(ContextId, BlockId)> {
        let keys: Vec<(ContextId, BlockId)> = self.dirty.iter().map(|e| *e.key()).collect();
        for key in &keys {
            self.dirty.remove(key);
        }
        keys
    }

    pub(crate) fn metrics(&self, block_id: &BlockId, current_byte_len: usize) -> (u64, f32, u64) {
        if let Some(entry) = self.blocks.get(block_id) {
            let age_ms = Instant::now()
                .duration_since(entry.last_delta_at)
                .as_millis()
                .min(u64::MAX as u128) as u64;
            (entry.generation, entry.rate_chars_per_sec, age_ms)
        } else {
            (self.current_gen(block_id, current_byte_len), 0.0, 0)
        }
    }

    pub(crate) fn flushed_byte_len(&self, block_id: &BlockId) -> Option<usize> {
        self.blocks.get(block_id).map(|e| e.flushed_byte_len)
    }

    pub(crate) fn set_flushed_byte_len(&self, block_id: &BlockId, byte_len: usize) {
        if let Some(mut entry) = self.blocks.get_mut(block_id) {
            entry.flushed_byte_len = byte_len;
        }
    }
}

/// Compute suggested client backoff (`nextPollMs`) from the returned slices.
pub(crate) fn compute_next_poll_ms(slices: &[TextReadSlice]) -> u64 {
    let mut any_open = false;
    let mut min_age_ms = u64::MAX;
    let mut max_rate = 0.0f32;
    for s in slices {
        if !s.finished && !s.missing {
            any_open = true;
            min_age_ms = min_age_ms.min(s.last_delta_age_ms);
            if s.rate > max_rate {
                max_rate = s.rate;
            }
        }
    }
    if !any_open {
        return 0;
    }
    if min_age_ms < 200 || max_rate > 20.0 {
        50
    } else if min_age_ms < 1_000 {
        150
    } else {
        400
    }
}

/// Slice `content` starting at 0-based Unicode scalar (`char`) offset `have`.
/// Returns `(char_len, suffix)` when `have <= char_len`, or `None` when
/// `have > char_len`.
fn slice_from_char_offset(content: &str, have: usize) -> Option<(u64, &str)> {
    let char_len = content.chars().count();
    if have > char_len {
        return None;
    }
    if have == char_len {
        return Some((char_len as u64, ""));
    }
    let byte_idx = content.char_indices().nth(have).map(|(i, _)| i).unwrap_or(content.len());
    Some((char_len as u64, &content[byte_idx..]))
}

impl BlockStore {
    /// Append a streamed text delta directly to the block's in-memory `String`
    /// without bumping `documents.version` or writing SQLite inline. Marks the
    /// block dirty for the async `block_chunks` flusher, emits the internal-only
    /// `BlockFlow::TextAppended` event (dropped from the wire by `kind() -> None`
    /// while keeping `editor-reconciler` fed), and wakes waiting `readText`
    /// polls. Restricted to running `Role::Model` blocks.
    pub(crate) fn append_stream_text_as(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        text: &str,
        author: Option<PrincipalId>,
    ) -> BlockStoreResult<u64> {
        self.ensure_loaded(context_id)?;
        let (generation, version) = {
            let mut entry = self
                .get_mut(context_id)
                .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
            let header = entry
                .doc
                .get_block_header(block_id)
                .ok_or_else(|| BlockStoreError::Validation(format!("block {} not found", block_id.to_key())))?;
            if header.role != Role::Model || header.status != Status::Running {
                return Err(BlockStoreError::Validation(format!(
                    "append_stream_text_as requires a running Model block, got {:?}/{:?} for {}",
                    header.role, header.status, block_id.to_key()
                )));
            }
            let before_bytes = entry.doc.block_content_len(block_id).unwrap_or(0);
            if text.is_empty() {
                return Ok(self.stream_tracker.current_gen(block_id, before_bytes));
            }
            if let Some(p) = author {
                entry.doc.set_principal_id(p);
                *entry.last_agent.write() = p;
            }
            entry.doc.append_text(block_id, text)?;
            let generation = self
                .stream_tracker
                .record_delta(context_id, *block_id, text, before_bytes);
            (generation, entry.version())
        };
        // Emit internal-only flow for `editor-reconciler` (off-wire because
        // `BlockFlow::TextAppended.kind()` returns `None`).
        if let Some(flows) = &self.block_flows {
            flows.publish(BlockFlow::TextAppended {
                context_id,
                block_id: *block_id,
                suffix: Arc::from(text),
                version,
                source: crate::flows::OpSource::Local,
            });
        }
        Ok(generation)
    }

    /// Flush every pending streamed tail for `context_id` into `block_chunks`
    /// using the caller's optional DB guard (called ahead of structural
    /// mutations so `blocks.char_len` and `block_chunks` stay consistent).
    ///
    /// Strict lock order: `documents` -> `db` -> `stream_tracker.blocks`.
    /// Serializing `(expected_gen, flushed_byte_len)` read + SQL append +
    /// `set_flushed_byte_len` under `db.lock()` prevents double-appends and
    /// stale tails without introducing a separate mutex.
    pub(crate) fn flush_context_stream_chunks(
        &self,
        context_id: ContextId,
        entry: &super::DocumentEntry,
        supplied_db: Option<&crate::kernel_db::KernelDb>,
    ) {
        let dirty = self.stream_tracker.take_dirty_for_context(context_id);
        if dirty.is_empty() {
            return;
        }
        let Some(handle) = self.db.as_ref() else {
            return;
        };
        let owned_guard;
        let db = match supplied_db {
            Some(db) => db,
            None => {
                owned_guard = handle.lock();
                &owned_guard
            }
        };
        for block_id in dirty {
            let Some(snap) = entry.doc.get_block_snapshot(&block_id) else {
                self.stream_tracker.forget_block(context_id, &block_id);
                continue;
            };
            let flushed = self
                .stream_tracker
                .flushed_byte_len(&block_id)
                .unwrap_or(0)
                .min(snap.content.len());
            if flushed >= snap.content.len() {
                continue;
            }
            let tail = &snap.content[flushed..];
            let char_len = snap.content.chars().count();
            match db.flush_stream_chunk(context_id, &block_id, tail, char_len) {
                Ok(()) => self
                    .stream_tracker
                    .set_flushed_byte_len(&block_id, snap.content.len()),
                Err(error) => {
                    tracing::error!(%context_id, block = %block_id.to_key(), %error, "failed to flush streamed chunk");
                    self.stream_tracker.dirty.insert((context_id, block_id), ());
                }
            }
        }
    }

    /// Flush all pending streamed chunks across every context without holding
    /// any `DashMap` guard across blocking SQLite calls. Strict lock order is
    /// `documents` (released before SQLite) -> `db` -> `stream_tracker.blocks`.
    /// Two concurrent flushers serialize on `db.lock()` and re-check
    /// `(expected_gen, flushed_byte_len)` inside it so tails are written once.
    pub fn flush_all_stream_chunks(&self) -> usize {
        self.stream_tracker.clear_flush_scheduled();
        let dirty = self.stream_tracker.take_all_dirty();
        let mut pending: Vec<(ContextId, BlockId, String, u64)> = Vec::new();
        for (context_id, block_id) in dirty {
            let Some(entry) = self.documents.get(&context_id) else {
                continue;
            };
            if entry.poisoned {
                continue;
            }
            let Some(snap) = entry.doc.get_block_snapshot(&block_id) else {
                drop(entry);
                self.stream_tracker.forget_block(context_id, &block_id);
                continue;
            };
            let (generation, _, _) = self.stream_tracker.metrics(&block_id, snap.content.len());
            pending.push((context_id, block_id, snap.content, generation));
        }
        let mut flushed_count = 0;
        let Some(handle) = self.db.as_ref() else {
            return 0;
        };
        for (context_id, block_id, content, expected_gen) in pending {
            let db = handle.lock();
            // Re-check generation and flushed offset strictly inside `db.lock()`
            // so concurrent flushers never double-append and `replace_text`
            // never lets a stale tail land after it.
            let current_gen = self.stream_tracker.blocks.get(&block_id).map(|e| e.generation);
            if current_gen != Some(expected_gen) {
                continue;
            }
            let flushed = self
                .stream_tracker
                .flushed_byte_len(&block_id)
                .unwrap_or(0)
                .min(content.len());
            if flushed >= content.len() {
                continue;
            }
            let tail = &content[flushed..];
            let char_len = content.chars().count();
            match db.flush_stream_chunk(context_id, &block_id, tail, char_len) {
                Ok(()) => {
                    self.stream_tracker.set_flushed_byte_len(&block_id, content.len());
                    flushed_count += 1;
                }
                Err(error) => {
                    tracing::error!(%context_id, block = %block_id.to_key(), %error, "failed to flush streamed chunk");
                    self.stream_tracker.dirty.insert((context_id, block_id), ());
                }
            }
        }
        flushed_count
    }

    /// Snapshot streaming tails for the requested blocks without touching SQLite.
    pub fn read_text(
        &self,
        context_id: ContextId,
        requests: &[TextReadRequest],
    ) -> BlockStoreResult<TextReadResponse> {
        self.ensure_loaded(context_id)?;
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let mut slices = Vec::with_capacity(requests.len());
        let mut total_bytes: usize = 0;
        for req in requests {
            let Some(snap) = entry.doc.get_block_snapshot(&req.block_id) else {
                slices.push(TextReadSlice {
                    block_id: req.block_id,
                    generation: 0,
                    is_append: false,
                    offset: 0,
                    len: 0,
                    text: String::new(),
                    finished: true,
                    missing: true,
                    rate: 0.0,
                    last_delta_age_ms: 0,
                });
                continue;
            };
            let (generation, raw_rate, age_ms) = self.stream_tracker.metrics(&req.block_id, snap.content.len());
            let finished = snap.status.is_terminal();
            let rate = if finished { 0.0 } else { raw_rate };
            let (is_append, offset, len, text) = if req.generation != 0 && req.generation == generation {
                match slice_from_char_offset(&snap.content, req.have as usize) {
                    Some((len, suffix)) => (true, req.have, len, suffix.to_string()),
                    None => (
                        false,
                        0,
                        snap.content.chars().count() as u64,
                        snap.content,
                    ),
                }
            } else {
                (
                    false,
                    0,
                    snap.content.chars().count() as u64,
                    snap.content,
                )
            };
            if total_bytes.saturating_add(text.len()) > MAX_READ_TEXT_BYTES && !slices.is_empty() {
                break;
            }
            total_bytes = total_bytes.saturating_add(text.len());
            slices.push(TextReadSlice {
                block_id: req.block_id,
                generation,
                is_append,
                offset,
                len,
                text,
                finished,
                missing: false,
                rate,
                last_delta_age_ms: age_ms,
            });
        }
        let next_poll_ms = compute_next_poll_ms(&slices);
        Ok(TextReadResponse {
            slices,
            next_poll_ms,
        })
    }

    /// Pull streaming tails, waiting up to `min(wait_ms, MAX_READ_TEXT_WAIT_MS)`
    /// if no requested block has new text and at least one remains open.
    pub async fn read_text_wait(
        &self,
        context_id: ContextId,
        requests: &[TextReadRequest],
        wait_ms: u64,
    ) -> BlockStoreResult<TextReadResponse> {
        let clamped = wait_ms.min(MAX_READ_TEXT_WAIT_MS);
        let notify = self.stream_tracker.notifier(context_id);
        let notified = notify.notified();
        tokio::pin!(notified);
        // Register the waiter BEFORE calling `read_text` so a delta landing
        // between `read_text` and awaiting cannot be lost.
        notified.as_mut().enable();
        let first = self.read_text(context_id, requests)?;
        if clamped == 0 {
            return Ok(first);
        }
        let has_update = first.slices.iter().any(|s| !s.text.is_empty() || s.finished || s.missing);
        let any_open = first.slices.iter().any(|s| !s.finished && !s.missing);
        if has_update || !any_open {
            return Ok(first);
        }
        let _ = tokio::time::timeout(Duration::from_millis(clamped), notified).await;
        self.read_text(context_id, requests)
    }

    /// Background async flusher for pending streamed `block_chunks`.
    pub fn flush_notifier(&self) -> Arc<Notify> {
        self.stream_tracker.flush_notify.clone()
    }
}

/// Spawn the asynchronous background `block_chunks` flusher task.
pub fn spawn_stream_flusher(store: SharedBlockStore) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(&store);
    let notify = store.flush_notifier();
    tokio::spawn(async move {
        loop {
            let _ = tokio::time::timeout(STREAM_FLUSH_INTERVAL, notify.notified()).await;
            let Some(store) = weak.upgrade() else {
                break;
            };
            store.flush_all_stream_chunks();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_store::DocumentKind;
    use crate::kernel_db::KernelDb;
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};

    fn rig() -> (tempfile::TempDir, Arc<parking_lot::Mutex<KernelDb>>, BlockStore, ContextId, BlockId) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(dir.path().join("kernel.db")).unwrap()));
        let creator = PrincipalId::system();
        let ws = db.lock().get_or_create_default_workspace(creator).unwrap();
        let store = BlockStore::with_db(db.clone(), ws, creator);
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let block = store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "a", Status::Running, ContentType::Plain)
            .unwrap();
        (dir, db, store, ctx, block)
    }

    #[tokio::test]
    async fn stream_append_does_not_bump_version_and_slices_by_char_offset() {
        let (_dir, db, store, ctx, block) = rig();
        let v_before = store.version(ctx).unwrap();
        let gen1 = store.append_stream_text_as(ctx, &block, "日本🦖", None).unwrap();
        assert_eq!(store.version(ctx).unwrap(), v_before, "stream append must not bump document version");

        // First read (gen 0, have 0) returns full text with exact char count (1 + 3 = 4).
        let r1 = store.read_text(ctx, &[TextReadRequest { block_id: block, generation: 0, have: 0 }]).unwrap();
        let s1 = &r1.slices[0];
        assert_eq!(s1.generation, gen1);
        assert!(!s1.is_append);
        assert_eq!((s1.offset, s1.len), (0, 4));
        assert_eq!(s1.text, "a日本🦖");
        assert!(!s1.finished);
        assert!(r1.next_poll_ms > 0);

        // Append more Unicode scalars and poll with (gen1, have=4).
        store.append_stream_text_as(ctx, &block, "語!", None).unwrap();
        assert_eq!(store.version(ctx).unwrap(), v_before);
        let r2 = store.read_text(ctx, &[TextReadRequest { block_id: block, generation: gen1, have: 4 }]).unwrap();
        let s2 = &r2.slices[0];
        assert!(s2.is_append);
        assert_eq!((s2.offset, s2.len), (4, 6));
        assert_eq!(s2.text, "語!");

        // Async flush persists to `block_chunks` without bumping `documents.version`.
        assert_eq!(store.flush_all_stream_chunks(), 1);
        assert_eq!(store.version(ctx).unwrap(), v_before);
        let rows = db.lock().read_block_rows(ctx).unwrap();
        assert_eq!(rows.live[0].content, "a日本🦖語!");
        assert_eq!(rows.version, v_before);

        // Replacing text bumps `gen` so stale `(gen1, 6)` receives full replacement.
        store.replace_text_as(ctx, &block, "reset", None).unwrap();
        let r3 = store.read_text(ctx, &[TextReadRequest { block_id: block, generation: gen1, have: 6 }]).unwrap();
        assert!(!r3.slices[0].is_append);
        assert_ne!(r3.slices[0].generation, gen1);
        assert_eq!(r3.slices[0].text, "reset");
        assert_eq!((r3.slices[0].offset, r3.slices[0].len), (0, 5));
    }

    #[tokio::test]
    async fn structural_status_done_flushes_pending_stream_tail_and_stops_polling() {
        let (_dir, db, store, ctx, block) = rig();
        let generation = store.append_stream_text_as(ctx, &block, " tail", None).unwrap();
        store.set_status(ctx, &block, Status::Done).unwrap();
        let rows = db.lock().read_block_rows(ctx).unwrap();
        assert_eq!(rows.live[0].content, "a tail");
        assert_eq!(rows.live[0].status, Status::Done);

        let r = store.read_text(ctx, &[TextReadRequest { block_id: block, generation, have: 6 }]).unwrap();
        assert!(r.slices[0].finished);
        assert_eq!(r.next_poll_ms, 0);
    }

    #[tokio::test]
    async fn read_text_wait_wakes_on_delta() {
        let (_dir, _db, store, ctx, block) = rig();
        let store = Arc::new(store);
        let first = store.read_text(ctx, &[TextReadRequest { block_id: block, generation: 0, have: 0 }]).unwrap();
        let generation = first.slices[0].generation;
        let have = first.slices[0].len;

        let writer = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            writer.append_stream_text_as(ctx, &block, " woke", None).unwrap();
        });
        let started = Instant::now();
        let next = store
            .read_text_wait(ctx, &[TextReadRequest { block_id: block, generation, have }], 2_000)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(next.slices[0].text, " woke");
        assert!(next.slices[0].is_append);
    }

    #[tokio::test]
    async fn append_stream_text_refuses_non_model_or_terminal_blocks() {
        let (_dir, _db, store, ctx, model_running) = rig();
        let user_block = store
            .insert_block(ctx, None, None, Role::User, BlockKind::Text, "u", Status::Running, ContentType::Plain)
            .unwrap();
        assert!(store.append_stream_text_as(ctx, &user_block, "x", None).is_err());
        store.set_status(ctx, &model_running, Status::Done).unwrap();
        assert!(store.append_stream_text_as(ctx, &model_running, "x", None).is_err());
    }

    #[tokio::test]
    async fn read_before_first_delta_seeds_flushed_byte_len_without_duplicating_chunks() {
        let (_dir, db, store, ctx, block) = rig();
        // Initial read on non-empty block `"a"` before any delta must seed flushed_byte_len = 1.
        let r0 = store.read_text(ctx, &[TextReadRequest { block_id: block, generation: 0, have: 0 }]).unwrap();
        assert_eq!(r0.slices[0].text, "a");
        store.append_stream_text_as(ctx, &block, "bc", None).unwrap();
        assert_eq!(store.flush_all_stream_chunks(), 1);
        let rows = db.lock().read_block_rows(ctx).unwrap();
        assert_eq!(rows.live[0].content, "abc", "must not duplicate initial persisted prefix");
    }

    #[tokio::test]
    async fn failed_commit_bumps_stream_generation_for_context() {
        let (_dir, db, store, ctx, block) = rig();
        let gen_before = store.append_stream_text_as(ctx, &block, " tail", None).unwrap();
        db.lock()
            .conn_for_ledger()
            .execute_batch("CREATE TRIGGER fail_status BEFORE UPDATE OF status ON blocks BEGIN SELECT RAISE(ABORT, 'injected'); END;")
            .unwrap();
        assert!(store.set_status(ctx, &block, Status::Done).is_err());
        let after = store
            .read_text(ctx, &[TextReadRequest { block_id: block, generation: gen_before, have: 6 }])
            .unwrap();
        assert_ne!(after.slices[0].generation, gen_before, "rollback must bump stream generation");
        assert!(!after.slices[0].is_append);
    }

    #[tokio::test]
    async fn append_stream_text_emits_internal_flow_with_no_wire_kind() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(dir.path().join("k.db")).unwrap()));
        let creator = PrincipalId::system();
        let ws = db.lock().get_or_create_default_workspace(creator).unwrap();
        let bus = Arc::new(crate::flows::FlowBus::new(16));
        let mut sub = bus.subscribe("block.>");
        let store = BlockStore::with_db_and_flows(db, ws, creator, bus);
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let block = store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "", Status::Running, ContentType::Plain)
            .unwrap();
        let _ = sub.try_recv(); // drain insert
        store.append_stream_text_as(ctx, &block, "hi", None).unwrap();
        let msg = sub.try_recv().expect("editor-reconciler receives internal TextAppended");
        assert!(matches!(msg.payload, BlockFlow::TextAppended { .. }));
        assert!(msg.payload.kind().is_none(), "TextAppended must never map to a wire BlockFlowKind");
    }

    #[tokio::test]
    async fn concurrent_flush_all_stream_chunks_never_double_appends() {
        let (_dir, db, store, ctx, block) = rig();
        let store = Arc::new(store);
        store.append_stream_text_as(ctx, &block, " once", None).unwrap();
        let a = store.clone();
        let b = store.clone();
        let t1 = std::thread::spawn(move || a.flush_all_stream_chunks());
        let t2 = std::thread::spawn(move || b.flush_all_stream_chunks());
        let total = t1.join().unwrap() + t2.join().unwrap();
        assert_eq!(total, 1, "exactly one flusher must commit the pending tail");
        let rows = db.lock().read_block_rows(ctx).unwrap();
        assert_eq!(rows.live[0].content, "a once");
    }

    #[tokio::test]
    async fn read_text_caps_total_bytes_on_gen_mismatch() {
        let (_dir, _db, store, ctx, first) = rig();
        let big = "x".repeat(MAX_READ_TEXT_BYTES / 2 + 1024);
        store.append_stream_text_as(ctx, &first, &big, None).unwrap();
        let second = store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, &big, Status::Running, ContentType::Plain)
            .unwrap();
        let resp = store
            .read_text(
                ctx,
                &[
                    TextReadRequest { block_id: first, generation: 0, have: 0 },
                    TextReadRequest { block_id: second, generation: 0, have: 0 },
                ],
            )
            .unwrap();
        assert_eq!(resp.slices.len(), 1, "byte cap must stop before exceeding MAX_READ_TEXT_BYTES");
    }

    #[tokio::test]
    async fn flush_all_stream_chunks_and_accept_do_not_deadlock() {
        let (_dir, db, store, ctx, block) = rig();
        let store = Arc::new(store);
        let done = Arc::new(AtomicBool::new(false));
        let flusher_store = store.clone();
        let flusher_done = done.clone();
        let flusher = std::thread::spawn(move || {
            while !flusher_done.load(Ordering::Relaxed) {
                let _ = flusher_store.flush_all_stream_chunks();
                std::thread::yield_now();
            }
            let _ = flusher_store.flush_all_stream_chunks();
        });
        let writer_store = store.clone();
        let writer = std::thread::spawn(move || {
            for i in 0..80 {
                writer_store.append_stream_text_as(ctx, &block, &format!("{i},"), None).unwrap();
                if i % 10 == 0 {
                    writer_store.set_summary(ctx, &block, format!("s{i}")).unwrap();
                }
            }
            writer_store.set_status(ctx, &block, Status::Done).unwrap();
        });
        writer.join().unwrap();
        done.store(true, Ordering::Relaxed);
        flusher.join().unwrap();

        let expected: String = std::iter::once("a".to_string())
            .chain((0..80).map(|i| format!("{i},")))
            .collect();
        let rows = db.lock().read_block_rows(ctx).unwrap();
        assert_eq!(rows.live[0].content, expected, "concurrent flusher must not drop or double-append chunks");
    }
}
