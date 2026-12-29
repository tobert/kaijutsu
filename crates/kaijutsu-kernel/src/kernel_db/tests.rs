use super::*;

#[test]
fn fork_kind_from_sql_fails_loud_on_unknown() {
    // NULL column → None; known value parses.
    assert!(fork_kind_from_sql(None).unwrap().is_none());
    assert_eq!(
        fork_kind_from_sql(Some("filtered".into())).unwrap(),
        Some(ForkKind::Filtered)
    );
    // A retired ('shallow', 'subtree') or corrupt value must ERROR, never
    // silently degrade to None — that would erase fork provenance.
    assert!(fork_kind_from_sql(Some("shallow".into())).is_err());
    assert!(fork_kind_from_sql(Some("subtree".into())).is_err());
    assert!(fork_kind_from_sql(Some("garbage".into())).is_err());
}

// ── 1. Schema idempotent ────────────────────────────────────────────

#[test]
fn schema_idempotent() {
    let db = KernelDb::temporary().unwrap();
    // Apply schema again — should not error.
    db.conn.execute_batch(SCHEMA).unwrap();
}

// ── approval-ledger migration ──────────────────────────────────────

// ── synchronous pragma ────────────────────────────────────────────

/// `init_connection` must set `synchronous = NORMAL` (1), not SQLite's
/// default `FULL` (2). Under WAL, NORMAL fsyncs at checkpoint instead of
/// on every commit, and a streaming turn commits once per delta.
#[test]
fn init_connection_sets_synchronous_normal() {
    let db = KernelDb::temporary().unwrap();
    let mode: i64 = db
        .conn_for_ledger()
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, 1, "synchronous should be NORMAL (1), got {mode}");
}

// ── journal size limit ───────────────────────────────────────────────

/// `init_connection` must cap the WAL's high-water mark with
/// `journal_size_limit`, or SQLite's default of -1 (no limit) lets a busy
/// kernel's `-wal` file grow without bound and never shrink back down,
/// since a checkpoint only truncates a WAL larger than this limit.
#[test]
fn init_connection_sets_journal_size_limit() {
    let db = KernelDb::temporary().unwrap();
    let limit: i64 = db
        .conn_for_ledger()
        .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        limit, 67_108_864,
        "journal_size_limit should be 67108864 (64 MiB), got {limit}"
    );
}

// ── WAL checkpoint ──────────────────────────────────────────────────

/// `checkpoint()` (TRUNCATE) must flush committed frames into the main
/// file and shrink the `-wal` file back to zero. Guards the proactive
/// checkpoint that compaction relies on so a bare-file read of the main
/// `.db` stops lagging committed history (2026-06-11 forensics). On-disk
/// db required — a `:memory:` connection has no WAL file.
#[test]
fn checkpoint_truncates_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ckpt.db");
    let wal_path = dir.path().join("ckpt.db-wal");

    let db = KernelDb::open(&db_path).unwrap();
    let ws_id = db
        .get_or_create_default_workspace(PrincipalId::system())
        .unwrap();
    let doc = ContextId::new();
    db.insert_document(&DocumentRow {
        document_id: doc,
        workspace_id: ws_id,
        doc_kind: DocKind::Conversation,
        language: None,
        path: None,
        created_at: now_millis(),
        created_by: PrincipalId::system(),
    })
    .unwrap();

    // 200 × 4 KiB blocks ≈ 800 KiB — grows the WAL but stays under SQLite's
    // 1000-page (~4 MiB) auto-checkpoint, so the WAL is non-empty and
    // un-truncated when we reach the manual checkpoint below.
    let payload = "x".repeat(4096);
    let author = PrincipalId::system();
    for seq in 1..=200i64 {
        let key = format!("a{seq:04}");
        db.conn_for_ledger()
            .execute(
                "INSERT INTO blocks (document_id, principal_id, seq, order_key, kind, role, status, content_type, created_at, updated_at, char_len, task_status) \
                 VALUES (?1, ?2, ?3, ?4, 'text', 'user', 2, 'plain', ?5, ?5, ?6, '')",
                rusqlite::params![doc.as_bytes().as_slice(), author.as_bytes().as_slice(), seq, key, now_millis(), payload.len() as i64],
            )
            .unwrap();
        db.conn_for_ledger()
            .execute(
                "INSERT INTO block_chunks (document_id, principal_id, seq, chunk_no, body) VALUES (?1, ?2, ?3, 0, ?4)",
                rusqlite::params![doc.as_bytes().as_slice(), author.as_bytes().as_slice(), seq, &payload],
            )
            .unwrap();
    }

    let wal_before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert!(
        wal_before > 0,
        "WAL should have grown after 200 appends, got {wal_before} bytes",
    );

    let (busy, _log, _checkpointed) = db.checkpoint().unwrap();
    assert_eq!(busy, 0, "single-connection checkpoint must not be busy");

    // The behavioral proof: TRUNCATE shrinks the -wal file back to zero,
    // so a bare-file read of the main .db now reflects all 200 ops. (The
    // log/checkpointed frame counts are version-dependent for TRUNCATE and
    // not asserted.)
    let wal_after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        wal_after, 0,
        "TRUNCATE checkpoint should zero the -wal file, got {wal_after} bytes",
    );
}

