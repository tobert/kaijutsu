//! SQLite persistence for kernel context metadata, edges, presets, and workspaces.
//!
//! Pattern follows `auth_db.rs` and `db.rs`: single `Connection`, WAL mode,
//! BLOB-encoded typed IDs, in-memory constructor for tests.
//!
//! All timestamps are Unix milliseconds (matching `now_millis()`).
//!
//! ## Layout
//!
//! This file holds the handle (`KernelDb`, its error type, open, transactions,
//! maintenance), the id readers and row mappers several tables share, and the
//! module list. Each table group lives in its own child module as an
//! `impl KernelDb` block, with its tests in `<module>/tests.rs`: `contexts`,
//! `context_ring`, `context_fork`, `context_characters`, `review`, `approvals`,
//! `documents`, `lineage`, `llm_backends`, `llm_characters`, `usage`, and the
//! rest below. `schema` holds the DDL; `floor` refuses a database older than
//! this schema can use. Shared test fixtures live in `test_support`.
//!
//! The live handle is a single `Arc<Mutex<KernelDb>>`, so every write
//! serializes on one lock. See `docs/storage.md` for the SQL-row cutover;
//! revisit connection pooling when write contention is measured.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::str::FromStr;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Result as SqliteResult, params};
use tracing::{info, warn};

use kaijutsu_types::{
    BackendId, BlockId, BoardId, BoardWritePolicy, ContextId, ContextState, DocKind,
    ForkKind, KernelId, PresetId, PrincipalId, TopicStatus, TurnId, WorkspaceId,
};

use crate::llm::stream::{CacheTarget, CacheTtl};
use crate::mcp::binding::ContextToolBinding;
use crate::mcp::types::InstanceId;
use crate::roster::{Availability, LivenessKind, PresenceSnapshotRow, RosterEntity, RosterRow};

mod context_characters;
mod model_prices;
mod kernel_meta;
mod presets;
mod hooks;
mod client_state;
mod editor_recovery;
mod editor_registers;
mod watches;
pub use watches::WatchRow;
pub(crate) use blocks::{ReadRowsError, RowDivergence};
#[cfg(test)]
pub(crate) use blocks::compare_block_rows;
// Reads of recorded divergences have no caller outside tests yet.
#[allow(unused_imports)]
pub(crate) use blocks::{APPEND_CHUNK_SQL, DIVERGENCE_SEEN_SQL, OPEN_BLOCKS_DOCS_SQL, BlockRowDivergences, BlockRows, RecordedDivergence};
mod well_known;
mod workspaces;
mod roster;
mod side_calls;
mod usage;
mod context_bindings;
mod context_env;
mod cache_hydration;
mod context_controls;
mod tracks;
mod documents;
mod blocks;
mod lineage;
mod llm_backends;
mod hosted_tools;
mod llm_characters;
mod approvals;
mod console_assist;
mod review;
mod contexts;
mod context_ring;
pub mod actor_instance;
mod boards;
mod agent_sessions;
mod artifacts;
mod authority_denials;
mod cas_reads;
mod context_placement;
mod shadows;
pub mod storage_cleanup;
pub mod storage_report;
#[cfg(any(test, feature = "test-util"))]
mod fixtures;
mod context_fork;
mod schema;
mod floor;
mod console_consolidation;
#[cfg(test)]
mod test_support;
#[cfg(test)]
use test_support::*;
pub use model_prices::{CostGroup, ModelPriceRow, NewModelPrice, NewToolPrice, ToolPriceRow, ToolUseGroup};
pub use context_characters::{ContextCharacterMigrationNote, ContextCharacterRow, ContextFacts, ContextSlotRow, StraySweep};
pub use kernel_meta::QuiesceState;
pub use presets::{PresetRow, PresetArg};
pub use hooks::{HookRow, HookScriptRow};
pub use client_state::DirtyFileBuffer;
pub use well_known::WellKnownRole;
pub use workspaces::{WorkspaceRow, WorkspacePathRow};
pub(crate) use workspaces::{PinnedProjectExport, ProjectAccess, ProjectAction, ProjectSelector, ResolvedProject, VisibleWorkspace};
pub use side_calls::{NewSideCall, SideCallGroup, SideCost};
pub use usage::{ContextUsageRow, TurnStart, RawUsage, TurnRow, TurnTotals, context_used_pct};
pub use context_env::{ContextShellRow, ContextEnvRow};
pub use cache_hydration::DEFAULT_HYDRATION_WINDOW;
pub use tracks::{PersistedTrack, PersistedAttachment};
pub use documents::DocumentRow;
pub(crate) use documents::BlockChange;
pub use lineage::ContextEdgeRow;
pub use llm_backends::{BackendRow, BackendModelRow, ModelTunablesRow, ModelAliasRow, EmbeddingConfigRow, embedding_refusal};
pub use llm_characters::{CharacterAuthorityState, CharacterRow, CharacterSlotRow, CharacterModelRow, REASONING_SUMMARIES, REPLAY_PHASES, VERBOSITIES};
pub use approvals::{ApprovalBoardPost, ContinuationOrigin};
pub use console_assist::{ConsoleAssistRow, ConsoleDecided, ConsoleDecideError, ConsoleProposal, ConsoleRefusal, ProposalOutcome, payload_digest, ProposalRunState, StoppedAssist};
pub use approvals::{AdmissionKind, ApprovalAdmission};
pub(crate) use approvals::{HeldAskEnd, admission_action_kind, record_approval_admission, record_approval_person_ask, record_approval_tool_call, record_approval_drift_block, record_approval_board_post, record_approval_refusal_turn};
pub use review::{ReviewFrom, GovernedAct, Authority, ReviewQuery, EffectiveReviewer};
pub use contexts::ContextRow;
pub use boards::{BoardRow, BoardTopicRow};
pub use agent_sessions::AgentSessionRow;
pub use authority_denials::AuthorityDenial;
pub use artifacts::{
    ArtifactGrantRow, ArtifactOperation, ArtifactOriginRow, ArtifactPinKind, ArtifactPinRow,
    ArtifactReader, ArtifactRef, ArtifactRevisionRow, ArtifactRow, ArtifactSourceKind,
    CasHashAuth, GrantMode, GrantScope, MAX_ARTIFACT_SUBJECT_COLS, NewArtifactOrigin,
    PutArtifactParams, RestoreArtifactParams, RetentionClass, UpdateArtifactParams,
    validate_artifact_subject,
};
#[cfg(test)]
pub(crate) use artifacts::{extract_manifest_hashes, extract_v_cas_hashes};
pub use cas_reads::{
    CAS_READS_RAW_WINDOW_MS, CasRead, CasReadHourlyRow, CasReadRoute, CasReadRow, CasReadStop,
    CasReadsCompactionReport,
};
pub use context_placement::ContextPlacement;
pub use shadows::{IndexKey, Rendition, DESCRIBE as DESCRIBE_SHADOW, JUDGE as JUDGE_SHADOW};
pub use editor_recovery::{CorruptRecovery, RecoveryEntry, RecoveryFile, RecoveryId, RecoverySession};
pub use context_ring::{ACTIVE_RING_CAPACITY, Archived, DemoteOutcome, Demotion, PromoteOutcome, Promotion, Retirement, RotationCommit};
use schema::SCHEMA;

