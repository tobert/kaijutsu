//! Stopped-kernel orphan `File` document cleanup and `VACUUM`
//! (`docs/storage.md`, Step 10).
//!
//! Requires a verified sealed backup (either pre-existing or created with
//! `VACUUM INTO` before any deletion) and refuses to delete any `File`
//! document referenced by a `contexts` row or an unflushed
//! `dirty_file_buffers` swap marker.

use std::path::Path;

use kaijutsu_types::{ContextId, DocKind};
use rusqlite::{Connection, OpenFlags, params};

use super::{KernelDb, KernelDbError, KernelDbResult, blob_param};

/// Result of inspecting or cleaning legacy unreferenced `File` documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCleanupReport {
    /// Unreferenced `File` document IDs found (and deleted when `!dry_run`).
    pub deleted_documents: Vec<ContextId>,
    /// Database main file size before cleanup (bytes).
    pub bytes_before: u64,
    /// Database main file size after cleanup and `VACUUM` (bytes).
    pub bytes_after: u64,
    /// Whether this was a read-only dry run.
    pub dry_run: bool,
    /// If deletion committed but the trailing `VACUUM` failed, the error text.
    /// `None` on dry runs or when `VACUUM` succeeded.
    pub vacuum_error: Option<String>,
}

impl KernelDb {
    /// Find every `documents` row with `doc_kind = 'file'` that is referenced
    /// by neither `contexts` nor an unflushed `dirty_file_buffers` swap marker.
    pub fn find_orphan_file_documents(&self) -> KernelDbResult<Vec<ContextId>> {
        let swap_marked: std::collections::HashSet<ContextId> = self
            .list_dirty_file_buffers()?
            .into_iter()
            .map(|row| crate::file_tools::cache::file_context_id(&row.path))
            .collect();
        let mut orphans = Vec::new();
        for doc in self.list_documents_by_kind(DocKind::File)? {
            if swap_marked.contains(&doc.document_id) {
                continue;
            }
            if self.get_context(doc.document_id)?.is_some() {
                continue;
            }
            orphans.push(doc.document_id);
        }
        Ok(orphans)
    }
}