// ── VACUUM INTO backup ──────────────────────────────────────────────

/// `vacuum_into` must produce a real, non-empty file — the behavioral
/// guard against a silent no-op (e.g. a typo'd pragma or a swallowed
/// error that still returns `Ok`). A bug that made `vacuum_into` write
/// nothing would still pass a test that only checked `is_ok()`; this one
/// also asserts the file exists and has SQLite's magic header size.
#[test]
fn vacuum_into_produces_nonempty_file() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let backup_path = dir.path().join("backup.db");

    let db = KernelDb::open(&db_path).unwrap();
    db.get_or_create_default_workspace(PrincipalId::system())
        .unwrap();

    assert!(!backup_path.exists(), "precondition: backup must not exist yet");
    db.vacuum_into(&backup_path).unwrap();

    let meta = std::fs::metadata(&backup_path)
        .expect("vacuum_into must create the backup file");
    assert!(
        meta.len() >= 100,
        "backup file too small to be a real SQLite db ({} bytes) — vacuum_into may have \
         written nothing",
        meta.len()
    );
}

/// The backup must be a fully valid, queryable SQLite database containing
/// the same rows as the source — not just a non-empty file. Opens the
/// backup as an independent `KernelDb` and checks it has the same
/// singleton kernel id and the workspace/document rows written before
/// the backup was taken.
#[test]
fn vacuum_into_backup_is_valid_and_contains_expected_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let backup_path = dir.path().join("backup.db");

    let db = KernelDb::open(&db_path).unwrap();
    let ws_id = db
        .get_or_create_default_workspace(PrincipalId::system())
        .unwrap();
    let doc = ContextId::new();
    db.insert_document(&DocumentRow {
        document_id: doc,
        workspace_id: ws_id,
        doc_kind: DocKind::Conversation,
        language: None,
        path: None,
        created_at: now_millis(),
        created_by: PrincipalId::system(),
    })
    .unwrap();
    let source_kernel_id = db.kernel_id().unwrap();

    db.vacuum_into(&backup_path).unwrap();

    // Open the backup as an independent connection — proves it's a
    // structurally valid SQLite file with the full schema, not a
    // truncated or corrupt copy.
    let backup = KernelDb::open(&backup_path).unwrap();
    assert_eq!(
        backup.kernel_id().unwrap(),
        source_kernel_id,
        "backup must carry the same singleton kernel identity"
    );
    let restored_doc = backup
        .get_document(doc)
        .expect("query backup db")
        .expect("document present in backup");
    assert_eq!(restored_doc.doc_kind, DocKind::Conversation);
}

/// SQLite refuses to `VACUUM INTO` an existing file. The error must
/// surface cleanly (not panic, not silently succeed by overwriting) —
/// `kj db backup` relies on this to avoid clobbering a same-named backup.
#[test]
fn vacuum_into_target_exists_errors_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let backup_path = dir.path().join("backup.db");
    std::fs::write(&backup_path, b"not a database, just occupying the name").unwrap();

    let db = KernelDb::open(&db_path).unwrap();
    let result = db.vacuum_into(&backup_path);

    assert!(
        result.is_err(),
        "vacuum_into must error when the target file already exists"
    );
    // The pre-existing (bogus) file content must be left untouched —
    // vacuum_into must not have deleted-then-recreated it.
    let contents = std::fs::read(&backup_path).unwrap();
    assert_eq!(contents, b"not a database, just occupying the name");
}