// ============================================================================
// Error type
// ============================================================================

/// Errors from KernelDb operations.
#[derive(Debug, thiserror::Error)]
pub enum KernelDbError {
    /// Underlying SQLite error.
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    /// An `approval-ledger` operation failed. The ledger is DB-injected into
    /// this same connection, so its errors surface during kernel-DB work —
    /// but they are not bare SQLite faults, and flattening them into [`Self::Db`]
    /// would throw away which ledger invariant was actually violated.
    #[error("approval ledger error: {0}")]
    Ledger(#[from] approval_ledger::error::LedgerError),

    /// Entity not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// The supervisor climb reached a context with no supervisor and nobody above it
    /// to land on. Distinct from a fault: an escalation refuses on it, and the
    /// reviewer-context chain ends on it.
    #[error("{0}")]
    NoReviewerAbove(String),

    /// Stored state contradicts an invariant, such as a supervisor cycle or a
    /// character with no sheet. A fault to report, never a refusal the caller
    /// can repair by changing its request.
    #[error("{0}")]
    Corrupt(String),

    /// Label already in use for this kernel.
    #[error("label conflict: {0}")]
    LabelConflict(String),

    /// Label contains forbidden characters.
    #[error("invalid label: {0}")]
    InvalidLabel(String),

    /// A `context_env` key is not a legal shell identifier — refused at the
    /// durable write so a bad key is never discovered only when a shell
    /// later tries to materialize it.
    #[error("invalid env key: {0}")]
    InvalidEnvKey(String),

    /// A `context_egress` host is not a bare DNS name, a loopback literal,
    /// or `*` — refused at the durable write, `docs/character-authority.md`, "The rule".
    #[error("invalid egress host: {0}")]
    InvalidEgressHost(String),

    /// General validation failure.
    #[error("validation error: {0}")]
    Validation(String),

    /// A document with this `document_id` already exists (PRIMARY KEY
    /// conflict on `documents.document_id`) — read back from the DB, never
    /// inferred from message text. See `classify_document_insert_error`.
    #[error("document already exists: {0}")]
    DuplicateDocument(ContextId),

    /// The file is from before the schema floor (`floor.rs`). Nothing was
    /// written to it.
    #[error("{0}")]
    BelowFloor(String),
}

pub type KernelDbResult<T> = Result<T, KernelDbError>;

// ============================================================================
// BLOB helpers
// ============================================================================

pub(crate) fn blob_param(id: &[u8; 16]) -> &[u8] {
    id.as_slice()
}

fn read_context_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<ContextId> {
    let bytes: Vec<u8> = row.get(idx)?;
    ContextId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            "invalid ContextId bytes".into(),
        )
    })
}

fn read_opt_context_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<Option<ContextId>> {
    let bytes: Option<Vec<u8>> = row.get(idx)?;
    match bytes {
        Some(b) => ContextId::try_from_slice(&b).map(Some).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                idx,
                rusqlite::types::Type::Blob,
                "invalid ContextId bytes".into(),
            )
        }),
        None => Ok(None),
    }
}

