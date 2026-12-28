//! Documents, oplog, block provenance, and snapshots.

use super::*;

/// Starts the `block_provenance` transform of a row naming who edited a block.
/// A change to a block by someone other than its author.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockChange {
    Edited,
    Deleted,
    Excluded,
    /// Its status was set to something other than done.
    Status,
    /// A fork named it and copied none of it.
    LeftOut,
}

impl BlockChange {
    const ALL: [Self; 5] = [Self::Edited, Self::Deleted, Self::Excluded, Self::Status, Self::LeftOut];

    fn prefix(self) -> &'static str {
        match self {
            Self::Edited => "edited-by:",
            Self::Deleted => "deleted-by:",
            Self::Excluded => "excluded-by:",
            Self::Status => "status-by:",
            Self::LeftOut => "left-out-by:",
        }
    }
}

/// A document row — the document content layer.
#[derive(Debug, Clone)]
pub struct DocumentRow {
    pub document_id: ContextId,
    pub workspace_id: WorkspaceId,
    pub doc_kind: DocKind,
    pub language: Option<String>,
    pub path: Option<String>,
    pub created_at: i64,
    pub created_by: PrincipalId,
}

/// A doc_snapshots row — compaction checkpoint.
///
/// `state` is the whole document, so there is no separate text column: the
/// text is what decoding `state` produces. A reader that wants only the text
/// still decodes, which is the cost of having one copy instead of two that
/// can disagree.
#[derive(Debug, Clone)]
pub struct DocSnapshotRow {
    pub document_id: ContextId,
    pub seq: i64,
    pub version: i64,
    pub state: Vec<u8>,
    pub created_at: i64,
}

impl KernelDb {
    /// Record a delivery in the same transaction as its insert or release.
    pub(crate) fn record_drift_delivery(&self, block: BlockId, delivery_seq: u64) -> KernelDbResult<()> {
        let integer = |n| i64::try_from(n).map_err(|_| KernelDbError::Corrupt("drift delivery sequence exceeds SQLite's range".into()));
        self.conn.execute(
            "INSERT INTO drift_deliveries (context_id, sender, delivery_seq, block_seq) VALUES (?1, ?2, ?3, ?4)",
            params![blob_param(block.context_id.as_bytes()), blob_param(block.principal_id.as_bytes()), integer(delivery_seq)?, integer(block.seq)?],
        )?;
        Ok(())
    }

    /// Current high-water mark for new waits. Empty correspondence starts at zero.
    pub(crate) fn drift_delivery_head(&self, context: ContextId, sender: PrincipalId) -> KernelDbResult<u64> {
        let version: i64 = self.conn.query_row(
            "SELECT coalesce(max(delivery_seq), 0) FROM drift_deliveries WHERE context_id = ?1 AND sender = ?2",
            params![blob_param(context.as_bytes()), blob_param(sender.as_bytes())], |row| row.get(0),
        )?;
        u64::try_from(version).map_err(|_| KernelDbError::Corrupt("negative drift delivery sequence".into()))
    }