/// A path with a `'` — the SQL string-literal delimiter — must not be
/// able to break out of the `VACUUM INTO` statement. Guards the bound-
/// parameter choice (`?1`) over string interpolation.
#[test]
fn vacuum_into_path_with_quote_is_bound_not_interpolated() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let backup_path = dir.path().join("back'up.db");

    let db = KernelDb::open(&db_path).unwrap();
    db.vacuum_into(&backup_path).unwrap();

    assert!(
        backup_path.exists(),
        "a bound parameter should handle a quote in the filename literally"
    );
}

// ── 2. Context lifecycle ────────────────────────────────────────────

// ── 3. Label validation: colon ──────────────────────────────────────

#[test]
fn label_validation_colon() {
    let db = KernelDb::temporary().unwrap();
    let row = make_context_row(Some("my:label"));

    let err = db.insert_context(&row).unwrap_err();
    assert!(matches!(err, KernelDbError::InvalidLabel(_)));
}

// ── 4. Label uniqueness ────────────────────────────────────────────

// ── 5. Fork lineage 3 deep ─────────────────────────────────────────

// ── 8. Drift edge allows dupes ─────────────────────────────────────

// ── 10. Preset lifecycle ───────────────────────────────────────────

// ── 11. Workspace lifecycle ────────────────────────────────────────

// ── 12. Workspace soft delete ──────────────────────────────────────

// ── 13. Drift push creates edge ────────────────────────────────────

// ── 14. Context DAG recursive ──────────────────────────────────────

// ── 15. Tag resolution (label + prefix) ────────────────────────────

// ── 16. Resolve context basic ──────────────────────────────────────

// ── 17. Null labels coexist ────────────────────────────────────────

// ── 18. Archive excludes from active + fork_children ─────────

// ── 19. Context edge cascade ───────────────────────────────────────

// ── 21. Roundtrip: create context, read back, verify all 15 fields ──

// ── 22. FK violation produces Validation, not LabelConflict ──────────

#[test]
fn fk_violation_is_validation_error() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);

    // Reference a workspace_id that doesn't exist on the context
    let ctx_id = ContextId::new();
    // Insert document with valid workspace first
    db.insert_document(&DocumentRow {
        document_id: ctx_id,
                    workspace_id: ws_id,
        doc_kind: DocKind::Conversation,
        language: None,
        path: None,
        created_at: now_millis(),
        created_by: PrincipalId::new(),
    })
    .unwrap();

    let row = ContextRow {
        context_id: ctx_id,
        label: Some("fk-test".into()),
        system_prompt: None,
        context_state: ContextState::Live,
        created_at: now_millis(),
        created_by: PrincipalId::new(),
        forked_from: None,
        fork_kind: None,
        archived_at: None,
        workspace_id: Some(WorkspaceId::new()), // doesn't exist
        preset_id: None,
        concluded_at: None,
        last_activity_at: None,
        promoted_at: None,
        pinned_slot: None,
        demoted_at: None,
        paused_at: None,
        origin_host: None,
        performer: None, supervisor_ctx: None, persona: None, board_id: None,
    };
    let err = db.insert_context(&row).unwrap_err();
    assert!(
        matches!(err, KernelDbError::Validation(_)),
        "expected Validation for FK violation, got: {err}"
    );
}

// ── 22b. Characters CRUD ──────────────────────────────────────────

// ── 22c. the `root` flag ────────────────────────────────────────────

// ── 22e. the supervisor migration ───────────────────────────────────────

/// `open_read_only` reads an existing `kernel.db` without running
/// `SCHEMA` or migrations — the lockout-recovery path
/// (`kaijutsu-server list-characters`), which must work with the
/// service stopped and must never contend with a live server's write
/// connection.
#[test]
fn open_read_only_reads_an_existing_db_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let character = PrincipalId::new();
    {
        let db = KernelDb::open(&path).unwrap();
        db.insert_character(&CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: character,
            name: "hajime".to_string(),
            created_at: 1000,
            retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        })
        .unwrap();
    }

    let ro = KernelDb::open_read_only(&path).unwrap();
    let row = ro.get_character_by_name("hajime").unwrap().unwrap();
    assert_eq!(row.principal_id, character);

    // A write attempt through the read-only connection must fail loudly
    // rather than silently succeeding — the whole point of the mode.
    let err = ro
        .insert_character(&CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(),
            name: "intruder".to_string(),
            created_at: 2000,
            retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        })
        .unwrap_err();
    assert!(
        matches!(err, KernelDbError::Db(_)),
        "a write on a read-only connection must fail, got: {err}"
    );
}

