//! Block rows written beside the journal: what they hold, and that load
//! compares them with the journal's replay.

use super::*;
use kaijutsu_types::{
    BlockSnapshotBuilder, DriftKind, ErrorCategory, ErrorPayload, ErrorSeverity, NotificationKind,
    NotificationPayload, ProvenanceTag, ResourcePayload, Role, StyleAttrs, StyleColor, StyleSpan,
    TaskStatus, Tick, ToolKind, TrackId, WorkspaceId,
};

struct Rig {
    db: DbHandle,
    ws: WorkspaceId,
    store: BlockStore,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(parking_lot::Mutex::new(KernelDb::open(dir.path().join("kernel.db")).unwrap()));
    let creator = PrincipalId::system();
    let ws = db.lock().get_or_create_default_workspace(creator).unwrap();
    let store = BlockStore::with_db(db.clone(), ws, creator);
    Rig { db, ws, store, _dir: dir }
}

impl Rig {
    fn conversation(&self) -> ContextId {
        let ctx = ContextId::new();
        self.store.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        ctx
    }

    /// A store that has loaded everything the journal and the rows hold.
    fn reopen(&self) -> BlockStore {
        let store = BlockStore::with_db(self.db.clone(), self.ws, PrincipalId::system());
        store.load_from_db().unwrap();
        store
    }

    fn rows(&self, ctx: ContextId) -> crate::kernel_db::BlockRows {
        self.db.lock().read_block_rows(ctx).unwrap()
    }

    fn sql<T: rusqlite::types::FromSql>(&self, sql: &str, ctx: ContextId) -> T {
        self.db.lock().conn_for_ledger()
            .query_row(sql, rusqlite::params![ctx.as_bytes().as_slice()], |row| row.get(0))
            .unwrap()
    }

    fn exec(&self, sql: &str) {
        self.db.lock().conn_for_ledger().execute_batch(sql).unwrap();
    }

    /// The rows equal the live document, checked without `compare_block_rows`.
    fn assert_rows_equal_memory(&self, store: &BlockStore, ctx: ContextId) {
        let rows = self.rows(ctx);
        let entry = store.get(ctx).unwrap();
        assert_eq!(rows.live, entry.doc.blocks_ordered(), "live blocks, in document order");
        assert_eq!(rows.version, entry.version(), "version");
        let mut tombstones: Vec<_> = entry.doc.tombstone_snapshots().into_iter().map(|b| b.id).collect();
        tombstones.sort();
        assert_eq!(rows.tombstones, tombstones, "tombstones");
        assert_eq!(rows.lanes, entry.doc.seq_lanes(), "next seq per principal");
        crate::kernel_db::compare_block_rows(ctx, &rows, &entry.doc, entry.version())
            .unwrap_or_else(|diff| panic!("compare_block_rows disagrees with the direct check: {diff}"));
    }
}

fn text_block(ctx: ContextId, principal: PrincipalId, seq: u64, text: &str) -> BlockSnapshotBuilder {
    BlockSnapshotBuilder::new(BlockId::new(ctx, principal, seq), BlockKind::Text)
        .role(Role::Model)
        .content(text)
}

/// A block with every optional field set, each to a value no default shares.
fn kitchen_sink(ctx: ContextId, principal: PrincipalId, seq: u64, parent: BlockId, key: &str) -> BlockSnapshot {
    let mut snapshot = text_block(ctx, principal, seq, "naïve 日本語 text 🦖")
        .parent_id(parent)
        .status(Status::Waiting)
        .collapsed(true)
        .ephemeral(true)
        .excluded(true)
        .turn_scoped(true)
        .created_at(1_700_000_000_123)
        .tool_kind(ToolKind::Hosted)
        .tool_name("web_search")
        .tool_input("{\"q\":\"rows\"}")
        .tool_use_id("toolu_01ABC")
        .tool_call_id(parent)
        .exit_code(-3)
        .is_error(true)
        .stderr("warning: déjà vu")
        .signature("sig-opaque")
        .output(kaijutsu_types::OutputData::new().with_rich_json(serde_json::json!({"rows": [1, 2], "k": "v"})))
        .source_context(ContextId::new())
        .source_model("model-x")
        .drift_kind(DriftKind::Distill)
        .file_path("/work/src/main.rs")
        .error_payload(ErrorPayload {
            category: ErrorCategory::Tool,
            severity: ErrorSeverity::Warning,
            code: Some("e.code".into()),
            detail: Some("detail".into()),
            span: Some(kaijutsu_types::ErrorSpan { line: 1, column: 2, length: 3 }),
            source_kind: Some(BlockKind::ToolCall),
        })
        .notification_payload(NotificationPayload {
            instance: "builtin.x".into(),
            kind: NotificationKind::Log,
            level: Some(kaijutsu_types::LogLevel::Warn),
            tools: vec!["a".into(), "b".into()],
            count: Some(2),
            detail: Some("body".into()),
        })
        .resource_payload(ResourcePayload {
            instance: "builtin.y".into(),
            uri: "file:///work/x".into(),
            mime_type: Some("text/plain".into()),
            size: Some(9),
            text: Some("resource body".into()),
            blob_base64: Some("AAEC".into()),
            parent_resource_block_id: Some(parent),
        })
        .task_status(TaskStatus::Cancelled)
        .content_type(ContentType::Diff)
        .order_key(key)
        .tick(Tick::new(41))
        .track(TrackId::new("lane-1").unwrap())
        .style_spans(vec![StyleSpan { start: 0, end: 3, fg: Some(StyleColor::Rgb(1, 2, 3)), bg: Some(StyleColor::Indexed(4)), attrs: StyleAttrs::BOLD | StyleAttrs::ITALIC }])
        .provenance(ProvenanceTag { transform: "ansi-strip".into(), version: 7 })
        .edited_since_ingest(true)
        .summary("one line")
        .edge_block(BlockId::new(ContextId::new(), principal, 9))
        .edge_shown(12)
        .model_content("what the model saw")
        .shell_envelope("{\"exit\":0}")
        .input_source("android-speech")
        .build();
    snapshot.provider_payload = Some("{\"dialect\":\"x\",\"block\":{}}".into());
    snapshot.updated_at = 1_700_000_000_456;
    snapshot
}

const ALL_KINDS: [BlockKind; 11] = [
    BlockKind::Text, BlockKind::Thinking, BlockKind::ToolCall, BlockKind::ToolResult,
    BlockKind::Drift, BlockKind::File, BlockKind::Error, BlockKind::Notification,
    BlockKind::Resource, BlockKind::Trace, BlockKind::Task,
];