/// Verify that `backup_path` is a distinct, non-empty regular file passing
/// SQLite `PRAGMA integrity_check` on a read-only open, with a `documents`
/// table matching `db_path`'s `PRAGMA user_version` (preventing an unrelated
/// valid SQLite file from satisfying the backup gate).
pub fn verify_sealed_backup(db_path: &Path, backup_path: &Path) -> KernelDbResult<()> {
    let db_meta = std::fs::metadata(db_path).map_err(|e| {
        KernelDbError::Validation(format!("cannot stat database {}: {e}", db_path.display()))
    })?;
    let bak_meta = std::fs::metadata(backup_path).map_err(|e| {
        KernelDbError::Validation(format!(
            "backup {} does not exist or cannot be read: {e}",
            backup_path.display()
        ))
    })?;
    if !bak_meta.is_file() || bak_meta.len() == 0 {
        return Err(KernelDbError::Validation(format!(
            "backup {} must be a non-empty regular file",
            backup_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if db_meta.dev() == bak_meta.dev() && db_meta.ino() == bak_meta.ino() {
            return Err(KernelDbError::Validation(format!(
                "backup {} must not be the same file as database {}",
                backup_path.display(),
                db_path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = db_meta;

    let conn = Connection::open_with_flags(backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(KernelDbError::Validation(format!(
            "backup {} failed SQLite integrity_check: {check}",
            backup_path.display()
        )));
    }
    let has_documents: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'documents'",
        [],
        |r| r.get(0),
    )?;
    if has_documents != 1 {
        return Err(KernelDbError::Validation(format!(
            "backup {} is not a kernel database (missing documents table)",
            backup_path.display()
        )));
    }
    let src_conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let src_version: i64 = src_conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let bak_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if bak_version != src_version {
        return Err(KernelDbError::Validation(format!(
            "backup {} schema user_version ({bak_version}) does not match database ({src_version})",
            backup_path.display()
        )));
    }
    Ok(())
}

/// Delete unreferenced legacy `File` documents and run `VACUUM` on a stopped
/// kernel database. Callers must hold the server's exclusive kernel lock
/// before calling this function.
///
/// Refuses to mutate without a valid sealed backup (`backup_path` must either
/// already pass [`verify_sealed_backup`] or be created via `VACUUM INTO` when
/// `create_backup` is `true`).
pub fn cleanup_orphan_file_documents_and_vacuum(
    db_path: &Path,
    backup_path: Option<&Path>,
    create_backup: bool,
    dry_run: bool,
) -> KernelDbResult<StorageCleanupReport> {
    if dry_run && create_backup {
        return Err(KernelDbError::Validation(
            "cannot combine --dry-run with --create-backup".into(),
        ));
    }
    let bytes_before = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if dry_run {
        // Strictly read-only so `--dry-run` never bumps `ledger_generation` or
        // modifies `kernel.db`.
        let db = KernelDb::open_read_only(db_path)?;
        let orphans = db.find_orphan_file_documents()?;
        return Ok(StorageCleanupReport {
            deleted_documents: orphans,
            bytes_before,
            bytes_after: bytes_before,
            dry_run: true,
            vacuum_error: None,
        });
    }

    let backup = backup_path.ok_or_else(|| {
        KernelDbError::Validation(
            "cleanup-storage refuses to delete without --backup <path> (pass --create-backup to create and verify one first)"
                .into(),
        )
    })?;
    if create_backup {
        if backup.exists() {
            return Err(KernelDbError::Validation(format!(
                "refusing to overwrite existing backup {}",
                backup.display()
            )));
        }
        let target = backup.to_str().ok_or_else(|| {
            KernelDbError::Validation("backup path must be valid UTF-8".into())
        })?;
        // Snapshot via read-only open BEFORE mutating `db_path` with `KernelDb::open`.
        let ro = KernelDb::open_read_only(db_path)?;
        ro.conn.execute("VACUUM INTO ?1", params![target])?;
    }
    verify_sealed_backup(db_path, backup)?;

    let db = KernelDb::open(db_path)?;
    let orphans = db.find_orphan_file_documents()?;
    if !orphans.is_empty() {
        // Confirm every document slated for deletion is actually present in the
        // verified backup (rules out an empty/stale backup sharing user_version).
        let bak_conn = Connection::open_with_flags(backup, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        for id in &orphans {
            let found: i64 = bak_conn.query_row(
                "SELECT COUNT(*) FROM documents WHERE document_id = ?1",
                params![blob_param(id.as_bytes())],
                |r| r.get(0),
            )?;
            if found != 1 {
                return Err(KernelDbError::Validation(format!(
                    "backup {} is missing orphan document {id}; refusing to delete",
                    backup.display()
                )));
            }
        }
        db.in_transaction(|db| {
            for id in &orphans {
                db.conn.execute(
                    "DELETE FROM documents WHERE document_id = ?1",
                    params![blob_param(id.as_bytes())],
                )?;
            }
            Ok(())
        })?;
    }
    let vacuum_error = db.conn.execute_batch("VACUUM;").err().map(|e| e.to_string());
    drop(db);
    let bytes_after = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    Ok(StorageCleanupReport {
        deleted_documents: orphans,
        bytes_before,
        bytes_after,
        dry_run: false,
        vacuum_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::DocumentRow;
    use kaijutsu_types::PrincipalId;

    fn seed_file_doc(db: &KernelDb, ws: kaijutsu_types::WorkspaceId, id: ContextId, path: &str) {
        db.insert_document(&DocumentRow {
            document_id: id,
            workspace_id: ws,
            doc_kind: DocKind::File,
            language: None,
            path: Some(path.into()),
            created_at: 1,
            created_by: PrincipalId::system(),
        })
        .unwrap();
    }

    #[test]
    fn refuses_cleanup_without_verified_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kernel.db");
        let db = KernelDb::open(&db_path).unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let orphan = ContextId::new();
        seed_file_doc(&db, ws, orphan, "/work/orphan-1.txt");
        drop(db);

        assert!(cleanup_orphan_file_documents_and_vacuum(&db_path, None, false, false).is_err());
        let bad = dir.path().join("bad.db");
        std::fs::write(&bad, b"not sqlite").unwrap();
        assert!(cleanup_orphan_file_documents_and_vacuum(&db_path, Some(&bad), false, false).is_err());
        assert!(cleanup_orphan_file_documents_and_vacuum(&db_path, Some(&db_path), false, false).is_err());

        let db = KernelDb::open(&db_path).unwrap();
        assert!(db.get_document(orphan).unwrap().is_some(), "orphan preserved on refusal");
    }

    #[test]
    fn cleans_only_unreferenced_file_docs_after_creating_sealed_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kernel.db");
        let backup_path = dir.path().join("kernel.bak.db");
        let db = KernelDb::open(&db_path).unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let orphan = ContextId::new();
        let dirty_path = "/work/dirty.rs";
        let dirty_id = crate::file_tools::cache::file_context_id(dirty_path);
        let conv = ContextId::new();
        seed_file_doc(&db, ws, orphan, "/work/orphan-2.txt");
        seed_file_doc(&db, ws, dirty_id, dirty_path);
        db.record_dirty_file_buffer(dirty_path, dirty_id, None).unwrap();
        db.insert_document(&DocumentRow {
            document_id: conv,
            workspace_id: ws,
            doc_kind: DocKind::Conversation,
            language: None,
            path: None,
            created_at: 1,
            created_by: PrincipalId::system(),
        })
        .unwrap();
        drop(db);

        let dry = cleanup_orphan_file_documents_and_vacuum(&db_path, None, false, true).unwrap();
        assert_eq!(dry.deleted_documents, vec![orphan]);
        let report =
            cleanup_orphan_file_documents_and_vacuum(&db_path, Some(&backup_path), true, false)
                .unwrap();
        assert_eq!(report.deleted_documents, vec![orphan]);
        assert!(backup_path.exists());
        verify_sealed_backup(&db_path, &backup_path).unwrap();

        let db = KernelDb::open(&db_path).unwrap();
        assert!(db.get_document(orphan).unwrap().is_none(), "orphan deleted");
        assert!(db.get_document(dirty_id).unwrap().is_some(), "dirty-marked file doc kept");
        assert!(db.get_document(conv).unwrap().is_some(), "conversation doc kept");
        // Backup still holds the deleted orphan for recovery.
        let bak = KernelDb::open_read_only(&backup_path).unwrap();
        assert!(bak.get_document(orphan).unwrap().is_some());
    }

    #[test]
    fn dry_run_is_strictly_read_only_and_rejects_unrelated_backup_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kernel.db");
        let other_db = dir.path().join("unrelated.db");
        let db = KernelDb::open(&db_path).unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let orphan = ContextId::new();
        seed_file_doc(&db, ws, orphan, "/work/orphan-ro.txt");
        drop(db);

        let before_bytes = std::fs::read(&db_path).unwrap();
        let dry = cleanup_orphan_file_documents_and_vacuum(&db_path, None, false, true).unwrap();
        assert_eq!(dry.deleted_documents, vec![orphan]);
        assert!(dry.vacuum_error.is_none());
        let after_bytes = std::fs::read(&db_path).unwrap();
        assert_eq!(before_bytes, after_bytes, "--dry-run must not modify kernel.db");

        // A valid SQLite DB lacking kernel's `documents` table must be rejected.
        let conn = Connection::open(&other_db).unwrap();
        conn.execute_batch("CREATE TABLE unrelated (x INTEGER); INSERT INTO unrelated VALUES (1);")
            .unwrap();
        drop(conn);
        let err = verify_sealed_backup(&db_path, &other_db).unwrap_err();
        assert!(err.to_string().contains("not a kernel database"), "{err}");

        let bak_path = dir.path().join("cannot-combine.db");
        let err = cleanup_orphan_file_documents_and_vacuum(&db_path, Some(&bak_path), true, true)
            .unwrap_err();
        assert!(err.to_string().contains("cannot combine --dry-run"), "{err}");
    }
}