fn read_principal_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<PrincipalId> {
    let bytes: Vec<u8> = row.get(idx)?;
    PrincipalId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            "invalid PrincipalId bytes".into(),
        )
    })
}

fn read_opt_principal_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<Option<PrincipalId>> {
    let bytes: Option<Vec<u8>> = row.get(idx)?;
    match bytes {
        Some(b) => PrincipalId::try_from_slice(&b).map(Some).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                idx,
                rusqlite::types::Type::Blob,
                "invalid PrincipalId bytes".into(),
            )
        }),
        None => Ok(None),
    }
}

fn read_opt_workspace_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<Option<WorkspaceId>> {
    let bytes: Option<Vec<u8>> = row.get(idx)?;
    match bytes {
        Some(b) => WorkspaceId::try_from_slice(&b).map(Some).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                idx,
                rusqlite::types::Type::Blob,
                "invalid WorkspaceId bytes".into(),
            )
        }),
        None => Ok(None),
    }
}

fn read_opt_preset_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<Option<PresetId>> {
    let bytes: Option<Vec<u8>> = row.get(idx)?;
    match bytes {
        Some(b) => PresetId::try_from_slice(&b).map(Some).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                idx,
                rusqlite::types::Type::Blob,
                "invalid PresetId bytes".into(),
            )
        }),
        None => Ok(None),
    }
}

fn read_board_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<BoardId> {
    let bytes: Vec<u8> = row.get(idx)?;
    BoardId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            "invalid BoardId bytes".into(),
        )
    })
}

fn read_opt_board_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<Option<BoardId>> {
    let bytes: Option<Vec<u8>> = row.get(idx)?;
    match bytes {
        Some(b) => BoardId::try_from_slice(&b).map(Some).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                idx,
                rusqlite::types::Type::Blob,
                "invalid BoardId bytes".into(),
            )
        }),
        None => Ok(None),
    }
}

fn read_workspace_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<WorkspaceId> {
    let bytes: Vec<u8> = row.get(idx)?;
    WorkspaceId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            "invalid WorkspaceId bytes".into(),
        )
    })
}

fn read_preset_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<PresetId> {
    let bytes: Vec<u8> = row.get(idx)?;
    PresetId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            "invalid PresetId bytes".into(),
        )
    })
}

fn read_uuid(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<uuid::Uuid> {
    let bytes: Vec<u8> = row.get(idx)?;
    if bytes.len() == 16 {
        let mut arr = [0u8; 16];
        arr.copy_from_slice(&bytes);
        Ok(uuid::Uuid::from_bytes(arr))
    } else {
        Err(rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            "invalid UUID bytes".into(),
        ))
    }
}

/// Parse ContextState from TEXT column.
fn context_state_from_sql(s: &str) -> ContextState {
    ContextState::from_str(s).unwrap_or_else(|_| {
        warn!(state = %s, "unknown ContextState in DB, defaulting to Live");
        ContextState::Live
    })
}

/// Parse ForkKind from a TEXT column. NULL → `None`. An unknown non-null value
/// is a HARD error — a corrupt or forward-incompatible row must crash, never
/// silently degrade to `None` (which would erase fork provenance). Crash over
/// corruption.
fn fork_kind_from_sql(s: Option<String>) -> SqliteResult<Option<ForkKind>> {
    match s {
        None => Ok(None),
        Some(v) => ForkKind::from_str(&v).map(Some).map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Text,
                format!("unknown ForkKind '{v}'").into(),
            )
        }),
    }
}

/// Parse DocKind from TEXT column.
fn doc_kind_from_sql(s: &str) -> DocKind {
    DocKind::from_str(s).unwrap_or_else(|_| {
        warn!(kind = %s, "unknown DocKind in DB, defaulting to Conversation");
        DocKind::Conversation
    })
}

/// Current time as Unix milliseconds.
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Validate a label: no colons allowed (reserved for tag:prefix syntax).
pub(crate) fn validate_label(label: &str) -> KernelDbResult<()> {
    if label.contains(':') {
        return Err(KernelDbError::InvalidLabel(format!(
            "label '{}' must not contain ':'",
            label
        )));
    }
    if label.is_empty() {
        return Err(KernelDbError::InvalidLabel(
            "label must not be empty".to_string(),
        ));
    }
    Ok(())
}

/// Validate a durable export name before storing it. Contextual construction
/// and switching use the same kaish identifier rule: ASCII letter/underscore
/// first, then ASCII alphanumeric/underscore.
fn validate_env_key(key: &str) -> KernelDbResult<()> {
    let mut chars = key.chars();
    let starts_ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_');
    if !starts_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(KernelDbError::InvalidEnvKey(format!(
            "env key {key:?} is not a valid shell identifier — must start with an ASCII \
             letter or underscore, and contain only ASCII letters, digits, or underscores"
        )));
    }
    if crate::invocation::SHELL_VARS.contains(&key) {
        return Err(KernelDbError::InvalidEnvKey(format!(
            "env key {key:?} is set by the kernel for each command; a context cannot export it"
        )));
    }
    Ok(())
}