#[test]
fn rows_round_trip_every_kind_and_every_optional_field() {
    assert_eq!(
        kaijutsu_types::KIND_NAMES.split('|').count(), ALL_KINDS.len(),
        "a block kind was added: extend ALL_KINDS so its rows are exercised",
    );
    let rig = rig();
    let ctx = rig.conversation();
    let principal = PrincipalId::new();
    let root = rig.store
        .insert_block_as(ctx, None, None, Role::User, BlockKind::Text, "root", Status::Done, ContentType::Plain, Some(principal))
        .unwrap();

    rig.store
        .insert_from_snapshot_as(ctx, kitchen_sink(ctx, principal, 50, root, "Vsink"), None, Some(principal))
        .unwrap();
    for (n, kind) in ALL_KINDS.into_iter().enumerate() {
        let snapshot = BlockSnapshotBuilder::new(BlockId::new(ctx, principal, 100 + n as u64), kind)
            .content(format!("{kind:?} body"))
            .build();
        rig.store.insert_from_snapshot_as(ctx, snapshot, None, Some(principal)).unwrap();
    }

    // Header, snapshot-only and text mutations through the ordinary API.
    let call = rig.store.insert_tool_call(ctx, None, None, "shell", serde_json::json!({"cmd": "ls"}), None).unwrap();
    let result = rig.store.insert_tool_result(ctx, &call, Some(&call), "out", false, None, None).unwrap();
    rig.store.set_status(ctx, &result, Status::Running).unwrap();
    rig.store.set_exit_code(ctx, &result, Some(2)).unwrap();
    rig.store.set_stderr(ctx, &result, Some("err".into())).unwrap();
    rig.store.set_signature(ctx, &result, Some("sig".into())).unwrap();
    rig.store.set_summary(ctx, &result, "summary".into()).unwrap();
    rig.store.set_content_type(ctx, &result, ContentType::Markdown).unwrap();
    rig.store.set_ephemeral(ctx, &result, true).unwrap();
    rig.store.set_excluded(ctx, &result, true).unwrap();
    rig.store.set_collapsed(ctx, &result, true).unwrap();
    rig.store.set_provider_payload(ctx, &result, Some("{\"dialect\":\"d\"}".into())).unwrap();
    rig.store.set_task_status(ctx, &result, TaskStatus::InProgress).unwrap();
    rig.store.set_output(ctx, &result, Some(&kaijutsu_types::OutputData::new().with_rich_json(serde_json::json!({"a": 1})))).unwrap();
    rig.store.set_tool_use_id(ctx, &result, Some("toolu_9".into())).unwrap();
    rig.store.set_style_spans(ctx, &result, vec![StyleSpan { start: 0, end: 1, fg: None, bg: None, attrs: StyleAttrs::BOLD }], Some(ProvenanceTag { transform: "ansi-strip".into(), version: 2 })).unwrap();
    rig.store.append_text(ctx, &result, " more").unwrap();
    rig.store.move_block(ctx, &result, None).unwrap();
    rig.store.delete_block(ctx, &call).unwrap();

    rig.assert_rows_equal_memory(&rig.store, ctx);

    // The sink block survives a restart from the rows' point of view too.
    let reopened = rig.reopen();
    rig.assert_rows_equal_memory(&reopened, ctx);
    assert_eq!(reopened.block_snapshots(ctx).unwrap(), rig.store.block_snapshots(ctx).unwrap());
}

#[test]
fn rows_hold_document_order_with_equal_keys_several_principals_and_a_move() {
    let rig = rig();
    let ctx = rig.conversation();
    let mut principals = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
    principals.sort();
    // Seq gaps per principal, and two blocks per key from different principals.
    let plan: [(usize, u64, &str); 8] = [
        (2, 9, "Vb"), (0, 0, "Vb"), (1, 5, "Vb"), (0, 7, "Va"),
        (1, 0, "Vc"), (2, 1, "Vc"), (0, 3, "Vd"), (2, 4, "Va"),
    ];
    for (who, seq, key) in plan {
        let snapshot = text_block(ctx, principals[who], seq, key).order_key(key).build();
        rig.store.insert_from_snapshot_as(ctx, snapshot, None, Some(principals[who])).unwrap();
    }
    let ordered = rig.store.get(ctx).unwrap().doc.block_ids_ordered();
    assert_eq!(rig.rows(ctx).live.iter().map(|b| b.id).collect::<Vec<_>>(), ordered, "insert order");

    let last = *ordered.last().unwrap();
    rig.store.move_block(ctx, &last, None).unwrap();
    let ordered = rig.store.get(ctx).unwrap().doc.block_ids_ordered();
    assert_eq!(ordered.first(), Some(&last), "the move took effect");
    assert_eq!(rig.rows(ctx).live.iter().map(|b| b.id).collect::<Vec<_>>(), ordered, "after the move");

    let reopened = rig.reopen();
    assert_eq!(reopened.get(ctx).unwrap().doc.block_ids_ordered(), ordered);
    rig.assert_rows_equal_memory(&reopened, ctx);
}

#[test]
fn a_tombstone_holding_a_principals_highest_seq_keeps_its_id_reserved() {
    let rig = rig();
    let ctx = rig.conversation();
    let principal = PrincipalId::new();
    let mut ids = Vec::new();
    for text in ["a", "b", "c"] {
        ids.push(rig.store
            .insert_block_as(ctx, None, None, Role::User, BlockKind::Text, text, Status::Done, ContentType::Plain, Some(principal))
            .unwrap());
    }
    let highest = *ids.last().unwrap();
    rig.store.delete_block(ctx, &highest).unwrap();

    let rows = rig.rows(ctx);
    assert_eq!(rows.tombstones, vec![highest]);
    assert_eq!(rows.lanes.get(&principal), Some(&(highest.seq + 1)));
    let from_rows = BlockDocument::from_snapshot(rows.to_store_snapshot(ctx), PrincipalId::new()).unwrap();
    assert_eq!(from_rows.next_seq_for(principal), highest.seq + 1, "a document built from the rows must not reissue the id");
    let tombstone_rows: i64 = rig.sql("SELECT count(*) FROM block_chunks WHERE document_id = ?1", ctx);
    assert_eq!(tombstone_rows, 2, "the tombstone keeps no chunks");

    let reopened = rig.reopen();
    let next = reopened
        .insert_block_as(ctx, None, None, Role::User, BlockKind::Text, "d", Status::Done, ContentType::Plain, Some(principal))
        .unwrap();
    assert_eq!(next.seq, highest.seq + 1);
}

