//! Block rows: a document's blocks as `blocks`, `block_chunks` and
//! `block_payloads` rows, written in the transaction that journals each
//! mutation and read back to be compared with the journal's replay.
//!
//! The rows follow the same [`SyncPayload`] the journal stores, applied in the
//! order `BlockDocument::apply_ops` applies it, so a document replayed from
//! the journal and a document read from the rows are the same document.

use std::collections::{BTreeMap, HashMap};

use kaijutsu_types::{
    BlockId, BlockKind, BlockSnapshot, ContentType, DriftKind, ErrorPayload, NotificationPayload,
    OutputData, ProvenanceTag, ResourcePayload, Role, Status, StyleSpan, TaskStatus, Tick, ToolKind,
    TrackId,
};
use rusqlite::types::Value;

use super::*;
use crate::blocks::{BlockDocument, SyncPayload};

/// A document's block rows read back into in-memory form.
#[derive(Debug)]
pub(crate) struct BlockRows {
    pub version: u64,
    /// Live blocks in `ORDER BY order_key, principal_id, seq`.
    pub live: Vec<BlockSnapshot>,
    /// Tombstoned ids, in id order.
    pub tombstones: Vec<BlockId>,
    /// Tombstones whose row keeps what a deleted block must not: characters,
    /// chunks or a payload row.
    pub tombstone_faults: BTreeMap<BlockId, String>,
    /// Each principal's next seq: one past its highest row, live or deleted.
    pub lanes: BTreeMap<PrincipalId, u64>,
}

/// Why a document's rows could not be read back.
#[derive(Debug)]
pub(crate) enum ReadRowsError {
    /// The rows cannot be read as blocks, or their tables cannot be queried:
    /// a fault in this document's rows, with the block when its key was read.
    Unreadable { block: Option<BlockId>, detail: String },
    /// Anything else: the database itself.
    Db(KernelDbError),
}

impl From<KernelDbError> for ReadRowsError {
    fn from(e: KernelDbError) -> Self {
        Self::Db(e)
    }
}

impl From<rusqlite::Error> for ReadRowsError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.into())
    }
}

impl std::fmt::Display for ReadRowsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable { detail, .. } => f.write_str(detail),
            Self::Db(e) => e.fmt(f),
        }
    }
}

impl BlockRows {
    #[cfg(test)]
    pub(crate) fn to_store_snapshot(&self, context_id: ContextId) -> crate::blocks::StoreSnapshot {
        crate::blocks::StoreSnapshot { context_id, blocks: self.live.clone(), deleted_blocks: self.tombstones.clone() }
    }
}

/// A divergence found at load, as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedDivergence {
    pub document: ContextId,
    /// When it was first found.
    pub detected_at: i64,
    pub last_seen_at: i64,
    /// How many loads found it.
    pub seen_count: u64,
    pub block: Option<BlockId>,
    pub field: String,
    pub detail: String,
}

/// Every recorded divergence, counted (one per document, block and field), and the newest few.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockRowDivergences {
    pub count: u64,
    pub newest: Vec<RecordedDivergence>,
}

/// `blocks` columns after the three key columns, in the order [`flatten`]
/// produces their values.
const BLOCK_COLUMNS: [&str; 39] = [
    "order_key", "tick", "track",
    "parent_context", "parent_principal", "parent_seq",
    "tool_call_context", "tool_call_principal", "tool_call_seq",
    "edge_context", "edge_principal", "edge_seq", "edge_shown",
    "role", "kind", "status", "content_type", "task_status",
    "collapsed", "ephemeral", "excluded", "turn_scoped", "is_error", "edited_since_ingest",
    "exit_code", "tool_kind", "tool_name", "tool_use_id",
    "source_context", "source_model", "drift_kind", "file_path", "input_source",
    "provenance_transform", "provenance_version",
    "char_len", "created_at", "updated_at", "deleted_at",
];

/// `block_payloads` columns after the three key columns.
const PAYLOAD_COLUMNS: [&str; 12] = [
    "tool_input", "stderr", "signature", "summary", "output", "error", "notification",
    "resource", "model_content", "shell_envelope", "provider_payload", "style_spans",
];

const KEY_WHERE: &str = "document_id = ?1 AND principal_id = ?2 AND seq = ?3";

fn corrupt(id: &BlockId, what: impl std::fmt::Display) -> KernelDbError {
    KernelDbError::Corrupt(format!("block {}: {what}", id.to_key()))
}

fn int(id: &BlockId, field: &str, value: u64) -> KernelDbResult<i64> {
    i64::try_from(value).map_err(|_| corrupt(id, format_args!("{field} {value} exceeds SQLite's integer range")))
}

fn blob(bytes: &[u8; 16]) -> Value {
    Value::Blob(bytes.to_vec())
}

fn text(value: &Option<String>) -> Value {
    value.clone().map_or(Value::Null, Value::Text)
}

fn flag(value: bool) -> Value {
    Value::Integer(i64::from(value))
}

fn json<T: serde::Serialize>(id: &BlockId, field: &str, value: &Option<T>) -> KernelDbResult<Value> {
    match value {
        None => Ok(Value::Null),
        Some(value) => serde_json::to_string(value)
            .map(Value::Text)
            .map_err(|e| corrupt(id, format_args!("{field} does not serialize: {e}"))),
    }
}

/// A block reference as three values: context, principal, seq. `wrapping`
/// stores a `seq` above `i64::MAX` as its signed bits instead of refusing it:
/// an input edge names whatever block the client says it showed, and a journal
/// written before edges were checked may hold one that no block has. The other
/// references name blocks the document holds, whose `seq` the kernel minted.
fn reference(values: &mut Vec<Value>, id: &BlockId, field: &str, target: &Option<BlockId>, wrapping: bool) -> KernelDbResult<()> {
    match target {
        None => values.extend([Value::Null, Value::Null, Value::Null]),
        Some(target) => values.extend([
            blob(target.context_id.as_bytes()),
            blob(target.principal_id.as_bytes()),
            Value::Integer(if wrapping { target.seq as i64 } else { int(id, field, target.seq)? }),
        ]),
    }
    Ok(())
}

/// A snapshot split into the three tables' values. Every `BlockSnapshot` field
/// is named here, with no `..`: adding a field to the snapshot stops the build
/// until it is given a column.
struct Flat<'a> {
    /// Values for [`BLOCK_COLUMNS`].
    block: Vec<Value>,
    /// Values for [`PAYLOAD_COLUMNS`], or `None` when every one is NULL.
    payload: Option<Vec<Value>>,
    content: &'a str,
}