/// Validate and normalize a `context_egress` host (`docs/character-authority.md`, "The
/// rule"): a bare DNS name, a loopback literal (`localhost`, `127.0.0.1`,
/// `::1`, or any IP address that parses as loopback), or exactly `*` for
/// every host. No scheme, path, port, whitespace, or wildcard other than
/// the single literal `*`. Lowercases the result, so storage and lookup
/// never disagree on case.
pub(crate) fn validate_egress_host(host: &str) -> KernelDbResult<String> {
    let bad = || {
        KernelDbError::InvalidEgressHost(format!(
            "egress host {host:?} is not valid — use a bare DNS name (example: \"crates.io\"), \
             a loopback literal (\"localhost\", \"127.0.0.1\", \"::1\"), or \"*\" for every host; \
             no scheme, path, port, whitespace, or wildcard other than \"*\""
        ))
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace()) {
        return Err(bad());
    }
    if host == "*" {
        return Ok(host.to_string());
    }
    let lower = host.to_ascii_lowercase();
    // An IP literal is accepted only as a loopback address — any other
    // address is not a form this table understands today.
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        return if ip.is_loopback() { Ok(ip.to_string()) } else { Err(bad()) };
    }
    if lower == "localhost" {
        return Ok(lower);
    }
    // A bare DNS name: no scheme separator, no path, no port, and no
    // wildcard other than the literal `*` already handled above.
    if lower.contains("://") || lower.contains('/') || lower.contains(':') || lower.contains('*') {
        return Err(bad());
    }
    Ok(lower)
}

/// Map constraint violations to typed errors.
///
/// SQLite extended error codes distinguish UNIQUE (2067) from FOREIGN KEY (787).
/// We use `ConstraintViolation` as the primary code for both, so we check the
/// extended code to produce the right error variant.
fn map_unique_violation(e: rusqlite::Error, msg: impl Into<String>) -> KernelDbError {
    if let rusqlite::Error::SqliteFailure(err, ref detail) = e
        && err.code == rusqlite::ErrorCode::ConstraintViolation
    {
        // SQLITE_CONSTRAINT_FOREIGNKEY = 787
        if err.extended_code == 787 {
            let detail_str = detail.as_deref().unwrap_or("foreign key constraint failed");
            return KernelDbError::Validation(detail_str.to_string());
        }
        // SQLITE_CONSTRAINT_UNIQUE = 2067, or any other constraint
        return KernelDbError::LabelConflict(msg.into());
    }
    KernelDbError::Db(e)
}

// ============================================================================
// KernelDb
// ============================================================================

/// Bounded in-memory log of committed context rotations so `SystemWeather` can
/// count public rotation cadence while excluding hidden contexts.
const MAX_ROTATION_EVENTS: usize = 512;

#[derive(Default)]
struct RotationEventLog {
    next_seq: u64,
    entries: std::collections::VecDeque<(u64, ContextId, ContextId)>,
}

/// Lightweight ID-only visibility snapshot consumed by `SystemWeather`.
#[derive(Debug, Default)]
pub struct WeatherVisibilitySnapshot {
    pub hidden: HashSet<ContextId>,
    pub pending_ask_contexts: Vec<Vec<u8>>,
}

/// SQLite database for kernel context metadata.
pub struct KernelDb {
    conn: Connection,
    /// Character authority files; `None` leaves bindings unbounded by a
    /// ceiling (`docs/character-authority.md`).
    authority: Option<std::sync::Arc<crate::authority::AuthorityService>>,
    /// Per-context count of committed writes to the stored binding rows,
    /// including a prune the database made on its own (an observed
    /// authority-file change). A broker cache entry is current only while its
    /// recorded count equals this one ([`KernelDb::binding_generation`]).
    binding_generations: std::sync::Mutex<std::collections::HashMap<ContextId, u64>>,
    /// Whether block rows can be kept on this connection, answered on first
    /// use ([`KernelDb::block_rows_available`]).
    block_rows_ok: std::sync::OnceLock<bool>,
    /// Case-sensitive label prefixes that mark a context as isolated
    /// (default `["isolated-"]`). Kept in sync with
    /// [`Kernel::set_isolated_label_prefixes`](crate::Kernel::set_isolated_label_prefixes).
    isolated_label_prefixes: Vec<String>,
    /// Bounded recent committed rotations `(seq, predecessor, successor)`.
    rotation_events: parking_lot::Mutex<RotationEventLog>,
    /// Owns the throwaway directory a `temporary()` database was opened
    /// under; `None` for every `open()`. Held only for its `Drop` — removing
    /// the directory (and the `.db` file inside it) once nothing can reach
    /// this handle anymore.
    #[cfg(any(test, feature = "test-util"))]
    _temp_dir: Option<tempfile::TempDir>,
}

impl KernelDb {
    // ========================================================================
    // Connection and open
    // ========================================================================

    pub(crate) fn conn_for_ledger(&self) -> &Connection {
        &self.conn
    }

    /// Record a committed rotation in the bounded in-memory ring.
    pub(crate) fn record_committed_rotation(&self, predecessor: ContextId, successor: ContextId) {
        let mut log = self.rotation_events.lock();
        log.next_seq = log.next_seq.saturating_add(1);
        let seq = log.next_seq;
        log.entries.push_back((seq, predecessor, successor));
        while log.entries.len() > MAX_ROTATION_EVENTS {
            log.entries.pop_front();
        }
    }