#[test]
fn draft_excluded_and_ephemeral_blocks_round_trip() {
    let rig = rig();
    let ctx = rig.conversation();
    let who = PrincipalId::new();
    let draft = rig.store.edit_draft(ctx, who, 0, "unsent 草稿", 0).unwrap();
    let kept = rig.store
        .insert_block(ctx, None, None, Role::User, BlockKind::Text, "kept", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store.set_excluded(ctx, &kept, true).unwrap();
    let scratch = rig.store
        .insert_block(ctx, None, None, Role::System, BlockKind::Text, "scratch", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store.set_ephemeral(ctx, &scratch, true).unwrap();

    rig.assert_rows_equal_memory(&rig.store, ctx);
    let rows = rig.rows(ctx);
    let find = |id: BlockId| rows.live.iter().find(|b| b.id == id).unwrap().clone();
    assert_eq!(find(draft).status, Status::Draft);
    assert!(find(draft).ephemeral);
    assert!(find(kept).excluded);
    assert!(find(scratch).ephemeral);
    rig.assert_rows_equal_memory(&rig.reopen(), ctx);
}

#[test]
fn block_text_rows_follow_appends_a_mid_edit_and_a_full_replace() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "", Status::Running, ContentType::Plain)
        .unwrap();
    let char_len = |rig: &Rig| rig.sql::<i64>(
        "SELECT char_len FROM blocks WHERE document_id = ?1 AND deleted_at IS NULL", ctx);
    let chunks = |rig: &Rig| rig.sql::<i64>(
        "SELECT count(*) FROM block_chunks WHERE document_id = ?1", ctx);

    // Text present at insert is counted in characters too.
    let opening = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "日本語é", Status::Done, ContentType::Plain)
        .unwrap();
    let opening_len: i64 = rig.sql("SELECT char_len FROM blocks WHERE document_id = ?1 AND seq = (SELECT max(seq) FROM blocks WHERE document_id = ?1)", ctx);
    assert_eq!(opening_len, 4, "{opening}: four characters, eight bytes");
    rig.store.delete_block(ctx, &opening).unwrap();

    for delta in ["héllo ", "wörld ", "日本語", "🦖"] {
        rig.store.append_text(ctx, &block, delta).unwrap();
        rig.assert_rows_equal_memory(&rig.store, ctx);
    }
    assert_eq!(rig.rows(ctx).live[0].content, "héllo wörld 日本語🦖");
    assert_eq!(char_len(&rig), "héllo wörld 日本語🦖".chars().count() as i64, "characters, not bytes");
    assert_eq!(chunks(&rig), 4, "each appended delta is one chunk");

    rig.store.edit_text(ctx, &block, 6, "W", 1).unwrap();
    rig.assert_rows_equal_memory(&rig.store, ctx);
    assert_eq!(rig.rows(ctx).live[0].content, "héllo Wörld 日本語🦖");
    assert_eq!(chunks(&rig), 1, "a mid-text edit rewrites the block's chunks");

    rig.store.append_text(ctx, &block, "!").unwrap();
    rig.store.replace_text_as(ctx, &block, "ünï 本", None).unwrap();
    rig.assert_rows_equal_memory(&rig.store, ctx);
    assert_eq!(rig.rows(ctx).live[0].content, "ünï 本");
    assert_eq!(char_len(&rig), 5);

    rig.store.replace_text_as(ctx, &block, "", None).unwrap();
    rig.assert_rows_equal_memory(&rig.store, ctx);
    assert_eq!(chunks(&rig), 0, "empty text holds no chunk");
    assert_eq!(char_len(&rig), 0);
    rig.assert_rows_equal_memory(&rig.reopen(), ctx);
}

#[test]
fn the_row_version_follows_every_mutation_and_survives_a_reopen_after_compaction() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "a", Status::Running, ContentType::Plain)
        .unwrap();
    let mut seen = vec![rig.rows(ctx).version];
    for n in 0..7 {
        match n % 4 {
            0 => rig.store.append_text(ctx, &block, "x").unwrap(),
            1 => rig.store.set_status(ctx, &block, if n % 2 == 0 { Status::Done } else { Status::Running }).unwrap(),
            2 => rig.store.set_summary(ctx, &block, format!("s{n}")).unwrap(),
            _ => { rig.store.insert_block(ctx, None, None, Role::User, BlockKind::Text, "y", Status::Done, ContentType::Plain).unwrap(); }
        }
        seen.push(rig.rows(ctx).version);
        assert_eq!(seen.last().copied(), Some(rig.store.get(ctx).unwrap().version()));
    }
    assert!(seen.windows(2).all(|w| w[1] == w[0] + 1), "one mutation moves the version by one: {seen:?}");

    // Version survives reopen directly from block rows.
    store_append_check(&rig, ctx, &block, "z");
    let before = rig.store.get(ctx).unwrap().version();
    let reopened = rig.reopen();
    assert_eq!(reopened.get(ctx).unwrap().version(), before);
    assert_eq!(rig.rows(ctx).version, before);
    rig.assert_rows_equal_memory(&reopened, ctx);
}

fn store_append_check(rig: &Rig, ctx: ContextId, block: &BlockId, text: &str) {
    rig.store.append_text(ctx, block, text).unwrap();
}

#[test]
fn a_readable_row_change_loads_directly_from_block_rows() {
    let rig = rig();
    let ctx = rig.conversation();
    let a = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "kept", Status::Done, ContentType::Plain)
        .unwrap();
    rig.exec(&format!(
        "UPDATE blocks SET status = 'error' WHERE document_id = X'{}' AND principal_id = X'{}' AND seq = {}",
        ctx.to_hex(), a.principal_id.to_hex(), a.seq
    ));
    let store = rig.reopen();
    assert_eq!(store.block_snapshots(ctx).unwrap()[0].status, Status::Error);
    assert_eq!(rig.db.lock().block_row_divergences(5).unwrap().count, 0);
}

impl Rig {
    fn store_for_lazy_load(&self) -> BlockStore {
        BlockStore::with_db(self.db.clone(), self.ws, PrincipalId::system())
    }

    fn path(&self) -> std::path::PathBuf {
        self._dir.path().join("kernel.db")
    }