    /// Ordered candidates; the block store still owns current visibility.
    pub(crate) fn drift_deliveries_after(
        &self, context: ContextId, sender: PrincipalId, after: u64,
    ) -> KernelDbResult<Vec<(u64, BlockId)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT delivery_seq, block_seq FROM drift_deliveries
             WHERE context_id = ?1 AND sender = ?2 AND delivery_seq > ?3 ORDER BY delivery_seq LIMIT 64",
        )?;
        let after = i64::try_from(after).map_err(|_| KernelDbError::Corrupt("drift cursor exceeds SQLite's range".into()))?;
        let rows = stmt.query_map(params![blob_param(context.as_bytes()), blob_param(sender.as_bytes()), after], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.map(|row| {
            let (version, seq) = row?;
            let unsigned = |n| u64::try_from(n).map_err(|_| KernelDbError::Corrupt("negative drift delivery sequence".into()));
            Ok((unsigned(version)?, BlockId::new(context, sender, unsigned(seq)?)))
        }).collect()
    }

    /// Insert a new document.
    pub fn insert_document(&self, row: &DocumentRow) -> KernelDbResult<()> {
        Self::write_document(&self.conn, row)
            .map_err(|e| self.classify_document_insert_error(e, row))
    }

    /// Insert a document row against `conn` (a `&Connection` or a
    /// `&Transaction` via deref). Shared by `insert_document` and the
    /// transactional `insert_document_with_op`. Returns the raw SQLite error
    /// so the caller can classify a constraint violation by reading the
    /// database back. Does NOT commit.
    pub(super) fn write_document(conn: &Connection, row: &DocumentRow) -> SqliteResult<()> {
        conn.execute(
            "INSERT INTO documents (
                document_id, workspace_id, doc_kind,
                language, path, created_at, created_by
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                blob_param(row.document_id.as_bytes()),
                blob_param(row.workspace_id.as_bytes()),
                row.doc_kind.as_str(),
                row.language,
                row.path,
                row.created_at,
                blob_param(row.created_by.as_bytes()),
            ],
        )?;
        Ok(())
    }

    /// Insert a document row and run `then` (its initial block rows and any
    /// companion rows) in ONE transaction: all commit or none do.
    pub(crate) fn insert_document_with_then(
        &mut self,
        row: &DocumentRow,
        then: impl FnOnce(&Self) -> KernelDbResult<()>,
    ) -> KernelDbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let doc_err = Self::write_document(&tx, row).err();
        let then_err = match &doc_err {
            None => then(self).err(),
            Some(_) => None,
        };
        if doc_err.is_none() && then_err.is_none() {
            tx.commit()?;
            return Ok(());
        }
        tx.rollback()?;
        match (doc_err, then_err) {
            (Some(e), _) => Err(self.classify_document_insert_error(e, row)),
            (None, Some(e)) => Err(e),
            (None, None) => unreachable!("one of the two writes failed"),
        }
    }

    /// Insert a document row and its first op in ONE transaction: both commit
    /// or neither does.
    ///
    /// A document row that commits without its first op is unreadable. The
    /// boot replay finds no snapshot and no oplog, builds an empty document,
    /// and every read of it answers "exists but has no blocks" — the shape
    /// `BlockStore::load_from_db`'s boot repair now sweeps. Writing the two
    /// rows in separate transactions is what leaves that gap;
    /// `BlockStore::create_document_with_block` closes it by coming here.
    ///
    /// `seq` is the op's oplog sequence, 1 for a document's first op.
    pub fn insert_document_with_op(
        &mut self,
        row: &DocumentRow,
        seq: i64,
        payload: &[u8],
    ) -> KernelDbResult<()> {
        self.insert_document_with_op_then(row, seq, payload, |_| Ok(()))
    }

    /// [`Self::insert_document_with_op`], with `then` run in the same
    /// transaction after the op: the first block's rows. An error from `then`
    /// rolls back the row and the op like a failed op write.
    pub(crate) fn insert_document_with_op_then(
        &mut self,
        row: &DocumentRow,
        seq: i64,
        payload: &[u8],
        then: impl FnOnce(&Self) -> KernelDbResult<()>,
    ) -> KernelDbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let doc_err = Self::write_document(&tx, row).err();
        let op_err = match doc_err {
            None => Self::write_op(&tx, row.document_id, seq, payload).err(),
            Some(_) => None,
        };
        let then_err = match (&doc_err, &op_err) {
            (None, None) => then(self).err(),
            _ => None,
        };
        if doc_err.is_none() && op_err.is_none() && then_err.is_none() {
            tx.commit()?;
            return Ok(());
        }
        tx.rollback()?;
        match (doc_err, op_err, then_err) {
            (Some(e), _, _) => Err(self.classify_document_insert_error(e, row)),
            (None, Some(e), _) => Err(e.into()),
            (None, None, Some(e)) => Err(e),
            (None, None, None) => unreachable!("one of the three writes failed"),
        }
    }

    /// Classify an `insert_document` constraint-violation failure by READING
    /// THE DB BACK, never by inspecting the SQLite/kaijutsu error message
    /// text — `map_unique_violation` flattens every UNIQUE conflict into the
    /// same `LabelConflict` string, which makes a benign PRIMARY KEY
    /// duplicate indistinguishable from other constraint violations by
    /// message text alone.
    ///
    /// FK violations (extended code 787) and anything that isn't a
    /// constraint violation delegate straight to `map_unique_violation`,
    /// preserving today's `Validation` mapping exactly.
    pub(super) fn classify_document_insert_error(
        &self,
        e: rusqlite::Error,
        row: &DocumentRow,
    ) -> KernelDbError {
        let is_constraint_violation = matches!(
            &e,
            rusqlite::Error::SqliteFailure(err, _)
                if err.code == rusqlite::ErrorCode::ConstraintViolation
                    && err.extended_code != 787
        );
        if !is_constraint_violation {
            return map_unique_violation(e, "document already exists or path conflict");
        }

        // Which constraint fired? Read back, don't guess from the message.
        match self.get_document(row.document_id) {
            Ok(Some(_)) => return KernelDbError::DuplicateDocument(row.document_id),
            Ok(None) => {}
            Err(read_err) => return read_err,
        }
        // The read-back doesn't explain the failure — don't fabricate a
        // classification, fall through to the existing generic mapping.
        map_unique_violation(e, "document already exists or path conflict")
    }

    /// Insert a document, ignoring if it already exists (idempotent).
    pub fn insert_document_or_ignore(&self, row: &DocumentRow) -> KernelDbResult<()> {
        Self::write_document_or_ignore(&self.conn, row)
    }

    /// Insert-or-ignore a document row against `conn` (a `&Connection` or a
    /// `&Transaction` via deref). Shared by `insert_document_or_ignore` and
    /// the transactional `insert_forked_context`. Does NOT commit.
    pub(super) fn write_document_or_ignore(conn: &Connection, row: &DocumentRow) -> KernelDbResult<()> {
        conn.execute(
            "INSERT OR IGNORE INTO documents (
                document_id, workspace_id, doc_kind,
                language, path, created_at, created_by
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                blob_param(row.document_id.as_bytes()),
                blob_param(row.workspace_id.as_bytes()),
                row.doc_kind.as_str(),
                row.language,
                row.path,
                row.created_at,
                blob_param(row.created_by.as_bytes()),
            ],
        )?;
        Ok(())
    }

    /// Get a document by ID.
    pub fn get_document(&self, id: ContextId) -> KernelDbResult<Option<DocumentRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT document_id, workspace_id, doc_kind,
                    language, path, created_at, created_by
             FROM documents WHERE document_id = ?1",
        )?;
        let mut rows = stmt.query(params![blob_param(id.as_bytes())])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_document_row(row)?))
        } else {
            Ok(None)
        }
    }

    /// List all documents in this kernel.
    pub fn list_documents(&self) -> KernelDbResult<Vec<DocumentRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT document_id, workspace_id, doc_kind,
                    language, path, created_at, created_by
             FROM documents
             ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], row_to_document_row)?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// List documents filtered by kind.
    pub fn list_documents_by_kind(&self, kind: DocKind) -> KernelDbResult<Vec<DocumentRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT document_id, workspace_id, doc_kind,
                    language, path, created_at, created_by
             FROM documents WHERE doc_kind = ?1
             ORDER BY created_at",
        )?;
        let rows = stmt.query_map(params![kind.as_str()], row_to_document_row)?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Delete a document that has no context. Context history is retained.
    pub fn delete_document(&self, id: ContextId) -> KernelDbResult<bool> {
        let tx = self.conn.unchecked_transaction()?;
        if self.get_context(id)?.is_some() {
            return Err(KernelDbError::Validation(format!(
                "context history is retained; use `kj context archive '{id}'`"
            )));
        }
        let deleted = tx.execute(
            "DELETE FROM documents WHERE document_id = ?1",
            params![blob_param(id.as_bytes())],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    /// Append an op to the journal for a document.
    pub fn append_op(
        &self,
        document_id: ContextId,
        seq: i64,
        payload: &[u8],
    ) -> KernelDbResult<()> {
        Self::write_op(&self.conn, document_id, seq, payload)?;
        Ok(())
    }

    /// Append an op row against `conn` (a `&Connection` or a `&Transaction`
    /// via deref). Shared by `append_op` and the transactional
    /// `insert_document_with_op`. Does NOT commit.
    pub(super) fn write_op(
        conn: &Connection,
        document_id: ContextId,
        seq: i64,
        payload: &[u8],
    ) -> SqliteResult<()> {
        conn.execute(
            "INSERT INTO oplog (document_id, seq, payload) VALUES (?1, ?2, ?3)",
            params![blob_param(document_id.as_bytes()), seq, payload],
        )?;
        Ok(())
    }

    /// Store the byte-exact original an ingest transform consumed for this
    /// block (crates/kaijutsu-ansi/). `OR REPLACE`: originals are
    /// write-once in practice, but re-running an ingest hook on the same
    /// block must not fail — last write wins, and both writes carry the same
    /// bytes by construction (the hook writes what it just stripped).
    pub fn insert_block_provenance(
        &self,
        block_id: &BlockId,
        transform: &str,
        version: u32,
        original: &[u8],
    ) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO block_provenance
                 (context_id, principal_id, block_seq, transform, version, original)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                blob_param(block_id.context_id.as_bytes()),
                blob_param(block_id.principal_id.as_bytes()),
                block_id.seq as i64,
                transform,
                version,
                original,
            ],
        )?;
        Ok(())
    }

    /// Fetch the stored original for one (block, transform), or `None` — a
    /// block whose `provenance` tag names a transform with no row here is a
    /// detectable gap (crash between the block write and this row), and
    /// callers report it rather than inventing bytes.
    pub fn get_block_provenance(
        &self,
        block_id: &BlockId,
        transform: &str,
    ) -> KernelDbResult<Option<(u32, Vec<u8>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT version, original FROM block_provenance
                 WHERE context_id = ?1 AND principal_id = ?2
                   AND block_seq = ?3 AND transform = ?4",
                params![
                    blob_param(block_id.context_id.as_bytes()),
                    blob_param(block_id.principal_id.as_bytes()),
                    block_id.seq as i64,
                    transform,
                ],
                |row| Ok((row.get::<_, u32>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// Record that `by`, not its author, made `change` to `block_id`. The
    /// row is a transform of the block, so it is kept with the other
    /// provenance, and outlives a deleted block.
    pub(crate) fn record_block_change(&self, block_id: &BlockId, by: PrincipalId, change: BlockChange) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO block_provenance
                 (context_id, principal_id, block_seq, transform, version, original)
             VALUES (?1, ?2, ?3, ?4, 1, x'')",
            params![
                blob_param(block_id.context_id.as_bytes()),
                blob_param(block_id.principal_id.as_bytes()),
                block_id.seq as i64,
                format!("{}{}", change.prefix(), by.to_hex()),
            ],
        )?;
        Ok(())
    }

    /// What someone other than the author did to blocks of `context_id`,
    /// oldest first.
    pub(crate) fn block_changes(&self, context_id: ContextId) -> KernelDbResult<std::collections::BTreeMap<BlockId, Vec<(BlockChange, PrincipalId)>>> {
        let mut stmt = self.conn.prepare(
            "SELECT principal_id, block_seq, transform FROM block_provenance
             WHERE context_id = ?1 ORDER BY created_at, transform",
        )?;
        let rows = stmt.query_map(params![blob_param(context_id.as_bytes())], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
        })?;
        let mut out: std::collections::BTreeMap<BlockId, Vec<(BlockChange, PrincipalId)>> = Default::default();
        for row in rows {
            let (author, seq, transform) = row?;
            let Some((change, by)) = BlockChange::ALL.into_iter().find_map(|c| Some((c, transform.strip_prefix(c.prefix())?)))
            else {
                continue;
            };
            let corrupt = || KernelDbError::Corrupt(format!("unreadable block change row `{transform}`"));
            let author = PrincipalId::try_from_slice(&author).ok_or_else(corrupt)?;
            let by = PrincipalId::parse(by).map_err(|_| corrupt())?;
            out.entry(BlockId { context_id, principal_id: author, seq: seq as u64 }).or_default().push((change, by));
        }
        Ok(out)
    }

    /// The blocks of `context_id` someone other than their author edited,
    /// each with those editors.
    #[cfg(test)]
    pub(crate) fn block_editors(&self, context_id: ContextId) -> KernelDbResult<std::collections::HashMap<BlockId, Vec<PrincipalId>>> {
        Ok(self
            .block_changes(context_id)?
            .into_iter()
            .filter_map(|(block, changes)| {
                let editors: Vec<_> = changes.into_iter().filter(|(c, _)| *c == BlockChange::Edited).map(|(_, by)| by).collect();
                (!editors.is_empty()).then_some((block, editors))
            })
            .collect())
    }

    /// Carry who changed what from `source` to the copy `target`, whose
    /// blocks keep their authors and sequence numbers.
    pub(crate) fn copy_block_changes(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        for change in BlockChange::ALL {
            self.conn.execute(
                "INSERT OR IGNORE INTO block_provenance
                     (context_id, principal_id, block_seq, transform, version, original)
                 SELECT ?2, principal_id, block_seq, transform, version, original FROM block_provenance
                 WHERE context_id = ?1 AND substr(transform, 1, length(?3)) = ?3",
                params![blob_param(source.as_bytes()), blob_param(target.as_bytes()), change.prefix()],
            )?;
        }
        Ok(())
    }

    /// List the transforms holding an original for this block:
    /// `(transform, version, original_len)`. The bytes stay in the store —
    /// this is the cheap "what could reproject?" question.
    pub fn list_block_provenance(
        &self,
        block_id: &BlockId,
    ) -> KernelDbResult<Vec<(String, u32, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT transform, version, length(original) FROM block_provenance
             WHERE context_id = ?1 AND principal_id = ?2 AND block_seq = ?3
             ORDER BY transform",
        )?;
        let rows = stmt
            .query_map(
                params![
                    blob_param(block_id.context_id.as_bytes()),
                    blob_param(block_id.principal_id.as_bytes()),
                    block_id.seq as i64,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, i64>(2)? as usize,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Highest oplog seq recorded for a document, or 0 if none.
    pub(crate) fn max_oplog_seq(&self, document_id: ContextId) -> KernelDbResult<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM oplog WHERE document_id = ?1",
            params![blob_param(document_id.as_bytes())],
            |row| row.get(0),
        )?)
    }

    /// Load oplog entries after a given seq (for replay after snapshot restore).
    pub fn load_oplog_since(
        &self,
        document_id: ContextId,
        after_seq: i64,
    ) -> KernelDbResult<Vec<(i64, Vec<u8>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, payload FROM oplog
             WHERE document_id = ?1 AND seq > ?2
             ORDER BY seq",
        )?;
        let rows = stmt.query_map(
            params![blob_param(document_id.as_bytes()), after_seq],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Load the latest compaction snapshot for a document.
    pub fn load_latest_snapshot(
        &self,
        document_id: ContextId,
    ) -> KernelDbResult<Option<DocSnapshotRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT document_id, seq, version, state, created_at
             FROM doc_snapshots WHERE document_id = ?1",
        )?;
        let mut rows = stmt.query(params![blob_param(document_id.as_bytes())])?;
        if let Some(row) = rows.next()? {
            Ok(Some(DocSnapshotRow {
                document_id: read_context_id(row, 0)?,
                seq: row.get(1)?,
                version: row.get(2)?,
                state: row.get(3)?,
                created_at: row.get(4)?,
            }))
        } else {
            Ok(None)
        }
    }

    /// Write a compaction snapshot and truncate the oplog up to that seq.
    /// Joins an existing transaction, or commits both writes in its own.
    pub fn write_snapshot_and_truncate(
        &self,
        document_id: ContextId,
        seq: i64,
        version: i64,
        state: &[u8],
    ) -> KernelDbResult<()> {
        if self.conn.is_autocommit() {
            return self.in_transaction(|db| db.write_snapshot_and_truncate(document_id, seq, version, state));
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO doc_snapshots (document_id, seq, version, state)
             VALUES (?1, ?2, ?3, ?4)",
            params![blob_param(document_id.as_bytes()), seq, version, state],
        )?;
        self.conn.execute(
            "DELETE FROM oplog WHERE document_id = ?1 AND seq <= ?2",
            params![blob_param(document_id.as_bytes()), seq],
        )?;
        Ok(())
    }

    /// Delete one oplog row, simulating the two states `block_content_at_seq`
    /// must refuse to paper over: a journal write that has claimed its seq but
    /// not yet committed (the TOCTOU window in `journal_op`), and a row lost
    /// to a failed `append_op`. There is no public API that produces a gapped
    /// oplog on purpose — that's the point. Never compiled outside test builds.
    #[cfg(test)]
    pub(crate) fn delete_oplog_row_for_test(
        &self,
        document_id: ContextId,
        seq: i64,
    ) -> KernelDbResult<()> {
        self.conn.execute(
            "DELETE FROM oplog WHERE document_id = ?1 AND seq = ?2",
            params![blob_param(document_id.as_bytes()), seq],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