/// `open_read_only` against a path with no database must fail loudly —
/// there is nothing sensible to fall back to (`docs/character.md`'s
/// "corruption, never a fallback" rule applies here too).
#[test]
fn open_read_only_fails_loudly_on_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-kernel.db");
    assert!(KernelDb::open_read_only(&missing).is_err());
}

// ── 23. Context shell CRUD ────────────────────────────────────────

// ── 23b. Context tool bindings CRUD (Phase 5, D-54) ──────────────
//
// Normalized schema: parent `context_bindings` + `_instances` (ordered)
// + `_names` (sticky map). The get path reconstructs `ContextToolBinding`
// by joining; the upsert path writes all three tables transactionally.

// ── Context egress (docs/character-authority.md) ─────────────────────────────

#[test]
fn validate_egress_host_accepts_dns_names_loopback_literals_and_star() {
    assert_eq!(validate_egress_host("crates.io").unwrap(), "crates.io");
    assert_eq!(validate_egress_host("LOCALHOST").unwrap(), "localhost");
    assert_eq!(validate_egress_host("127.0.0.1").unwrap(), "127.0.0.1");
    assert_eq!(validate_egress_host("::1").unwrap(), "::1");
    assert_eq!(validate_egress_host("0:0:0:0:0:0:0:1").unwrap(), "::1");
    assert_eq!(validate_egress_host("*").unwrap(), "*");
}

#[test]
fn validate_egress_host_rejects_scheme_path_port_wildcard_empty_and_space() {
    for bad in ["https://x", "x/path", "x:443", "*.x.io", "", "x y"] {
        let err = validate_egress_host(bad).unwrap_err();
        assert!(matches!(err, KernelDbError::InvalidEgressHost(_)), "{bad}: {err}");
    }
}

// ── Fork inheritance ──────────────────────────────────────────────

// ── 25. Workspace paths with read_only ────────────────────────────

// ── 27. Context workspace paths query ─────────────────────────────

// ── 28. Workspace path permission checking ────────────────────────

// ── 29. Time-well ring placement (promote/demote/pause) ────────────

// ── 31. Well-known context registry (docs/contexts.md, slice 1) ──

/// `temporary()` must open a real file on disk, not `:memory:` — and that
/// file (and the directory holding it) must be gone once nothing holds
/// the `KernelDb` anymore. Asserted against the filesystem directly, not
/// against any in-process bookkeeping.
#[test]
fn temporary_writes_a_real_file_and_removes_it_on_drop() {
    let db = KernelDb::temporary().unwrap();
    let dir = db._temp_dir.as_ref().unwrap().path().to_path_buf();
    let db_path = dir.join("kernel.db");
    assert!(db_path.is_file(), "temporary() must back its handle with a real file");

    drop(db);

    assert!(
        !dir.exists(),
        "the temp directory must be removed once the KernelDb handle drops"
    );
}

// ========================================================================
// insert_document_with_op — the row and the first op commit together or
// not at all. A row that commits alone is a document with no snapshot and
// no oplog: it loads empty and every read of it fails.
// ========================================================================

// ========================================================================
// `context_state` and `archived_at` are written together. Before this,
// archiving stamped only the timestamp, so every archived context read
// back as `live` and the enum lied to anyone who trusted it alone.
// ========================================================================