    /// Drop a document's rows and version, as a database from before block rows holds it.
    fn strip_rows(&self, ctx: ContextId) {
        let doc = format!("document_id = X'{}'", ctx.to_hex());
        self.exec(&format!(
            "DELETE FROM block_chunks WHERE {doc}; DELETE FROM block_payloads WHERE {doc};
             DELETE FROM blocks WHERE {doc}; UPDATE documents SET version = 0, rows_written = 0 WHERE {doc};"));
    }
}

#[test]
fn a_failed_row_write_commits_neither_the_op_nor_any_row_and_rolls_back_without_poisoning() {
    for (table, mutate) in [
        ("blocks", 0), ("block_chunks", 1), ("block_payloads", 2), ("documents", 3),
    ] {
        let rig = rig();
        let ctx = rig.conversation();
        let block = rig.store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "seed", Status::Running, ContentType::Plain)
            .unwrap();
        let expected = rig.store.block_snapshots(ctx).unwrap();
        let counts = |rig: &Rig| -> (i64, i64, i64) {
            (
                rig.sql("SELECT count(*) FROM blocks WHERE document_id = ?1", ctx),
                rig.sql("SELECT count(*) FROM block_chunks WHERE document_id = ?1", ctx),
                rig.sql("SELECT version FROM documents WHERE document_id = ?1", ctx),
            )
        };
        let before = counts(&rig);
        let trigger = match table {
            "documents" => "CREATE TRIGGER inject BEFORE UPDATE OF version ON documents BEGIN SELECT RAISE(ABORT, 'injected row fault'); END;".to_string(),
            _ => format!("CREATE TRIGGER inject BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'injected row fault'); END;"),
        };
        rig.exec(&trigger);
        let error = match mutate {
            0 => rig.store.insert_block(ctx, None, None, Role::User, BlockKind::Text, "new", Status::Done, ContentType::Plain).unwrap_err(),
            1 => rig.store.append_text(ctx, &block, " more").unwrap_err(),
            2 => rig.store.set_stderr(ctx, &block, Some("e".into())).unwrap_err(),
            _ => rig.store.set_status(ctx, &block, Status::Done).unwrap_err(),
        };
        assert!(error.to_string().contains("injected row fault"), "{table}: {error}");
        assert_eq!(counts(&rig), before, "{table}: neither op nor rows committed");
        assert!(!rig.store.documents.get(&ctx).unwrap().poisoned, "{table}: failed commit rolls back without poisoning");
        assert_eq!(rig.store.block_snapshots(ctx).unwrap(), expected, "{table}: memory matches committed rows");
        rig.exec("DROP TRIGGER inject");
        // The journal agrees with the rows: a restart finds them equal.
        rig.assert_rows_equal_memory(&rig.reopen(), ctx);
    }
}

#[test]
fn a_failed_row_write_on_the_first_block_leaves_no_document() {
    let rig = rig();
    rig.exec("CREATE TRIGGER inject BEFORE INSERT ON blocks BEGIN SELECT RAISE(ABORT, 'injected row fault'); END;");
    let ctx = ContextId::new();
    let error = rig.store
        .create_document_with_block(ctx, PrincipalId::system(), DocumentKind::Conversation, None,
            Role::User, BlockKind::Text, "first", Status::Done, ContentType::Plain)
        .unwrap_err();
    assert!(error.to_string().contains("injected row fault"), "{error}");
    assert!(rig.store.get(ctx).is_none());
    assert_eq!(rig.sql::<i64>("SELECT count(*) FROM documents WHERE document_id = ?1", ctx), 0, "the document row rolled back");
    assert_eq!(rig.sql::<i64>("SELECT count(*) FROM blocks WHERE document_id = ?1", ctx), 0, "the block row rolled back");
}

#[test]
fn a_forked_child_has_rows_that_pass_the_comparison() {
    let rig = rig();
    let parent = rig.conversation();
    let who = PrincipalId::new();
    let first = rig.store
        .insert_block_as(parent, None, None, Role::User, BlockKind::Text, "hi 日本", Status::Done, ContentType::Plain, Some(who))
        .unwrap();
    rig.store.set_summary(parent, &first, "s".into()).unwrap();
    let gone = rig.store
        .insert_block_as(parent, None, None, Role::Model, BlockKind::Text, "bye", Status::Done, ContentType::Plain, Some(who))
        .unwrap();
    rig.store.delete_block(parent, &gone).unwrap();

    let child = ContextId::new();
    rig.store.fork_document(parent, child).unwrap();
    rig.assert_rows_equal_memory(&rig.store, child);
    assert_eq!(rig.rows(child).live.len(), 1);
    let reopened = rig.reopen();
    rig.assert_rows_equal_memory(&reopened, child);
    rig.assert_rows_equal_memory(&reopened, parent);

    // A mutation after the fork is journaled and rowed on the child alone.
    let child_block = rig.rows(child).live[0].id;
    rig.store.append_text(child, &child_block, "!").unwrap();
    rig.assert_rows_equal_memory(&rig.store, child);
    assert_eq!(rig.rows(parent).live[0].content, "hi 日本");
}

#[test]
fn file_and_topic_documents_both_persist_block_rows() {
    let rig = rig();
    let file = ContextId::new();
    rig.store
        .create_document_with_block(file, PrincipalId::system(), DocumentKind::File, None,
            Role::System, BlockKind::Text, "body", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store.append_text(file, &rig.store.block_snapshots(file).unwrap()[0].id, " more").unwrap();
    assert!(rig.db.lock().document_has_block_rows(file).unwrap());
    rig.assert_rows_equal_memory(&rig.store, file);
    rig.assert_rows_equal_memory(&rig.reopen(), file);

    let topic = ContextId::new();
    rig.store
        .create_document_with_block(topic, PrincipalId::system(), DocumentKind::Topic, None,
            Role::User, BlockKind::Text, "post", Status::Done, ContentType::Plain)
        .unwrap();
    rig.assert_rows_equal_memory(&rig.store, topic);
}

#[test]
fn a_blockless_document_loads_empty() {
    let rig = rig();
    let ctx = rig.conversation();
    assert_eq!(rig.rows(ctx).live.len(), 0);
    let reopened = rig.reopen();
    rig.assert_rows_equal_memory(&reopened, ctx);
}

/// The plan SQLite chooses for adding a chunk, as one line per step.
fn append_chunk_plan(rig: &Rig) -> String {
    let db = rig.db.lock();
    let conn = db.conn_for_ledger();
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", crate::kernel_db::APPEND_CHUNK_SQL)).unwrap();
    let plan: Vec<String> = stmt
        .query_map(rusqlite::params![vec![1u8; 16], vec![2u8; 16], 3i64, "x"], |row| row.get::<_, String>(3))
        .unwrap()
        .map(|step| step.unwrap())
        .collect();
    plan.join("\n")
}

#[test]
fn adding_a_chunk_seeks_the_blocks_last_chunk() {
    let plan = append_chunk_plan(&rig());
    eprintln!("append_chunk plan:\n{plan}");
    assert!(!plan.contains("SCAN block_chunks"), "scans the block's chunks:\n{plan}");
    assert!(plan.contains("SEARCH block_chunks USING PRIMARY KEY (document_id=? AND principal_id=? AND seq=?)"), "seeks by the block's key:\n{plan}");
}

fn chunk_count(rig: &Rig, ctx: ContextId, block: &BlockId) -> i64 {
    rig.db.lock().conn_for_ledger()
        .query_row(
            "SELECT count(*) FROM block_chunks WHERE document_id = ?1 AND principal_id = ?2 AND seq = ?3",
            rusqlite::params![ctx.as_bytes().as_slice(), block.principal_id.as_bytes().as_slice(), block.seq as i64],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_block_that_finishes_streaming_keeps_one_chunk() {
    let rig = rig();
    let ctx = rig.conversation();
    let stream = |text: &str| {
        let id = rig.store
            .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "", Status::Running, ContentType::Plain)
            .unwrap();
        for n in 0..100 { rig.store.append_text(ctx, &id, &format!("{text}{n} ")).unwrap(); }
        id
    };
    let finishing = stream("a");
    let open = stream("b");
    let short = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "", Status::Running, ContentType::Plain)
        .unwrap();
    for _ in 0..10 { rig.store.append_text(ctx, &short, "s").unwrap(); }
    assert_eq!(chunk_count(&rig, ctx, &finishing), 100);

    rig.store.set_status(ctx, &finishing, Status::Done).unwrap();
    rig.store.set_status(ctx, &short, Status::Done).unwrap();
    assert_eq!(chunk_count(&rig, ctx, &finishing), 1, "merged when it finished");
    assert_eq!(chunk_count(&rig, ctx, &short), 10, "a few chunks are left alone");
    assert_eq!(chunk_count(&rig, ctx, &open), 100, "a running block keeps its chunks");
    let expected: String = (0..100).map(|n| format!("a{n} ")).collect();
    assert_eq!(rig.rows(ctx).live.iter().find(|b| b.id == finishing).unwrap().content, expected);
    rig.assert_rows_equal_memory(&rig.store, ctx);
    rig.assert_rows_equal_memory(&rig.reopen(), ctx);
}

#[test]
fn the_restart_sweep_leaves_one_chunk_in_each_block_it_closes() {
    let rig = rig();
    let ctx = rig.conversation();
    let id = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "", Status::Running, ContentType::Plain)
        .unwrap();
    for _ in 0..40 { rig.store.append_text(ctx, &id, "w").unwrap(); }
    assert_eq!(rig.store.abandon_open_blocks(ctx, "writer departed").unwrap(), 1);
    assert_eq!(chunk_count(&rig, ctx, &id), 1);
    rig.assert_rows_equal_memory(&rig.store, ctx);
}

#[test]
fn divergences_are_counted_and_the_newest_come_first() {
    let rig = rig();
    let ctx = ContextId::new();
    let block = BlockId::new(ctx, PrincipalId::new(), 4);
    let db = rig.db.lock();
    assert_eq!(db.block_row_divergences(3).unwrap().count, 0);
    for n in 0..5 {
        let at = if n == 4 { None } else { Some(block) };
        db.record_block_row_divergence(&crate::kernel_db::RowDivergence::new(ctx, at, format!("field{n}"), format!("detail {n}"))).unwrap();
    }
    let report = db.block_row_divergences(3).unwrap();
    assert_eq!(report.count, 5);
    assert_eq!(report.newest.iter().map(|d| d.field.as_str()).collect::<Vec<_>>(), ["field4", "field3", "field2"]);
    assert_eq!(report.newest[0].block, None);
    assert_eq!(report.newest[1].block, Some(block));
    assert_eq!(report.newest[1].document, ctx);
}

/// Finite f64s from every region of the bit space (normal, subnormal, huge,
/// tiny, 17-digit), from a fixed xorshift seed.
fn awkward_floats(count: usize) -> Vec<f64> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut floats = vec![
        0.1 + 0.2, 1.0 / 3.0, -0.0, f64::MAX, f64::MIN, f64::MIN_POSITIVE, f64::EPSILON,
        5e-324, 2.2250738585072011e-308, 1e21, 1e-7, 123456789.12345678, 0.30000000000000004,
    ];
    while floats.len() < count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let value = f64::from_bits(state);
        if value.is_finite() {
            floats.push(value);
        }
    }
    floats
}