    /// Return `(latest_seq, rotations_after_seq)` as `(predecessor, successor)` pairs.
    pub fn rotation_events_since(&self, after_seq: u64) -> (u64, Vec<(ContextId, ContextId)>) {
        let log = self.rotation_events.lock();
        let pairs = log
            .entries
            .iter()
            .filter(|(seq, _, _)| *seq > after_seq)
            .map(|(_, pred, succ)| (*pred, *succ))
            .collect();
        (log.next_seq, pairs)
    }

    /// Return every context (live or archived) whose label starts with any non-empty
    /// prefix in `prefixes`.
    pub fn private_labeled_contexts(&self, prefixes: &[String]) -> KernelDbResult<Vec<ContextId>> {
        if !prefixes.iter().any(|p| !p.is_empty()) {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT context_id, label FROM contexts WHERE label IS NOT NULL")?;
        let rows = stmt.query_map([], |row| {
            Ok((read_context_id(row, 0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (ctx, label) = row?;
            if prefixes.iter().any(|p| !p.is_empty() && label.starts_with(p)) {
                out.push(ctx);
            }
        }
        Ok(out)
    }

    /// Lightweight single-pass visibility snapshot for `SystemWeather`.
    ///
    /// Returns the exact set of hidden `ContextId`s (`isolated_contexts`,
    /// `console_assists`, `internal_actors`-performed contexts, plus contexts
    /// whose label matches `isolated_label_prefixes` or `private_prefixes`) and
    /// raw `context_id` BLOBs of `pending` approvals — avoiding full
    /// `ApprovalRow` hydration and per-context lineage queries. Any SQL error
    /// propagates loudly so callers fail closed.
    pub fn weather_visibility_snapshot(
        &self,
        private_prefixes: &[String],
    ) -> KernelDbResult<WeatherVisibilitySnapshot> {
        let mut hidden = HashSet::new();

        {
            let mut stmt = self.conn.prepare(
                "SELECT context_id FROM isolated_contexts
                 UNION
                 SELECT assist_ctx FROM console_assists
                 UNION
                 SELECT c.context_id FROM contexts c
                   JOIN internal_actors i ON i.principal_id = c.performer",
            )?;
            let rows = stmt.query_map([], |row| read_context_id(row, 0))?;
            for row in rows {
                hidden.insert(row?);
            }
        }

        let has_isolated_prefix = self.isolated_label_prefixes.iter().any(|p| !p.is_empty());
        let has_private_prefix = private_prefixes.iter().any(|p| !p.is_empty());
        if has_isolated_prefix || has_private_prefix {
            let mut stmt = self
                .conn
                .prepare("SELECT context_id, label FROM contexts WHERE label IS NOT NULL")?;
            let rows = stmt.query_map([], |row| {
                Ok((read_context_id(row, 0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (ctx, label) = row?;
                if self.is_isolated_label(&label)
                    || private_prefixes
                        .iter()
                        .any(|p| !p.is_empty() && label.starts_with(p))
                {
                    hidden.insert(ctx);
                }
            }
        }

        let pending_ask_contexts: Vec<Vec<u8>> = {
            let mut stmt = self
                .conn
                .prepare("SELECT context_id FROM approvals WHERE status = 'pending'")?;
            let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
            rows.collect::<SqliteResult<_>>()?
        };

        Ok(WeatherVisibilitySnapshot {
            hidden,
            pending_ask_contexts,
        })
    }

    /// Cheap check used when recording a rotation event so hidden-context
    /// rotations cannot evict unread public rotations from the bounded ring.
    pub(crate) fn is_db_hidden_context(&self, ctx: ContextId) -> KernelDbResult<bool> {
        if self.isolated_context_owner(ctx)?.is_some() {
            return Ok(true);
        }
        if self.console_private_owner(ctx)?.is_some() {
            return Ok(true);
        }
        Ok(false)
    }

    /// The file this database was opened from, or `None` for an in-memory
    /// connection.
    pub fn file_path(&self) -> Option<std::path::PathBuf> {
        self.conn.path().filter(|p| !p.is_empty()).map(std::path::PathBuf::from)
    }

    /// The connection, mutably, for tests that install a SQLite authorizer
    /// to inject a read or write fault (`Connection::authorizer` takes
    /// `&mut self`).
    #[cfg(test)]
    pub(crate) fn conn_for_test_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Open or create at the given path. A database below the schema floor
    /// is refused before anything is written ([`floor`]); any other gets
    /// whatever it lacks of the schema ([`Self::create_schema`]). rc
    /// lifecycle scripts are files under `/config/rc`, not rows (see
    /// `seed_scripts` and `rc/mod.rs`), seeded to disk at server boot.
    pub fn open<P: AsRef<Path>>(path: P) -> KernelDbResult<Self> {
        if let Some(parent) = path.as_ref().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let path = path.as_ref();
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Closing the last connection folds the write-ahead log into the
        // file. A refused database keeps both as they are.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        let new = Self::check_schema_floor(&conn)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        Self::init_connection(&conn)?;
        // One transaction, so a new database never holds part of a schema
        // without the floor marker.
        let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        Self::create_schema(&tx)?;
        if new {
            Self::record_schema_floor(&tx)?;
        }
        tx.commit()?;
        Self::mark_restart_in_ledger(&conn)?;
        Ok(Self {
            conn,
            authority: None,
            binding_generations: std::sync::Mutex::new(std::collections::HashMap::new()),
            block_rows_ok: std::sync::OnceLock::new(),
            isolated_label_prefixes: vec!["isolated-".to_string()],
            rotation_events: parking_lot::Mutex::new(RotationEventLog::default()),
            #[cfg(any(test, feature = "test-util"))]
            _temp_dir: None,
        })
    }

    /// Under WAL, `synchronous = NORMAL` fsyncs at checkpoint instead of on
    /// every commit, and stays consistent through a process crash; only a
    /// power loss or kernel panic can drop the most recent commits. The
    /// default `FULL` fsyncs every commit, and a streaming turn commits once
    /// per delta.
    ///
    /// `journal_size_limit` caps how large the `-wal` file is allowed to grow
    /// before a checkpoint truncates it back down; SQLite's default is -1
    /// (no limit), which lets the WAL's high-water mark become permanent disk
    /// cost with no correctness benefit.
    fn init_connection(conn: &Connection) -> SqliteResult<()> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 67108864;",
        )?;
        Ok(())
    }

    /// Create whatever this database lacks of the current schema, and do the
    /// writes every open owes it. A column added to an existing table is not
    /// created here: see `floor.rs`.
    fn create_schema(conn: &Connection) -> KernelDbResult<()> {
        conn.execute_batch(SCHEMA)?;
        approval_ledger::create_schema(conn)?;
        Self::ensure_singleton_kernel(conn)?;
        conn.execute_batch(actor_instance::SCHEMA)?;
        conn.execute_batch(actor_instance::DELIVERY_SCHEMA)?;
        conn.execute_batch(actor_instance::INBOX_SCHEMA)?;
        conn.execute_batch(actor_instance::NOTEBOOK_SCHEMA)?;
        conn.execute_batch(actor_instance::SLEEP_SCHEMA)?;
        conn.execute_batch(actor_instance::CHECK_SCHEMA)?;
        conn.execute_batch(actor_instance::REMINDER_SCHEMA)?;
        Self::pin_shown_roster_digits(conn)?;
        Self::ensure_context_guards(conn)?;
        Self::refresh_track_periods(conn)?;
        Ok(())
    }

    /// Jump the approval ledger's change generation forward, once per open,
    /// which for the live kernel is the process restart it marks.
    ///
    /// The counter is durable, so it is already monotonic; the gap covers a
    /// crash mid-transaction or a database restored from a backup, where a
    /// client could otherwise be handed a generation it already held with
    /// different facts behind it. A failure fails the open: a kernel unable
    /// to advance it would hand out change notifications indistinguishable
    /// from the previous boot's.
    fn mark_restart_in_ledger(conn: &Connection) -> KernelDbResult<()> {
        approval_ledger::generation::bump_for_restart(conn)?;
        Ok(())
    }

    fn has_column(conn: &Connection, table: &str, column: &str) -> KernelDbResult<bool> {
        Ok(conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1)"),
            [column], |row| row.get(0),
        )?)
    }

    fn has_table(conn: &Connection, table: &str) -> KernelDbResult<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table], |row| row.get(0),
        )?)
    }

    /// Open an existing `kernel.db` as a genuine read-only SQLite connection:
    /// no `SCHEMA` execution and no floor check. `open()` always writes, even
    /// when the schema is complete — unusable for a reader
    /// that must never contend with a live server's write connection.
    ///
    /// The lockout-recovery CLI (`kaijutsu-server list-characters`) and
    /// `add-key --as`'s name lookup: both read `kernel.db` while a server
    /// may already be holding it open, and both must work with the service
    /// stopped. Fails loudly if the file does not exist or is not a
    /// kaijutsu `kernel.db` — there is nothing sensible to fall back to.
    pub fn open_read_only<P: AsRef<Path>>(path: P) -> KernelDbResult<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self {
            conn,
            authority: None,
            binding_generations: std::sync::Mutex::new(std::collections::HashMap::new()),
            block_rows_ok: std::sync::OnceLock::new(),
            isolated_label_prefixes: vec!["isolated-".to_string()],
            rotation_events: parking_lot::Mutex::new(RotationEventLog::default()),
            #[cfg(any(test, feature = "test-util"))]
            _temp_dir: None,
        })
    }

    /// Create a real, file-backed database under a fresh throwaway directory,
    /// owned by the returned handle: the directory (and the `.db` file inside
    /// it) is removed when this `KernelDb` drops.
    ///
    /// Never `:memory:`. A `:memory:` connection is per-connection state that
    /// never touches a file, so two `in_memory()` handles used to be two
    /// separate, unrelated databases even though the name suggested shared
    /// state — and none of it exercised WAL mode, file locking, or reopening
    /// across a restart, all of which durability work needs to hit. `open()`
    /// and `temporary()` run the identical setup sequence; the only difference is a real file under a directory
    /// nobody but this handle knows about.
    ///
    /// Test-only: gated behind `cfg(test)` for this crate's own tests and
    /// `feature = "test-util"` for integration tests and other crates
    /// (`kaijutsu-server`) that opt in — never reachable from production code.
    #[cfg(any(test, feature = "test-util"))]
    pub fn temporary() -> KernelDbResult<Self> {
        let dir = tempfile::tempdir().expect("create temporary kernel db directory");
        let mut db = Self::open(dir.path().join("kernel.db"))?;
        db._temp_dir = Some(dir);
        Ok(db)
    }

    /// Install the authority service that bounds every binding this handle
    /// reads.
    pub fn set_authority(&mut self, authority: std::sync::Arc<crate::authority::AuthorityService>) {
        self.authority = Some(authority);
    }

    // ========================================================================
    // Transactions and maintenance
    // ========================================================================

    /// Run `f` as one SQLite transaction on this connection. Commits when
    /// `f` returns `Ok`; an `Err` rolls back every write `f` made. Fails if a
    /// transaction is already open on the connection.
    pub fn in_transaction<T>(
        &self,
        f: impl FnOnce(&Self) -> KernelDbResult<T>,
    ) -> KernelDbResult<T> {
        let tx = self.conn.unchecked_transaction()?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }

    /// Run a WAL checkpoint in TRUNCATE mode: flush committed WAL frames into
    /// the main database file and shrink the `-wal` file back to zero.
    ///
    /// Without proactive checkpoints the WAL grows between SQLite's automatic
    /// 1000-page checkpoints, and a bare-file read of the main `.db` lags
    /// behind committed history — the mechanism behind the 2026-06-11
    /// journaling-forensics misread (no data was lost; the main file was
    /// simply stale while ~4 MB of newer ops sat only in `kernel.db-wal`).
    ///
    /// Returns `(busy, log_frames, checkpointed_frames)` as SQLite reports
    /// them. `busy == 1` means a concurrent reader/writer on another
    /// connection prevented a full truncate; the checkpoint is best-effort
    /// and the caller treats busy as non-fatal.
    pub fn checkpoint(&self) -> KernelDbResult<(i64, i64, i64)> {
        let row = self.conn.query_row(
            "PRAGMA wal_checkpoint(TRUNCATE)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(row)
    }

    /// Hot-backup this database into a fresh file at `path` via SQLite's
    /// native `VACUUM INTO` — a single consistent, already-compacted
    /// snapshot that's safe to run against a live writer (unlike a bare `cp`
    /// of `kernel.db`, which can race the `-wal` file and produce a torn or
    /// stale copy). No prior `checkpoint()` call is required — `VACUUM INTO`
    /// reads a consistent snapshot regardless of WAL state.
    ///
    /// The path is bound as a query parameter (`VACUUM INTO ?1`), not
    /// string-interpolated, so a path containing `'` or other SQL
    /// metacharacters can't break out of the statement.
    ///
    /// SQLite refuses to overwrite an existing target file — that error
    /// surfaces as-is (`KernelDbError::Db`) rather than being papered over by
    /// pre-deleting the target, so a caller can never silently clobber an
    /// existing backup by name collision.
    pub fn vacuum_into<P: AsRef<Path>>(&self, path: P) -> KernelDbResult<()> {
        let path_str = path.as_ref().to_str().ok_or_else(|| {
            KernelDbError::Validation(format!(
                "backup path is not valid UTF-8: {}",
                path.as_ref().display()
            ))
        })?;
        self.conn.execute("VACUUM INTO ?1", params![path_str])?;
        Ok(())
    }

    // ========================================================================
    // Test hooks
    // ========================================================================

    /// Force every subsequent write on this connection to fail with
    /// SQLite's read-only error, without touching schema or data — used to
    /// prove a write path leaves prior state untouched when the write
    /// itself fails partway. Never compiled outside test builds.
    #[cfg(test)]
    pub(crate) fn set_query_only_for_test(&self, on: bool) -> KernelDbResult<()> {
        let pragma = if on { "PRAGMA query_only = ON;" } else { "PRAGMA query_only = OFF;" };
        self.conn.execute_batch(pragma)?;
        Ok(())
    }
}