/// `order_key` is the key the block holds in the document, which a snapshot
/// may not carry.
fn flatten<'a>(snapshot: &'a BlockSnapshot, order_key: &str, deleted_at: Option<i64>) -> KernelDbResult<Flat<'a>> {
    let BlockSnapshot {
        id, parent_id, role, status, kind, content, collapsed, ephemeral, excluded, turn_scoped,
        created_at, tool_kind, tool_name, tool_input, tool_use_id, tool_call_id, exit_code,
        is_error, stderr, signature, output, source_context, source_model, drift_kind, file_path,
        error, notification, resource, task_status, content_type, order_key: _, tick, track,
        updated_at, style_spans, provenance, edited_since_ingest, summary, edge_block, edge_shown,
        model_content, shell_envelope, provider_payload, input_source,
    } = snapshot;

    let mut block = Vec::with_capacity(BLOCK_COLUMNS.len());
    block.push(Value::Text(order_key.to_string()));
    block.push(tick.map_or(Value::Null, |t| Value::Integer(t.get())));
    block.push(track.as_ref().map_or(Value::Null, |t| Value::Text(t.as_str().to_string())));
    reference(&mut block, id, "parent_id", parent_id, false)?;
    reference(&mut block, id, "tool_call_id", tool_call_id, false)?;
    reference(&mut block, id, "edge_block", edge_block, true)?;
    // A pure value, never ordered or summed: a journal may hold a `u64` above
    // `i64::MAX`, so its bits are stored as the signed integer and read back
    // as `u64`.
    block.push(match edge_shown {
        None => Value::Null,
        Some(shown) => Value::Integer(*shown as i64),
    });
    block.push(Value::Text(role.as_str().to_string()));
    block.push(Value::Text(kind.as_str().to_string()));
    block.push(Value::Text(status.as_str().to_string()));
    block.push(Value::Text(content_type.as_mime().to_string()));
    block.push(Value::Text(task_status.as_str().to_string()));
    for value in [collapsed, ephemeral, excluded, turn_scoped, is_error, edited_since_ingest] {
        block.push(flag(*value));
    }
    block.push(exit_code.map_or(Value::Null, |code| Value::Integer(i64::from(code))));
    block.push(tool_kind.map_or(Value::Null, |k| Value::Text(k.as_str().to_string())));
    block.push(text(tool_name));
    block.push(text(tool_use_id));
    block.push(source_context.map_or(Value::Null, |c| blob(c.as_bytes())));
    block.push(text(source_model));
    block.push(drift_kind.map_or(Value::Null, |k| Value::Text(k.as_str().to_string())));
    block.push(text(file_path));
    block.push(text(input_source));
    block.push(provenance.as_ref().map_or(Value::Null, |p| Value::Text(p.transform.clone())));
    block.push(provenance.as_ref().map_or(Value::Null, |p| Value::Integer(i64::from(p.version))));
    // A tombstone keeps no text, whatever the in-memory block still carries.
    let char_len = if deleted_at.is_some() { 0 } else { content.chars().count() as u64 };
    block.push(Value::Integer(int(id, "char_len", char_len)?));
    block.push(Value::Integer(int(id, "created_at", *created_at)?));
    block.push(Value::Integer(int(id, "updated_at", *updated_at)?));
    block.push(deleted_at.map_or(Value::Null, Value::Integer));
    debug_assert_eq!(block.len(), BLOCK_COLUMNS.len());

    let spans = if style_spans.is_empty() { None } else { Some(style_spans) };
    let payload = vec![
        text(tool_input), text(stderr), text(signature), text(summary),
        json(id, "output", output)?, json(id, "error", error)?,
        json(id, "notification", notification)?, json(id, "resource", resource)?,
        text(model_content), text(shell_envelope), text(provider_payload),
        json(id, "style_spans", &spans)?,
    ];
    debug_assert_eq!(payload.len(), PAYLOAD_COLUMNS.len());
    let payload = payload.iter().any(|v| *v != Value::Null).then_some(payload);
    Ok(Flat { block, payload, content })
}

fn key(id: &BlockId, document: &ContextId) -> KernelDbResult<[Value; 3]> {
    Ok([blob(document.as_bytes()), blob(id.principal_id.as_bytes()), Value::Integer(int(id, "seq", id.seq)?)])
}

fn insert_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let marks: Vec<String> = (1..=BLOCK_COLUMNS.len() + 3).map(|n| format!("?{n}")).collect();
        format!(
            "INSERT INTO blocks (document_id, principal_id, seq, {}) VALUES ({})",
            BLOCK_COLUMNS.join(", "), marks.join(", ")
        )
    })
}

fn update_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let sets: Vec<String> = BLOCK_COLUMNS.iter().enumerate().map(|(n, c)| format!("{c} = ?{}", n + 4)).collect();
        format!("UPDATE blocks SET {} WHERE {KEY_WHERE}", sets.join(", "))
    })
}

fn payload_upsert_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let marks: Vec<String> = (1..=PAYLOAD_COLUMNS.len() + 3).map(|n| format!("?{n}")).collect();
        format!(
            "INSERT OR REPLACE INTO block_payloads (document_id, principal_id, seq, {}) VALUES ({})",
            PAYLOAD_COLUMNS.join(", "), marks.join(", ")
        )
    })
}

fn expect_one(id: &BlockId, changed: usize, what: &str) -> KernelDbResult<()> {
    if changed == 1 { Ok(()) } else { Err(corrupt(id, format_args!("{what} changed {changed} rows, expected 1"))) }
}

fn replace_chunks(conn: &Connection, document: &ContextId, id: &BlockId, content: &str) -> KernelDbResult<()> {
    let [d, p, s] = key(id, document)?;
    conn.prepare_cached("DELETE FROM block_chunks WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
        .execute(rusqlite::params![d, p, s])?;
    if !content.is_empty() {
        append_chunk(conn, document, id, content)?;
    }
    Ok(())
}

/// Add a chunk after the block's last one. Parameters: document, principal,
/// seq, body.
pub(crate) const APPEND_CHUNK_SQL: &str =
    "INSERT INTO block_chunks (document_id, principal_id, seq, chunk_no, body)
     SELECT ?1, ?2, ?3, COALESCE(MAX(chunk_no) + 1, 0), ?4 FROM block_chunks
     WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3";

fn append_chunk(conn: &Connection, document: &ContextId, id: &BlockId, body: &str) -> KernelDbResult<()> {
    let [d, p, s] = key(id, document)?;
    conn.prepare_cached(APPEND_CHUNK_SQL)?.execute(rusqlite::params![d, p, s, body])?;
    Ok(())
}

/// A block with more chunks than this is merged into one when it finishes.
const MERGE_CHUNKS_ABOVE: i64 = 16;

/// Merge a finished block's chunks into one, when it has more than
/// [`MERGE_CHUNKS_ABOVE`]. Streaming adds a chunk per delta; once the block is
/// done nothing appends to it again.
fn merge_chunks(conn: &Connection, document: &ContextId, id: &BlockId) -> KernelDbResult<()> {
    let [d, p, s] = key(id, document)?;
    let count: i64 = conn
        .prepare_cached("SELECT count(*) FROM block_chunks WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
        .query_row(rusqlite::params![d.clone(), p.clone(), s.clone()], |row| row.get(0))?;
    if count <= MERGE_CHUNKS_ABOVE {
        return Ok(());
    }
    let mut body = String::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT body FROM block_chunks WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3 ORDER BY chunk_no",
        )?;
        let mut rows = stmt.query(rusqlite::params![d, p, s])?;
        while let Some(row) = rows.next()? {
            body.push_str(&row.get::<_, String>(0)?);
        }
    }
    replace_chunks(conn, document, id, &body)
}