fn number(value: f64) -> serde_json::Value {
    serde_json::Value::Number(serde_json::Number::from_f64(value).expect("finite"))
}

/// OutputData values covering every field and the numeric edge cases of
/// `rich_json`.
fn representative_outputs() -> Vec<kaijutsu_types::OutputData> {
    use kaijutsu_types::{OutputData, OutputEntryType, OutputNode};
    let floats = awkward_floats(3000);
    let mut node = OutputNode::new("name").with_entry_type(OutputEntryType::Symlink)
        .with_cells(vec!["a".into(), String::new()]).at_line(u64::MAX).with_hash("202b");
    node.children = vec![OutputNode::text(""), OutputNode::new("kid"), OutputNode::text("body").at_line(1)];
    let mut outputs = vec![
        OutputData::new(),
        OutputData::text("plain"),
        OutputData::text(""),
        OutputData::new().with_headers(vec![]),
        OutputData::new().with_headers(vec!["h".into(), String::new()]),
        { let mut data = OutputData::new(); data.root = vec![node]; data },
        OutputData::new().with_rich_json(serde_json::json!(null)),
        OutputData::new().with_rich_json(serde_json::json!({})),
        OutputData::new().with_rich_json(serde_json::json!([])),
        OutputData::new().with_rich_json(serde_json::json!("text with \u{0} and 日本語 and \"quotes\"")),
        OutputData::new().with_rich_json(serde_json::json!({
            "i64_min": i64::MIN, "i64_max": i64::MAX, "u64_max": u64::MAX, "zero": 0, "neg": -1,
            "z": 1, "a": 2, "m": {"z": [1, 2.5, null, true], "a": {}},
        })),
    ];
    for chunk in floats.chunks(50) {
        outputs.push(OutputData::new().with_rich_json(serde_json::Value::Array(chunk.iter().map(|f| number(*f)).collect())));
    }
    outputs
}

fn insert_outputs(rig: &Rig, ctx: ContextId, outputs: Vec<kaijutsu_types::OutputData>) {
    let principal = PrincipalId::new();
    for (n, output) in outputs.into_iter().enumerate() {
        let snapshot = text_block(ctx, principal, n as u64, "out").output(output).build();
        rig.store.insert_from_snapshot_as(ctx, snapshot, None, Some(principal)).unwrap();
    }
}

#[test]
fn every_output_data_the_type_holds_reads_back_from_its_row_as_it_was_written() {
    let rig = rig();
    let ctx = rig.conversation();
    insert_outputs(&rig, ctx, representative_outputs());
    // Rows written by the dual write, then rows rebuilt at load, each against
    // the document the journal replays.
    let reopened = rig.reopen();
    let recorded = rig.db.lock().block_row_divergences(3).unwrap();
    let described: Vec<_> = recorded.newest.iter().map(|d| (d.field.clone(), d.block.map(|b| b.seq), d.detail.clone())).collect();
    assert_eq!(recorded.count, 0, "the rows written alongside the journal equal its replay: {described:?}");
    rig.assert_rows_equal_memory(&reopened, ctx);
}

#[test]
fn a_divergence_found_again_is_one_record_that_counts_its_sightings() {
    let rig = rig();
    let ctx = ContextId::new();
    let block = BlockId::new(ctx, PrincipalId::new(), 4);
    let other = BlockId::new(ctx, PrincipalId::new(), 4);
    let db = rig.db.lock();
    let record = |at: Option<BlockId>, field: &str| {
        db.record_block_row_divergence(&crate::kernel_db::RowDivergence::new(ctx, at, field, format!("{field} differs"))).unwrap();
    };
    for _ in 0..3 { record(Some(block), "output"); }
    for _ in 0..2 { record(None, "version"); }
    record(Some(block), "status");
    record(Some(other), "output");
    let report = db.block_row_divergences(10).unwrap();
    assert_eq!(report.count, 4, "distinct (document, block, field)");
    let seen = |at: Option<BlockId>, field: &str| {
        let row = report.newest.iter().find(|d| d.block == at && d.field == field).expect("recorded");
        assert!(row.last_seen_at >= row.detected_at);
        row.seen_count
    };
    assert_eq!((seen(Some(block), "output"), seen(None, "version"), seen(Some(block), "status"), seen(Some(other), "output")), (3, 2, 1, 1));
}

#[test]
fn a_difference_the_rebuild_cannot_repair_is_one_record_however_many_starts_find_it() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "body", Status::Done, ContentType::Plain)
        .unwrap();
    rig.exec(&format!(
        "UPDATE blocks SET status = 5 WHERE document_id = X'{}' AND principal_id = X'{}' AND seq = {};
         CREATE TRIGGER no_rebuild BEFORE INSERT ON blocks BEGIN SELECT RAISE(ABORT, 'injected rebuild fault'); END;",
        ctx.to_hex(), block.principal_id.to_hex(), block.seq));
    for _ in 0..4 {
        let store = rig.reopen();
        assert!(!store.contains(ctx), "unreadable rows skip the document on load");
    }
    let report = rig.db.lock().block_row_divergences(5).unwrap();
    assert_eq!(report.count, 1);
    assert_eq!((report.newest[0].field.as_str(), report.newest[0].seen_count), ("row_read", 4));
}

