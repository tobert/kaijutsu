use super::*;

/// The database as a kernel from before `context-shadows-v1` left it: the
/// `judge_shadows` table holds the shadow, `context_shadows` does not exist,
/// and the migration is not recorded.
fn old_database(path: &Path) -> (ContextId, ContextId) {
    let db = KernelDb::open(path).unwrap();
    let ws = setup_test_db(&db);
    let seat = make_context_row(Some("seat"));
    insert_context_with_doc(&db, &seat, ws);
    let mut shadow = make_context_row(Some("judge-seat"));
    shadow.forked_from = Some(seat.context_id);
    insert_context_with_doc(&db, &shadow, ws);
    db.conn
        .execute(
            "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
            params![blob_param(seat.context_id.as_bytes()), blob_param(shadow.context_id.as_bytes())],
        )
        .unwrap();
    db.conn
        .execute_batch(
            "DROP TABLE rendition_index; DROP TABLE shadow_renditions; DROP TABLE context_shadows;
             CREATE TABLE judge_shadows (
                 context_id BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE
             );",
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO judge_shadows (context_id) VALUES (?1)",
            params![blob_param(shadow.context_id.as_bytes())],
        )
        .unwrap();
    db.conn
        .execute("DELETE FROM kernel_migrations WHERE name = ?1", [KernelDb::CONTEXT_SHADOWS_MIGRATION])
        .unwrap();
    (seat.context_id, shadow.context_id)
}