fn write_payload(conn: &Connection, document: &ContextId, id: &BlockId, payload: Option<Vec<Value>>) -> KernelDbResult<()> {
    let [d, p, s] = key(id, document)?;
    match payload {
        Some(values) => {
            let mut params = vec![d, p, s];
            params.extend(values);
            conn.prepare_cached(payload_upsert_sql())?.execute(rusqlite::params_from_iter(params))?;
        }
        None => {
            conn.prepare_cached("DELETE FROM block_payloads WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
                .execute(rusqlite::params![d, p, s])?;
        }
    }
    Ok(())
}

/// Insert a block's three rows.
fn insert_block(conn: &Connection, document: &ContextId, snapshot: &BlockSnapshot, order_key: &str, deleted_at: Option<i64>) -> KernelDbResult<()> {
    let flat = flatten(snapshot, order_key, deleted_at)?;
    let mut params = key(&snapshot.id, document)?.to_vec();
    params.extend(flat.block);
    conn.prepare_cached(insert_sql())?.execute(rusqlite::params_from_iter(params))?;
    if deleted_at.is_none() {
        if !flat.content.is_empty() {
            append_chunk(conn, document, &snapshot.id, flat.content)?;
        }
        if flat.payload.is_some() {
            write_payload(conn, document, &snapshot.id, flat.payload)?;
        }
    }
    Ok(())
}

/// Replace every column, the payload and the text of an existing block.
fn replace_block(conn: &Connection, document: &ContextId, snapshot: &BlockSnapshot, order_key: &str) -> KernelDbResult<()> {
    let flat = flatten(snapshot, order_key, None)?;
    let mut params = key(&snapshot.id, document)?.to_vec();
    params.extend(flat.block);
    let changed = conn.prepare_cached(update_sql())?.execute(rusqlite::params_from_iter(params))?;
    expect_one(&snapshot.id, changed, "replacing a block")?;
    write_payload(conn, document, &snapshot.id, flat.payload)?;
    replace_chunks(conn, document, &snapshot.id, flat.content)
}

/// Mirror `BlockDocument::apply_ops` onto the rows. `doc` is the document
/// after the mutation, for what the payload does not say: a new block's key
/// when its snapshot has none, and the text after an edit that is not an append.
fn apply_payload(conn: &Connection, document: &ContextId, payload: &SyncPayload, doc: &BlockDocument) -> KernelDbResult<()> {
    for snapshot in &payload.new_blocks {
        let order_key = match &snapshot.order_key {
            Some(key) => key.clone(),
            None => doc.block_order_key(&snapshot.id).ok_or_else(|| corrupt(&snapshot.id, "new block is missing from the document"))?,
        };
        insert_block(conn, document, snapshot, &order_key, None)?;
    }

    for header in &payload.updated_headers {
        let [d, p, s] = key(&header.id, document)?;
        let mut params = vec![d, p, s];
        let mut parent = Vec::new();
        reference(&mut parent, &header.id, "parent_id", &header.parent_id, false)?;
        params.extend(parent);
        params.extend([
            Value::Text(header.role.as_str().to_string()),
            Value::Text(header.kind.as_str().to_string()),
            Value::Text(header.status.as_str().to_string()),
            flag(header.collapsed), flag(header.ephemeral), flag(header.excluded),
            Value::Integer(int(&header.id, "created_at", header.created_at)?),
            Value::Integer(int(&header.id, "updated_at", header.updated_at)?),
            header.tool_kind.map_or(Value::Null, |k| Value::Text(k.as_str().to_string())),
            header.exit_code.map_or(Value::Null, |c| Value::Integer(i64::from(c))),
            flag(header.is_error),
            Value::Text(header.content_type.as_mime().to_string()),
            Value::Text(header.task_status.as_str().to_string()),
        ]);
        let changed = conn
            .prepare_cached(
                "UPDATE blocks SET parent_context = ?4, parent_principal = ?5, parent_seq = ?6,
                    role = ?7, kind = ?8, status = ?9, collapsed = ?10, ephemeral = ?11, excluded = ?12,
                    created_at = ?13, updated_at = ?14, tool_kind = ?15, exit_code = ?16, is_error = ?17,
                    content_type = ?18, task_status = ?19
                 WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3",
            )?
            .execute(rusqlite::params_from_iter(params))?;
        expect_one(&header.id, changed, "a header update")?;
        if matches!(header.status, Status::Done | Status::Error) {
            merge_chunks(conn, document, &header.id)?;
        }
    }

    for snapshot in &payload.updated_snapshots {
        // A snapshot with no key leaves the block where it is, as replay does.
        let order_key = match &snapshot.order_key {
            Some(key) => key.clone(),
            None => {
                let [d, p, s] = key(&snapshot.id, document)?;
                conn.prepare_cached("SELECT order_key FROM blocks WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
                    .query_row(rusqlite::params![d, p, s], |row| row.get::<_, String>(0))
                    .map_err(|e| corrupt(&snapshot.id, format_args!("snapshot update for a block with no row: {e}")))?
            }
        };
        replace_block(conn, document, snapshot, &order_key)?;
    }

    // An append adds a chunk. Any other edit rewrites the block's text from
    // the document, once however many edits the payload holds.
    let mut touched: Vec<BlockId> = Vec::new();
    let mut rewrite: Vec<BlockId> = Vec::new();
    for (id, edit) in &payload.block_ops {
        if !touched.contains(id) {
            touched.push(*id);
        }
        if edit.pos.is_some() && !rewrite.contains(id) {
            rewrite.push(*id);
        }
    }
    for (id, edit) in &payload.block_ops {
        if edit.pos.is_none() && !rewrite.contains(id) && !edit.insert.is_empty() {
            append_chunk(conn, document, id, &edit.insert)?;
        }
    }
    for id in touched {
        let [d, p, s] = key(&id, document)?;
        if rewrite.contains(&id) {
            let snapshot = doc.get_block_snapshot(&id).ok_or_else(|| corrupt(&id, "edited block is missing from the document"))?;
            replace_chunks(conn, document, &id, &snapshot.content)?;
            let spans = if snapshot.style_spans.is_empty() { None } else { Some(snapshot.style_spans.clone()) };
            conn.prepare_cached("UPDATE block_payloads SET style_spans = ?4 WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
                .execute(rusqlite::params![d.clone(), p.clone(), s.clone(), json(&id, "style_spans", &spans)?])?;
            prune_empty_payload(conn, document, &id)?;
        }
        let char_len = doc.block_content_len(&id).ok_or_else(|| corrupt(&id, "edited block is missing from the document"))?;
        let edited = doc.block_edited_since_ingest(&id).unwrap_or(false);
        let changed = conn
            .prepare_cached("UPDATE blocks SET char_len = ?4, edited_since_ingest = ?5 WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
            .execute(rusqlite::params![d, p, s, char_len as i64, edited])?;
        expect_one(&id, changed, "a text edit")?;
    }

    let now = kaijutsu_types::now_millis() as i64;
    for id in &payload.deleted_blocks {
        let [d, p, s] = key(id, document)?;
        let changed = conn
            .prepare_cached("UPDATE blocks SET deleted_at = ?4, updated_at = ?4, char_len = 0 WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3 AND deleted_at IS NULL")?
            .execute(rusqlite::params![d.clone(), p.clone(), s.clone(), now])?;
        // Replay skips a block that is already deleted.
        if changed == 1 {
            conn.prepare_cached("DELETE FROM block_chunks WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3")?
                .execute(rusqlite::params![d, p, s])?;
            write_payload(conn, document, id, None)?;
        }
    }
    Ok(())
}

/// Remove a block's payload row when every column in it is NULL.
fn prune_empty_payload(conn: &Connection, document: &ContextId, id: &BlockId) -> KernelDbResult<()> {
    let [d, p, s] = key(id, document)?;
    let all_null = PAYLOAD_COLUMNS.iter().map(|c| format!("{c} IS NULL")).collect::<Vec<_>>().join(" AND ");
    conn.execute(
        &format!("DELETE FROM block_payloads WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3 AND {all_null}"),
        rusqlite::params![d, p, s],
    )?;
    Ok(())
}

fn set_version(conn: &Connection, document: &ContextId, version: u64) -> KernelDbResult<()> {
    let version = i64::try_from(version)
        .map_err(|_| KernelDbError::Corrupt(format!("document {document}: version {version} exceeds SQLite's integer range")))?;
    let changed = conn
        .prepare_cached("UPDATE documents SET version = ?2, rows_written = 1 WHERE document_id = ?1")?
        .execute(rusqlite::params![blob_param(document.as_bytes()), version])?;
    if changed == 1 { Ok(()) } else { Err(KernelDbError::NotFound(format!("document {document} has no row to hold its version"))) }
}

/// Count another sighting of a recorded divergence. Parameters: document,
/// principal, seq, field, now, detail.
pub(crate) const DIVERGENCE_SEEN_SQL: &str =
    "UPDATE block_row_divergences SET last_seen_at = ?5, seen_count = seen_count + 1, detail = ?6
     WHERE document_id = ?1 AND principal_id IS ?2 AND seq IS ?3 AND field = ?4";

/// Find documents that currently hold open (`running` or `waiting`) live
/// blocks, served by the partial index `idx_blocks_open`.
pub(crate) const OPEN_BLOCKS_DOCS_SQL: &str =
    "SELECT DISTINCT document_id FROM blocks
     WHERE deleted_at IS NULL AND status IN ('running', 'waiting')";

impl KernelDb {
    /// Documents that currently hold at least one live `running` or `waiting`
    /// block, queried through `idx_blocks_open` without loading any document.
    pub(crate) fn documents_with_open_blocks(&self) -> KernelDbResult<Vec<ContextId>> {
        let mut stmt = self.conn.prepare_cached(OPEN_BLOCKS_DOCS_SQL)?;
        let rows = stmt.query_map([], |row| read_context_id(row, 0))?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Copy live, non-draft block rows (plus their chunks and payloads) from
    /// `source` to `target` using `INSERT ... SELECT` inside the caller's
    /// active transaction. References pointing inside `source` are remapped to
    /// `target` when their target block is also copied, matching
    /// `BlockDocument::fork`.
    pub(crate) fn copy_block_rows_for_fork(
        conn: &Connection,
        source: ContextId,
        target: ContextId,
    ) -> KernelDbResult<()> {
        let src = blob_param(source.as_bytes());
        let dst = blob_param(target.as_bytes());
        // Select columns explicitly with context-id remaps on the three
        // BlockId reference columns.
        let copy_cols: Vec<String> = BLOCK_COLUMNS
            .iter()
            .map(|c| match *c {
                "parent_context" =>
                    "CASE WHEN b.parent_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.parent_principal AND p.seq = b.parent_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN ?2 ELSE NULL END".to_string(),
                "parent_principal" =>
                    "CASE WHEN b.parent_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.parent_principal AND p.seq = b.parent_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.parent_principal ELSE NULL END".to_string(),
                "parent_seq" =>
                    "CASE WHEN b.parent_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.parent_principal AND p.seq = b.parent_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.parent_seq ELSE NULL END".to_string(),
                "tool_call_context" =>
                    "CASE WHEN b.tool_call_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.tool_call_principal AND p.seq = b.tool_call_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN ?2 ELSE NULL END".to_string(),
                "tool_call_principal" =>
                    "CASE WHEN b.tool_call_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.tool_call_principal AND p.seq = b.tool_call_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.tool_call_principal ELSE NULL END".to_string(),
                "tool_call_seq" =>
                    "CASE WHEN b.tool_call_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.tool_call_principal AND p.seq = b.tool_call_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.tool_call_seq ELSE NULL END".to_string(),
                "edge_context" =>
                    "CASE WHEN b.edge_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.edge_principal AND p.seq = b.edge_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN ?2 ELSE NULL END".to_string(),
                "edge_principal" =>
                    "CASE WHEN b.edge_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.edge_principal AND p.seq = b.edge_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.edge_principal ELSE NULL END".to_string(),
                "edge_seq" =>
                    "CASE WHEN b.edge_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.edge_principal AND p.seq = b.edge_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.edge_seq ELSE NULL END".to_string(),
                "edge_shown" =>
                    "CASE WHEN b.edge_context = ?1 AND EXISTS (SELECT 1 FROM blocks p WHERE p.document_id = ?1 AND p.principal_id = b.edge_principal AND p.seq = b.edge_seq AND p.deleted_at IS NULL AND p.status != 'draft') THEN b.edge_shown ELSE NULL END".to_string(),
                other => format!("b.{other}"),
            })
            .collect();
        let blocks_sql = format!(
            "INSERT INTO blocks (document_id, principal_id, seq, {})
             SELECT ?2, b.principal_id, b.seq, {}
             FROM blocks b
             WHERE b.document_id = ?1 AND b.deleted_at IS NULL AND b.status != 'draft'",
            BLOCK_COLUMNS.join(", "),
            copy_cols.join(", ")
        );
        conn.execute(&blocks_sql, params![src, dst])?;
        conn.execute(
            "INSERT INTO block_chunks (document_id, principal_id, seq, chunk_no, body)
             SELECT ?2, c.principal_id, c.seq, c.chunk_no, c.body
             FROM block_chunks c
             JOIN blocks b
               ON b.document_id = c.document_id
              AND b.principal_id = c.principal_id
              AND b.seq = c.seq
             WHERE c.document_id = ?1 AND b.deleted_at IS NULL AND b.status != 'draft'",
            params![src, dst],
        )?;
        let p_cols = PAYLOAD_COLUMNS.join(", ");
        let p_select = PAYLOAD_COLUMNS.iter().map(|c| format!("p.{c}")).collect::<Vec<_>>().join(", ");
        let payloads_sql = format!(
            "INSERT INTO block_payloads (document_id, principal_id, seq, {p_cols})
             SELECT ?2, p.principal_id, p.seq, {p_select}
             FROM block_payloads p
             JOIN blocks b
               ON b.document_id = p.document_id
              AND b.principal_id = p.principal_id
              AND b.seq = p.seq
             WHERE p.document_id = ?1 AND b.deleted_at IS NULL AND b.status != 'draft'"
        );
        conn.execute(&payloads_sql, params![src, dst])?;
        let changed = conn.execute(
            "UPDATE documents SET version = 1, rows_written = 1 WHERE document_id = ?1",
            params![dst],
        )?;
        if changed != 1 {
            return Err(KernelDbError::NotFound(format!("document {target} has no row for fork copy")));
        }
        Ok(())
    }
    /// Append one asynchronously flushed streaming chunk to `block_chunks` and
    /// update `blocks.char_len` without bumping `documents.version`.
    /// No-op if the block was already deleted or replaced.
    pub(crate) fn flush_stream_chunk(
        &self,
        document_id: ContextId,
        block_id: &BlockId,
        tail: &str,
        char_len: usize,
    ) -> KernelDbResult<()> {
        if tail.is_empty() {
            return Ok(());
        }
        if !self.block_rows_available()? {
            return Err(KernelDbError::Validation(
                "block row tables are missing; cannot flush streamed chunk".into(),
            ));
        }
        self.in_transaction(|db| {
            let [d, p, s] = key(block_id, &document_id)?;
            let changed = db.conn
                .prepare_cached(
                    "UPDATE blocks SET char_len = ?4
                     WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3 AND deleted_at IS NULL",
                )?
                .execute(rusqlite::params![d, p, s, char_len as i64])?;
            if changed == 1 {
                append_chunk(&db.conn, &document_id, block_id, tail)?;
            }
            Ok(())
        })
    }

    /// Apply one journaled mutation to the document's block rows and set the
    /// document's version, inside the caller's transaction. `doc` and
    /// `version` are the document as the mutation left it.
    pub(crate) fn apply_block_rows(
        &self, document_id: ContextId, payload: &SyncPayload, doc: &BlockDocument, version: u64,
    ) -> KernelDbResult<()> {
        if !self.block_rows_available()? {
            return Err(KernelDbError::Validation(
                "block row tables are missing; cannot write block rows".into(),
            ));
        }
        apply_payload(&self.conn, &document_id, payload, doc)?;
        set_version(&self.conn, &document_id, version)
    }

    /// Write every block of `doc`, live and tombstoned, and its version, as the
    /// rows of a document that has none. Inside the caller's transaction.
    pub(crate) fn write_document_rows(
        &self, document_id: ContextId, doc: &BlockDocument, version: u64,
    ) -> KernelDbResult<()> {
        if !self.block_rows_available()? {
            return Err(KernelDbError::Validation(
                "block row tables are missing; cannot write document rows".into(),
            ));
        }
        self.clear_document_rows(document_id)?;
        for snapshot in doc.blocks_ordered() {
            let order_key = snapshot.order_key.clone().ok_or_else(|| corrupt(&snapshot.id, "a document block has no order key"))?;
            insert_block(&self.conn, &document_id, &snapshot, &order_key, None)?;
        }
        for snapshot in doc.tombstone_snapshots() {
            let order_key = snapshot.order_key.clone().ok_or_else(|| corrupt(&snapshot.id, "a tombstone has no order key"))?;
            insert_block(&self.conn, &document_id, &snapshot, &order_key, Some(snapshot.updated_at as i64))?;
        }
        set_version(&self.conn, &document_id, version)
    }

    /// Record that `divergence` was found at load. A difference already
    /// recorded for the same document, block and field is not recorded again:
    /// its `last_seen_at` and `seen_count` move. Its own statement, so the
    /// record stands even when the rebuild that follows it fails.
    pub(crate) fn record_block_row_divergence(&self, divergence: &RowDivergence) -> KernelDbResult<()> {
        let (principal, seq) = match &divergence.block {
            Some(id) => (blob(id.principal_id.as_bytes()), Value::Integer(int(id, "seq", id.seq)?)),
            None => (Value::Null, Value::Null),
        };
        let now = kaijutsu_types::now_millis() as i64;
        let document = blob(divergence.document.as_bytes());
        let seen = self.conn.execute(
            DIVERGENCE_SEEN_SQL,
            rusqlite::params![document, principal, seq, divergence.field, now, divergence.detail],
        )?;
        if seen == 0 {
            self.conn.execute(
                "INSERT INTO block_row_divergences (document_id, detected_at, last_seen_at, principal_id, seq, field, detail)
                 VALUES (?1, ?5, ?5, ?2, ?3, ?4, ?6)",
                rusqlite::params![document, principal, seq, divergence.field, now, divergence.detail],
            )?;
        }
        Ok(())
    }

    // No caller outside tests yet: a status surface reads this.
    #[allow(dead_code)]
    /// How many divergences have been recorded, and the `recent` newest, newest first.
    pub(crate) fn block_row_divergences(&self, recent: usize) -> KernelDbResult<BlockRowDivergences> {
        let count: i64 = self.conn.query_row("SELECT count(*) FROM block_row_divergences", [], |row| row.get(0))?;
        let mut stmt = self.conn.prepare(
            "SELECT document_id, detected_at, principal_id, seq, field, detail, last_seen_at, seen_count
             FROM block_row_divergences ORDER BY divergence_id DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query([i64::try_from(recent).unwrap_or(i64::MAX)])?;
        let mut newest = Vec::new();
        while let Some(row) = rows.next()? {
            let document = read_context_id(row, 0)?;
            let block = match row.get::<_, Option<i64>>(3)? {
                Some(seq) => Some(BlockId::new(document, read_principal_id(row, 2)?, seq as u64)),
                None => None,
            };
            newest.push(RecordedDivergence {
                document, detected_at: row.get(1)?, last_seen_at: row.get(6)?, seen_count: row.get::<_, i64>(7)? as u64,
                block, field: row.get(4)?, detail: row.get(5)?,
            });
        }
        Ok(BlockRowDivergences { count: count as u64, newest })
    }

    /// Delete every block row of the document, with its chunks and payloads.
    fn clear_document_rows(&self, document_id: ContextId) -> KernelDbResult<()> {
        let doc = blob_param(document_id.as_bytes());
        for table in ["block_chunks", "block_payloads", "blocks"] {
            self.conn.execute(&format!("DELETE FROM {table} WHERE document_id = ?1"), [doc])?;
        }
        Ok(())
    }

    /// Whether this connection keeps block rows: it can write, and the
    /// database has every row table and column. A read-only open for an
    /// offline tool, or a database no server has migrated yet, has no rows to
    /// write. Answered once per open. A read-write connection that finds
    /// the rows unavailable logs it once: a migrated database always has them.
    pub(crate) fn block_rows_available(&self) -> KernelDbResult<bool> {
        if let Some(known) = self.block_rows_ok.get() {
            return Ok(*known);
        }
        let readonly = self.conn.is_readonly("main")?;
        let missing = if readonly { None } else { self.missing_block_row_shape()? };
        let available = !readonly && missing.is_none();
        if self.block_rows_ok.set(available).is_ok()
            && let Some(missing) = missing
        {
            tracing::error!(missing = %missing, "Block rows are unavailable on a read-write database; writes will fail loudly");
        }
        Ok(available)
    }

    /// The first table or column the block rows need that the database lacks.
    fn missing_block_row_shape(&self) -> KernelDbResult<Option<String>> {
        let key = ["document_id", "principal_id", "seq"];
        let needs: [(&str, Vec<&str>); 5] = [
            ("documents", vec!["version", "rows_written"]),
            ("blocks", key.iter().copied().chain(BLOCK_COLUMNS).collect()),
            ("block_chunks", key.iter().copied().chain(["chunk_no", "body"]).collect()),
            ("block_payloads", key.iter().copied().chain(PAYLOAD_COLUMNS).collect()),
            ("block_row_divergences", vec!["document_id", "principal_id", "seq", "field", "detail", "last_seen_at", "seen_count"]),
        ];
        for (table, columns) in needs {
            if !Self::has_table(&self.conn, table)? {
                return Ok(Some(format!("table {table}")));
            }
            for column in columns {
                if !Self::has_column(&self.conn, table, column)? {
                    return Ok(Some(format!("column {table}.{column}")));
                }
            }
        }
        Ok(None)
    }

    /// Whether the document's rows have been written: `documents.rows_written`.
    /// A document with no blocks has been written once it is marked.
    pub(crate) fn document_has_block_rows(&self, document_id: ContextId) -> KernelDbResult<bool> {
        Ok(self.conn.query_row(
            "SELECT rows_written FROM documents WHERE document_id = ?1",
            rusqlite::params![blob_param(document_id.as_bytes())],
            |row| row.get(0),
        )?)
    }

    /// Read a document's rows back into memory. A row that cannot be read as
    /// the block it claims to be is [`ReadRowsError::Unreadable`], naming the
    /// block when its key could be read; so is a row table that cannot be
    /// queried. A tombstone that is not empty is kept in
    /// [`BlockRows::tombstone_faults`] for the comparison to report.
    pub(crate) fn read_block_rows(&self, document_id: ContextId) -> Result<BlockRows, ReadRowsError> {
        let doc_param = blob_param(document_id.as_bytes());
        let unreadable = |block: Option<BlockId>, what: &str, e: &dyn std::fmt::Display| ReadRowsError::Unreadable {
            block, detail: format!("document {document_id}: {what}: {e}"),
        };
        let version: i64 = self.conn
            .query_row("SELECT version FROM documents WHERE document_id = ?1", [doc_param], |row| row.get(0))
            .map_err(|e| match e {
                rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::FromSqlConversionFailure(..) =>
                    unreadable(None, "version cannot be read", &e),
                other => ReadRowsError::Db(other.into()),
            })?;
        let version = u64::try_from(version).map_err(|_| unreadable(None, "negative version", &version))?;

        let is_row_value_error = |e: &rusqlite::Error| {
            matches!(
                e,
                rusqlite::Error::InvalidColumnType(..)
                    | rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::IntegralValueOutOfRange(..)
                    | rusqlite::Error::InvalidColumnIndex(..)
            )
        };
        let mut chunks: HashMap<(PrincipalId, u64), String> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT principal_id, seq, body FROM block_chunks WHERE document_id = ?1
                 ORDER BY principal_id, seq, chunk_no",
            ).map_err(|e| ReadRowsError::Db(e.into()))?;
            let mut rows = stmt.query([doc_param]).map_err(|e| ReadRowsError::Db(e.into()))?;
            while let Some(row) = rows.next().map_err(|e| {
                if is_row_value_error(&e) {
                    unreadable(None, "block_chunks cannot be read", &e)
                } else {
                    ReadRowsError::Db(e.into())
                }
            })? {
                let (principal, seq) = (|| -> rusqlite::Result<_> { Ok((read_principal_id(row, 0)?, row.get::<_, i64>(1)? as u64)) })()
                    .map_err(|e| unreadable(None, "a block_chunks row has no readable key", &e))?;
                let body: String = row.get(2)
                    .map_err(|e| unreadable(Some(BlockId::new(document_id, principal, seq)), "a chunk cannot be read", &e))?;
                chunks.entry((principal, seq)).or_default().push_str(&body);
            }
        }

        let columns = BLOCK_COLUMNS.iter().map(|c| format!("b.{c}")).collect::<Vec<_>>().join(", ");
        let payload_columns = PAYLOAD_COLUMNS.iter().map(|c| format!("p.{c}")).collect::<Vec<_>>().join(", ");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT b.principal_id, b.seq, {columns}, {payload_columns}, p.document_id IS NOT NULL
             FROM blocks b LEFT JOIN block_payloads p
               ON p.document_id = b.document_id AND p.principal_id = b.principal_id AND p.seq = b.seq
             WHERE b.document_id = ?1
             ORDER BY b.deleted_at IS NOT NULL, b.order_key, b.principal_id, b.seq",
        )).map_err(|e| ReadRowsError::Db(e.into()))?;
        let mut live = Vec::new();
        let mut tombstones = Vec::new();
        let mut tombstone_faults = BTreeMap::new();
        let mut lanes: BTreeMap<PrincipalId, u64> = BTreeMap::new();
        let mut rows = stmt.query([doc_param]).map_err(|e| ReadRowsError::Db(e.into()))?;
        while let Some(row) = rows.next().map_err(|e| {
            if is_row_value_error(&e) {
                unreadable(None, "blocks cannot be read", &e)
            } else {
                ReadRowsError::Db(e.into())
            }
        })? {
            let (principal, seq) = (|| -> rusqlite::Result<_> { Ok((read_principal_id(row, 0)?, row.get::<_, i64>(1)? as u64)) })()
                .map_err(|e| unreadable(None, "a blocks row has no readable key", &e))?;
            let id = BlockId::new(document_id, principal, seq);
            let lane = lanes.entry(principal).or_insert(0);
            *lane = (*lane).max(seq + 1);
            let content = chunks.remove(&(principal, seq)).unwrap_or_default();
            // A column of the wrong type or a malformed id is a fault in this
            // row, not in the connection.
            let (snapshot, tombstone) = snapshot_from_row(row, id, content).map_err(|e| match e {
                KernelDbError::Db(e) => unreadable(Some(id), "a row column cannot be read", &e),
                KernelDbError::Corrupt(what) => ReadRowsError::Unreadable { block: Some(id), detail: what },
                other => ReadRowsError::Db(other),
            })?;
            match tombstone {
                Some(fault) => {
                    tombstones.push(id);
                    if let Some(fault) = fault {
                        tombstone_faults.insert(id, fault);
                    }
                }
                None => live.push(snapshot),
            }
        }
        if let Some(((principal, seq), _)) = chunks.into_iter().next() {
            let id = BlockId::new(document_id, principal, seq);
            return Err(unreadable(Some(id), "has chunks but no block row", &"orphan chunks"));
        }
        let orphan_payload: Option<(Vec<u8>, i64)> = self
            .conn
            .query_row(
                "SELECT p.principal_id, p.seq FROM block_payloads p
                 WHERE p.document_id = ?1
                   AND NOT EXISTS (
                       SELECT 1 FROM blocks b
                       WHERE b.document_id = p.document_id
                         AND b.principal_id = p.principal_id
                         AND b.seq = p.seq
                   )
                 LIMIT 1",
                [doc_param],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| ReadRowsError::Db(e.into()))?;
        if let Some((principal_bytes, seq)) = orphan_payload {
            let principal = PrincipalId::try_from_slice(&principal_bytes)
                .ok_or_else(|| unreadable(None, "a block_payloads row has no readable key", &"invalid principal"))?;
            let seq = u64::try_from(seq)
                .map_err(|_| unreadable(None, "a block_payloads row has a negative seq", &seq))?;
            let id = BlockId::new(document_id, principal, seq);
            return Err(unreadable(Some(id), "has a payload row but no block row", &"orphan payload"));
        }
        tombstones.sort();
        Ok(BlockRows { version, live, tombstones, tombstone_faults, lanes })
    }
}

fn parse<T>(id: &BlockId, field: &str, value: &str, parsed: Option<T>) -> KernelDbResult<T> {
    parsed.ok_or_else(|| corrupt(id, format_args!("unknown {field} '{value}'")))
}

fn read_reference(row: &rusqlite::Row<'_>, at: usize, id: &BlockId, field: &str, wrapping: bool) -> KernelDbResult<Option<BlockId>> {
    let context: Option<Vec<u8>> = row.get(at)?;
    let principal: Option<Vec<u8>> = row.get(at + 1)?;
    let seq: Option<i64> = row.get(at + 2)?;
    match (context, principal, seq) {
        (None, None, None) => Ok(None),
        (Some(context), Some(principal), Some(seq)) => {
            let context = ContextId::try_from_slice(&context).ok_or_else(|| corrupt(id, format_args!("{field} context is not an id")))?;
            let principal = PrincipalId::try_from_slice(&principal).ok_or_else(|| corrupt(id, format_args!("{field} principal is not an id")))?;
            let seq = if wrapping { seq as u64 } else { u64::try_from(seq).map_err(|_| corrupt(id, format_args!("{field} seq is negative")))? };
            Ok(Some(BlockId::new(context, principal, seq)))
        }
        _ => Err(corrupt(id, format_args!("{field} is partly set"))),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(row: &rusqlite::Row<'_>, at: usize, id: &BlockId, field: &str) -> KernelDbResult<Option<T>> {
    let raw: Option<String> = row.get(at)?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(|e| corrupt(id, format_args!("{field} does not parse: {e}"))))
        .transpose()
}

/// Read one joined row (key columns, then [`BLOCK_COLUMNS`], then
/// [`PAYLOAD_COLUMNS`], then whether a payload row exists) as a snapshot.
/// The second value is `None` for a live block; for a tombstone it holds what
/// the row keeps that a deleted block must not, if anything.
fn snapshot_from_row(row: &rusqlite::Row<'_>, id: BlockId, content: String) -> KernelDbResult<(BlockSnapshot, Option<Option<String>>)> {
    // Column positions: 0 principal, 1 seq, then BLOCK_COLUMNS from 2.
    let b = |name: &str| 2 + BLOCK_COLUMNS.iter().position(|c| *c == name).expect("a block column");
    let p = |name: &str| 2 + BLOCK_COLUMNS.len() + PAYLOAD_COLUMNS.iter().position(|c| *c == name).expect("a payload column");

    let role: String = row.get(b("role"))?;
    let kind: String = row.get(b("kind"))?;
    let status: String = row.get(b("status"))?;
    let content_type: String = row.get(b("content_type"))?;
    let task_status: String = row.get(b("task_status"))?;
    let tool_kind: Option<String> = row.get(b("tool_kind"))?;
    let drift_kind: Option<String> = row.get(b("drift_kind"))?;
    let track: Option<String> = row.get(b("track"))?;
    let source_context: Option<Vec<u8>> = row.get(b("source_context"))?;
    let provenance_transform: Option<String> = row.get(b("provenance_transform"))?;
    let provenance_version: Option<i64> = row.get(b("provenance_version"))?;
    let tick: Option<i64> = row.get(b("tick"))?;
    let edge_shown: Option<i64> = row.get(b("edge_shown"))?;
    let exit_code: Option<i64> = row.get(b("exit_code"))?;
    let char_len: i64 = row.get(b("char_len"))?;
    let deleted_at: Option<i64> = row.get(b("deleted_at"))?;
    let flag = |name: &str| -> KernelDbResult<bool> { Ok(row.get::<_, i64>(b(name))? != 0) };

    // A tombstone keeps no text: what it does keep is reported, not read.
    let tombstone_fault = deleted_at.is_some().then(|| {
        let has_payload = row.get::<_, bool>(2 + BLOCK_COLUMNS.len() + PAYLOAD_COLUMNS.len()).unwrap_or(true);
        let mut kept = Vec::new();
        if char_len != 0 { kept.push(format!("char_len {char_len}")); }
        if !content.is_empty() { kept.push(format!("{} characters of chunks", content.chars().count())); }
        if has_payload { kept.push("a payload row".to_string()); }
        (!kept.is_empty()).then(|| format!("block {}: a tombstone keeps {}", id.to_key(), kept.join(", ")))
    });
    if tombstone_fault.is_none() && char_len != content.chars().count() as i64 {
        return Err(corrupt(&id, format_args!("char_len {char_len} but its chunks hold {} characters", content.chars().count())));
    }

    let role_parsed = Role::from_str(&role);
    let kind_parsed = BlockKind::from_str(&kind);
    let status_parsed = Status::from_str(&status);
    let task_parsed = TaskStatus::from_str(&task_status);
    let content_type_parsed = ContentType::from_mime(&content_type);
    if content_type_parsed.as_mime() != content_type {
        return Err(corrupt(&id, format_args!("unknown content_type '{content_type}'")));
    }

    let snapshot = BlockSnapshot {
        id,
        parent_id: read_reference(row, b("parent_context"), &id, "parent", false)?,
        role: parse(&id, "role", &role, role_parsed)?,
        status: parse(&id, "status", &status, status_parsed)?,
        kind: parse(&id, "kind", &kind, kind_parsed)?,
        content,
        collapsed: flag("collapsed")?,
        ephemeral: flag("ephemeral")?,
        excluded: flag("excluded")?,
        turn_scoped: flag("turn_scoped")?,
        created_at: row.get::<_, i64>(b("created_at"))? as u64,
        tool_kind: tool_kind.as_deref().map(|v| parse(&id, "tool_kind", v, ToolKind::from_str(v))).transpose()?,
        tool_name: row.get(b("tool_name"))?,
        tool_input: row.get(p("tool_input"))?,
        tool_use_id: row.get(b("tool_use_id"))?,
        tool_call_id: read_reference(row, b("tool_call_context"), &id, "tool_call", false)?,
        exit_code: exit_code.map(|c| i32::try_from(c).map_err(|_| corrupt(&id, "exit_code out of range"))).transpose()?,
        is_error: flag("is_error")?,
        stderr: row.get(p("stderr"))?,
        signature: row.get(p("signature"))?,
        output: read_json::<OutputData>(row, p("output"), &id, "output")?,
        source_context: source_context
            .map(|b| ContextId::try_from_slice(&b).ok_or_else(|| corrupt(&id, "source_context is not an id")))
            .transpose()?,
        source_model: row.get(b("source_model"))?,
        drift_kind: drift_kind.as_deref().map(|v| parse(&id, "drift_kind", v, DriftKind::from_str(v))).transpose()?,
        file_path: row.get(b("file_path"))?,
        error: read_json::<ErrorPayload>(row, p("error"), &id, "error")?,
        notification: read_json::<NotificationPayload>(row, p("notification"), &id, "notification")?,
        resource: read_json::<ResourcePayload>(row, p("resource"), &id, "resource")?,
        task_status: parse(&id, "task_status", &task_status, task_parsed)?,
        content_type: content_type_parsed,
        order_key: Some(row.get(b("order_key"))?),
        tick: tick.map(Tick::new),
        track: track.map(|t| TrackId::new(t).map_err(|e| corrupt(&id, format_args!("track: {e}")))).transpose()?,
        updated_at: row.get::<_, i64>(b("updated_at"))? as u64,
        style_spans: read_json::<Vec<StyleSpan>>(row, p("style_spans"), &id, "style_spans")?.unwrap_or_default(),
        provenance: match (provenance_transform, provenance_version) {
            (None, None) => None,
            (Some(transform), Some(version)) => Some(ProvenanceTag {
                transform,
                version: u32::try_from(version).map_err(|_| corrupt(&id, "provenance_version out of range"))?,
            }),
            _ => return Err(corrupt(&id, "provenance is partly set")),
        },
        edited_since_ingest: flag("edited_since_ingest")?,
        summary: row.get(p("summary"))?,
        edge_block: read_reference(row, b("edge_context"), &id, "edge", true)?,
        edge_shown: edge_shown.map(|s| s as u64),
        model_content: row.get(p("model_content"))?,
        shell_envelope: row.get(p("shell_envelope"))?,
        provider_payload: row.get(p("provider_payload"))?,
        input_source: row.get(b("input_source"))?,
    };
    Ok((snapshot, tombstone_fault))
}

// ── Comparison ─────────────────────────────────────────────────────────

#[cfg(test)]
fn digest(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// How a text field shows in a difference: its length and a hash, never the text.
#[cfg(test)]
trait TextField {
    fn text_field(&self) -> Option<&str>;
}

#[cfg(test)]
impl TextField for String {
    fn text_field(&self) -> Option<&str> {
        Some(self)
    }
}

#[cfg(test)]
impl TextField for Option<String> {
    fn text_field(&self) -> Option<&str> {
        self.as_deref()
    }
}

#[cfg(test)]
fn describe_text(name: &str, rows: Option<&str>, journal: Option<&str>) -> String {
    let show = |text: Option<&str>| match text {
        None => "absent".to_string(),
        Some(text) => format!("{} chars, hash {}", text.chars().count(), digest(text)),
    };
    format!("{name}: rows {}, journal replay {}", show(rows), show(journal))
}

/// The first field on which two snapshots of one block differ. Every
/// `BlockSnapshot` field is listed in exactly one group; the destructure has
/// no `..`, so a new field stops the build until it is placed in a group.
/// `scalar` fields print both values, `text` fields their length and hash,
/// `opaque` fields only that they differ.
#[cfg(test)]
fn first_field_difference(rows: &BlockSnapshot, journal: &BlockSnapshot) -> Option<(&'static str, String)> {
    macro_rules! fields {
        (scalar [$($s:ident),*]; text [$($t:ident),*]; opaque [$($o:ident),*]) => {{
            let BlockSnapshot { $($s: _,)* $($t: _,)* $($o: _,)* } = rows;
            $( if rows.$s != journal.$s {
                return Some((stringify!($s), format!("{}: rows {:?}, journal replay {:?}", stringify!($s), rows.$s, journal.$s)));
            } )*
            $( if rows.$t != journal.$t {
                return Some((stringify!($t), describe_text(stringify!($t), rows.$t.text_field(), journal.$t.text_field())));
            } )*
            $( if rows.$o != journal.$o {
                return Some((stringify!($o), format!("{}: differs", stringify!($o))));
            } )*
        }};
    }
    fields! {
        scalar [
            id, parent_id, role, status, kind, collapsed, ephemeral, excluded, turn_scoped,
            created_at, tool_kind, tool_call_id, exit_code, is_error, source_context, drift_kind,
            task_status, content_type, order_key, tick, track, updated_at, provenance,
            edited_since_ingest, edge_block, edge_shown
        ];
        text [
            content, tool_name, tool_input, tool_use_id, stderr, signature, source_model,
            file_path, summary, model_content, shell_envelope, provider_payload, input_source
        ];
        opaque [output, error, notification, resource, style_spans]
    }
    None
}

/// The first difference between a document's rows and its journal replay:
/// the block it concerns when there is one, the field (or kind of difference)
/// and a description of both sides that never holds block text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowDivergence {
    pub document: ContextId,
    pub block: Option<BlockId>,
    pub field: String,
    pub detail: String,
}

impl RowDivergence {
    pub(crate) fn new(document: ContextId, block: Option<BlockId>, field: impl Into<String>, detail: String) -> Self {
        Self { document, block, field: field.into(), detail }
    }
}

impl std::fmt::Display for RowDivergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "document {}: {}", self.document, self.detail)
    }
}