#[test]
fn an_edge_shown_beyond_sqlite_integers_is_refused_before_anything_changes() {
    let rig = rig();
    let ctx = rig.conversation();
    let who = PrincipalId::new();
    let target = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "answer", Status::Done, ContentType::Plain)
        .unwrap();
    let draft = rig.store.get_or_create_draft(ctx, who).unwrap();
    rig.store.append_text(ctx, &draft, "question").unwrap();
    let version = rig.store.get(ctx).unwrap().version();

    let edge = |shown| Some(kaijutsu_types::InputEdge { block: target, shown: Some(shown) });
    let error = rig.store.submit_draft(ctx, who, edge(i64::MAX as u64 + 1)).unwrap_err();
    assert!(matches!(error, BlockStoreError::Validation(_)), "{error}");
    assert!(error.to_string().contains("shown"), "names the field: {error}");
    assert_eq!(rig.store.get(ctx).unwrap().version(), version, "nothing changed");
    assert!(!rig.store.documents.get(&ctx).unwrap().poisoned, "the document is not poisoned");
    assert_eq!(rig.store.block_snapshots(ctx).unwrap().last().unwrap().status, Status::Draft);

    // The largest value a row holds is still accepted, and the draft submits.
    rig.store.submit_draft(ctx, who, edge(i64::MAX as u64)).unwrap();
    rig.assert_rows_equal_memory(&rig.reopen(), ctx);
}

#[test]
fn block_row_summary_persists_across_reopen() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "t", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store.set_summary(ctx, &block, "s".into()).unwrap();
    let reopened = rig.reopen();
    rig.assert_rows_equal_memory(&reopened, ctx);
}

#[test]
fn fork_document_does_not_deadlock_and_remaps_internal_edge() {
    let rig = rig();
    let src = rig.conversation();
    let target = rig.store
        .insert_block(src, None, None, Role::Model, BlockKind::Text, "reply", Status::Done, ContentType::Plain)
        .unwrap();
    let who = PrincipalId::new();
    let draft = rig.store.get_or_create_draft(src, who).unwrap();
    rig.store.append_text(src, &draft, "follow up").unwrap();
    rig.store
        .submit_draft(src, who, Some(kaijutsu_types::InputEdge { block: target, shown: Some(3) }))
        .unwrap();

    // Fork into a sibling id that could hash to the same DashMap shard.
    let child = ContextId::new();
    rig.store.fork_document(src, child).unwrap();
    let child_rows = rig.rows(child);
    let edged = child_rows.live.iter().find(|b| b.content == "follow up").expect("forked block");
    let edge = edged.edge_block.expect("internal edge must survive fork");
    assert_eq!(edge.context_id, child, "internal edge must remap to child context");
    assert_eq!(edged.edge_shown, Some(3));
}

#[test]
fn create_document_recovers_existing_blocks_and_refuses_seq_zero_collision() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "persisted", Status::Done, ContentType::Plain)
        .unwrap();
    let reopened = rig.store_for_lazy_load();
    // `create_document` on an unwritten-in-memory persisted doc must load its existing blocks.
    reopened.create_document(ctx, DocumentKind::Conversation, None).unwrap();
    assert_eq!(reopened.block_snapshots(ctx).unwrap().len(), 1);
    assert_eq!(reopened.block_snapshots(ctx).unwrap()[0].id, block);

    // `create_document_with_block` on a persisted doc with existing rows must refuse instead of colliding on seq 0.
    let reopened2 = rig.store_for_lazy_load();
    let err = reopened2
        .create_document_with_block(
            ctx,
            PrincipalId::system(),
            DocumentKind::Conversation,
            None,
            Role::System,
            BlockKind::Text,
            "clobber",
            Status::Done,
            ContentType::Plain,
        )
        .unwrap_err();
    assert!(matches!(err, BlockStoreError::DocumentAlreadyExists(id) if id == ctx), "got {err:?}");
}

#[test]
fn every_public_mutation_journals_once_and_rows_follow_it() {
    use kaijutsu_types::{OutputData, StyleSpan};
    let rig = rig();
    let ctx = rig.conversation();
    let who = PrincipalId::new();
    let store = &rig.store;
    let step = |what: &str| {
        let entry = store.get(ctx).unwrap();
        assert_eq!(rig.rows(ctx).version, entry.version(), "{what}: rows hold the document's version");
    };
    let text = |s: &str, status| store.insert_block(ctx, None, None, Role::Model, BlockKind::Text, s, status, ContentType::Plain).unwrap();

    let a = text("alpha", Status::Running); step("insert_block");
    let b = store.insert_block_as(ctx, None, None, Role::User, BlockKind::Text, "beta", Status::Done, ContentType::Plain, Some(who)).unwrap(); step("insert_block_as");
    let call = store.insert_tool_call(ctx, None, None, "shell", serde_json::json!({"cmd": "ls"}), None).unwrap(); step("insert_tool_call");
    let result = store.insert_tool_result(ctx, &call, Some(&call), "out", false, None, None).unwrap(); step("insert_tool_result");
    let sunk = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 900), BlockKind::Text).content("snap").build();
    store.insert_from_snapshot_as(ctx, sunk, None, Some(who)).unwrap(); step("insert_from_snapshot_as");
    store.set_status(ctx, &a, Status::Waiting).unwrap(); step("set_status");
    store.set_status(ctx, &result, Status::Error).unwrap(); step("set_status on a tool result");
    store.append_text(ctx, &a, " more").unwrap(); step("append_text");
    store.edit_text(ctx, &a, 0, "X", 1).unwrap(); step("edit_text");
    store.replace_text_as(ctx, &b, "replaced", Some(who)).unwrap(); step("replace_text_as");
    store.set_ephemeral(ctx, &b, true).unwrap(); step("set_ephemeral");
    store.set_excluded(ctx, &b, true).unwrap(); step("set_excluded");
    store.set_collapsed(ctx, &b, true).unwrap(); step("set_collapsed");
    store.move_block(ctx, &b, Some(&a)).unwrap(); step("move_block");
    let keys: Vec<_> = store.block_snapshots(ctx).unwrap().iter().enumerate().map(|(n, s)| (s.id, format!("W{n:03}"))).collect();
    store.rekey_blocks(ctx, &keys).unwrap(); step("rekey_blocks");
    store.set_content_type(ctx, &a, ContentType::Markdown).unwrap(); step("set_content_type");
    store.set_task_status(ctx, &a, TaskStatus::Cancelled).unwrap(); step("set_task_status");
    store.set_summary(ctx, &a, "sum".into()).unwrap(); step("set_summary");
    store.set_exit_code(ctx, &result, Some(3)).unwrap(); step("set_exit_code");
    store.set_stderr(ctx, &result, Some("err".into())).unwrap(); step("set_stderr");
    store.set_signature(ctx, &a, Some("sig".into())).unwrap(); step("set_signature");
    store.set_provider_payload(ctx, &a, Some("{}".into())).unwrap(); step("set_provider_payload");
    store.set_style_spans(ctx, &a, vec![StyleSpan { start: 0, end: 1, fg: None, bg: None, attrs: kaijutsu_types::StyleAttrs::BOLD }], None).unwrap(); step("set_style_spans");
    store.set_output(ctx, &result, Some(&OutputData::text("o"))).unwrap(); step("set_output");
    store.set_tool_use_id(ctx, &call, Some("toolu_1".into())).unwrap(); step("set_tool_use_id");
    store.edit_draft(ctx, who, 0, "draft text", 0).unwrap(); step("edit_draft");
    store.submit_draft(ctx, who, None).unwrap(); step("submit_draft");
    store.delete_block(ctx, &b).unwrap(); step("delete_block");
    store.abandon_open_blocks(ctx, "writer departed").unwrap(); step("abandon_open_blocks");

    let reopened = rig.reopen();
    assert_eq!(rig.db.lock().block_row_divergences(5).unwrap().count, 0,
        "the journal replays to the version and blocks the rows were written with");
    rig.assert_rows_equal_memory(&reopened, ctx);
}