/// The retired `gate_actions` / `gate_action_argv` tables are dropped by
/// `SCHEMA` on every open, so a database that ran the old code sheds them
/// rather than carrying debris no code knows about. Simulates that old
/// database by hand (`gate_action_argv` first: it foreign-keys onto
/// `gate_actions`) and asserts both are gone after the drop runs.
///
/// Falsified by deleting the `DROP TABLE IF EXISTS gate_actions;`
/// statement from `SCHEMA`: `gate_actions` survived (`gate_action_argv`
/// still went, since its own DROP is independent). Reverted.
#[test]
fn retired_gate_action_tables_are_dropped_on_open() {
    let db = KernelDb::temporary().unwrap();
    db.conn
        .execute_batch(
            "CREATE TABLE gate_actions (request_id TEXT NOT NULL PRIMARY KEY);
             CREATE TABLE gate_action_argv (
                 request_id TEXT NOT NULL REFERENCES gate_actions(request_id),
                 seq INTEGER NOT NULL,
                 arg TEXT NOT NULL,
                 PRIMARY KEY (request_id, seq)
             );",
        )
        .unwrap();

    db.conn.execute_batch(SCHEMA).unwrap();

    let table_count = |name: &str| -> i64 {
        db.conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(table_count("gate_actions"), 0, "gate_actions must be dropped");
    assert_eq!(table_count("gate_action_argv"), 0, "gate_action_argv must be dropped");
}

/// A database written before provider-billed tool uses has neither table;
/// opening it creates both, empty and working, and keeps its turns.
#[test]
fn an_older_database_gains_the_tool_use_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let turn = {
        let db = KernelDb::open(&path).unwrap();
        let ws_id = setup_test_db(&db);
        let ctx = make_context_row(Some("pre-tool-uses"));
        insert_context_with_doc(&db, &ctx, ws_id);
        let start = turn_start(ctx.context_id);
        db.begin_turn(&start).unwrap();
        db.conn.execute_batch(
            "DROP TABLE turn_tool_uses;
             DROP TRIGGER tool_prices_no_update;
             DROP TRIGGER tool_prices_no_delete;
             DROP TABLE tool_prices;",
        ).unwrap();
        start
    };
    let db = KernelDb::open(&path).unwrap();
    let tables: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('turn_tool_uses', 'tool_prices')",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(tables, 2);
    db.add_turn_tool_uses(turn.turn_id, &[("web_search", 2)]).unwrap();
    assert_eq!(db.turn_tool_uses(turn.turn_id).unwrap(), vec![("web_search".to_string(), 2)]);
    let id = db.insert_tool_price(&NewToolPrice {
        provider: "anthropic".into(), tool: "web_search".into(), effective_from: 0, per_call: 10_000,
        source: String::new(), set_by: None,
    }).unwrap();
    assert!(db.conn.execute("DELETE FROM tool_prices WHERE price_id = ?1", [id]).is_err(), "the triggers came back too");
}

/// The joinability guarantee at the schema level: an `entity_kind =
/// 'context'` row must name a context this kernel actually minted. A
/// phantom id (never inserted into `contexts`) is refused outright.
#[test]
fn roster_entity_context_must_exist_trigger_refuses_a_phantom_context() {
    let db = KernelDb::temporary().unwrap();
    let _ws_id = setup_test_db(&db);
    let phantom = ContextId::new();
    let err = db
        .conn
        .execute(
            "INSERT INTO roster_entity (entity_kind, entity_id, first_seen_at)
             VALUES ('context', ?1, 1)",
            params![blob_param(phantom.as_bytes())],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("never minted"),
        "expected the joinability trigger's message, got: {err}"
    );
}

/// A `principal` entity has no backing table to check against — the
/// trigger's `WHEN` is scoped to `entity_kind = 'context'` only, so an
/// arbitrary principal id must insert cleanly (documented in
/// `roster.rs`'s module doc as Rust-API-only discipline for that half).
#[test]
fn roster_entity_principal_kind_is_not_checked_against_any_table() {
    let db = KernelDb::temporary().unwrap();
    db.conn
        .execute(
            "INSERT INTO roster_entity (entity_kind, entity_id, first_seen_at)
             VALUES ('principal', ?1, 1)",
            params![blob_param(PrincipalId::new().as_bytes())],
        )
        .unwrap();
}

fn columns_of(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid").unwrap();
    stmt.query_map([table], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

/// The three block tables hold exactly these columns. Adding a block field is
/// a schema change, so this list changes with it.
#[test]
fn the_block_tables_have_the_columns_the_block_snapshot_needs() {
    let db = KernelDb::temporary().unwrap();
    assert_eq!(
        columns_of(&db.conn, "blocks").join(","),
        "document_id,principal_id,seq,order_key,tick,track,\
         parent_context,parent_principal,parent_seq,\
         tool_call_context,tool_call_principal,tool_call_seq,\
         edge_context,edge_principal,edge_seq,edge_shown,\
         role,kind,status,content_type,task_status,\
         collapsed,ephemeral,excluded,turn_scoped,is_error,edited_since_ingest,\
         exit_code,tool_kind,tool_name,tool_use_id,\
         source_context,source_model,drift_kind,file_path,input_source,\
         provenance_transform,provenance_version,\
         char_len,created_at,updated_at,deleted_at"
    );
    assert_eq!(columns_of(&db.conn, "block_chunks").join(","), "document_id,principal_id,seq,chunk_no,body");
    assert_eq!(
        columns_of(&db.conn, "block_payloads").join(","),
        "document_id,principal_id,seq,tool_input,stderr,signature,summary,output,error,\
         notification,resource,model_content,shell_envelope,provider_payload,style_spans"
    );
}