/// `Ok` when `rows` are the document `doc` at `version`: the same live blocks
/// in the same order with the same fields, the same tombstones, the same next
/// seq per principal. Otherwise the first difference, naming the document, the
/// block and the field, and never block text.
#[cfg(test)]
pub(crate) fn compare_block_rows(
    document_id: ContextId, rows: &BlockRows, doc: &BlockDocument, version: u64,
) -> Result<(), RowDivergence> {
    let diverged = |block: Option<BlockId>, field: &str, detail: String| Err(RowDivergence::new(document_id, block, field, detail));
    if rows.version != version {
        return diverged(None, "version", format!("version: rows {}, journal replay {version}", rows.version));
    }

    let expected = doc.block_ids_ordered();
    let in_rows: std::collections::HashSet<BlockId> = rows.live.iter().map(|b| b.id).collect();
    let in_doc: std::collections::HashSet<BlockId> = expected.iter().copied().collect();
    for id in &expected {
        if !in_rows.contains(id) {
            return if rows.tombstones.contains(id) {
                diverged(Some(*id), "live_block_tombstoned_in_rows",
                    format!("block {}: tombstone in the rows, live in the journal replay", id.to_key()))
            } else {
                diverged(Some(*id), "live_block_missing_from_rows", format!("block {}: missing from the rows", id.to_key()))
            };
        }
    }
    for block in &rows.live {
        if !in_doc.contains(&block.id) {
            return diverged(Some(block.id), "block_absent_from_journal",
                format!("block {}: in the rows, absent from the journal replay", block.id.to_key()));
        }
    }
    if let Some(position) = (0..expected.len()).find(|n| rows.live[*n].id != expected[*n]) {
        return diverged(Some(expected[position]), "document_order", format!(
            "document order, position {position}: rows have block {}, journal replay has block {}",
            rows.live[position].id.to_key(), expected[position].to_key(),
        ));
    }
    for block in &rows.live {
        let replayed = doc.get_block_snapshot(&block.id).expect("listed in document order");
        if let Some((field, difference)) = first_field_difference(block, &replayed) {
            return diverged(Some(block.id), field, format!("block {}, {difference}", block.id.to_key()));
        }
    }

    let tombstones: std::collections::BTreeSet<BlockId> = doc.tombstone_snapshots().into_iter().map(|b| b.id).collect();
    let row_tombstones: std::collections::BTreeSet<BlockId> = rows.tombstones.iter().copied().collect();
    if let Some(id) = row_tombstones.difference(&tombstones).next() {
        return diverged(Some(*id), "tombstone_not_in_journal",
            format!("block {}: tombstone in the rows, not in the journal replay", id.to_key()));
    }
    if let Some(id) = tombstones.difference(&row_tombstones).next() {
        return diverged(Some(*id), "tombstone_missing_from_rows",
            format!("block {}: tombstone in the journal replay, not in the rows", id.to_key()));
    }

    if let Some((id, fault)) = rows.tombstone_faults.iter().next() {
        return diverged(Some(*id), "tombstone_not_empty", fault.clone());
    }

    let lanes = doc.seq_lanes();
    if rows.lanes != lanes {
        let principal = lanes.keys().chain(rows.lanes.keys()).find(|p| rows.lanes.get(p) != lanes.get(p)).expect("the maps differ");
        return diverged(None, "next_seq", format!(
            "next seq for principal {principal}: rows {:?}, journal replay {:?}",
            rows.lanes.get(principal), lanes.get(principal),
        ));
    }
    Ok(())
}