// ============================================================================
// LLM configuration helpers shared by llm_backends and llm_characters
// ============================================================================
//
// SQL is the source of truth for model configuration — there is no TOML in
// this path. Every write validates loudly and every failure bubbles: a
// swallowed config write means the kernel talks to the wrong model, which is
// exactly the silent-wrong-answer this project refuses.

fn read_backend_id(row: &rusqlite::Row<'_>, idx: usize) -> SqliteResult<BackendId> {
    let bytes: Vec<u8> = row.get(idx)?;
    BackendId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "backend_id blob is not 16 bytes",
            )),
        )
    })
}

/// The `thinking_style` tokens the providers accept; `llm/claude/build.rs`
/// refuses any other at turn build.
pub const THINKING_STYLES: [&str; 4] = ["off", "auto", "adaptive", "budget"];

/// Range-check the shared tunable knobs. Loud rejection, never a clamp — the
/// SQL CHECKs say the same thing, but a Rust-side error names the knob and
/// the legal range instead of surfacing `SQLITE_CONSTRAINT`.
fn validate_tunables(
    max_tokens: Option<i64>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    thinking_budget: Option<i64>,
    thinking_style: Option<&str>,
) -> KernelDbResult<()> {
    if let Some(v) = max_tokens
        && v <= 0
    {
        return Err(KernelDbError::Validation(format!(
            "max_tokens must be a positive integer (got {v})"
        )));
    }
    if let Some(v) = temperature
        && !(0.0..=2.0).contains(&v)
    {
        return Err(KernelDbError::Validation(format!(
            "temperature must be in 0.0..=2.0 (got {v})"
        )));
    }
    if let Some(v) = top_p
        && !(v > 0.0 && v <= 1.0)
    {
        return Err(KernelDbError::Validation(format!(
            "top_p must be in (0.0, 1.0] (got {v})"
        )));
    }
    if let Some(v) = thinking_budget
        && v <= 0
    {
        return Err(KernelDbError::Validation(format!(
            "thinking_budget must be a positive integer (got {v})"
        )));
    }
    if let Some(v) = thinking_style
        && !THINKING_STYLES.contains(&v)
    {
        return Err(KernelDbError::Validation(format!(
            "thinking_style must be one of {} (got {v:?})",
            THINKING_STYLES.join(", ")
        )));
    }
    Ok(())
}