#[test]
fn deleting_a_document_removes_its_block_rows() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "text", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store.set_summary(ctx, &block, "payload".into()).unwrap();
    let count = |table: &str| -> i64 { rig.sql(&format!("SELECT count(*) FROM {table} WHERE document_id = ?1"), ctx) };
    assert_eq!((count("blocks"), count("block_chunks"), count("block_payloads")), (1, 1, 1));
    rig.store.delete_document(ctx).unwrap();
    assert_eq!((count("blocks"), count("block_chunks"), count("block_payloads")), (0, 0, 0));
}

#[test]
fn the_divergence_lookup_is_served_by_an_index() {
    let rig = rig();
    let db = rig.db.lock();
    let conn = db.conn_for_ledger();
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", crate::kernel_db::DIVERGENCE_SEEN_SQL)).unwrap();
    let plan: Vec<String> = stmt
        .query_map(rusqlite::params![vec![1u8; 16], vec![2u8; 16], 3i64, "f", 0i64, "d"], |row| row.get::<_, String>(3))
        .unwrap().map(|step| step.unwrap()).collect();
    let plan = plan.join("\n");
    assert!(plan.contains("USING INDEX") || plan.contains("USING COVERING INDEX"), "uses an index:\n{plan}");
    assert!(!plan.contains("SCAN"), "does not scan:\n{plan}");
}

/// Copy the database as an offline reader sees it: read-only, no migrations.
fn read_only_store(rig: &Rig) -> BlockStore {
    let db = KernelDb::open_read_only(rig.path()).unwrap();
    BlockStore::with_db(Arc::new(parking_lot::Mutex::new(db)), rig.ws, PrincipalId::system())
}

#[test]
fn a_read_only_open_loads_a_document_and_writes_nothing() {
    let rig = rig();
    let ctx = rig.conversation();
    rig.store.insert_block(ctx, None, None, Role::Model, BlockKind::Text, "kept", Status::Done, ContentType::Plain).unwrap();
    let before: i64 = rig.sql("SELECT version FROM documents WHERE document_id = ?1", ctx);
    let store = read_only_store(&rig);
    assert!(store.load_one_from_db(ctx).unwrap());
    assert_eq!(store.block_snapshots(ctx).unwrap(), rig.store.block_snapshots(ctx).unwrap());
    assert_eq!(rig.sql::<i64>("SELECT version FROM documents WHERE document_id = ?1", ctx), before, "rows untouched");
    assert_eq!(rig.db.lock().block_row_divergences(5).unwrap().count, 0, "nothing recorded");
}

#[test]
fn a_corrupt_block_row_skips_the_document_on_load_without_poisoning_others() {
    let rig = rig();
    let bad = rig.conversation();
    let good = rig.conversation();
    let block = rig.store
        .insert_block(bad, None, None, Role::Model, BlockKind::Text, "body", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store
        .insert_block(good, None, None, Role::User, BlockKind::Text, "healthy", Status::Done, ContentType::Plain)
        .unwrap();
    rig.exec(&format!(
        "UPDATE blocks SET status = 5 WHERE document_id = X'{}' AND principal_id = X'{}' AND seq = {}",
        bad.to_hex(), block.principal_id.to_hex(), block.seq
    ));
    let store = rig.reopen();
    assert!(!store.contains(bad), "corrupt document must not load");
    assert!(store.contains(good), "healthy document still loads");
}

#[test]
fn an_edge_naming_a_block_beyond_sqlite_integers_is_refused_before_anything_changes() {
    let rig = rig();
    let ctx = rig.conversation();
    let who = PrincipalId::new();
    let draft = rig.store.get_or_create_draft(ctx, who).unwrap();
    rig.store.append_text(ctx, &draft, "question").unwrap();
    let version = rig.store.get(ctx).unwrap().version();

    let far = BlockId::new(ctx, who, i64::MAX as u64 + 1);
    let error = rig.store.submit_draft(ctx, who, Some(kaijutsu_types::InputEdge { block: far, shown: None })).unwrap_err();
    assert!(matches!(error, BlockStoreError::Validation(_)), "{error}");
    assert!(error.to_string().contains("edge"), "names the field: {error}");
    assert_eq!(rig.store.get(ctx).unwrap().version(), version, "nothing changed");
    assert!(!rig.store.documents.get(&ctx).unwrap().poisoned, "the document is not poisoned");
    rig.store.submit_draft(ctx, who, Some(kaijutsu_types::InputEdge { block: BlockId::new(ctx, who, i64::MAX as u64), shown: None })).unwrap();
}

#[test]
fn an_edge_block_beyond_sqlite_integers_is_not_accepted_by_submit_draft() {
    let rig = rig();
    let ctx = rig.conversation();
    let who = PrincipalId::new();
    let draft = rig.store.get_or_create_draft(ctx, who).unwrap();
    rig.store.append_text(ctx, &draft, "q").unwrap();
    let far = BlockId::new(ctx, who, u64::MAX);
    assert!(rig.store.submit_draft(ctx, who, Some(kaijutsu_types::InputEdge { block: far, shown: None })).is_err());
}

#[test]
fn an_orphan_payload_row_is_reported_as_unreadable() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "kept", Status::Done, ContentType::Plain)
        .unwrap();
    let orphan = BlockId::new(ctx, block.principal_id, block.seq + 99);
    rig.exec(&format!(
        "PRAGMA foreign_keys = OFF;
         INSERT INTO block_payloads (document_id, principal_id, seq, summary)
         VALUES (X'{}', X'{}', {}, 'orphan');
         PRAGMA foreign_keys = ON;",
        ctx.to_hex(), orphan.principal_id.to_hex(), orphan.seq
    ));
    match rig.db.lock().read_block_rows(ctx) {
        Err(crate::kernel_db::ReadRowsError::Unreadable { block: Some(id), detail }) => {
            assert_eq!(id, orphan);
            assert!(detail.contains("orphan payload"), "unexpected detail: {detail}");
        }
        other => panic!("expected orphan payload Unreadable error, got {other:?}"),
    }
}

#[test]
fn a_failed_load_of_unreadable_rows_refuses_to_insert_the_document() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "body", Status::Done, ContentType::Plain)
        .unwrap();
    rig.exec(&format!(
        "UPDATE blocks SET status = 5 WHERE document_id = X'{}' AND principal_id = X'{}' AND seq = {}",
        ctx.to_hex(), block.principal_id.to_hex(), block.seq
    ));
    let store = rig.store_for_lazy_load();
    let err = store.load_one_from_db(ctx).unwrap_err();
    assert!(matches!(err, BlockStoreError::UnreadableRow { .. }), "unexpected error: {err:?}");
    assert!(!store.contains(ctx));
}

