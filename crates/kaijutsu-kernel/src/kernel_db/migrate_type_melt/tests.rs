use super::*;

fn has_type_column(db: &KernelDb, table: &str) -> bool {
    KernelDb::has_column(&db.conn, table, "context_type").unwrap()
}

fn recorded(db: &KernelDb) -> bool {
    db.conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
            [KernelDb::TYPE_MELT_MIGRATION],
            |r| r.get(0),
        )
        .unwrap()
}

fn backed_up(path: &Path) -> bool {
    KernelDb::pre_type_melt_backup_path(path).exists()
}

/// A fresh database never has either type column: its DDL does not create
/// them, the migration records itself with nothing to drop, and no copy is
/// made.
///
/// Falsified by a `context_type` column in `SCHEMA` for either table.
#[test]
fn a_fresh_database_has_no_type_columns_and_makes_no_copy() {
    let ddl = Connection::open_in_memory().unwrap();
    ddl.execute_batch(SCHEMA).unwrap();
    for table in ["contexts", "characters"] {
        assert!(!KernelDb::has_column(&ddl, table, "context_type").unwrap(), "SCHEMA creates no {table}.context_type");
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let db = KernelDb::open(&path).unwrap();
    assert!(!has_type_column(&db, "contexts"), "a fresh contexts table has no context_type");
    assert!(!has_type_column(&db, "characters"), "a fresh characters table has no context_type");
    assert!(recorded(&db), "a fresh database records type-melt-v1");
    drop(db);
    drop(KernelDb::open(&path).unwrap());
    assert!(!backed_up(&path), "a fresh database makes no copy");
}

/// A database from before `characters.context_type` still backfills each
/// character's directory from its contexts' types: the open adds the column
/// for the migrations that read it, and `type-melt-v1` drops both.
///
/// Falsified by dropping that guarded `ALTER`: the backfill finds no
/// `characters.context_type`, records itself and fills nothing.
#[test]
fn an_old_database_without_the_character_type_still_votes_from_its_contexts() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let (_amy, root_console) = db.seed_test_root_console().unwrap();
    into_pre_type_melt(&db);
    let [lead] = seed_characters(&db, &["lead"])[..] else { unreachable!() };
    db.conn.execute("UPDATE characters SET rc_dir = NULL WHERE principal_id = ?1", params![blob_param(lead.as_bytes())]).unwrap();
    let lane = make_context_row(Some("mcp-1"));
    insert_context_with_doc(&db, &lane, ws);
    db.update_performer(lane.context_id, Some(lead)).unwrap();
    db.set_context_supervisor(lane.context_id, Some(root_console)).unwrap();
    set_legacy_context_type(&db, lane.context_id, "mcp");
    db.conn.execute("ALTER TABLE characters DROP COLUMN context_type", []).unwrap();
    db.conn.execute("DELETE FROM kernel_migrations WHERE name = ?1", [KernelDb::RC_DIR_BACKFILL_MIGRATION]).unwrap();

    KernelDb::apply_additive_migrations(&db.conn).unwrap();

    assert_eq!(db.get_character(lead).unwrap().unwrap().rc_dir.as_deref(), Some("mcp"), "the live contexts voted");
    assert!(!has_type_column(&db, "contexts") && !has_type_column(&db, "characters"));
}