// ============================================================================
// Row parsers
// ============================================================================

fn row_to_document_row(row: &rusqlite::Row<'_>) -> SqliteResult<DocumentRow> {
    let kind_str: String = row.get(2)?;
    Ok(DocumentRow {
        document_id: read_context_id(row, 0)?,
        workspace_id: read_workspace_id(row, 1)?,
        doc_kind: doc_kind_from_sql(&kind_str),
        language: row.get(3)?,
        path: row.get(4)?,
        created_at: row.get(5)?,
        created_by: read_principal_id(row, 6)?,
    })
}

fn row_to_context_row(row: &rusqlite::Row<'_>) -> SqliteResult<ContextRow> {
    let state_str: String = row.get(3)?;
    let fork_kind_str: Option<String> = row.get(7)?;

    Ok(ContextRow {
        context_id: read_context_id(row, 0)?,
        label: row.get(1)?,
        system_prompt: row.get(2)?,
        context_state: context_state_from_sql(&state_str),
        created_at: row.get(4)?,
        created_by: read_principal_id(row, 5)?,
        forked_from: read_opt_context_id(row, 6)?,
        fork_kind: fork_kind_from_sql(fork_kind_str)?,
        archived_at: row.get(8)?,
        workspace_id: read_opt_workspace_id(row, 9)?,
        preset_id: read_opt_preset_id(row, 10)?,
        concluded_at: row.get(11)?,
        last_activity_at: row.get(12)?,
        promoted_at: row.get(13)?,
        pinned_slot: row.get(21)?,
        demoted_at: row.get(14)?,
        paused_at: row.get(15)?,
        origin_host: row.get(16)?,
        performer: read_opt_principal_id(row, 17)?,
        supervisor_ctx: read_opt_context_id(row, 18)?,
        persona: row.get(19)?,
        board_id: read_opt_board_id(row, 20)?,
    })
}