#[test]
fn load_from_db_reads_directly_from_block_rows_without_journal() {
    let rig = rig();
    let ctx = rig.conversation();
    let a = rig.store
        .insert_block(ctx, None, None, Role::User, BlockKind::Text, "hello", Status::Done, ContentType::Plain)
        .unwrap();
    let b = rig.store
        .insert_block(ctx, Some(&a), None, Role::Model, BlockKind::Text, "world", Status::Done, ContentType::Plain)
        .unwrap();
    rig.store.set_summary(ctx, &b, "greeting".into()).unwrap();
    let expected = rig.store.block_snapshots(ctx).unwrap();

    // Wipe the journal and snapshot: only normalized block rows remain.
    // Fresh schemas no longer create oplog/doc_snapshots, so ignore missing tables.
    let _ = rig.db.lock().conn_for_ledger().execute_batch(&format!(
        "DELETE FROM oplog WHERE document_id = X'{}';
         DELETE FROM doc_snapshots WHERE document_id = X'{}';",
        ctx.to_hex(), ctx.to_hex()
    ));

    let store = rig.reopen();
    assert_eq!(store.block_snapshots(ctx).unwrap(), expected);
}

#[test]
fn a_failed_commit_rolls_back_memory_without_poisoning() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "seed", Status::Running, ContentType::Plain)
        .unwrap();
    let expected = rig.store.block_snapshots(ctx).unwrap();
    let version_before = rig.store.version(ctx).unwrap();

    rig.exec("CREATE TRIGGER inject_chunk_fault BEFORE INSERT ON block_chunks BEGIN SELECT RAISE(ABORT, 'injected rollback fault'); END;");
    let err = rig.store.append_text(ctx, &block, " uncommitted").unwrap_err();
    assert!(err.to_string().contains("injected rollback fault"), "{err}");

    assert!(!rig.store.documents.get(&ctx).unwrap().poisoned, "failed commit must roll back without poisoning");
    assert_eq!(rig.store.block_snapshots(ctx).unwrap(), expected, "memory must match committed rows");
    assert_eq!(rig.store.version(ctx).unwrap(), version_before, "version must match committed rows");

    rig.exec("DROP TRIGGER inject_chunk_fault");
    rig.store.append_text(ctx, &block, " committed").unwrap();
    assert_eq!(rig.store.block_snapshots(ctx).unwrap()[0].content, "seed committed");
}

#[test]
fn a_failed_companion_row_commit_rolls_back_block_rows_and_memory() {
    let rig = rig();
    let ctx = rig.conversation();
    let seed = rig.store
        .insert_block(ctx, None, None, Role::User, BlockKind::Text, "seed", Status::Done, ContentType::Plain)
        .unwrap();
    let expected = rig.store.block_snapshots(ctx).unwrap();
    let version_before = rig.store.version(ctx).unwrap();

    rig.exec("CREATE TRIGGER fail_delivery BEFORE INSERT ON drift_deliveries BEGIN SELECT RAISE(ABORT, 'injected delivery fault'); END;");
    let err = rig.store
        .insert_delivered_drift_as(ctx, Some(&seed), "incoming", ContextId::new(), None, DriftKind::Push, PrincipalId::new())
        .unwrap_err();
    assert!(err.to_string().contains("injected delivery fault"), "{err}");

    assert!(!rig.store.documents.get(&ctx).unwrap().poisoned, "failed companion write must roll back without poisoning");
    assert_eq!(rig.store.block_snapshots(ctx).unwrap(), expected);
    assert_eq!(rig.store.version(ctx).unwrap(), version_before);
    assert_eq!(rig.sql::<i64>("SELECT count(*) FROM drift_deliveries WHERE context_id = ?1", ctx), 0);
}

#[test]
fn documents_with_open_blocks_uses_idx_blocks_open() {
    let rig = rig();
    let open = rig.conversation();
    let closed = rig.conversation();
    rig.store.insert_block(open, None, None, Role::Model, BlockKind::Text, "running", Status::Running, ContentType::Plain).unwrap();
    rig.store.insert_block(closed, None, None, Role::Model, BlockKind::Text, "done", Status::Done, ContentType::Plain).unwrap();

    let db = rig.db.lock();
    let found = db.documents_with_open_blocks().unwrap();
    assert_eq!(found, vec![open]);

    let conn = db.conn_for_ledger();
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", crate::kernel_db::OPEN_BLOCKS_DOCS_SQL)).unwrap();
    let plan: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .map(|s| s.unwrap())
        .collect();
    let plan = plan.join("\n");
    assert!(plan.contains("idx_blocks_open"), "expected idx_blocks_open in plan:\n{plan}");
}

#[test]
fn metadata_only_boot_loads_no_blocks_until_first_touch() {
    let rig = rig();
    let ctx = rig.conversation();
    let block = rig.store
        .insert_block(ctx, None, None, Role::Model, BlockKind::Text, "lazy body", Status::Done, ContentType::Plain)
        .unwrap();
    let lazy = BlockStore::with_db(rig.db.clone(), rig.ws, PrincipalId::system());
    assert_eq!(lazy.load_metadata_from_db().unwrap(), 1);
    assert!(!lazy.is_loaded(ctx), "metadata-only boot must not load blocks");
    assert!(lazy.exists(ctx), "metadata-only boot must know document exists");

    let snap = lazy.get_block_snapshot(ctx, &block).unwrap().unwrap();
    assert_eq!(snap.content, "lazy body");
    assert!(lazy.is_loaded(ctx), "first touch lazy-loads document");
}

#[test]
fn single_tx_fork_copies_block_rows_and_rolls_back_on_config_failure() {
    let rig = rig();
    let parent = rig.conversation();
    rig.store.insert_block(parent, None, None, Role::User, BlockKind::Text, "hi", Status::Done, ContentType::Plain).unwrap();
    let child = ContextId::new();
    let ws = rig.ws;
    {
        let mut db = rig.db.lock();
        let parent_row = crate::kernel_db::ContextRow {
            context_id: parent,
            label: Some("p".into()),
            system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live,
            created_at: 1,
            created_by: PrincipalId::system(),
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: Some(ws),
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None,
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        };
        db.insert_context(&parent_row).unwrap();
        db.set_context_env(parent, "K", "V").unwrap();
        db.conn_for_ledger().execute_batch(
            "CREATE TRIGGER boom_env BEFORE INSERT ON context_env BEGIN SELECT RAISE(ABORT, 'env fault'); END;",
        ).unwrap();
        let child_row = crate::kernel_db::ContextRow { context_id: child, label: Some("c".into()), forked_from: Some(parent), ..parent_row };
        let res = db.insert_forked_context_with_block_copy(&child_row, ws, parent, None);
        assert!(res.is_err());
        db.conn_for_ledger().execute_batch("DROP TRIGGER boom_env").unwrap();
        assert!(db.get_context(child).unwrap().is_none(), "context rolled back");
        assert!(db.get_document(child).unwrap().is_none(), "document rolled back");
        assert_eq!(
            db.conn_for_ledger()
                .query_row("SELECT count(*) FROM blocks WHERE document_id = ?1", [child.as_bytes().as_slice()], |r| r.get::<_, i64>(0))
                .unwrap(),
            0,
            "copied blocks rolled back"
        );
        db.insert_forked_context_with_block_copy(&child_row, ws, parent, None).unwrap();
        assert_eq!(db.read_block_rows(child).unwrap().live[0].content, "hi");
    }
}
