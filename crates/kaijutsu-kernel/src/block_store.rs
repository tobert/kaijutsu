//! Block-based document store backed by `crate::blocks` and SQLite oplog journaling.
//!
//! Each document wraps a [`BlockDocument`] with DashMap per-document access,
//! `parking_lot` locks, and `FlowBus` real-time updates.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use dashmap::DashMap;
use parking_lot::RwLock;

use crate::kernel_db::BlockChange;
use crate::blocks::{BlockDocument, ForkBlockFilter, StoreSnapshot, SyncPayload, TextEdit};
use kaijutsu_types::codec;
use kaijutsu_types::{BlockFilter, BlockQuery};
use kaijutsu_types::{
    BlockId, BlockKind, BlockSnapshot, ContentType, ContextId, DocKind, InputEdge, PrincipalId,
    Role, Status, TaskStatus, Tick, ToolKind, WorkspaceId,
};

use crate::flows::{BlockFlow, OpSource, SharedBlockFlowBus};
use crate::kernel_db::{DocumentRow, KernelDb, KernelDbError};

/// Backward-compatible alias during migration.
pub type DocumentKind = DocKind;

// ============================================================================
// Error types
// ============================================================================

/// Structured error for BlockStore operations.
#[derive(Debug, thiserror::Error)]
pub enum BlockStoreError {
    #[error("document not found: {0}")]
    DocumentNotFound(ContextId),

    #[error("document already exists: {0}")]
    DocumentAlreadyExists(ContextId),

    #[error("block not found after insert")]
    BlockNotFoundAfterInsert,

    #[error("no draft in context {0} for principal {1}")]
    NoDraft(ContextId, PrincipalId),

    #[error("draft in context {0} is empty")]
    EmptyDraft(ContextId),

    #[error(transparent)]
    Block(#[from] crate::blocks::BlockDocumentError),

    #[error("database error: {0}")]
    Db(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("no database configured")]
    NoDatabaseConfigured,

    #[error("{0}")]
    Validation(String),

    /// Existing DB row at `document_id` differs in `doc_kind`, `workspace_id`, or `path`.
    #[error("document {id} diverged from its persisted row: {detail}")]
    DocumentDiverged { id: ContextId, detail: String },

    /// Compaction snapshot could not be decoded or restored; context refused intact.
    #[error("context {context} not loaded: snapshot is corrupt ({reason})")]
    CorruptSnapshot { context: ContextId, reason: String },

    /// A stored snapshot or oplog row holds a value that cannot be read as what
    /// its column holds; context refused intact.
    #[error("context {context} not loaded: a stored row is unreadable ({reason})")]
    UnreadableRow { context: ContextId, reason: String },

    /// Persisted oplog entry at `seq` could not be decoded or replayed; context refused intact.
    #[error("context {context} not loaded: oplog entry {seq} is corrupt ({reason})")]
    CorruptOplog {
        context: ContextId,
        seq: i64,
        reason: String,
    },
}

/// Result type alias for BlockStore operations.
pub type BlockStoreResult<T> = Result<T, BlockStoreError>;

/// A tool-result publication, or recovery that preserves its stored content.
/// Shell fields are absent for a model result carrying its response envelope.
/// What a model turn records on a tool result beyond its readable `content`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ModelRecord<'a> {
    /// The exact text the model was sent, when it differs from `content`.
    pub model_content: Option<&'a str>,
    /// The shell envelope the tool returned, as JSON with its output blank.
    pub envelope: Option<&'a str>,
    /// Record both only when the result answers a provider tool call (it
    /// carries a `tool_use_id`); clear them otherwise.
    pub only_for_model_call: bool,
}

pub(crate) struct ToolResultUpdate<'a> {
    /// None preserves stored text, styles, and provenance during recovery.
    pub content: Option<&'a str>,
    /// What a model turn recorded beyond the readable text. Applied with a
    /// replacement `content`; an empty record clears both fields.
    pub model: ModelRecord<'a>,
    pub status: Status,
    pub is_error: bool,
    pub author: PrincipalId,
    pub ansi: Option<(Vec<kaijutsu_types::StyleSpan>, &'a [u8])>,
    pub shell: Option<ShellResultFields>,
}

pub(crate) struct ShellResultFields {
    pub stderr: Option<String>,
    pub output: Option<kaijutsu_types::OutputData>,
    pub content_type: ContentType,
    pub exit_code: Option<i32>,
    /// None preserves each block's existing hydration policy.
    pub ephemeral: Option<bool>,
}

/// One new block whose document projection and related database record commit
/// together. Lifecycle settlement uses this after retaining execution output:
/// a failed journal write leaves both the block and its projection marker
/// absent, so restart can retry projection without repeating execution.
pub(crate) struct RecordedBlockInsert<'a> {
    pub role: Role,
    pub kind: BlockKind,
    pub content: String,
    pub status: Status,
    pub content_type: ContentType,
    pub author: PrincipalId,
    pub ansi: Option<(Vec<kaijutsu_types::StyleSpan>, &'a [u8])>,
    pub shell: Option<ShellResultFields>,
}

/// Text captured for shell submission, tied to one draft revision. This is
/// process-local: it is neither a persisted receipt nor a wire credential.
pub struct DraftSubmission {
    block_id: BlockId,
    revision: uuid::Uuid,
    content: String,
}

impl DraftSubmission {
    pub fn content(&self) -> &str { &self.content }
}

/// Thread-safe database handle (unified KernelDb).
pub type DbHandle = Arc<parking_lot::Mutex<KernelDb>>;

/// Compaction thresholds for the block document oplog.
const COMPACTION_OP_THRESHOLD: u64 = 500;
const COMPACTION_BYTE_THRESHOLD: u64 = 1_048_576; // 1 MiB

/// How often `journal_op` re-stamps a context's `last_activity_at`. Every
/// op inside the interval rides on the previous stamp: a streamed turn is
/// hundreds of ops a second, each stamp dirties the `contexts` page in the
/// WAL, and the readers measure idle age in minutes.
const ACTIVITY_STAMP_INTERVAL_MS: i64 = 1_000;

/// Entry for a document in the store.
pub struct DocumentEntry {
    /// Per-block store (each block owns its content as a plain `String`).
    pub doc: BlockDocument,
    poisoned: bool,
    /// Document metadata.
    pub kind: DocKind,
    /// Programming language (if code).
    pub language: Option<String>,
    /// Version counter (incremented on each modification).
    version: AtomicU64,
    /// Last agent to modify.
    last_agent: RwLock<PrincipalId>,
    /// A block another principal than its author is editing in the mutation
    /// being accepted, for the journal transaction to record.
    foreign_change: Option<(BlockId, PrincipalId, BlockChange)>,
    /// Sync generation — bumped on reset to force client re-sync.
    sync_generation: AtomicU64,
    /// Next oplog sequence number (monotonic per document).
    next_journal_seq: AtomicU64,
    /// Ops appended since last compaction (for trigger check).
    uncompacted_count: AtomicU64,
    /// Bytes appended since last compaction (for trigger check).
    uncompacted_bytes: AtomicU64,
    /// Unix millis of the last `last_activity_at` stamp this store wrote
    /// for the context; 0 until the first. See `ACTIVITY_STAMP_INTERVAL_MS`.
    activity_stamped_at: AtomicI64,
}

/// What `replay_document` read for one document.
struct Replayed {
    document: BlockDocument,
    version: u64,
    last_seq: i64,
    entries: u64,
    bytes: u64,
    has_snapshot: bool,
}

impl DocumentEntry {
    /// Create a new document entry.
    fn new(
        context_id: ContextId,
        kind: DocKind,
        language: Option<String>,
        principal_id: PrincipalId,
    ) -> Self {
        Self {
            doc: BlockDocument::new(context_id, principal_id),
            poisoned: false,
            kind,
            language,
            version: AtomicU64::new(0),
            last_agent: RwLock::new(principal_id),
            foreign_change: None,
            sync_generation: AtomicU64::new(0),
            next_journal_seq: AtomicU64::new(0),
            uncompacted_count: AtomicU64::new(0),
            uncompacted_bytes: AtomicU64::new(0),
            activity_stamped_at: AtomicI64::new(0),
        }
    }

    /// Create a document entry from a store snapshot.
    /// Create from a snapshot, optionally seeding the journal seq from an oplog.
    fn from_store_snapshot(
        snapshot: StoreSnapshot,
        kind: DocKind,
        language: Option<String>,
        principal_id: PrincipalId,
        journal_seq: u64,
        uncompacted_count: u64,
        uncompacted_bytes: u64,
    ) -> BlockStoreResult<Self> {
        let store = BlockDocument::from_snapshot(snapshot, principal_id)?;
        let version = store.version();
        Ok(Self {
            doc: store,
            poisoned: false,
            kind,
            language,
            version: AtomicU64::new(version),
            last_agent: RwLock::new(principal_id),
            foreign_change: None,
            sync_generation: AtomicU64::new(0),
            next_journal_seq: AtomicU64::new(journal_seq),
            uncompacted_count: AtomicU64::new(uncompacted_count),
            uncompacted_bytes: AtomicU64::new(uncompacted_bytes),
            activity_stamped_at: AtomicI64::new(0),
        })
    }

    /// Get the current version.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::SeqCst)
    }

    /// Oplog position for the mutation held under this document's write guard.
    fn next_accepted_seq(&self) -> u64 {
        self.next_journal_seq.load(Ordering::SeqCst) + 1
    }

    /// Increment version and record agent.
    /// Remember that `by` changed a block it did not author. Only a block
    /// that can be read as a person's or a supervisor's word is kept: user
    /// text and drift. A change with no named actor is the kernel's own.
    fn note_foreign_change(&mut self, block_id: &BlockId, by: Option<PrincipalId>, change: BlockChange) {
        let Some(by) = by.filter(|by| *by != block_id.principal_id) else { return };
        let trusted_kind = self.doc.get_block_header(block_id).is_some_and(|header| {
            header.kind == BlockKind::Drift || (header.kind == BlockKind::Text && header.role == Role::User)
        });
        if trusted_kind {
            self.foreign_change = Some((*block_id, by, change));
        }
    }

    fn touch(&self, principal_id: PrincipalId) {
        self.version.fetch_add(1, Ordering::SeqCst);
        *self.last_agent.write() = principal_id;
    }

    /// Get the full text content.
    pub fn content(&self) -> String {
        self.doc.full_text()
    }

    /// Check if empty.
    pub fn is_empty(&self) -> bool {
        self.doc.is_empty()
    }

    /// Get the current sync generation.
    pub fn sync_generation(&self) -> u64 {
        self.sync_generation.load(Ordering::SeqCst)
    }
}

/// Store for block-based documents with per-document locking.
pub struct BlockStore {
    /// Concurrent document storage (loaded documents only under metadata-only boot).
    documents: DashMap<ContextId, DocumentEntry>,
    /// Metadata for durable documents loaded at boot before their blocks are touched.
    doc_metadata: DashMap<ContextId, (DocKind, Option<String>)>,
    /// Database for persistence (unified KernelDb).
    db: Option<DbHandle>,
    /// When `true`, a missing `db` handle at journal time returns `NoDatabaseConfigured`.
    /// Replica stores set `false` so journaling is a no-op.
    persistent: bool,
    /// Kernel ID for document rows.
        /// Default workspace ID for new documents.
    default_workspace_id: Option<WorkspaceId>,
    /// Default agent ID for this store.
    principal_id: RwLock<PrincipalId>,
    /// FlowBus for typed pub/sub.
    block_flows: Option<SharedBlockFlowBus>,
    /// Incremental live-status cache updated in `journal_op` and populated lazily on miss.
    live_status: DashMap<ContextId, Status>,
    /// In-memory streaming tail state and async `block_chunks` flush tracker.
    stream_tracker: stream_text::StreamTracker,
    /// Test fault injection: `insert_from_snapshot_as` fails when this countdown hits 1.
    #[cfg(test)]
    fail_insert_countdown: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    fail_accept_countdown: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    before_text_edit: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_journal: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_publish: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_compose_selection: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test only: journal ops without writing block rows, as a binary from
    /// before block rows does.
    #[cfg(test)]
    skip_block_rows: std::sync::atomic::AtomicBool,
}

/// Name the block each inserted event follows.
///
/// A document appends a new block given no anchor, but on the change feed an
/// insert with no anchor means the start of the document. An unanchored
/// insert that did not land first is published after the block that precedes
/// it, so a client's mirror places it where the kernel did.
fn anchor_inserts(doc: &BlockDocument, mut events: Vec<BlockFlow>) -> Vec<BlockFlow> {
    if !events.iter().any(|e| matches!(e, BlockFlow::Inserted { after_id: None, .. })) {
        return events;
    }
    let ordered = doc.block_ids_ordered();
    for event in &mut events {
        if let BlockFlow::Inserted { block, after_id: after_id @ None, .. } = event
            && let Some(at) = ordered.iter().position(|id| *id == block.id)
            && at > 0
        {
            *after_id = Some(ordered[at - 1]);
        }
    }
    events
}

impl BlockStore {
    /// Create a new in-memory block store.
    pub fn new(principal_id: PrincipalId) -> Self {
        Self {
            documents: DashMap::new(),
            doc_metadata: DashMap::new(),
            db: None,
            persistent: false,
                        default_workspace_id: None,
            principal_id: RwLock::new(principal_id),
            block_flows: None,
            live_status: DashMap::new(),
            stream_tracker: stream_text::StreamTracker::default(),
            #[cfg(test)]
            fail_insert_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fail_accept_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            before_text_edit: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_journal: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_publish: parking_lot::Mutex::new(None),
            #[cfg(test)]
            after_compose_selection: parking_lot::Mutex::new(None),
            #[cfg(test)]
            skip_block_rows: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Create a new in-memory block store with FlowBus.
    pub fn with_flows(principal_id: PrincipalId, block_flows: SharedBlockFlowBus) -> Self {
        Self {
            documents: DashMap::new(),
            doc_metadata: DashMap::new(),
            db: None,
            persistent: false,
                        default_workspace_id: None,
            principal_id: RwLock::new(principal_id),
            block_flows: Some(block_flows),
            live_status: DashMap::new(),
            stream_tracker: stream_text::StreamTracker::default(),
            #[cfg(test)]
            fail_insert_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fail_accept_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            before_text_edit: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_journal: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_publish: parking_lot::Mutex::new(None),
            #[cfg(test)]
            after_compose_selection: parking_lot::Mutex::new(None),
            #[cfg(test)]
            skip_block_rows: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Create a block store with unified KernelDb persistence.
    pub fn with_db(
        db: DbHandle,
                default_workspace_id: WorkspaceId,
        principal_id: PrincipalId,
    ) -> Self {
        Self {
            documents: DashMap::new(),
            doc_metadata: DashMap::new(),
            db: Some(db),
            persistent: true,
                        default_workspace_id: Some(default_workspace_id),
            principal_id: RwLock::new(principal_id),
            block_flows: None,
            live_status: DashMap::new(),
            stream_tracker: stream_text::StreamTracker::default(),
            #[cfg(test)]
            fail_insert_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fail_accept_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            before_text_edit: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_journal: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_publish: parking_lot::Mutex::new(None),
            #[cfg(test)]
            after_compose_selection: parking_lot::Mutex::new(None),
            #[cfg(test)]
            skip_block_rows: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Create a block store with unified KernelDb persistence and a FlowBus.
    pub fn with_db_and_flows(
        db: DbHandle,
                default_workspace_id: WorkspaceId,
        principal_id: PrincipalId,
        block_flows: SharedBlockFlowBus,
    ) -> Self {
        Self {
            documents: DashMap::new(),
            doc_metadata: DashMap::new(),
            db: Some(db),
            persistent: true,
                        default_workspace_id: Some(default_workspace_id),
            principal_id: RwLock::new(principal_id),
            block_flows: Some(block_flows),
            live_status: DashMap::new(),
            stream_tracker: stream_text::StreamTracker::default(),
            #[cfg(test)]
            fail_insert_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fail_accept_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            before_text_edit: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_journal: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_publish: parking_lot::Mutex::new(None),
            #[cfg(test)]
            after_compose_selection: parking_lot::Mutex::new(None),
            #[cfg(test)]
            skip_block_rows: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// TEST-ONLY: construct a store that *declares* persistence but has no db
    /// handle — the pathological state the journaling guard must reject. In
    /// production this state is unconstructable (`db` and `persistent` are set
    /// together), so it exists only to exercise the fail-loud invariant.
    #[cfg(test)]
    pub fn persistent_without_db(principal_id: PrincipalId) -> Self {
        let mut store = Self::new(principal_id);
        store.persistent = true;
        store
    }

    /// TEST-ONLY: arm the insert fault injector. A value of `n` fails the `n`th
    /// subsequent `insert_from_snapshot_as` (1 = the next insert). 0 disarms.
    #[cfg(test)]
    pub fn arm_insert_fault(&self, n: usize) {
        self.fail_insert_countdown
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Reject the nth subsequent acceptance before mutation; 0 disarms.
    #[cfg(test)]
    pub(crate) fn arm_accept_fault(&self, n: usize) {
        self.fail_accept_countdown.store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Run `write` once, just before the next text edit is accepted: the point
    /// where another writer can move the text an edit was computed from.
    #[cfg(test)]
    pub(crate) fn before_next_text_edit(&self, write: impl FnOnce() + Send + 'static) {
        *self.before_text_edit.lock() = Some(Box::new(write));
    }

    #[cfg(test)]
    fn run_before_text_edit(&self) {
        let write = self.before_text_edit.lock().take();
        if let Some(write) = write {
            write();
        }
    }

    /// Get a reference to the database handle, if one is configured.
    pub fn db(&self) -> Option<&DbHandle> {
        self.db.as_ref()
    }

    /// Get the FlowBus for typed pub/sub.
    pub fn block_flows(&self) -> Option<&SharedBlockFlowBus> {
        self.block_flows.as_ref()
    }

    /// Publish a complete accepted mutation while its document guard is held.
    fn emit_group(&self, events: Vec<BlockFlow>) {
        if events.is_empty() { return; }
        #[cfg(test)]
        {
            let hook = self.before_publish.lock().take();
            if let Some(hook) = hook { hook(); }
        }
        if let Some(bus) = &self.block_flows {
            bus.publish_batch(events);
        }
    }

    /// Get the current agent ID.
    pub fn principal_id(&self) -> PrincipalId {
        *self.principal_id.read()
    }

    /// Set the agent ID.
    pub fn set_principal_id(&self, principal_id: PrincipalId) {
        *self.principal_id.write() = principal_id;
    }

    /// Insert `row` via `db.insert_document`, reconciling the typed conflict
    /// variant `create_document` can see.
    ///
    /// - `Ok(())` — inserted cleanly.
    /// - `DuplicateDocument` — a row already exists at this `document_id`.
    ///   Read it back and compare against `row`: if `doc_kind`,
    ///   `workspace_id`, and `path` all match, this is the benign
    ///   already-in-DB-not-in-memory recovery (a differing `language` is
    ///   logged but not divergence). Any of those three differing — or the
    ///   row vanishing between the insert and the read-back — is
    ///   `DocumentDiverged`, which must NOT be silently recovered.
    /// - anything else — wrapped as `BlockStoreError::Db`, as before.
    fn insert_or_reconcile_document(db: &KernelDb, row: &DocumentRow) -> BlockStoreResult<()> {
        match db.insert_document(row) {
            Ok(()) => Ok(()),
            Err(KernelDbError::DuplicateDocument(id)) => {
                Self::reconcile_persisted_document(db, id, row)
            }
            Err(e) => Err(BlockStoreError::Db(e.to_string())),
        }
    }

    /// Decide whether the row already persisted at `id` is the same document
    /// `row` describes. `Ok(())` is the benign already-in-DB-not-in-memory
    /// recovery; `DocumentDiverged` means a different document is squatting
    /// this id, and a replay error that its stored history is damaged. Neither
    /// may be written to. Shared by
    /// `insert_or_reconcile_document` and `create_document_with_block`, which
    /// reach the same conflict from a plain insert and from a transaction.
    fn reconcile_persisted_document(
        db: &KernelDb,
        id: ContextId,
        row: &DocumentRow,
    ) -> BlockStoreResult<()> {
        let persisted = db
            .get_document(id)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?;
        let Some(persisted) = persisted else {
            return Err(BlockStoreError::DocumentDiverged {
                id,
                detail: "persisted row vanished between insert and read-back"
                    .to_string(),
            });
        };

        let mut diffs = Vec::new();
        if persisted.doc_kind != row.doc_kind {
            diffs.push(format!(
                "doc_kind: persisted={:?} intended={:?}",
                persisted.doc_kind, row.doc_kind
            ));
        }
        if persisted.workspace_id != row.workspace_id {
            diffs.push(format!(
                "workspace_id: persisted={} intended={}",
                persisted.workspace_id, row.workspace_id
            ));
        }
        if persisted.path != row.path {
            diffs.push(format!(
                "path: persisted={:?} intended={:?}",
                persisted.path, row.path
            ));
        }
        if !diffs.is_empty() {
            return Err(BlockStoreError::DocumentDiverged {
                id,
                detail: diffs.join("; "),
            });
        }

        // `language` differing is not divergence — log and continue.
        if persisted.language != row.language {
            tracing::warn!(
                context_id = %id.to_hex(),
                persisted_language = ?persisted.language,
                intended_language = ?row.language,
                "Document language differs from persisted row; not treated as divergence"
            );
        }
        // A row that is not resident may be a document boot could not load.
        // Starting it fresh would write over its history, and a later
        // compaction would replace the old snapshot.
        Self::replay_document(db, id, PrincipalId::system())?;

        // The routine case: `kj context create` writes the row, then the
        // document is created here. Divergence returned above; this is not it.
        tracing::debug!(context_id = %id.to_hex(), "Document already in DB but not in memory, recovering");
        Ok(())
    }

    /// Create a new document.
    ///
    /// Uses DashMap `entry()` for atomicity — the DB INSERT only runs in the
    /// `Vacant` branch, so concurrent callers can't race past the check.
    pub fn create_document(
        &self,
        context_id: ContextId,
        kind: DocKind,
        language: Option<String>,
    ) -> BlockStoreResult<()> {
        self.create_document_in_workspace(context_id, kind, language, None)
    }

    /// [`create_document`](Self::create_document) in `workspace`, or in the
    /// store's default workspace when `None`. A context row that names a
    /// workspace must create its document there, or the two diverge.
    pub fn create_document_in_workspace(
        &self,
        context_id: ContextId,
        kind: DocKind,
        language: Option<String>,
        workspace: Option<WorkspaceId>,
    ) -> BlockStoreResult<()> {
        use dashmap::mapref::entry::Entry;

        match self.documents.entry(context_id) {
            Entry::Occupied(_) => Err(BlockStoreError::DocumentAlreadyExists(context_id)),
            Entry::Vacant(vacant) => {
                let principal_id = self.principal_id();

                // Persist metadata if we have a DB
                if let Some(db) = &self.db {
                    let db_guard = db.lock();
                    let row = DocumentRow {
                        document_id: context_id,
                        workspace_id: workspace.or(self.default_workspace_id).unwrap_or_default(),
                        doc_kind: kind,
                        language: language.clone(),
                        path: None,
                        created_at: kaijutsu_types::now_millis() as i64,
                        created_by: principal_id,
                    };
                    Self::insert_or_reconcile_document(&db_guard, &row)?;
                }

                let entry = DocumentEntry::new(context_id, kind, language, principal_id);
                vacant.insert(entry);

                Ok(())
            }
        }
    }

    /// Create a document and first block under `principal_id` atomically.
    /// Hydration uses its loader principal; authored content uses its input actor.
    ///
    /// `create_document` then `insert_block` commit in two transactions: the
    /// documents row lands first, the op second. A failure between them — or
    /// anything that later drops the op — leaves a row with no snapshot and no
    /// oplog, which loads as an empty document and answers every read with
    /// "exists but has no blocks". Here the row and the op share one SQLite
    /// transaction, so the document either exists with its first block or does
    /// not exist at all.
    ///
    /// A row already persisted at this id is classified the way
    /// `create_document` classifies it: a matching row is the benign
    /// not-in-memory recovery and the block is journaled onto it, while a
    /// divergent one is `DocumentDiverged` and nothing is written.
    /// `DocumentAlreadyExists` means the document is already resident.
    #[allow(clippy::too_many_arguments)]
    pub fn create_document_with_block(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
        kind: DocKind,
        language: Option<String>,
        role: Role,
        block_kind: BlockKind,
        content: impl Into<String>,
        status: Status,
        content_type: ContentType,
    ) -> BlockStoreResult<BlockId> {
        self.create_document_with_block_inner(
            context_id,
            principal_id,
            kind,
            language,
            role,
            block_kind,
            content.into(),
            status,
            content_type,
            false,
            None,
        )
    }

    /// Create a new document whose opening block is held for review (`Status::Pending`
    /// and `excluded = true`) in the same accepted creation, so no reader or index
    /// sees it visible before `settle_held_board_post` releases it.
    #[allow(clippy::too_many_arguments)]
    pub fn create_document_with_held_block(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
        kind: DocKind,
        language: Option<String>,
        role: Role,
        block_kind: BlockKind,
        content: impl Into<String>,
        content_type: ContentType,
    ) -> BlockStoreResult<BlockId> {
        self.create_document_with_block_inner(
            context_id,
            principal_id,
            kind,
            language,
            role,
            block_kind,
            content.into(),
            Status::Pending,
            content_type,
            true,
            None,
        )
    }

    pub(crate) fn create_actor_topic(
        &self, topic: &crate::kernel_db::BoardTopicRow, inv: &crate::invocation::Invocation, text: &str,
    ) -> BlockStoreResult<BlockId> {
        if self.journaling_db()?.is_none() { return Err(BlockStoreError::NoDatabaseConfigured); }
        self.create_document_with_block_inner(topic.document_id, inv.actor_id, DocKind::Topic, None,
            Role::User, BlockKind::Text, text.into(), Status::Done, ContentType::Markdown, false, Some((topic, inv)))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_document_with_block_inner(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
        kind: DocKind,
        language: Option<String>,
        role: Role,
        block_kind: BlockKind,
        content: String,
        status: Status,
        content_type: ContentType,
        excluded: bool,
        actor_post: Option<(&crate::kernel_db::BoardTopicRow, &crate::invocation::Invocation)>,
    ) -> BlockStoreResult<BlockId> {
        use dashmap::mapref::entry::Entry;

        // The first op of a document's oplog. `journal_op` derives the same
        // number from `next_journal_seq`, which a fresh entry starts at 0.
        const FIRST_SEQ: i64 = 1;

        match self.documents.entry(context_id) {
            Entry::Occupied(_) => Err(BlockStoreError::DocumentAlreadyExists(context_id)),
            Entry::Vacant(vacant) => {
                let mut entry = DocumentEntry::new(context_id, kind, language.clone(), principal_id);
                entry.doc.set_principal_id(principal_id);
                let block_id = entry.doc.insert_block(
                    None,
                    None,
                    role,
                    block_kind,
                    content,
                    status,
                    content_type,
                )?;
                if excluded {
                    entry.doc.set_excluded(&block_id, true)?;
                }
                let snapshot = entry
                    .doc
                    .get_block_snapshot(&block_id)
                    .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;
                // The journaled payload for a fresh block is just its own
                // snapshot — the same payload `insert_block_as` writes.
                let payload = SyncPayload::from_new_block(snapshot.clone());
                entry.touch(principal_id);
                let version = entry.version();

                // `Some(payload)` once the document is resident means the op
                // still has to be journaled: the recovery path below reached a
                // row that was already persisted, so only the op is left to
                // write under this same shard guard.
                let mut unjournaled = None;
                if let Some(db) = self.journaling_db()? {
                    let payload_bytes = codec::encode(&payload)
                        .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
                    let row = DocumentRow {
                        document_id: context_id,
                        workspace_id: self.default_workspace_id.unwrap_or_default(),
                        doc_kind: kind,
                        language,
                        path: None,
                        created_at: kaijutsu_types::now_millis() as i64,
                        created_by: principal_id,
                    };
                    let mut db_guard = db.lock();
                    let rows_wanted = kind != DocKind::File && self.block_rows_wanted();
                    match db_guard.insert_document_with_op_then(&row, FIRST_SEQ, &payload_bytes, |db| {
                        if rows_wanted { db.apply_block_rows(context_id, &payload, &entry.doc, version)?; }
                        if let Some((topic, inv)) = actor_post {
                            db.insert_topic(topic)?;
                            db.record_actor_post(topic.board_id, inv, block_id)?;
                        }
                        Ok(())
                    }) {
                        Ok(()) => {
                            db_guard
                                .touch_context_activity(
                                    context_id,
                                    kaijutsu_types::now_millis() as i64,
                                )
                                .map_err(|e| BlockStoreError::Db(e.to_string()))?;
                            entry
                                .next_journal_seq
                                .store(FIRST_SEQ as u64, Ordering::SeqCst);
                            entry.uncompacted_count.store(1, Ordering::SeqCst);
                            entry
                                .uncompacted_bytes
                                .store(payload_bytes.len() as u64, Ordering::SeqCst);
                        }
                        Err(KernelDbError::DuplicateDocument(id)) => {
                            if actor_post.is_some() || db_guard.actor_topic_board(id)
                                .map_err(|e| BlockStoreError::Db(e.to_string()))?.is_some()
                            {
                                return Err(BlockStoreError::DocumentAlreadyExists(id));
                            }
                            // The row is already there, so there is nothing
                            // left to make atomic — but it has to be the SAME
                            // document, not a different one squatting this id.
                            Self::reconcile_persisted_document(&db_guard, id, &row)?;
                            unjournaled = Some(payload);
                        }
                        Err(e) => return Err(BlockStoreError::Db(e.to_string())),
                    }
                }

                if let Some(payload) = unjournaled {
                    self.journal_op(context_id, &entry, payload, None, |_| Ok(()))?;
                }
                self.recompute_live_status(context_id, &[snapshot.status]);
                let _entry = vacant.insert(entry);
                self.emit_group(vec![BlockFlow::Inserted {
                    context_id,
                    block: Arc::new(snapshot),
                    after_id: None,
                    version,
                    source: OpSource::Local,
                }]);
                Ok(block_id)
            }
        }
    }

    /// Create a document from a serialized store snapshot (for sync from server).
    ///
    /// Reconstructs the document from a CBOR-encoded `StoreSnapshot`.
    /// Used for initial sync when connecting to a kaijutsu-server.
    pub fn create_document_from_snapshot(
        &self,
        context_id: ContextId,
        kind: DocKind,
        language: Option<String>,
        snapshot_bytes: &[u8],
    ) -> BlockStoreResult<()> {
        if self.documents.contains_key(&context_id) {
            return Err(BlockStoreError::DocumentAlreadyExists(context_id));
        }

        let snapshot: StoreSnapshot = codec::decode(snapshot_bytes)
            .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;

        let principal_id = self.principal_id();
        let entry = DocumentEntry::from_store_snapshot(snapshot, kind, language, principal_id, 0, 0, 0)?;
        self.documents.insert(context_id, entry);

        Ok(())
    }

    /// Get a document for reading.
    pub fn get(
        &self,
        context_id: ContextId,
    ) -> Option<dashmap::mapref::one::Ref<'_, ContextId, DocumentEntry>> {
        self.documents.get(&context_id).inspect(|entry| {
            assert!(!entry.poisoned, "document {context_id} failed acceptance; restart to recover durable state");
        })
    }

    /// Current document version for a context, lazy-loading if needed, or
    /// `DocumentNotFound` if the context does not exist.
    pub fn version(&self, context_id: ContextId) -> BlockStoreResult<u64> {
        self.ensure_loaded(context_id)?;
        self.get(context_id)
            .map(|entry| entry.version())
            .ok_or(BlockStoreError::DocumentNotFound(context_id))
    }

    /// Get a document for internal mutation.
    fn get_mut(
        &self,
        context_id: ContextId,
    ) -> Option<dashmap::mapref::one::RefMut<'_, ContextId, DocumentEntry>> {
        self.documents.get_mut(&context_id).inspect(|entry| {
            assert!(!entry.poisoned, "document {context_id} failed acceptance; restart to recover durable state");
        })
    }

    /// List all document IDs.
    pub fn list_ids(&self) -> Vec<ContextId> {
        self.documents.iter().map(|r| *r.key()).collect()
    }

    /// List document IDs filtered by kind.
    pub fn list_ids_by_kind(&self, kind: DocKind) -> Vec<ContextId> {
        self.documents
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| *r.key())
            .collect()
    }

    /// Check if a document is currently resident in memory.
    pub fn is_loaded(&self, context_id: ContextId) -> bool {
        self.documents.contains_key(&context_id)
    }

    /// Check if a document exists (resident in memory or known from metadata/DB).
    pub fn exists(&self, context_id: ContextId) -> bool {
        if self.documents.contains_key(&context_id) || self.doc_metadata.contains_key(&context_id) {
            return true;
        }
        self.db
            .as_ref()
            .and_then(|db| db.lock().get_document(context_id).ok().flatten())
            .is_some()
    }

    /// Ensure a document is resident in memory, lazy-loading it from the DB on
    /// first touch. Returns `Ok(true)` if resident after the call, `Ok(false)`
    /// if no such document exists.
    pub fn ensure_loaded(&self, context_id: ContextId) -> BlockStoreResult<bool> {
        if self.documents.contains_key(&context_id) {
            return Ok(true);
        }
        if self.db.is_none() {
            return Ok(false);
        }
        self.load_one_from_db(context_id)?;
        Ok(self.documents.contains_key(&context_id))
    }

    /// Check if a document is resident in memory.
    pub fn contains(&self, context_id: ContextId) -> bool {
        self.documents.contains_key(&context_id)
    }

    /// Delete a document without context metadata. Durable deletion must
    /// succeed before its cached blocks and live status are removed.
    pub fn delete_document(&self, context_id: ContextId) -> BlockStoreResult<()> {
        use dashmap::mapref::entry::Entry;
        let slot = self.documents.entry(context_id);
        if let Some(db) = self.journaling_db()? {
            db.lock().delete_document(context_id)
                .map_err(|e| BlockStoreError::Db(e.to_string()))?;
        }
        if let Entry::Occupied(entry) = slot {
            entry.remove();
        }
        self.doc_metadata.remove(&context_id);
        self.live_status.remove(&context_id);
        Ok(())
    }

    /// Check if the store is empty.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Fork a document, creating a copy with a new document ID.
    ///
    /// All blocks and their content are copied to the new document.
    /// The new document gets a fresh oplog.
    ///
    /// # Arguments
    ///
    /// * `source_id` - ID of the document to fork
    /// * `new_id` - ID for the forked document
    ///
    /// # Returns
    ///
    /// Ok(()) on success, Err if source not found or target exists.
    pub fn fork_document(&self, source_id: ContextId, new_id: ContextId) -> BlockStoreResult<()> {
        if self.documents.contains_key(&new_id) {
            return Err(BlockStoreError::DocumentAlreadyExists(new_id));
        }

        // A copy carries no held console drift: the new context is readable by
        // people who may not read the held body.
        let held = self.held_private_keys(source_id);
        if !held.is_empty() {
            let filter = ForkBlockFilter { exclude_block_ids: held, ..Default::default() };
            return self.fork_document_filtered_checked(source_id, new_id, kaijutsu_types::now_millis(), &filter, None)
                .map(|_| ());
        }

        let source_entry = {
            self.ensure_loaded(source_id)?;
            self.get(source_id)
                .ok_or(BlockStoreError::DocumentNotFound(source_id))?
        };

        let principal_id = self.principal_id();
        let forked_store = source_entry.doc.fork(new_id, principal_id);
        let kind = source_entry.kind;
        let language = source_entry.language.clone();
        drop(source_entry); // Release the read lock

        let version = forked_store.version();
        let entry = DocumentEntry {
            doc: forked_store,
            poisoned: false,
            kind,
            language,
            version: AtomicU64::new(version),
            last_agent: RwLock::new(principal_id),
            foreign_change: None,
            sync_generation: AtomicU64::new(0),
            next_journal_seq: AtomicU64::new(0),
            uncompacted_count: AtomicU64::new(0),
            uncompacted_bytes: AtomicU64::new(0),
            activity_stamped_at: AtomicI64::new(0),
        };
        self.publish_fork(source_id, new_id, entry)
    }

    /// Fork a document at a specific timestamp with block filtering.
    ///
    /// Keeps only blocks created at or before `before_timestamp`, filtered via `ForkBlockFilter`.
    /// Blocks that don't pass the filter are excluded from the fork.
    pub fn fork_document_filtered(
        &self,
        source_id: ContextId,
        new_id: ContextId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
    ) -> BlockStoreResult<crate::blocks::DropReport> {
        self.fork_document_filtered_checked(source_id, new_id, before_timestamp, filter, None)
    }

    /// Copy a selection only if its source still has the version used to select it.
    pub(crate) fn fork_document_filtered_checked(
        &self,
        source_id: ContextId,
        new_id: ContextId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
        expected_version: Option<u64>,
    ) -> BlockStoreResult<crate::blocks::DropReport> {
        self.fork_document_filtered_inner(source_id, new_id, before_timestamp, filter, expected_version, None)
    }

    pub(crate) fn fork_document_slimmed(
        &self,
        source_id: ContextId,
        new_id: ContextId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
        cas: &kaijutsu_cas::FileStore,
    ) -> BlockStoreResult<crate::blocks::DropReport> {
        self.fork_document_filtered_inner(source_id, new_id, before_timestamp, filter, None, Some(cas))
    }

    fn fork_document_filtered_inner(
        &self,
        source_id: ContextId,
        new_id: ContextId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
        expected_version: Option<u64>,
        cas: Option<&kaijutsu_cas::FileStore>,
    ) -> BlockStoreResult<crate::blocks::DropReport> {
        if self.documents.contains_key(&new_id) {
            return Err(BlockStoreError::DocumentAlreadyExists(new_id));
        }

        // A copy carries no held console drift; see `fork_document`.
        let held = self.held_private_keys(source_id);
        let held_filter;
        let filter = if held.is_empty() {
            filter
        } else {
            let mut widened = filter.clone();
            widened.exclude_block_ids.extend(held);
            held_filter = widened;
            &held_filter
        };

        let source_entry = {
            self.ensure_loaded(source_id)?;
            self.get(source_id)
                .ok_or(BlockStoreError::DocumentNotFound(source_id))?
        };

        if expected_version.is_some_and(|version| source_entry.doc.version() != version) {
            return Err(BlockStoreError::Validation(
                "the source changed while it was summarized; run the command again".to_string(),
            ));
        }

        // Validate timestamp is not in the future
        let now = kaijutsu_types::now_millis();
        if before_timestamp > now {
            return Err(BlockStoreError::Validation(format!(
                "Requested timestamp {} is in the future (now: {})",
                before_timestamp, now
            )));
        }

        let principal_id = self.principal_id();
        let (forked_store, report) =
            source_entry
                .doc
                .fork_filtered_with_media(new_id, principal_id, before_timestamp, filter, cas);
        let kind = source_entry.kind;
        let language = source_entry.language.clone();
        drop(source_entry);

        let version = forked_store.version();
        let entry = DocumentEntry {
            doc: forked_store,
            poisoned: false,
            kind,
            language,
            version: AtomicU64::new(version),
            last_agent: RwLock::new(principal_id),
            foreign_change: None,
            sync_generation: AtomicU64::new(0),
            next_journal_seq: AtomicU64::new(0),
            uncompacted_count: AtomicU64::new(0),
            uncompacted_bytes: AtomicU64::new(0),
            activity_stamped_at: AtomicI64::new(0),
        };
        self.publish_fork(source_id, new_id, entry)?;
        Ok(report)
    }

    /// Read the visible source and the snapshots a filtered copy would carry
    /// from the same version, without constructing or publishing a document.
    pub(crate) fn preview_fork_filtered(
        &self,
        source_id: ContextId,
        cas: &kaijutsu_cas::FileStore,
        filter: impl FnOnce(&[BlockSnapshot]) -> ForkBlockFilter,
    ) -> BlockStoreResult<(Vec<BlockSnapshot>, Vec<BlockSnapshot>)> {
        let (version, mut source) = {
            let entry = self.get(source_id).ok_or(BlockStoreError::DocumentNotFound(source_id))?;
            (entry.doc.version(), entry.doc.blocks_ordered())
        };
        // Consult the database without a document guard. If the log moved,
        // don't preview a copy whose privacy exclusions were checked on an older log.
        let held = self.held_private_keys_in(source_id, &source);
        if !held.is_empty() {
            source.retain(|b| !held.contains(&b.id.to_key()));
        }
        let mut filter = filter(&source);
        filter.exclude_block_ids.extend(held);
        let entry = self.get(source_id).ok_or(BlockStoreError::DocumentNotFound(source_id))?;
        if entry.doc.version() != version {
            return Err(BlockStoreError::Validation("the source changed during the estimate; run the command again".to_string()));
        }
        let carried = entry.doc.preview_fork_blocks(kaijutsu_types::now_millis(), &filter, cas);
        Ok((source, carried))
    }

    /// Get the number of documents.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Get the last non-draft block ID in a document (for ordering new blocks at the end).
    pub fn last_block_id(&self, context_id: ContextId) -> Option<BlockId> {
        let entry = self.get(context_id)?;
        // `block_ids_ordered()` + `get_block_header()`, not `blocks_ordered()`:
        // only the id and status are needed, so skip building `BlockSnapshot`s
        // (and the `text()` materialization each one carries) entirely. An
        // unsent draft belongs only to its author and stays at the tail until
        // submitted, so new blocks anchor before it.
        entry
            .doc
            .block_ids_ordered()
            .into_iter()
            .rev()
            .find(|id| {
                entry
                    .doc
                    .get_block_header(id)
                    .is_some_and(|h| h.status != Status::Draft)
            })
    }

    /// The newest block in `context_id` other than `exclude` that is not a
    /// draft: the log tail a submit hands its rc scripts (`SubmitInfo`).
    /// Ephemeral blocks count. An interrupt marker or a staging notice is
    /// shown to the player, so a script comparing the player's edge to the
    /// tail must see the same block on both sides; only an unsent draft,
    /// which no other player sees, is excluded. Walks ids newest first and
    /// builds a snapshot only for the candidates it inspects, usually one,
    /// rather than materializing every block's text.
    pub fn log_tail(&self, context_id: ContextId, exclude: &BlockId) -> Option<BlockId> {
        let entry = self.get(context_id)?;
        entry
            .doc
            .block_ids_ordered()
            .iter()
            .rev()
            .filter(|id| *id != exclude)
            .find(|id| {
                entry
                    .doc
                    .get_block_snapshot(id)
                    .is_some_and(|b| b.status != Status::Draft)
            })
            .copied()
    }

    /// Reserve a fresh `BlockId` under `principal` without inserting.
    /// A failed insert leaves a harmless monotonic seq gap.
    pub fn reserve_block_id(
        &self,
        context_id: ContextId,
        principal: PrincipalId,
    ) -> BlockStoreResult<BlockId> {
        let mut entry = self
            .get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.reserve_block_id(principal))
    }

    /// Maximum `Tick` over live blocks (used as playhead seed on re-arm).
    pub fn max_tick(&self, context_id: ContextId) -> BlockStoreResult<Option<Tick>> {
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.max_tick())
    }

    // =========================================================================
    // Block Operations
    // =========================================================================

    /// Resolve the db handle for a journaling write (`Ok(None)` for replica stores).
    fn journaling_db(&self) -> BlockStoreResult<Option<&DbHandle>> {
        match self.db.as_ref() {
            Some(db) => Ok(Some(db)),
            None if self.persistent => Err(BlockStoreError::NoDatabaseConfigured),
            None => Ok(None),
        }
    }

    /// Accept one block mutation while holding its document guard through
    /// persistence and publication. A failed write poisons the document:
    /// callers must restart and recover from durable state before using it.
    fn accept<T>(
        &self,
        context_id: ContextId,
        mutate: impl FnOnce(&mut DocumentEntry) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, T)>,
    ) -> BlockStoreResult<T> {
        let mut entry = self.get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        self.accept_locked(context_id, &mut entry, mutate)
    }

    /// Accept a mutation selected under an existing document guard. Compose
    /// operations keep this guard across draft lookup and every accepted write.
    fn accept_locked<T>(
        &self,
        context_id: ContextId,
        entry: &mut DocumentEntry,
        mutate: impl FnOnce(&mut DocumentEntry) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, T)>,
    ) -> BlockStoreResult<T> {
        self.accept_locked_recorded(context_id, entry, None, mutate, |_, _| Ok(()))
    }

    /// Record related kernel state in the same transaction as the block journal.
    /// A caller may retain the database guard from its precondition check;
    /// release it after journaling and compaction, before publishing events.
    fn accept_locked_recorded<T>(
        &self, context_id: ContextId, entry: &mut DocumentEntry,
        db_guard: Option<parking_lot::MutexGuard<'_, KernelDb>>,
        mutate: impl FnOnce(&mut DocumentEntry) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, T)>,
        record: impl FnOnce(&KernelDb, &T) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<T> {
        // Topic ownership is immutable. Refuse generic writers before they
        // change the resident document, including writers outside `kj`.
        if entry.kind == DocKind::Topic && let Some(handle) = self.journaling_db()? {
            let guard;
            let db = match db_guard.as_deref() {
                Some(db) => db,
                None => { guard = handle.lock(); &guard }
            };
            if db.actor_topic_board(context_id).map_err(|e| BlockStoreError::Db(e.to_string()))?.is_some() {
                return Err(BlockStoreError::Validation("use `kj board` to change an actor board post".into()));
            }
        }
        self.accept_permitted(context_id, entry, db_guard, mutate, record)
    }

    fn accept_permitted<T>(
        &self, context_id: ContextId, entry: &mut DocumentEntry,
        db_guard: Option<parking_lot::MutexGuard<'_, KernelDb>>,
        mutate: impl FnOnce(&mut DocumentEntry) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, T)>,
        record: impl FnOnce(&KernelDb, &T) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<T> {
        #[cfg(test)]
        if self.fail_accept_countdown.try_update(
            std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst,
            |remaining| remaining.checked_sub(1),
        ) == Ok(1) {
            return Err(BlockStoreError::Db("injected acceptance refusal (test)".into()));
        }
        self.journaling_db()?;
        let before = entry.doc.version();
        let before_agent = *entry.last_agent.read();
        entry.poisoned = true;
        entry.foreign_change = None;
        // Drain any unflushed streamed tails into `block_chunks` before a
        // structural mutation updates headers, replaces text, or deletes blocks.
        self.flush_context_stream_chunks(context_id, entry, db_guard.as_deref());
        let (payload, events, result) = match mutate(entry) {
            Ok(prepared) => prepared,
            Err(error) => {
                if entry.doc.version() != before {
                    self.restore_entry_on_failure(context_id, entry, before_agent, db_guard.as_deref());
                } else {
                    entry.poisoned = false;
                }
                return Err(error);
            }
        };
        if let Err(error) = self.journal_op(context_id, entry, payload, db_guard.as_deref(), |db| record(db, &result)) {
            self.restore_entry_on_failure(context_id, entry, before_agent, db_guard.as_deref());
            tracing::error!(%context_id, %error, "document acceptance failed; rolled back in-memory state");
            return Err(error);
        }
        drop(db_guard);
        self.recompute_live_status(context_id, &entry.doc.statuses_ordered());
        for ev in &events {
            match ev {
                BlockFlow::TextReplaced { block_id, content, .. } => {
                    self.stream_tracker.bump_gen(context_id, block_id, content.len());
                }
                BlockFlow::Deleted { block_id, .. } => {
                    self.stream_tracker.forget_block(context_id, block_id);
                }
                BlockFlow::StatusChanged { .. } => {
                    self.stream_tracker.notify_context(context_id);
                }
                _ => {}
            }
        }
        self.emit_group(anchor_inserts(&entry.doc, events));
        entry.poisoned = false;
        Ok(result)
    }

    /// Roll back a single document's in-memory state to its committed SQLite
    /// block rows after a failed write, leaving it unpoisoned when the rows
    /// reload cleanly. Keeps `poisoned = true` only when durable rows cannot
    /// be read back.
    pub(crate) fn restore_entry_on_failure(
        &self,
        context_id: ContextId,
        entry: &mut DocumentEntry,
        before_agent: PrincipalId,
        supplied_db: Option<&KernelDb>,
    ) -> bool {
        let Some(handle) = self.db.as_ref() else {
            self.live_status.remove(&context_id);
            return false;
        };
        let owned_guard;
        let db = match supplied_db {
            Some(db) => db,
            None => {
                owned_guard = handle.lock();
                &owned_guard
            }
        };
        let can_reload = entry.kind != DocKind::File
            && db.block_rows_available().unwrap_or(false)
            && db.document_has_block_rows(context_id).unwrap_or(false);
        if can_reload
            && let Ok(rows) = db.read_block_rows(context_id)
            && rows.tombstone_faults.is_empty()
            && let Ok(doc) = BlockDocument::from_block_rows(
                context_id,
                self.principal_id(),
                rows.live,
                rows.tombstones,
                &rows.lanes,
                rows.version,
            )
        {
            entry.doc = doc;
            entry.version.store(rows.version, Ordering::SeqCst);
            *entry.last_agent.write() = before_agent;
            entry.foreign_change = None;
            entry.poisoned = false;
            self.recompute_live_status(context_id, &entry.doc.statuses_ordered());
            return true;
        }
        self.live_status.remove(&context_id);
        false
    }

    /// Commit the operation and activity stamp before advancing the journal
    /// counters. The caller holds the document guard through publication.
    fn journal_op(
        &self,
        context_id: ContextId,
        entry: &DocumentEntry,
        payload: SyncPayload,
        supplied_db: Option<&KernelDb>,
        record: impl FnOnce(&KernelDb) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<()> {
        #[cfg(test)]
        {
            let hook = self.before_journal.lock().take();
            if let Some(hook) = hook { hook(); }
        }
        let Some(handle) = self.journaling_db()? else { return Ok(()); };
        let payload_bytes = codec::encode(&payload)
            .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
        let payload_len = payload_bytes.len() as u64;
        let now = kaijutsu_types::now_millis() as i64;
        let seq = entry.next_accepted_seq();
        let count = entry.uncompacted_count.load(Ordering::SeqCst) + 1;
        let bytes = entry.uncompacted_bytes.load(Ordering::SeqCst) + payload_len;
        let stamp = now - entry.activity_stamped_at.load(Ordering::SeqCst) >= ACTIVITY_STAMP_INTERVAL_MS;
        let owned_guard;
        let db = match supplied_db {
            Some(db) => db,
            None => { owned_guard = handle.lock(); &owned_guard },
        };
        db.in_transaction(|db| {
            db.append_op(context_id, seq as i64, &payload_bytes)?;
            if let Some((block, by, change)) = entry.foreign_change {
                db.record_block_change(&block, by, change)?;
            }
            if entry.kind != DocKind::File && self.block_rows_wanted() {
                db.apply_block_rows(context_id, &payload, &entry.doc, entry.version())?;
            }
            record(db)?;
            if stamp { db.touch_context_activity(context_id, now)?; }
            Ok(())
        }).map_err(|e| BlockStoreError::Db(e.to_string()))?;
        entry.next_journal_seq.store(seq, Ordering::SeqCst);
        entry.uncompacted_count.store(count, Ordering::SeqCst);
        entry.uncompacted_bytes.store(bytes, Ordering::SeqCst);
        if stamp { entry.activity_stamped_at.store(now, Ordering::SeqCst); }
        if count >= COMPACTION_OP_THRESHOLD || bytes >= COMPACTION_BYTE_THRESHOLD {
            self.compact_locked(context_id, entry, db)?;
        }
        Ok(())
    }

    /// Compact exactly the accepted journal prefix represented by this
    /// document. The caller holds its guard until publication is complete.
    fn compact_locked(&self, context_id: ContextId, entry: &DocumentEntry, db: &KernelDb) -> BlockStoreResult<()> {
        let snapshot_bytes = codec::encode(&entry.doc.snapshot())
            .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
        let version = entry.version() as i64;
        let max_seq = entry.next_journal_seq.load(Ordering::SeqCst);
        db.write_snapshot_and_truncate(context_id, max_seq as i64, version, &snapshot_bytes)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?;
        if let Ok((busy, _, _)) = db.checkpoint()
            && busy != 0
        {
            tracing::debug!(document_id = %context_id.to_hex(), "wal_checkpoint(TRUNCATE) busy after doc compaction");
        }
        entry.uncompacted_count.store(0, Ordering::SeqCst);
        entry.uncompacted_bytes.store(0, Ordering::SeqCst);
        Ok(())
    }

    /// Persist a fork's row and initial snapshot together, then expose it.
    fn publish_fork(&self, source_id: ContextId, context_id: ContextId, entry: DocumentEntry) -> BlockStoreResult<()> {
        use dashmap::mapref::entry::Entry;
        let vacant = match self.documents.entry(context_id) {
            Entry::Occupied(_) => return Err(BlockStoreError::DocumentAlreadyExists(context_id)),
            Entry::Vacant(vacant) => vacant,
        };
        if let Some(db) = self.journaling_db()? {
            let snapshot_bytes = codec::encode(&entry.doc.snapshot())
                .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
            let row = DocumentRow {
                document_id: context_id,
                workspace_id: self.default_workspace_id.unwrap_or_default(),
                doc_kind: entry.kind,
                language: entry.language.clone(),
                path: None,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: entry.doc.principal_id(),
            };
            db.lock().in_transaction(|db| {
                db.insert_document(&row)?;
                db.write_snapshot_and_truncate(context_id, 0, entry.version() as i64, &snapshot_bytes)?;
                db.copy_block_changes(source_id, context_id)?;
                if entry.kind != DocKind::File {
                    // The rows are the document a restart replays from the
                    // snapshot just written, which re-keys a block with no tick.
                    let replayed = BlockDocument::from_snapshot(entry.doc.snapshot(), entry.doc.principal_id())
                        .map_err(|e| KernelDbError::Corrupt(format!("fork snapshot does not restore: {e}")))?;
                    db.write_document_rows(context_id, &replayed, entry.version())?;
                }
                Ok(())
            }).map_err(|e| BlockStoreError::Db(e.to_string()))?;
        }
        vacant.insert(entry);
        Ok(())
    }

    /// Insert a block into a document.
    ///
    /// This is the primary block creation API.
    ///
    /// # Arguments
    ///
    /// * `document_id` - The document to insert into
    /// * `parent_id` - Parent block ID for DAG relationship (None for root)
    /// * `after` - Block ID to insert after in document order (None for beginning)
    /// * `role` - Role of the block author (Human, Agent, System, Tool)
    /// * `kind` - Content type (Text, Thinking, ToolCall, ToolResult)
    /// * `content` - Initial text content
    #[allow(clippy::too_many_arguments)]
    pub fn insert_block(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        role: Role,
        kind: BlockKind,
        content: impl Into<String>,
        status: Status,
        content_type: ContentType,
    ) -> BlockStoreResult<BlockId> {
        self.insert_block_as(
            context_id, parent_id, after, role, kind, content, status, content_type, None,
        )
    }

    /// Insert a block with an explicit author identity.
    ///
    /// If `principal_id` is `Some`, the block will be stamped with that principal.
    /// If `None`, the store's default principal_id is used (backwards compat).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_block_as(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        role: Role,
        kind: BlockKind,
        content: impl Into<String>,
        status: Status,
        content_type: ContentType,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<BlockId> {
        self.insert_block_marked(
            context_id, parent_id, after, role, kind, content, status, content_type, principal_id, None,
        )
    }

    /// Insert a block held for review (`Status::Pending` and `excluded = true`)
    /// in the same accepted insert, so no reader or index sees it visible before
    /// [`Self::settle_held_board_post`] releases it.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_held_block_as(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        role: Role,
        kind: BlockKind,
        content: impl Into<String>,
        content_type: ContentType,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let after_id = after.cloned();
            entry.doc.set_principal_id(principal_id);

            let block_id = entry.doc.insert_block(
                parent_id,
                after,
                role,
                kind,
                content,
                Status::Pending,
                content_type,
            )?;
            entry.doc.set_excluded(&block_id, true)?;
            let snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            let ops = SyncPayload::from_new_block(snapshot.clone());
            entry.touch(principal_id);
            let version = entry.version();

            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Answer a held board post in one accepted change: a release makes it
    /// `Done` and included, a dismissal makes it `Done` and leaves it excluded.
    /// Emits `StatusChanged` (so the semantic index re-embeds on release) and
    /// `ExcludedChanged` when released. Refuses a block that is not pending+excluded.
    pub fn settle_held_board_post(
        &self,
        document_id: ContextId,
        block_id: &BlockId,
        release: bool,
    ) -> BlockStoreResult<()> {
        self.accept(document_id, |entry| {
            if entry.kind != DocKind::Topic {
                return Err(BlockStoreError::Validation(format!(
                    "document {} is {:?}, not a board topic",
                    document_id.short(),
                    entry.kind
                )));
            }
            let held = entry
                .doc
                .get_block_snapshot(block_id)
                .is_some_and(|b| b.status == Status::Pending && b.excluded);
            if !held {
                return Err(BlockStoreError::Validation(format!(
                    "block {} is not a held board post",
                    block_id.to_key()
                )));
            }
            entry.doc.set_status(block_id, Status::Done)?;
            if release {
                entry.doc.set_excluded(block_id, false)?;
            }
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            let mut events = vec![BlockFlow::StatusChanged {
                context_id: document_id,
                block_id: *block_id,
                status: Status::Done,
                version,
                source: OpSource::Local,
            }];
            if release {
                events.push(BlockFlow::ExcludedChanged {
                    context_id: document_id,
                    block_id: *block_id,
                    excluded: false,
                    version,
                    source: OpSource::Local,
                });
            }
            Ok((ops, events, ()))
        })
    }

    /// Accept the mark with the insert so the event and durable snapshot agree.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_block_marked(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        role: Role,
        kind: BlockKind,
        content: impl Into<String>,
        status: Status,
        content_type: ContentType,
        principal_id: Option<PrincipalId>,
        mark: Option<crate::blocks::InsertMark>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| Self::prepare_insert(entry, context_id, parent_id, after,
            role, kind, content, status, content_type, principal_id.unwrap_or_else(|| self.principal_id()), mark))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_insert(
        entry: &mut DocumentEntry, context_id: ContextId, parent_id: Option<&BlockId>, after: Option<&BlockId>,
        role: Role, kind: BlockKind, content: impl Into<String>, status: Status, content_type: ContentType,
        author: PrincipalId, mark: Option<crate::blocks::InsertMark>,
    ) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, BlockId)> {
        entry.doc.set_principal_id(author);
        let id = entry.doc.insert_block(parent_id, after, role, kind, content, status, content_type)?;
        if let Some(mark) = mark { entry.doc.mark_insert(&id, mark)?; }
        let snapshot = entry.doc.get_block_snapshot(&id).ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;
        let ops = SyncPayload::from_new_block(snapshot.clone());
        entry.touch(author);
        let event = BlockFlow::Inserted {
            context_id, block: Arc::new(snapshot), after_id: after.copied(),
            version: entry.version(), source: OpSource::Local,
        };
        Ok((ops, vec![event], id))
    }

    pub(crate) fn reply_to_actor_topic(
        &self, topic: &crate::kernel_db::BoardTopicRow, inv: &crate::invocation::Invocation,
        parent: Option<&BlockId>, text: &str,
    ) -> BlockStoreResult<BlockId> {
        let doc = topic.document_id;
        let mut entry = self.get_mut(doc).ok_or(BlockStoreError::DocumentNotFound(doc))?;
        let db = self.journaling_db()?.ok_or(BlockStoreError::NoDatabaseConfigured)?.lock();
        if db.actor_topic_board(doc).map_err(|e| BlockStoreError::Db(e.to_string()))? != Some(topic.board_id) {
            return Err(BlockStoreError::Validation("the topic has no matching actor board".into()));
        }
        db.require_actor_board_writer(topic.board_id, inv).map_err(|e| BlockStoreError::Validation(e.to_string()))?;
        self.accept_permitted(doc, &mut entry, Some(db), |entry| {
            Self::prepare_insert(entry, doc, parent, None, Role::User, BlockKind::Text, text,
                Status::Done, ContentType::Markdown, inv.actor_id, None)
        }, |db, block| db.record_actor_post(topic.board_id, inv, *block))
    }

    /// Only board operations supply the original invocation. Check it again
    /// under both guards so a stale turn can't edit or moderate a successor's
    /// posts after the dispatcher has released its read lock.
    fn accept_post_change(
        &self, context_id: ContextId, block: &BlockId, inv: Option<&crate::invocation::Invocation>,
        mutate: impl FnOnce(&mut DocumentEntry) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, ())>,
    ) -> BlockStoreResult<()> {
        if let Some(inv) = inv && let Some(handle) = self.journaling_db()? {
            let mut entry = self.get_mut(context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
            let db = handle.lock();
            if let Some(board) = db.actor_topic_board(context_id).map_err(|e| BlockStoreError::Db(e.to_string()))? {
                let check = |db: &KernelDb| {
                    let owner = db.require_actor_board_writer(board, inv)?;
                    if owner.is_none() || block.context_id != context_id || block.principal_id != inv.actor_id
                        || db.actor_post_author(*block)? != owner
                    {
                        return Err(KernelDbError::Validation("the post does not belong to this actor".into()));
                    }
                    Ok(())
                };
                check(&db).map_err(|e| BlockStoreError::Validation(e.to_string()))?;
                return self.accept_permitted(context_id, &mut entry, Some(db), mutate, |db, _| check(db));
            }
        }
        self.accept(context_id, mutate)
    }

    /// Append a complete block projection and its related kernel record in one
    /// journal transaction. ANSI provenance is part of the same acceptance;
    /// no published block can name original bytes that failed to commit.
    pub(crate) fn append_block_recorded(
        &self,
        context_id: ContextId,
        insert: RecordedBlockInsert<'_>,
        record: impl FnOnce(&KernelDb, &BlockId) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<BlockId> {
        if self.journaling_db()?.is_none() {
            return Err(BlockStoreError::NoDatabaseConfigured);
        }
        let mut entry = self.documents.get_mut(&context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        if entry.poisoned {
            return Err(BlockStoreError::Validation(format!(
                "document {context_id} failed acceptance; restart to recover durable state"
            )));
        }
        let RecordedBlockInsert {
            role, kind, content, status, content_type, author, ansi, shell,
        } = insert;
        self.accept_locked_recorded(context_id, &mut entry, None, |entry| {
            let after_id = entry.doc.block_ids_ordered().last().copied();
            entry.doc.set_principal_id(author);
            let block_id = entry.doc.insert_block(
                None, after_id.as_ref(), role, kind, content, status, content_type,
            )?;
            let (spans, tag) = match &ansi {
                Some((spans, _)) => (spans.clone(), Some(kaijutsu_ansi::provenance_tag())),
                None => (Vec::new(), None),
            };
            if ansi.is_some() {
                entry.doc.set_style_spans(&block_id, spans, tag)?;
            }
            if let Some(fields) = &shell {
                entry.doc.set_stderr(&block_id, fields.stderr.clone())?;
                entry.doc.set_output(&block_id, fields.output.clone())?;
                entry.doc.set_content_type(&block_id, fields.content_type)?;
                entry.doc.set_exit_code(&block_id, fields.exit_code)?;
                if let Some(ephemeral) = fields.ephemeral {
                    entry.doc.set_ephemeral(&block_id, ephemeral)?;
                }
            }
            entry.touch(author);
            let snapshot = entry.doc.get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;
            let payload = SyncPayload::from_new_block(snapshot.clone());
            let version = entry.version();
            let events = vec![BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id,
                version,
                source: OpSource::Local,
            }];
            Ok((payload, events, block_id))
        }, |db, block_id| {
            if let Some((_, original)) = ansi {
                db.insert_block_provenance(
                    block_id,
                    kaijutsu_ansi::TRANSFORM_NAME,
                    kaijutsu_ansi::PARSER_VERSION,
                    original,
                )?;
            }
            record(db, block_id)
        })
    }

    /// Deliver a denied/cancelled answer and consume it in one acceptance.
    /// A repeated delivery returns None without changing the document.
    pub(crate) fn insert_refusal_seed(
        &self, context: ContextId, request: &str, content: &str,
    ) -> BlockStoreResult<Option<BlockId>> {
        let db = self.journaling_db()?.ok_or(BlockStoreError::NoDatabaseConfigured)?;
        let mut entry = self.get_mut(context).ok_or(BlockStoreError::DocumentNotFound(context))?;
        let db = db.lock();
        {
            let row = db.get_approval(request).map_err(|error| BlockStoreError::Db(error.to_string()))?
                .ok_or_else(|| BlockStoreError::Validation("answer not found".into()))?;
            if row.context_id.as_slice() != context.as_bytes()
                || !(row.status == crate::ApprovalStatus::Denied || (row.status == crate::ApprovalStatus::Abandoned
                    && row.decided_option.as_deref() == Some("cancel"))) {
                return Err(BlockStoreError::Validation("answer is not a denial or cancellation for this context".into()));
            }
            if approval_ledger::ask::redeemed_at(db.conn_for_ledger(), request)
                .map_err(|error| BlockStoreError::Db(error.to_string()))?.is_some() { return Ok(None); }
        }
        self.accept_locked_recorded(context, &mut entry, Some(db), |entry| {
            let after = entry.doc.block_ids_ordered().last().copied();
            let author = self.principal_id();
            entry.doc.set_principal_id(author);
            let id = entry.doc.insert_block(None, after.as_ref(), Role::User, BlockKind::Text,
                content, Status::Done, ContentType::Plain)?;
            entry.touch(author);
            let snapshot = entry.doc.get_block_snapshot(&id).expect("inserted notification exists");
            let payload = SyncPayload::from_new_block(snapshot.clone());
            let events = vec![BlockFlow::Inserted { context_id: context, block: Arc::new(snapshot),
                after_id: after, version: entry.version(), source: OpSource::Local }];
            Ok((payload, events, id))
        }, |db, _| {
            if !db.redeem_ask(request)? { return Err(KernelDbError::Validation("answer was already consumed".into())); }
            Ok(())
        }).map(Some)
    }

    /// Publish a reserved completion and its delivery marker in one acceptance.
    pub(crate) fn insert_completion_notice(
        &self, context: ContextId, source: &crate::runtime::completion_notice::Source,
    ) -> BlockStoreResult<Option<(BlockId, crate::runtime::completion_notice::Notice, String)>> {
        use crate::runtime::completion_notice;
        let db = self.journaling_db()?.ok_or(BlockStoreError::NoDatabaseConfigured)?;
        let mut entry = self.get_mut(context).ok_or(BlockStoreError::DocumentNotFound(context))?;
        let db = db.lock();
        let notice = completion_notice::read(&db, source).map_err(|e| BlockStoreError::Db(e.to_string()))?
            .ok_or_else(|| BlockStoreError::Validation("completion has no reserved owner".into()))?;
        if notice.context != context { return Err(BlockStoreError::Validation("completion crossed its owning context".into())); }
        if notice.block.is_some() || notice.suppressed.is_some() { return Ok(None); }
        let message = notice.message.clone().ok_or_else(|| BlockStoreError::Validation("completion message is not ready".into()))?;
        let suppression = completion_notice::recipient_disposition(&db, &notice).map_err(|e| BlockStoreError::Db(e.to_string()))?;
        if let Some(reason) = suppression {
            completion_notice::suppress(&db, source, reason).map_err(|e| BlockStoreError::Db(e.to_string()))?;
            return Ok(None);
        }
        self.accept_locked_recorded(context, &mut entry, Some(db), |entry| {
            let author = PrincipalId::system();
            let after = entry.doc.block_ids_ordered().last().copied();
            entry.doc.set_principal_id(author);
            // Kernel instruction so it isn't read as a person's words (`llm::hydrate::is_kernel_instruction`).
            let id = entry.doc.insert_block(None, after.as_ref(), Role::System, BlockKind::Notification,
                &message, Status::Done, ContentType::Plain)?;
            entry.touch(author);
            let snapshot = entry.doc.get_block_snapshot(&id).expect("inserted completion exists");
            let events = vec![BlockFlow::Inserted { context_id: context, block: Arc::new(snapshot.clone()),
                after_id: after, version: entry.version(), source: OpSource::Local }];
            Ok((SyncPayload::from_new_block(snapshot), events, id))
        }, |db, id| {
            let changed = db.conn_for_ledger().execute(
                "UPDATE execution_notifications SET block_id=?3 WHERE kind=?1 AND source_id=?2 AND block_id IS NULL AND suppressed_reason IS NULL",
                rusqlite::params![source.kind(), source.id(), id.to_key()],
            )?;
            if changed != 1 { return Err(KernelDbError::Validation("completion delivery lost its reserved owner".into())); }
            Ok(())
        }).map(|id| Some((id, notice, message)))
    }

    /// Publish `context`'s waiting watch changes as a kernel notice after `after`,
    /// resetting the watches in the same acceptance. `None` when none are pending.
    pub(crate) fn insert_watch_notice(
        &self, context: ContextId, after: Option<&BlockId>,
    ) -> BlockStoreResult<Option<BlockId>> {
        let Some(db) = self.journaling_db()? else { return Ok(None) };
        let mut entry = self.get_mut(context).ok_or(BlockStoreError::DocumentNotFound(context))?;
        let db = db.lock();
        let pending = db.pending_watches(context).map_err(|e| BlockStoreError::Db(e.to_string()))?;
        if pending.is_empty() {
            return Ok(None);
        }
        let message = crate::path_watch::render_notice(&pending);
        let delivered: Vec<(i64, u64)> = pending.iter().map(|w| (w.watch_id, w.changes)).collect();
        self.accept_locked_recorded(context, &mut entry, Some(db), |entry| {
            let author = PrincipalId::system();
            entry.doc.set_principal_id(author);
            // Kernel instruction so it isn't read as a person's words (`llm::hydrate::is_kernel_instruction`).
            let id = entry.doc.insert_block(None, after, Role::System, BlockKind::Notification,
                &message, Status::Done, ContentType::Plain)?;
            entry.touch(author);
            let snapshot = entry.doc.get_block_snapshot(&id).expect("inserted watch notice exists");
            let events = vec![BlockFlow::Inserted { context_id: context, block: Arc::new(snapshot.clone()),
                after_id: after.copied(), version: entry.version(), source: OpSource::Local }];
            Ok((SyncPayload::from_new_block(snapshot), events, id))
        }, |db, _| db.mark_watches_delivered(&delivered, crate::path_watch::now_millis())).map(Some)
    }

    /// Insert a tool call block into a document.
    pub fn insert_tool_call(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        tool_name: impl Into<String>,
        tool_input: serde_json::Value,
        tool_kind: Option<ToolKind>,
    ) -> BlockStoreResult<BlockId> {
        self.insert_tool_call_as(
            context_id, parent_id, after, tool_name, tool_input, tool_kind, None, None, None,
        )
    }

    /// Insert a tool call block with an explicit author identity.
    ///
    /// `tool_use_id` is the LLM-assigned tool invocation ID (e.g., "toolu_01ABC...").
    /// Pass `Some(id)` when capturing from LLM stream events, `None` for shell/manual calls.
    ///
    /// `role` overrides the block role (default: `Role::Model`). Pass `Some(Role::User)`
    /// for human-initiated shell commands.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_tool_call_as(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        tool_name: impl Into<String>,
        tool_input: serde_json::Value,
        tool_kind: Option<ToolKind>,
        principal_id: Option<PrincipalId>,
        tool_use_id: Option<String>,
        role: Option<Role>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let after_id = after.cloned();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);

            let block_id = entry
                .doc
                .insert_tool_call(parent_id, after, tool_name, tool_input, tool_kind, role)?;

            // Persist tool_use_id to BlockContent so it survives snapshot round-trips
            if let Some(ref tui) = tool_use_id {
                entry.doc.set_tool_use_id(&block_id, Some(tui.clone()))?;
            }

            let snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            // The journaled payload for a fresh block is just its own
            // snapshot (captured after set_tool_use_id, so it's included).
            let ops = SyncPayload::from_new_block(snapshot.clone());
            entry.touch(effective_agent);
            let version = entry.version();

            // Emit flow event with creation ops
            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Accept a shell operation's pair, receipt and optional ask link together.
    pub(crate) fn start_shell_operation(
        &self, start: crate::shell_operations::ShellOperationStart<'_>,
    ) -> BlockStoreResult<crate::shell_operations::ShellOperationReceipt> {
        // A receipt is durable kernel state; a replica cannot own one.
        if self.journaling_db()?.is_none() { return Err(BlockStoreError::NoDatabaseConfigured); }
        let context = start.context;
        let id = uuid::Uuid::now_v7().to_string();
        let status = start.status;
        if !matches!(status, Status::Running | Status::Waiting) || (status == Status::Waiting && start.ask.is_none()) {
            return Err(BlockStoreError::Validation("shell setup requires Running or Waiting with an ask".into()));
        }
        let mut entry = self.get_mut(context).ok_or(BlockStoreError::DocumentNotFound(context))?;
        if let Some(receipt) = start.existing(&self.db.as_ref().expect("receipt setup requires a database").lock())
            .map_err(|error| BlockStoreError::Db(error.to_string()))? {
            return Ok(receipt);
        }
        self.accept_locked_recorded(context, &mut entry, None, |entry| {
            let after = entry.doc.block_ids_ordered().last().copied();
            entry.doc.set_principal_id(start.actor);
            let command = entry.doc.insert_tool_call(None, after.as_ref(), start.tool,
                start.input.clone(), Some(start.kind), Some(start.role))?;
            entry.doc.set_status(&command, status)?;
            entry.doc.set_excluded(&command, start.excluded)?;
            entry.doc.set_principal_id(PrincipalId::system());
            let output = entry.doc.insert_tool_result_block(&command, Some(&command), "", false, None, Some(start.kind))?;
            entry.doc.set_status(&output, status)?;
            entry.doc.set_excluded(&output, start.excluded)?;
            entry.touch(start.actor);
            let version = entry.version();
            let command_snapshot = entry.doc.get_block_snapshot(&command).expect("inserted command exists");
            let output_snapshot = entry.doc.get_block_snapshot(&output).expect("inserted result exists");
            let mut payload = SyncPayload::from_new_block(command_snapshot.clone());
            payload.new_blocks.push(output_snapshot.clone());
            let events = vec![
                BlockFlow::Inserted { context_id: context, block: Arc::new(command_snapshot), after_id: after,
                    version, source: OpSource::Local },
                BlockFlow::Inserted { context_id: context, block: Arc::new(output_snapshot), after_id: Some(command),
                    version, source: OpSource::Local },
            ];
            let receipt = crate::shell_operations::ShellOperationReceipt {
                operation_id: id, context_id: context, command_block_id: command, output_block_id: output,
                ask_id: start.ask.map(|(ask, _)| ask.to_owned()), job_id: None,
            };
            Ok((payload, events, receipt))
        }, |db, receipt| start.record(db, receipt))
    }

    /// Insert a tool result block into a document.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_tool_result(
        &self,
        context_id: ContextId,
        tool_call_id: &BlockId,
        after: Option<&BlockId>,
        content: impl Into<String>,
        is_error: bool,
        exit_code: Option<i32>,
        tool_kind: Option<ToolKind>,
    ) -> BlockStoreResult<BlockId> {
        self.insert_tool_result_as(
            context_id,
            tool_call_id,
            after,
            content,
            if is_error { Status::Error } else { Status::Done },
            exit_code,
            tool_kind,
            None,
            None,
        )
    }

    /// Insert a tool result with its initial status and author in one acceptance.
    ///
    /// `tool_use_id` is the LLM-assigned tool invocation ID for correlating
    /// tool calls with results during hydration.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_tool_result_as(
        &self,
        context_id: ContextId,
        tool_call_id: &BlockId,
        after: Option<&BlockId>,
        content: impl Into<String>,
        status: Status,
        exit_code: Option<i32>,
        tool_kind: Option<ToolKind>,
        principal_id: Option<PrincipalId>,
        tool_use_id: Option<String>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let after_id = after.cloned();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);

            let block_id = entry.doc.insert_tool_result_block(
                tool_call_id,
                after,
                content,
                status == Status::Error,
                exit_code,
                tool_kind,
            )?;

            entry.doc.set_status(&block_id, status)?;

            // Persist tool_use_id to BlockContent so it survives snapshot round-trips
            if let Some(ref tui) = tool_use_id {
                entry.doc.set_tool_use_id(&block_id, Some(tui.clone()))?;
            }

            let snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            // The journaled payload for a fresh block is just its own
            // snapshot (captured after set_tool_use_id, so it's included).
            let ops = SyncPayload::from_new_block(snapshot.clone());
            entry.touch(effective_agent);
            let version = entry.version();

            // Emit flow event with creation ops
            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Commit a model tool result and both statuses, linking its ask and
    /// execution receipt before publishing Waiting. A failed ownership
    /// transfer rolls back the result acceptance.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle_tool_result_as(
        &self, context_id: ContextId, call: &BlockId, result: &BlockId,
        content: &str, model: ModelRecord<'_>, status: Status, is_error: bool, author: PrincipalId,
        ansi: Option<(Vec<kaijutsu_types::StyleSpan>, &[u8])>, ask: Option<&str>,
    ) -> BlockStoreResult<()> {
        if status == Status::Waiting && ask.is_none() {
            return Err(BlockStoreError::Validation("waiting tool result has no ask".into()));
        }
        self.settle_tool_result_recorded(context_id, call, result,
            ToolResultUpdate { content: Some(content), model, status, is_error, author, ansi, shell: None }, |db| {
                if let Some(ask) = ask {
                    if status == Status::Waiting {
                        db.link_ask_blocks(ask, call, result, crate::PairOwner::Turn)?;
                        db.release_approval_pair(ask)?;
                    } else if matches!(status, Status::Done | Status::Error) {
                        db.abandon_approval_pair(ask, Some((call, result)), "Caller stopped before publishing its Waiting result. Source did not run.")?;
                    }
                }
                Ok(())
            })
    }

    /// Publish the complete pair projection and its related execution state in
    /// one journal transaction. ANSI original bytes commit with their tag.
    /// Requires the kernel journal; client replicas do not author settlements.
    pub(crate) fn settle_tool_result_recorded(
        &self, context_id: ContextId, call: &BlockId, result: &BlockId,
        update: ToolResultUpdate<'_>,
        record: impl FnOnce(&KernelDb) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<()> {
        if self.journaling_db()?.is_none() { return Err(BlockStoreError::NoDatabaseConfigured); }
        let ToolResultUpdate { content, model, status, is_error, author, ansi, shell } = update;
        if content.is_none() && ansi.is_some() {
            return Err(BlockStoreError::Validation("ANSI projection requires replacement text".into()));
        }
        let mut entry = self.documents.get_mut(&context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        if entry.poisoned {
            return Err(BlockStoreError::Validation(format!("document {context_id} failed acceptance; restart to recover durable state")));
        }
        self.accept_locked_recorded(context_id, &mut entry, None, |entry| {
            let command = entry.doc.get_block_header(call).ok_or_else(|| BlockStoreError::Validation("tool call is missing".into()))?;
            let output = entry.doc.get_block_snapshot(result).ok_or_else(|| BlockStoreError::Validation("tool result is missing".into()))?;
            if command.kind != BlockKind::ToolCall || output.kind != BlockKind::ToolResult
                || output.tool_call_id.as_ref() != Some(call) {
                return Err(BlockStoreError::Validation("tool result does not belong to the supplied call".into()));
            }
            let styled = content.is_some() && (ansi.is_some() || !output.style_spans.is_empty() || output.provenance.is_some());
            let shell_metadata = shell.is_some();
            entry.doc.set_principal_id(author);
            let (spans, tag) = match &ansi {
                Some((spans, _)) => (spans.clone(), Some(kaijutsu_ansi::provenance_tag())),
                None => (Vec::new(), None),
            };
            if let Some(content) = content {
                entry.doc.edit_text(result, 0, content, output.content.chars().count())?;
                entry.doc.set_style_spans(result, spans.clone(), tag.clone())?;
                let applies = !model.only_for_model_call || output.tool_use_id.is_some();
                entry.doc.set_model_content(result, model.model_content.filter(|_| applies).map(str::to_owned))?;
                entry.doc.set_shell_envelope(result, model.envelope.filter(|_| applies).map(str::to_owned))?;
            }
            if let Some(fields) = shell {
                entry.doc.set_stderr(result, fields.stderr)?;
                entry.doc.set_output(result, fields.output)?;
                entry.doc.set_content_type(result, fields.content_type)?;
                entry.doc.set_exit_code(result, fields.exit_code)?;
                if let Some(ephemeral) = fields.ephemeral {
                    for id in [call, result] { entry.doc.set_ephemeral(id, ephemeral)?; }
                }
            }
            entry.doc.set_tool_result_state(result, status, is_error)?;
            entry.doc.set_status(call, status)?;
            entry.touch(author);
            let output = entry.doc.get_block_snapshot(result).expect("accepted result remains under this guard");
            let metadata = output.metadata();
            let mut payload = SyncPayload::from_updated_snapshot(output);
            payload.updated_headers.push(entry.doc.get_block_header(call).expect("accepted call remains under this guard"));
            let version = entry.version();
            let mut events = vec![
                BlockFlow::MetadataChanged { context_id, block_id: *result, metadata, version, source: OpSource::Local },
            ];
            if let Some(content) = content { events.insert(0,
                BlockFlow::TextReplaced { context_id, block_id: *result, content: Arc::from(content), version, source: OpSource::Local }); }
            if styled { events.insert(1, BlockFlow::SpansChanged { context_id, block_id: *result, style_spans: spans,
                provenance: tag, version, source: OpSource::Local }); }
            if shell_metadata { events.push(BlockFlow::MetadataChanged { context_id, block_id: *call,
                metadata: entry.doc.get_block_snapshot(call).expect("accepted call remains under this guard").metadata(),
                version, source: OpSource::Local }); }
            for id in [result, call] { events.push(BlockFlow::StatusChanged { context_id, block_id: *id,
                status, version, source: OpSource::Local }); }
            Ok((payload, events, ()))
        }, |db, ()| {
            if let Some((_, original)) = ansi {
                db.insert_block_provenance(result, kaijutsu_ansi::TRANSFORM_NAME, kaijutsu_ansi::PARSER_VERSION, original)?;
            }
            record(db)
        })
    }

    /// Insert a block from a snapshot (used by drift flush and cross-context injection).
    ///
    /// The snapshot's ID is used as-is if the principal_id matches this store's agent,
    /// otherwise a new ID is assigned. Emits FlowBus events for real-time sync.
    pub fn insert_from_snapshot(
        &self,
        context_id: ContextId,
        snapshot: BlockSnapshot,
        after: Option<&BlockId>,
    ) -> BlockStoreResult<BlockId> {
        self.insert_from_snapshot_as(context_id, snapshot, after, None)
    }

    /// Insert a block from a snapshot with an explicit author identity.
    pub fn insert_from_snapshot_as(
        &self,
        context_id: ContextId,
        snapshot: BlockSnapshot,
        after: Option<&BlockId>,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            #[cfg(test)]
            {
                use std::sync::atomic::Ordering;
                // TEST-ONLY fault injection (see field doc): a countdown of N fails the
                // Nth insert (decrement each call; when the pre-decrement value is 1, the
                // countdown hits 0 on THIS call → error). Single-threaded in the tests
                // that use it, so a plain fetch_sub is sufficient.
                if self.fail_insert_countdown.load(Ordering::SeqCst) > 0 {
                    let prev = self.fail_insert_countdown.fetch_sub(1, Ordering::SeqCst);
                    if prev == 1 {
                        return Err(BlockStoreError::Db("injected insert fault (test)".into()));
                    }
                }
            }
            let after_id = after.cloned();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);

            let block_id = entry.doc.insert_from_snapshot(snapshot, after)?;
            let final_snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            let ops = SyncPayload::from_new_block(final_snapshot.clone());
            entry.touch(effective_agent);
            let version = entry.version();

            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(final_snapshot),
                after_id,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Set status; tool results derive their error flag from Status::Error in
    /// the same acceptance. Other block kinds only change status.
    pub fn set_status(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        status: Status,
    ) -> BlockStoreResult<()> {
        self.set_status_by(context_id, block_id, status, None)
    }

    /// [`Self::set_status`], asked for by `by`.
    pub fn set_status_by(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        status: Status,
        by: Option<PrincipalId>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            if status != Status::Done {
                entry.note_foreign_change(block_id, by, BlockChange::Status);
            }
            let principal_id = self.principal_id();
            let is_result = entry.doc.get_block_header(block_id)
                .is_some_and(|header| header.kind == BlockKind::ToolResult);
            if is_result {
                entry.doc.set_tool_result_state(block_id, status, status == Status::Error)?;
            } else {
                entry.doc.set_status(block_id, status)?;
            }
            entry.touch(principal_id);
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);

            // Readers must have the result's error flag before terminal status.
            if is_result {
                let metadata = entry.doc.get_block_snapshot(block_id)
                    .expect("accepted result remains under this guard").metadata();
                events.push(BlockFlow::MetadataChanged {
                    context_id, block_id: *block_id, metadata, version, source: OpSource::Local,
                });
            }
            events.push(BlockFlow::StatusChanged {
                context_id,
                block_id: *block_id,
                status,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })?;
        // Validate content when a block transitions to Done with a rich content type.
        // This is the primary hook for kernel-side ABC/SVG validation — it runs once
        // when streaming completes, not on every keystroke.
        if status == Status::Done {
            let content_type = self
                .get(context_id)
                .and_then(|e| e.doc.get_block_snapshot(block_id))
                .map(|s| s.content_type);
            if matches!(
                content_type,
                Some(ContentType::Abc) | Some(ContentType::Svg) | Some(ContentType::Diff)
            ) {
                // The status change has committed; only the report on the content is lost.
                if let Err(e) = self.validate_content_and_attach_errors(context_id, block_id) {
                    tracing::error!(%context_id, %block_id, error = %e, "content validation did not record its result");
                }
            }
        }

        Ok(())
    }

    /// Fail the still-running blocks owned by an exiting writer. Selection and
    /// mutation share the document lock; completed, waiting and deleted blocks
    /// stay untouched. All selected status changes commit together.
    pub(crate) fn fail_running_blocks(&self, context_id: ContextId, ids: &[BlockId]) -> BlockStoreResult<usize> {
        if ids.is_empty() { return Ok(0); }
        if ids.iter().any(|id| id.context_id != context_id) {
            return Err(BlockStoreError::Validation("block cleanup crossed its owning context".into()));
        }
        let mut entry = self.get_mut(context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let mut seen = std::collections::HashSet::new();
        let running: Vec<_> = ids.iter().copied().filter(|id| seen.insert(*id)
            && entry.doc.get_block_header(id).is_some_and(|header| header.status == Status::Running)).collect();
        if running.is_empty() { return Ok(0); }
        self.accept_locked(context_id, &mut entry, |entry| {
            let mut headers = Vec::new();
            for id in &running {
                if entry.doc.get_block_header(id).is_some_and(|header| header.kind == BlockKind::ToolResult) {
                    entry.doc.set_tool_result_state(id, Status::Error, true)?;
                } else {
                    entry.doc.set_status(id, Status::Error)?;
                }
                headers.push(entry.doc.get_block_header(id).expect("selected block remains under this guard"));
            }
            entry.touch(self.principal_id());
            let mut events = Vec::new();
            for id in &running {
                let block = entry.doc.get_block_snapshot(id).expect("selected block remains under this guard");
                if block.kind == BlockKind::ToolResult {
                    events.push(BlockFlow::MetadataChanged { context_id, block_id: *id,
                        metadata: block.metadata(), version: entry.version(), source: OpSource::Local });
                }
            }
            events.extend(running.iter().map(|id| BlockFlow::StatusChanged {
                context_id, block_id: *id, status: Status::Error,
                version: entry.version(), source: OpSource::Local,
            }));
            let mut payload = SyncPayload::from_updated_header(headers[0]);
            payload.updated_headers = headers;
            Ok((payload, events, running.len()))
        })
    }

    /// Edit text within a block.
    pub fn edit_text(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        pos: usize,
        insert: &str,
        delete: usize,
    ) -> BlockStoreResult<()> {
        self.edit_text_as(context_id, block_id, pos, insert, delete, None)
    }

    /// Replace a block's whole text with `text`, as `principal_id`.
    ///
    /// One edit that deletes the current content and inserts the new text,
    /// journaled and published like any other edit. Use it to fill a block
    /// that already carries text, such as a `Waiting` tool result whose
    /// placeholder must not survive beside the real output; `edit_text_as`
    /// at position 0 with no delete would keep the placeholder.
    pub fn replace_text_as(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        text: &str,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let len = entry.doc.block_content_len(block_id).unwrap_or(0);
            self.prepare_text_edit(entry, context_id, block_id, 0, text, len, principal_id)
        })
    }

    /// Replace a block's whole text only if it still equals `expected`.
    ///
    /// The comparison and the replacement are one accepted mutation, so a
    /// replacement computed from a snapshot cannot overwrite text written
    /// after that snapshot.
    pub fn replace_text_if_unchanged_as(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        expected: &str,
        text: &str,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<()> {
        self.replace_text_checked(context_id, block_id, expected, text, principal_id, None)
    }

    pub(crate) fn replace_text_checked(
        &self, context_id: ContextId, block_id: &BlockId, expected: &str, text: &str,
        principal_id: Option<PrincipalId>, board_writer: Option<&crate::invocation::Invocation>,
    ) -> BlockStoreResult<()> {
        let principal_id = board_writer.map(|inv| inv.actor_id).or(principal_id);
        #[cfg(test)]
        self.run_before_text_edit();
        self.accept_post_change(context_id, block_id, board_writer, |entry| {
            let current = entry.doc.get_block_snapshot(block_id)
                .ok_or_else(|| BlockStoreError::Validation(format!("block not found: {block_id}")))?
                .content;
            if current != expected {
                return Err(BlockStoreError::Validation(format!(
                    "block {block_id} changed while the edit was prepared; read it again and retry")));
            }
            // Commit only the span that differs: an edit near the end of a
            // large block then journals and publishes that span, and new
            // text at the end stays an append.
            let prefix = current.chars().zip(text.chars()).take_while(|(a, b)| a == b).count();
            let (old_rest, new_rest) = (current.chars().count() - prefix, text.chars().count() - prefix);
            let suffix = current.chars().rev().zip(text.chars().rev())
                .take(old_rest.min(new_rest)).take_while(|(a, b)| a == b).count();
            let insert: String = text.chars().skip(prefix).take(new_rest - suffix).collect();
            self.prepare_text_edit(entry, context_id, block_id, prefix, &insert, old_rest - suffix, principal_id)
        })
    }

    /// Edit text within a block with an explicit author identity.
    pub fn edit_text_as(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        pos: usize,
        insert: &str,
        delete: usize,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<()> {
        #[cfg(test)]
        self.run_before_text_edit();
        self.accept(context_id, |entry| {
            self.prepare_text_edit(entry, context_id, block_id, pos, insert, delete, principal_id)
        })
    }

    /// Refuse a text edit or append to a held console drift whose body is
    /// private ([`crate::runtime::console_assist::is_held_private`]): the
    /// change would publish text no reader of the feed may see, and a held
    /// drift's text is what its person is asked to answer. Costs a header read
    /// for any other block.
    fn refuse_held_text_edit(&self, entry: &DocumentEntry, context_id: ContextId, block_id: &BlockId) -> BlockStoreResult<()> {
        let candidate = entry.doc.get_block_header(block_id)
            .is_some_and(|h| h.kind == BlockKind::Drift && (h.excluded || h.status == Status::Pending));
        if candidate
            && let Some(block) = entry.doc.get_block_snapshot(block_id)
            && crate::runtime::console_assist::is_held_private(self.db.as_ref().map(|db| db.lock()).as_deref(), context_id, &block)
        {
            return Err(BlockStoreError::Validation(format!(
                "block {} is a drift held for its person's review; its text is not edited",
                block_id.to_key()
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_text_edit(
        &self,
        entry: &mut DocumentEntry,
        context_id: ContextId,
        block_id: &BlockId,
        pos: usize,
        insert: &str,
        delete: usize,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, ())> {
        self.refuse_held_text_edit(entry, context_id, block_id)?;
        let mut events = Vec::new();
        let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
        entry.doc.set_principal_id(effective_agent);
        // Classify inside the mutation lock so `len_before` is stable against concurrent writes.
        let len_before = entry.doc.block_content_len(block_id);
        entry.doc.edit_text(block_id, pos, insert, delete)?;
        entry.note_foreign_change(block_id, principal_id, BlockChange::Edited);
        entry.touch(effective_agent);
        let len_before = len_before.expect(
            "block must exist: the edit against it just succeeded under this same guard",
        );
        let change = classify_text_edit(len_before, pos, delete);
        // Replace ships full after-text; append ships only the inserted suffix.
        let after_text = match change {
            TextChange::Appended => None,
            TextChange::Replaced => Some(entry.doc.block_text(block_id).expect(
                "block must exist: the edit against it just succeeded under this same guard",
            )),
        };
        let version = entry.version();
        // The edit we just applied, journaled for the durable oplog
        // exactly as it was applied — never shipped to the wire.
        let ops = SyncPayload::from_text_edit(
            *block_id,
            TextEdit { pos: Some(pos), insert: insert.to_string(), delete },
        );

        events.push(Self::text_change(context_id, block_id, change, after_text, insert, version));

        Ok((ops, events, ()))
    }

    /// Build the `BlockFlow` event (`TextAppended` or `TextReplaced`) for a text mutation.
    fn text_change(
        context_id: ContextId,
        block_id: &BlockId,
        change: TextChange,
        after_text: Option<String>,
        inserted: &str,
        version: u64,
    ) -> BlockFlow {
        match change {
            TextChange::Appended => BlockFlow::TextAppended {
                context_id,
                block_id: *block_id,
                suffix: Arc::from(inserted),
                version,
                source: OpSource::Local,
            },
            TextChange::Replaced => BlockFlow::TextReplaced {
                context_id,
                block_id: *block_id,
                // Moves the owned `String` into the `Arc` rather than copying
                // it: the after-text was just materialized, and a whole extra
                // copy of a block is not free on a large one.
                content: Arc::from(
                    after_text.expect("a replace classification always carries the after-text"),
                ),
                version,
                source: OpSource::Local,
            },
        }
    }

    /// Set the ephemeral flag on a block (excluded from LLM hydration).
    pub fn set_ephemeral(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        ephemeral: bool,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            entry.doc.set_ephemeral(block_id, ephemeral)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Set the excluded flag on a block (user-curated exclusion during staging).
    pub fn set_excluded(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        excluded: bool,
    ) -> BlockStoreResult<()> {
        self.set_excluded_checked(context_id, block_id, excluded, None, None)
    }

    /// [`Self::set_excluded`], asked for by `by`.
    pub fn set_excluded_by(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        excluded: bool,
        by: PrincipalId,
    ) -> BlockStoreResult<()> {
        self.set_excluded_checked(context_id, block_id, excluded, None, Some(by))
    }

    pub(crate) fn set_excluded_checked(
        &self, context_id: ContextId, block_id: &BlockId, excluded: bool,
        board_writer: Option<&crate::invocation::Invocation>,
        by: Option<PrincipalId>,
    ) -> BlockStoreResult<()> {
        self.accept_post_change(context_id, block_id, board_writer, |entry| {
            let mut events = Vec::new();
            // A held drift is included only by its ask's allow
            // (`settle_held_drift`); including it here would let a model
            // read it unanswered.
            if !excluded && entry.doc.get_block_snapshot(block_id).is_some_and(|b| b.is_held_drift()) {
                return Err(BlockStoreError::Validation(format!(
                    "block {} is a drift held for the console's human; `kj ledger allow` on its ask releases it",
                    block_id.to_key()
                )));
            }
            // A drift the person rejected stays out of every reader's and
            // model's view: it was never released, and including it here
            // would be a release no `user` key answered.
            if !excluded
                && let Some(block) = entry.doc.get_block_snapshot(block_id)
                && block.kind == BlockKind::Drift && block.status == Status::Done
                && crate::runtime::console_assist::is_held_private(self.db.as_ref().map(|db| db.lock()).as_deref(), context_id, &block)
            {
                return Err(BlockStoreError::Validation(format!(
                    "block {} is a drift the console's human dismissed; it stays excluded",
                    block_id.to_key()
                )));
            }
            // A held board post is included only by its ask's allow
            // (`settle_held_board_post`); `kj board unhide` cannot bypass review.
            if !excluded
                && entry.kind == DocKind::Topic
                && entry
                    .doc
                    .get_block_snapshot(block_id)
                    .is_some_and(|b| b.status == Status::Pending && b.excluded)
            {
                return Err(BlockStoreError::Validation(format!(
                    "block {} is a board post held pending review; `kj ledger allow` on its ask releases it",
                    block_id.to_key()
                )));
            }
            entry.doc.set_excluded(block_id, excluded)?;
            if excluded {
                entry.note_foreign_change(block_id, by, BlockChange::Excluded);
            }
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            events.push(BlockFlow::ExcludedChanged {
                context_id,
                block_id: *block_id,
                excluded,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Move a block to a new position.
    ///
    /// `after` is the block to land after, or `None` to land at the beginning.
    /// Wraps the block-document primitive (`crate::blocks::BlockDocument::move_block`)
    /// with FlowBus emission (`BlockFlow::Moved`) and journaling so peers receive ops.
    pub fn move_block(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        after: Option<&BlockId>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let after_id = after.cloned();
            entry.doc.move_block(block_id, after)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            // `order_key` lives on `BlockSnapshot`, not `BlockHeader` — a
            // header-only payload can't carry it through oplog replay
            // before the next compaction. Journal the full post-move
            // snapshot instead so `apply_ops` can recover it.
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            events.push(BlockFlow::Moved {
                context_id,
                block_id: *block_id,
                after_id,
                version,
                source: OpSource::Local,
            });
            Ok((ops, events, ()))
        })
    }

    /// Give several blocks new order keys in one accepted mutation, journaled
    /// as their full post-change snapshots (as [`Self::move_block`] journals
    /// one). Each block emits `BlockFlow::Moved` naming the block now ahead
    /// of it. Used by `order_repair` to re-key a run whose keys tie.
    pub fn rekey_blocks(&self, context_id: ContextId, keys: &[(BlockId, String)]) -> BlockStoreResult<()> {
        if keys.is_empty() { return Ok(()); }
        self.accept(context_id, |entry| {
            entry.doc.set_order_keys(keys)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let ordered = entry.doc.block_ids_ordered();
            let mut events = Vec::new();
            let mut snapshots = Vec::new();
            for (id, _) in keys {
                snapshots.push(entry.doc.get_block_snapshot(id).expect(
                    "block must exist: the mutation against it just succeeded under this same guard",
                ));
                let at = ordered.iter().position(|o| o == id).expect("a live block is ordered");
                events.push(BlockFlow::Moved {
                    context_id,
                    block_id: *id,
                    after_id: at.checked_sub(1).map(|i| ordered[i]),
                    version,
                    source: OpSource::Local,
                });
            }
            let mut ops = SyncPayload::from_updated_snapshot(snapshots.remove(0));
            ops.updated_snapshots.extend(snapshots);
            Ok((ops, events, ()))
        })
    }

    /// Set the content_type hint on a block (e.g., Markdown, Svg, Abc).
    pub fn set_content_type(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        content_type: ContentType,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            entry.doc.set_content_type(block_id, content_type)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Set the task lifecycle status on a `BlockKind::Task` block (emits `MetadataChanged`;
    /// mid-conversation LLM visibility depends on hydration policy).
    pub fn set_task_status(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        status: TaskStatus,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            entry.doc.set_task_status(block_id, status)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Set the display summary on a `Thinking` block (snapshot-only, not hydrated).
    pub fn set_summary(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        summary: String,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            entry.doc.set_summary(block_id, summary)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Atomically inspect and update a block's display summary under the
    /// document's write guard. When `f(current)` returns `None` or a string
    /// identical to `current`, nothing is mutated, journaled, or broadcast.
    pub fn update_summary(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        f: impl FnOnce(Option<&str>) -> Option<String>,
    ) -> BlockStoreResult<bool> {
        let mut entry = self
            .get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let snap = entry
            .doc
            .get_block_snapshot(block_id)
            .ok_or(crate::blocks::BlockDocumentError::BlockNotFound(*block_id))?;
        let current = snap.summary.as_deref();
        let Some(next) = f(current) else {
            return Ok(false);
        };
        if current == Some(next.as_str()) {
            return Ok(false);
        }
        self.accept_locked(context_id, &mut entry, |entry| {
            let mut events = Vec::new();
            entry.doc.set_summary(block_id, next)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let metadata = snapshot.metadata();
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, true))
        })
    }

    /// Persist the real exit code on a ToolResult block. Shell execution
    /// calls this after the tool returns so `BlockSnapshot::exit_code`
    /// carries the actual value rather than being truncated to the binary
    /// `Status::{Done, Error}`.
    pub fn set_exit_code(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        exit_code: Option<i32>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            entry.doc.set_exit_code(block_id, exit_code)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Persist the standard-error stream on a `ToolResult` block and emit `MetadataChanged`.
    pub fn set_stderr(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        stderr: Option<String>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            entry.doc.set_stderr(block_id, stderr)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            // `stderr` is a write-once snapshot field, not part of
            // `BlockHeader` — a header-only payload can't carry it through
            // oplog replay before the next compaction. Journal the full
            // post-mutation snapshot instead so `apply_ops` can recover it.
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Set the reasoning-continuity signature on a `Thinking` block (snapshot-only, no flow event).
    pub fn set_signature(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        signature: Option<String>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let events = Vec::new();
            entry.doc.set_signature(block_id, signature)?;
            entry.touch(self.principal_id());
            // `signature` is a write-once snapshot field, not part of
            // `BlockHeader` — see the same note on `set_stderr` above.
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            Ok((ops, events, ()))
        })
    }

    /// Set the provider's own record of a block (see
    /// [`kaijutsu_types::BlockSnapshot::provider_payload`]): a hosted call or
    /// result, or reply text's citations. Write-once, like the signature.
    pub fn set_provider_payload(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        payload: Option<String>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            entry.doc.set_provider_payload(block_id, payload)?;
            entry.touch(self.principal_id());
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            Ok((SyncPayload::from_updated_snapshot(snapshot), Vec::new(), ()))
        })
    }

    /// Record pre-transform bytes for `(block, transform)` in `block_provenance`
    /// before accepting projected spans (no-op on replica stores without a db).
    pub fn store_provenance(
        &self,
        block_id: &BlockId,
        transform: &str,
        version: u32,
        original: &[u8],
    ) -> BlockStoreResult<()> {
        let Some(db) = self.journaling_db()? else {
            return Ok(());
        };
        db.lock()
            .insert_block_provenance(block_id, transform, version, original)
            .map_err(|e| BlockStoreError::Db(e.to_string()))
    }

    /// Replace a block's styled spans and provenance tag together, journaling the
    /// full snapshot and emitting `SpansChanged`.
    pub fn set_style_spans(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        style_spans: Vec<kaijutsu_types::StyleSpan>,
        provenance: Option<kaijutsu_types::ProvenanceTag>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let principal_id = self.principal_id();
            entry
                .doc
                .set_style_spans(block_id, style_spans.clone(), provenance.clone())?;
            entry.touch(principal_id);
            let version = entry.version();
            // Snapshot-only fields, not part of `BlockHeader` — see the same
            // note on `set_stderr` above.
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            // Commit first, publish second: the journal write is the acceptance.
            events.push(BlockFlow::SpansChanged {
                context_id,
                block_id: *block_id,
                style_spans,
                provenance,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Set structured output data on a block.
    ///
    /// Output data provides formatting information (tables, trees) for richer output.
    /// Emits the `OutputChanged` flow event — output is not DTE-tracked, so it
    /// rides its own event rather than the block text op stream.
    pub fn set_output(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        output: Option<&kaijutsu_types::OutputData>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let principal_id = self.principal_id();
            entry.doc.set_output(block_id, output.cloned())?;
            entry.touch(principal_id);
            let version = entry.version();
            // `output` is a snapshot field, not part of `BlockHeader` — see
            // the same note on `set_stderr` above.
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            events.push(BlockFlow::OutputChanged {
                context_id,
                block_id: *block_id,
                output: output.cloned(),
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Set the LLM-assigned tool invocation ID on a block.
    pub fn set_tool_use_id(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        tool_use_id: Option<String>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let principal_id = self.principal_id();
            entry.doc.set_tool_use_id(block_id, tool_use_id)?;
            entry.touch(principal_id);
            let version = entry.version();
            // `tool_use_id` is a snapshot field, not part of `BlockHeader`
            // — see the same note on `set_stderr` above.
            let snapshot = entry.doc.get_block_snapshot(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);
            let metadata = entry.doc.get_block_snapshot(block_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: *block_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    // Compose drafts: one ephemeral `Status::Draft` user text block per (context, principal).
    // Submitting promotes the draft in place rather than copying.

    /// This principal's draft block in `context_id`, if they have one.
    pub fn draft_block(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<Option<BlockSnapshot>> {
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry
            .doc
            .blocks_ordered()
            .into_iter()
            .find(|b| b.status == Status::Draft && b.id.principal_id == principal_id))
    }

    /// Capture shell input and its revision under the same document guard.
    pub fn draft_for_submission(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<Option<DraftSubmission>> {
        let entry = self.get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.blocks_ordered().into_iter()
            .find(|b| b.status == Status::Draft && b.id.principal_id == principal_id)
            .map(|draft| DraftSubmission {
                block_id: draft.id,
                revision: entry.doc.draft_revision(&draft.id).expect("a draft has a revision"),
                content: draft.content,
            }))
    }

    /// Discard only the draft revision used for an accepted shell command.
    /// Returns false without a mutation if the draft changed or was removed.
    pub fn consume_draft(&self, draft: &DraftSubmission) -> BlockStoreResult<bool> {
        let context_id = draft.block_id.context_id;
        let mut entry = self.get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        if entry.doc.draft_revision(&draft.block_id) != Some(draft.revision) {
            return Ok(false);
        }
        #[cfg(test)]
        self.pause_after_compose_selection();
        self.accept_locked(context_id, &mut entry, |entry| {
            self.prepare_deletion(entry, context_id, &draft.block_id)
        })?;
        Ok(true)
    }

    /// This principal's draft block, created empty at the end of the document
    /// if they do not have one yet.
    pub fn get_or_create_draft(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<BlockId> {
        let mut entry = self.get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        self.get_or_create_draft_locked(context_id, principal_id, &mut entry)
    }

    fn get_or_create_draft_locked(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
        entry: &mut DocumentEntry,
    ) -> BlockStoreResult<BlockId> {
        if let Some(existing) = entry.doc.blocks_ordered().into_iter()
            .find(|b| b.status == Status::Draft && b.id.principal_id == principal_id)
        {
            return Ok(existing.id);
        }
        #[cfg(test)]
        self.pause_after_compose_selection();
        self.accept_locked(context_id, entry, |entry| {
            let after_id = entry.doc.block_ids_ordered().last().copied();
            entry.doc.set_principal_id(principal_id);
            let id = entry.doc.insert_block(
                None, after_id.as_ref(), Role::User, BlockKind::Text,
                "", Status::Draft, ContentType::Plain,
            )?;
            // Both hydration exclusions belong to the initial accepted block.
            entry.doc.set_ephemeral(&id, true)?;
            entry.touch(principal_id);
            let snapshot = entry.doc.get_block_snapshot(&id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;
            let payload = SyncPayload::from_new_block(snapshot.clone());
            let events = vec![BlockFlow::Inserted {
                context_id, block: Arc::new(snapshot), after_id,
                version: entry.version(), source: OpSource::Local,
            }];
            Ok((payload, events, id))
        })
    }

    /// Edit this principal's draft, creating it if absent. Character-indexed,
    /// preserving the contract the compose box was already written against.
    pub fn edit_draft(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
        pos: usize,
        insert: &str,
        delete: usize,
    ) -> BlockStoreResult<BlockId> {
        let mut entry = self.get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let id = self.get_or_create_draft_locked(context_id, principal_id, &mut entry)?;
        #[cfg(test)]
        self.pause_after_compose_selection();
        self.accept_locked(context_id, &mut entry, |entry| {
            self.prepare_text_edit(entry, context_id, &id, pos, insert, delete, Some(principal_id))
        })?;
        Ok(id)
    }

    /// Refuse an input edge no row can hold, before anything changes: `shown`
    /// is a count the player had seen and `block.seq` a per-principal counter,
    /// neither can exceed `i64::MAX`. The kernel does not otherwise check that
    /// the edge names a block.
    pub fn check_input_edge(edge: Option<InputEdge>) -> BlockStoreResult<()> {
        let Some(edge) = edge else { return Ok(()); };
        if edge.block.seq > i64::MAX as u64 {
            return Err(BlockStoreError::Validation(format!(
                "edge block seq {} exceeds the largest supported value {}", edge.block.seq, i64::MAX
            )));
        }
        if let Some(shown) = edge.shown
            && shown > i64::MAX as u64
        {
            return Err(BlockStoreError::Validation(format!(
                "edge shown {shown} exceeds the largest supported value {}", i64::MAX
            )));
        }
        Ok(())
    }

    /// Promote this principal's draft into a submitted user message, storing
    /// `edge` (the client's edge of context at submit time — see
    /// [`kaijutsu_types::InputEdge`]) on the same block. `None` when the
    /// client sent no edge; the kernel never guesses one and never
    /// validates that `edge.block` names a real block in this context — the
    /// client is the authority on what it showed.
    ///
    /// Returns the block id and its text. The id is the SAME block they typed
    /// into — nothing is copied, so nothing can be dropped between reading the
    /// text and authoring the message.
    ///
    /// Refuses an empty or whitespace-only draft, leaving it untouched, so a
    /// stray Enter neither sends nothing nor clears what is there.
    pub fn submit_draft(
        &self,
        context_id: ContextId,
        principal_id: PrincipalId,
        edge: Option<InputEdge>,
    ) -> BlockStoreResult<(BlockId, String)> {
        Self::check_input_edge(edge)?;
        let (id, text, content_type) = self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let ordered = entry.doc.blocks_ordered();
            let draft_idx = ordered
                .iter()
                .position(|block| block.status == Status::Draft && block.id.principal_id == principal_id)
                .ok_or(BlockStoreError::NoDraft(context_id, principal_id))?;
            let draft = &ordered[draft_idx];
            let draft_id = draft.id;
            let content_type = draft.content_type;
            let text = draft.content.trim().to_string();
            if text.is_empty() {
                return Err(BlockStoreError::EmptyDraft(context_id));
            }
            let moved_after = ordered[draft_idx + 1..]
                .iter()
                .rfind(|block| block.status != Status::Draft)
                .map(|block| block.id);
            if let Some(after_id) = moved_after {
                entry.doc.move_block(&draft_id, Some(&after_id))?;
            }
            // All changes land under one lock and journal as ONE op, so a
            // crash cannot promote the block without its edge or leave the edge
            // on a block still marked Draft. `status`/`ephemeral` live on
            // `BlockHeader`, but `order_key` and `edge_block`/`edge_shown` do not,
            // so the full post-mutation snapshot is journaled (mirrors
            // `move_block`/`set_summary`/`set_stderr`): a header-only payload
            // cannot carry them through oplog replay. The events follow: `Moved`
            // (when blocks landed after the draft while typing), `StatusChanged`,
            // then `MetadataChanged`, batched into one change-feed delivery.
            entry.doc.set_ephemeral(&draft_id, false)?;
            entry.doc.set_status(&draft_id, Status::Done)?;
            entry.doc.set_edge(&draft_id, edge)?;
            entry.touch(self.principal_id());
            let version = entry.version();
            let snapshot = entry.doc.get_block_snapshot(&draft_id).expect(
                "block must exist: the mutations against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_snapshot(snapshot);

            if let Some(after_id) = moved_after {
                events.push(BlockFlow::Moved {
                    context_id,
                    block_id: draft_id,
                    after_id: Some(after_id),
                    version,
                    source: OpSource::Local,
                });
            }
            events.push(BlockFlow::StatusChanged {
                context_id,
                block_id: draft_id,
                status: Status::Done,
                version,
                source: OpSource::Local,
            });
            let metadata = entry.doc.get_block_snapshot(&draft_id)
                .expect("the accepted block exists under this guard").metadata();
            events.push(BlockFlow::MetadataChanged {
                context_id,
                block_id: draft_id,
                metadata,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, (draft_id, text, content_type)))
        })?;
        if matches!(content_type, ContentType::Abc | ContentType::Svg | ContentType::Diff) {
            // The submit has committed; only the report on the content is lost.
            if let Err(e) = self.validate_content_and_attach_errors(context_id, &id) {
                tracing::error!(%context_id, block_id = %id, error = %e, "content validation did not record its result");
            }
        }
        Ok((id, text))
    }

    #[cfg(test)]
    fn pause_after_compose_selection(&self) {
        let hook = self.after_compose_selection.lock().take();
        if let Some(hook) = hook { hook(); }
    }

    /// Append text to a block.
    pub fn append_text(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        text: &str,
    ) -> BlockStoreResult<()> {
        self.append_text_as(context_id, block_id, text, None)
    }

    /// Append text to a block with an explicit author identity.
    pub fn append_text_as(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        text: &str,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            self.refuse_held_text_edit(entry, context_id, block_id)?;
            let mut events = Vec::new();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);
            entry.doc.append_text(block_id, text)?;
            entry.note_foreign_change(block_id, principal_id, BlockChange::Edited);
            entry.touch(effective_agent);
            let version = entry.version();
            // Journaled for the oplog with `pos: None` so appends defer length resolution to replay.
            let ops = SyncPayload::from_text_edit(
                *block_id,
                TextEdit { pos: None, insert: text.to_string(), delete: 0 },
            );

            events.push(Self::text_change(
                context_id,
                block_id,
                TextChange::Appended,
                None,
                text,
                version,
            ));

            Ok((ops, events, ()))
        })
    }

    /// Set collapsed state for a thinking block.
    pub fn set_collapsed(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        collapsed: bool,
    ) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let principal_id = self.principal_id();
            entry.doc.set_collapsed(block_id, collapsed)?;
            entry.touch(principal_id);
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);

            // Emit flow event
            events.push(BlockFlow::CollapsedChanged {
                context_id,
                block_id: *block_id,
                collapsed,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, ()))
        })
    }

    /// Delete a block from a document.
    pub fn delete_block(&self, context_id: ContextId, block_id: &BlockId) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| self.prepare_deletion(entry, context_id, block_id))
    }

    /// [`Self::delete_block`], asked for by `by`.
    pub fn delete_block_by(&self, context_id: ContextId, block_id: &BlockId, by: PrincipalId) -> BlockStoreResult<()> {
        self.accept(context_id, |entry| {
            // Noted first: the block's kind is read from its header.
            entry.note_foreign_change(block_id, Some(by), BlockChange::Deleted);
            self.prepare_deletion(entry, context_id, block_id)
        })
    }

    fn prepare_deletion(
        &self,
        entry: &mut DocumentEntry,
        context_id: ContextId,
        block_id: &BlockId,
    ) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, ())> {
        entry.doc.delete_block(block_id)?;
        entry.touch(self.principal_id());
        let events = vec![BlockFlow::Deleted {
            context_id, block_id: *block_id, version: entry.version(), source: OpSource::Local,
        }];
        Ok((SyncPayload::from_deletion(*block_id), events, ()))
    }

    // =========================================================================
    // Query Operations
    // =========================================================================

    /// Blocks available to generic commands and model tools. Compose drafts
    /// remain available through the compose operations and client queries.
    ///
    /// A held console drift's body is private to its person's `user` key
    /// ([`crate::runtime::console_assist::may_read_held`]), and generic
    /// commands and model tools hold no such key, so those blocks read as
    /// absent here, a pending one and a rejected one alike.
    pub fn non_draft_snapshots(&self, context_id: ContextId) -> BlockStoreResult<Vec<BlockSnapshot>> {
        let blocks: Vec<BlockSnapshot> = self.block_snapshots(context_id)?.into_iter()
            .filter(|block| block.status != Status::Draft).collect();
        Ok(self.without_held_private(context_id, blocks))
    }

    /// Every block of `context_id` (drafts included) without its held console
    /// drifts, for a reader that sends the transcript out of the kernel, such
    /// as a council judge.
    pub fn block_snapshots_without_held(&self, context_id: ContextId) -> BlockStoreResult<Vec<BlockSnapshot>> {
        Ok(self.without_held_private(context_id, self.block_snapshots(context_id)?))
    }

    /// Each block's header and content length, in document order, for a
    /// reader that picks a few blocks to read ([`Self::blocks_without_held`]).
    pub(crate) fn block_outline(&self, context_id: ContextId) -> BlockStoreResult<Vec<(kaijutsu_types::BlockHeader, usize)>> {
        let entry = self.get(context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.outline())
    }

    /// The blocks `ids` names, without held console drifts, as
    /// [`Self::block_snapshots_without_held`] leaves them out.
    pub(crate) fn blocks_without_held(&self, context_id: ContextId, ids: &[BlockId]) -> BlockStoreResult<Vec<BlockSnapshot>> {
        Ok(self.without_held_private(context_id, self.get_blocks_by_ids(context_id, ids)?))
    }

    /// `blocks` of `context_id` without its held console drifts that no
    /// generic reader may see. Asks the database only when a block could be one.
    fn without_held_private(&self, context_id: ContextId, blocks: Vec<BlockSnapshot>) -> Vec<BlockSnapshot> {
        if !blocks.iter().any(crate::runtime::console_assist::is_held_candidate) {
            return blocks;
        }
        let db = self.db.as_ref().map(|db| db.lock());
        blocks.into_iter()
            .filter(|block| !crate::runtime::console_assist::is_held_private(db.as_deref(), context_id, block))
            .collect()
    }

    /// Whether `block_id` of `context_id` is a held console drift whose body no
    /// generic reader may see ([`crate::runtime::console_assist::is_held_private`]).
    pub fn is_held_private_block(&self, context_id: ContextId, block_id: &BlockId) -> bool {
        let Some(block) = self.get(context_id).and_then(|entry| entry.doc.get_block_snapshot(block_id)) else {
            return false;
        };
        crate::runtime::console_assist::is_held_candidate(&block)
            && crate::runtime::console_assist::is_held_private(self.db.as_ref().map(|db| db.lock()).as_deref(), context_id, &block)
    }

    /// The keys of the held console drifts in `context_id` that no copy may carry.
    fn held_private_keys(&self, context_id: ContextId) -> HashSet<String> {
        let Ok(blocks) = self.block_snapshots(context_id) else { return HashSet::new() };
        self.held_private_keys_in(context_id, &blocks)
    }

    fn held_private_keys_in(&self, context_id: ContextId, blocks: &[BlockSnapshot]) -> HashSet<String> {
        if !blocks.iter().any(crate::runtime::console_assist::is_held_candidate) {
            return HashSet::new();
        }
        let db = self.db.as_ref().map(|db| db.lock());
        blocks.iter()
            .filter(|block| crate::runtime::console_assist::is_held_private(db.as_deref(), context_id, block))
            .map(|block| block.id.to_key())
            .collect()
    }

    /// A generic command cannot inspect or edit an unsubmitted compose block.
    pub fn get_non_draft_snapshot(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
    ) -> BlockStoreResult<Option<BlockSnapshot>> {
        let block = self.get_block_snapshot(context_id, block_id)?
            .filter(|block| block.status != Status::Draft);
        Ok(block.and_then(|block| self.without_held_private(context_id, vec![block]).pop()))
    }

    /// The last live block in document order whose header `pick` accepts,
    /// found without copying the document's other blocks.
    pub fn last_block_where(
        &self,
        context_id: ContextId,
        pick: impl Fn(&kaijutsu_types::BlockHeader) -> bool,
    ) -> BlockStoreResult<Option<BlockSnapshot>> {
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.last_block_where(pick))
    }

    /// Get block snapshots for a document, lazy-loading if not yet resident.
    pub fn block_snapshots(&self, context_id: ContextId) -> BlockStoreResult<Vec<BlockSnapshot>> {
        self.ensure_loaded(context_id)?;
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.blocks_ordered())
    }

    /// Visit blocks after `anchor` in document order under the document's read
    /// guard, building each snapshot only as `f` visits it; `f` returns `false`
    /// to stop. `f` runs with a shard lock held, so it must not call back into
    /// this store or take other locks (`KernelDb`).
    pub fn with_blocks_after(
        &self,
        context_id: ContextId,
        anchor: &BlockId,
        f: impl FnMut(&BlockSnapshot) -> bool,
    ) -> BlockStoreResult<()> {
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        entry.doc.for_each_after(anchor, f);
        Ok(())
    }

    /// Answer a block query and return the context version read under the same guard
    /// so change-feed subscribers can discard deliveries at or below `version`.
    pub fn query_versioned(
        &self,
        context_id: ContextId,
        query: &BlockQuery,
    ) -> BlockStoreResult<(Vec<BlockSnapshot>, u64)> {
        self.ensure_loaded(context_id)?;
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let blocks = match query {
            BlockQuery::All => entry.doc.blocks_ordered(),
            BlockQuery::ByIds(ids) => snapshots_by_ids(&entry.doc, ids),
            BlockQuery::ByFilter(filter) => snapshots_by_filter(&entry.doc, filter),
        };
        Ok((blocks, entry.version()))
    }

    /// Cached per-context live status reduced from block statuses and updated in `journal_op`.
    /// Lazily populated on miss; unresident contexts return `Pending` without caching.
    pub fn live_status(&self, context_id: ContextId) -> Status {
        let entry = self.get(context_id);
        if let Some(status) = self.live_status.get(&context_id) {
            return *status;
        }
        // A context that is not loaded reads as Pending without caching it,
        // so its blocks decide the status once it loads.
        let Some(entry) = entry else {
            return Status::Pending;
        };
        // Status-only, same reasoning as `journal_op`'s recompute: no need to
        // materialize every block's text for a one-time cold-cache fill.
        let computed = derive_context_live_status(&entry.doc.statuses_ordered());
        self.live_status.insert(context_id, computed);
        computed
    }

    /// Recompute and cache `context_id`'s live status (called from `journal_op`).
    fn recompute_live_status(&self, context_id: ContextId, statuses: &[Status]) {
        self.live_status
            .insert(context_id, derive_context_live_status(statuses));
    }

    /// Get a single block snapshot by ID, lazy-loading if not yet resident.
    pub fn get_block_snapshot(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
    ) -> BlockStoreResult<Option<BlockSnapshot>> {
        self.ensure_loaded(context_id)?;
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.doc.get_block_snapshot(block_id))
    }

    /// Get multiple block snapshots by ID. Missing blocks are silently skipped.
    pub fn get_blocks_by_ids(
        &self,
        context_id: ContextId,
        ids: &[BlockId],
    ) -> BlockStoreResult<Vec<BlockSnapshot>> {
        self.ensure_loaded(context_id)?;
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(snapshots_by_ids(&entry.doc, ids))
    }

    /// Query blocks matching a filter.
    ///
    /// If `filter.parent_id` is set, only descendants (up to `max_depth`) are considered.
    /// Otherwise iterates all blocks in order, applying the filter predicate.
    pub fn query_blocks(
        &self,
        context_id: ContextId,
        filter: &BlockFilter,
    ) -> BlockStoreResult<Vec<BlockSnapshot>> {
        self.ensure_loaded(context_id)?;
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(snapshots_by_filter(&entry.doc, filter))
    }

    /// Get the full text content of a document.
    pub fn get_content(&self, context_id: ContextId) -> BlockStoreResult<String> {
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok(entry.content())
    }

    /// Get document metadata and version.
    pub fn get_document_state(
        &self,
        context_id: ContextId,
    ) -> BlockStoreResult<(DocumentKind, Option<String>, Vec<BlockSnapshot>, u64)> {
        let entry = self
            .get(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        Ok((
            entry.kind,
            entry.language.clone(),
            entry.doc.blocks_ordered(),
            entry.version(),
        ))
    }

    // =========================================================================
    // Persistence
    // =========================================================================

    /// Whether ops write block rows: always, outside tests that stand in for
    /// a binary from before block rows.
    fn block_rows_wanted(&self) -> bool {
        #[cfg(test)]
        if self.skip_block_rows.load(Ordering::SeqCst) {
            return false;
        }
        true
    }

    /// Bring a loaded document's block rows in line with the document the
    /// journal produced. Returns `true` when the rows are left stale (a
    /// missing backfill or failed rebuild) so the caller poisons the entry
    /// against accepting writes on top of stale rows.
    fn reconcile_block_rows(
        db: &KernelDb,
        context_id: ContextId,
        document: &BlockDocument,
        version: u64,
    ) -> BlockStoreResult<bool> {
        let db_error = |e: KernelDbError| BlockStoreError::Db(e.to_string());
        if !db.block_rows_available().map_err(db_error)? {
            return Ok(false);
        }
        if !db.document_has_block_rows(context_id).map_err(db_error)? {
            if let Err(e) = db.rebuild_document_rows(context_id, document, version) {
                tracing::error!(document_id = %context_id, error = %e, "Could not write block rows for a document; poisoning entry against writes");
                return Ok(true);
            }
        }
        let divergence = match db.read_block_rows(context_id) {
            Ok(rows) => match crate::kernel_db::compare_block_rows(context_id, &rows, document, version) {
                Ok(()) => return Ok(false),
                Err(divergence) => divergence,
            },
            Err(crate::kernel_db::ReadRowsError::Unreadable { block, detail }) => {
                crate::kernel_db::RowDivergence::new(context_id, block, "row_read", detail)
            }
            Err(crate::kernel_db::ReadRowsError::Db(other)) => return Err(db_error(other)),
        };
        tracing::error!(
            document_id = %context_id,
            block = ?divergence.block.map(|id| id.to_key()),
            field = %divergence.field,
            detail = %divergence.detail,
            "Block rows diverge from the journal; loading from the journal and rebuilding the rows"
        );
        if let Err(e) = db.record_block_row_divergence(&divergence) {
            tracing::error!(document_id = %context_id, error = %e, "Could not record a block row divergence");
        }
        if let Err(e) = db.rebuild_document_rows(context_id, document, version) {
            tracing::error!(document_id = %context_id, error = %e, "Could not rebuild block rows; poisoning entry against writes");
            return Ok(true);
        }
        Ok(false)
    }

    /// Try to load a non-`File` document directly from `blocks`, `block_chunks`,
    /// and `block_payloads` (`ORDER BY order_key, principal_id, seq`), without
    /// reading `oplog` or `doc_snapshots`. Returns `Ok(None)` when the document
    /// has not been written as rows yet or its rows are unreadable/faulty.
    fn load_entry_from_block_rows(
        db: &KernelDb,
        row: &DocumentRow,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<Option<DocumentEntry>> {
        let db_error = |e: KernelDbError| BlockStoreError::Db(e.to_string());
        if row.doc_kind == DocKind::File {
            return Ok(None);
        }
        if !db.block_rows_available().map_err(db_error)? {
            return Ok(None);
        }
        if !db.document_has_block_rows(row.document_id).map_err(db_error)? {
            return Ok(None);
        }
        let rows = match db.read_block_rows(row.document_id) {
            Ok(rows) if rows.tombstone_faults.is_empty() => rows,
            Ok(_) | Err(crate::kernel_db::ReadRowsError::Unreadable { .. }) => return Ok(None),
            Err(crate::kernel_db::ReadRowsError::Db(other)) => return Err(db_error(other)),
        };
        let last_seq = db.max_oplog_seq(row.document_id).map_err(db_error)?;
        let version = rows.version;
        let document = BlockDocument::from_block_rows(
            row.document_id,
            principal_id,
            rows.live,
            rows.tombstones,
            &rows.lanes,
            version,
        )?;
        Ok(Some(DocumentEntry {
            doc: document,
            poisoned: false,
            kind: row.doc_kind,
            language: row.language.clone(),
            version: AtomicU64::new(version),
            last_agent: RwLock::new(principal_id),
            foreign_change: None,
            sync_generation: AtomicU64::new(0),
            next_journal_seq: AtomicU64::new(last_seq.max(0) as u64),
            uncompacted_count: AtomicU64::new(0),
            uncompacted_bytes: AtomicU64::new(0),
            activity_stamped_at: AtomicI64::new(0),
        }))
    }

    /// Build one document from its latest snapshot and the oplog after it.
    /// `Db` is a failure of the database; every other error is damage to this
    /// document's own rows. Its rows stay on disk, and nothing partial comes
    /// back, so a later compaction cannot truncate an op that did not apply.
    fn replay_document(
        db: &KernelDb,
        context_id: ContextId,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<Replayed> {
        let db_error = |e: KernelDbError| match e {
            // SQLite handed the row over and its value is wrong. Any other
            // failure says nothing about this document in particular.
            KernelDbError::Db(
                e @ (rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::Utf8Error(..)),
            ) => BlockStoreError::UnreadableRow { context: context_id, reason: e.to_string() },
            e => BlockStoreError::Db(e.to_string()),
        };
        // The snapshot's version is the context version it was taken at.
        let (mut document, base_seq, base_version) = match db
            .load_latest_snapshot(context_id)
            .map_err(db_error)?
        {
            Some(row) => {
                let corrupt = |reason: String| BlockStoreError::CorruptSnapshot { context: context_id, reason };
                let snapshot = codec::decode::<StoreSnapshot>(&row.state).map_err(|e| corrupt(e.to_string()))?;
                tracing::debug!(
                    document_id = %context_id.to_hex(),
                    blocks = snapshot.blocks.len(),
                    snap_seq = row.seq,
                    snap_version = row.version,
                    "Restored document from snapshot"
                );
                let document = BlockDocument::from_snapshot(snapshot, principal_id)
                    .map_err(|e| corrupt(e.to_string()))?;
                (document, row.seq, Some(row.version.max(0) as u64))
            }
            None => (BlockDocument::new(context_id, principal_id), 0, None),
        };

        let oplog = db.load_oplog_since(context_id, base_seq).map_err(db_error)?;
        let mut last_seq = base_seq;
        let mut bytes = 0;
        for (seq, payload) in &oplog {
            let corrupt = |reason: String| BlockStoreError::CorruptOplog { context: context_id, seq: *seq, reason };
            let ops = codec::decode::<SyncPayload>(payload).map_err(|e| corrupt(e.to_string()))?;
            document.apply_ops(ops).map_err(|e| corrupt(e.to_string()))?;
            last_seq = last_seq.max(*seq);
            bytes += payload.len() as u64;
        }
        let entries = oplog.len() as u64;
        if entries > 0 {
            tracing::debug!(document_id = %context_id.to_hex(), replayed = entries, last_seq, "Replayed oplog entries");
        }

        Ok(Replayed {
            document,
            // Resume from the snapshot's version plus one per replayed op;
            // `document.version()` would rewind it.
            version: base_version.unwrap_or(0) + entries,
            last_seq,
            entries,
            bytes,
            has_snapshot: base_version.is_some(),
        })
    }

    /// The resident entry for a replayed document, with its block rows brought
    /// in line. An error here is about the database, not the document.
    fn hydrated_entry(
        db: &KernelDb,
        row: &DocumentRow,
        replayed: Replayed,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<DocumentEntry> {
        let Replayed { document, version, last_seq, entries, bytes, .. } = replayed;
        let poisoned = if row.doc_kind != DocKind::File {
            Self::reconcile_block_rows(db, row.document_id, &document, version)?
        } else {
            false
        };
        Ok(DocumentEntry {
            doc: document,
            poisoned,
            kind: row.doc_kind,
            language: row.language.clone(),
            version: AtomicU64::new(version),
            last_agent: RwLock::new(principal_id),
            foreign_change: None,
            sync_generation: AtomicU64::new(0),
            next_journal_seq: AtomicU64::new(last_seq as u64),
            uncompacted_count: AtomicU64::new(entries),
            uncompacted_bytes: AtomicU64::new(bytes),
            activity_stamped_at: AtomicI64::new(0),
        })
    }

    /// Metadata-only boot: read `documents` rows into memory without loading
    /// any document's blocks. Documents hydrate lazily on first touch via
    /// [`Self::ensure_loaded`] / [`Self::load_one_from_db`].
    pub fn load_metadata_from_db(&self) -> BlockStoreResult<usize> {
        let Some(db) = self.db.as_ref() else {
            return Ok(0);
        };
        let docs = db
            .lock()
            .list_documents()
            .map_err(|e| BlockStoreError::Db(e.to_string()))?;
        let count = docs.len();
        for doc in docs {
            self.doc_metadata
                .insert(doc.document_id, (doc.doc_kind, doc.language));
        }
        Ok(count)
    }

    /// Load documents from database on startup.
    ///
    /// Non-`File` documents with written, readable block rows load directly
    /// from `blocks`, `block_chunks`, and `block_payloads`; others fall back
    /// to snapshot + oplog replay and reconcile their rows.
    pub fn load_from_db(&self) -> BlockStoreResult<()> {
        let Some(db) = self.db.as_ref() else {
            return Ok(());
        };
        let db_guard = db.lock();

        let docs = db_guard
            .list_documents()
            .map_err(|e| BlockStoreError::Db(e.to_string()))?;
        let principal_id = self.principal_id();

        // Paths carrying an unflushed swap marker, mapped through the same
        // derivation the file cache keys its documents by. The boot repair
        // below keeps a contentless File document whose path is in this set.
        let swap_marked: HashSet<ContextId> = db_guard
            .list_dirty_file_buffers()
            .map_err(|e| BlockStoreError::Db(e.to_string()))?
            .iter()
            .map(|row| crate::file_tools::cache::file_context_id(&row.path))
            .collect();

        for doc in docs {
            let context_id = doc.document_id;
            if let Some(entry) = Self::load_entry_from_block_rows(&db_guard, &doc, principal_id)? {
                self.documents.insert(context_id, entry);
                continue;
            }
            let replayed = match Self::replay_document(&db_guard, context_id, principal_id) {
                Ok(replayed) => replayed,
                // A kernel must not start with documents missing because it
                // could not read them.
                Err(e @ BlockStoreError::Db(_)) => return Err(e),
                Err(e) => {
                    tracing::error!(document_id = %context_id.to_hex(), error = %e, "Skipping a document that cannot be loaded; its rows stay on disk");
                    continue;
                }
            };

            // Boot repair: delete empty File documents with no snapshot or oplog, unless
            // a dirty swap marker or referencing context row depends on them.
            if doc.doc_kind == DocKind::File && !replayed.has_snapshot && replayed.entries == 0 {
                // Two reasons to keep the row anyway, both louder than the
                // deletion itself: something durable points at this document,
                // and the sweep must not be what takes it away.
                let keep = if swap_marked.contains(&context_id) {
                    Some("a swap marker claims an unflushed edit for it; recover or discard it with `kj swap`")
                } else if db_guard
                    .get_context(context_id)
                    .map_err(|e| BlockStoreError::Db(e.to_string()))?
                    .is_some()
                {
                    Some("a context row depends on it, and deleting the document would cascade that context away")
                } else {
                    None
                };

                match keep {
                    Some(reason) => tracing::error!(
                        document_id = %context_id.to_hex(),
                        reason,
                        "File document has no snapshot and no oplog; keeping the row. Reads of its path fail until this is resolved"
                    ),
                    None => {
                        match db_guard.delete_document(context_id) {
                            Ok(_) => tracing::warn!(
                                document_id = %context_id.to_hex(),
                                "Deleted a File document with no snapshot and no oplog: it held no content and every read of it failed"
                            ),
                            Err(e) => tracing::error!(
                                document_id = %context_id.to_hex(),
                                error = %e,
                                "Failed to delete a contentless File document; reads of its path keep failing"
                            ),
                        }
                        continue;
                    }
                }
            }


            let entry = Self::hydrated_entry(&db_guard, &doc, replayed, principal_id)?;
            self.documents.insert(context_id, entry);
        }

        Ok(())
    }

    /// Drop a loaded document from memory so a test can exercise the lazy load.
    #[cfg(test)]
    pub(crate) fn evict_for_test(&self, context_id: ContextId) {
        self.documents.remove(&context_id);
    }

    /// Hydrate one document from the DB. Returns `false` if already loaded or missing;
    /// errors on corrupt snapshots or oplog entries (leaving DB rows untouched).
    pub fn load_one_from_db(&self, context_id: ContextId) -> BlockStoreResult<bool> {
        use dashmap::mapref::entry::Entry;

        let db = self
            .db
            .as_ref()
            .ok_or(BlockStoreError::NoDatabaseConfigured)?;

        // Use entry() for atomicity — only proceed if the slot is vacant.
        let vacant = match self.documents.entry(context_id) {
            Entry::Occupied(_) => return Ok(false), // already loaded
            Entry::Vacant(v) => v,
        };

        let db_guard = db.lock();

        let doc = db_guard
            .get_document(context_id)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?;

        let Some(doc) = doc else {
            return Ok(false);
        };

        let principal_id = self.principal_id();
        if let Some(entry) = Self::load_entry_from_block_rows(&db_guard, &doc, principal_id)? {
            vacant.insert(entry);
            return Ok(true);
        }
        let replayed = Self::replay_document(&db_guard, context_id, principal_id)
            .inspect_err(|e| tracing::error!(document_id = %context_id.to_hex(), error = %e, "Refusing to load context"))?;
        vacant.insert(Self::hydrated_entry(&db_guard, &doc, replayed, principal_id)?);
        Ok(true)
    }

    // =========================================================================
    // History (oplog replay) — the `kj diff --from` substrate
    // =========================================================================

    /// The oplog sequence range this document can still be replayed over:
    /// `(oldest, head)`.
    ///
    /// `oldest` is the seq of the latest compaction snapshot (0 when there is
    /// none) — everything before it has been folded into the snapshot and is
    /// gone. `head` is the newest journalled seq. Both ends are inclusive and
    /// reconstructable; `oldest == head` means there is no history to diff yet.
    pub fn oplog_seq_range(&self, context_id: ContextId) -> BlockStoreResult<(i64, i64)> {
        let db = self
            .db
            .as_ref()
            .ok_or(BlockStoreError::NoDatabaseConfigured)?;
        let head = self
            .get(context_id)
            .map(|e| e.next_journal_seq.load(Ordering::SeqCst) as i64)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let oldest = db
            .lock()
            .load_latest_snapshot(context_id)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?
            .map(|s| s.seq)
            .unwrap_or(0);
        Ok((oldest, head))
    }

    /// Reconstruct one block's text at oplog sequence `seq` (without modifying the live document).
    /// Fails if history is compacted past `seq`, missing ops, past head, or block didn't exist.
    pub fn block_content_at_seq(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        seq: i64,
    ) -> BlockStoreResult<String> {
        let db = self
            .db
            .as_ref()
            .ok_or(BlockStoreError::NoDatabaseConfigured)?;
        let head = self
            .get(context_id)
            .map(|e| e.next_journal_seq.load(Ordering::SeqCst) as i64)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        if seq > head {
            return Err(BlockStoreError::Validation(format!(
                "seq {seq} is past document {}'s journal head ({head})",
                context_id.short()
            )));
        }
        let db_guard = db.lock();
        let principal_id = self.principal_id();

        let (mut replay, base_seq) = match db_guard
            .load_latest_snapshot(context_id)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?
        {
            Some(snap_row) if snap_row.seq > seq => {
                return Err(BlockStoreError::Validation(format!(
                    "history at seq {seq} for document {} has been compacted away \
                     (oldest reconstructable seq is {})",
                    context_id.short(),
                    snap_row.seq
                )));
            }
            Some(snap_row) => {
                let store_snapshot = codec::decode::<StoreSnapshot>(&snap_row.state)
                    .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
                let store = BlockDocument::from_snapshot(store_snapshot, principal_id)?;
                (store, snap_row.seq)
            }
            None => (BlockDocument::new(context_id, principal_id), 0),
        };

        // Reject a damaged or incomplete journal instead of labeling a
        // partial reconstruction as the requested version.
        let mut expected = base_seq + 1;
        for (entry_seq, payload_bytes) in db_guard
            .load_oplog_since(context_id, base_seq)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?
        {
            if entry_seq > seq {
                break;
            }
            if entry_seq != expected {
                return Err(BlockStoreError::Validation(format!(
                    "journal for document {} is missing seq {expected} (found {entry_seq}); \
                     seq {seq} cannot be reconstructed — a write may be in flight \
                     (retry), or the row was lost",
                    context_id.short()
                )));
            }
            expected += 1;
            let payload = codec::decode::<SyncPayload>(&payload_bytes)
                .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
            replay.apply_ops(payload)?;
        }
        if expected <= seq {
            return Err(BlockStoreError::Validation(format!(
                "journal for document {} ends at seq {} but seq {seq} was requested — \
                 a write may be in flight (retry), or the row was lost",
                context_id.short(),
                expected - 1
            )));
        }

        let snapshot = replay.get_block_snapshot(block_id).ok_or_else(|| {
            BlockStoreError::Validation(format!(
                "block {} did not exist in document {} at seq {seq}",
                block_id.to_key(), context_id.short()
            ))
        })?;
        if snapshot.status == Status::Draft {
            return Err(BlockStoreError::Validation(
                "draft text is unavailable through block history".into(),
            ));
        }
        Ok(snapshot.content)
    }

    /// Insert a drift block with an explicit author (`None` falls back to store principal).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_drift_block_as(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        content: impl Into<String>,
        source_context: ContextId,
        source_model: Option<String>,
        drift_kind: kaijutsu_types::DriftKind,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<BlockId> {
        self.insert_drift_block_inner(context_id, parent_id, after, content.into(), source_context,
            source_model, drift_kind, principal_id, false, false)
    }

    /// Accept an addressed drift sent by a character, and record its delivery
    /// before publishing the insert. Copied blocks and dead letters use the
    /// ordinary insert path and never become correspondence here.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_delivered_drift_as(
        &self,
        context_id: ContextId,
        after: Option<&BlockId>,
        content: impl Into<String>,
        source_context: ContextId,
        source_model: Option<String>,
        drift_kind: kaijutsu_types::DriftKind,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<BlockId> {
        self.insert_drift_block_inner(context_id, None, after, content.into(), source_context,
            source_model, drift_kind, Some(principal_id), false, is_drift_correspondence(drift_kind))
    }

    /// Insert a drift block held for review: `Pending` and excluded in the
    /// same accepted insert, so no reader sees it included first. A held
    /// drift reaches no model until [`Self::settle_held_drift`] releases it
    /// (`docs/character.md`, "The root console and its shell").
    #[allow(clippy::too_many_arguments)]
    pub fn insert_held_drift_block_as(
        &self,
        context_id: ContextId,
        after: Option<&BlockId>,
        content: impl Into<String>,
        source_context: ContextId,
        source_model: Option<String>,
        drift_kind: kaijutsu_types::DriftKind,
        principal_id: PrincipalId,
    ) -> BlockStoreResult<BlockId> {
        self.insert_drift_block_inner(context_id, None, after, content.into(), source_context,
            source_model, drift_kind, Some(principal_id), true, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_drift_block_inner(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        content: String,
        source_context: ContextId,
        source_model: Option<String>,
        drift_kind: kaijutsu_types::DriftKind,
        principal_id: Option<PrincipalId>,
        held: bool,
        record_delivery: bool,
    ) -> BlockStoreResult<BlockId> {
        let mut entry = self.get_mut(context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        self.accept_locked_recorded(context_id, &mut entry, None, |entry| {
            self.prepare_drift_insert(
                entry, context_id, parent_id, after, content, source_context, source_model,
                drift_kind, principal_id, held,
            )
        }, |db, &(block, delivery_seq)| {
            if record_delivery { db.record_drift_delivery(block, delivery_seq)?; }
            Ok(())
        }).map(|(block, _)| block)
    }

    /// Build one drift insert from the current document state without touching
    /// persistence or publication; callers supply the acceptance and any
    /// related records.
    #[allow(clippy::too_many_arguments)]
    fn prepare_drift_insert(
        &self,
        entry: &mut DocumentEntry,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        content: String,
        source_context: ContextId,
        source_model: Option<String>,
        drift_kind: kaijutsu_types::DriftKind,
        principal_id: Option<PrincipalId>,
        held: bool,
    ) -> BlockStoreResult<(SyncPayload, Vec<BlockFlow>, (BlockId, u64))> {
        let mut events = Vec::new();
        let after_id = after.cloned();
        let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
        entry.doc.set_principal_id(effective_agent);

        let block_id = entry.doc.insert_drift_block(
            parent_id,
            after,
            content,
            source_context,
            source_model,
            drift_kind,
        )?;
        if held {
            entry.doc.set_status(&block_id, Status::Pending)?;
            entry.doc.set_excluded(&block_id, true)?;
        }
        let snapshot = entry
            .doc
            .get_block_snapshot(&block_id)
            .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

        let ops = SyncPayload::from_new_block(snapshot.clone());
        entry.touch(effective_agent);
        let version = entry.version();

        events.push(BlockFlow::Inserted {
            context_id,
            block: Arc::new(snapshot),
            after_id,
            version,
            source: OpSource::Local,
        });

        Ok((ops, events, (block_id, entry.next_accepted_seq())))
    }

    /// Answer a held drift in one accepted change: a release makes it
    /// `Done` and included, a dismissal makes it `Done` and leaves it
    /// excluded. The two fields change together, so no reader sees a
    /// released drift still `Pending` or a dismissed one included. Refuses
    /// a block that is not a held drift.
    pub fn settle_held_drift(&self, context_id: ContextId, block_id: &BlockId, release: bool) -> BlockStoreResult<()> {
        let mut entry = self.get_mut(context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        self.accept_locked_recorded(context_id, &mut entry, None, |entry| {
            let Some(held) = entry.doc.get_block_snapshot(block_id).filter(|b| b.is_held_drift()) else {
                return Err(BlockStoreError::Validation(format!("block {} is not a held drift", block_id.to_key())));
            };
            let record_delivery = release && held.drift_kind.is_some_and(is_drift_correspondence);
            entry.doc.set_status(block_id, Status::Done)?;
            if release {
                entry.doc.set_excluded(block_id, false)?;
            }
            entry.touch(self.principal_id());
            let version = entry.version();
            let header = entry.doc.get_block_header(block_id).expect(
                "block must exist: the mutation against it just succeeded under this same guard",
            );
            let ops = SyncPayload::from_updated_header(header);
            let mut events = vec![BlockFlow::StatusChanged {
                context_id, block_id: *block_id, status: Status::Done, version, source: OpSource::Local,
            }];
            if release {
                events.push(BlockFlow::ExcludedChanged {
                    context_id, block_id: *block_id, excluded: false, version, source: OpSource::Local,
                });
            }
            Ok((ops, events, record_delivery.then(|| entry.next_accepted_seq())))
        }, |db, &delivery_seq| {
            // A dismissal without an ask would otherwise look like a manual
            // exclusion once the context is no longer a console.
            if !release { db.record_held_drift_dismissal(block_id)?; }
            if let Some(delivery_seq) = delivery_seq { db.record_drift_delivery(*block_id, delivery_seq)?; }
            Ok(())
        }).map(|_| ())
    }

    /// Validate content and attach/update Error child blocks.
    ///
    /// Called when a block's status transitions to Done and its content_type
    /// is Abc, Svg, or Diff. Runs the appropriate parser, compares results
    /// against existing Error children, and inserts/compacts to stay in sync.
    pub fn validate_content_and_attach_errors(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
    ) -> BlockStoreResult<()> {
        // Read the block snapshot
        let snap = {
            let entry = self
                .get(context_id)
                .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
            entry
                .doc
                .get_block_snapshot(block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?
        };

        let new_errors = match snap.content_type {
            ContentType::Abc => validate_abc(&snap.content),
            ContentType::Svg => validate_svg(&snap.content),
            ContentType::Diff => validate_diff(&snap.content),
            _ => return Ok(()),
        };

        // Get existing Error children of this block
        let existing_errors: Vec<BlockSnapshot> = {
            let entry = self
                .get(context_id)
                .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
            entry
                .doc
                .blocks_ordered()
                .into_iter()
                .filter(|b| b.kind == BlockKind::Error && b.parent_id == Some(*block_id))
                .collect()
        };

        // Dedup: compare new errors against existing by (code, line, message)
        let existing_keys: HashSet<(Option<&str>, u32, &str)> = existing_errors
            .iter()
            .filter_map(|b| {
                b.error.as_ref().map(|e| {
                    let line = e.span.as_ref().map(|s| s.line).unwrap_or(0);
                    (e.code.as_deref(), line, b.content.as_str())
                })
            })
            .collect();

        let new_keys: HashSet<(Option<&str>, u32, &str)> = new_errors
            .iter()
            .map(|(payload, summary)| {
                let line = payload.span.as_ref().map(|s| s.line).unwrap_or(0);
                (payload.code.as_deref(), line, summary.as_str())
            })
            .collect();

        // Delete stale errors (present in existing, absent in new)
        for existing in &existing_errors {
            if let Some(ref e) = existing.error {
                let line = e.span.as_ref().map(|s| s.line).unwrap_or(0);
                let key = (e.code.as_deref(), line, existing.content.as_str());
                if !new_keys.contains(&key) {
                    self.delete_block(context_id, &existing.id)?;
                }
            }
        }

        // Insert new errors (present in new, absent in existing)
        for (payload, summary) in &new_errors {
            let line = payload.span.as_ref().map(|s| s.line).unwrap_or(0);
            let key = (payload.code.as_deref(), line, summary.as_str());
            if !existing_keys.contains(&key) {
                self.insert_error_block_as(
                    context_id,
                    block_id,
                    payload,
                    summary.clone(),
                    Some(PrincipalId::system()),
                )?;
            }
        }

        Ok(())
    }

    /// Insert a notification block (broker-emitted tool/log event).
    ///
    /// Wraps `BlockDocument::insert_notification_block()` with FlowBus
    /// emission and journaling. `parent_id` is typically
    /// `None` (root-level notification tied to the context) but may point at
    /// a specific block when the notification is about that block.
    pub fn insert_notification_block_as(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        payload: &kaijutsu_types::NotificationPayload,
        summary: impl Into<String>,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let after_id = parent_id.copied();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);

            let block_id =
                entry
                    .doc
                    .insert_notification_block(parent_id, None, payload, summary)?;
            let snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            let ops = SyncPayload::from_new_block(snapshot.clone());
            entry.touch(effective_agent);
            let version = entry.version();

            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Insert a resource block (MCP resource read-through or subscription update).
    pub fn insert_resource_block_as(
        &self,
        context_id: ContextId,
        parent_id: Option<&BlockId>,
        payload: &kaijutsu_types::ResourcePayload,
        summary: impl Into<String>,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let after_id = parent_id.copied();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);

            let block_id =
                entry
                    .doc
                    .insert_resource_block(parent_id, None, payload, summary)?;
            let snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            let ops = SyncPayload::from_new_block(snapshot.clone());
            entry.touch(effective_agent);
            let version = entry.version();

            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id,
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Insert an error block attached to a parent.
    ///
    /// Wraps `BlockDocument::insert_error_block()` with FlowBus emission
    /// and journaling.
    pub fn insert_error_block_as(
        &self,
        context_id: ContextId,
        parent_id: &BlockId,
        payload: &kaijutsu_types::ErrorPayload,
        summary: impl Into<String>,
        principal_id: Option<PrincipalId>,
    ) -> BlockStoreResult<BlockId> {
        self.accept(context_id, |entry| {
            let mut events = Vec::new();
            let effective_agent = principal_id.unwrap_or_else(|| self.principal_id());
            entry.doc.set_principal_id(effective_agent);

            let block_id =
                entry
                    .doc
                    .insert_error_block(parent_id, Some(parent_id), payload, summary)?;
            let snapshot = entry
                .doc
                .get_block_snapshot(&block_id)
                .ok_or(BlockStoreError::BlockNotFoundAfterInsert)?;

            let ops = SyncPayload::from_new_block(snapshot.clone());
            entry.touch(effective_agent);
            let version = entry.version();

            events.push(BlockFlow::Inserted {
                context_id,
                block: Arc::new(snapshot),
                after_id: Some(*parent_id),
                version,
                source: OpSource::Local,
            });

            Ok((ops, events, block_id))
        })
    }

    /// Close orphaned writers after execution and approval recovery at startup.
    /// Scans only documents with open (`running`/`waiting`) blocks via
    /// `idx_blocks_open` when block rows are available, lazy-loading each
    /// affected document instead of loading every document at boot.
    pub fn abandon_running_blocks_on_restart(&self, reason: &str) -> BlockStoreResult<usize> {
        let targets = if let Some(db) = self.db.as_ref() {
            let db_guard = db.lock();
            if db_guard.block_rows_available().unwrap_or(false) {
                let mut ids = db_guard
                    .documents_with_open_blocks()
                    .map_err(|e| BlockStoreError::Db(e.to_string()))?;
                for id in self.list_ids() {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                ids
            } else {
                self.list_ids()
            }
        } else {
            self.list_ids()
        };
        targets.into_iter().try_fold(0, |count, context| {
            self.ensure_loaded(context)?;
            if !self.is_loaded(context) {
                return Ok(count);
            }
            self.abandon_open_blocks(context, reason).map(|closed| count + closed)
        })
    }

    /// Close Running/Waiting blocks whose writers cannot reach this document:
    /// at startup, or in a fork's copied history. Preserve recorded output and
    /// append the reason to tool stderr. One Error child names all closed blocks.
    /// Selection, statuses, stderr and that explanation share one acceptance.
    pub fn abandon_open_blocks(&self, context_id: ContextId, reason: &str) -> BlockStoreResult<usize> {
        let mut entry = self.get_mut(context_id).ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let open: Vec<_> = entry.doc.blocks_ordered().into_iter()
            .filter(|block| matches!(block.status, Status::Running | Status::Waiting)).collect();
        let Some(last) = open.last() else { return Ok(0); };
        self.accept_locked(context_id, &mut entry, |entry| {
            let author = self.principal_id();
            entry.doc.set_principal_id(author);
            let mut changed = Vec::new();
            for block in &open {
                if block.kind == BlockKind::ToolResult {
                    let mut stderr = block.stderr.clone().unwrap_or_default();
                    if !stderr.is_empty() && !stderr.ends_with('\n') { stderr.push('\n'); }
                    stderr.push_str(reason);
                    entry.doc.set_stderr(&block.id, Some(stderr))?;
                    entry.doc.set_tool_result_state(&block.id, Status::Error, true)?;
                } else {
                    entry.doc.set_status(&block.id, Status::Error)?;
                }
                changed.push(entry.doc.get_block_snapshot(&block.id).expect("selected block remains under this guard"));
            }
            let names = open.iter().map(describe_swept_block).collect::<Vec<_>>().join(", ");
            let content = format!("{reason} — {} block(s) left open: {names}", open.len());
            let error = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Kernel,
                severity: kaijutsu_types::ErrorSeverity::Fatal,
                code: Some("kernel.interrupted_writer".into()),
                detail: Some(content.clone()), span: None, source_kind: Some(last.kind),
            };
            let id = entry.doc.insert_error_block(&last.id, Some(&last.id), &error, content)?;
            let explanation = entry.doc.get_block_snapshot(&id).expect("inserted explanation exists");
            entry.touch(author);
            let version = entry.version();
            let mut events = Vec::new();
            for block in &changed {
                if block.kind == BlockKind::ToolResult {
                    events.push(BlockFlow::MetadataChanged { context_id, block_id: block.id,
                        metadata: block.metadata(), version, source: OpSource::Local });
                }
                events.push(BlockFlow::StatusChanged { context_id, block_id: block.id,
                    status: Status::Error, version, source: OpSource::Local });
            }
            events.push(BlockFlow::Inserted { context_id, block: Arc::new(explanation.clone()),
                after_id: Some(last.id), version, source: OpSource::Local });
            let mut payload = SyncPayload::from_new_block(explanation);
            payload.updated_snapshots = changed;
            Ok((payload, events, open.len()))
        })
    }

}

/// `shell (#586)` for a tool call, `tool_result (#587)` / `text (#12)` for
/// the rest — how the restart sweep's summary names each block it failed.
fn describe_swept_block(snap: &BlockSnapshot) -> String {
    let name = match (snap.kind, snap.tool_name.as_deref()) {
        (BlockKind::ToolCall, Some(tool)) if !tool.is_empty() => tool.to_string(),
        (kind, _) => format!("{kind:?}").to_lowercase(),
    };
    format!("{name} (#{})", snap.id.seq)
}

/// Derive a context's *live* status from its block statuses in timeline order
/// (as returned by `block_snapshots`, i.e. `blocks_ordered`):
///
/// - any block `Running` → `Running` (the context is actively working);
/// - else the tail block `Error` → `Error` (its most recent turn failed);
/// - else the tail block `Waiting` → `Waiting` (its most recent move stopped
///   on a question nobody has answered);
/// - else `Pending` (idle — no rim in the time well).
///
/// Non-sticky by construction: a new turn appends a `Running` block, so a past
/// error is superseded the moment work resumes. Pure over the ordered statuses
/// so it is unit-testable without a block store.
///
/// Shared single-context reducer: `BlockStore::live_status` /
/// `recompute_live_status` (this crate) and the `listContexts` poll site
/// (`kaijutsu-server`, which re-exports this fn) both call the same logic —
/// there is exactly one place this derivation is written.
pub fn derive_context_live_status(statuses_in_order: &[Status]) -> Status {
    if statuses_in_order.contains(&Status::Running) {
        Status::Running
    // Skip trailing compose drafts so an unfinished draft doesn't mask a failed/waiting turn.
    } else {
        // Tail-check Waiting alongside Error so it clears once a new turn begins.
        match statuses_in_order
            .iter()
            .rev()
            .find(|s| **s != Status::Draft)
        {
            Some(Status::Error) => Status::Error,
            Some(Status::Waiting) => Status::Waiting,
            _ => Status::Pending,
        }
    }
}

fn is_drift_correspondence(kind: kaijutsu_types::DriftKind) -> bool {
    matches!(kind, kaijutsu_types::DriftKind::Push | kaijutsu_types::DriftKind::Distill)
}

/// Snapshots for specific block IDs, in the order asked for; unknown IDs are
/// skipped. Takes the document so a caller holding one guard can answer a query
/// and read the version without releasing it.
fn snapshots_by_ids(doc: &BlockDocument, ids: &[BlockId]) -> Vec<BlockSnapshot> {
    let mut result = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(snap) = doc.get_block_snapshot(id) {
            result.push(snap);
        }
    }
    result
}

/// Snapshots matching a filter, in document order.
///
/// If `filter.parent_id` is set, only descendants (up to `max_depth`) are
/// considered. Otherwise iterates all blocks in order, applying the predicate.
fn snapshots_by_filter(doc: &BlockDocument, filter: &BlockFilter) -> Vec<BlockSnapshot> {
    // If parent_id is set, compute descendant set via BFS
    let descendant_ids = filter
        .parent_id
        .as_ref()
        .map(|root_id| compute_descendants(doc, root_id, filter.max_depth));

    let mut result = Vec::new();
    let limit = if filter.limit > 0 {
        filter.limit as usize
    } else {
        usize::MAX
    };

    for block in doc.blocks_ordered() {
        // If we have a descendant set, check membership
        if let Some(ref descendants) = descendant_ids
            && !descendants.contains(&block.id)
        {
            continue;
        }

        if filter.matches(&block) {
            result.push(block);
            if result.len() >= limit {
                break;
            }
        }
    }

    result
}

/// How a text mutation changed a block's text, classified while the mutation lock is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextChange {
    /// The after-text starts with the before-text; the feed ships the suffix.
    Appended,
    /// Anything else; the feed ships the whole after-text.
    Replaced,
}

/// Classify a text edit by its coordinates against `len_before` (`Appended` iff `delete == 0 && pos == len_before`).
/// Conservative: verbatim delete+reinsert classifies as `Replaced` (safe over bandwidth).
pub(crate) fn classify_text_edit(len_before: usize, pos: usize, delete: usize) -> TextChange {
    if delete == 0 && pos == len_before {
        TextChange::Appended
    } else {
        TextChange::Replaced
    }
}

/// Validate ABC notation content, returning ErrorPayloads for each diagnostic.
fn validate_abc(content: &str) -> Vec<(kaijutsu_types::ErrorPayload, String)> {
    let result = kaijutsu_abc::parse(content);
    result
        .feedback
        .into_iter()
        .filter(|f| {
            matches!(
                f.level,
                kaijutsu_abc::feedback::FeedbackLevel::Error
                    | kaijutsu_abc::feedback::FeedbackLevel::Warning
            )
        })
        .map(|f| {
            let severity = match f.level {
                kaijutsu_abc::feedback::FeedbackLevel::Error => {
                    kaijutsu_types::ErrorSeverity::Error
                }
                _ => kaijutsu_types::ErrorSeverity::Warning,
            };
            let summary = if let Some(ref suggestion) = f.suggestion {
                format!("{} (hint: {})", f.message, suggestion)
            } else {
                f.message.clone()
            };
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Parse,
                severity,
                code: None,
                detail: Some(f.message),
                span: Some(kaijutsu_types::ErrorSpan {
                    line: f.line as u32,
                    column: f.column as u32,
                    length: f
                        .span
                        .map(|(start, end)| (end - start) as u32)
                        .unwrap_or(0),
                }),
                source_kind: Some(BlockKind::Text),
            };
            (payload, summary)
        })
        .collect()
}

/// Validate SVG content via usvg, returning ErrorPayloads on failure.
fn validate_svg(content: &str) -> Vec<(kaijutsu_types::ErrorPayload, String)> {
    // Wrap in catch_unwind to prevent parser panics from killing the kernel
    let result = std::panic::catch_unwind(|| {
        usvg::Tree::from_str(content, &usvg::Options::default())
    });
    match result {
        Ok(Ok(_)) => vec![],
        Ok(Err(e)) => {
            let summary = format!("SVG parse error: {}", e);
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Parse,
                severity: kaijutsu_types::ErrorSeverity::Error,
                code: None,
                detail: Some(e.to_string()),
                span: None,
                source_kind: Some(BlockKind::Text),
            };
            vec![(payload, summary)]
        }
        Err(_panic) => {
            let summary = "SVG validator panicked (malformed input)".to_string();
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Kernel,
                severity: kaijutsu_types::ErrorSeverity::Fatal,
                code: Some("svg.validator_panic".into()),
                detail: Some("usvg::Tree::from_str panicked — the SVG content is likely severely malformed".into()),
                span: None,
                source_kind: Some(BlockKind::Text),
            };
            vec![(payload, summary)]
        }
    }
}

/// Validate unified-diff content via `kaijutsu_diff::parse` (fail-fast: at most one error).
fn validate_diff(content: &str) -> Vec<(kaijutsu_types::ErrorPayload, String)> {
    let Err(e) = kaijutsu_diff::parse(content) else {
        return vec![];
    };
    let summary = format!("Diff parse error: {e}");
    let payload = kaijutsu_types::ErrorPayload {
        category: kaijutsu_types::ErrorCategory::Parse,
        severity: kaijutsu_types::ErrorSeverity::Error,
        code: Some(format!("diff.{}", e.variant_name())),
        detail: Some(e.to_string()),
        // `DiffError::line` is 1-based in the *normalized* text (CRLF and bare
        // CR both become LF on ingest), which is the position the app's model
        // holds too. Column is not tracked — a diff rejection is about a whole
        // line's shape, never a character within it.
        span: e.line().map(|line| kaijutsu_types::ErrorSpan {
            line: line as u32,
            column: 0,
            length: 0,
        }),
        source_kind: Some(BlockKind::Text),
    };
    vec![(payload, summary)]
}

fn compute_descendants(
    doc: &BlockDocument,
    root_id: &BlockId,
    max_depth: u32,
) -> HashSet<BlockId> {
    let mut result = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back((*root_id, 0u32));
    result.insert(*root_id);

    while let Some((current, depth)) = queue.pop_front() {
        if max_depth > 0 && depth >= max_depth {
            continue;
        }
        for child_id in doc.get_children(&current) {
            if result.insert(child_id) {
                queue.push_back((child_id, depth + 1));
            }
        }
    }
    result
}

impl Default for BlockStore {
    fn default() -> Self {
        Self::new(PrincipalId::system())
    }
}

/// Thread-safe handle to a BlockStore.
/// With DashMap, the store itself doesn't need RwLock.
pub type SharedBlockStore = Arc<BlockStore>;

/// Create a new shared block store.
pub fn shared_block_store(principal_id: PrincipalId) -> SharedBlockStore {
    Arc::new(BlockStore::new(principal_id))
}

/// Create a shared block store with database persistence.
pub fn shared_block_store_with_db(
    db: DbHandle,
        default_workspace_id: WorkspaceId,
    principal_id: PrincipalId,
) -> SharedBlockStore {
    Arc::new(BlockStore::with_db(
        db,
                default_workspace_id,
        principal_id,
    ))
}

mod actor_delivery;
mod actor_reminders;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_validation_accepts_a_document_and_refuses_a_broken_one() {
        let good = r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>"#;
        assert!(validate_svg(good).is_empty(), "{:?}", validate_svg(good));
        let errors = validate_svg(r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect"#);
        assert_eq!(errors.len(), 1, "{errors:?}");
    }

    fn test_agent() -> PrincipalId {
        PrincipalId::new()
    }

    #[test]
    fn with_blocks_after_visits_tail_in_order_and_stops() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut ids = Vec::new();
        for text in ["a", "b", "c", "d"] {
            let after = ids.last().copied();
            ids.push(
                store
                    .insert_block(ctx, None, after.as_ref(), Role::User, BlockKind::Text, text,
                        Status::Done, ContentType::Plain)
                    .unwrap(),
            );
        }
        let mut seen = Vec::new();
        store.with_blocks_after(ctx, &ids[0], |b| { seen.push(b.content.clone()); true }).unwrap();
        assert_eq!(seen, ["b", "c", "d"]);

        let mut seen = Vec::new();
        store.with_blocks_after(ctx, &ids[0], |b| { seen.push(b.content.clone()); b.content != "c" }).unwrap();
        assert_eq!(seen, ["b", "c"], "false stops the visit");

        let mut calls = 0;
        store.with_blocks_after(ctx, &BlockId::new(ctx, PrincipalId::new(), 999), |_| { calls += 1; true }).unwrap();
        assert_eq!(calls, 0, "unknown anchor visits nothing");
        assert!(store.with_blocks_after(ContextId::new(), &ids[0], |_| true).is_err());
    }

    // Incremental live_status cache tests

    #[test]
    fn live_status_defaults_to_pending_for_unknown_context() {
        let store = BlockStore::new(test_agent());
        let missing = ContextId::new();
        assert_eq!(store.live_status(missing), Status::Pending);
    }

    #[test]
    fn live_status_running_after_insert_running_block() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        // This test never calls block_snapshots itself — live_status must be
        // correct off the cache alone, bumped as a side effect of insert_block.
        store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "working...",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        assert_eq!(store.live_status(ctx), Status::Running);
    }

    #[test]
    fn live_status_done_reverts_running_block_to_pending() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "working...",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        assert_eq!(store.live_status(ctx), Status::Running);

        store.set_status(ctx, &block_id, Status::Done).unwrap();
        assert_eq!(
            store.live_status(ctx),
            Status::Pending,
            "the only Running block finishing must revert live_status to Pending"
        );
    }

    #[test]
    fn live_status_error_on_last_block() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let first = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text, "ok",
                Status::Done, ContentType::Plain,
            )
            .unwrap();
        let last = store
            .insert_block(
                ctx, None, Some(&first), Role::Model, BlockKind::Text, "boom",
                Status::Running, ContentType::Plain,
            )
            .unwrap();
        assert_eq!(store.live_status(ctx), Status::Running);

        store.set_status(ctx, &last, Status::Error).unwrap();
        assert_eq!(
            store.live_status(ctx),
            Status::Error,
            "Error on the tail (last) block must surface as live_status Error"
        );
    }

    /// silently default to `Pending` for everything.
    #[test]
    fn live_status_cold_cache_after_boot_is_correct_not_pending_default() {
        use crate::kernel_db::KernelDb;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cold_cache.db");
        let creator = PrincipalId::system();

        let ctx = {
            let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(&db_path).unwrap()));
            let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();
            let store1 = BlockStore::with_db(db.clone(), ws_id, creator);
            let ctx = ContextId::new();
            store1
                .create_document(ctx, DocumentKind::Conversation, None)
                .unwrap();
            store1
                .insert_block(
                    ctx, None, None, Role::Model, BlockKind::Text, "still going",
                    Status::Running, ContentType::Plain,
                )
                .unwrap();
            assert_eq!(store1.live_status(ctx), Status::Running);
            // Drop store1 + db (unclean, simulating a kernel restart) before
            // ever touching store2's cache.
            ctx
        };

        // "Boot": a brand-new BlockStore, fresh (empty) live_status DashMap,
        // backed by the same on-disk DB.
        let db2 = Arc::new(parking_lot::Mutex::new(KernelDb::open(&db_path).unwrap()));
        let ws_id2 = db2.lock().get_or_create_default_workspace(creator).unwrap();
        let store2 = BlockStore::with_db(db2, ws_id2, creator);
        store2.load_from_db().expect("load_from_db");

        // First read after boot, no mutation yet — must lazily compute the
        // correct answer (Running), not a stale/default Pending.
        assert_eq!(
            store2.live_status(ctx),
            Status::Running,
            "cold cache must lazily populate the correct status on first read"
        );
    }

    #[test]
    fn test_version_errors_on_missing_context() {
        // Regression for silent-0 acks: BlockStore::version must surface an
        // error for a missing context, not collapse to 0 the way the old
        // `get(ctx).map(|e| e.version()).unwrap_or(0)` pattern did.
        let store = BlockStore::new(test_agent());
        let missing = ContextId::new();
        match store.version(missing) {
            Err(BlockStoreError::DocumentNotFound(id)) => assert_eq!(id, missing),
            other => panic!("expected DocumentNotFound, got {:?}", other),
        }
    }

    #[test]
    fn test_version_monotonic_across_mutations() {
        // After creation, version starts at a baseline; each block insert
        // bumps it. Used by RPC acks so clients can track sync state.
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let v0 = store.version(ctx).unwrap();
        store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "first",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let v1 = store.version(ctx).unwrap();
        assert!(v1 > v0, "version should advance after insert (v0={}, v1={})", v0, v1);
        store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "second",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let v2 = store.version(ctx).unwrap();
        assert!(v2 > v1, "version should advance again (v1={}, v2={})", v1, v2);
    }

    #[test]
    fn reserve_block_id_and_max_tick_passthrough() {
        // Kernel passthrough for the materialization path (design §3, §4):
        // reserve_block_id claims a fresh seq under an explicit principal (the
        // player, or beat() for fallbacks), and max_tick reports the high-water
        // tick over live blocks so arm can seed the playhead.
        use kaijutsu_types::Tick;

        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        // A foreign principal (e.g. a player on a chair) — reserve claims and
        // advances its own lane, independent of the store principal.
        let player = PrincipalId::new();
        let first = store.reserve_block_id(ctx, player).unwrap();
        assert_eq!(first.seq, 0);
        assert_eq!(first.principal_id, player);
        let second = store.reserve_block_id(ctx, player).unwrap();
        assert_eq!(second.seq, 1, "second reserve mints +1 even without an insert");

        // Missing document is a loud error, not a silent default.
        let missing = ContextId::new();
        match store.reserve_block_id(missing, player) {
            Err(BlockStoreError::DocumentNotFound(id)) => assert_eq!(id, missing),
            other => panic!("expected DocumentNotFound, got {:?}", other),
        }

        // max_tick: empty doc → None.
        assert_eq!(store.max_tick(ctx).unwrap(), None);

        // Insert blocks carrying ticks; max_tick reports the high-water.
        for t in [0i64, 3, 1] {
            let snap = kaijutsu_types::BlockSnapshotBuilder::new(
                BlockId::new(ctx, player, store.reserve_block_id(ctx, player).unwrap().seq),
                BlockKind::Text,
            )
            .tick(Tick::new(t))
            .order_key(format!("V{:0>11}AAAA", t))
            .content("c")
            .build();
            store
                .insert_from_snapshot_as(ctx, snap, None, Some(player))
                .unwrap();
        }
        assert_eq!(store.max_tick(ctx).unwrap(), Some(Tick::new(3)), "max_tick is the live high-water");
    }

    #[test]
    fn test_move_block_reorders_and_emits_flow() {
        // Move primitive at the kernel block-store layer (M2-B1):
        // `BlockDocument` already implements `move_block`; verify the wrapper
        // updates ordering, bumps the version, and journals an op.
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let a = store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "A",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let b = store
            .insert_block(
                ctx,
                None,
                Some(&a),
                Role::User,
                BlockKind::Text,
                "B",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let c = store
            .insert_block(
                ctx,
                None,
                Some(&b),
                Role::User,
                BlockKind::Text,
                "C",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let v_before = store.version(ctx).unwrap();
        // Move c to the front (no `after` → beginning of the doc).
        store.move_block(ctx, &c, None).unwrap();
        let v_after = store.version(ctx).unwrap();
        assert!(v_after > v_before, "version should advance after move");

        let order: Vec<_> = store
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(
            order,
            vec![c, a, b],
            "moved block should appear at the beginning"
        );
    }

    #[test]
    fn test_block_store_basic_ops() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::File, Some("rust".into()))
            .unwrap();

        // Insert a text block using new API
        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello world",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        assert_eq!(store.get_content(ctx).unwrap(), "hello world");

        // Append to the block
        store.append_text(ctx, &block_id, "!").unwrap();
        assert_eq!(store.get_content(ctx).unwrap(), "hello world!");

        // Edit the block
        store.edit_text(ctx, &block_id, 6, "rust ", 0).unwrap();
        assert_eq!(store.get_content(ctx).unwrap(), "hello rust world!");
    }

    #[test]
    fn test_block_store_multiple_blocks() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        // Insert thinking block
        let thinking_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Thinking,
                "Let me think...",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Insert text block after thinking (as child of root, after thinking in order)
        let text_id = store
            .insert_block(
                ctx,
                None,
                Some(&thinking_id),
                Role::Model,
                BlockKind::Text,
                "Here's my answer",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Should have both blocks
        let content = store.get_content(ctx).unwrap();
        assert!(content.contains("Let me think..."));
        assert!(content.contains("Here's my answer"));

        // Collapse thinking
        store.set_collapsed(ctx, &thinking_id, true).unwrap();

        // Delete text block
        store.delete_block(ctx, &text_id).unwrap();
        let content = store.get_content(ctx).unwrap();
        assert!(content.contains("Let me think..."));
        assert!(!content.contains("Here's my answer"));
    }

    #[test]
    fn test_block_store_crud() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::File, Some("rust".into()))
            .unwrap();

        store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "fn main() {}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        assert_eq!(store.get_content(ctx).unwrap(), "fn main() {}");

        store.delete_document(ctx).unwrap();
        assert!(store.get(ctx).is_none());
    }

    /// A mutation of a deleted block is refused before it changes the
    /// document, so the context stays usable and re-deleting journals nothing.
    #[test]
    fn mutating_a_deleted_block_is_refused_and_the_context_stays_usable() {
        use crate::blocks::BlockDocumentError;
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let id = store
            .insert_block(ctx, None, None, Role::User, BlockKind::Text, "gone", Status::Done, ContentType::Plain)
            .unwrap();
        store.delete_block(ctx, &id).unwrap();
        let version = store.version(ctx).unwrap();

        let refused = |name: &str, result: BlockStoreResult<()>| {
            assert!(
                matches!(result, Err(BlockStoreError::Block(BlockDocumentError::BlockNotFound(b))) if b == id),
                "{name} on a deleted block must be refused, got {result:?}"
            );
        };
        refused("set_excluded", store.set_excluded(ctx, &id, true));
        refused("set_ephemeral", store.set_ephemeral(ctx, &id, true));
        refused("set_content_type", store.set_content_type(ctx, &id, ContentType::Markdown));
        refused("set_exit_code", store.set_exit_code(ctx, &id, Some(1)));
        refused("delete_block", store.delete_block(ctx, &id));

        assert_eq!(store.version(ctx).unwrap(), version, "a refused mutation must not bump the version");
        assert!(store.get(ctx).is_some(), "the context must stay usable");
    }

    #[test]
    fn test_list_ids_by_kind() {
        let store = BlockStore::new(test_agent());
        let conv1 = ContextId::new();
        let conv2 = ContextId::new();
        let source = ContextId::new();
        let config = ContextId::new();

        store
            .create_document(conv1, DocumentKind::Conversation, None)
            .unwrap();
        store
            .create_document(conv2, DocumentKind::Conversation, None)
            .unwrap();
        store
            .create_document(source, DocumentKind::File, Some("rust".into()))
            .unwrap();
        store
            .create_document(config, DocumentKind::File, None)
            .unwrap();

        assert_eq!(store.list_ids().len(), 4);

        let convs = store.list_ids_by_kind(DocumentKind::Conversation);
        assert_eq!(convs.len(), 2);
        assert!(convs.contains(&conv1));
        assert!(convs.contains(&conv2));

        // A rust source file and a config file are both `File` — the
        // `language` field carries the difference, so the filter returns both.
        let files = store.list_ids_by_kind(DocumentKind::File);
        assert_eq!(files.len(), 2);
        assert!(files.contains(&source));
        assert!(files.contains(&config));

        assert!(store.list_ids_by_kind(DocumentKind::Symlink).is_empty());
    }

    #[test]
    fn test_block_snapshots() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let thinking_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Thinking,
                "thinking...",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        store
            .insert_block(
                ctx,
                None,
                Some(&thinking_id),
                Role::Model,
                BlockKind::Text,
                "response",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let snapshots = store.block_snapshots(ctx).unwrap();
        assert_eq!(snapshots.len(), 2);

        // Check snapshot types using new flat struct
        let mut has_thinking = false;
        let mut has_text = false;

        for snapshot in &snapshots {
            match snapshot.kind {
                BlockKind::Thinking => {
                    assert_eq!(snapshot.content, "thinking...");
                    has_thinking = true;
                }
                BlockKind::Text => {
                    assert_eq!(snapshot.content, "response");
                    has_text = true;
                }
                _ => {}
            }
        }

        assert!(has_thinking, "Expected a thinking block");
        assert!(has_text, "Expected a text block");
    }

    #[test]
    fn test_set_status() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::ToolCall,
                "{}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Set status to Running
        store.set_status(ctx, &block_id, Status::Running).unwrap();

        let snapshots = store.block_snapshots(ctx).unwrap();
        assert_eq!(snapshots[0].status, Status::Running);

        // Set status to Done
        store.set_status(ctx, &block_id, Status::Done).unwrap();

        let snapshots = store.block_snapshots(ctx).unwrap();
        assert_eq!(snapshots[0].status, Status::Done);
    }

    // SyncPayload sync tests

    use crate::flows::{BlockFlow, FlowBus, SharedBlockFlowBus};
    use std::sync::Arc;

    /// Helper to create a BlockStore with FlowBus for testing.
    /// A tool result anchored after its call stays after it when input
    /// already sits at the log tail: the running turn wrote the call between
    /// its anchor and that input. Principals are fresh each round because
    /// order-key ties fall back to principal-major `BlockId` order.
    #[test]
    fn a_result_stays_after_its_call_when_input_holds_the_tail() {
        for round in 0..200 {
            let (store, _bus) = store_with_flows();
            let ctx = ContextId::new();
            store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let (player, performer) = (PrincipalId::new(), PrincipalId::new());
            let text = |after: Option<&BlockId>, body: &str| store.insert_block_as(ctx, None, after,
                Role::User, BlockKind::Text, body, Status::Done, ContentType::Plain, Some(player)).unwrap();
            let answer = text(None, "answer");
            let go = text(Some(&answer), "go");
            let _note = text(store.last_block_id(ctx).as_ref(), "a note");
            let call = store.insert_tool_call_as(ctx, None, Some(&go), "tool", serde_json::json!({}),
                None, Some(performer), Some("call".into()), None).unwrap();
            let result = store.insert_tool_result_as(ctx, &call, Some(&call), "", Status::Running,
                None, None, Some(PrincipalId::system()), Some("call".into())).unwrap();
            let order: Vec<_> = store.block_snapshots(ctx).unwrap().iter().map(|b| b.id).collect();
            let at = |id: &BlockId| order.iter().position(|o| o == id).unwrap();
            assert!(at(&go) < at(&call) && at(&call) < at(&result),
                "round {round}: {:?}", store.block_snapshots(ctx).unwrap().iter()
                    .map(|b| (b.content.clone(), b.order_key.clone())).collect::<Vec<_>>());
        }
    }

    fn store_with_flows() -> (BlockStore, SharedBlockFlowBus) {
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let store = BlockStore::with_flows(test_agent(), bus.clone());
        (store, bus)
    }

    /// A store that journals to a real `KernelDb`, plus its FlowBus and the
    /// `KernelDb` handle. Replay tests need the DB — flow events carry no
    /// operation bytes, so the durable oplog is the only place a journaled
    /// `SyncPayload` can be read back.
    ///
    /// The returned `TempDir` owns the database file; drop it last.
    #[allow(clippy::type_complexity)]
    fn store_with_db_and_flows() -> (
        BlockStore,
        SharedBlockFlowBus,
        Arc<parking_lot::Mutex<KernelDb>>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("journal.db");
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(&db_path).unwrap()));
        let creator = PrincipalId::system();
        let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let store = BlockStore::with_db_and_flows(db.clone(), ws_id, creator, bus.clone());
        (store, bus, db, dir)
    }

    /// Replay every journaled payload for `ctx` into a fresh document, the
    /// same primitive `load_from_db` uses. Returns the replayed document.
    fn replay_journal(db: &Arc<parking_lot::Mutex<KernelDb>>, ctx: ContextId) -> BlockDocument {
        let guard = db.lock();
        let (mut client, base_seq) = match guard.load_latest_snapshot(ctx).unwrap() {
            Some(row) => (BlockDocument::from_snapshot(codec::decode(&row.state).unwrap(), PrincipalId::new()).unwrap(), row.seq),
            None => (BlockDocument::new(ctx, PrincipalId::new()), 0),
        };
        let oplog = guard.load_oplog_since(ctx, base_seq).unwrap();
        for (seq, payload_bytes) in &oplog {
            let payload: SyncPayload =
                codec::decode(payload_bytes).unwrap_or_else(|e| panic!("decode oplog {seq}: {e}"));
            client
                .apply_ops(payload)
                .unwrap_or_else(|e| panic!("replay oplog {seq}: {e}"));
        }
        client
    }

    /// One journaled mutation: the block it works on, the call, the oplog
    /// rows it adds, and what its effect looks like on a replayed document.
    struct Journaled {
        name: &'static str,
        setup: fn(&BlockStore, ContextId) -> BlockId,
        mutate: fn(&BlockStore, ContextId, BlockId) -> BlockId,
        rows: usize,
        check: fn(&BlockSnapshot),
    }

    fn put(store: &BlockStore, ctx: ContextId, role: Role, kind: BlockKind, text: &str) -> BlockId {
        let after = store.block_snapshots(ctx).unwrap().last().map(|b| b.id);
        store
            .insert_block(ctx, None, after.as_ref(), role, kind, text, Status::Done, ContentType::Plain)
            .unwrap()
    }

    const SENT: &str = r#"{"stdout":"hi\n","exit_code":0}"#;
    const ENVELOPE: &str = r#"{"stdout":"","status":"done","exit_code":0}"#;

    fn running_result(store: &BlockStore, ctx: ContextId) -> BlockId {
        let call = store.insert_tool_call_as(ctx, None, None, "shell", serde_json::json!({}),
            None, Some(PrincipalId::new()), Some("sent-1".into()), None).unwrap();
        store.insert_tool_result_as(ctx, &call, Some(&call), "", Status::Running,
            None, None, Some(PrincipalId::system()), Some("sent-1".into())).unwrap()
    }

    fn settle(store: &BlockStore, ctx: ContextId, result: BlockId, content: &str, record: ModelRecord<'_>) {
        let call = store.get_block_snapshot(ctx, &result).unwrap().unwrap().parent_id.unwrap();
        store.settle_tool_result_as(ctx, &call, &result, content, record, Status::Done, false,
            PrincipalId::system(), None, None).unwrap();
    }

    fn provenance() -> kaijutsu_types::ProvenanceTag {
        kaijutsu_types::ProvenanceTag { transform: "ansi-strip".to_string(), version: 2 }
    }

    fn span() -> kaijutsu_types::StyleSpan {
        kaijutsu_types::StyleSpan {
            start: 0,
            end: 6,
            fg: Some(kaijutsu_types::StyleColor::Rgb(0x12, 0x34, 0x56)),
            bg: None,
            attrs: kaijutsu_types::StyleAttrs::ITALIC,
        }
    }

    #[test]
    fn every_journaled_mutation_survives_oplog_replay() {
        use kaijutsu_types::{OutputData, OutputNode};

        let text: fn(&BlockStore, ContextId) -> BlockId =
            |s, c| put(s, c, Role::User, BlockKind::Text, "hello");
        let result: fn(&BlockStore, ContextId) -> BlockId =
            |s, c| put(s, c, Role::Tool, BlockKind::ToolResult, "stdout");
        let thinking: fn(&BlockStore, ContextId) -> BlockId =
            |s, c| put(s, c, Role::Model, BlockKind::Thinking, "reasoning...");
        let cases = [
            Journaled { name: "insert", setup: text, rows: 1,
                mutate: |s, c, _| put(s, c, Role::User, BlockKind::Text, "second"),
                check: |b| assert_eq!(b.content, "second") },
            Journaled { name: "append", setup: text, rows: 1,
                mutate: |s, c, id| { s.append_text(c, &id, " there").unwrap(); id },
                check: |b| assert_eq!(b.content, "hello there") },
            Journaled { name: "edit", setup: text, rows: 1,
                mutate: |s, c, id| { s.edit_text(c, &id, 5, "X", 0).unwrap(); id },
                check: |b| assert_eq!(b.content, "helloX") },
            Journaled { name: "status", setup: text, rows: 1,
                mutate: |s, c, id| { s.set_status(c, &id, Status::Running).unwrap(); id },
                check: |b| assert_eq!(b.status, Status::Running) },
            Journaled { name: "stderr", setup: result, rows: 1,
                mutate: |s, c, id| { s.set_stderr(c, &id, Some("boom".to_string())).unwrap(); id },
                check: |b| assert_eq!(b.stderr.as_deref(), Some("boom")) },
            Journaled { name: "style spans", setup: result, rows: 1,
                mutate: |s, c, id| {
                    s.set_style_spans(c, &id, vec![span()], Some(provenance())).unwrap();
                    id
                },
                check: |b| {
                    assert_eq!(b.style_spans, vec![span()]);
                    assert_eq!(b.provenance, Some(provenance()));
                } },
            Journaled { name: "signature", setup: thinking, rows: 1,
                mutate: |s, c, id| { s.set_signature(c, &id, Some("sig".to_string())).unwrap(); id },
                check: |b| assert_eq!(b.signature.as_deref(), Some("sig")) },
            Journaled { name: "summary", setup: thinking, rows: 1,
                mutate: |s, c, id| { s.set_summary(c, &id, "a gist".to_string()).unwrap(); id },
                check: |b| assert_eq!(b.summary.as_deref(), Some("a gist")) },
            Journaled { name: "output", setup: result, rows: 1,
                mutate: |s, c, id| {
                    let output = OutputData::nodes(vec![OutputNode::text("row-one")]);
                    s.set_output(c, &id, Some(&output)).unwrap();
                    id
                },
                check: |b| assert_eq!(b.output, Some(OutputData::nodes(vec![OutputNode::text("row-one")]))) },
            Journaled { name: "tool use id", setup: |s, c| put(s, c, Role::Model, BlockKind::ToolCall, "{}"), rows: 1,
                mutate: |s, c, id| { s.set_tool_use_id(c, &id, Some("toolu_1".to_string())).unwrap(); id },
                check: |b| assert_eq!(b.tool_use_id.as_deref(), Some("toolu_1")) },
            Journaled { name: "move", rows: 1,
                setup: |s, c| {
                    put(s, c, Role::User, BlockKind::Text, "first");
                    put(s, c, Role::User, BlockKind::Text, "second")
                },
                mutate: |s, c, id| {
                    s.move_block(c, &id, None).unwrap();
                    assert_eq!(s.block_snapshots(c).unwrap()[0].id, id, "the move must reorder");
                    id
                },
                check: |b| assert_eq!(b.content, "second") },
            Journaled { name: "settlement", setup: running_result, rows: 1,
                mutate: |s, c, id| {
                    settle(s, c, id, "hi\n",
                        ModelRecord { model_content: Some(SENT), envelope: Some(ENVELOPE), only_for_model_call: false });
                    id
                },
                check: |b| {
                    assert_eq!(b.model_content.as_deref(), Some(SENT), "what a model was sent");
                    assert_eq!(b.shell_envelope.as_deref(), Some(ENVELOPE), "the kaish record");
                    assert_eq!(b.content, "hi\n", "people still read the clean output");
                } },
            Journaled { name: "resettlement", rows: 1,
                setup: |s, c| {
                    let id = running_result(s, c);
                    settle(s, c, id, "hi\n",
                        ModelRecord { model_content: Some(SENT), envelope: Some(ENVELOPE), only_for_model_call: false });
                    id
                },
                mutate: |s, c, id| { settle(s, c, id, "resumed", ModelRecord::default()); id },
                check: |b| {
                    assert_eq!(b.model_content, None, "no stale text");
                    assert_eq!(b.shell_envelope, None, "no stale record");
                } },
            Journaled { name: "draft submit",
                setup: |s, c| {
                    let earlier = put(s, c, Role::Model, BlockKind::Text, "earlier reply");
                    s.edit_draft(c, PrincipalId::system(), 0, "reply to that", 0).unwrap();
                    earlier
                },
                mutate: |s, c, earlier| {
                    let edge = InputEdge { block: earlier, shown: Some(7) };
                    let (submitted, _) = s.submit_draft(c, PrincipalId::system(), Some(edge)).unwrap();
                    let block = s.get_block_snapshot(c, &submitted).unwrap().unwrap();
                    assert_eq!(block.edge_block, Some(earlier), "the edge names the earlier reply");
                    submitted
                },
                rows: 1,
                check: |b| {
                    assert!(b.edge_block.is_some());
                    assert_eq!(b.edge_shown, Some(7));
                    assert_eq!(b.status, Status::Done);
                    assert!(!b.ephemeral);
                } },
        ];

        for case in cases {
            let (store, _bus, db, _dir) = store_with_db_and_flows();
            let ctx = ContextId::new();
            store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let rows = || db.lock().load_oplog_since(ctx, 0).unwrap().len();

            let base = (case.setup)(&store, ctx);
            let before = rows();
            let id = (case.mutate)(&store, ctx, base);
            assert_eq!(rows() - before, case.rows, "{}: oplog rows", case.name);

            let live = store.get_block_snapshot(ctx, &id).unwrap().unwrap();
            let replayed = replay_journal(&db, ctx)
                .get_block_snapshot(&id)
                .unwrap_or_else(|| panic!("{}: block missing after replay", case.name));
            (case.check)(&live);
            (case.check)(&replayed);
            assert_eq!(replayed.order_key, live.order_key, "{}: order", case.name);
            assert_eq!(replayed.edge_block, live.edge_block, "{}: edge", case.name);
            assert!(live.content_eq(&replayed), "{}: live {live:#?} != replay {replayed:#?}", case.name);
        }
    }

    #[test]
    fn acceptance_keeps_the_document_locked_through_commit_and_publication() {
        for (before_publish, compact) in [(false, false), (true, false), (false, true), (true, true)] {
            let (store, bus, db, _dir) = store_with_db_and_flows();
            let ctx = ContextId::new();
            store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let block = store.insert_block(ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain).unwrap();
            if compact {
                store.get(ctx).unwrap().uncompacted_count.store(COMPACTION_OP_THRESHOLD - 1, Ordering::SeqCst);
            }
            let mut sub = bus.subscribe("block.>");
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            let hook: Box<dyn FnOnce() + Send> = Box::new(move || {
                entered_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            });
            if before_publish {
                *store.before_publish.lock() = Some(hook);
            } else {
                *store.before_journal.lock() = Some(hook);
            }
            let held = std::thread::scope(|scope| {
                let first = scope.spawn(|| store.append_text(ctx, &block, "A"));
                entered_rx.recv().unwrap();
                let held = matches!(store.documents.try_get_mut(&ctx), dashmap::try_result::TryResult::Locked);
                let second = scope.spawn(|| store.append_text(ctx, &block, "B"));
                resume_tx.send(()).unwrap();
                first.join().unwrap().unwrap();
                second.join().unwrap().unwrap();
                held
            });
            assert!(held, "acceptance guard was released before_publish={before_publish}");
            let changes = drain_text_changes(&mut sub, &block);
            let mut mirror = String::new();
            let mut versions = Vec::new();
            for change in changes {
                match change {
                    SeenChange::Appended { suffix, version } => {
                        mirror.push_str(&suffix);
                        versions.push(version);
                    }
                    _ => panic!("expected appends"),
                }
            }
            assert_eq!(mirror, "AB");
            assert_eq!(versions, vec![2, 3]);
            assert_eq!(store.get_content(ctx).unwrap(), mirror);
            assert_eq!(replay_journal(&db, ctx).full_text(), mirror);
        }
    }

    #[test]
    fn fork_failure_does_not_publish_a_document_without_its_snapshot() {
        let (store, _bus, db, _dir) = store_with_db_and_flows();
        let source = ContextId::new();
        store.create_document(source, DocumentKind::Conversation, None).unwrap();
        store.insert_block(source, None, None, Role::User, BlockKind::Text,
            "source", Status::Done, ContentType::Plain).unwrap();
        db.lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER reject_snapshot BEFORE INSERT ON doc_snapshots BEGIN SELECT RAISE(ABORT, 'injected snapshot failure'); END;"
        ).unwrap();
        let child = ContextId::new();
        assert!(store.fork_document(source, child).is_err());
        assert!(!store.contains(child), "a failed fork must not be served from memory");
        assert!(db.lock().get_document(child).unwrap().is_none(), "a failed fork must not leave an empty durable document");
        assert_eq!(store.get_content(source).unwrap(), "source");
    }

    #[test]
    fn acceptance_failure_publishes_nothing_and_refuses_uncommitted_state() {
        let (store, bus, db, _dir) = store_with_db_and_flows();
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let block = store.insert_block(ctx, None, None, Role::User, BlockKind::Text,
            "accepted", Status::Done, ContentType::Plain).unwrap();
        let mut sub = bus.subscribe("block.>");
        db.lock().set_query_only_for_test(true).unwrap();
        assert!(store.append_text(ctx, &block, "uncommitted").is_err());
        assert!(drain_text_changes(&mut sub, &block).is_empty());
        assert_eq!(replay_journal(&db, ctx).full_text(), "accepted");
        assert_eq!(store.get_content(ctx).unwrap(), "accepted", "failed persistence must roll back memory to committed rows");
        db.lock().set_query_only_for_test(false).unwrap();
        store.append_text(ctx, &block, " after").unwrap();
        assert_eq!(store.get_content(ctx).unwrap(), "accepted after");
    }

    /// Falsified by an unanchored notification (a rotation receipt, a
    /// broker notice with no parent) published with no anchor: the change
    /// feed reads that as the start of the document, while the document
    /// appended it, so a client mirror would show it first.
    #[tokio::test]
    async fn an_unanchored_notification_is_published_after_the_block_before_it() {
        let (store, bus) = store_with_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let first = store
            .insert_block(ctx, None, None, Role::User, BlockKind::Text, "hello", Status::Done, ContentType::Plain)
            .unwrap();
        while sub.try_recv().is_some() {}

        let payload = kaijutsu_types::NotificationPayload {
            instance: "kernel.rotate".into(),
            kind: kaijutsu_types::NotificationKind::Log,
            level: Some(kaijutsu_types::LogLevel::Info),
            tools: Vec::new(),
            count: None,
            detail: None,
        };
        let receipt = store
            .insert_notification_block_as(ctx, None, &payload, "Rotated from 'seat'.", Some(PrincipalId::system()))
            .unwrap();
        assert_eq!(store.last_block_id(ctx), Some(receipt), "the document appends it");
        let msg = sub.try_recv().expect("the insert is published");
        match msg.payload {
            BlockFlow::Inserted { block, after_id, .. } => {
                assert_eq!(block.id, receipt);
                assert_eq!(after_id, Some(first), "published after the block it follows, not at the start");
            }
            other => panic!("expected an insert, got {other:?}"),
        }
    }

    /// `set_output` must publish a dedicated `OutputChanged` flow event — not
    /// piggyback the output on `StatusChanged`. A subscriber on the bus should
    /// see the structured output ride its own event, which is what the server
    /// bridge encodes onto the wire as `onBlockOutputChanged`.
    #[tokio::test]
    async fn test_set_output_emits_output_changed() {
        use kaijutsu_types::{OutputData, OutputNode};

        let (store, bus) = store_with_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Tool,
                BlockKind::ToolResult,
                "",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        // Drain the BlockInserted event.
        while sub.try_recv().is_some() {}

        let output = OutputData::nodes(vec![OutputNode::text("row-one")]);
        store.set_output(ctx, &block_id, Some(&output)).unwrap();

        // Must emit OutputChanged rather than StatusChanged.
        let msg = sub.try_recv().expect("set_output should emit a flow event");
        match msg.payload {
            BlockFlow::OutputChanged { output: got, .. } => {
                assert_eq!(
                    got,
                    Some(output),
                    "OutputChanged must carry the structured output",
                );
            }
            other => panic!("expected OutputChanged, got: {other:?}"),
        }
    }

    /// `set_style_spans` must publish `SpansChanged` carrying the whole
    /// projection. Unlike `set_signature` — which the LLM path reads back out
    /// of the kernel's own store — spans exist for *clients*, and a client
    /// only learns about them from this event or a fresh snapshot. A silent
    /// mutator would leave every attached surface drawing the old styling.
    #[tokio::test]
    async fn test_set_style_spans_emits_spans_changed() {
        use kaijutsu_types::{ProvenanceTag, StyleAttrs, StyleColor, StyleSpan};

        let (store, bus) = store_with_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Tool,
                BlockKind::ToolResult,
                "hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        while sub.try_recv().is_some() {}

        let spans = vec![StyleSpan {
            start: 0,
            end: 5,
            fg: Some(StyleColor::Indexed(3)),
            bg: Some(StyleColor::Rgb(1, 2, 3)),
            attrs: StyleAttrs::BOLD,
        }];
        let tag = ProvenanceTag {
            transform: "ansi-strip".to_string(),
            version: 1,
        };
        store
            .set_style_spans(ctx, &block_id, spans.clone(), Some(tag.clone()))
            .unwrap();

        let msg = sub
            .try_recv()
            .expect("set_style_spans should emit a flow event");
        match msg.payload {
            BlockFlow::SpansChanged {
                block_id: got_id,
                style_spans,
                provenance,
                version,
                ..
            } => {
                assert_eq!(got_id, block_id);
                assert_eq!(style_spans, spans);
                assert_eq!(provenance, Some(tag));
                assert!(version > 0, "the event must carry the post-mutation version");
            }
            other => panic!("expected SpansChanged, got: {other:?}"),
        }

        // The store itself holds the same projection the event announced.
        let snapshot = store
            .get_block_snapshot(ctx, &block_id)
            .unwrap()
            .expect("block exists");
        assert_eq!(snapshot.style_spans, spans);
        assert_eq!(snapshot.content, "hello", "styling never edits the text");
    }

    /// `insert_block` journals a `SyncPayload` that replays into a fresh
    /// document — the restart path, not a client sync path.
    #[tokio::test]
    async fn test_insert_block_journals_replayable_payload() {
        let (store, bus, db, _dir) = store_with_db_and_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello from server",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let msg = sub.try_recv().expect("should receive BlockInserted event");
        assert!(matches!(msg.payload, BlockFlow::Inserted { .. }));

        let replayed = replay_journal(&db, ctx);
        assert_eq!(replayed.block_count(), 1);
        let snapshot = replayed
            .get_block_snapshot(&block_id)
            .expect("block should exist after replay");
        assert_eq!(snapshot.content, "Hello from server");
    }

    /// e2e: a coder turn gets monotonic per-context timeline ticks that survive a
    /// persistence (snapshot → reload) roundtrip — the recovery path the kernel
    /// runs on restart. Exercises tick assignment → BlockSnapshot → CBOR
    /// StoreSnapshot → from_snapshot (+ normalize).
    #[test]
    fn test_coder_turn_ticks_survive_persistence_roundtrip() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        // A coder turn: user prompt, model reply, then two streamed model lines —
        // each appended after the previous (the streaming hot path).
        let turn = ["fix the bug", "on it", "patching foo.rs", "done"];
        let roles = [Role::User, Role::Model, Role::Model, Role::Model];
        let mut prev: Option<BlockId> = None;
        for (text, role) in turn.iter().zip(roles) {
            prev = Some(
                store
                    .insert_block(
                        ctx,
                        None,
                        prev.as_ref(),
                        role,
                        BlockKind::Text,
                        *text,
                        Status::Done,
                        ContentType::Plain,
                    )
                    .unwrap(),
            );
        }

        // Ticks are monotonic, gap-free, in turn order.
        let live = store.block_snapshots(ctx).unwrap();
        let ticks: Vec<i64> = live.iter().map(|b| b.tick.unwrap().get()).collect();
        assert_eq!(ticks, vec![0, 1, 2, 3], "coder turn gets monotonic ticks");

        // Persist → reload, exactly as the kernel recovers a context on restart.
        let snapshot = store.get(ctx).unwrap().doc.snapshot();
        let bytes = codec::encode(&snapshot).unwrap();
        let restored: StoreSnapshot = codec::decode(&bytes).unwrap();
        let reloaded = BlockDocument::from_snapshot(restored, test_agent()).unwrap();

        let rblocks = reloaded.blocks_ordered();
        let rticks: Vec<i64> = rblocks.iter().map(|b| b.tick.unwrap().get()).collect();
        assert_eq!(rticks, vec![0, 1, 2, 3], "ticks survive the persistence roundtrip");
        let rtexts: Vec<String> = rblocks.iter().map(|b| b.content.clone()).collect();
        assert_eq!(rtexts, turn.to_vec(), "order preserved across reload");
    }

    /// `insert_tool_call` journals a payload that replays with the tool
    /// fields intact.
    #[tokio::test]
    async fn test_insert_tool_call_journals_replayable_payload() {
        let (store, _bus, db, _dir) = store_with_db_and_flows();
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_tool_call(
                ctx,
                None,
                None,
                "bash",
                serde_json::json!({"command": "ls -la"}),
                None,
            )
            .unwrap();

        let replayed = replay_journal(&db, ctx);
        let snapshot = replayed.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snapshot.kind, BlockKind::ToolCall);
        assert_eq!(snapshot.tool_name.as_deref(), Some("bash"));
    }

    /// Five sequential inserts journal five payloads, and replaying them all
    /// reproduces the store's block order and text.
    #[tokio::test]
    async fn test_multiple_inserts_replay_in_order() {
        let (store, _bus, db, _dir) = store_with_db_and_flows();
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        for i in 0..5 {
            store
                .insert_block(
                    ctx,
                    None,
                    None,
                    Role::User,
                    BlockKind::Text,
                    format!("Message {}", i),
                    Status::Done,
                    ContentType::Plain,
                )
                .unwrap();
        }

        let replayed = replay_journal(&db, ctx);
        assert_eq!(replayed.block_count(), 5);

        let server_blocks = store.block_snapshots(ctx).unwrap();
        let replayed_blocks = replayed.blocks_ordered();
        assert_eq!(server_blocks.len(), replayed_blocks.len());
        for (sb, cb) in server_blocks.iter().zip(replayed_blocks.iter()) {
            assert_eq!(sb.content, cb.content);
        }
    }

    #[test]
    fn text_mutations_replay_with_live_style_and_provenance() {
        use kaijutsu_types::{ProvenanceTag, StyleAttrs, StyleSpan};

        for (append, text) in [(true, " 語"), (true, ""), (false, " 語")] {
            let (store, _bus, db, _dir) = store_with_db_and_flows();
            let ctx = ContextId::new();
            store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let id = store.insert_block(
                ctx, None, None, Role::Tool, BlockKind::ToolResult,
                "日本", Status::Done, ContentType::Plain,
            ).unwrap();
            let spans = vec![StyleSpan {
                start: 0, end: 6, fg: None, bg: None, attrs: StyleAttrs::BOLD,
            }];
            store.set_style_spans(ctx, &id, spans.clone(), Some(ProvenanceTag {
                transform: "ansi-strip".to_string(), version: 1,
            })).unwrap();

            if append {
                store.append_text(ctx, &id, text).unwrap();
            } else {
                store.edit_text(ctx, &id, 2, text, 0).unwrap();
            }

            let live = store.get_block_snapshot(ctx, &id).unwrap().unwrap();
            assert_eq!(live.style_spans, if append { spans } else { Vec::new() });
            assert!(live.edited_since_ingest);
            let replayed = replay_journal(&db, ctx).get_block_snapshot(&id).unwrap();
            assert_eq!(replayed.style_spans, live.style_spans, "append={append}, text={text:?}");
            assert_eq!(replayed.provenance, live.provenance);
            assert_eq!(replayed.edited_since_ingest, live.edited_since_ingest);
            assert!(live.content_eq(&replayed),
                "append={append}, text={text:?}: live {live:#?} != replay {replayed:#?}");
        }
    }

    /// The log tail counts ephemeral blocks the player saw and skips
    /// drafts and the excluded id.
    #[test]
    fn log_tail_skips_drafts_and_the_excluded_id_but_not_ephemeral_blocks() {
        let (store, _bus, _db, _dir) = store_with_db_and_flows();
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let older = store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "older", Status::Done, ContentType::Plain)
            .unwrap();
        let marker = store
            .insert_block(ctx, None, None, Role::System, BlockKind::Text, "marker", Status::Done, ContentType::Plain)
            .unwrap();
        store.set_ephemeral(ctx, &marker, true).unwrap();
        let draft = store.get_or_create_draft(ctx, PrincipalId::new()).unwrap();

        assert_eq!(store.log_tail(ctx, &draft), Some(marker));
        assert_eq!(store.log_tail(ctx, &marker), Some(older));
        assert_eq!(store.log_tail(ContextId::new(), &draft), None);
    }

    /// A client-chosen `pos`/`delete` whose sum overflows `usize` is an
    /// out-of-bounds error, never a panic, and leaves the draft usable.
    #[tokio::test]
    async fn test_edit_draft_overflowing_range_is_out_of_bounds_error() {
        let (store, _bus, _db, _dir) = store_with_db_and_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let draft = store.edit_draft(ctx, me, 0, "héllo wörld ✨", 0).unwrap();
        let text = |s: &BlockStore| s.get_block_snapshot(ctx, &draft).unwrap().unwrap().content;
        let before = text(&store);

        for (pos, delete) in [(1, usize::MAX), (usize::MAX, 1), (usize::MAX, usize::MAX)] {
            let err = store
                .edit_draft(ctx, me, pos, "x", delete)
                .expect_err("overflowing range must be refused");
            assert!(
                err.to_string().to_lowercase().contains("out of bounds"),
                "pos={pos} delete={delete}: unexpected error {err}"
            );
            assert_eq!(text(&store), before, "a refused edit must not change the text");
        }

        store.edit_draft(ctx, me, 1, "E", 1).expect("document must not be poisoned");
        assert_eq!(text(&store), "hEllo wörld ✨");
    }

    /// Streaming append (`append_text`) does two independent things per
    /// chunk: publish the classified `TextAppended` flow event (the live
    /// path), and journal a `TextEdit` to the oplog (the durable-recovery
    /// path — `test_drop_reload_after_append_chain` covers many-chunk
    /// correctness of that path end to end via `load_from_db`). This test
    /// checks both from one streaming run: the events carry the right
    /// suffixes, and replaying the REAL journaled oplog rows (not a
    /// hand-built payload) into a fresh store reconstructs the same
    /// content — the property that used to be named "mergeable
    /// SyncPayload".
    #[tokio::test]
    async fn test_text_streaming_sync_payload() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("stream.db");
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(&db_path).unwrap()));
        let creator = PrincipalId::system();
        let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let store = BlockStore::with_db_and_flows(db.clone(), ws_id, creator, bus.clone());
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();

        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _ = sub.try_recv(); // drain insert event

        let chunks = ["Hello", " ", "World", "!"];
        for chunk in chunks {
            store.append_text(ctx, &block_id, chunk).unwrap();

            // An append publishes the classified `TextAppended` event (the
            // `TextOps` wire event this test used to check alongside it was
            // deleted in the 2026-08-15 flag day, docs/storage.md).
            let msg = sub.try_recv().expect("should receive the classified event");
            match msg.payload {
                BlockFlow::TextAppended { ref suffix, .. } => assert_eq!(&**suffix, chunk),
                _ => panic!("expected TextAppended event, got {:?}", msg.payload),
            }
        }

        // Replay the REAL journaled oplog (insert + 4 appends) into a fresh
        // store, the same primitive `load_from_db` uses.
        let mut client = BlockDocument::new(ctx, PrincipalId::new());
        let oplog = db.lock().load_oplog_since(ctx, 0).unwrap();
        assert_eq!(oplog.len(), 5, "insert + 4 appends should each journal one entry");
        for (_seq, payload_bytes) in &oplog {
            let payload: SyncPayload = codec::decode(payload_bytes).expect("decode oplog entry");
            client.apply_ops(payload).expect("replay oplog entry");
        }

        let snapshot = client.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snapshot.content, "Hello World!");
    }

    /// Integration test: stream → finalize → verify content preserved.
    #[tokio::test]
    async fn test_streaming_lifecycle() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        store.set_status(ctx, &block_id, Status::Running).unwrap();

        let streaming_text = "The quick brown fox jumps over the lazy dog. ".repeat(20);
        for (i, ch) in streaming_text.chars().enumerate() {
            store
                .edit_text(ctx, &block_id, i, &ch.to_string(), 0)
                .unwrap();
        }

        store.set_status(ctx, &block_id, Status::Done).unwrap();

        let entry = store.get(ctx).unwrap();
        let snap = entry.doc.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snap.content, streaming_text);
        assert_eq!(snap.status, Status::Done);
    }

    /// Stage 1 (time-well) kernel truth: any mutating block op — funneled
    /// through the one `journal_op` chokepoint — must stamp the context row's
    /// `last_activity_at`, strictly after `created_at` and no earlier than a
    /// `t0` recorded just before the op. Proves the wiring from
    /// `BlockStore::journal_op` into `KernelDb::touch_context_activity`.
    #[test]
    fn journal_op_stamps_context_last_activity_at() {
        use crate::kernel_db::{ContextRow, KernelDb};
        use kaijutsu_types::ContextState;

        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();

        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        // Context row, created safely in the past so `t0` (below) can't tie
        // with it at millisecond resolution.
        let created_at = kaijutsu_types::now_millis() as i64 - 60_000;
        db.lock()
            .insert_context(&ContextRow {
                context_id: ctx,
                label: None,
                system_prompt: None,
                context_state: ContextState::Live,
                created_at,
                created_by: creator,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(ws_id),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            })
            .unwrap();

        let row = db.lock().get_context(ctx).unwrap().unwrap();
        assert_eq!(row.last_activity_at, None, "untouched row starts unstamped");

        let t0 = kaijutsu_types::now_millis() as i64;
        store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "activity stamp",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let row = db.lock().get_context(ctx).unwrap().unwrap();
        let stamped = row
            .last_activity_at
            .expect("insert_block must stamp last_activity_at via journal_op");
        assert!(stamped >= t0, "stamp {stamped} should be >= t0 {t0}");
        assert!(
            stamped > created_at,
            "stamp {stamped} should be after created_at {created_at}"
        );

        // A second mutating op inside the stamp interval does not re-stamp:
        // a streamed turn is hundreds of ops a second, and the readers
        // measure idle age in minutes, so one contexts-page write per
        // second is the truth they need.
        let block_id = {
            let entry = store.get(ctx).unwrap();
            entry.doc.blocks_ordered().last().unwrap().id
        };
        std::thread::sleep(std::time::Duration::from_millis(2));
        store.set_status(ctx, &block_id, Status::Running).unwrap();
        let row2 = db.lock().get_context(ctx).unwrap().unwrap();
        assert_eq!(
            row2.last_activity_at.unwrap(),
            stamped,
            "an op inside the stamp interval keeps the earlier stamp"
        );

        // Once the interval has elapsed the next op re-stamps forward. Age
        // the entry's own record of its last stamp instead of sleeping.
        store
            .get(ctx)
            .unwrap()
            .activity_stamped_at
            .fetch_sub(ACTIVITY_STAMP_INTERVAL_MS, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let t1 = kaijutsu_types::now_millis() as i64;
        store.set_status(ctx, &block_id, Status::Done).unwrap();
        let row3 = db.lock().get_context(ctx).unwrap().unwrap();
        assert!(
            row3.last_activity_at.unwrap() >= t1,
            "an op after the interval re-stamps forward"
        );
    }

    /// A store that declares persistence (`with_db*`) but reaches a journaling
    /// write with no db handle must FAIL LOUD, not silently drop the op — the
    /// historical `return Ok(())` footgun, crash over corruption. Replica
    /// stores (`new`/`with_flows`) keep their legitimate no-op, exercised
    /// implicitly by every db-less test in this module.
    #[test]
    fn persistent_store_journaling_without_db_fails_loud() {
        let store = BlockStore::persistent_without_db(PrincipalId::system());
        let ctx = ContextId::new();
        // create_document is metadata-only (no journaling write), so it
        // succeeds even db-less; it sets the doc up so insert_block reaches
        // journal_op.
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .expect("create_document is metadata-only; no journaling write");

        let err = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "must not be silently dropped", Status::Done, ContentType::Plain,
            )
            .expect_err("a persistent store with no db must fail loud at journal time");
        assert!(
            matches!(err, BlockStoreError::NoDatabaseConfigured),
            "expected NoDatabaseConfigured, got {err:?}",
        );
    }

    /// `block_content_at_seq` promises to fail loud rather than reconstruct a
    /// version that never existed. A gapped oplog is exactly that case, and it
    /// has two real producers: the TOCTOU window in `journal_op` (seq claimed
    /// from `next_journal_seq` before the row commits under the db lock) and a
    /// row lost to a failed `append_op`. Both leave the counter pointing past
    /// rows the db doesn't hold; replay must refuse, not silently return the
    /// state minus the missing op.
    #[test]
    fn historical_reads_do_not_reveal_drafts_after_submission() {
        let db = Arc::new(parking_lot::Mutex::new(crate::kernel_db::KernelDb::temporary().unwrap()));
        let principal = PrincipalId::new();
        let ws = db.lock().get_or_create_default_workspace(principal).unwrap();
        let store = BlockStore::with_db(db, ws, principal);
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let draft = store.edit_draft(ctx, principal, 0, "unfinished-secret", 0).unwrap();
        let draft_seq = store.oplog_seq_range(ctx).unwrap().1;
        store.edit_draft(ctx, principal, 0, "submitted", 17).unwrap();
        store.submit_draft(ctx, principal, None).unwrap();
        let submitted_seq = store.oplog_seq_range(ctx).unwrap().1;
        assert!(store.block_content_at_seq(ctx, &draft, draft_seq).is_err());
        assert_eq!(store.block_content_at_seq(ctx, &draft, submitted_seq).unwrap(), "submitted");
    }

    #[test]
    fn content_at_seq_refuses_a_gapped_oplog() {
        use crate::kernel_db::KernelDb;

        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();
        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let first = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "one", Status::Done, ContentType::Plain,
            )
            .unwrap();
        for content in ["two", "three"] {
            store
                .insert_block(
                    ctx, None, None, Role::User, BlockKind::Text,
                    content, Status::Done, ContentType::Plain,
                )
                .unwrap();
        }

        // Sanity: with an intact journal, every seq reconstructs.
        assert_eq!(store.block_content_at_seq(ctx, &first, 1).unwrap(), "one");
        assert_eq!(store.block_content_at_seq(ctx, &first, 3).unwrap(), "one");

        // A mid-journal hole: seqs at or past it are unreconstructable...
        db.lock().delete_oplog_row_for_test(ctx, 2).unwrap();
        let err = store.block_content_at_seq(ctx, &first, 3).unwrap_err();
        assert!(
            matches!(err, BlockStoreError::Validation(_)),
            "a gapped replay must be a loud Validation error, got {err:?}",
        );
        let err = store.block_content_at_seq(ctx, &first, 2).unwrap_err();
        assert!(
            matches!(err, BlockStoreError::Validation(_)),
            "the missing seq itself must be a loud Validation error, got {err:?}",
        );

        // ...but history before the hole is still honestly answerable.
        assert_eq!(store.block_content_at_seq(ctx, &first, 1).unwrap(), "one");
    }

    /// The head-row variant of the gap: `next_journal_seq` says N exists but
    /// the row hasn't committed (or was lost). This is the observable state of
    /// the `journal_op` race from a reader's chair — the bounds check passes,
    /// the row is absent — and it must be a loud error, not the state at N−1
    /// wearing N's label.
    #[test]
    fn content_at_seq_refuses_an_uncommitted_head_row() {
        use crate::kernel_db::KernelDb;

        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();
        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let block = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "committed", Status::Done, ContentType::Plain,
            )
            .unwrap();
        store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "in flight", Status::Done, ContentType::Plain,
            )
            .unwrap();

        db.lock().delete_oplog_row_for_test(ctx, 2).unwrap();
        let err = store.block_content_at_seq(ctx, &block, 2).unwrap_err();
        assert!(
            matches!(err, BlockStoreError::Validation(_)),
            "an absent head row must be a loud Validation error, got {err:?}",
        );
        // The last fully-journalled point still answers.
        assert_eq!(
            store.block_content_at_seq(ctx, &block, 1).unwrap(),
            "committed",
        );
    }

    /// Durability across an *unclean* kill: a live store commits via the real
    /// insert/append paths, then both the store and its SQLite connection are
    /// leaked (never closed, never checkpointed) to simulate SIGKILL. A brand
    /// new connection opening the same files must recover everything from the
    /// on-disk main file + WAL via `load_from_db`. Distinct from the
    /// `test_drop_reload_*` tests above, which reuse the live connection and so
    /// never exercise fresh-open WAL recovery.
    #[test]
    fn test_durability_across_kill() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kill.db");
        let creator = PrincipalId::system();
        let ctx = ContextId::new();

        // Phase 1 — a "live kernel" writes, then dies without a clean close.
        let ws_id = {
            let db = Arc::new(parking_lot::Mutex::new(
                KernelDb::open(&db_path).expect("open DB"),
            ));
            let ws_id = db
                .lock()
                .get_or_create_default_workspace(creator)
                .expect("create workspace");
            let store = BlockStore::with_db(db.clone(), ws_id, creator);
            store
                .create_document(ctx, DocumentKind::Conversation, None)
                .expect("create document");
            let block_id = store
                .insert_block(
                    ctx, None, None, Role::User, BlockKind::Text,
                    "before the kill", Status::Done, ContentType::Plain,
                )
                .expect("insert block");
            store
                .append_text(ctx, &block_id, " — appended")
                .expect("append text");

            // SIGKILL simulation: leak both the in-memory store state and the
            // SQLite connection so neither is cleanly closed or checkpointed.
            // Whatever was committed must survive in the on-disk files alone.
            std::mem::forget(store);
            std::mem::forget(db);
            ws_id
        };

        // Phase 2 — a fresh connection opens the same files and recovers.
        let db2 = Arc::new(parking_lot::Mutex::new(
            KernelDb::open(&db_path).expect("reopen DB"),
        ));
        let store2 = BlockStore::with_db(db2, ws_id, creator);
        store2.load_from_db().expect("load_from_db");

        let content = store2.get_content(ctx).expect("get content");
        assert_eq!(
            content, "before the kill — appended",
            "committed blocks must survive an unclean kill (recovered from WAL)",
        );
    }

    // ========================================================================
    // OPLOG PERSISTENCE TESTS — drop-and-reload, per-mutation journal, compaction
    // ========================================================================

    /// Helper: unique KernelId for test isolation.
    /// Create a DB-backed store backed by an on-disk SQLite file inside `dir`.
    /// Returns (db_handle, block_store, context_id, workspace_id).
    fn fresh_db_store(
        dir: &std::path::Path,
    ) -> (DbHandle, BlockStore, ContextId, WorkspaceId) {
        let db_path = dir.join("test.db");
        let db = Arc::new(parking_lot::Mutex::new(
            KernelDb::open(&db_path).expect("open DB"),
        ));
        let creator = PrincipalId::system();

        let ws_id = {
            let db_guard = db.lock();
            db_guard
                .get_or_create_default_workspace(creator)
                .expect("create workspace")
        };

        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .expect("create document");

        (db, store, ctx, ws_id)
    }

    /// Drop the store, create a new one from the same DB, call load_from_db.
    fn drop_and_reload(
        db: DbHandle,
                ws_id: WorkspaceId,
    ) -> BlockStore {
        let creator = PrincipalId::system();
        let store2 = BlockStore::with_db(db, ws_id, creator);
        store2.load_from_db().expect("load_from_db");
        store2
    }

    // ====================================================================
    // 1. Crash-Recovery: drop + reload
    // ====================================================================

    #[test]
    fn refusal_delivery_serializes_with_a_competing_gate_redemption() {
        use approval_ledger::{ask::create_ask, decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        let dir = tempfile::tempdir().unwrap();
        let (db, store, context, _) = fresh_db_store(dir.path());
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let request = create_ask(db.lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
            description: "denied command".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: None, exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        decide(db.lock().conn_for_ledger(), &request, DecideInput {
            allow: false, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
            ..Default::default()
        }).unwrap();
        let competing_db = db.clone();
        let competing_request = request.clone();
        let competing_task = Arc::new(parking_lot::Mutex::new(None));
        let task_slot = competing_task.clone();
        *store.before_journal.lock() = Some(Box::new(move || {
            let (attempted, ready) = std::sync::mpsc::channel();
            *task_slot.lock() = Some(std::thread::spawn(move || {
                let immediate = competing_db.try_lock().map(|db| db.redeem_ask(&competing_request).unwrap());
                attempted.send(()).unwrap();
                // Without the retained guard the gate wins before journaling;
                // with it the gate waits and observes the committed redemption.
                immediate.unwrap_or_else(|| competing_db.lock().redeem_ask(&competing_request).unwrap())
            }));
            ready.recv().unwrap();
        }));
        // Exercise compaction while the notification retains its database guard.
        store.get(context).unwrap().uncompacted_count.store(COMPACTION_OP_THRESHOLD - 1, Ordering::SeqCst);
        let delivery = store.insert_refusal_seed(context, &request, "denied; nothing ran");
        let competitor_won = competing_task.lock().take().unwrap().join().unwrap();
        assert!(delivery.is_ok(), "a competing redemption must not poison delivery: {delivery:?}");
        assert!(!competitor_won);
        assert_eq!(store.get(context).unwrap().uncompacted_count.load(Ordering::SeqCst), 0);
        assert!(!db.lock().redeem_ask(&request).unwrap());
        assert!(store.insert_refusal_seed(context, &request, "duplicate").unwrap().is_none());
    }

    #[test]
    fn result_status_changes_publish_and_replay_the_error_flag() {
        for status in [Status::Error, Status::Done, Status::Running, Status::Waiting] {
            let dir = tempfile::tempdir().unwrap();
            let (db, mut store, context, workspace) = fresh_db_store(dir.path());
            let flows = Arc::new(crate::flows::FlowBus::new(32));
            store.block_flows = Some(flows.clone());
            let call = store.insert_tool_call(context, None, None, "shell", serde_json::json!({}), None).unwrap();
            let result = store.insert_tool_result(context, &call, Some(&call), "retained output",
                status != Status::Error, Some(7), None).unwrap();
            let mut events = flows.subscribe("block.*");
            store.arm_accept_fault(1);
            assert!(store.set_status(context, &result, status).is_err());
            assert!(events.try_recv().is_none());
            assert_eq!(store.get_block_snapshot(context, &result).unwrap().unwrap().is_error, status != Status::Error);
            store.set_status(context, &result, status).unwrap();
            let output = store.get_block_snapshot(context, &result).unwrap().unwrap();
            assert_eq!(output.is_error, status == Status::Error, "{status:?}: hydration must agree with status");
            let BlockFlow::MetadataChanged { metadata, version: metadata_version, .. } = events.try_recv().unwrap().payload
                else { panic!("result error metadata must precede status") };
            assert_eq!(metadata.is_error, status == Status::Error);
            let BlockFlow::StatusChanged { status: observed, version, .. } = events.try_recv().unwrap().payload
                else { panic!("result status follows metadata") };
            assert_eq!(observed, status);
            assert_eq!(metadata_version, version);
            assert!(events.try_recv().is_none());
            drop(store);
            let restored = drop_and_reload(db, workspace);
            let output = restored.get_block_snapshot(context, &result).unwrap().unwrap();
            assert_eq!(output.status, status);
            assert_eq!(output.is_error, status == Status::Error);
            assert_eq!(output.content, "retained output");
            assert_eq!(output.exit_code, Some(7));
        }
    }

    #[test]
    fn tool_result_acceptance_keeps_pair_content_and_error_flag_together_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (db, mut store, context, workspace) = fresh_db_store(dir.path());
        let flows = Arc::new(crate::flows::FlowBus::new(32));
        store.block_flows = Some(flows.clone());
        let mut events = flows.subscribe("block.*");
        let call = store.insert_tool_call_as(context, None, None, "run", serde_json::json!({}),
            None, Some(PrincipalId::new()), Some("tool-1".into()), None).unwrap();
        let result = store.insert_tool_result_as(context, &call, Some(&call), "", Status::Running,
            None, None, Some(PrincipalId::system()), Some("tool-1".into())).unwrap();
        assert!(matches!(events.try_recv().unwrap().payload, BlockFlow::Inserted { .. }));
        let BlockFlow::Inserted { block, .. } = events.try_recv().unwrap().payload else { panic!("result insert") };
        assert_eq!(block.status, Status::Running, "never publish an empty completed result");
        store.arm_accept_fault(1);
        assert!(store.settle_tool_result_as(context, &call, &result, "失敗", ModelRecord::default(), Status::Error, true,
            PrincipalId::system(), None, None).is_err());
        assert!(events.try_recv().is_none(), "refused acceptance publishes no partial result");
        for id in [&call, &result] { assert_eq!(store.get_block_snapshot(context, id).unwrap().unwrap().status, Status::Running); }
        assert_eq!(store.get_block_snapshot(context, &result).unwrap().unwrap().content, "");
        let raw = "\x1b[31m失敗\x1b[0m";
        let projection = crate::ansi_ingest::project(raw.as_bytes()).unwrap();
        let styles = Some((projection.spans, raw.as_bytes()));
        store.settle_tool_result_as(context, &call, &result, &projection.text, ModelRecord::default(), Status::Error, true,
            PrincipalId::system(), styles, None).unwrap();
        let accepted: Vec<_> = std::iter::from_fn(|| events.try_recv()).map(|event| event.payload).collect();
        assert_eq!(accepted.len(), 5);
        assert!(matches!(&accepted[1], BlockFlow::SpansChanged { .. }), "style precedes terminal status");
        let BlockFlow::MetadataChanged { metadata, .. } = &accepted[2] else { panic!("result metadata") };
        assert!(metadata.is_error);
        drop(store);
        let restored = drop_and_reload(db, workspace);
        let output = restored.get_block_snapshot(context, &result).unwrap().unwrap();
        assert_eq!(output.content, "失敗");
        assert_eq!(output.status, Status::Error);
        assert!(output.is_error, "hydration must preserve the tool's error flag");
        assert!(!output.style_spans.is_empty());
        assert!(output.provenance.is_some());
        assert_eq!(output.tool_use_id.as_deref(), Some("tool-1"));
        assert_eq!(restored.get_block_snapshot(context, &call).unwrap().unwrap().status, Status::Error);
    }

    #[test]
    fn turn_cleanup_is_selective_idempotent_and_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, context, workspace) = fresh_db_store(dir.path());
        let mut ids = Vec::new();
        for status in [Status::Running, Status::Running, Status::Done, Status::Waiting, Status::Running] {
            ids.push(store.insert_block(context, None, ids.last(), Role::Model, BlockKind::Text,
                "retained output", status, ContentType::Plain).unwrap());
        }
        assert_eq!(store.fail_running_blocks(context, &[ids[0], ids[1], ids[0], ids[2], ids[3]]).unwrap(), 2);
        assert_eq!(store.fail_running_blocks(context, &ids[..4]).unwrap(), 0);
        drop(store);
        let restored = drop_and_reload(db, workspace);
        for (id, expected) in ids.iter().zip([Status::Error, Status::Error, Status::Done, Status::Waiting, Status::Running]) {
            let block = restored.get_block_snapshot(context, id).unwrap().unwrap();
            assert_eq!(block.status, expected);
            assert_eq!(block.content, "retained output");
        }
    }

    #[test]
    fn turn_cleanup_refuses_missing_journal_before_changing_status() {
        let mut store = BlockStore::new(PrincipalId::system());
        let context = ContextId::new();
        store.create_document(context, DocumentKind::Conversation, None).unwrap();
        let id = store.insert_block(context, None, None, Role::Model, BlockKind::Text,
            "still streaming", Status::Running, ContentType::Plain).unwrap();
        store.persistent = true;
        assert!(matches!(store.fail_running_blocks(context, &[id]), Err(BlockStoreError::NoDatabaseConfigured)));
        assert_eq!(store.get_block_snapshot(context, &id).unwrap().unwrap().status, Status::Running);
    }

    #[test]
    fn test_drop_reload_simple() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "hello world", Status::Done, ContentType::Plain,
            )
            .unwrap();

        drop(store); // destroy in-memory state

        let store2 = drop_and_reload(db, ws);
        let content = store2.get_content(ctx).unwrap();
        assert_eq!(content, "hello world", "content should survive drop+reload");
    }

    #[test]
    fn test_drop_reload_after_append_chain() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();

        let expected: String = (0..100).map(|i| (b'a' + (i % 26)) as char).collect();
        for ch in expected.chars() {
            store.append_text(ctx, &block_id, &ch.to_string()).unwrap();
        }

        let content_before = store.get_content(ctx).unwrap();
        assert_eq!(content_before, expected);

        drop(store);

        let store2 = drop_and_reload(db, ws);
        let content_after = store2.get_content(ctx).unwrap();
        assert_eq!(
            content_after, expected,
            "100 single-char appends should survive drop+reload"
        );
    }

    #[test]
    fn test_drop_reload_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();

        // 500 appends (+ 1 insert = 501 journal entries) should trigger compaction
        for i in 0..500 {
            let ch = (b'a' + (i % 26) as u8) as char;
            store.append_text(ctx, &block_id, &ch.to_string()).unwrap();
        }

        // Verify compaction happened: snapshot row should exist
        {
            let db_guard = db.lock();
            let snap = db_guard.load_latest_snapshot(ctx).unwrap();
            assert!(snap.is_some(), "compaction should have written a snapshot after 501 ops");
        }

        // Do 50 more appends after compaction
        for i in 0..50 {
            let ch = (b'A' + (i % 26) as u8) as char;
            store.append_text(ctx, &block_id, &ch.to_string()).unwrap();
        }

        let content_before = store.get_content(ctx).unwrap();
        assert_eq!(content_before.len(), 550);

        drop(store);

        let store2 = drop_and_reload(db, ws);
        let content_after = store2.get_content(ctx).unwrap();
        assert_eq!(
            content_after, content_before,
            "all 550 chars should survive compaction + drop + reload"
        );
    }

    /// Header metadata — not just text — survives a kernel restart. A
    /// `set_status`/`set_collapsed` journal entry replays through
    /// `apply_ops`'s header-apply path (`BlockDocument::replace_header`) on
    /// reload; this pins that the replayed header lands, not just that the
    /// oplog decodes.
    #[test]
    fn test_status_and_collapsed_survive_drop_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::Model, BlockKind::Thinking,
                "reasoning", Status::Running, ContentType::Plain,
            )
            .unwrap();
        store.set_status(ctx, &block_id, Status::Done).unwrap();
        store.set_collapsed(ctx, &block_id, true).unwrap();

        drop(store);

        let store2 = drop_and_reload(db, ws);
        let snap = {
            let entry = store2.get(ctx).unwrap();
            entry.doc.get_block_snapshot(&block_id).unwrap()
        };
        assert_eq!(snap.status, Status::Done, "status must survive drop + reload");
        assert!(snap.collapsed, "collapsed must survive drop + reload");
    }

    #[test]
    fn concurrent_writers_lose_nothing_and_keep_their_own_order() {
        const DOCUMENTS: usize = 3;
        // Two writers a document, so writers meet both within one document and
        // across documents.
        const WRITERS: usize = 2 * DOCUMENTS;
        // Each writer makes two writes a round, so every document passes
        // `COMPACTION_OP_THRESHOLD` while others are still writing.
        const ROUNDS: usize = 140;

        let dir = tempfile::tempdir().unwrap();
        let (db, store, first, ws) = fresh_db_store(dir.path());
        let mut documents = vec![first];
        for _ in 1..DOCUMENTS {
            let ctx = ContextId::new();
            store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            documents.push(ctx);
        }
        let shared: Vec<BlockId> = documents
            .iter()
            .map(|&ctx| {
                store
                    .insert_block(ctx, None, None, Role::User, BlockKind::Text, "", Status::Done, ContentType::Plain)
                    .unwrap()
            })
            .collect();

        let start = std::sync::Barrier::new(WRITERS + 1);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..WRITERS)
                .map(|w| {
                    let (store, start) = (&store, &start);
                    let (ctx, shared) = (documents[w % DOCUMENTS], shared[w % DOCUMENTS]);
                    scope.spawn(move || {
                        start.wait();
                        let mut after = shared;
                        for n in 0..ROUNDS {
                            store.append_text(ctx, &shared, &format!("<{w}:{n}>")).unwrap();
                            after = store
                                .insert_block(ctx, None, Some(&after), Role::User, BlockKind::Text,
                                    format!("{w}:{n}"), Status::Done, ContentType::Plain)
                                .unwrap();
                        }
                    })
                })
                .collect();
            scope.spawn(|| {
                start.wait();
                let mut seen = [0; DOCUMENTS];
                while !done.load(Ordering::SeqCst) {
                    for (ctx, seen) in documents.iter().zip(&mut seen) {
                        let blocks = store.block_snapshots(*ctx).unwrap();
                        assert!(blocks.len() >= *seen, "a reader saw a block disappear");
                        *seen = blocks.len();
                    }
                }
            });
            let results: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
            done.store(true, Ordering::SeqCst);
            for result in results {
                result.unwrap();
            }
        });

        let check = |store: &BlockStore| {
            for (d, &ctx) in documents.iter().enumerate() {
                let blocks = store.block_snapshots(ctx).unwrap();
                assert_eq!(blocks.len(), 1 + 2 * ROUNDS, "document {d}");
                let text = &blocks.iter().find(|b| b.id == shared[d]).unwrap().content;
                assert_eq!(text.matches('<').count(), 2 * ROUNDS, "document {d}");
                for w in [d, d + DOCUMENTS] {
                    let appended: Vec<usize> = text
                        .split(['<', '>'])
                        .filter_map(|token| token.strip_prefix(&format!("{w}:")))
                        .map(|n| n.parse().unwrap())
                        .collect();
                    assert_eq!(appended, (0..ROUNDS).collect::<Vec<_>>(), "writer {w} appends");
                    let inserted: Vec<usize> = blocks
                        .iter()
                        .filter_map(|b| b.content.strip_prefix(&format!("{w}:")))
                        .map(|n| n.parse().unwrap())
                        .collect();
                    assert_eq!(inserted, (0..ROUNDS).collect::<Vec<_>>(), "writer {w} inserts");
                }
            }
        };
        check(&store);
        for &ctx in &documents {
            assert!(
                db.lock().load_latest_snapshot(ctx).unwrap().is_some(),
                "the run is meant to cross a compaction"
            );
        }
        drop(store);
        check(&drop_and_reload(db, ws));
    }

    // ====================================================================
    // 3. Compaction
    // ====================================================================

    #[test]
    fn test_compaction_trigger_at_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, _ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();

        // 500 more appends → total 501 journal entries (insert + 500 appends)
        // This exceeds COMPACTION_OP_THRESHOLD (500).
        for i in 0..500 {
            let ch = (b'a' + (i % 26) as u8) as char;
            store.append_text(ctx, &block_id, &ch.to_string()).unwrap();
        }

        let db_guard = db.lock();

        // Snapshot should exist
        let snap = db_guard.load_latest_snapshot(ctx).unwrap();
        assert!(snap.is_some(), "snapshot should exist after compaction");
        let snap = snap.unwrap();

        // Remaining oplog entries should be only those written after compaction
        let remaining = db_guard.load_oplog_since(ctx, 0).unwrap();
        assert!(
            remaining.len() < 10,
            "oplog should be truncated after compaction, got {} entries",
            remaining.len()
        );

        // All remaining entries should have seq > snap.seq
        for (seq, _) in &remaining {
            assert!(
                *seq > snap.seq,
                "remaining oplog entry seq {} should be > snapshot seq {}",
                seq,
                snap.seq
            );
        }
    }

    #[test]
    fn test_compaction_preserves_state() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();

        // 600 appends — triggers compaction (601 total > 500 threshold)
        let expected: String = (0..600).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        for ch in expected.chars() {
            store.append_text(ctx, &block_id, &ch.to_string()).unwrap();
        }

        let content_before = store.get_content(ctx).unwrap();
        assert_eq!(content_before, expected);

        drop(store);

        let store2 = drop_and_reload(db, ws);
        let content_after = store2.get_content(ctx).unwrap();
        assert_eq!(
            content_after, expected,
            "compacted + post-compaction ops should all survive reload"
        );
    }

    #[test]
    fn test_block_order_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        // Insert 5 blocks, recording the order
        let mut ids = Vec::new();
        let mut prev: Option<BlockId> = None;
        for i in 0..5 {
            let bid = store
                .insert_block(
                    ctx,
                    None,
                    prev.as_ref(),
                    Role::User,
                    BlockKind::Text,
                    format!("block-{}", i),
                    Status::Done,
                    ContentType::Plain,
                )
                .unwrap();
            ids.push(bid);
            prev = Some(bid);
        }

        let order_before: Vec<BlockId> = store
            .block_snapshots(ctx)
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();

        drop(store);

        let store2 = drop_and_reload(db, ws);
        let order_after: Vec<BlockId> = store2
            .block_snapshots(ctx)
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();

        assert_eq!(
            order_before, order_after,
            "block order should be preserved across drop+reload"
        );

        // Verify content order too
        let blocks = store2.block_snapshots(ctx).unwrap();
        for (i, snap) in blocks.iter().enumerate() {
            assert_eq!(
                snap.content,
                format!("block-{}", i),
                "block {} content mismatch",
                i
            );
        }
    }

    /// `last_block_where` has to agree with a scan of `block_snapshots` in
    /// document order, which is what callers used before it existed.
    #[test]
    fn last_block_where_agrees_with_a_scan_in_document_order() {
        let dir = tempfile::tempdir().unwrap();
        let (_db, store, ctx, _ws) = fresh_db_store(dir.path());
        let is_user_text = |role: Role, kind: BlockKind| role == Role::User && kind == BlockKind::Text;

        assert!(store.last_block_where(ctx, |_| true).unwrap().is_none(), "an empty document has no last block");

        let mut prev: Option<BlockId> = None;
        let mut ids = Vec::new();
        for (i, role) in [Role::User, Role::Model, Role::User, Role::Model].into_iter().enumerate() {
            let id = store
                .insert_block(ctx, None, prev.as_ref(), role, BlockKind::Text, format!("b{i}"), Status::Done, ContentType::Plain)
                .unwrap();
            ids.push(id);
            prev = Some(id);
        }
        let scan = |store: &BlockStore| {
            store
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .rev()
                .find(|b| is_user_text(b.role, b.kind))
                .map(|b| (b.id, b.content))
        };
        let direct = |store: &BlockStore| {
            store
                .last_block_where(ctx, |h| is_user_text(h.role, h.kind))
                .unwrap()
                .map(|b| (b.id, b.content))
        };
        assert_eq!(direct(&store), scan(&store));
        assert_eq!(direct(&store).unwrap().0, ids[2], "the later user block, not the model block after it");

        // Moving the first user block to the end changes document order
        // without changing any block id, so id order and document order differ.
        store.move_block(ctx, &ids[0], Some(&ids[3])).unwrap();
        assert_eq!(direct(&store), scan(&store));
        assert_eq!(direct(&store).unwrap().0, ids[0]);

        store.delete_block(ctx, &ids[0]).unwrap();
        assert_eq!(direct(&store), scan(&store));
        assert_eq!(direct(&store).unwrap().0, ids[2], "a deleted block is not a candidate");
    }

    /// T8 (design §8 Phase 3) — the locked ordering+tick regression, exercised
    /// through the REAL restore path (load_from_db → from_snapshot → apply_ops
    /// per oplog row). `test_block_order_preserved` never appends after reload —
    /// the exact gap this pins. A fresh append after reload must (a) sort LAST in
    /// the ordered log (successor-derived order key beats any stale next_tick) and
    /// (b) stamp a tick strictly greater than every pre-reload tick (apply_ops
    /// restores the tick high-water, §2.3). Both fail under the old tick-driven
    /// calc_order_key + stale-counter behavior.
    #[test]
    fn test_reload_then_append_sorts_last() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        // A handful of structural inserts seed the keyspace and the tick lane.
        let mut seed_ids = Vec::new();
        let mut prev: Option<BlockId> = None;
        for i in 0..5 {
            let bid = store
                .insert_block(
                    ctx, None, prev.as_ref(), Role::User, BlockKind::Text,
                    format!("seed-{}", i), Status::Done, ContentType::Plain,
                )
                .unwrap();
            seed_ids.push(bid);
            prev = Some(bid);
        }

        // Force compaction: 500 appends to the first block pushes the op count
        // past COMPACTION_OP_THRESHOLD and writes a snapshot row.
        let first = seed_ids[0];
        for i in 0..500 {
            let ch = (b'a' + (i % 26) as u8) as char;
            store.append_text(ctx, &first, &ch.to_string()).unwrap();
        }
        {
            let db_guard = db.lock();
            let snap = db_guard.load_latest_snapshot(ctx).unwrap();
            assert!(snap.is_some(), "500+ ops must have written a snapshot");
        }

        // More STRUCTURAL inserts AFTER compaction — these live in the oplog past
        // the snapshot, so the reload path must replay them via apply_ops (the
        // arm that restores next_tick, §2.3).
        for i in 0..3 {
            let bid = store
                .insert_block(
                    ctx, None, prev.as_ref(), Role::User, BlockKind::Text,
                    format!("post-compact-{}", i), Status::Done, ContentType::Plain,
                )
                .unwrap();
            prev = Some(bid);
        }

        // Record the pre-reload ordering and the max tick across all live blocks.
        let snaps_before = store.block_snapshots(ctx).unwrap();
        let order_before: Vec<BlockId> = snaps_before.iter().map(|s| s.id).collect();
        let max_tick_before = snaps_before
            .iter()
            .filter_map(|s| s.tick)
            .max()
            .expect("blocks carry ticks");

        drop(store); // destroy in-memory state — only the DB survives

        // Reload through the REAL path, then append a fresh block.
        let store2 = drop_and_reload(db, ws);

        // Sanity: the reload reconstructed every pre-reload block in order.
        let order_reloaded: Vec<BlockId> = store2
            .block_snapshots(ctx)
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            order_before, order_reloaded,
            "reload must reconstruct the pre-reload ordering exactly"
        );

        let tail = store2.last_block_id(ctx).expect("store has a tail after reload");
        let appended = store2
            .insert_block(
                ctx, None, Some(&tail), Role::User, BlockKind::Text,
                "appended-after-reload", Status::Done, ContentType::Plain,
            )
            .unwrap();

        // (a) The fresh append sorts LAST — successor order key, not a stale
        //     tick-derived mid-document key.
        let snaps_after = store2.block_snapshots(ctx).unwrap();
        assert_eq!(
            snaps_after.last().map(|s| s.id),
            Some(appended),
            "a post-reload append must sort last in the ordered log; \
             ordering = {:?}",
            snaps_after.iter().map(|s| s.content.clone()).collect::<Vec<_>>(),
        );

        // (b) The fresh append's tick strictly exceeds every pre-reload tick —
        //     apply_ops restored the tick high-water across the snapshot boundary.
        let appended_tick = snaps_after
            .iter()
            .find(|s| s.id == appended)
            .and_then(|s| s.tick)
            .expect("the appended block carries a tick");
        assert!(
            appended_tick > max_tick_before,
            "post-reload append tick {:?} must exceed pre-reload max tick {:?}",
            appended_tick, max_tick_before,
        );
    }

    // 6. Forks

    #[test]
    fn test_fork_creates_clean_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, _ws) = fresh_db_store(dir.path());

        store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "original block 1", Status::Done, ContentType::Plain,
            )
            .unwrap();
        store
            .insert_block(
                ctx, None, None, Role::Model, BlockKind::Text,
                "original block 2", Status::Done, ContentType::Plain,
            )
            .unwrap();

        let fork_id = ContextId::new();
        store.fork_document(ctx, fork_id).unwrap();

        let db_guard = db.lock();

        // Fork should have a snapshot
        let snap = db_guard.load_latest_snapshot(fork_id).unwrap();
        assert!(snap.is_some(), "forked doc should have a snapshot");

        // Fork should have NO oplog entries
        let oplog = db_guard.load_oplog_since(fork_id, 0).unwrap();
        assert!(
            oplog.is_empty(),
            "forked doc should have empty oplog, got {} entries",
            oplog.len()
        );

        // Verify the snapshot contains the right content. The row carries
        // only `state`, so the text comes from decoding it — which is the
        // whole reason there is no second copy to check against.
        let snap = snap.unwrap();
        let store_snapshot = codec::decode::<StoreSnapshot>(&snap.state)
            .expect("a fork snapshot must decode");
        let text = BlockDocument::from_snapshot(store_snapshot, PrincipalId::system())
            .expect("a decoded fork snapshot must rebuild")
            .full_text();
        assert!(text.contains("original block 1"), "fork snapshot missing block 1: {text:?}");
        assert!(text.contains("original block 2"), "fork snapshot missing block 2: {text:?}");
    }

    // Declared-Diff validation on Done

    /// Insert `content` as a `Diff`-typed Running block, flip it to Done, and
    /// return the Error children the validator attached.
    fn diff_errors_after_done(content: &str) -> Vec<BlockSnapshot> {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let block = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Tool,
                BlockKind::Text,
                content,
                Status::Running,
                ContentType::Diff,
            )
            .unwrap();
        store.set_status(ctx, &block, Status::Done).unwrap();
        store
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .filter(|b| b.kind == BlockKind::Error && b.parent_id == Some(block))
            .collect()
    }

    #[test]
    fn a_valid_diff_block_attaches_no_errors_on_done() {
        let text = kaijutsu_diff::fixtures::read("canonical/multi_file.diff");
        assert!(
            diff_errors_after_done(&text).is_empty(),
            "a canonical fixture must validate clean — the app and the kernel \
             share this corpus precisely so they cannot invent divergent dialects"
        );
    }

    #[test]
    fn a_declared_diff_that_does_not_parse_attaches_a_visible_error() {
        // The whole point of the arm: this block was NOT produced by
        // `diff_block` (which refuses) — it is what a hand-rolled create or a
        // concurrent content/content_type race leaves behind.
        let errors = diff_errors_after_done("this is not a diff at all\n");
        assert_eq!(errors.len(), 1, "expected exactly one parse error child");
        let err = errors[0].error.as_ref().expect("Error block carries payload");
        assert_eq!(err.category, kaijutsu_types::ErrorCategory::Parse);
        assert_eq!(err.code.as_deref(), Some("diff.ExpectedFileHeader"));
        assert_eq!(
            err.span.as_ref().map(|s| s.line),
            Some(1),
            "the diagnostic must point at the offending line, not line 0"
        );
        assert!(
            errors[0].content.contains("Diff parse error"),
            "summary should read as a diff problem: {:?}",
            errors[0].content
        );
    }

    /// The dialect rejects binary patches loudly (`DiffError::BinaryPatch`),
    /// and that rejection must reach the reader as an Error child rather than
    /// being swallowed as "well, it's still text".
    #[test]
    fn a_binary_patch_declared_as_a_diff_is_reported() {
        let text = kaijutsu_diff::fixtures::read("invalid/binary_git.diff");
        let errors = diff_errors_after_done(&text);
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].error.as_ref().unwrap().code.as_deref(),
            Some("diff.BinaryPatch"),
        );
    }

    /// A validation whose Error block cannot be written says so.
    #[test]
    fn a_refused_error_block_fails_validation() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let block = store
            .insert_block(ctx, None, None, Role::Tool, BlockKind::Text, "not a diff\n", Status::Done, ContentType::Diff)
            .unwrap();

        store.arm_accept_fault(1);
        let result = store.validate_content_and_attach_errors(ctx, &block);

        assert!(result.is_err(), "the Error block was not written: {result:?}");
    }

    /// Re-running the validator over an unchanged bad block must not stack a
    /// second identical Error child — the dedup path is shared with Abc/Svg,
    /// but nothing pinned it for Diff.
    #[test]
    fn revalidating_an_unchanged_bad_diff_does_not_duplicate_the_error() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let block = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Tool,
                BlockKind::Text,
                "not a diff\n",
                Status::Running,
                ContentType::Diff,
            )
            .unwrap();
        store.set_status(ctx, &block, Status::Done).unwrap();
        store
            .validate_content_and_attach_errors(ctx, &block)
            .unwrap();

        let errors: Vec<_> = store
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .filter(|b| b.kind == BlockKind::Error && b.parent_id == Some(block))
            .collect();
        assert_eq!(errors.len(), 1, "validation must be idempotent");
    }

    // create_document reconciles matching DB rows and rejects divergent doc_kind/workspace/path.

    /// 5. A matching row already in the DB (same id, kind, path=None) is the
    ///    genuine benign-recovery case: `create_document` must still return
    ///    `Ok` and the in-memory entry must exist. `test_apply_ops_persists_to_db`
    ///    already depends on this staying `Ok` — this test pins it directly.
    #[test]
    fn create_document_recovers_when_db_row_matches() {
        use crate::kernel_db::{DocumentRow, KernelDb};
        use kaijutsu_types::now_millis;

        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = {
            let db_guard = db.lock();
            db_guard.get_or_create_default_workspace(creator).unwrap()
        };

        let ctx = ContextId::new();
        {
            let db_guard = db.lock();
            db_guard
                .insert_document(&DocumentRow {
                    document_id: ctx,
                    workspace_id: ws_id,
                    doc_kind: DocumentKind::Conversation,
                    language: None,
                    path: None,
                    created_at: now_millis() as i64,
                    created_by: creator,
                })
                .unwrap();
        }

        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .expect("matching DB row must recover, not error");
        assert!(store.get(ctx).is_some(), "recovered document must be resident in memory");
    }

    /// 6. A DB row with the SAME id but a DIFFERENT `doc_kind` is divergence,
    ///    not benign duplication — `create_document` must return
    ///    `DocumentDiverged` and must NOT insert the in-memory entry.
    #[test]
    fn create_document_errors_on_diverged_kind() {
        use crate::kernel_db::{DocumentRow, KernelDb};
        use kaijutsu_types::now_millis;

        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = {
            let db_guard = db.lock();
            db_guard.get_or_create_default_workspace(creator).unwrap()
        };

        let ctx = ContextId::new();
        {
            let db_guard = db.lock();
            db_guard
                .insert_document(&DocumentRow {
                    document_id: ctx,
                    workspace_id: ws_id,
                    doc_kind: DocumentKind::File, // diverges from Conversation below
                    language: None,
                    path: None,
                    created_at: now_millis() as i64,
                    created_by: creator,
                })
                .unwrap();
        }

        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        let err = store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap_err();
        assert!(
            matches!(err, BlockStoreError::DocumentDiverged { id, .. } if id == ctx),
            "expected DocumentDiverged({ctx}), got: {err}"
        );
        assert!(
            store.get(ctx).is_none(),
            "a diverged document must not be inserted into memory"
        );
    }

    // Atomic doc row + first op commit, and boot sweep of orphaned File documents.

    /// A db-backed store plus the workspace id its rows belong to.
    fn store_with_db() -> (Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>, WorkspaceId, BlockStore) {
        use crate::kernel_db::KernelDb;

        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = {
            let db_guard = db.lock();
            db_guard.get_or_create_default_workspace(creator).unwrap()
        };
        let store = BlockStore::with_db(db.clone(), ws_id, creator);
        (db, ws_id, store)
    }

    /// `journal_op` must commit `append_op` and `touch_context_activity`
    /// together as one transaction, not as two separate autocommit
    /// statements. Counts SQLite commits via `commit_hook` around a single
    /// streamed text append, the hot path: a turn takes it once per delta.
    #[test]
    fn append_text_commits_once_not_twice() {
        use std::sync::atomic::AtomicUsize;

        let (db, _ws_id, store) = store_with_db();
        let ctx = ContextId::new();
        let block_id = store
            .create_document_with_block(
                ctx,
                PrincipalId::system(),
                DocumentKind::File,
                None,
                Role::System,
                BlockKind::Text,
                "start",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let commits = Arc::new(AtomicUsize::new(0));
        {
            let counter = commits.clone();
            db.lock()
                .conn_for_test_mut()
                .commit_hook(Some(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    false
                }))
                .unwrap();
        }

        store.append_text_as(ctx, &block_id, " more", None).unwrap();

        assert_eq!(
            commits.load(Ordering::SeqCst),
            1,
            "one journaled append must be one SQLite commit"
        );
    }

    /// Write a `documents` row with no snapshot and no oplog — the shape a
    /// dropped first op leaves behind.
    fn insert_contentless_doc(
        db: &Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        ws_id: WorkspaceId,
        kind: DocumentKind,
    ) -> ContextId {
        use crate::kernel_db::DocumentRow;
        use kaijutsu_types::now_millis;

        let ctx = ContextId::new();
        db.lock()
            .insert_document(&DocumentRow {
                document_id: ctx,
                workspace_id: ws_id,
                doc_kind: kind,
                language: None,
                path: None,
                created_at: now_millis() as i64,
                created_by: PrincipalId::system(),
            })
            .unwrap();
        ctx
    }

    #[test]
    fn create_document_with_block_leaves_a_readable_document_after_a_restart() {
        let (db, ws_id, store) = store_with_db();
        let ctx = ContextId::new();

        store
            .create_document_with_block(
                ctx,
                PrincipalId::system(),
                DocumentKind::File,
                Some("rust".to_string()),
                Role::System,
                BlockKind::Text,
                "fn main() {}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // The op is on disk, not merely in memory: a cold store replays it.
        let reloaded = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        reloaded.load_from_db().unwrap();
        let blocks = reloaded.block_snapshots(ctx).unwrap();
        assert_eq!(blocks.len(), 1, "the first block must survive the restart");
        assert_eq!(blocks[0].content, "fn main() {}");
    }

    #[test]
    fn create_document_with_block_refuses_a_resident_document() {
        let (_db, _ws_id, store) = store_with_db();
        let ctx = ContextId::new();

        let make = |content: &str| {
            store.create_document_with_block(
                ctx,
                PrincipalId::system(),
                DocumentKind::File,
                None,
                Role::System,
                BlockKind::Text,
                content,
                Status::Done,
                ContentType::Plain,
            )
        };
        make("first").unwrap();
        let err = make("second").unwrap_err();

        assert!(
            matches!(err, BlockStoreError::DocumentAlreadyExists(id) if id == ctx),
            "expected DocumentAlreadyExists({ctx}), got: {err}"
        );
        let blocks = store.block_snapshots(ctx).unwrap();
        assert_eq!(blocks.len(), 1, "the refused call must not append a second block");
        assert_eq!(blocks[0].content, "first");
    }

    /// A row already persisted at this id, but not resident, is the benign
    /// recovery `create_document` performs — the block is journaled onto the
    /// existing row rather than refused.
    #[test]
    fn create_document_with_block_journals_onto_a_persisted_row() {
        let (db, ws_id, _store) = store_with_db();
        let ctx = insert_contentless_doc(&db, ws_id, DocumentKind::File);

        let store = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        store
            .create_document_with_block(
                ctx,
                PrincipalId::system(),
                DocumentKind::File,
                None,
                Role::System,
                BlockKind::Text,
                "recovered",
                Status::Done,
                ContentType::Plain,
            )
            .expect("a matching persisted row must recover, not error");

        let reloaded = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        reloaded.load_from_db().unwrap();
        let blocks = reloaded.block_snapshots(ctx).unwrap();
        assert_eq!(blocks.len(), 1, "the op must be journaled onto the existing row");
        assert_eq!(blocks[0].content, "recovered");
    }

    /// The boot sweep: a File document with no snapshot and no oplog holds no
    /// content, so its row goes rather than failing every future read of that
    /// path with "exists but has no blocks".
    #[test]
    fn load_from_db_deletes_a_contentless_file_document() {
        let (db, ws_id, _store) = store_with_db();
        let ctx = insert_contentless_doc(&db, ws_id, DocumentKind::File);

        let store = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        store.load_from_db().unwrap();

        assert!(store.get(ctx).is_none(), "the swept document must not be resident");
        assert!(
            db.lock().get_document(ctx).unwrap().is_none(),
            "the swept document's row must be deleted"
        );
    }

    /// A swap marker is the durable evidence of an unflushed edit. The sweep
    /// keeps the row it points at rather than throwing that work away.
    #[test]
    fn load_from_db_keeps_a_contentless_file_document_with_a_swap_marker() {
        let (db, ws_id, _store) = store_with_db();

        // The path must be one the file cache would key to this document.
        let path = "/home/player/src/kaijutsu/unflushed.rs";
        let ctx = crate::file_tools::cache::file_context_id(path);
        {
            use crate::kernel_db::DocumentRow;
            use kaijutsu_types::now_millis;
            let db_guard = db.lock();
            db_guard
                .insert_document(&DocumentRow {
                    document_id: ctx,
                    workspace_id: ws_id,
                    doc_kind: DocumentKind::File,
                    language: None,
                    path: None,
                    created_at: now_millis() as i64,
                    created_by: PrincipalId::system(),
                })
                .unwrap();
            db_guard.record_dirty_file_buffer(path, ctx, None).unwrap();
        }

        let store = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        store.load_from_db().unwrap();

        assert!(
            db.lock().get_document(ctx).unwrap().is_some(),
            "a document with an unflushed swap marker must survive the sweep"
        );
        assert!(store.get(ctx).is_some(), "the kept document must still load");
    }

    /// A persisted row whose oplog this store cannot replay is refused before
    /// anything is written beside it.
    #[test]
    fn create_document_with_block_refuses_a_persisted_row_that_already_has_an_oplog() {
        let (db, ws_id, _store) = store_with_db();
        let ctx = insert_contentless_doc(&db, ws_id, DocumentKind::File);
        db.lock().append_op(ctx, 1, b"an op this store never replayed").unwrap();

        let store = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        let err = store
            .create_document_with_block(
                ctx,
                PrincipalId::system(),
                DocumentKind::File,
                None,
                Role::System,
                BlockKind::Text,
                "clobber",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap_err();

        assert!(
            matches!(err, BlockStoreError::CorruptOplog { seq: 1, .. }),
            "expected the unreplayable op to be named, got: {err}"
        );
        assert_eq!(
            db.lock().load_oplog_since(ctx, 0).unwrap().len(),
            1,
            "the existing op must be untouched"
        );
    }

    /// Deleting a `documents` row CASCADEs to `contexts`. A File document
    /// carrying a context row is not a file-cache document, and the sweep must
    /// never be what takes that context away.
    #[test]
    fn load_from_db_keeps_a_contentless_file_document_a_context_depends_on() {
        use crate::kernel_db::ContextRow;
        use kaijutsu_types::{ContextState, now_millis};

        let (db, ws_id, _store) = store_with_db();
        let ctx = insert_contentless_doc(&db, ws_id, DocumentKind::File);
        db.lock()
            .insert_context(&ContextRow {
                context_id: ctx,
                label: None,
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: now_millis() as i64,
                created_by: PrincipalId::system(),
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(ws_id),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            })
            .unwrap();

        let store = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        store.load_from_db().unwrap();

        assert!(
            db.lock().get_context(ctx).unwrap().is_some(),
            "the sweep must not cascade a context row away"
        );
        assert!(
            db.lock().get_document(ctx).unwrap().is_some(),
            "and the document row it depends on must survive"
        );
    }

    /// The sweep is scoped to File documents. A Conversation document with no
    /// blocks yet is an ordinary empty context, not damage.
    #[test]
    fn load_from_db_leaves_a_blockless_conversation_document_alone() {
        let (db, ws_id, _store) = store_with_db();
        let ctx = insert_contentless_doc(&db, ws_id, DocumentKind::Conversation);

        let store = BlockStore::with_db(db.clone(), ws_id, PrincipalId::system());
        store.load_from_db().unwrap();

        assert!(
            db.lock().get_document(ctx).unwrap().is_some(),
            "a blockless Conversation document must survive the sweep"
        );
        assert!(store.get(ctx).is_some(), "and must still be resident");
    }

    // Change feed text mutation classification tests

    /// What a classified text event says happened, flattened for assertions.
    #[derive(Debug, PartialEq, Eq)]
    enum SeenChange {
        Appended { suffix: String, version: u64 },
        Replaced { content: String, version: u64 },
    }

    /// Pull every classified text event a subscription has queued (ignoring
    /// any other `BlockFlow` variant on the same subscription).
    fn drain_text_changes(
        sub: &mut crate::flows::Subscription<BlockFlow>,
        block_id: &BlockId,
    ) -> Vec<SeenChange> {
        let mut seen = Vec::new();
        while let Some(msg) = sub.try_recv() {
            match msg.payload {
                BlockFlow::TextAppended {
                    block_id: id,
                    suffix,
                    version,
                    ..
                } if id == *block_id => seen.push(SeenChange::Appended {
                    suffix: suffix.to_string(),
                    version,
                }),
                BlockFlow::TextReplaced {
                    block_id: id,
                    content,
                    version,
                    ..
                } if id == *block_id => seen.push(SeenChange::Replaced {
                    content: content.to_string(),
                    version,
                }),
                _ => {}
            }
        }
        seen
    }

    /// A context with one empty text block, and a subscription drained of the
    /// insert event.
    fn feed_fixture() -> (
        BlockStore,
        crate::flows::Subscription<BlockFlow>,
        ContextId,
        BlockId,
    ) {
        let (store, bus) = store_with_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        while sub.try_recv().is_some() {}
        (store, sub, ctx, block_id)
    }

    /// The predicate itself, in the four shapes that matter. Coordinates only —
    /// no function or tool ever enters this decision (rules 4 and 5).
    #[test]
    fn classify_text_edit_reads_coordinates_only() {
        // An insert at the end with nothing deleted is the append.
        assert_eq!(classify_text_edit(5, 5, 0), TextChange::Appended);
        // Into an empty block, the end is position 0.
        assert_eq!(classify_text_edit(0, 0, 0), TextChange::Appended);
        // Anywhere before the end is not.
        assert_eq!(classify_text_edit(5, 4, 0), TextChange::Replaced);
        assert_eq!(classify_text_edit(5, 0, 0), TextChange::Replaced);
        // A delete is never an append, not even one that ends at the tail.
        assert_eq!(classify_text_edit(5, 5, 1), TextChange::Replaced);
        assert_eq!(classify_text_edit(5, 0, 5), TextChange::Replaced);
    }

    /// `append_text_as` claims append-by-construction rather than measuring the
    /// before-length on every streamed token. This is the test that keeps the
    /// claim honest: the suffix it publishes must be exactly what the text
    /// engine actually added.
    #[tokio::test]
    async fn append_emits_exact_suffix() {
        let (store, mut sub, ctx, block_id) = feed_fixture();

        let mut expected = String::new();
        for chunk in ["Hello", ", ", "世界", "!"] {
            store.append_text(ctx, &block_id, chunk).unwrap();
            let seen = drain_text_changes(&mut sub, &block_id);
            let version = store.version(ctx).unwrap();
            assert_eq!(
                seen,
                vec![SeenChange::Appended {
                    suffix: chunk.to_string(),
                    version,
                }],
                "an append must publish exactly the characters it added"
            );
            expected.push_str(chunk);
        }

        let text = store
            .get_block_snapshot(ctx, &block_id)
            .unwrap()
            .unwrap()
            .content;
        assert_eq!(text, expected);
    }

    /// The MCP `block_append` shape: an *edit* whose position is the current
    /// character count. A provenance rule would call this a splice; the
    /// coordinates say append, and the coordinates are right.
    #[tokio::test]
    async fn edit_at_the_end_is_an_append() {
        let (store, mut sub, ctx, block_id) = feed_fixture();
        store.append_text(ctx, &block_id, "日本語").unwrap();
        let _ = drain_text_changes(&mut sub, &block_id);

        let len = store
            .get_block_snapshot(ctx, &block_id)
            .unwrap()
            .unwrap()
            .content
            .chars()
            .count();
        store.edit_text(ctx, &block_id, len, "です", 0).unwrap();

        assert_eq!(
            drain_text_changes(&mut sub, &block_id),
            vec![SeenChange::Appended {
                suffix: "です".to_string(),
                version: store.version(ctx).unwrap(),
            }],
            "an edit landing at the character count is an append, whatever tool made it"
        );
    }

    /// Every non-append shape publishes the whole after-text. The mid-insert
    /// case is the one that corrupts a client if it is called an append.
    #[tokio::test]
    async fn non_append_edits_publish_the_whole_text() {
        for (before, pos, insert, delete, after) in [
            // insert in the middle
            ("abcdef", 3, "XY", 0, "abcXYdef"),
            // insert at the very start
            ("abcdef", 0, "Z", 0, "Zabcdef"),
            // pure delete at the tail — ends at the length, still not an append
            ("abcdef", 4, "", 2, "abcd"),
            // splice: delete and insert together
            ("abcdef", 1, "QQ", 3, "aQQef"),
            // a replace that keeps the character count — the case a
            // count-comparing client reports as "no change" (rule 19)
            ("abcdef", 0, "ABC", 3, "ABCdef"),
        ] {
            let (store, mut sub, ctx, block_id) = feed_fixture();
            store.append_text(ctx, &block_id, before).unwrap();
            let _ = drain_text_changes(&mut sub, &block_id);

            store
                .edit_text(ctx, &block_id, pos, insert, delete)
                .unwrap();

            let text = store
                .get_block_snapshot(ctx, &block_id)
                .unwrap()
                .unwrap()
                .content;
            assert_eq!(text, after, "fixture disagrees with the text engine");
            assert_eq!(
                drain_text_changes(&mut sub, &block_id),
                vec![SeenChange::Replaced {
                    content: after.to_string(),
                    version: store.version(ctx).unwrap(),
                }],
                "edit(pos={pos}, insert={insert:?}, delete={delete}) must publish the after-text"
            );
        }
    }

    /// The property the whole feed exists for: a subscriber that only appends
    /// suffixes and swaps in replacements — never touching operation bytes —
    /// ends up with the kernel's text, character for character. Multibyte
    /// throughout, because the addressing is characters and the trap is bytes.
    #[tokio::test]
    async fn replaying_classified_events_reproduces_the_text() {
        let (store, mut sub, ctx, block_id) = feed_fixture();
        let mut mirror = String::new();
        let mut last_version = 0u64;

        // A deliberately mixed sequence: streaming appends, a correction in the
        // middle, a deletion, an append onto the corrected text.
        store.append_text(ctx, &block_id, "こんにちは").unwrap();
        store.append_text(ctx, &block_id, "、世界").unwrap();
        store.edit_text(ctx, &block_id, 0, "はい、", 0).unwrap();
        store.edit_text(ctx, &block_id, 3, "", 5).unwrap();
        store.append_text(ctx, &block_id, "！").unwrap();
        store.edit_text(ctx, &block_id, 2, "🎵", 1).unwrap();

        for change in drain_text_changes(&mut sub, &block_id) {
            match change {
                SeenChange::Appended { suffix, version } => {
                    mirror.push_str(&suffix);
                    assert!(
                        version > last_version,
                        "versions must strictly increase: {version} after {last_version}"
                    );
                    last_version = version;
                }
                SeenChange::Replaced { content, version } => {
                    mirror = content;
                    assert!(
                        version > last_version,
                        "versions must strictly increase: {version} after {last_version}"
                    );
                    last_version = version;
                }
            }
        }

        let (blocks, version) = store.query_versioned(ctx, &BlockQuery::All).unwrap();
        assert_eq!(
            mirror, blocks[0].content,
            "replaying the classified feed must reproduce the kernel's text exactly"
        );
        assert_eq!(
            version, last_version,
            "the version a snapshot reports must be the version the last event delivered"
        );
    }

    /// `query_versioned` is what joins a snapshot to the feed, so its version
    /// must be the same counter the events carry — and must move with every
    /// mutation, text or not.
    #[tokio::test]
    async fn query_versioned_tracks_every_mutation() {
        let (store, _sub, ctx, block_id) = feed_fixture();

        let (_, v0) = store.query_versioned(ctx, &BlockQuery::All).unwrap();
        store.append_text(ctx, &block_id, "x").unwrap();
        let (_, v1) = store.query_versioned(ctx, &BlockQuery::All).unwrap();
        store.set_status(ctx, &block_id, Status::Done).unwrap();
        let (blocks, v2) = store.query_versioned(ctx, &BlockQuery::All).unwrap();

        assert!(v0 < v1, "a text append must move the version");
        assert!(v1 < v2, "a status change must move the version too");
        assert_eq!(
            v2,
            store.version(ctx).unwrap(),
            "the versioned query must report the same counter as `version`"
        );
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content, "x");
        assert_eq!(blocks[0].status, Status::Done);
    }

    // Compose drafts as blocks

    #[test]
    fn compose_selection_create_keeps_ownership() { assert_compose_selection("create"); }

    #[test]
    fn compose_selection_edit_keeps_ownership() { assert_compose_selection("edit"); }

    #[test]
    fn compose_selection_consume_keeps_ownership() { assert_compose_selection("consume"); }

    fn assert_compose_selection(action: &'static str) {
        let (store, _bus, db, _dir) = store_with_db_and_flows();
        let store = Arc::new(store);
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        if action != "create" {
            store.edit_draft(ctx, me, 0, "hello", 0).unwrap();
        }
        let (selected_tx, selected_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *store.after_compose_selection.lock() = Some(Box::new(move || {
            selected_tx.send(()).unwrap();
            release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        }));
        let writer = store.clone();
        let first = std::thread::spawn(move || match action {
            "create" => { writer.get_or_create_draft(ctx, me).unwrap(); }
            "edit" => { writer.edit_draft(ctx, me, 5, " world", 0).unwrap(); }
            "consume" => {
                let draft = writer.draft_for_submission(ctx, me).unwrap().unwrap();
                assert!(writer.consume_draft(&draft).unwrap());
            }
            _ => unreachable!(),
        });
        selected_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let held = matches!(store.documents.try_get_mut(&ctx), dashmap::try_result::TryResult::Locked);
        let contender = store.clone();
        let second = std::thread::spawn(move || {
            if action == "create" {
                contender.get_or_create_draft(ctx, me).unwrap();
            } else if action == "edit" {
                assert_eq!(contender.submit_draft(ctx, me, None).unwrap().1, "hello world");
            } else {
                assert!(matches!(contender.submit_draft(ctx, me, None), Err(BlockStoreError::NoDraft(..))));
            }
        });
        release_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        assert!(held, "{action} released the document after selecting its draft");
        let live = store.block_snapshots(ctx).unwrap();
        assert_eq!(live.len(), if matches!(action, "clear" | "consume") { 0 } else { 1 });
        let replayed = replay_journal(&db, ctx).blocks_ordered();
        assert_eq!(live.len(), replayed.len());
        for (a, b) in live.iter().zip(&replayed) { assert!(a.content_eq(b)); }
    }

    #[test]
    fn draft_consumption_ignores_unrelated_writes_and_journals_deletion() {
        let (store, bus, db, _dir) = store_with_db_and_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        let other = PrincipalId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let id = store.edit_draft(ctx, me, 0, "echo hi", 0).unwrap();
        let draft = store.draft_for_submission(ctx, me).unwrap().unwrap();
        store.edit_draft(ctx, other, 0, "other input", 0).unwrap();
        store.insert_block(ctx, None, None, Role::Tool, BlockKind::ToolResult,
            "output", Status::Done, ContentType::Plain).unwrap();
        let mut sub = bus.subscribe("block.>");
        assert!(store.consume_draft(&draft).unwrap());
        let version = store.version(ctx).unwrap();
        assert!(matches!(sub.try_recv().unwrap().payload, BlockFlow::Deleted { block_id, .. } if block_id == id));
        assert!(!store.consume_draft(&draft).unwrap(), "consumption is idempotent");
        assert_eq!(store.version(ctx).unwrap(), version);
        assert!(sub.try_recv().is_none(), "a stale token publishes no mutation");
        assert_eq!(store.draft_block(ctx, other).unwrap().unwrap().content, "other input");
        assert!(replay_journal(&db, ctx).get_block_snapshot(&id).is_none());
    }

    #[test]
    fn draft_consumption_rejects_generic_text_edits_promotion_and_reload() {
        for action in ["edit", "append", "promote", "reload"] {
            let (store, _bus, db, _dir) = store_with_db_and_flows();
            let ctx = ContextId::new();
            let me = PrincipalId::new();
            store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let id = store.edit_draft(ctx, me, 0, "echo hi", 0).unwrap();
            let draft = store.draft_for_submission(ctx, me).unwrap().unwrap();
            match action {
                "edit" => { store.edit_text(ctx, &id, 0, "echo hi", 7).unwrap(); }
                "append" => { store.append_text(ctx, &id, " later").unwrap(); }
                "promote" => { store.submit_draft(ctx, me, None).unwrap(); }
                "reload" => {
                    store.documents.remove(&ctx);
                    assert!(store.load_one_from_db(ctx).unwrap());
                }
                _ => unreachable!(),
            }
            let version = store.version(ctx).unwrap();
            assert!(!store.consume_draft(&draft).unwrap(), "{action} invalidates the captured revision");
            assert_eq!(store.version(ctx).unwrap(), version);
            assert!(store.get_block_snapshot(ctx, &id).unwrap().is_some());
            assert!(replay_journal(&db, ctx).get_block_snapshot(&id).is_some());
        }
    }

    /// The property the whole design exists for: **submit does not copy.**
    ///
    /// The old path read the draft, cleared it, and only then tried to author a
    /// block — so a failure or a crash after the clear destroyed what someone
    /// had typed. Here the block they typed into becomes the message, so there
    /// is no interval in which the text lives nowhere.
    #[test]
    fn submitting_a_draft_keeps_the_same_block() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let drafted = store.edit_draft(ctx, me, 0, "hello world", 0).unwrap();
        let (submitted, text) = store.submit_draft(ctx, me, None).unwrap();

        assert_eq!(
            submitted, drafted,
            "the submitted message must BE the drafted block, not a copy of it"
        );
        assert_eq!(text, "hello world");

        let snap = store.get_block_snapshot(ctx, &submitted).unwrap().unwrap();
        assert_eq!(snap.status, Status::Done);
        assert!(!snap.ephemeral, "a submitted message is no longer hidden");
        assert_eq!(snap.content, "hello world");
        assert_eq!(snap.role, Role::User);
    }

    /// An edge submitted alongside a draft lands on the same block, both
    /// fields set.
    #[test]
    fn submit_draft_stores_the_edge_on_the_promoted_block() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let edge_target = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "earlier reply",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        store.edit_draft(ctx, me, 0, "reply to that", 0).unwrap();
        let (submitted, _) = store
            .submit_draft(ctx, me, Some(InputEdge { block: edge_target, shown: Some(12) }))
            .unwrap();

        let snap = store.get_block_snapshot(ctx, &submitted).unwrap().unwrap();
        assert_eq!(snap.edge_block, Some(edge_target));
        assert_eq!(snap.edge_shown, Some(12));
    }

    /// No edge means both fields stay `None` — the common case, and the only
    /// one every client older than this feature can produce.
    #[test]
    fn submit_draft_without_an_edge_leaves_both_fields_none() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        store.edit_draft(ctx, me, 0, "no edge here", 0).unwrap();
        let (submitted, _) = store.submit_draft(ctx, me, None).unwrap();

        let snap = store.get_block_snapshot(ctx, &submitted).unwrap().unwrap();
        assert_eq!(snap.edge_block, None);
        assert_eq!(snap.edge_shown, None);
    }

    /// The kernel does not validate an edge: a block id the caller invents,
    /// naming nothing in this context (or any context), is stored exactly as
    /// given. The client is the authority on what it showed — the kernel's
    /// job is to carry the fact, not to referee it.
    #[test]
    fn submit_draft_stores_an_edge_naming_an_unknown_block_without_validation() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let nowhere = BlockId::new(ContextId::new(), PrincipalId::new(), 999);
        store.edit_draft(ctx, me, 0, "dangling edge", 0).unwrap();
        let (submitted, _) = store
            .submit_draft(ctx, me, Some(InputEdge { block: nowhere, shown: None }))
            .unwrap();

        let snap = store.get_block_snapshot(ctx, &submitted).unwrap().unwrap();
        assert_eq!(snap.edge_block, Some(nowhere));
        assert_eq!(snap.edge_shown, None);
    }

    /// A draft is invisible to the model until it is sent — checked on both
    /// flags independently, because submit clears them one at a time and a
    /// crash between the two must fail toward silence.
    #[test]
    fn a_draft_is_hidden_from_hydration_by_status_and_by_ephemeral() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let id = store.edit_draft(ctx, me, 0, "unsent thought", 0).unwrap();
        let snap = store.get_block_snapshot(ctx, &id).unwrap().unwrap();
        assert_eq!(snap.status, Status::Draft);
        assert!(snap.ephemeral);
    }

    /// An empty or whitespace-only draft is refused and left alone: a stray
    /// Enter must neither send nothing nor destroy what is sitting there.
    #[test]
    fn an_empty_draft_is_refused_without_being_cleared() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let id = store.edit_draft(ctx, me, 0, "   \n  ", 0).unwrap();
        assert!(matches!(
            store.submit_draft(ctx, me, None),
            Err(BlockStoreError::EmptyDraft(_))
        ));

        let snap = store.get_block_snapshot(ctx, &id).unwrap().unwrap();
        assert_eq!(snap.status, Status::Draft, "the draft survives a refused submit");
        assert_eq!(snap.content, "   \n  ");
    }

    /// Two players in one context each get their own draft. `BlockId` already
    /// carries the principal, so this needs no extra key — and it is the thing
    /// a single shared input document could never do.
    #[test]
    fn two_principals_hold_independent_drafts() {
        let (store, _bus) = store_with_flows();
        let ctx = ContextId::new();
        let ann = PrincipalId::new();
        let model = PrincipalId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        store.edit_draft(ctx, ann, 0, "mine", 0).unwrap();
        store.edit_draft(ctx, model, 0, "theirs", 0).unwrap();

        assert_eq!(
            store.draft_block(ctx, ann).unwrap().unwrap().content,
            "mine"
        );
        assert_eq!(
            store.draft_block(ctx, model).unwrap().unwrap().content,
            "theirs"
        );

        // Submitting one leaves the other alone and still a draft.
        store.submit_draft(ctx, ann, None).unwrap();
        assert!(store.draft_block(ctx, ann).unwrap().is_none());
        assert_eq!(
            store.draft_block(ctx, model).unwrap().unwrap().status,
            Status::Draft
        );
    }

    /// A draft is created at the tail when the player starts typing, but
    /// other blocks (a running turn's reply, a drift, a shell command) can
    /// land before the player presses Enter. `last_block_id` must name the
    /// last committed (non-draft) block so callers that anchor at the tail do
    /// not insert after an unsent draft, and `submit_draft` must move the
    /// promoted block after any non-draft blocks that landed after it so the
    /// sent message is always at the end of the committed log.
    #[test]
    fn submitting_a_draft_moves_it_after_blocks_inserted_while_typing_and_last_block_id_skips_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());
        let ann = PrincipalId::new();
        let coplayer = PrincipalId::new();

        let b0 = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "first prompt", Status::Done, ContentType::Plain,
            )
            .unwrap();
        let draft = store.edit_draft(ctx, ann, 0, "second prompt", 0).unwrap();

        assert_eq!(
            store.last_block_id(ctx),
            Some(b0),
            "last_block_id must skip unsent drafts so new blocks anchor at the committed tail"
        );

        // Even when a block is appended with `after: None` (landing after the
        // draft in raw key order) and another player also holds an unsent draft,
        // promoting `ann`'s draft moves it after the last non-draft block and
        // leaves the other player's unsent draft behind it.
        let b1 = store
            .insert_block(
                ctx, None, None, Role::Model, BlockKind::Text,
                "first reply", Status::Done, ContentType::Plain,
            )
            .unwrap();
        let other_draft = store.edit_draft(ctx, coplayer, 0, "still typing", 0).unwrap();

        let (submitted, text) = store.submit_draft(ctx, ann, None).unwrap();
        assert_eq!(submitted, draft);
        assert_eq!(text, "second prompt");

        let non_draft_ids: Vec<BlockId> = store
            .non_draft_snapshots(ctx)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(
            non_draft_ids,
            vec![b0, b1, submitted],
            "the promoted draft must sit at the end of the committed log, after blocks inserted while typing"
        );

        let all_ids: Vec<BlockId> = store
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(
            all_ids,
            vec![b0, b1, submitted, other_draft],
            "another player's unsent draft stays after the newly committed message"
        );

        // Oplog replay across a restart preserves the post-submit order.
        drop(store);
        let store2 = drop_and_reload(db, ws);
        let replayed_ids: Vec<BlockId> = store2
            .non_draft_snapshots(ctx)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(replayed_ids, vec![b0, b1, submitted]);
    }

    /// A draft sits at the END of the document, which is exactly where a naive
    /// tail check looks for the last real status. A half-typed message must not
    /// make a context that just failed a turn read as idle.
    #[test]
    fn a_draft_does_not_mask_a_failed_turn_in_live_status() {
        assert_eq!(
            derive_context_live_status(&[Status::Done, Status::Error, Status::Draft]),
            Status::Error,
            "the draft is not the context's work — the failed turn behind it is"
        );
        assert_eq!(
            derive_context_live_status(&[Status::Done, Status::Draft]),
            Status::Pending
        );
        assert_eq!(
            derive_context_live_status(&[Status::Running, Status::Draft]),
            Status::Running
        );
    }

    /// A context whose last move stopped on an unanswered ask is not idle,
    /// and it is not failed either.
    #[test]
    fn a_waiting_tail_is_the_contexts_live_status() {
        assert_eq!(
            derive_context_live_status(&[Status::Done, Status::Waiting]),
            Status::Waiting,
            "a gated call that ran nothing must not read as idle"
        );
        // Same draft-skipping rule the failed-turn case gets.
        assert_eq!(
            derive_context_live_status(&[Status::Done, Status::Waiting, Status::Draft]),
            Status::Waiting,
            "a half-typed message must not mask the open question behind it"
        );
        // Real work beats a question: a later turn is what the context is
        // doing now.
        assert_eq!(
            derive_context_live_status(&[Status::Waiting, Status::Running]),
            Status::Running
        );
    }

    /// `Waiting` must not become sticky. Nothing in the kernel moves a block
    /// out of it, so an any-block check (rather than the tail check the
    /// reducer uses) would pin a context to `Waiting` forever after one
    /// gated call — this is the test that fails against that implementation.
    #[test]
    fn a_waiting_block_does_not_pin_the_context_forever() {
        assert_eq!(
            derive_context_live_status(&[Status::Waiting, Status::Done]),
            Status::Pending,
            "work after the gated call supersedes it, exactly as it does for Error"
        );
        assert_eq!(
            derive_context_live_status(&[Status::Waiting, Status::Error]),
            Status::Error,
            "the newer failure is what the context's state is"
        );
    }

    // Version durability across restarts and compaction

    /// The context version RESUMES across a restart.
    ///
    /// It used to restart: the loader seeded it from the number of replayed
    /// oplog rows, so a long-lived context came back at a small number and
    /// every client's recovery anchor silently rewound. A version that goes
    /// backwards makes "discard deliveries at or below the snapshot version"
    /// mean the opposite of what it says.
    ///
    /// **This test agrees with the old, wrong formula by construction** — with
    /// no snapshot, replaying from zero counts exactly the mutations that
    /// happened. It pins the property; the test with teeth is
    /// `version_resumes_across_a_restart_after_compaction`, which is the only
    /// one of these four that fails against the old code (verified by
    /// reverting it).
    #[test]
    fn version_resumes_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();
        for chunk in ["a", "b", "c", "d"] {
            store.append_text(ctx, &block_id, chunk).unwrap();
        }
        let before = store.version(ctx).unwrap();
        assert!(before >= 5, "fixture should have made several mutations");

        drop(store);
        let store2 = drop_and_reload(db, ws);

        assert_eq!(
            store2.version(ctx).unwrap(),
            before,
            "the version a context resumes at must be the version it stopped at"
        );
    }

    /// The same, across a compaction — the case the old code got closest to
    /// getting right, since compaction is what persists the version at all.
    /// After compaction the oplog is truncated, so a loader that counts rows
    /// sees almost none and reports a version near zero for a context that had
    /// taken hundreds of mutations.
    #[test]
    fn version_resumes_across_a_restart_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();
        // Past COMPACTION_OP_THRESHOLD, so a snapshot is written and the
        // oplog behind it is truncated.
        for i in 0..(COMPACTION_OP_THRESHOLD + 20) {
            store
                .append_text(ctx, &block_id, &(i % 10).to_string())
                .unwrap();
        }
        let before = store.version(ctx).unwrap();
        assert!(
            before > COMPACTION_OP_THRESHOLD,
            "fixture must cross the compaction threshold, got {before}"
        );

        drop(store);
        let store2 = drop_and_reload(db, ws);

        assert_eq!(
            store2.version(ctx).unwrap(),
            before,
            "a compacted context must resume at its real version, not at the \
             number of oplog rows that survived truncation"
        );
    }

    /// Resuming is not enough on its own: the next mutation has to continue
    /// from the resumed value, so versions stay strictly increasing across the
    /// restart boundary as well as within a session.
    #[test]
    fn a_mutation_after_a_restart_continues_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "before", Status::Done, ContentType::Plain,
            )
            .unwrap();
        let before = store.version(ctx).unwrap();

        drop(store);
        let store2 = drop_and_reload(db, ws);
        store2.append_text(ctx, &block_id, "-after").unwrap();

        assert!(
            store2.version(ctx).unwrap() > before,
            "a post-restart mutation must advance past every pre-restart version"
        );
        assert_eq!(
            store2
                .get_block_snapshot(ctx, &block_id)
                .unwrap()
                .unwrap()
                .content,
            "before-after"
        );
    }

    /// Hydrating one document on demand must agree with hydrating the whole
    /// store — two loaders, one version rule.
    #[test]
    fn load_one_agrees_with_load_all_on_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());

        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "", Status::Done, ContentType::Plain,
            )
            .unwrap();
        for chunk in ["x", "y", "z"] {
            store.append_text(ctx, &block_id, chunk).unwrap();
        }
        let before = store.version(ctx).unwrap();
        drop(store);

        let creator = PrincipalId::system();
        let lazy = BlockStore::with_db(db.clone(), ws, creator);
        assert!(lazy.load_one_from_db(ctx).unwrap(), "document hydrates");
        assert_eq!(lazy.version(ctx).unwrap(), before);

        let eager = drop_and_reload(db, ws);
        assert_eq!(eager.version(ctx).unwrap(), before);
    }

    /// Asking for the live status of a context that is not loaded yet must
    /// not pin a guess: once it loads, its blocks decide the status.
    #[test]
    fn live_status_of_an_unloaded_context_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());
        store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "failed", Status::Error, ContentType::Plain)
            .unwrap();
        drop(store);

        let lazy = BlockStore::with_db(db, ws, PrincipalId::system());
        assert_eq!(lazy.live_status(ctx), Status::Pending, "nothing is loaded yet");
        assert!(lazy.load_one_from_db(ctx).unwrap());
        assert_eq!(lazy.live_status(ctx), Status::Error);
    }

    /// A snapshot row that fails to decode must refuse the context loudly
    /// (docs/issues.md, "Turn execution and shell settlement") instead of
    /// reporting `Ok(false)`, the same result an absent document gives. The
    /// row is untouched, the context stays out of the in-memory store, and a
    /// second, healthy context in the same database is unaffected.
    #[test]
    fn load_one_from_db_refuses_a_context_with_an_undecodable_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());
        store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "hello", Status::Done, ContentType::Plain,
            )
            .unwrap();

        let healthy = ContextId::new();
        store.create_document(healthy, DocumentKind::Conversation, None).unwrap();
        store
            .insert_block(
                healthy, None, None, Role::User, BlockKind::Text,
                "fine", Status::Done, ContentType::Plain,
            )
            .unwrap();

        db.lock()
            .write_snapshot_and_truncate(ctx, 0, 1, b"not a valid StoreSnapshot")
            .unwrap();
        drop(store);

        let reloaded = BlockStore::with_db(db.clone(), ws, PrincipalId::system());
        let err = reloaded.load_one_from_db(ctx).unwrap_err();
        assert!(
            matches!(&err, BlockStoreError::CorruptSnapshot { context, .. } if *context == ctx),
            "unexpected error: {err:?}"
        );
        assert!(!reloaded.contains(ctx), "a refused context must not enter the in-memory store");

        assert!(
            reloaded.load_one_from_db(healthy).unwrap(),
            "a healthy context in the same database must still load"
        );
    }

    /// An oplog row that fails to decode must refuse the context the same
    /// way a corrupt snapshot does, naming the offending sequence number.
    #[test]
    fn load_one_from_db_refuses_a_context_with_an_undecodable_oplog_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());
        store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "hello", Status::Done, ContentType::Plain,
            )
            .unwrap();

        let healthy = ContextId::new();
        store.create_document(healthy, DocumentKind::Conversation, None).unwrap();
        store
            .insert_block(
                healthy, None, None, Role::User, BlockKind::Text,
                "fine", Status::Done, ContentType::Plain,
            )
            .unwrap();

        db.lock().append_op(ctx, 999, b"not a valid SyncPayload").unwrap();
        drop(store);

        let reloaded = BlockStore::with_db(db.clone(), ws, PrincipalId::system());
        let err = reloaded.load_one_from_db(ctx).unwrap_err();
        assert!(
            matches!(&err, BlockStoreError::CorruptOplog { context, seq: 999, .. } if *context == ctx),
            "unexpected error: {err:?}"
        );
        assert!(!reloaded.contains(ctx), "a refused context must not enter the in-memory store");

        assert!(
            reloaded.load_one_from_db(healthy).unwrap(),
            "a healthy context in the same database must still load"
        );
    }

    /// An oplog row that decodes but fails to replay (a text edit past the
    /// end of a block it names) is corruption too, and must refuse the
    /// context rather than silently drop or truncate the edit.
    #[test]
    fn load_one_from_db_refuses_a_context_with_an_oplog_entry_that_fails_to_replay() {
        let dir = tempfile::tempdir().unwrap();
        let (db, store, ctx, ws) = fresh_db_store(dir.path());
        let block_id = store
            .insert_block(
                ctx, None, None, Role::User, BlockKind::Text,
                "hi", Status::Done, ContentType::Plain,
            )
            .unwrap();

        let healthy = ContextId::new();
        store.create_document(healthy, DocumentKind::Conversation, None).unwrap();
        store
            .insert_block(
                healthy, None, None, Role::User, BlockKind::Text,
                "fine", Status::Done, ContentType::Plain,
            )
            .unwrap();

        let bad_payload = SyncPayload {
            block_ops: vec![(block_id, TextEdit { pos: Some(9_999), insert: "x".into(), delete: 0 })],
            new_blocks: Vec::new(),
            updated_headers: Vec::new(),
            deleted_blocks: Vec::new(),
            updated_snapshots: Vec::new(),
        };
        let bytes = codec::encode(&bad_payload).expect("encode payload");
        db.lock().append_op(ctx, 999, &bytes).unwrap();
        drop(store);

        let reloaded = BlockStore::with_db(db.clone(), ws, PrincipalId::system());
        let err = reloaded.load_one_from_db(ctx).unwrap_err();
        assert!(
            matches!(&err, BlockStoreError::CorruptOplog { context, seq: 999, .. } if *context == ctx),
            "unexpected error: {err:?}"
        );
        assert!(!reloaded.contains(ctx), "a refused context must not enter the in-memory store");

        assert!(
            reloaded.load_one_from_db(healthy).unwrap(),
            "a healthy context in the same database must still load"
        );
    }

    /// Two documents with one block each, the first then damaged by `damage`.
    fn damaged_store(
        dir: &std::path::Path,
        damage: impl FnOnce(&DbHandle, &rusqlite::Connection, ContextId, BlockId),
    ) -> (DbHandle, WorkspaceId, ContextId, ContextId) {
        let (db, store, ctx, ws) = fresh_db_store(dir);
        let healthy = ContextId::new();
        store.create_document(healthy, DocumentKind::Conversation, None).unwrap();
        let block = store
            .insert_block(ctx, None, None, Role::User, BlockKind::Text, "hi", Status::Done, ContentType::Plain)
            .unwrap();
        store
            .insert_block(healthy, None, None, Role::User, BlockKind::Text, "fine", Status::Done, ContentType::Plain)
            .unwrap();
        drop(store);
        let raw = rusqlite::Connection::open(dir.join("test.db")).unwrap();
        damage(&db, &raw, ctx, block);
        (db, ws, ctx, healthy)
    }

    /// Damage confined to one document's rows skips that document at boot and
    /// loads the rest.
    #[test]
    fn load_from_db_skips_a_document_whose_own_rows_are_damaged() {
        type Damage = fn(&DbHandle, &rusqlite::Connection, ContextId, BlockId);
        fn run(raw: &rusqlite::Connection, sql: &str, ctx: ContextId) {
            assert!(raw.execute(sql, [ctx.as_bytes().as_slice()]).unwrap() > 0, "{sql} damaged no row");
        }
        let cases: [(&str, Damage); 5] = [
            ("an oplog value of the wrong type", |_, raw, ctx, _| {
                run(raw, "UPDATE oplog SET payload = 'not a blob' WHERE document_id = ?1", ctx)
            }),
            ("a snapshot value of the wrong type", |db, raw, ctx, _| {
                db.lock().write_snapshot_and_truncate(ctx, 1, 1, b"state").unwrap();
                run(raw, "UPDATE doc_snapshots SET version = 'many' WHERE document_id = ?1", ctx)
            }),
            ("an oplog payload that does not decode", |_, raw, ctx, _| {
                run(raw, "UPDATE oplog SET payload = x'00ff' WHERE document_id = ?1", ctx)
            }),
            ("a snapshot that does not decode", |db, _, ctx, _| {
                db.lock().write_snapshot_and_truncate(ctx, 1, 1, b"not a snapshot").unwrap();
            }),
            ("an oplog entry that does not replay", |db, _, ctx, block| {
                let past_the_end = SyncPayload {
                    block_ops: vec![(block, TextEdit { pos: Some(9_999), insert: "x".into(), delete: 0 })],
                    new_blocks: Vec::new(),
                    updated_headers: Vec::new(),
                    deleted_blocks: Vec::new(),
                    updated_snapshots: Vec::new(),
                };
                db.lock().append_op(ctx, 999, &codec::encode(&past_the_end).unwrap()).unwrap();
            }),
        ];
        for (case, damage) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (db, ws, ctx, healthy) = damaged_store(dir.path(), damage);
            let reloaded = BlockStore::with_db(db, ws, PrincipalId::system());
            reloaded.load_from_db().unwrap_or_else(|e| panic!("{case} must not stop boot: {e}"));
            assert!(!reloaded.contains(ctx), "{case}: the damaged document stays out of the store");
            assert!(reloaded.contains(healthy), "{case}: the other document loads");
        }
    }

    /// A database error that is not one document's damage stops boot: a kernel
    /// must not start with documents missing because it could not read them.
    #[test]
    fn load_from_db_stops_on_a_database_error() {
        for sql in [
            "ALTER TABLE oplog RENAME COLUMN payload TO moved",
            "ALTER TABLE doc_snapshots RENAME COLUMN state TO moved",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (db, ws, ..) = damaged_store(dir.path(), |_, raw, _, _| {
                raw.execute(sql, []).unwrap();
            });
            let reloaded = BlockStore::with_db(db, ws, PrincipalId::system());
            let err = reloaded.load_from_db().expect_err(sql);
            assert!(matches!(err, BlockStoreError::Db(_)), "{sql}: {err}");
        }
    }

    /// A document boot could not load keeps its history: nothing creates a
    /// fresh document over it. A compacted one has no oplog row for a new
    /// first op to collide with.
    #[tokio::test]
    async fn a_document_that_cannot_be_replayed_is_not_created_again() {
        use crate::file_tools::cache::{file_context_id, FileDocumentCache};
        use crate::vfs::{MemoryBackend, MountTable};

        let dir = tempfile::tempdir().unwrap();
        let (db, store, _ctx, ws) = fresh_db_store(dir.path());
        let path = "/tmp/notes.md";
        let ctx = file_context_id(path);
        store
            .create_document_with_block(ctx, PrincipalId::system(), DocumentKind::File, None,
                Role::System, BlockKind::Text, "years of notes", Status::Done, ContentType::Plain)
            .unwrap();
        db.lock().write_snapshot_and_truncate(ctx, 1, 1, b"not a snapshot").unwrap();
        drop(store);

        let reloaded = Arc::new(BlockStore::with_db(db.clone(), ws, PrincipalId::system()));
        reloaded.load_from_db().unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = FileDocumentCache::new(reloaded.clone(), vfs, db.clone());

        let err = cache.create_or_replace(path, "new text", PrincipalId::system()).await.unwrap_err();
        assert!(err.contains(&ctx.to_string()), "the refusal names the document: {err}");
        let err = reloaded.create_document(ctx, DocumentKind::File, None).unwrap_err();
        assert!(matches!(err, BlockStoreError::CorruptSnapshot { .. }), "{err}");

        assert!(!reloaded.contains(ctx));
        let db = db.lock();
        assert!(db.load_oplog_since(ctx, 0).unwrap().is_empty(), "no op lands beside the old snapshot");
        assert_eq!(db.load_latest_snapshot(ctx).unwrap().unwrap().state, b"not a snapshot");
    }

    /// The version rides on the event, not on the delivery, so a subscriber can
    /// tell whether a buffered change is already in a snapshot it holds
    /// (rule 25). An empty append is still a mutation and still moves it.
    #[tokio::test]
    async fn every_text_event_carries_the_post_mutation_version() {
        let (store, mut sub, ctx, block_id) = feed_fixture();

        store.append_text(ctx, &block_id, "a").unwrap();
        let after_first = store.version(ctx).unwrap();
        store.append_text(ctx, &block_id, "").unwrap();
        let after_empty = store.version(ctx).unwrap();

        assert!(
            after_empty > after_first,
            "an empty append is still an accepted mutation"
        );
        assert_eq!(
            drain_text_changes(&mut sub, &block_id),
            vec![
                SeenChange::Appended {
                    suffix: "a".to_string(),
                    version: after_first,
                },
                SeenChange::Appended {
                    suffix: String::new(),
                    version: after_empty,
                },
            ]
        );
    }

    /// Drain every event the bus has queued right now, assert they all carry
    /// the SAME version and that it exceeds `last_version`, and return it.
    ///
    /// A mutation that emits more than one event legitimately shares one
    /// version between them — they are captured under a single
    /// `entry.touch()` inside a single mutation-lock guard, i.e. one accepted
    /// mutation, not two. This helper pins that behavior rather than a
    /// version-per-event assumption that would be wrong.
    fn drain_one_mutation(
        sub: &mut crate::flows::Subscription<BlockFlow>,
        last_version: u64,
        label: &str,
    ) -> u64 {
        let mut versions = Vec::new();
        while let Some(msg) = sub.try_recv() {
            let v = msg
                .payload
                .version()
                .unwrap_or_else(|| panic!("{label}: event with no version: {:?}", msg.payload));
            versions.push(v);
        }
        assert!(!versions.is_empty(), "{label}: emitted no events");
        let v = versions[0];
        assert!(
            versions.iter().all(|&x| x == v),
            "{label}: every event from one mutation must carry the same version, got {versions:?}"
        );
        assert!(
            v > last_version,
            "{label}: version must strictly increase across mutations: {v} did not exceed {last_version}"
        );
        v
    }

    /// The property the change-feed ordering fix depends on: every
    /// `BlockFlow` mutation variant carries the context's post-mutation
    /// version, captured inside the mutation lock, and that version moves
    /// strictly forward from one mutation to the next — never backward,
    /// never stalled — because the server bridge sorts a delivery by this
    /// field to recover publish order across concurrent writers (the kernel
    /// captures the version under the document guard but publishes after
    /// releasing it, so publish order and lock order can disagree).
    ///
    /// Drives one of every mutating op this store exposes (insert twice,
    /// since a move needs a second block) on a single context, and checks
    /// the resulting stream against `store.version()`.
    #[tokio::test]
    async fn block_flow_version_tracks_mutation_order() {
        let (store, bus) = store_with_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let mut last_version = 0u64;

        let a = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "hello",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "insert_block a");

        let b = store
            .insert_block(
                ctx,
                None,
                Some(&a),
                Role::Model,
                BlockKind::Text,
                "world",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "insert_block b");

        store.set_status(ctx, &a, Status::Done).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "set_status");

        store.set_collapsed(ctx, &a, true).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "set_collapsed");

        store.set_excluded(ctx, &a, true).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "set_excluded");

        let output =
            kaijutsu_types::OutputData::nodes(vec![kaijutsu_types::OutputNode::text("row")]);
        store.set_output(ctx, &a, Some(&output)).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "set_output");

        // Ends at the current character count — classified as an append.
        store.append_text(ctx, &a, "!").unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "append_text");

        // Inserts at position 0, not the end — classified as a replace.
        store.edit_text(ctx, &a, 0, "X", 0).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "edit_text");

        store.move_block(ctx, &b, None).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "move_block");

        store.delete_block(ctx, &b).unwrap();
        last_version = drain_one_mutation(&mut sub, last_version, "delete_block");

        assert_eq!(
            last_version,
            store.version(ctx).unwrap(),
            "the last mutation's version must equal what `store.version()` reports"
        );
    }

    /// Completed `Thinking` summary lands on its snapshot, with `MetadataChanged`
    /// publishing before `StatusChanged(Done)`.
    #[tokio::test]
    async fn thinking_summary_lands_before_status_done() {
        let (store, bus) = store_with_flows();
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let text = "Hmm. Let me think about this problem a little more carefully.";
        let block_id = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Thinking,
                text,
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        while sub.try_recv().is_some() {} // drain the insert

        let summary = kaijutsu_types::summarize_thinking(text).expect("long enough to summarize");
        store.set_summary(ctx, &block_id, summary.clone()).unwrap();
        store.set_status(ctx, &block_id, Status::Done).unwrap();

        let mut saw_metadata_changed = false;
        let mut saw_status_changed = false;
        while let Some(msg) = sub.try_recv() {
            match msg.payload {
                BlockFlow::MetadataChanged { block_id: id, .. } if id == block_id => {
                    assert!(
                        !saw_status_changed,
                        "MetadataChanged must publish before StatusChanged for the same block"
                    );
                    saw_metadata_changed = true;
                }
                BlockFlow::StatusChanged {
                    block_id: id,
                    status,
                    ..
                } if id == block_id && status == Status::Done => {
                    assert!(
                        saw_metadata_changed,
                        "StatusChanged(Done) must publish after the summary's MetadataChanged"
                    );
                    saw_status_changed = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_metadata_changed,
            "set_summary must emit MetadataChanged"
        );
        assert!(saw_status_changed, "set_status must emit StatusChanged");

        let snap = store
            .get_block_snapshot(ctx, &block_id)
            .unwrap()
            .expect("block must still exist");
        assert_eq!(snap.summary, Some(summary));
    }

    // Boot-time sweep for blocks orphaned in Running/Waiting by a departed writer.

    #[test]
    fn orphan_recovery_commits_statuses_and_explanation_in_one_acceptance() {
        for fault in ["journal", "compaction"] {
            let (store, flows, db, _dir) = store_with_db_and_flows();
            let context = ContextId::new();
            store.create_document(context, DocumentKind::Conversation, None).unwrap();
            let call = store.insert_tool_call(context, None, None, "shell", serde_json::json!({}), None).unwrap();
            let text = if fault == "compaction" { "x".repeat(1_048_576) } else { "observed stdout".into() };
            let result = store.insert_tool_result(context, &call, Some(&call), &text, false, None, None).unwrap();
            store.set_status(context, &result, Status::Running).unwrap();
            store.set_stderr(context, &result, Some("observed stderr".into())).unwrap();
            db.lock().conn_for_ledger().execute_batch(match fault {
                "journal" => "CREATE TRIGGER reject_recovery BEFORE INSERT ON oplog BEGIN SELECT RAISE(ABORT, 'interruption journal fault'); END;",
                _ => "CREATE TRIGGER reject_recovery BEFORE INSERT ON doc_snapshots BEGIN SELECT RAISE(ABORT, 'interruption compaction fault'); END;",
            }).unwrap();
            let mut events = flows.subscribe("block.*");
            let error = store.abandon_open_blocks(context, "writer departed").unwrap_err();
            assert!(error.to_string().contains(&format!("interruption {fault} fault")), "{error}");
            assert!(events.try_recv().is_none());
            let workspace = db.lock().get_or_create_default_workspace(store.principal_id()).unwrap();
            let restored = BlockStore::with_db(db.clone(), workspace, store.principal_id());
            restored.load_one_from_db(context).unwrap();
            let after = restored.get_block_snapshot(context, &result).unwrap().unwrap();
            let committed = fault == "compaction";
            for id in [&call, &result] {
                assert_eq!(restored.get_block_snapshot(context, id).unwrap().unwrap().status,
                    if committed { Status::Error } else { Status::Running });
            }
            assert_eq!(after.content, text);
            assert_eq!(after.stderr.as_deref(), Some(if committed { "observed stderr\nwriter departed" } else { "observed stderr" }));
            let explanations = restored.block_snapshots(context).unwrap().into_iter().filter(|b| b.kind == BlockKind::Error).count();
            assert_eq!(explanations, usize::from(committed), "the explanation and both statuses have the same commit point");
            db.lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_recovery").unwrap();
            assert_eq!(restored.abandon_open_blocks(context, "writer departed").unwrap(), if committed { 0 } else { 2 });
            let again = BlockStore::with_db(db.clone(), workspace, store.principal_id());
            again.load_one_from_db(context).unwrap();
            assert_eq!(again.block_snapshots(context).unwrap().iter().filter(|b| b.kind == BlockKind::Error).count(), 1);
        }
    }

    #[test]
    fn orphan_recovery_preserves_recorded_output_and_is_idempotent() {
        let (db, workspace, store) = store_with_db();
        let context = ContextId::new();
        store.create_document(context, DocumentKind::Conversation, None).unwrap();
        let call = store.insert_tool_call(context, None, None, "shell", serde_json::json!({}), None).unwrap();
        let result = store.insert_tool_result(context, &call, Some(&call), "observed stdout", false, None, None).unwrap();
        store.set_status(context, &result, Status::Waiting).unwrap();
        store.set_stderr(context, &result, Some("observed stderr".into())).unwrap();
        store.set_output(context, &result, Some(&kaijutsu_types::OutputData::new().with_rich_json(serde_json::json!({"observed": 1})))).unwrap();
        let original = b"\x1b[31mobserved stdout\x1b[0m";
        let projection = crate::ansi_ingest::project(original).unwrap();
        crate::ansi_ingest::record(&store, context, &result, projection.spans, original);
        let before = store.get_block_snapshot(context, &result).unwrap().unwrap();
        assert_eq!(store.abandon_running_blocks_on_restart("writer departed").unwrap(), 2);
        let restored = BlockStore::with_db(db.clone(), workspace, store.principal_id());
        restored.load_one_from_db(context).unwrap();
        let after = restored.get_block_snapshot(context, &result).unwrap().unwrap();
        assert_eq!(after.stderr.as_deref(), Some("observed stderr\nwriter departed"));
        assert_eq!(after.content, before.content);
        assert_eq!(after.output, before.output);
        assert_eq!(after.style_spans, before.style_spans);
        assert_eq!(after.provenance, before.provenance);
        assert!(after.is_error);
        assert_eq!(after.status, Status::Error);
        assert_eq!(restored.get_block_snapshot(context, &call).unwrap().unwrap().status, Status::Error);
        assert_eq!(db.lock().get_block_provenance(&result, kaijutsu_ansi::TRANSFORM_NAME).unwrap().unwrap().1, original);
        let version = restored.version(context).unwrap();
        assert_eq!(restored.abandon_running_blocks_on_restart("second restart").unwrap(), 0);
        assert_eq!(restored.version(context).unwrap(), version);
        assert_eq!(restored.block_snapshots(context).unwrap().iter().filter(|b| b.kind == BlockKind::Error).count(), 1);
    }

    #[test]
    fn abandon_running_blocks_fails_a_running_block_with_a_readable_reason() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let running = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "partial stream...",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();

        let swept = store.abandon_running_blocks_on_restart(
            "the kernel restarted while this was still in progress; nothing is being retried",
        ).unwrap();
        assert_eq!(swept, 1, "exactly the one Running block should be swept");

        let snap = store.get_block_snapshot(ctx, &running).unwrap().unwrap();
        assert_eq!(
            snap.status,
            Status::Error,
            "a Running block with no possible writer must be failed"
        );

        // The reason must be readable back — by both the model and a human —
        // as an Error child, matching the tool-failure path's shape
        // (`insert_error_block_as` off the block that failed).
        let blocks = store.block_snapshots(ctx).unwrap();
        let error_child = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Error && b.parent_id == Some(running))
            .expect("swept block must get an Error child naming the reason");
        assert!(
            error_child.content.contains("nothing is being retried"),
            "error child content must carry the reason text back, got: {}",
            error_child.content
        );
    }

    /// Several blocks left open in one context get ONE error block between
    /// them, off the last one swept and naming every one — a bounce adds a
    /// line, not a stack. A swept tool result carries the reason as its
    /// stderr so it does not print as an empty body.
    #[test]
    fn abandon_running_blocks_writes_one_summary_per_context() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let call = store
            .insert_tool_call(ctx, None, None, "shell", serde_json::json!({"command": "ls"}), None)
            .unwrap();
        store.set_status(ctx, &call, Status::Waiting).unwrap();
        let result = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Tool,
                BlockKind::ToolResult,
                "",
                Status::Waiting,
                ContentType::Plain,
            )
            .unwrap();
        let text = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "partial",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();

        let swept = store.abandon_running_blocks_on_restart("restarted").unwrap();
        assert_eq!(swept, 3);
        let blocks = store.block_snapshots(ctx).unwrap();
        let errors: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::Error).collect();
        assert_eq!(errors.len(), 1, "one summary, not one per block: {errors:?}");
        let summary = errors[0];
        assert_eq!(summary.parent_id, Some(text), "off the last block swept");
        assert!(summary.content.contains("3 block(s) left open"), "{}", summary.content);
        assert!(
            summary.content.contains(&format!("shell (#{})", call.seq))
                && summary.content.contains(&format!("toolresult (#{})", result.seq))
                && summary.content.contains(&format!("text (#{})", text.seq)),
            "names every swept block: {}",
            summary.content
        );
        let swept_result = store.get_block_snapshot(ctx, &result).unwrap().unwrap();
        assert_eq!(swept_result.stderr.as_deref(), Some("restarted"), "the result says what happened");
    }

    /// The most important test here: a completed block must never be
    /// rewritten by the sweep. A boot sweep that touched a real, finished
    /// result would be silent corruption, not a safety net.
    #[test]
    fn abandon_running_blocks_does_not_touch_a_terminal_block() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let done = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "a completed real result",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let errored = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "a real, already-reported failure",
                Status::Error,
                ContentType::Plain,
            )
            .unwrap();

        let swept = store.abandon_running_blocks_on_restart("reason").unwrap();
        assert_eq!(
            swept, 0,
            "no Running block exists — a terminal block must not be counted or touched"
        );

        let done_snap = store.get_block_snapshot(ctx, &done).unwrap().unwrap();
        assert_eq!(done_snap.status, Status::Done, "Done status must be untouched");
        assert_eq!(
            done_snap.content, "a completed real result",
            "Done content must be untouched"
        );

        let error_snap = store.get_block_snapshot(ctx, &errored).unwrap().unwrap();
        assert_eq!(error_snap.status, Status::Error, "existing Error status must be untouched");
        assert_eq!(
            error_snap.content, "a real, already-reported failure",
            "existing Error content must be untouched"
        );

        let blocks = store.block_snapshots(ctx).unwrap();
        assert!(
            !blocks.iter().any(|b| b.kind == BlockKind::Error && b.parent_id.is_some()),
            "no Error child may be attached to a block the sweep did not touch"
        );
    }

    /// `Pending` is the drift queue's own durable "waiting to be flushed"
    /// state (`drift.rs`) and must survive a restart unswept. `Draft` is an
    /// unsubmitted compose draft — exactly what a player left mid-sentence,
    /// not abandoned work. Neither is `Running`, so neither is in scope.
    #[test]
    fn abandon_running_blocks_leaves_pending_and_draft_alone() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let pending = store
            .insert_block(
                ctx,
                None,
                None,
                Role::System,
                BlockKind::Text,
                "queued, not yet started",
                Status::Pending,
                ContentType::Plain,
            )
            .unwrap();
        let draft = store
            .insert_block(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "typing...",
                Status::Draft,
                ContentType::Plain,
            )
            .unwrap();

        let swept = store.abandon_running_blocks_on_restart("reason").unwrap();
        assert_eq!(swept, 0);

        assert_eq!(
            store.get_block_snapshot(ctx, &pending).unwrap().unwrap().status,
            Status::Pending,
            "Pending must survive the sweep — the drift queue depends on this"
        );
        assert_eq!(
            store.get_block_snapshot(ctx, &draft).unwrap().unwrap().status,
            Status::Draft,
            "a compose draft must survive the sweep"
        );
    }

    /// Running is the writer-in-flight signal regardless of `BlockKind` — a
    /// `ToolCall` left `Running` by a dead writer is exactly as stale as a
    /// model `Text` block, so the sweep must not be restricted to one kind.
    #[test]
    fn abandon_running_blocks_is_not_restricted_to_one_kind() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let tool_call = store
            .insert_tool_call(
                ctx,
                None,
                None,
                "shell",
                serde_json::json!({"cmd": "ls"}),
                Some(ToolKind::Shell),
            )
            .unwrap();
        // insert_tool_call always lands Running (writer-in-flight by
        // construction, blocks/block_store.rs) — pin the fixture before
        // relying on it.
        assert_eq!(
            store.get_block_snapshot(ctx, &tool_call).unwrap().unwrap().status,
            Status::Running
        );

        let swept = store.abandon_running_blocks_on_restart("reason").unwrap();
        assert_eq!(swept, 1);
        assert_eq!(
            store.get_block_snapshot(ctx, &tool_call).unwrap().unwrap().status,
            Status::Error
        );
    }

    /// A `Waiting` block is waiting on an ask that
    /// `KernelDb::abandon_unresolved_asks_on_restart` just threw away, so it
    /// is as stale as a `Running` one and must be swept with it. Left alone,
    /// it would report an open question with no open question behind it, and
    /// nothing would ever move it — the block store cannot answer an ask.
    #[test]
    fn abandon_running_blocks_also_sweeps_waiting() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let waiting = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Tool,
                BlockKind::ToolCall,
                "kj rc list",
                Status::Waiting,
                ContentType::Plain,
            )
            .unwrap();
        let pending = store
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "queued",
                Status::Pending,
                ContentType::Plain,
            )
            .unwrap();

        let swept = store.abandon_running_blocks_on_restart("reason").unwrap();
        assert_eq!(swept, 1, "the waiting block, and only it");
        assert_eq!(
            store.get_block_snapshot(ctx, &waiting).unwrap().unwrap().status,
            Status::Error,
            "an ask that cannot be answered is a failure, not an open question"
        );
        assert_eq!(
            store.get_block_snapshot(ctx, &pending).unwrap().unwrap().status,
            Status::Pending,
            "Waiting joining the sweep must not drag Pending in with it"
        );
    }

    #[test]
    fn abandon_running_blocks_sweeps_every_context() {
        let store = BlockStore::new(test_agent());
        let ctx_a = ContextId::new();
        let ctx_b = ContextId::new();
        store
            .create_document(ctx_a, DocumentKind::Conversation, None)
            .unwrap();
        store
            .create_document(ctx_b, DocumentKind::Conversation, None)
            .unwrap();
        let a = store
            .insert_block(
                ctx_a, None, None, Role::Model, BlockKind::Text, "", Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        let b = store
            .insert_block(
                ctx_b, None, None, Role::Model, BlockKind::Text, "", Status::Running,
                ContentType::Plain,
            )
            .unwrap();

        let swept = store.abandon_running_blocks_on_restart("reason").unwrap();
        assert_eq!(swept, 2, "the sweep must not stop at the first context");
        assert_eq!(
            store.get_block_snapshot(ctx_a, &a).unwrap().unwrap().status,
            Status::Error
        );
        assert_eq!(
            store.get_block_snapshot(ctx_b, &b).unwrap().unwrap().status,
            Status::Error
        );
    }

    // insert_error_block_as anchors after its parent so follow-up blocks follow the error child.

    /// `insert_error_block_as` anchors its child `after_id: Some(parent_id)`
    /// (the `ToolResult`), which makes the child — not the result — the tail
    /// of that tool's output. A caller that keeps anchoring the next insert
    /// at the result rather than at the id this function returns puts that
    /// next block BEFORE the error child in document order: `call, result,
    /// next, error` instead of `call, result, error, next`.
    ///
    /// Falsified by anchoring the next block at `result` instead of the
    /// returned child id.
    /// `replace_text_as` swaps the whole content; a block that already
    /// carries text ends up with only the new text.
    #[test]
    fn replace_text_as_drops_the_existing_content() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let call = store
            .insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None)
            .unwrap();
        let result = store
            .insert_tool_result(ctx, &call, Some(&call), "waiting on a human", true, None, None)
            .unwrap();

        store
            .replace_text_as(ctx, &result, "real output", Some(test_agent()))
            .unwrap();

        let text = store
            .get_block_snapshot(ctx, &result)
            .unwrap()
            .expect("block exists")
            .content;
        assert_eq!(text, "real output");
    }

    /// A guarded replacement commits only the span that differs, so new text
    /// at the end is published as an append and the journal holds the suffix.
    #[test]
    fn replace_text_if_unchanged_commits_only_the_changed_span() {
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let store = BlockStore::with_flows(test_agent(), bus.clone());
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let block = store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "héllo\nwörld\n", Status::Done, ContentType::Plain)
            .unwrap();
        while sub.try_recv().is_some() {}

        store.replace_text_if_unchanged_as(ctx, &block, "héllo\nwörld\n", "héllo\nwörld\nmore\n", Some(test_agent())).unwrap();
        match sub.try_recv().expect("the append is published").payload {
            BlockFlow::TextAppended { ref suffix, .. } => assert_eq!(&**suffix, "more\n"),
            other => panic!("expected TextAppended, got {other:?}"),
        }

        store.replace_text_if_unchanged_as(ctx, &block, "héllo\nwörld\nmore\n", "héllo\nwürld\nmore\n", Some(test_agent())).unwrap();
        let text = store.get_block_snapshot(ctx, &block).unwrap().expect("block exists").content;
        assert_eq!(text, "héllo\nwürld\nmore\n");
    }

    /// A whole-text replacement computed from a snapshot refuses when the
    /// block changed after that snapshot, and leaves the newer text in place.
    #[test]
    fn replace_text_if_unchanged_refuses_a_stale_basis() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let call = store
            .insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None)
            .unwrap();
        let result = store
            .insert_tool_result(ctx, &call, Some(&call), "basis", true, None, None)
            .unwrap();

        store
            .replace_text_if_unchanged_as(ctx, &result, "basis", "first edit", Some(test_agent()))
            .unwrap();
        let stale = store
            .replace_text_if_unchanged_as(ctx, &result, "basis", "second edit", Some(test_agent()));
        assert!(matches!(stale, Err(BlockStoreError::Validation(_))), "a stale basis must be refused: {stale:?}");

        let text = store.get_block_snapshot(ctx, &result).unwrap().expect("block exists").content;
        assert_eq!(text, "first edit");
    }

    #[test]
    fn insert_error_block_as_returns_the_id_to_anchor_the_next_block_after() {
        let store = BlockStore::new(test_agent());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let call = store
            .insert_tool_call(
                ctx,
                None,
                None,
                "shell_write",
                serde_json::json!({"command": "rm -rf /"}),
                Some(ToolKind::Shell),
            )
            .unwrap();
        let result = store
            .insert_tool_result(ctx, &call, Some(&call), "denied", true, None, Some(ToolKind::Shell))
            .unwrap();
        store.set_status(ctx, &result, Status::Error).unwrap();
        store.set_status(ctx, &call, Status::Error).unwrap();

        let payload = kaijutsu_types::ErrorPayload {
            category: kaijutsu_types::ErrorCategory::Tool,
            severity: kaijutsu_types::ErrorSeverity::Error,
            code: Some("gate.denied".to_string()),
            detail: Some("denied".to_string()),
            span: None,
            source_kind: Some(BlockKind::ToolResult),
        };
        let error_child = store
            .insert_error_block_as(ctx, &result, &payload, "denied", None)
            .unwrap();

        // The next iteration's block belongs after the error child — the
        // real tail of this tool's output — not after `result`.
        let next = store
            .insert_block(
                ctx,
                None,
                Some(&error_child),
                Role::Model,
                BlockKind::Text,
                "continuing",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let ordered: Vec<BlockId> = store.block_snapshots(ctx).unwrap().iter().map(|b| b.id).collect();
        let pos = |id: &BlockId| ordered.iter().position(|x| x == id).expect("block present");
        assert!(
            pos(&call) < pos(&result) && pos(&result) < pos(&error_child) && pos(&error_child) < pos(&next),
            "expected document order call, result, error child, next; got positions {:?} in {:?}",
            [pos(&call), pos(&result), pos(&error_child), pos(&next)],
            ordered,
        );
    }
}

#[cfg(test)]
mod block_rows_tests;
mod stream_text;
pub use stream_text::{MAX_READ_TEXT_WAIT_MS, STREAM_FLUSH_INTERVAL, spawn_stream_flusher};