fn row_to_edge_row(row: &rusqlite::Row<'_>) -> SqliteResult<ContextEdgeRow> {
    Ok(ContextEdgeRow {
        edge_id: read_uuid(row, 0)?,
        source_id: read_context_id(row, 1)?,
        target_id: read_context_id(row, 2)?,
        metadata: row.get(3)?,
        created_at: row.get(4)?,
    })
}

fn row_to_preset_row(row: &rusqlite::Row<'_>) -> SqliteResult<PresetRow> {
    Ok(PresetRow {
        preset_id: read_preset_id(row, 0)?,
        label: row.get(1)?,
        description: row.get(2)?,
        created_at: row.get(3)?,
        created_by: read_principal_id(row, 4)?,
    })
}

fn row_to_character_row(row: &rusqlite::Row<'_>) -> SqliteResult<CharacterRow> {
    Ok(CharacterRow {
        principal_id: read_principal_id(row, 0)?,
        name: row.get(1)?,
        created_at: row.get(2)?,
        retired_at: row.get(3)?,
        handoff_ctx: read_opt_context_id(row, 4)?,
        root: row.get(5)?,
        root_ctx: read_opt_context_id(row, 6)?,
        rc_dir: row.get(7)?,
        console_ctx: read_opt_context_id(row, 8)?,
        mcp_hub_ctx: read_opt_context_id(row, 9)?,
    })
}

fn row_to_hook_script_row(row: &rusqlite::Row<'_>) -> SqliteResult<HookScriptRow> {
    Ok(HookScriptRow {
        script_id: row.get(0)?,
        body: row.get(1)?,
        description: row.get(2)?,
        created_at: row.get(3)?,
        created_by: read_principal_id(row, 4)?,
        updated_at: row.get(5)?,
    })
}

fn row_to_workspace_row(row: &rusqlite::Row<'_>) -> SqliteResult<WorkspaceRow> {
    Ok(WorkspaceRow {
        workspace_id: read_workspace_id(row, 0)?,
        label: row.get(1)?,
        description: row.get(2)?,
        created_at: row.get(3)?,
        created_by: read_principal_id(row, 4)?,
        archived_at: row.get(5)?,
    })
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests;

