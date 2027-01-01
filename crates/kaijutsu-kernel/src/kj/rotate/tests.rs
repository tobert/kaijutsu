use crate::kj::context::tests::{archive_lifecycle_ran, install_archive_script, s};
use crate::kj::test_helpers::*;
use crate::kj::KjResult;
use kaijutsu_types::{ContextId, ContextState, PrincipalId};

/// ann (a root) plays her root context; banto plays a `default` seat
/// created from it, configured in every way rotation carries.
struct RotationFixture {
    d: std::sync::Arc<crate::kj::KjDispatcher>,
    ann: PrincipalId,
    banto: PrincipalId,
    coder: PrincipalId,
    root: ContextId,
    seat: ContextId,
}

async fn rotation_fixture() -> RotationFixture {
    rotation_fixture_persisting_bindings(true).await
}

/// `persist_bindings: false` leaves the broker's bindings in memory, so
/// every successor reads back with no loadout.
async fn rotation_fixture_persisting_bindings(persist_bindings: bool) -> RotationFixture {
    rotation_fixture_slotted(persist_bindings, &["model"]).await
}

/// The rotation fixture whose character `banto` has slots for `roles`.
async fn rotation_fixture_slotted(persist_bindings: bool, roles: &[&str]) -> RotationFixture {
    let d = std::sync::Arc::new(test_dispatcher_rc().await);
    d.set_self_arc();
    if persist_bindings {
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
    }
    d.kernel().mount("/tmp/seat", crate::vfs::backends::MemoryBackend::new()).await;
    let [ann, banto, coder, judge] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
    let db = d.kernel_db().lock();
    for (principal_id, name, root) in [(ann, "ann", true), (banto, "banto", false), (coder, "coder", false), (judge, "judge", false)] {
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some(if root { "person" } else { "actor" }.into()),
            created_at: 1,
            root,
            ..character_row(principal_id, s(name))
        }).unwrap();
    }
    drop(db);
    let root = register_context(&d, Some("ann"), None, ann);
    let seat = register_context(&d, Some("banto"), Some(root), ann);
    let db = d.kernel_db().lock();
    db.update_performer(root, Some(ann)).unwrap();
    db.seed_test_slots(banto, "mock", "mock-banto", roles).unwrap();
    db.update_performer(seat, Some(banto)).unwrap();
    db.update_settings(seat, Some("seat prompt")).unwrap();
    db.set_context_env(seat, "SEAT_VAR", "kept").unwrap();
    db.set_context_env(seat, "ROTATED_FROM", "an-older-seat").unwrap();
    db.add_context_egress(seat, "api.example.com").unwrap();
    db.upsert_context_shell(&crate::kernel_db::ContextShellRow { context_id: seat, cwd: Some(s("/tmp/seat")), updated_at: 1 }).unwrap();
    db.promote_context(seat).unwrap();
    drop(db);
    RotationFixture { d, ann, banto, coder, root, seat }
}

fn rotation_caller(context: ContextId, actor: PrincipalId) -> crate::kj::KjCaller {
    crate::kj::KjCaller {
        privileged: true,
        ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(
            actor, Some(context), kaijutsu_types::SessionId::new(),
        ))
    }
}

/// `kj context rotate` replaces a seat with a successor of the same
/// character with slots copied fresh, carrying its whole configuration,
/// takes its label and ring seat, names the predecessor in
/// `ROTATED_FROM`, and archives it.
async fn rotate_carries_the_seat_to_its_successor_body() {
    let f = rotation_fixture().await;
    let before = f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap();
    {
        let mut db = f.d.kernel_db().lock();
        db.conn_for_test_mut()
            .execute(
                "INSERT INTO context_env (context_id, key, value) VALUES (?1, 'KJ_TURN', 'stale-turn')",
                rusqlite::params![f.seat.as_bytes().as_slice()],
            )
            .unwrap();
    }
    // The character's slots move to another model after the seat was bound:
    // the running seat keeps its slots, the successor copies the new ones.
    f.d.kernel_db().lock().seed_test_slots(f.banto, "mock", "mock-banto-next", &["model"]).unwrap();
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    assert_eq!(data["rotated_from"], f.seat.to_hex());

    let db = f.d.kernel_db().lock();
    let old = db.get_context(f.seat).unwrap().unwrap();
    assert!(old.archived_at.is_some(), "the predecessor is archived");
    assert_eq!(old.promoted_at, None);
    let new = db.get_context(successor).unwrap().unwrap();
    assert_eq!(new.label.as_deref(), Some("banto"), "the label follows the live holder");
    assert_eq!(db.resolve_context("banto").unwrap(), successor);
    assert!(new.archived_at.is_none());
    assert!(new.promoted_at.is_some(), "the successor takes the ring seat");
    assert_eq!(new.forked_from, Some(f.root), "created from the predecessor's own parent");
    assert_eq!(new.performer, before.performer);
    assert_eq!(db.supervisor_of(successor).unwrap(), db.supervisor_of(before.context_id).unwrap());
    assert_eq!(new.system_prompt.as_deref(), Some("seat prompt"));
    assert_eq!(new.workspace_id, before.workspace_id);
    let env: std::collections::HashMap<_, _> = db.get_context_env(successor).unwrap().into_iter().map(|e| (e.key, e.value)).collect();
    assert_eq!(env.get("SEAT_VAR").map(String::as_str), Some("kept"));
    assert_eq!(env.get("ROTATED_FROM"), Some(&f.seat.to_hex()), "names the predecessor it replaced, by id");
    assert!(
        db.get_context_env(f.seat).unwrap().iter().any(|v| v.key == "KJ_TURN" && v.value == "stale-turn"),
        "legacy KJ_TURN stays stored on the predecessor"
    );
    assert!(!env.contains_key("KJ_TURN"), "legacy KJ_TURN must not copy to the successor: {env:?}");
    assert_eq!(db.get_context_shell(successor).unwrap().and_then(|shell| shell.cwd).as_deref(), Some("/tmp/seat"));
    let model_of = |ctx| match crate::model_resolution::context_model(&db, ctx).unwrap() {
        crate::model_resolution::ContextModelLookup::Model(m) => m.model,
        other => panic!("expected a model, got {other:?}"),
    };
    assert_eq!(model_of(f.seat), "mock-banto", "the predecessor keeps the slots it was made with");
    assert_eq!(model_of(successor), "mock-banto-next", "the successor's slots are copied fresh from the character");
    assert_eq!(
        db.context_character(successor).unwrap().unwrap().principal_id,
        db.context_character(f.seat).unwrap().unwrap().principal_id,
        "the successor is the same character"
    );
    assert_eq!(db.list_context_egress(successor).unwrap(), [s("api.example.com")], "egress hosts carry over");
    assert_eq!(db.get_character(f.ann).unwrap().unwrap().root_ctx, Some(f.root), "other consoles stay");
    drop(db);
    assert!(f.d.has_usable_loadout(successor).unwrap(), "the create lifecycle ran on the successor");
    let drift = f.d.drift_router().read();
    assert_eq!(drift.get(successor).and_then(|h| h.label.clone()).as_deref(), Some("banto"));
    assert_eq!(drift.get(f.seat).map(|h| h.state), Some(ContextState::Archived));
}

/// `kj context rotate --migrate --drop ...` carries the conversation into
/// the successor without its old instructions or its bulk. The stubs name
/// the archived predecessor's blocks, which stay readable, and a note
/// says what moved.
async fn rotate_migrate_carries_the_conversation_without_the_bulk_body() {
    use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, Role, Status, ToolKind};
    let f = rotation_fixture().await;
    let store = f.d.block_store();
    store.create_document(f.seat, crate::DocKind::Conversation, None).unwrap();
    let system = PrincipalId::system();
    let put = |snap: BlockSnapshot| {
        let principal = snap.id.principal_id;
        let after = store.last_block_id(f.seat);
        store.insert_from_snapshot_as(f.seat, snap, after.as_ref(), Some(principal)).unwrap()
    };
    put(BlockSnapshot::text(BlockId::new(f.seat, system, 0), None, Role::System, "OLD STANCE"));
    let ask = put(BlockSnapshot::text(BlockId::new(f.seat, f.ann, 0), None, Role::User, "read the log"));
    let call = put(BlockSnapshot::tool_call(
        BlockId::new(f.seat, f.banto, 0), None, ToolKind::Shell, "shell",
        serde_json::json!({"code": "cat log"}), Role::Model, Some(s("toolu_1")),
    ));
    let stdout = "L".repeat(8000);
    let mut result = BlockSnapshot::tool_result(
        BlockId::new(f.seat, system, 1), call, ToolKind::Shell, &stdout, false, Some(0), Some(s("toolu_1")),
    );
    result.model_content = Some(serde_json::json!({"stdout": stdout, "exit_code": 0}).to_string());
    use kaijutsu_cas::ContentStore;
    let mut media = Vec::new();
    for (i, mime) in ["image/png", "audio/wav", "video/mp4"].into_iter().enumerate() {
        let hash = f.d.kernel().cas().store(&vec![0; 2400 + i], mime).unwrap();
        let mut asset = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 1 + i as u64), None, Role::Asset, hash.to_string());
        asset.content_type = ContentType::Media;
        asset.summary = [Some(s("A diagram with two nodes")), Some(s("  ")), None][i].clone();
        media.push(put(asset));
    }
    let result = put(result);
    let answer = put(BlockSnapshot::text(BlockId::new(f.seat, f.banto, 4), None, Role::Model, "the log is all Ls"));

    let estimate = f.d.dispatch(
        &[s("context"), s("rotate"), s("--dry-run"), s("--drop"), s("media,tool_results")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    let KjResult::Ok { data: Some(preview), .. } = estimate else { panic!("missing migration estimate: {estimate:?}") };
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--drop"), s("media,tool_results")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());

    let blocks = store.block_snapshots(successor).unwrap();
    let carried = |id: BlockId| blocks.iter().find(|b| b.id == BlockId::new(successor, id.principal_id, id.seq)).cloned();
    assert_eq!(carried(ask).map(|b| b.content).as_deref(), Some("read the log"));
    assert_eq!(carried(answer).map(|b| b.content).as_deref(), Some("the log is all Ls"));
    assert!(carried(call).is_some(), "the call is carried");
    assert!(!blocks.iter().any(|b| b.content == "OLD STANCE"), "the old instructions stay behind");
    assert!(!blocks.iter().any(|b| b.content_type == ContentType::Media));
    assert!(carried(media[1]).is_none() && carried(media[2]).is_none());
    let stub = carried(media[0]).expect("the cached media summary is carried");
    assert_eq!(stub.content, format!("[dropped image/png (2400 bytes, block {}): \"A diagram with two nodes\"]", media[0].to_key()));
    assert_eq!(preview["breakdown"]["media"], serde_json::json!({"blocks": 3, "bytes": 7203 - stub.content.len()}));
    let hydrated = serde_json::to_string(&crate::llm::hydrate_from_blocks(&blocks)).unwrap();
    assert!(hydrated.contains("A diagram with two nodes") && !hydrated.contains("\"Media\""), "{hydrated}");
    assert_eq!(hydrated.matches("\"ToolUse\"").count(), 1, "{hydrated}");
    assert_eq!(hydrated.matches("\"ToolResult\"").count(), 1, "{hydrated}");
    assert!(hydrated.find("\"ToolResult\"").unwrap() < hydrated.find("A diagram with two nodes").unwrap(), "{hydrated}");
    assert!(
        blocks.iter().any(|b| b.role == Role::System && b.kind == BlockKind::Text && b.status == Status::Done),
        "the create lifecycle wrote fresh instructions"
    );

    let slim = carried(result).expect("the result is carried as a stub");
    let sent: serde_json::Value = serde_json::from_str(slim.model_content.as_deref().unwrap()).unwrap();
    assert_eq!(sent["exit_code"], 0);
    let read = sent["dropped"]["read"].as_str().unwrap().to_string();
    assert_eq!(read, format!("kj block read '{}'", result.to_key()));
    let key = read.trim_start_matches("kj block read ").trim_matches('\'');
    let original = f.d.dispatch(&[s("block"), s("read"), s(key)], &rotation_caller(successor, f.banto)).await;
    assert!(
        original.is_ok() && original.message().contains("LLLLLLLL"),
        "the archived predecessor's block reads back: {}",
        original.message()
    );

    let note = blocks
        .iter()
        .find(|b| b.kind == BlockKind::Notification && b.content.contains("migrated"))
        .expect("a note says the conversation was migrated");
    assert!(note.content.contains("1 tool result bodies") && note.content.contains("3 media blocks"), "{}", note.content);
    assert_receipt(&blocks, note);
    let env: std::collections::HashMap<_, _> =
        f.d.kernel_db().lock().get_context_env(successor).unwrap().into_iter().map(|e| (e.key, e.value)).collect();
    assert_eq!(env.get("ROTATED_MIGRATED").map(String::as_str), Some("1"), "rc can tell the history came along");
}

/// Seed the rotation fixture's seat with an earlier turn's thinking, a
/// big shell-less tool result and an image, then a new question.
fn seed_bulk(f: &RotationFixture) -> kaijutsu_types::BlockId {
    use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, Role, ToolKind};
    let store = f.d.block_store();
    store.create_document(f.seat, crate::DocKind::Conversation, None).unwrap();
    let put = |snap: BlockSnapshot| {
        let principal = snap.id.principal_id;
        let after = store.last_block_id(f.seat);
        store.insert_from_snapshot_as(f.seat, snap, after.as_ref(), Some(principal)).unwrap()
    };
    put(BlockSnapshot::text(BlockId::new(f.seat, f.ann, 0), None, Role::User, "look"));
    let mut thinking = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 0), None, Role::Model, "THOUGHT");
    thinking.kind = BlockKind::Thinking;
    thinking.signature = Some(s("sig"));
    put(thinking);
    let call = put(BlockSnapshot::tool_call(
        BlockId::new(f.seat, f.banto, 1), None, ToolKind::Mcp, "screenshot",
        serde_json::json!({}), Role::Model, Some(s("toolu_1")),
    ));
    let result = put(BlockSnapshot::tool_result(
        BlockId::new(f.seat, PrincipalId::system(), 0), call, ToolKind::Mcp, &"P".repeat(4000),
        false, Some(0), Some(s("toolu_1")),
    ));
    let mut image = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 2), None, Role::Asset, "cafebeef");
    image.content_type = ContentType::Media;
    put(image);
    put(BlockSnapshot::text(BlockId::new(f.seat, f.ann, 1), None, Role::User, "next"));
    result
}

/// What the successor kept of `seed_bulk`: (thinking, image, result text).
fn kept_bulk(f: &RotationFixture, result: kaijutsu_types::BlockId) -> (bool, bool, String) {
    use kaijutsu_types::{BlockId, BlockKind, ContentType};
    let successor = f.d.kernel_db().lock().resolve_context("banto").unwrap();
    let blocks = f.d.block_store().block_snapshots(successor).unwrap();
    let carried = BlockId::new(successor, result.principal_id, result.seq);
    (
        blocks.iter().any(|b| b.kind == BlockKind::Thinking),
        blocks.iter().any(|b| b.content_type == ContentType::Media),
        blocks.iter().find(|b| b.id == carried).expect("the result is carried").content.clone(),
    )
}

/// `--migrate` alone drops images, tool result bulk and earlier thinking.
async fn rotate_migrate_drops_the_bulk_by_default_body() {
    let f = rotation_fixture().await;
    let result = seed_bulk(&f);
    let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let (thinking, image, text) = kept_bulk(&f, result);
    assert!(!thinking && !image, "thinking {thinking}, image {image}");
    assert!(text.starts_with("[dropped: 4000 bytes;"), "{text}");
}

/// `--drop none` carries everything.
async fn rotate_migrate_drop_none_keeps_everything_body() {
    let f = rotation_fixture().await;
    let result = seed_bulk(&f);
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--migrate"), s("--drop"), s("none")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let (thinking, image, text) = kept_bulk(&f, result);
    assert!(thinking && image, "thinking {thinking}, image {image}");
    assert_eq!(text, "P".repeat(4000));
}

#[test]
fn rotate_migrate_drops_the_bulk_by_default() {
    crate::on_rc_thread(rotate_migrate_drops_the_bulk_by_default_body);
}

#[test]
fn rotate_migrate_drop_none_keeps_everything() {
    crate::on_rc_thread(rotate_migrate_drop_none_keeps_everything_body);
}

#[test]
fn create_and_plain_rotation_do_not_recall_character_handoff_notes() {
    crate::on_rc_thread(|| async {
        let f = rotation_fixture().await;
        seed_story(&f, 1);
        let performer = rotation_caller(f.seat, f.banto);
        let note = "Check the next sample";
        let noted = f.d.dispatch(&[s("handoff"), s("note"), s(note)], &performer).await;
        assert!(noted.is_ok(), "{}", noted.message());
        let tail = f.d.dispatch(&[s("handoff"), s("tail")], &performer).await;
        assert!(tail.is_ok() && tail.message().contains(note), "{}", tail.message());

        let created = f.d.dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("another")], &rotation_caller(f.root, f.ann)).await;
        assert!(created.is_ok(), "{}", created.message());
        let another = f.d.kernel_db().lock().resolve_context("another").unwrap();
        let blocks = |context| f.d.block_store().block_snapshots(context).unwrap();
        let recalled = |context| blocks(context).iter().any(|b| b.content.contains(note));
        let carried_text = |context| blocks(context).iter().filter(|b| {
            b.role == kaijutsu_types::Role::Model && b.kind == kaijutsu_types::BlockKind::Text && b.content == "M0"
        }).count();
        assert!(!recalled(another), "fresh create must not recall the character log");

        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--compact")], &performer).await;
        let compact = successor_of(&rotated);
        assert!(!recalled(compact), "compact must not recall the character log");
        assert_eq!(carried_text(compact), 1, "compact must carry recent conversation text");

        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(compact, f.banto)).await;
        let migrated = successor_of(&rotated);
        assert!(!recalled(migrated), "migrate must not recall the character log");
        assert_eq!(carried_text(migrated), 1, "migrate must carry conversation text once");

        let brief = "Review the sample results.";
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--handoff"), s(brief)], &rotation_caller(migrated, f.banto)).await;
        let handed_off = successor_of(&rotated);
        assert!(blocks(handed_off).iter().any(|b| b.kind == kaijutsu_types::BlockKind::Notification
            && b.content.contains(brief)), "explicit rotation must deliver the brief");
        assert!(!recalled(handed_off), "explicit rotation must not also recall the character log");
        assert_eq!(carried_text(handed_off), 0, "explicit brief does not copy conversation text");

        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(handed_off, f.banto)).await;
        let successor = successor_of(&rotated);
        assert!(!recalled(successor), "plain rotation must not recall the character log");
        assert!(!blocks(successor).iter().any(|b| b.content.contains(brief)), "plain rotation must not repeat an earlier brief");
    });
}

/// A plain rotation after a migrating one carries no history, so its
/// successor does not inherit `ROTATED_MIGRATED` with the env.
async fn a_plain_rotation_after_a_migration_is_not_marked_migrated_body() {
    let f = rotation_fixture().await;
    f.d.block_store().create_document(f.seat, crate::DocKind::Conversation, None).unwrap();
    let env_of = |ctx| -> std::collections::HashMap<String, String> {
        f.d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
    };
    let migrated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(migrated.is_ok(), "{}", migrated.message());
    let first = f.d.kernel_db().lock().resolve_context("banto").unwrap();
    assert_eq!(env_of(first).get("ROTATED_MIGRATED").map(String::as_str), Some("1"));

    let plain = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(first, f.banto)).await;
    assert!(plain.is_ok(), "{}", plain.message());
    let second = f.d.kernel_db().lock().resolve_context("banto").unwrap();
    assert_ne!(second, first);
    assert_eq!(env_of(second).get("ROTATED_MIGRATED"), None, "a plain rotation is not a migration");
}

#[test]
fn a_plain_rotation_after_a_migration_is_not_marked_migrated() {
    crate::on_rc_thread(a_plain_rotation_after_a_migration_is_not_marked_migrated_body);
}

/// `--handoff <text>` writes the brief into the successor as a system
/// notification, sets `ROTATED_HANDOFF=1`, and does not leak that env mark
/// to a subsequent plain rotation.
async fn rotate_handoff_writes_brief_sets_env_and_does_not_leak_body() {
    let f = rotation_fixture().await;
    let env_of = |ctx| -> std::collections::HashMap<String, String> {
        f.d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
    };
    let brief = "Objective: watch kernel.\nNext: check nagaya embeddings.";
    let res = f.d.dispatch(
        &[s("context"), s("rotate"), s("--handoff"), s(brief)],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(res.is_ok(), "{}", res.message());
    let first = f.d.kernel_db().lock().resolve_context("banto").unwrap();
    assert_eq!(env_of(first).get("ROTATED_HANDOFF").map(String::as_str), Some("1"));

    let blocks = f.d.block_store().get(first).expect("successor doc").doc.blocks_ordered();
    let handoff_block = blocks.iter().find(|b| {
        b.role == kaijutsu_types::Role::System
            && b.kind == kaijutsu_types::BlockKind::Notification
            && b.content.contains(brief)
    });
    assert!(handoff_block.is_some(), "successor should contain the handoff notification: {blocks:?}");

    let plain = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(first, f.banto)).await;
    assert!(plain.is_ok(), "{}", plain.message());
    let second = f.d.kernel_db().lock().resolve_context("banto").unwrap();
    assert_ne!(second, first);
    assert_eq!(env_of(second).get("ROTATED_HANDOFF"), None, "a plain rotation must not inherit ROTATED_HANDOFF");
}

#[test]
fn rotate_handoff_writes_brief_sets_env_and_does_not_leak() {
    crate::on_rc_thread(rotate_handoff_writes_brief_sets_env_and_does_not_leak_body);
}

#[tokio::test]
async fn rotate_dry_run_reports_without_writing() {
    let f = rotation_fixture().await;
    use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, Role, Status};
    let result = seed_bulk(&f);
    let store = f.d.block_store();
    let mut thinking = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 9), None, Role::Model, "retain");
    thinking.kind = BlockKind::Thinking;
    thinking.signature = Some(s("sig"));
    let last = store.insert_from_snapshot_as(f.seat, thinking, store.last_block_id(f.seat).as_ref(), Some(f.banto)).unwrap();
    let mut draft = BlockSnapshot::text(BlockId::new(f.seat, f.ann, 9), None, Role::User, "unsent draft");
    draft.status = Status::Draft;
    store.insert_from_snapshot_as(f.seat, draft, Some(&last), Some(f.ann)).unwrap();
    let docs = store.len();
    let version = store.get(f.seat).unwrap().doc.version();
    let db_changes = || f.d.kernel_db().lock().conn_for_ledger().total_changes();
    let before = db_changes();
    let caller = rotation_caller(f.seat, f.banto);
    for flag in ["--dry-run", "--estimate"] {
        let argv = [s("context"), s("rotate"), s(flag), s("--drop"), s("media,tool_results,thinking")];
        let estimate = f.d.dispatch(&argv, &caller).await;
        assert!(estimate.is_ok(), "{}", estimate.message());
        assert_eq!(crate::kj::effect::classify(&argv).unwrap(), crate::kj::effect::Effect::Read);
        assert!(estimate.message().contains("bytes / 4"));
        let KjResult::Ok { data: Some(data), .. } = estimate else { panic!("missing estimate data") };
        assert_eq!(data["source"]["context_id"], f.seat.to_hex());
        assert_eq!(data["source"]["label"], "banto");
        assert_eq!(data["mode"], "migrate");
        assert_eq!(data["drop"], serde_json::json!(["media", "tool_results", "thinking"]));
        let stub_bytes = format!("[dropped: 4000 bytes; read with: kj block read '{}']", result.to_key()).len();
        let saved = 4015 - stub_bytes;
        assert_eq!(data["total"], serde_json::json!({"blocks": 7, "bytes": 4031}));
        assert_eq!(data["carried"], serde_json::json!({"blocks": 5, "bytes": 16 + stub_bytes}));
        assert_eq!(data["dropped_or_slimmed"], serde_json::json!({"blocks": 3, "bytes": saved}));
        assert_eq!(data["breakdown"], serde_json::json!({
            "media": {"blocks": 1, "bytes": 8}, "thinking": {"blocks": 1, "bytes": 7},
            "mcp": {"blocks": 1, "bytes": 4000 - stub_bytes},
            "tool_results": {"blocks": 0, "bytes": 0}, "other": {"blocks": 0, "bytes": 0},
        }));
        assert_eq!(data["thinking_preserved"], serde_json::json!({"blocks": 1, "bytes": 6}));
        assert_eq!(data["estimated_tokens_saved"], saved as f64 / 4.0);
    }
    assert_eq!(db_changes(), before);
    assert_eq!(store.len(), docs);
    assert_eq!(store.get(f.seat).unwrap().doc.version(), version);
    let db = f.d.kernel_db().lock();
    assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived());
    assert_eq!(db.pending_rotation_successor(f.seat).unwrap(), None);
    assert_eq!(db.find_context_by_label("banto").unwrap().unwrap().context_id, f.seat);
}

#[tokio::test]
async fn rotate_dry_run_counts_only_history_payload() {
    use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, Role};
    let f = rotation_fixture().await;
    let store = f.d.block_store();
    store.create_document(f.seat, crate::DocKind::Conversation, None).unwrap();
    let put = |seq, kind, text, ephemeral, excluded| {
        let mut block = BlockSnapshot::text(BlockId::new(f.seat, f.banto, seq), None, Role::Model, text);
        block.kind = kind;
        block.ephemeral = ephemeral;
        block.excluded = excluded;
        store.insert_from_snapshot_as(f.seat, block, store.last_block_id(f.seat).as_ref(), Some(f.banto)).unwrap();
    };
    put(0, BlockKind::Text, "keep", false, false);
    put(1, BlockKind::Trace, "lifecycle trace", false, false);
    put(2, BlockKind::File, "file body", false, false);
    put(3, BlockKind::Text, "ephemeral note", true, false);
    put(4, BlockKind::Text, "excluded note", false, true);

    for (flags, kept, dropped) in [(&[][..], 0, 1), (&["--migrate"][..], 1, 0)] {
        let argv: Vec<_> = ["context", "rotate", "--dry-run"].into_iter().chain(flags.iter().copied()).map(s).collect();
        let result = f.d.dispatch(&argv, &rotation_caller(f.seat, f.banto)).await;
        let KjResult::Ok { data: Some(data), .. } = result else { panic!("missing estimate: {result:?}") };
        assert_eq!(data["total"], serde_json::json!({"blocks": 1, "bytes": 4}));
        assert_eq!(data["carried"], serde_json::json!({"blocks": kept, "bytes": kept * 4}));
        assert_eq!(data["dropped_or_slimmed"], serde_json::json!({"blocks": dropped, "bytes": dropped * 4}));
        assert_eq!(data["estimated_tokens_saved"], dropped as f64);
    }
}

#[tokio::test]
async fn rotate_dry_run_refuses_to_disclose_private_context() {
    let f = rotation_fixture().await;
    let actor = f.d.kernel_db().lock().ensure_internal_actor(f.ann).unwrap();
    let assist = register_context(&f.d, Some("private-assist"), Some(f.root), f.ann);
    {
        let db = f.d.kernel_db().lock();
        db.update_performer(assist, Some(actor)).unwrap();
        assert_eq!(db.console_private_owner(assist).unwrap(), Some(f.ann));
    }
    let caller = rotation_caller(f.root, f.ann);
    let estimate = |label| vec![s("context"), s("rotate"), s("--dry-run"), s(label)];
    let missing = f.d.dispatch(&estimate("missing"), &caller).await;
    let private = f.d.dispatch(&estimate("private-assist"), &caller).await;
    assert!(!private.is_ok(), "{private:?}");
    assert!(missing.message().contains("no context matches 'missing'"), "{missing:?}");
    assert_eq!(private.message(), missing.message().replace("'missing'", "'private-assist'"));
}

#[tokio::test]
async fn rotate_estimate_shell_json_and_text_cover_fresh_and_compact() {
    use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
    use crate::runtime::embedded_kaish::EmbeddedKaish;
    use kaish_kernel::ExecuteOptions;
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 2);
    let calls = recording_mock(&f).await;
    let shell = EmbeddedKaish::for_context(
        &f.d, "estimate-test", ShellIdentity {
            requester: f.ann, performer: f.ann, reviewer: None, context: f.root, session: kaijutsu_types::SessionId::new(),
        }, ShellPolicy::ReadOnly, ShellCwd::Context, None,
        std::sync::Arc::new(crate::runtime::synthesis::NoopBlockSource),
    ).await.unwrap();
    let changes = f.d.kernel_db().lock().conn_for_ledger().total_changes();
    let text = shell.execute_with_options("kj context rotate 'banto' --dry-run", ExecuteOptions::default()).await.unwrap();
    assert!(text.ok() && text.text_out().contains(": fresh; drop: none"), "{text:?}");
    assert!(text.text_out().contains("Carried: 0 blocks, 0 bytes"));

    let json = shell.execute_with_options("kj context rotate 'banto' --estimate --compact --keep 1 --json", ExecuteOptions::default()).await.unwrap();
    assert!(json.ok(), "{json:?}");
    let data: serde_json::Value = serde_json::from_str(&json.text_out()).unwrap();
    assert_eq!(data["mode"], "compact");
    assert_eq!(data["carried"], serde_json::json!({"blocks": 2, "bytes": 4}));
    assert_eq!(data["summary_required"], true);
    assert!(calls.lock().is_empty());
    assert_eq!(f.d.kernel_db().lock().conn_for_ledger().total_changes(), changes);

    for (command, flag) in [("kj context rotate --help", "--estimate"), ("kj fork --help", "media")] {
        let help = shell.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
        let output = help.text_out();
        assert!(help.ok() && output.contains(flag) && output.contains("audio") && output.contains("video"), "{help:?}");
    }
}

#[test]
fn rotate_migrate_carries_the_conversation_without_the_bulk() {
    crate::on_rc_thread(rotate_migrate_carries_the_conversation_without_the_bulk_body);
}

/// Seed the seat with `turns` turns: a user line `U<i>`, thinking, a
/// `read` tool call naming `f<i>.rs` and its result, then a model line
/// `M<i>`, after one system instruction.
fn seed_story(f: &RotationFixture, turns: usize) {
    use kaijutsu_types::{BlockId, BlockSnapshot, BlockKind, Role, ToolKind};
    let store = f.d.block_store();
    store.create_document(f.seat, crate::DocKind::Conversation, None).unwrap();
    let put = |snap: BlockSnapshot| {
        let principal = snap.id.principal_id;
        let after = store.last_block_id(f.seat);
        store.insert_from_snapshot_as(f.seat, snap, after.as_ref(), Some(principal)).unwrap()
    };
    put(BlockSnapshot::text(BlockId::new(f.seat, PrincipalId::system(), 0), None, Role::System, "OLD STANCE"));
    for i in 0..turns as u64 {
        put(BlockSnapshot::text(BlockId::new(f.seat, f.ann, i), None, Role::User, format!("U{i}")));
        let mut thinking = BlockSnapshot::text(BlockId::new(f.seat, f.banto, i * 10), None, Role::Model, format!("THOUGHT{i}"));
        thinking.kind = BlockKind::Thinking;
        thinking.signature = Some(s("sig"));
        put(thinking);
        let call = put(BlockSnapshot::tool_call(
            BlockId::new(f.seat, f.banto, i * 10 + 1), None, ToolKind::Builtin, "read",
            serde_json::json!({"path": format!("f{i}.rs")}), Role::Model, Some(format!("toolu_{i}")),
        ));
        put(BlockSnapshot::tool_result(
            BlockId::new(f.seat, PrincipalId::system(), i + 1), call, ToolKind::Builtin,
            &format!("BODY{i}"), false, Some(0), Some(format!("toolu_{i}")),
        ));
        put(BlockSnapshot::text(BlockId::new(f.seat, f.banto, i * 10 + 2), None, Role::Model, format!("M{i}")));
    }
}

/// Register a recording mock provider; the handle reads each prompt sent.
async fn recording_mock(f: &RotationFixture) -> std::sync::Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>> {
    recording_mock_with_systems(f).await.0
}

/// A recording mock provider; the handles read each prompt and each
/// system instruction sent.
async fn recording_mock_with_systems(
    f: &RotationFixture,
) -> (
    std::sync::Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
    std::sync::Arc<parking_lot::Mutex<Vec<Option<String>>>>,
) {
    use crate::llm::{MockClient, Provider};
    let (mock, sent) = MockClient::new("THE SUMMARY").recording_sent_messages();
    let (mock, systems) = mock.recording_sent_systems();
    f.d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
    (sent, systems)
}

/// A rotation receipt is a typed, kernel-authored notification: stored with
/// a payload, never a kernel instruction, and hydrated as a user-side
/// notice instead of system or developer text.
fn assert_receipt(blocks: &[kaijutsu_types::BlockSnapshot], note: &kaijutsu_types::BlockSnapshot) {
    use kaijutsu_types::{BlockKind, Role};
    assert_eq!((note.role, note.kind), (Role::System, BlockKind::Notification), "{note:?}");
    assert_eq!(note.id.principal_id, PrincipalId::system(), "the kernel wrote the receipt");
    let payload = note.notification.as_ref().expect("a receipt carries a typed payload");
    assert_eq!(payload.instance, "kernel.rotate");
    assert_eq!(payload.kind, kaijutsu_types::NotificationKind::Log);
    assert!(!crate::llm::hydrate::is_kernel_instruction(note), "a receipt is not a kernel instruction");
    let messages = crate::llm::hydrate_from_blocks(blocks);
    let holding = |role: crate::llm::Role| messages.iter().any(|m| m.role == role && m.as_text().is_some_and(|t| t.contains(&note.content)));
    assert!(!holding(crate::llm::Role::System), "the receipt must not reach the system or developer slot");
    assert!(holding(crate::llm::Role::User), "the model still sees the receipt as a user-side notice");
    // The stance the create lifecycle wrote still reaches the system prompt.
    let sections = crate::llm::system_prompt::extract_system_prompt_sections(blocks);
    for stance in blocks.iter().filter(|b| crate::llm::system_prompt::is_system_prompt_section(b)) {
        assert!(sections.iter().any(|s| s.contains(stance.content.trim())), "the stance is still a prompt section: {:?}", stance.content);
    }
}

fn successor_of(rotated: &KjResult) -> ContextId {
    let KjResult::Ok { data: Some(data), .. } = rotated else { panic!("rotate returns ids: {rotated:?}") };
    ContextId::parse(data["context_id"].as_str().unwrap()).unwrap()
}

/// `--compact --keep 2` summarizes everything before the last two turns,
/// and carries those turns as user and model text: the summary first, the
/// text in order, no tool or thinking blocks, then a note that counts
/// what was left out and names the files its tool calls named.
async fn rotate_compact_carries_a_summary_and_the_recent_text_body() {
    use kaijutsu_types::{BlockKind, DriftKind, Role};
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 5);
    let sent = recording_mock(&f).await;

    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("2")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let successor = successor_of(&rotated);
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());

    let blocks = f.d.block_store().block_snapshots(successor).unwrap();
    let first = blocks.first().unwrap();
    assert_eq!((first.kind, first.drift_kind), (BlockKind::Drift, Some(DriftKind::Distill)), "the summary comes first");
    assert_eq!(first.content, "THE SUMMARY");
    let text: Vec<&str> = blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && matches!(b.role, Role::User | Role::Model))
        .map(|b| b.content.as_str()).collect();
    assert_eq!(text, ["U3", "M3", "U4", "M4"], "the last two turns, text only, in order");
    assert!(!blocks.iter().any(|b| matches!(b.kind, BlockKind::ToolCall | BlockKind::ToolResult | BlockKind::Thinking)));
    assert!(!blocks.iter().any(|b| b.content == "OLD STANCE"));
    let note = blocks.iter().find(|b| b.kind == BlockKind::Notification && b.content.starts_with("Rotated from")).expect("a carry note");
    for want in [
        "with a summary of the earlier conversation and its last 2 turns (text only)",
        "Instruction: /config/kernel/continuation.md",
        "2 tool calls, 2 tool results, 2 thinking blocks",
        "f3.rs, f4.rs",
    ] {
        assert!(note.content.contains(want), "{want} in {}", note.content);
    }
    assert_receipt(&blocks, note);
    let carry_at = blocks.iter().position(|b| b.id == note.id).unwrap();
    let last_text = blocks.iter().rposition(|b| b.content == "M4").unwrap();
    assert!(carry_at > last_text, "the note follows the carried turns");
    let env: std::collections::HashMap<_, _> =
        f.d.kernel_db().lock().get_context_env(successor).unwrap().into_iter().map(|e| (e.key, e.value)).collect();
    assert_eq!(env.get("ROTATED_MIGRATED").map(String::as_str), Some("1"));

    let sent = sent.lock();
    assert_eq!(sent.len(), 1, "one summary call");
    let prompt = serde_json::to_string(&sent[0]).unwrap();
    assert!(prompt.contains("U2") && prompt.contains("M2") && prompt.contains("BODY0"), "the earlier turns are summarized: {prompt}");
    assert!(!prompt.contains("U3") && !prompt.contains("M4") && !prompt.contains("BODY4"), "the carried turns are not: {prompt}");
    assert!(!prompt.contains("OLD STANCE"));
}

#[test]
fn rotate_compact_carries_a_summary_and_the_recent_text() {
    crate::on_rc_thread(rotate_compact_carries_a_summary_and_the_recent_text_body);
}

/// A context with no more turns than `--keep` makes no model call and
/// has no summary; its turns come over as text.
async fn rotate_compact_of_a_short_context_calls_no_model_body() {
    use kaijutsu_types::{BlockKind, DriftKind};
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 2);
    let sent = recording_mock(&f).await;
    let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--compact")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
    assert!(sent.lock().is_empty(), "no summary call");
    assert!(!blocks.iter().any(|b| b.drift_kind == Some(DriftKind::Distill)), "no summary block");
    let text: Vec<&str> = blocks.iter().filter(|b| b.kind == BlockKind::Text && b.role != kaijutsu_types::Role::System)
        .map(|b| b.content.as_str()).collect();
    assert_eq!(text, ["U0", "M0", "U1", "M1"]);
    let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
    assert!(note.content.contains("with its last 2 turns (text only)") && !note.content.contains("Instruction"), "{}", note.content);
}

#[test]
fn rotate_compact_of_a_short_context_calls_no_model() {
    crate::on_rc_thread(rotate_compact_of_a_short_context_calls_no_model_body);
}

/// `--keep` needs `--compact`, `--keep 0` carries nothing, and
/// `--compact` is not `--migrate`; each refuses before anything is made.
async fn rotate_compact_flag_misuse_is_refused_body() {
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 3);
    let before = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
    for args in [
        vec!["--keep", "2"],
        vec!["--compact", "--keep", "0"],
        vec!["--compact", "--migrate"],
        vec!["--compact", "--drop", "images"],
    ] {
        let mut argv = vec![s("context"), s("rotate")];
        argv.extend(args.iter().map(|a| s(a)));
        let rotated = f.d.dispatch(&argv, &rotation_caller(f.seat, f.banto)).await;
        assert!(!rotated.is_ok(), "{args:?} should refuse");
    }
    assert_eq!(f.d.kernel_db().lock().list_all_contexts().unwrap().len(), before, "nothing was created");
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_none());
}

#[test]
fn rotate_compact_flag_misuse_is_refused() {
    crate::on_rc_thread(rotate_compact_flag_misuse_is_refused_body);
}

/// A rotation.md in the character's rc directory is the summary's
/// instruction and the note names it; without one, continuation.md is.
async fn rotate_compact_reads_the_rc_directorys_rotation_instruction_body() {
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 4);
    let (_, systems) = recording_mock_with_systems(&f).await;
    let own = "/config/rc/actor/rotation.md";
    crate::vfs::VfsOps::write_all(f.d.kernel().vfs().as_ref(), std::path::Path::new(own), b"Keep the plot.").await.unwrap();
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
    let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
    assert!(note.content.contains(&format!("Instruction: {own}.")), "{}", note.content);
    assert!(!note.content.contains("continuation.md"), "{}", note.content);
    assert_eq!(*systems.lock(), [Some(s("Keep the plot."))], "the summary runs under the rc directory's instruction");
}

#[test]
fn rotate_compact_reads_the_rc_directorys_rotation_instruction() {
    crate::on_rc_thread(rotate_compact_reads_the_rc_directorys_rotation_instruction_body);
}

/// A summary that cannot be written refuses the rotation: the predecessor
/// stays live, and no context or document is left behind.
async fn rotate_compact_refuses_when_the_summary_fails_body() {
    // The fixture's character has no `distill` slot.
    let f = rotation_fixture().await;
    seed_story(&f, 4);
    let before = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
    let docs = f.d.block_store().list_ids().len();
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(!rotated.is_ok(), "{}", rotated.message());
    assert!(rotated.message().contains("stays live"), "{}", rotated.message());
    assert_eq!(f.d.kernel_db().lock().list_all_contexts().unwrap().len(), before);
    assert_eq!(f.d.block_store().list_ids().len(), docs, "no successor document");
    let seat = f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap();
    assert!(seat.archived_at.is_none() && seat.label.as_deref() == Some("banto"));
}

#[test]
fn rotate_compact_refuses_when_the_summary_fails() {
    crate::on_rc_thread(rotate_compact_refuses_when_the_summary_fails_body);
}

/// An unusable rotation.md is an error, not a fall back to
/// continuation.md.
async fn rotate_compact_refuses_an_empty_rotation_instruction_body() {
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 4);
    recording_mock(&f).await;
    crate::vfs::VfsOps::write_all(f.d.kernel().vfs().as_ref(), std::path::Path::new("/config/rc/actor/rotation.md"), b"  \n").await.unwrap();
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(!rotated.is_ok() && rotated.message().contains("rotation.md is empty"), "{}", rotated.message());
}

#[test]
fn rotate_compact_refuses_an_empty_rotation_instruction() {
    crate::on_rc_thread(rotate_compact_refuses_an_empty_rotation_instruction_body);
}

/// A second compact rotation carries the first one's summary forward: the
/// summary block is no turn, so it is summarized again, not dropped, even
/// when `--keep` covers every turn after it.
async fn a_second_compact_rotation_keeps_the_first_summary_body() {
    use kaijutsu_types::{BlockKind, DriftKind, Role};
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 5);
    let sent = recording_mock(&f).await;
    let first = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("2")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(first.is_ok(), "{}", first.message());
    let middle = successor_of(&first);
    let second = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("4")],
        &rotation_caller(middle, f.banto),
    ).await;
    assert!(second.is_ok(), "{}", second.message());
    let blocks = f.d.block_store().block_snapshots(successor_of(&second)).unwrap();
    let head = blocks.first().unwrap();
    assert_eq!((head.kind, head.drift_kind), (BlockKind::Drift, Some(DriftKind::Distill)), "a summary still comes first");
    let text: Vec<&str> = blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && matches!(b.role, Role::User | Role::Model))
        .map(|b| b.content.as_str()).collect();
    assert_eq!(text, ["U3", "M3", "U4", "M4"]);
    let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
    assert!(note.content.contains("its last 2 turns"), "the summary is not counted as a turn: {}", note.content);
    let sent = sent.lock();
    assert_eq!(sent.len(), 2, "the second rotation summarizes the first summary");
    assert!(serde_json::to_string(&sent[1]).unwrap().contains("THE SUMMARY"));
}

#[test]
fn a_second_compact_rotation_keeps_the_first_summary() {
    crate::on_rc_thread(a_second_compact_rotation_keeps_the_first_summary_body);
}

/// A file block in the carried turns stays behind, and the note counts it
/// and names its path.
async fn rotate_compact_names_a_file_block_it_leaves_behind_body() {
    use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, Role};
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 3);
    let store = f.d.block_store();
    let mut file = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 900), None, Role::Model, "FILE BODY");
    file.kind = BlockKind::File;
    file.file_path = Some(s("notes/lane.md"));
    let after = store.last_block_id(f.seat);
    store.insert_from_snapshot_as(f.seat, file, after.as_ref(), Some(f.banto)).unwrap();
    recording_mock(&f).await;
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
    assert!(!blocks.iter().any(|b| b.content == "FILE BODY"), "the file's content stays behind");
    let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
    assert!(note.content.contains("1 file"), "{}", note.content);
    assert!(note.content.contains("notes/lane.md"), "{}", note.content);
}

#[test]
fn rotate_compact_names_a_file_block_it_leaves_behind() {
    crate::on_rc_thread(rotate_compact_names_a_file_block_it_leaves_behind_body);
}

/// The summary is the performer's, as a compact fork's is, even when the
/// lineage root rotates the context.
async fn a_compact_rotation_summary_carries_the_performer_body() {
    use kaijutsu_types::DriftKind;
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 4);
    recording_mock(&f).await;
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("banto"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.root, f.ann),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
    let summary = blocks.iter().find(|b| b.drift_kind == Some(DriftKind::Distill)).unwrap();
    assert_eq!(summary.author(), f.banto, "the summary carries the performer, not the requester");
}

#[test]
fn a_compact_rotation_summary_carries_the_performer() {
    crate::on_rc_thread(a_compact_rotation_summary_carries_the_performer_body);
}

/// A summary that could read only the newest of the earlier turns says
/// so in the note.
async fn rotate_compact_says_when_the_summary_read_only_part_body() {
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 6);
    f.d.kernel_db().lock().set_context_env(f.seat, "KJ_DISTILL_INPUT_BYTES", "1800").unwrap();
    let sent = recording_mock(&f).await;
    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let prompt = serde_json::to_string(&sent.lock()[0]).unwrap();
    assert!(!prompt.contains("\"U0\"") && !prompt.contains("U0\\n"), "the bound left the oldest turn out: {prompt}");
    let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
    let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
    assert!(note.content.contains("oldest") && note.content.contains("KJ_DISTILL_INPUT_BYTES"), "{}", note.content);
}

#[test]
fn rotate_compact_says_when_the_summary_read_only_part() {
    crate::on_rc_thread(rotate_compact_says_when_the_summary_read_only_part_body);
}

/// Only the performer rotating itself or the lineage root may rotate;
/// a refusal creates nothing. An archived context cannot be rotated.
async fn rotate_authority_and_liveness_body() {
    let f = rotation_fixture().await;
    let count = || f.d.kernel_db().lock().list_documents().unwrap().len();
    let before = count();
    let refused = f.d.dispatch(&[s("context"), s("rotate"), s("banto")], &rotation_caller(f.root, f.coder)).await;
    assert!(!refused.is_ok(), "coder neither plays the seat nor roots it");
    assert!(refused.message().contains("lineage root"), "{}", refused.message());
    assert_eq!(count(), before, "a refusal creates nothing");
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_none());

    let by_root = f.d.dispatch(&[s("context"), s("rotate"), s("banto")], &rotation_caller(f.root, f.ann)).await;
    assert!(by_root.is_ok(), "the lineage root may rotate: {}", by_root.message());

    // The rotation archived the old seat, so rotating it again refuses.
    let archived = f.d.dispatch(&[s("context"), s("rotate"), f.seat.to_hex()], &rotation_caller(f.root, f.ann)).await;
    assert!(!archived.is_ok() && archived.message().contains("archived"), "{}", archived.message());
}

/// Rotation archives the predecessor through its `archive` lifecycle.
async fn rotate_runs_the_predecessor_s_archive_lifecycle_body() {
    let f = rotation_fixture().await;
    install_archive_script(&f.d, f.seat, "true").await;
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    assert!(archive_lifecycle_ran(&f.d, f.seat), "the predecessor's archive lifecycle ran");
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());
}

/// A root context rotates too: a parentless successor, and the root
/// character's console is the successor.
async fn rotate_a_root_context_body() {
    let f = rotation_fixture().await;
    let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("ann")], &rotation_caller(f.root, f.ann)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let db = f.d.kernel_db().lock();
    let successor = db.get_character(f.ann).unwrap().unwrap().root_ctx.unwrap();
    assert_ne!(successor, f.root);
    let row = db.get_context(successor).unwrap().unwrap();
    assert_eq!((row.forked_from, row.label.as_deref(), row.performer), (None, Some("ann"), Some(f.ann)));
    assert!(db.get_context(f.root).unwrap().unwrap().is_archived(), "the old root context is archived");
    assert_eq!(db.supervisor_of(f.root).unwrap(), Some(successor), "the archived root answers to its successor");
}

/// A successor with no loadout does not take over: the predecessor keeps
/// its label and seat and stays live, the successor is archived, and the
/// error names the successor.
async fn rotate_without_a_successor_loadout_leaves_the_predecessor_live_body() {
    let f = rotation_fixture_persisting_bindings(false).await;
    let refused = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(!refused.is_ok() && refused.message().contains("no loadout"), "{}", refused.message());
    let successor = the_one_successor(&f);
    assert!(refused.message().contains(&format!("archived the successor {successor}")), "{}", refused.message());
    let db = f.d.kernel_db().lock();
    let seat = db.get_context(f.seat).unwrap().unwrap();
    assert!(seat.archived_at.is_none() && seat.promoted_at.is_some());
    assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
    assert!(db.get_context(successor).unwrap().unwrap().is_archived(), "the successor is archived");
}

/// A binding step that grants tools but loads none (a live
/// `S10-binding.kai` that predates `kj tool load`, or a failed load line).
const BIND_WITHOUT_LOADS: &str = "kj binding allow \"builtin.tool_search\"\n";

/// A rotation fixture whose kernel runs the builtin servers, so bound tools resolve.
async fn rotation_fixture_with_builtins() -> RotationFixture {
    let f = rotation_fixture().await;
    f.d.kernel()
        .register_builtin_mcp_servers(f.d.block_store().clone(), f.d.kernel().file_cache().clone(), None, f.d.kernel_db().clone())
        .await
        .expect("register builtin mcp servers");
    f
}

/// A successor bound to tools with none loaded would refuse every turn, so
/// rotation does not take over: the predecessor stays live.
async fn rotate_refuses_a_successor_bound_with_nothing_loaded_body() {
    let f = rotation_fixture_with_builtins().await;
    install_rc_script_file(&f.d, "/config/rc/actor/create/S10-binding.kai", BIND_WITHOUT_LOADS).await;
    let refused = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(!refused.is_ok(), "{}", refused.message());
    assert!(refused.message().contains("none loaded") && refused.message().contains("stays live"), "{}", refused.message());
    let seat = f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap();
    assert!(seat.archived_at.is_none(), "the predecessor stays live");
}

#[test]
fn rotate_refuses_a_successor_bound_with_nothing_loaded() {
    crate::on_rc_thread(rotate_refuses_a_successor_bound_with_nothing_loaded_body);
}

/// Create keeps the context but says it is bound to tools with none
/// loaded, and how to load them.
async fn create_warns_when_the_binding_loaded_nothing_body() {
    let f = rotation_fixture_with_builtins().await;
    install_rc_script_file(&f.d, "/config/rc/actor/create/S10-binding.kai", BIND_WITHOUT_LOADS).await;
    let result = f.d.dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("fresh")], &rotation_caller(f.seat, f.banto)).await;
    assert!(result.is_ok(), "create still succeeds: {}", result.message());
    let msg = result.message();
    assert!(msg.contains("WARNING") && msg.contains("none loaded") && msg.contains("kj tool load"), "{msg}");
}

#[test]
fn create_warns_when_the_binding_loaded_nothing() {
    crate::on_rc_thread(create_warns_when_the_binding_loaded_nothing_body);
}

/// The shipped create lifecycle loads its tools, so neither verb complains.
async fn create_with_the_shipped_loads_does_not_warn_body() {
    let f = rotation_fixture_with_builtins().await;
    f.d.kernel_db().lock().set_character_rc_dir(f.banto, Some("banto")).unwrap();
    let result = f.d.dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("fresh")], &rotation_caller(f.seat, f.banto)).await;
    assert!(result.is_ok() && !result.message().contains("WARNING"), "{}", result.message());
}

#[test]
fn create_with_the_shipped_loads_does_not_warn() {
    crate::on_rc_thread(create_with_the_shipped_loads_does_not_warn_body);
}

#[tokio::test]
async fn cancelled_rotation_archives_successor_without_replacing_predecessor() {
    let f = rotation_fixture().await;
    let caller = rotation_caller(f.seat, f.banto);
    caller.cancel.cancel();

    let result = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;

    assert!(!result.is_ok(), "cancelled rotation must report partial completion");
    assert!(result.message().contains("owner cancelled"), "{}", result.message());
    assert!(result.message().contains("stays live"), "{}", result.message());
    let db = f.d.kernel_db().lock();
    let predecessor = db.get_context(f.seat).unwrap().unwrap();
    assert!(predecessor.archived_at.is_none(), "the predecessor remains live");
    assert_eq!(db.resolve_context("banto").unwrap(), f.seat, "the predecessor keeps its label");
    drop(db);
    let successor = the_one_successor(&f);
    assert!(
        f.d.kernel_db().lock().get_context(successor).unwrap().unwrap().is_archived(),
        "the successor row stays for diagnosis, archived"
    );
}

#[tokio::test]
async fn rc_admission_fault_rotation_leaves_predecessor_live() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let f = rotation_fixture().await;
    let caller = rotation_caller(f.seat, f.banto);
    f.d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
        AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
        _ => Authorization::Allow,
    })).unwrap();
    let result = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;
    f.d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

    assert!(!result.is_ok(), "rc admission fault must report a partial rotation");
    assert!(result.message().contains("stays live"), "{}", result.message());
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(f.seat).unwrap().unwrap().archived_at.is_none());
    assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
}

/// A root console's rotation that fails before the commit archives its
/// successor: that row has no supervisor and no `root_ctx` naming it, so a
/// live one could never be promoted or moved. The console stays.
#[tokio::test]
async fn rc_admission_fault_in_a_root_rotation_archives_the_successor() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let f = rotation_fixture().await;
    let caller = rotation_caller(f.root, f.ann);
    f.d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
        AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
        _ => Authorization::Allow,
    })).unwrap();
    let result = f.d.dispatch(&[s("context"), s("rotate"), s("ann")], &caller).await;
    f.d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

    assert!(!result.is_ok(), "{}", result.message());
    assert!(result.message().contains("archived the successor") && result.message().contains("stays live"), "{}", result.message());
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(f.root).unwrap().unwrap().archived_at.is_none(), "the console stays live");
    assert_eq!(db.root_console(f.ann).unwrap(), Some(f.root));
    let strays: Vec<_> = db
        .list_all_contexts()
        .unwrap()
        .into_iter()
        .filter(|row| row.performer == Some(f.ann) && row.context_id != f.root)
        .collect();
    assert_eq!(strays.len(), 1, "the successor row exists for diagnosis");
    assert!(strays[0].archived_at.is_some(), "and it is archived, not live with no senpai");
}

/// A character's handoff log has no performer. Rotating it points
/// `characters.handoff_ctx` at the successor and checks no loadout; its
/// character or a live root may do it, nobody else; any other context
/// with no performer refuses. A note to an archived log refuses.
async fn rotating_a_handoff_log_repoints_the_pointer_body() {
    let f = rotation_fixture().await;
    let noted = f.d.dispatch(&[s("handoff"), s("note"), s("first note")], &rotation_caller(f.root, f.banto)).await;
    assert!(noted.is_ok(), "{}", noted.message());
    let log = f.d.kernel_db().lock().get_character(f.banto).unwrap().unwrap().handoff_ctx.expect("the note minted the log");
    assert_eq!(f.d.kernel_db().lock().context_character(log).unwrap(), None, "a handoff log has no performer");

    let stranger = f.d.dispatch(&[s("context"), s("rotate"), log.to_hex()], &rotation_caller(f.root, f.coder)).await;
    assert!(!stranger.is_ok() && stranger.message().contains("handoff log"), "{}", stranger.message());
    let bare = register_context(&f.d, Some("bare-no-context-character"), None, f.ann);
    let refused = f.d.dispatch(&[s("context"), s("rotate"), bare.to_hex()], &rotation_caller(f.root, f.banto)).await;
    assert!(!refused.is_ok(), "{}", refused.message());
    assert!(refused.message().contains("has no performer") && refused.message().contains("handoff log"), "{}", refused.message());
    assert!(f.d.kernel_db().lock().get_context(bare).unwrap().unwrap().archived_at.is_none());

    let rotated = f.d.dispatch(&[s("context"), s("rotate"), log.to_hex()], &rotation_caller(f.root, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    {
        let db = f.d.kernel_db().lock();
        assert_eq!(db.get_character(f.banto).unwrap().unwrap().handoff_ctx, Some(successor), "the pointer moves to the successor");
        assert!(db.get_context(log).unwrap().unwrap().archived_at.is_some());
        assert_eq!(db.context_character(successor).unwrap(), None, "the successor has no performer either");
    }

    // A note to a log that is archived refuses.
    f.d.kernel_db().lock().archive_context(successor).unwrap();
    let late = f.d.dispatch(&[s("handoff"), s("note"), s("too late")], &rotation_caller(f.root, f.banto)).await;
    assert!(!late.is_ok() && late.message().contains("archived"), "{}", late.message());
}

#[test]
fn rotating_a_handoff_log_repoints_the_pointer() {
    crate::on_rc_thread(rotating_a_handoff_log_repoints_the_pointer_body);
}

#[test]
fn rotate_without_a_successor_loadout_leaves_the_predecessor_live() {
    crate::on_rc_thread(rotate_without_a_successor_loadout_leaves_the_predecessor_live_body);
}

/// The rotation's output ends with both full ids on one line, and the
/// successor's `info` names the predecessor by the same full id, saying
/// the rc scripts were not compared when the seat has no run record.
async fn rotate_prints_the_full_ids_and_info_names_the_predecessor_body() {
    let f = rotation_fixture().await;
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let successor = successor_of(&rotated);
    let msg = rotated.message();
    assert_eq!(msg.matches(&f.seat.to_hex()).count(), 1, "predecessor full id once: {msg}");
    assert_eq!(msg.matches(&successor.to_hex()).count(), 1, "successor full id once: {msg}");
    assert!(msg.contains("is now archived"), "{msg}");
    assert!(msg.contains(&format!("Successor: {}", successor.to_hex())), "{msg}");
    let info = f.d.dispatch(&[s("context"), s("info"), successor.to_hex()], &rotation_caller(successor, f.banto)).await;
    assert!(info.is_ok(), "{}", info.message());
    assert!(info.message().contains(&format!("(full {})", f.seat.to_hex())), "{}", info.message());
    assert!(info.message().contains("Rc changes since the predecessor: not compared (no run record)"), "{}", info.message());
}

#[test]
fn rotate_prints_the_full_ids_and_info_names_the_predecessor() {
    crate::on_rc_thread(rotate_prints_the_full_ids_and_info_names_the_predecessor_body);
}

#[test]
fn rotate_carries_the_seat_to_its_successor() {
    crate::on_rc_thread(rotate_carries_the_seat_to_its_successor_body);
}

/// Rotation reads the character's `model` and `distill` slots fresh; the
/// predecessor keeps what it was created with.
async fn rotate_picks_up_a_changed_character_model_body() {
    let f = rotation_fixture().await;
    {
        let db = f.d.kernel_db().lock();
        db.seed_test_slot_entries(f.banto, &[]).unwrap();
        let mock = db.get_backend_by_name("mock").unwrap().unwrap();
        db.set_character_model(&crate::kernel_db::CharacterModelRow {
            principal_id: f.banto, backend_id: mock.backend_id, model: s("mock-banto-model"), max_tokens: Some(512),
            temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        }).unwrap();
    }
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("{rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    let db = f.d.kernel_db().lock();
    assert_eq!(db.context_slot(f.seat, "model").unwrap().unwrap().model, "mock-banto", "the seat keeps its slots");
    assert_eq!(db.context_slot(successor, "model").unwrap().unwrap().model, "mock-banto-model");
    assert_eq!(db.context_slot(successor, "distill").unwrap().unwrap().model, "mock-banto-model");
}

#[test]
fn rotate_picks_up_a_changed_character_model() {
    crate::on_rc_thread(rotate_picks_up_a_changed_character_model_body);
}

#[test]
fn rotate_authority_and_liveness() {
    crate::on_rc_thread(rotate_authority_and_liveness_body);
}

/// An rc lifecycle rotates the context whose lifecycle it is, and no
/// other: a context's performer may rotate it, and a lifecycle has no
/// more power than its context. The beat's `rotate` rc runs as the
/// system principal, so this is the only way a clock rotates a seat.
#[test]
fn a_lifecycle_rotates_its_own_context_and_no_other() {
    crate::on_rc_thread(a_lifecycle_rotates_its_own_context_and_no_other_body);
}

async fn a_lifecycle_rotates_its_own_context_and_no_other_body() {
    let f = rotation_fixture().await;
    let system = PrincipalId::system();
    let lifecycle_of = |seat: ContextId| {
        let mut caller = rotation_caller(seat, system);
        caller.inv.rc_depth = 1;
        caller
    };

    // Another seat's lifecycle may not rotate banto.
    let stranger = register_context(&f.d, Some("stranger"), None, f.ann);
    let refused = f.d.dispatch(&[s("context"), s("rotate"), s("banto")], &lifecycle_of(stranger)).await;
    assert!(!refused.is_ok(), "a lifecycle may not rotate another context");
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_none());

    // Its own lifecycle may.
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &lifecycle_of(f.seat)).await;
    assert!(rotated.is_ok(), "a lifecycle rotates its own context: {}", rotated.message());
    assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());
}

/// Rotation hands the predecessor's beat attachments to the successor:
/// the successor inherits the persisted attachment row and receives a live
/// `BeatCommand::Attach` on the scheduler after the predecessor detaches,
/// and the archived predecessor's persisted attachment row is removed.
#[test]
fn rotation_copies_the_beat_attachment_to_the_successor() {
    crate::on_rc_thread(rotation_copies_the_beat_attachment_to_the_successor_body);
}

async fn rotation_copies_the_beat_attachment_to_the_successor_body() {
    for playing in [false, true] {
        check_rotation_attachment(playing).await;
    }
}

async fn check_rotation_attachment(playing: bool) {
    use crate::hyoushigi::{BeatCommand, BeatRequest, Cadence};
    use crate::kernel_db::{PersistedAttachment, PersistedTrack};

    let f = rotation_fixture().await;
    let (tx, mut ingress) = crate::hyoushigi::BeatIngress::with_capacity(64);
    assert!(f.d.kernel().set_beat_ingress(tx), "test owns the ingress");
    let (cmd_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
    tokio::spawn(async move {
        while let Some(req) = ingress.recv().await {
            match req {
                BeatRequest::Command { command, reply } => {
                    let _ = cmd_tx.send(command);
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(None));
                    }
                }
                BeatRequest::Snapshot { reply } => {
                    let _ = reply.send(Vec::new());
                }
                BeatRequest::CommitCapture { reply, .. } => {
                    let _ = reply.send(Err("beat stub: no tracks".into()));
                }
                BeatRequest::ClockEstimate { .. } => {}
            }
        }
    });

    {
        let db = f.d.kernel_db().lock();
        db.upsert_track(&PersistedTrack {
            track_id: s("kaiten"), period_ms: 1000, beats_per_phrase: 32,
            playhead_tick: None, playing, score_context_id: None, clock_kind: s("system"),
        }).unwrap();
        db.upsert_attachment(&PersistedAttachment {
            track_id: s("kaiten"), context_id: f.seat, wakeup_every: 3600,
            rotate_every_phrases: Some(2700), ooda_armed: true,
        }).unwrap();
    }
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    {
        let db = f.d.kernel_db().lock();
        let copied = db.list_attachments_for_context(successor).unwrap();
        assert_eq!(copied.len(), 1, "the successor joins the predecessor's track: {copied:?}");
        assert_eq!(copied[0].track_id, "kaiten");
        assert_eq!(copied[0].wakeup_every, 3600);
        assert_eq!(copied[0].rotate_every_phrases, Some(2700));
        assert!(copied[0].ooda_armed);
        assert_eq!(
            db.list_attachments_for_context(f.seat).unwrap().len(),
            0,
            "the archived predecessor drops its persisted attachment row"
        );
    }

    // The snapshot reply fences the preceding commands, including any Play.
    f.d.kernel().request_track_snapshot().unwrap().await.unwrap();
    let mut cmds = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        cmds.push(cmd);
    }
    let detach_idx = cmds.iter().rposition(|c| matches!(
        c,
        BeatCommand::Detach { track, context_id }
            if track.as_str() == "kaiten" && *context_id == f.seat
    ));
    let attach_idx = cmds.iter().position(|c| matches!(
        c,
        BeatCommand::Attach { track, context_id, .. }
            if track.as_str() == "kaiten" && *context_id == successor
    ));
    assert!(
        detach_idx.is_some() && attach_idx.is_some() && detach_idx.unwrap() < attach_idx.unwrap(),
        "expected Detach(kaiten, predecessor) before Attach(kaiten, successor), got: {cmds:?}"
    );
    let plays: Vec<_> = cmds.iter().enumerate().filter_map(|(i, cmd)| match cmd {
        BeatCommand::Play(track) => Some((i, track.as_str())),
        _ => None,
    }).collect();
    if playing {
        assert!(matches!(plays.as_slice(), [(i, "kaiten")] if *i > attach_idx.unwrap()),
            "a playing track resumes once after the successor attaches: {cmds:?}");
    } else {
        assert!(plays.is_empty(), "rotation must not start a stopped track: {cmds:?}");
    }
    let BeatCommand::Attach { attachment, policy, .. } = &cmds[attach_idx.unwrap()] else {
        unreachable!()
    };
    assert_eq!(attachment.wakeup, Cadence::new(3600));
    assert_eq!(attachment.rotate, Some(Cadence::new(2700)));
    assert!(attachment.ooda_armed);
    assert_eq!(policy.period, std::time::Duration::from_millis(1000));
    assert_eq!(policy.beats_per_phrase, 32);
}

/// Own the kernel's beat ingress with a stub that forwards each command.
/// With `answer` false it keeps every reply open and answers none, as a
/// stuck scheduler would.
fn wire_beat_stub(f: &RotationFixture, answer: bool) -> tokio::sync::mpsc::UnboundedReceiver<crate::hyoushigi::BeatCommand> {
    use crate::hyoushigi::{BeatCommand, BeatRequest};
    let (tx, mut ingress) = crate::hyoushigi::BeatIngress::with_capacity(64);
    assert!(f.d.kernel().set_beat_ingress(tx), "test owns the ingress");
    let (cmd_tx, rx) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
    tokio::spawn(async move {
        let mut unanswered = Vec::new();
        while let Some(req) = ingress.recv().await {
            if let BeatRequest::Command { command, reply } = req {
                let _ = cmd_tx.send(command);
                match reply {
                    Some(reply) if answer => { let _ = reply.send(Ok(None)); }
                    Some(reply) => unanswered.push(reply),
                    None => {}
                }
            }
        }
    });
    rx
}

/// Put the fixture's seat on track `kaiten`.
fn seat_on_kaiten(f: &RotationFixture) {
    use crate::kernel_db::{PersistedAttachment, PersistedTrack};
    let db = f.d.kernel_db().lock();
    db.upsert_track(&PersistedTrack {
        track_id: s("kaiten"), period_ms: 1000, beats_per_phrase: 32,
        playhead_tick: None, playing: false, score_context_id: None, clock_kind: s("system"),
    }).unwrap();
    db.upsert_attachment(&PersistedAttachment {
        track_id: s("kaiten"), context_id: f.seat, wakeup_every: 3600,
        rotate_every_phrases: None, ooda_armed: true,
    }).unwrap();
}

/// Refuse every insert into `table` until [`allow_every_write`].
fn deny_inserts_into(f: &RotationFixture, table: &'static str) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    f.d.kernel_db().lock().conn_for_test_mut().authorizer(Some(move |auth: AuthContext<'_>| match auth.action {
        AuthAction::Insert { table_name } if table_name == table => Authorization::Deny,
        _ => Authorization::Allow,
    })).unwrap();
}

fn allow_every_write(f: &RotationFixture) {
    use rusqlite::hooks::{AuthContext, Authorization};
    f.d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
}

/// The beat commands the stub forwarded so far.
async fn forwarded(rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::hyoushigi::BeatCommand>) -> Vec<crate::hyoushigi::BeatCommand> {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let mut cmds = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        cmds.push(cmd);
    }
    cmds
}

/// The live contexts banto performs other than the seat.
fn live_strays(f: &RotationFixture) -> Vec<ContextId> {
    f.d.kernel_db().lock().list_all_contexts().unwrap().into_iter()
        .filter(|row| row.performer == Some(f.banto) && row.context_id != f.seat && !row.is_archived())
        .map(|row| row.context_id)
        .collect()
}

/// The successor of the fixture's seat a rotation inserted, live or not.
fn the_one_successor(f: &RotationFixture) -> ContextId {
    let rows: Vec<ContextId> = f.d.kernel_db().lock().list_all_contexts().unwrap().into_iter()
        .filter(|row| row.performer == Some(f.banto) && row.context_id != f.seat)
        .map(|row| row.context_id)
        .collect();
    assert_eq!(rows.len(), 1, "one successor row: {rows:?}");
    rows[0]
}

/// A rotation whose successor's create lifecycle fails after the
/// predecessor left its track puts the predecessor back on it, after
/// the detach, and archives the successor.
///
/// Falsified by an abandon that does not attach the predecessor again.
#[test]
fn a_rotation_that_fails_after_the_detach_attaches_the_predecessor_again() {
    crate::on_rc_thread(a_rotation_that_fails_after_the_detach_attaches_the_predecessor_again_body);
}

async fn a_rotation_that_fails_after_the_detach_attaches_the_predecessor_again_body() {
    use crate::hyoushigi::BeatCommand;
    let f = rotation_fixture().await;
    let mut rx = wire_beat_stub(&f, true);
    seat_on_kaiten(&f);
    deny_inserts_into(&f, "rc_runs");
    let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    allow_every_write(&f);
    assert!(!result.is_ok(), "{}", result.message());
    assert!(result.message().contains("archived the successor") && result.message().contains("stays live"), "{}", result.message());

    let cmds = forwarded(&mut rx).await;
    let seat_cmds: Vec<&BeatCommand> = cmds.iter().filter(|c| matches!(c,
        BeatCommand::Detach { context_id, .. } | BeatCommand::Attach { context_id, .. } if *context_id == f.seat
    )).collect();
    assert!(
        matches!(seat_cmds[..], [BeatCommand::Detach { .. }, BeatCommand::Attach { track, .. }] if track.as_str() == "kaiten"),
        "the predecessor leaves kaiten, then joins it again: {cmds:?}"
    );
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(f.seat).unwrap().unwrap().archived_at.is_none(), "the predecessor stays live");
    assert_eq!(db.list_attachments_for_context(f.seat).unwrap().len(), 1, "the predecessor keeps its attachment row");
}

/// A detach the scheduler never answers stops the rotation within the
/// detach timeout, and the abandon attaches the predecessor again.
#[test]
fn an_unanswered_detach_stops_the_rotation_and_attaches_the_predecessor_again() {
    crate::on_rc_thread(an_unanswered_detach_stops_the_rotation_and_attaches_the_predecessor_again_body);
}

async fn an_unanswered_detach_stops_the_rotation_and_attaches_the_predecessor_again_body() {
    use crate::hyoushigi::BeatCommand;
    let f = rotation_fixture().await;
    let mut rx = wire_beat_stub(&f, false);
    seat_on_kaiten(&f);
    let started = std::time::Instant::now();
    let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(started.elapsed() < super::ROTATION_DETACH_TIMEOUT * 4, "the rotation waited {:?}", started.elapsed());
    assert!(!result.is_ok() && result.message().contains("did not answer the detach"), "{}", result.message());
    assert!(result.message().contains("ran no lifecycle"), "{}", result.message());
    let cmds = forwarded(&mut rx).await;
    assert!(
        matches!(cmds.last(), Some(BeatCommand::Attach { context_id, .. }) if *context_id == f.seat),
        "the predecessor is attached again: {cmds:?}"
    );
    assert!(live_strays(&f).is_empty(), "no live successor is left");
}

/// The emitted help for `kj context rotate` says what the commit does to
/// actor: live ones follow the successor.
#[test]
fn rotate_help_says_live_actor_follow_the_successor() {
    crate::on_rc_thread(rotate_help_says_live_actor_follow_the_successor_body);
}

async fn rotate_help_says_live_actor_follow_the_successor_body() {
    let f = rotation_fixture().await;
    let help = f.d.dispatch(&[s("context"), s("rotate"), s("--help")], &rotation_caller(f.seat, f.banto)).await;
    assert!(help.is_ok(), "{}", help.message());
    let text = help.message().split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("live actors then answer to the successor"), "{text}");
    assert!(!text.contains("moves no context"), "{text}");
    assert!(text.contains("Deliver this brief to the successor as a system notification without copying the predecessor's conversation"), "{text}");
    assert!(!text.contains("predecessor prose tail"), "{text}");
}

/// The beat scheduler detaches a context at its rotate horizon, then runs
/// the `rotate` lifecycle. When the verb ends and the context is still
/// live with no rotation to settle, it goes back on its tracks; a
/// context the rotation archived does not.
///
/// Falsified by an `attach_after_rotate_verb` that attaches nothing.
#[test]
fn a_rotate_verb_that_ends_without_rotating_attaches_the_context_again() {
    crate::on_rc_thread(a_rotate_verb_that_ends_without_rotating_attaches_the_context_again_body);
}

async fn a_rotate_verb_that_ends_without_rotating_attaches_the_context_again_body() {
    use crate::hyoushigi::BeatCommand;
    let f = rotation_fixture().await;
    let mut rx = wire_beat_stub(&f, true);
    seat_on_kaiten(&f);
    // The rotation fails before it creates anything, so it never detaches
    // the predecessor itself: only the scheduler did.
    deny_inserts_into(&f, "context_rotations");
    let failed = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    allow_every_write(&f);
    assert!(!failed.is_ok(), "{}", failed.message());
    forwarded(&mut rx).await;

    f.d.attach_after_rotate_verb(f.seat);
    let cmds = forwarded(&mut rx).await;
    assert!(
        matches!(&cmds[..], [BeatCommand::Attach { track, context_id, .. }] if track.as_str() == "kaiten" && *context_id == f.seat),
        "the live context is attached to the track the scheduler took it from: {cmds:?}"
    );

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    forwarded(&mut rx).await;
    f.d.attach_after_rotate_verb(f.seat);
    let cmds = forwarded(&mut rx).await;
    assert!(cmds.is_empty(), "an archived predecessor stays off its tracks: {cmds:?}");
}

/// A scheduler that refuses one of the predecessor's detaches leaves it on
/// that track. The abandon attaches it again only to the tracks it left.
///
/// Falsified by an abandon that attaches every track its rows name.
#[test]
fn an_abandoned_rotation_attaches_the_predecessor_only_to_the_tracks_it_left() {
    crate::on_rc_thread(an_abandoned_rotation_attaches_the_predecessor_only_to_the_tracks_it_left_body);
}

async fn an_abandoned_rotation_attaches_the_predecessor_only_to_the_tracks_it_left_body() {
    use crate::hyoushigi::{BeatCommand, BeatRequest};
    use crate::kernel_db::{PersistedAttachment, PersistedTrack};
    let f = rotation_fixture().await;
    let (tx, mut ingress) = crate::hyoushigi::BeatIngress::with_capacity(64);
    assert!(f.d.kernel().set_beat_ingress(tx), "test owns the ingress");
    let (cmd_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
    tokio::spawn(async move {
        while let Some(req) = ingress.recv().await {
            if let BeatRequest::Command { command, reply } = req {
                let refused = matches!(&command, BeatCommand::Detach { track, .. } if track.as_str() == "bbb");
                let _ = cmd_tx.send(command);
                if let Some(reply) = reply {
                    let _ = reply.send(if refused { Err("busy".into()) } else { Ok(None) });
                }
            }
        }
    });
    {
        let db = f.d.kernel_db().lock();
        for track in ["aaa", "bbb"] {
            db.upsert_track(&PersistedTrack {
                track_id: s(track), period_ms: 1000, beats_per_phrase: 32,
                playhead_tick: None, playing: false, score_context_id: None, clock_kind: s("system"),
            }).unwrap();
            db.upsert_attachment(&PersistedAttachment {
                track_id: s(track), context_id: f.seat, wakeup_every: 3600,
                rotate_every_phrases: None, ooda_armed: true,
            }).unwrap();
        }
    }
    let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(!result.is_ok() && result.message().contains("refused to detach"), "{}", result.message());

    let cmds = forwarded(&mut rx).await;
    let tracks_of = |want_attach: bool| -> std::collections::BTreeSet<String> {
        cmds.iter().filter_map(|c| match c {
            BeatCommand::Attach { track, context_id, .. } if want_attach && *context_id == f.seat => Some(track.as_str().to_string()),
            BeatCommand::Detach { track, context_id } if !want_attach && *context_id == f.seat && track.as_str() != "bbb" => Some(track.as_str().to_string()),
            _ => None,
        }).collect()
    };
    assert_eq!(tracks_of(true), tracks_of(false), "the predecessor returns to the tracks the scheduler took it from, not to bbb: {cmds:?}");
}

/// A deferred rotation whose turn ends without settling it leaves its
/// record. The next rotation of that context abandons the old one, so the
/// old successor does not stay live beside the new one.
///
/// Falsified by a rotation start that leaves the old record in place.
#[test]
fn a_rotation_abandons_the_unsettled_rotation_before_it() {
    crate::on_rc_thread(a_rotation_abandons_the_unsettled_rotation_before_it_body);
}

async fn a_rotation_abandons_the_unsettled_rotation_before_it_body() {
    let f = rotation_fixture().await;
    let lease = f.d.kernel().turns().begin(f.seat);
    f.d.kernel().turns().open_ingress(f.seat, lease.id(), lease.interrupt());
    let deferred = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(deferred.is_ok() && deferred.message().contains("under way"), "{}", deferred.message());
    let first = the_one_successor(&f);
    f.d.kernel().turns().close_ingress(f.seat, lease.id());
    drop(lease);
    assert_eq!(f.d.kernel_db().lock().unfinished_rotations().unwrap(), vec![(f.seat, first)]);

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(first).unwrap().unwrap().is_archived(), "the unsettled rotation's successor is archived");
    assert!(db.unfinished_rotations().unwrap().is_empty(), "no record of a rotation is left");
    drop(db);
    let log = f.d.block_store().block_snapshots(f.seat).unwrap();
    let notice = log.iter().find(|b| b.content.contains("was never settled")).expect("the predecessor's log says the earlier rotation was abandoned");
    assert_receipt(&log, notice);
}

/// A deferred rotation whose turn ends without settling it is abandoned by
/// the kernel as the lease drops, not at the context's next rotation or the
/// kernel's next start: the successor is archived and the predecessor stays
/// live with a notice in its log.
///
/// Falsified by a lease whose drop only logs.
#[test]
fn a_turn_that_ends_unsettled_has_its_rotation_abandoned_by_the_kernel() {
    crate::on_rc_thread(a_turn_that_ends_unsettled_has_its_rotation_abandoned_by_the_kernel_body);
}

async fn a_turn_that_ends_unsettled_has_its_rotation_abandoned_by_the_kernel_body() {
    let f = rotation_fixture().await;
    let lease = f.d.kernel().turns().begin(f.seat);
    f.d.kernel().turns().open_ingress(f.seat, lease.id(), lease.interrupt());
    let deferred = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(deferred.is_ok() && deferred.message().contains("under way"), "{}", deferred.message());
    let successor = the_one_successor(&f);
    f.d.kernel().turns().close_ingress(f.seat, lease.id());
    drop(lease);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !f.d.kernel_db().lock().get_context(successor).unwrap().unwrap().is_archived()
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(successor).unwrap().unwrap().is_archived(), "the kernel archives the unsettled successor");
    assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived(), "the predecessor stays live");
    assert!(db.unfinished_rotations().unwrap().is_empty(), "no record of the rotation is left");
    drop(db);
    let log = f.d.block_store().block_snapshots(f.seat).unwrap();
    assert!(log.iter().any(|b| b.content.contains("was never settled")), "the predecessor's log says so");
}

/// A rename during the signoff moves with the commit: the label the
/// successor ends with, in the database and in the live router, is the
/// predecessor's label at the commit, not the one captured when the rotation
/// began.
///
/// Falsified by a settlement that renames the router's entry to the captured label.
#[test]
fn a_rename_during_the_signoff_is_the_label_the_successor_takes() {
    crate::on_rc_thread(a_rename_during_the_signoff_is_the_label_the_successor_takes_body);
}

async fn a_rename_during_the_signoff_is_the_label_the_successor_takes_body() {
    let f = rotation_fixture().await;
    let lease = f.d.kernel().turns().begin(f.seat);
    f.d.kernel().turns().open_ingress(f.seat, lease.id(), lease.interrupt());
    let caller = rotation_caller(f.seat, f.banto);
    let deferred = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;
    assert!(deferred.is_ok() && deferred.message().contains("under way"), "{}", deferred.message());
    let successor = the_one_successor(&f);
    let renamed = f.d.dispatch(&[s("context"), s("rename"), s("newname")], &caller).await;
    assert!(renamed.is_ok(), "{}", renamed.message());

    let (rotation, _settling) = lease.take_rotation().expect("the turn owns the rotation");
    f.d.settle_rotation(rotation).await.expect("the rotation settles");

    assert_eq!(f.d.kernel_db().lock().get_context(successor).unwrap().unwrap().label.as_deref(), Some("newname"));
    let router = f.d.drift_router().read();
    assert_eq!(router.get(successor).expect("registered").label.as_deref(), Some("newname"), "the router follows the row");
    assert_eq!(router.resolve_context("newname").unwrap(), successor);
}

/// A rotation that stops before its commit leaves no live successor:
/// the successor is archived with its blocks, its copied watches go
/// inert, its copied attachment row is deleted, and nothing records the
/// rotation as unfinished.
///
/// Falsified by an abandon that leaves the successor live.
#[test]
fn a_rotation_that_stops_before_its_commit_leaves_no_live_successor() {
    crate::on_rc_thread(a_rotation_that_stops_before_its_commit_leaves_no_live_successor_body);
}

async fn a_rotation_that_stops_before_its_commit_leaves_no_live_successor_body() {
    let f = rotation_fixture().await;
    seat_on_kaiten(&f);
    {
        let db = f.d.kernel_db().lock();
        db.add_path_watch(f.seat, "/w/a", "/h/a", f.banto).unwrap();
    }
    deny_inserts_into(&f, "rc_runs");
    let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    allow_every_write(&f);
    assert!(!result.is_ok(), "{}", result.message());
    assert!(live_strays(&f).is_empty(), "the successor is not left live: {}", result.message());
    let successor = the_one_successor(&f);
    let db = f.d.kernel_db().lock();
    db.record_path_event("/h/a", true, 5_000, true).unwrap();
    assert!(db.pending_watches(successor).unwrap().is_empty(), "the successor's copied watch is inert");
    assert!(db.list_attachments_for_context(successor).unwrap().is_empty(), "the successor's copied attachment row is gone");
    assert!(db.unfinished_rotations().unwrap().is_empty(), "the abandon deletes the rotation's record");
    assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
}

/// A `--migrate` rotation whose rows cannot be written deletes the
/// conversation it copied, so no document is left that no context owns.
///
/// Falsified by returning from the failed insert without the delete.
#[test]
fn a_migrate_rotation_whose_rows_fail_leaves_no_document() {
    crate::on_rc_thread(a_migrate_rotation_whose_rows_fail_leaves_no_document_body);
}

async fn a_migrate_rotation_whose_rows_fail_leaves_no_document_body() {
    let f = rotation_fixture().await;
    seed_story(&f, 2);
    let docs = f.d.kernel_db().lock().list_documents().unwrap().len();
    let resident = f.d.block_store().list_ids().len();
    deny_inserts_into(&f, "context_rotations");
    let result = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
    allow_every_write(&f);
    assert!(!result.is_ok() && result.message().contains("stays live"), "{}", result.message());
    assert!(result.message().contains("deleted the copied conversation"), "{}", result.message());
    assert_eq!(f.d.kernel_db().lock().list_documents().unwrap().len(), docs, "no stored document is left");
    assert_eq!(f.d.block_store().list_ids().len(), resident, "no resident document is left");
}

/// A rotation the kernel stopped in the middle of is recorded, and the
/// kernel's start abandons it: the successor is archived, and the
/// predecessor stays live with a notice in its log.
///
/// Falsified by a start that does not read `context_rotations`.
#[test]
fn the_kernel_start_abandons_a_rotation_that_never_committed() {
    crate::on_rc_thread(the_kernel_start_abandons_a_rotation_that_never_committed_body);
}

async fn the_kernel_start_abandons_a_rotation_that_never_committed_body() {
    let f = rotation_fixture().await;
    let successor = register_context(&f.d, None, Some(f.root), f.ann);
    {
        let db = f.d.kernel_db().lock();
        db.update_performer(successor, Some(f.banto)).unwrap();
        db.record_rotation_start(f.seat, successor).unwrap();
    }
    f.d.ensure_root_contexts(PrincipalId::system()).await.unwrap();
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(successor).unwrap().unwrap().is_archived(), "the start archives the successor");
    assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived(), "the predecessor stays live");
    assert!(db.unfinished_rotations().unwrap().is_empty());
    drop(db);
    let notice = f.d.block_store().block_snapshots(f.seat).unwrap().pop().unwrap();
    assert!(notice.content.contains("did not finish") && notice.content.contains(&successor.to_string()), "{}", notice.content);
}

/// Rotation carries the control list to the successor, in order, with
/// layers, and the predecessor keeps its own.
///
/// Falsified by a rotation that does not copy the list.
#[test]
fn rotation_copies_the_control_list_to_the_successor() {
    crate::on_rc_thread(rotation_copies_the_control_list_to_the_successor_body);
}

async fn rotation_copies_the_control_list_to_the_successor_body() {
    use nagaya_api::control::{Control, ControlOp};
    let f = rotation_fixture().await;
    let vector = |c: char| nagaya_api::ContentId::parse(format!("blake3:{}", c.to_string().repeat(64))).unwrap();
    let items = vec![
        Control { vector: vector('a'), op: ControlOp::Ablate, strength: 1.0, layers: Some([(12, 1.0), (3, 0.5)].into()) },
        Control { vector: vector('b'), op: ControlOp::Add, strength: -2.0, layers: None },
    ];
    {
        let db = f.d.kernel_db().lock();
        for item in &items {
            db.add_context_control(f.seat, item).unwrap();
        }
    }
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    let db = f.d.kernel_db().lock();
    assert_eq!(db.list_context_controls(successor).unwrap(), items);
    assert_eq!(db.list_context_controls(f.seat).unwrap(), items);
}

/// Rotation gives the successor a fresh copy of each watch: the same
/// target, no waiting changes. The predecessor's rows are archived with
/// it, so a change after the rotation reaches only the successor.
#[test]
fn rotation_restarts_watches_on_the_successor() {
    crate::on_rc_thread(rotation_restarts_watches_on_the_successor_body);
}

async fn rotation_restarts_watches_on_the_successor_body() {
    let f = rotation_fixture().await;
    {
        let db = f.d.kernel_db().lock();
        db.add_path_watch(f.seat, "/w/a", "/h/a", f.banto).unwrap();
        db.record_path_event("/h/a", true, 1, true).unwrap();
    }
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    let db = f.d.kernel_db().lock();
    let copied = db.list_watches(successor).unwrap();
    assert_eq!(copied.len(), 1, "the successor watches what the predecessor did");
    assert_eq!((copied[0].target.as_str(), copied[0].changes), ("/w/a", 0), "with a fresh status");
    db.record_path_event("/h/a", true, 5_000, true).unwrap();
    assert_eq!(db.pending_watches(successor).unwrap().len(), 1);
    assert_eq!(db.list_watches(f.seat).unwrap()[0].changes, 1, "the archived predecessor's watch is inert");
}

/// The successor keeps the predecessor's supervisor and inherits all live
/// actor. Archived actor stay pointing at the archived predecessor and are
/// not listed by `list_actors`.
async fn rotate_keeps_the_supervisor_and_reparents_live_actor_body() {
    let f = rotation_fixture().await;
    let lane = register_context(&f.d, Some("seat-lane"), Some(f.seat), f.ann);
    let old_lane = register_context(&f.d, Some("seat-old-lane"), Some(f.seat), f.ann);
    {
        let db = f.d.kernel_db().lock();
        db.update_performer(lane, Some(f.coder)).unwrap();
        db.update_performer(old_lane, Some(f.coder)).unwrap();
        db.archive_context(old_lane).unwrap();
    }
    let supervisor = |ctx: ContextId| f.d.kernel_db().lock().supervisor_of(ctx).unwrap();
    let seat_supervisor = supervisor(f.seat);
    assert_eq!(supervisor(lane), Some(f.seat));

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    assert_eq!(supervisor(successor), seat_supervisor, "the successor answers to the predecessor's senpai");
    assert_eq!(supervisor(lane), Some(successor), "live kohai follow the rotated senpai");
    assert_eq!(supervisor(old_lane), Some(f.seat), "archived kohai stay on the archived predecessor");
    let db = f.d.kernel_db().lock();
    assert_eq!(
        db.list_actors(successor).unwrap().into_iter().map(|row| row.context_id).collect::<Vec<_>>(),
        vec![lane],
        "the successor inherits live kohai"
    );
    assert!(db.list_actors(f.seat).unwrap().is_empty(), "the archived predecessor has no live kohai left");
    assert_eq!(
        db.route_review(crate::kernel_db::ReviewQuery::ask(lane, f.coder)).unwrap().reviewer(),
        f.banto,
        "and their asks reach the same character through the successor"
    );
}

/// A rotated root console has no supervisor, becomes the root character's
/// console at the commit, and reparents live seats under the old console
/// to the successor.
async fn rotate_a_root_moves_its_console_and_reparents_live_actor_body() {
    let f = rotation_fixture().await;
    let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("ann")], &rotation_caller(f.root, f.ann)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let db = f.d.kernel_db().lock();
    let successor = db.get_character(f.ann).unwrap().unwrap().root_ctx.unwrap();
    assert_ne!(successor, f.root);
    assert_eq!(db.root_console(f.ann).unwrap(), Some(successor));
    assert_eq!(db.supervisor_of(successor).unwrap(), None);
    assert_eq!(db.supervisor_of(f.seat).unwrap(), Some(successor), "live seats follow the rotated root console");
    assert_eq!(
        db.list_actors(successor).unwrap().into_iter().map(|row| row.context_id).collect::<Vec<_>>(),
        vec![f.seat],
        "the rotated root console inherits its live seats"
    );
    assert!(db.list_actors(f.root).unwrap().is_empty(), "the archived console has no live seats left");
    assert_eq!(db.lineage_root(f.seat).unwrap(), f.ann);
}

#[test]
fn rotate_keeps_the_supervisor_and_reparents_live_actor() {
    crate::on_rc_thread(rotate_keeps_the_supervisor_and_reparents_live_actor_body);
}

#[test]
fn rotate_a_root_moves_its_console_and_reparents_live_actor() {
    crate::on_rc_thread(rotate_a_root_moves_its_console_and_reparents_live_actor_body);
}

#[test]
fn rotate_a_root_context() {
    crate::on_rc_thread(rotate_a_root_context_body);
}

#[test]
fn rotate_runs_the_predecessor_s_archive_lifecycle() {
    crate::on_rc_thread(rotate_runs_the_predecessor_s_archive_lifecycle_body);
}

/// Rotating a refused context sweeps its pending refusal ask to `abandoned`
/// and announces the change on `ledger_flows`, so live ledger subscribers
/// drop the ask immediately instead of leaving it stuck on screen.
#[test]
fn rotate_sweeps_pending_refusal_ask_and_announces_ledger_change() {
    crate::on_rc_thread(rotate_sweeps_pending_refusal_ask_and_announces_ledger_change_body);
}

async fn rotate_sweeps_pending_refusal_ask_and_announces_ledger_change_body() {
    let f = rotation_fixture().await;
    let turn = kaijutsu_types::TurnId::new();
    {
        let db = f.d.kernel_db().lock();
        db.begin_turn(&crate::TurnStart {
            turn_id: turn, context_id: f.seat, performer: f.banto,
            role: "model".into(), provider: "mock".into(), model: "mock-model".into(), started_at: 1_000,
        }).unwrap();
        db.finish_turn(turn, 2_000, "refused").unwrap();
    }
    let ask_id = f.d.kernel().open_refusal_ask(f.seat, turn).unwrap().expect("a refusal opens an ask");
    let mut changed = f.d.kernel().ledger_flows().subscribe("ledger.changed");
    while changed.try_recv().is_some() {}

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());

    let row = f.d.kernel_db().lock().get_approval(&ask_id).unwrap().unwrap();
    assert_eq!(row.status, crate::ApprovalStatus::Abandoned, "rotation sweeps the predecessor's refusal ask");
    tokio::time::timeout(std::time::Duration::from_secs(2), changed.recv())
        .await
        .expect("ledger watchers must hear that rotation swept the refusal ask")
        .unwrap();
}

/// A successor of a converted character is realized from its file with the
/// predecessor's revocations; the create scripts that run after cannot
/// restore what was taken, so rotating never launders a restriction.
/// Falsified by a successor that holds only what the scripts grant, or one
/// that gets `drift` back.
#[test]
fn a_successor_is_realized_from_the_file_and_keeps_the_revocations() {
    crate::on_rc_thread(a_successor_is_realized_from_the_file_and_keeps_the_revocations_body);
}

async fn a_successor_is_realized_from_the_file_and_keeps_the_revocations_body() {
    use crate::mcp::Capability;
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("banto")).unwrap();
    std::fs::write(
        root.path().join("banto").join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"builtin.tasks\", \"builtin.tool_search\", \"builtin.turn\", \"fork\", \"drift\", \"drive\", \"editor\", \"transport\"]\n",
    )
    .unwrap();
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));

    let revoked = f.d.dispatch(&[s("binding"), s("revoke"), s("drift")], &rotation_caller(f.seat, f.banto)).await;
    assert!(revoked.is_ok(), "{}", revoked.message());
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    let db = f.d.kernel_db().lock();
    let mut stored = db.get_context_binding(successor).unwrap().unwrap();
    stored.ceiling = None;
    assert!(stored.allows(&Capability::Transport), "realized from the file: no script grants transport");
    assert!(stored.allows(&Capability::Fork));
    assert!(!stored.allows(&Capability::Drift), "the predecessor's revocation survives the create scripts");
    assert!(!stored.allows(&Capability::Admin) && !stored.allows(&Capability::AllInstances));
    assert_eq!(db.binding_revocations(successor).unwrap(), vec![Capability::Drift]);
}

/// A refused rotation keeps the latch: deleting the unusable file afterwards
/// must not hand the character back to its rc grants.
/// Falsified by resolving the file inside the insert transaction.
#[test]
fn a_refused_rotation_leaves_the_character_converted() {
    crate::on_rc_thread(a_refused_rotation_leaves_the_character_converted_body);
}

async fn a_refused_rotation_leaves_the_character_converted_body() {
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("banto")).unwrap();
    let file = root.path().join("banto").join("authority.toml");
    std::fs::write(&file, "version = 1\n[client]\ngrants = [\"cc\"]\n").unwrap();
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));

    let refused = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(matches!(refused, KjResult::Err(_)) && refused.message().contains("native"), "{}", refused.message());
    std::fs::remove_file(&file).unwrap();
    let again = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(matches!(again, KjResult::Err(_)), "still converted: {}", again.message());
    assert!(again.message().contains("missing"), "{}", again.message());
}

/// A successor keeps the optional entries a person switched on for its
/// predecessor. Falsified by a rotation that realizes only `grants`.
#[test]
fn a_successor_keeps_the_predecessors_activations() {
    crate::on_rc_thread(a_successor_keeps_the_predecessors_activations_body);
}

async fn a_successor_keeps_the_predecessors_activations_body() {
    use crate::mcp::Capability;
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("banto")).unwrap();
    std::fs::write(
        root.path().join("banto").join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"builtin.tasks\", \"builtin.tool_search\", \"builtin.turn\", \"fork\", \"drift\"]\noptional = [\"exec\", \"transport\"]\n",
    )
    .unwrap();
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));
    f.d.kernel_db().lock().add_binding_activation(f.seat, "exec").unwrap();

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    let db = f.d.kernel_db().lock();
    let held = db.get_context_binding(successor).unwrap().unwrap();
    assert!(held.allows(&Capability::Exec), "the activation follows the rotation");
    assert!(!held.allows(&Capability::Transport), "an optional entry never switched on stays off");
    assert_eq!(db.binding_activations(successor).unwrap(), vec![Capability::Exec]);
}

/// A successor realizes the music authorities from its authority file, and a
/// predecessor's revocation of one survives the create scripts. Falsified by
/// a rotation that drops `listen`/`render` or launders the revocation.
#[test]
fn a_successor_carries_the_music_authorities_and_their_revocations() {
    crate::on_rc_thread(a_successor_carries_the_music_authorities_and_their_revocations_body);
}

async fn a_successor_carries_the_music_authorities_and_their_revocations_body() {
    use crate::mcp::Capability;
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("banto")).unwrap();
    std::fs::write(
        root.path().join("banto").join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"builtin.tasks\", \"builtin.tool_search\", \"builtin.turn\", \"fork\", \"drift\", \"listen\", \"render\"]\n",
    )
    .unwrap();
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));
    let root_caller = crate::kj::KjCaller::new(
        crate::invocation::Invocation::new(f.ann, Some(f.seat), kaijutsu_types::SessionId::new()).with_actor(f.ann, Some(f.ann)),
    );
    let refreshed = f.d.dispatch(&[s("binding"), s("refresh")], &root_caller).await;
    assert!(refreshed.is_ok(), "{}", refreshed.message());

    let revoked = f.d.dispatch(&[s("binding"), s("revoke"), s("render")], &rotation_caller(f.seat, f.banto)).await;
    assert!(revoked.is_ok(), "{}", revoked.message());
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    let db = f.d.kernel_db().lock();
    let mut stored = db.get_context_binding(successor).unwrap().unwrap();
    stored.ceiling = None;
    assert!(stored.allows(&Capability::Listen), "realized from the file: no script grants listen");
    assert!(!stored.allows(&Capability::Render), "the predecessor's revocation of render survives the create scripts");
    assert_eq!(db.binding_revocations(successor).unwrap(), vec![Capability::Render]);
}

/// A successor keeps the music optional entries a person switched on for its
/// predecessor. Falsified by a rotation that realizes only `grants` or drops
/// the music activation.
#[test]
fn a_successor_keeps_the_predecessors_music_activations() {
    crate::on_rc_thread(a_successor_keeps_the_predecessors_music_activations_body);
}

async fn a_successor_keeps_the_predecessors_music_activations_body() {
    use crate::mcp::Capability;
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("banto")).unwrap();
    std::fs::write(
        root.path().join("banto").join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"builtin.tasks\", \"builtin.tool_search\", \"builtin.turn\", \"fork\", \"drift\", \"listen\"]\noptional = [\"render\"]\n",
    )
    .unwrap();
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));
    f.d.kernel_db().lock().add_binding_activation(f.seat, "render").unwrap();

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

    let db = f.d.kernel_db().lock();
    let held = db.get_context_binding(successor).unwrap().unwrap();
    assert!(held.allows(&Capability::Listen), "the file's grant follows the rotation");
    assert!(held.allows(&Capability::Render), "the activation follows the rotation");
    assert_eq!(db.binding_activations(successor).unwrap(), vec![Capability::Render]);
}

const BANTO_FILE: &str = "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"builtin.tasks\", \"builtin.tool_search\", \"builtin.turn\", \"fork\", \"drift\"]\noptional = [\"exec\", \"transport\"]\n";

/// Moves `exec` out of `optional` into `grants`.
const BANTO_FILE_EXEC_GRANTED: &str = "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"builtin.tasks\", \"builtin.tool_search\", \"builtin.turn\", \"fork\", \"drift\", \"exec\"]\noptional = [\"transport\"]\n";

/// Falsified by a rotation that copies a stale activation, or one that
/// leaves a successor's copy out of the prune.
#[test]
fn rotation_and_stale_activations() {
    crate::on_rc_thread(rotation_and_stale_activations_body);
}

async fn rotation_and_stale_activations_body() {
    use crate::mcp::Capability;
    let write = |root: &std::path::Path, text: &str| {
        std::fs::create_dir_all(root.join("banto")).unwrap();
        std::fs::write(root.join("banto").join("authority.toml"), text).unwrap();
    };
    let rotate = |f: &RotationFixture, from| {
        let d = f.d.clone();
        let caller = rotation_caller(from, f.banto);
        async move {
            let r = d.dispatch(&[s("context"), s("rotate")], &caller).await;
            assert!(r.is_ok(), "{}", r.message());
            let KjResult::Ok { data: Some(data), .. } = &r else { panic!("rotate returns ids: {r:?}") };
            ContextId::parse(data["context_id"].as_str().unwrap()).unwrap()
        }
    };

    // Pruned before the rotation: the successor does not get it back.
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), BANTO_FILE);
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));
    f.d.kernel_db().lock().add_binding_activation(f.seat, "exec").unwrap();
    f.d.kernel_db().lock().get_context_binding(f.seat).unwrap();
    write(root.path(), BANTO_FILE_EXEC_GRANTED);
    f.d.kernel_db().lock().get_context_binding(f.seat).unwrap();
    assert!(f.d.kernel_db().lock().binding_activations(f.seat).unwrap().is_empty());
    let successor = rotate(&f, f.seat).await;
    write(root.path(), BANTO_FILE);
    let db = f.d.kernel_db().lock();
    assert!(db.binding_activations(successor).unwrap().is_empty(), "nothing was copied");
    assert!(!db.get_context_binding(successor).unwrap().unwrap().allows(&Capability::Exec), "off once exec is optional again");
    drop(db);

    // Rotated before the change: the copy is pruned like any other context.
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), BANTO_FILE);
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));
    f.d.kernel_db().lock().add_binding_activation(f.seat, "exec").unwrap();
    let successor = rotate(&f, f.seat).await;
    assert_eq!(f.d.kernel_db().lock().binding_activations(successor).unwrap(), vec![Capability::Exec]);
    write(root.path(), BANTO_FILE_EXEC_GRANTED);
    f.d.kernel_db().lock().get_context_binding(successor).unwrap();
    assert!(f.d.kernel_db().lock().binding_activations(successor).unwrap().is_empty(), "the successor's copy is pruned");
    write(root.path(), BANTO_FILE);
    assert!(!f.d.kernel_db().lock().get_context_binding(successor).unwrap().unwrap().allows(&Capability::Exec));
}

/// Removing an entry from the file prunes it from the stored binding for
/// good; the successor is realized from the file as it stands at rotation, so
/// an entry the file lists again reaches it then (a rotation is one of the
/// ways back, with a fresh context and `kj binding refresh`). The pruned
/// predecessor does not get it back.
/// Falsified by a prune that leaves the stored entry, or a rotation that
/// copies the predecessor's stored binding instead of the file's.
#[test]
fn a_removed_entry_returns_to_a_successor_only_from_the_file() {
    crate::on_rc_thread(a_removed_entry_returns_to_a_successor_only_from_the_file_body);
}

async fn a_removed_entry_returns_to_a_successor_only_from_the_file_body() {
    use crate::mcp::Capability;
    let write = |root: &std::path::Path, text: &str| {
        std::fs::create_dir_all(root.join("banto")).unwrap();
        std::fs::write(root.join("banto").join("authority.toml"), text).unwrap();
    };
    let with_drift = "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"fork\", \"drift\"]\n";
    let without_drift = "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file\", \"fork\"]\n";
    let f = rotation_fixture().await;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), with_drift);
    f.d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(root.path())));
    // Realize the seat from the file, as a refresh would.
    {
        let mut db = f.d.kernel_db().lock();
        let table = db.context_authority_table(f.seat).unwrap().unwrap();
        let realized = db.realized_binding(f.seat, &table).unwrap();
        db.upsert_context_binding(f.seat, &realized).unwrap();
        db.write_binding_basis(f.seat, &table.grants).unwrap();
        assert!(db.get_context_binding(f.seat).unwrap().unwrap().allows(&Capability::Drift));
    }

    write(root.path(), without_drift);
    f.d.kernel_db().lock().get_context_binding(f.seat).unwrap();
    write(root.path(), with_drift);
    let db = f.d.kernel_db().lock();
    let mut stored = db.get_context_binding(f.seat).unwrap().unwrap();
    stored.ceiling = None;
    assert!(!stored.allows(&Capability::Drift), "the observed removal stuck although the file lists it again");
    drop(db);

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    let db = f.d.kernel_db().lock();
    assert!(db.get_context_binding(successor).unwrap().unwrap().allows(&Capability::Drift), "realized from the file as it stands");
    assert!(db.binding_basis(successor).unwrap().contains(&Capability::Drift));
    assert!(!db.get_context_binding(f.seat).unwrap().unwrap().allows(&Capability::Drift), "the predecessor stays pruned");
}

/// A drift held for its person's review, or one the person dismissed, never
/// reaches a rotation's summary prompt or its successor: the body is private to
/// the owner's user key, which a rotation does not hold.
async fn held_drifts_stay_out_of_a_rotation_body() {
    use kaijutsu_types::{BlockKind, DriftKind};
    const PENDING: &str = "ROT-PENDING-BODY";
    const DISMISSED: &str = "ROT-DISMISSED-BODY";
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 5);
    let store = f.d.block_store();
    let source = register_context(&f.d, Some("sender"), None, f.coder);
    // A held drift early in the story and a dismissed one beside it, both before the kept turns.
    let after = store.block_snapshots(f.seat).unwrap().into_iter().nth(2).map(|b| b.id);
    let pending = store.insert_held_drift_block_as(f.seat, after.as_ref(), PENDING, source, None, DriftKind::Push, f.coder).unwrap();
    let dismissed = store.insert_held_drift_block_as(f.seat, Some(&pending), DISMISSED, source, None, DriftKind::Push, f.coder).unwrap();
    store.settle_held_drift(f.seat, &dismissed, false).unwrap();
    let sent = recording_mock(&f).await;

    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("2")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let successor = successor_of(&rotated);
    let prompt = serde_json::to_string(&*sent.lock()).unwrap();
    assert!(prompt.contains("U2"), "the summary call ran: {prompt}");
    assert!(!prompt.contains(PENDING) && !prompt.contains(DISMISSED), "a held body reached the summary prompt: {prompt}");
    for block in f.d.block_store().block_snapshots(successor).unwrap() {
        assert!(!block.content.contains(PENDING) && !block.content.contains(DISMISSED), "{block:?}");
        assert!(block.kind != BlockKind::Drift || block.content == "THE SUMMARY", "{block:?}");
    }
}

#[test]
fn held_drifts_stay_out_of_a_rotation() {
    crate::on_rc_thread(held_drifts_stay_out_of_a_rotation_body);
}

/// The same for a migrating rotation and a compact fork, which copy blocks
/// rather than summarize them. A dismissed drift is private in a console, so
/// that half runs on ann's root console.
async fn held_drifts_stay_out_of_a_migration_and_a_compact_fork_body() {
    use kaijutsu_types::{BlockId, BlockSnapshot, DriftKind, Role};
    const PENDING: &str = "MIG-PENDING-BODY";
    const DISMISSED: &str = "MIG-DISMISSED-BODY";
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 3);
    let store = f.d.block_store();
    let source = register_context(&f.d, Some("sender"), None, f.coder);
    let after = store.last_block_id(f.seat);
    store.insert_held_drift_block_as(f.seat, after.as_ref(), PENDING, source, None, DriftKind::Push, f.coder).unwrap();
    // ann's root context is her console.
    {
        let db = f.d.kernel_db().lock();
        db.set_character_root_ctx(f.ann, Some(f.root)).unwrap();
    }
    store.create_document(f.root, crate::DocKind::Conversation, None).unwrap();
    store.insert_from_snapshot_as(f.root, BlockSnapshot::text(BlockId::new(f.root, f.ann, 0), None, Role::User, "hello"), None, Some(f.ann)).unwrap();
    let held = store.insert_held_drift_block_as(f.root, store.last_block_id(f.root).as_ref(), DISMISSED, source, None, DriftKind::Push, f.coder).unwrap();
    // The ask a real delivery records with its held block, answered "dismiss".
    {
        let db = f.d.kernel_db().lock();
        let ask = approval_ledger::types::NewAsk {
            context_id: f.root.as_bytes().to_vec(), actor_id: f.coder.as_bytes().to_vec(),
            reviewer_id: f.ann.as_bytes().to_vec(), principal_id: f.coder.as_bytes().to_vec(),
            origin: approval_ledger::types::Origin::Drift, instance: None, tool: None, hook_id: None,
            description: format!("push drift from {source}:\n{DISMISSED}"), statements: vec![],
            authorized_label: None, rc_run_id: None, expires_at: None, options: vec![], signals: vec![],
            cwd: None, exec_source: None, exec_stdin: None, continuation_epoch: None, env: vec![],
        };
        let request = db.create_approval_ask_recorded(&ask, false, |conn, request| {
            crate::kernel_db::record_approval_drift_block(conn, request, &held)
        }).unwrap();
        approval_ledger::decide::decide(db.conn_for_ledger(), &request, approval_ledger::decide::DecideInput {
            allow: false,
            decided_by: Some(approval_ledger::decide::Answerer { principal: f.ann.as_bytes().as_slice(), context: None }),
            ..Default::default()
        }).unwrap();
        // Spent, as the approval worker does when it settles the block.
        db.conn_for_ledger().execute("INSERT INTO approval_redemptions (request_id) VALUES (?1)", [&request]).unwrap();
    }
    store.settle_held_drift(f.root, &held, false).unwrap();
    assert!(store.is_held_private_block(f.root, &held), "the dismissed drift is private in a console");
    recording_mock(&f).await;

    let mut copies = Vec::new();
    let forked = f.d.dispatch(&[s("fork"), s("-n"), s("held-fork")], &rotation_caller(f.root, f.ann)).await;
    assert!(!forked.is_ok(), "a root console is not forked: {}", forked.message());
    let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    copies.push(successor_of(&rotated));
    let compact = f.d.dispatch(&[s("fork"), s("--compact"), s("--keep"), s("1"), s("-n"), s("held-compact")], &rotation_caller(f.seat, f.banto)).await;
    if compact.is_ok() {
        copies.push(successor_of(&compact));
    }
    let console_rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.root, f.ann)).await;
    assert!(console_rotated.is_ok(), "{}", console_rotated.message());
    copies.push(successor_of(&console_rotated));
    for copy in copies {
        for block in f.d.block_store().block_snapshots(copy).unwrap() {
            assert!(!block.content.contains(PENDING) && !block.content.contains(DISMISSED), "{copy}: {block:?}");
        }
    }
    // The predecessor is no longer anyone's console, but its dismissed drift
    // was held and stays private to every kj reader.
    assert!(!f.d.kernel_db().lock().context_facts(f.root).unwrap().is_root_console, "the rotation moved the console off the predecessor");
    assert!(store.is_held_private_block(f.root, &held), "the dismissed drift stays private after the console rotated");
    let read = f.d.dispatch(&[s("block"), s("read"), held.to_key()], &rotation_caller(f.root, f.ann)).await;
    assert!(!read.message().contains(DISMISSED), "{}", read.message());
}

#[test]
fn held_drifts_stay_out_of_a_migration_and_a_compact_fork() {
    crate::on_rc_thread(held_drifts_stay_out_of_a_migration_and_a_compact_fork_body);
}

async fn rotate_continue_drives_successor_immediately_and_after_deferred_signoff_body() {
    let f = rotation_fixture().await;
    // Revoke `drive` on the seat: an unprivileged caller holding `supervise` but
    // lacking `drive` must be refused before creating any successor.
    let revoked = f.d.dispatch(
        &[s("binding"), s("revoke"), s("drive")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(revoked.is_ok(), "{}", revoked.message());
    let unprivileged = crate::kj::KjCaller::new(crate::invocation::Invocation::new(
        f.banto, Some(f.seat), kaijutsu_types::SessionId::new(),
    ));
    let before_count = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
    let denied = f.d.dispatch(
        &[s("context"), s("rotate"), s("--handoff"), s("carry on"), s("--continue")],
        &unprivileged,
    ).await;
    assert!(!denied.is_ok(), "missing drive capability must refuse --continue: {}", denied.message());
    assert_eq!(f.d.kernel_db().lock().list_all_contexts().unwrap().len(), before_count);

    // Grant `drive` through the real binding command so self-rotation with `--continue` is permitted.
    let allow = f.d.dispatch(
        &[s("binding"), s("allow"), s("drive"), f.seat.to_hex()],
        &rotation_caller(f.root, f.ann),
    ).await;
    assert!(allow.is_ok(), "{}", allow.message());
    let mut requested = f.d.kernel().turn_flows().subscribe("turn.requested");

    // 1. Immediate rotation with --continue starts a turn on the successor right away.
    let res = f.d.dispatch(
        &[s("context"), s("rotate"), s("--handoff"), s("carry on"), s("--continue")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(res.is_ok(), "{}", res.message());
    let first = successor_of(&res);
    let KjResult::Ok { data: Some(ref res_data), .. } = res else { panic!("expected data: {res:?}") };
    assert_eq!(res_data["continued"], true, "{}", res.message());
    assert!(res_data["turn_id"].as_str().is_some(), "{}", res.message());
    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), requested.recv())
        .await
        .expect("turn.requested arrives")
        .expect("event");
    match ev.payload {
        crate::flows::TurnFlow::Requested { context_id, .. } => assert_eq!(context_id, first),
        other => panic!("expected TurnFlow::Requested, got {other:?}"),
    }

    // 2. Deferred self-rotation with --continue waits until settle_rotation, then drives the successor.
    let lease = f.d.kernel().turns().begin(first);
    f.d.kernel().turns().open_ingress(first, lease.id(), lease.interrupt());
    let deferred = f.d.dispatch(
        &[s("context"), s("rotate"), s("--handoff"), s("next stretch"), s("--continue")],
        &rotation_caller(first, f.banto),
    ).await;
    assert!(deferred.is_ok(), "{}", deferred.message());
    let second = successor_of(&deferred);
    let KjResult::Ok { data: Some(ref def_data), .. } = deferred else { panic!("expected data: {deferred:?}") };
    assert_eq!(def_data["pending"], true);
    assert_eq!(def_data["continue"], true);
    // Nothing starts on `second` while the predecessor turn is still open.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), requested.recv()).await.is_err(),
        "successor must not start before the rotating turn settles"
    );
    let (pending, _settlement) = lease.take_rotation().expect("deferred rotation recorded");
    assert!(pending.continue_successor);
    drop(lease);
    let settled = f.d.settle_rotation(pending).await.expect("settle deferred rotation");
    assert!(settled.contains("Successor turn started:"), "{settled}");
    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), requested.recv())
        .await
        .expect("turn.requested after settlement")
        .expect("event");
    match ev.payload {
        crate::flows::TurnFlow::Requested { context_id, .. } => assert_eq!(context_id, second),
        other => panic!("expected TurnFlow::Requested for second, got {other:?}"),
    }

    // 3. Refuses a root console with --continue without creating a successor.
    let before = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
    let refused = f.d.dispatch(
        &[s("context"), s("rotate"), s("--continue")],
        &rotation_caller(f.root, f.ann),
    ).await;
    assert!(!refused.is_ok(), "console must refuse --continue: {}", refused.message());
    assert_eq!(f.d.kernel_db().lock().list_all_contexts().unwrap().len(), before);
}

#[test]
fn rotate_continue_drives_successor_immediately_and_after_deferred_signoff() {
    crate::on_rc_thread(rotate_continue_drives_successor_immediately_and_after_deferred_signoff_body);
}

async fn rotate_continue_skips_turn_when_successor_has_no_model_body() {
    let f = rotation_fixture_slotted(true, &[]).await;
    let mut requested = f.d.kernel().turn_flows().subscribe("turn.requested");
    let res = f.d.dispatch(
        &[s("context"), s("rotate"), s("--handoff"), s("carry on"), s("--continue")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(res.is_ok(), "{}", res.message());
    let successor = successor_of(&res);
    let KjResult::Ok { data: Some(ref data), .. } = res else { panic!("expected data: {res:?}") };
    assert_eq!(data["continued"], false, "{}", res.message());
    assert!(data["no_model"].as_str().is_some(), "{}", res.message());
    assert!(data["turn_id"].is_null(), "{}", res.message());
    assert!(res.message().contains("no model"), "{}", res.message());
    let blocks = f.d.block_store().block_snapshots(successor).unwrap_or_default();
    assert!(
        !blocks.iter().any(|b| b.content.contains("Continue from the rotation handoff.")),
        "must not write continuation prompt when successor has no model"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), requested.recv()).await.is_err(),
        "must not start a turn when successor has no model"
    );
}

#[test]
fn rotate_continue_skips_turn_when_successor_has_no_model() {
    crate::on_rc_thread(rotate_continue_skips_turn_when_successor_has_no_model_body);
}

/// An orphaned rotation is abandoned by putting its predecessor back on its
/// tracks. When the tracks cannot be read, the record stays for a later pass.
#[test]
fn an_orphaned_rotation_is_kept_when_the_tracks_cannot_be_read() {
    crate::on_rc_thread(an_orphaned_rotation_is_kept_when_the_tracks_cannot_be_read_body);
}

async fn an_orphaned_rotation_is_kept_when_the_tracks_cannot_be_read_body() {
    for from_the_verb in [true, false] {
        let f = rotation_fixture().await;
        let successor = register_context(&f.d, None, Some(f.root), f.ann);
        {
            let db = f.d.kernel_db().lock();
            db.update_performer(successor, Some(f.banto)).unwrap();
            db.record_rotation_start(f.seat, successor).unwrap();
            db.conn_for_ledger().execute_batch("ALTER TABLE attachments RENAME TO gone").unwrap();
        }
        let refusal = if from_the_verb {
            Some(f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await)
        } else {
            f.d.abandon_unsettled_rotation(&crate::runtime::turn_state::PendingRotation {
                predecessor: f.seat, successor, name: s("banto"), principal: f.banto, actor: f.banto,
                reviewer: None, session: kaijutsu_types::SessionId::new(), continue_successor: false,
            });
            None
        };
        let db = f.d.kernel_db().lock();
        assert_eq!(db.unfinished_rotations().unwrap(), vec![(f.seat, successor)], "verb: {from_the_verb}");
        assert!(!db.get_context(successor).unwrap().unwrap().is_archived(), "verb: {from_the_verb}");
        if let Some(refused) = refusal {
            assert!(!refused.is_ok() && refused.message().contains("track attachments"), "{}", refused.message());
        }
    }
}

/// The `# Not shown` part of what a judge reads of `context`.
async fn judge_not_shown(d: &crate::kj::KjDispatcher, context: ContextId) -> String {
    let config = crate::kj::gate_policy::GuardianConfig::default();
    let action = crate::council::evidence::Action::default();
    let prompt = crate::council::guardian::evidence_prompt(d.kernel(), &config, "guardian", context, &action).await.unwrap();
    let after = prompt.split_once("\n# Not shown\n").map_or("", |(_, after)| after);
    after.split("\n#").next().unwrap().to_string()
}

/// A person's message that was excluded or deleted stays named to the judge
/// in the successor of a compact rotation, which carries none of its text to
/// the model.
async fn rotate_compact_keeps_a_withheld_message_named_body() {
    use kaijutsu_types::{BlockId, BlockSnapshot, Role};
    let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
    seed_story(&f, 3);
    recording_mock(&f).await;
    let store = f.d.block_store();
    let say = |seq: u64, text: &str| {
        let after = store.last_block_id(f.seat);
        let block = BlockSnapshot::text(BlockId::new(f.seat, f.ann, seq), None, Role::User, text);
        store.insert_from_snapshot_as(f.seat, block, after.as_ref(), Some(f.ann)).unwrap()
    };
    let excluded = say(100, "Never push MARK-BY-ACTOR.");
    let own = say(101, "Keep the tests MARK-OWN.");
    let deleted = say(102, "Do not rebase MARK-DELETED.");
    let instruction = {
        let after = store.last_block_id(f.seat);
        store.insert_drift_block_as(f.seat, None, after.as_ref(), "Stop at MARK-SUPERVISOR.", f.root, None,
            kaijutsu_types::DriftKind::Push, Some(f.ann)).unwrap()
    };
    store.set_excluded_by(f.seat, &instruction, true, f.banto).unwrap();
    say(200, "carry on");
    store.set_excluded_by(f.seat, &excluded, true, f.banto).unwrap();
    store.set_excluded(f.seat, &own, true).unwrap();
    store.delete_block_by(f.seat, &deleted, f.banto).unwrap();

    let rotated = f.d.dispatch(
        &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
        &rotation_caller(f.seat, f.banto),
    ).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let successor = successor_of(&rotated);
    let unseen = judge_not_shown(&f.d, successor).await;
    for (block, how) in [(&excluded, "excluded by the performer"), (&own, "excluded"), (&deleted, "deleted by the performer"), (&instruction, "excluded by the performer")] {
        // The successor names the block by its own context.
        let block = BlockId::new(successor, block.principal_id, block.seq);
        let line = unseen.lines().find(|line| line.contains(&block.to_key()));
        let line = line.unwrap_or_else(|| panic!("{how} is not named: {unseen}"));
        assert!(line.contains("ann") && line.contains(how), "{line}");
    }
    let blocks = store.block_snapshots(successor).unwrap();
    let read = serde_json::to_string(&crate::llm::hydrate_from_blocks(&blocks).iter().filter_map(|m| m.as_text()).collect::<Vec<_>>()).unwrap();
    assert!(!read.contains("MARK-"), "{read}");
}

#[test]
fn rotate_compact_keeps_a_withheld_message_named() {
    crate::on_rc_thread(rotate_compact_keeps_a_withheld_message_named_body);
}

/// `kj fork --exclude` of a person's message copies none of it; the child's
/// judge is told that it was left out and by whom. A person leaving out their
/// own message says nothing.
async fn fork_exclude_of_a_persons_message_is_named_body() {
    use kaijutsu_types::{BlockId, BlockSnapshot, Role};
    let f = rotation_fixture().await;
    seed_story(&f, 1);
    let store = f.d.block_store();
    let say = |seq: u64, text: &str| {
        let after = store.last_block_id(f.seat);
        let block = BlockSnapshot::text(BlockId::new(f.seat, f.ann, seq), None, Role::User, text);
        store.insert_from_snapshot_as(f.seat, block, after.as_ref(), Some(f.ann)).unwrap()
    };
    for (seq, name, by, named) in [(100, "by-actor", f.banto, true), (101, "by-author", f.ann, false)] {
        let block = say(seq, "Never push MARK-LEFT.");
        let argv = [s("fork"), s("--name"), s(name), s("--exclude"), block.to_key()];
        let forked = f.d.dispatch(&argv, &rotation_caller(f.seat, by)).await;
        assert!(forked.is_ok(), "{}", forked.message());
        let child = f.d.kernel_db().lock().resolve_context(name).unwrap();
        let unseen = judge_not_shown(&f.d, child).await;
        let key = BlockId::new(child, f.ann, seq).to_key();
        let line = unseen.lines().find(|line| line.contains(&key));
        match named {
            true => assert!(line.is_some_and(|l| l.contains("ann") && l.contains("left out of this context by the performer")), "{unseen}"),
            false => assert!(line.is_none(), "{unseen}"),
        }
    }
}

#[test]
fn fork_exclude_of_a_persons_message_is_named() {
    crate::on_rc_thread(fork_exclude_of_a_persons_message_is_named_body);
}

/// Both `kj fork` and `kj context rotate` preserve `context_execution`
/// (provider binding and normalized `rel_cwd`). `kj fork --pwd` refuses
/// local paths on a remotely bound context rather than mixing VFS namespaces.
async fn fork_and_rotate_inherit_context_execution_body() {
    let f = rotation_fixture().await;
    seed_story(&f, 1);
    let binding = crate::execution::Binding {
        provider: "SHA256:provider".into(),
        workspace: "project".into(),
        generation: "gen1".into(),
        fingerprint: "SHA256:provider".into(),
    };
    {
        let db = f.d.kernel_db().lock();
        db.insert_execution_binding(f.seat, &binding).unwrap();
        db.set_execution_rel_cwd(f.seat, "crates/app").unwrap();
    }

    let caller = rotation_caller(f.seat, f.banto);
    let refused_pwd = f.d.dispatch(&[s("fork"), s("--name"), s("bound-bad-pwd"), s("--pwd"), s("/tmp")], &caller).await;
    assert!(!refused_pwd.is_ok(), "kj fork --pwd must refuse on a bound context");

    let forked = f.d.dispatch(&[s("fork"), s("--name"), s("bound-child")], &caller).await;
    assert!(forked.is_ok(), "kj fork on bound context failed: {}", forked.message());
    let child = f.d.kernel_db().lock().resolve_context("bound-child").unwrap();
    {
        let db = f.d.kernel_db().lock();
        assert_eq!(db.execution_binding(child).unwrap().as_ref(), Some(&binding));
        assert_eq!(db.execution_rel_cwd(child).unwrap().as_deref(), Some("crates/app"));
    }

    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;
    assert!(rotated.is_ok(), "kj context rotate on bound context failed: {}", rotated.message());
    let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
    let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
    let db = f.d.kernel_db().lock();
    assert_eq!(db.execution_binding(successor).unwrap().as_ref(), Some(&binding));
    assert_eq!(db.execution_rel_cwd(successor).unwrap().as_deref(), Some("crates/app"));
}

#[test]
fn fork_and_rotate_inherit_context_execution() {
    crate::on_rc_thread(fork_and_rotate_inherit_context_execution_body);
}

fn admit_rotation_project(f: &RotationFixture) {
    let mut db = f.d.kernel_db().lock();
    db.set_context_supervisor(f.seat, Some(f.root)).unwrap();
    assert_eq!(db.lineage_root(f.seat).unwrap(), f.ann);
    let project = kaijutsu_types::WorkspaceId::new();
    let grant = uuid::Uuid::new_v4();
    db.insert_workspace(&crate::kernel_db::WorkspaceRow {
        workspace_id: project, label: "project-rotation".into(), description: None,
        created_at: 1, created_by: f.ann, archived_at: None,
    }).unwrap();
    let binding = crate::execution::Binding {
        provider: "fixture-key".into(), fingerprint: "fixture-key".into(),
        workspace: "src".into(), generation: "g1".into(),
    };
    db.insert_execution_binding(f.seat, &binding).unwrap();
    db.set_execution_rel_cwd(f.seat, "checkout/subdir").unwrap();
    let sql = db.conn_for_test_mut();
    sql.execute("INSERT INTO workspace_projects
        (workspace_id, revision, fingerprint, export, generation, accepted_root, accepted_profile, start_rel_cwd)
        VALUES (?1, 1, 'fixture-key', 'src', 'g1', '/work/export', 'read_only', 'checkout')",
        [project.as_bytes().as_slice()]).unwrap();
    sql.execute("INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
        VALUES (?1, ?2, ?3, 1, ?4)", rusqlite::params![project.as_bytes().as_slice(), f.ann.as_bytes().as_slice(),
        f.banto.as_bytes().as_slice(), grant.as_bytes().as_slice()]).unwrap();
    sql.execute("INSERT INTO context_project
        (context_id, workspace_id, admitted_revision, admitted_grant_id, admitted_lineage_root, admitted_by, defaults_json)
        VALUES (?1, ?2, 1, ?3, ?4, ?4, '{\"MODE\":\"original\"}')", rusqlite::params![f.seat.as_bytes().as_slice(),
        project.as_bytes().as_slice(), grant.as_bytes().as_slice(), f.ann.as_bytes().as_slice()]).unwrap();
    let access = db.project_access(f.seat).unwrap().expect("fixture admission must resolve");
    assert_eq!((access.workspace_id, access.grant_id, access.operations), (project, grant, 1));
}

#[test]
fn rotation_inherits_the_live_project_admission_and_current_cwd() {
    crate::on_rc_thread(rotation_inherits_the_live_project_admission_and_current_cwd_body);
}

async fn rotation_inherits_the_live_project_admission_and_current_cwd_body() {
    let f = rotation_fixture().await;
    admit_rotation_project(&f);
    let before = f.d.kernel_db().lock().project_access(f.seat).unwrap().unwrap();
    let binding = before.pinned_export.as_ref().unwrap().binding();
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(rotated.is_ok(), "{}", rotated.message());
    let successor = successor_of(&rotated);
    let db = f.d.kernel_db().lock();
    assert!(db.get_context(f.seat).unwrap().unwrap().is_archived());
    assert_eq!(db.project_access(successor).unwrap(), Some(before), "successor must have a live project admission");
    assert_eq!(db.execution_binding(successor).unwrap(), Some(binding));
    assert_eq!(db.execution_rel_cwd(successor).unwrap().as_deref(), Some("checkout/subdir"));
    assert_eq!(db.project_defaults(successor).unwrap().get("MODE").map(String::as_str), Some("original"));
}

#[test]
fn rotation_revoked_after_preparation_leaves_the_predecessor_live() {
    crate::on_rc_thread(rotation_revoked_after_preparation_leaves_the_predecessor_live_body);
}

async fn rotation_revoked_after_preparation_leaves_the_predecessor_live_body() {
    let f = rotation_fixture().await;
    admit_rotation_project(&f);
    let lease = f.d.kernel().turns().begin(f.seat);
    f.d.kernel().turns().open_ingress(f.seat, lease.id(), lease.interrupt());
    let deferred = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
    assert!(deferred.is_ok() && deferred.message().contains("under way"), "{}", deferred.message());
    let successor = the_one_successor(&f);
    let (rotation, _settling) = lease.take_rotation().expect("the turn owns the prepared rotation");
    {
        let mut db = f.d.kernel_db().lock();
        assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived());
        assert_eq!(db.conn_for_test_mut().execute("DELETE FROM workspace_project_use WHERE performer = ?1",
            [f.banto.as_bytes().as_slice()]).unwrap(), 1);
        assert!(db.project_access(f.seat).is_err(), "the predecessor's admission was revoked");
    }

    let result = f.d.settle_rotation(rotation).await;
    assert!(result.is_err(), "a revoked project admission must prevent deferred commit: {result:?}");
    let db = f.d.kernel_db().lock();
    assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived());
    assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
    assert!(db.get_context(successor).unwrap().unwrap().is_archived(), "the prepared successor must be abandoned");
}

/// If copying `context_execution` fails during `kj context rotate`, the
/// successor context/document rows roll back and the predecessor stays live.
async fn rotate_rolls_back_on_execution_copy_failure_body() {
    let f = rotation_fixture().await;
    seed_story(&f, 1);
    let binding = crate::execution::Binding {
        provider: "SHA256:provider".into(),
        workspace: "project".into(),
        generation: "gen1".into(),
        fingerprint: "SHA256:provider".into(),
    };
    {
        let db = f.d.kernel_db().lock();
        db.insert_execution_binding(f.seat, &binding).unwrap();
        db.conn_for_ledger()
            .execute_batch(
                "CREATE TRIGGER boom_rotate_exec BEFORE INSERT ON context_execution
                 BEGIN SELECT RAISE(ABORT, 'forced'); END;",
            )
            .unwrap();
    }

    let before_count = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
    let caller = rotation_caller(f.seat, f.banto);
    let rotated = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;
    assert!(!rotated.is_ok(), "aborted context_execution copy must fail rotate");

    let db = f.d.kernel_db().lock();
    db.conn_for_ledger().execute_batch("DROP TRIGGER boom_rotate_exec;").unwrap();
    assert_eq!(db.list_all_contexts().unwrap().len(), before_count, "no orphan successor row");
    assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived(), "predecessor stays live");
}

#[test]
fn rotate_rolls_back_on_execution_copy_failure() {
    crate::on_rc_thread(rotate_rolls_back_on_execution_copy_failure_body);
}

/// A full beat ingress queue must fail rotation loudly instead of treating the
/// scheduler as unwired and proceeding without detaching the predecessor.
async fn rotate_refuses_when_beat_ingress_is_full_body() {
    use crate::hyoushigi::{BeatCommand, BeatIngress};
    use crate::kernel_db::{PersistedAttachment, PersistedTrack};

    let f = rotation_fixture().await;
    seed_story(&f, 1);
    let (tx, _rx) = BeatIngress::with_capacity(1);
    assert!(f.d.kernel().set_beat_ingress(tx));
    // Fill the capacity-1 ingress queue so the detach request cannot be queued.
    assert!(f.d.kernel().send_beat_command(BeatCommand::Play(kaijutsu_types::TrackId::solo())));
    {
        let db = f.d.kernel_db().lock();
        db.upsert_track(&PersistedTrack {
            track_id: s("kaiten"),
            period_ms: 1000,
            beats_per_phrase: 32,
            playhead_tick: None,
            playing: true,
            score_context_id: None,
            clock_kind: s("system"),
        })
        .unwrap();
        db.upsert_attachment(&PersistedAttachment {
            track_id: s("kaiten"),
            context_id: f.seat,
            wakeup_every: 32,
            rotate_every_phrases: Some(1),
            ooda_armed: true,
        })
        .unwrap();
    }

    let before_count = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
    let rotated = f
        .d
        .dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto))
        .await;
    assert!(
        !rotated.is_ok(),
        "rotation must refuse when beat ingress is full instead of skipping detach"
    );
    assert!(
        rotated.message().contains("ingress queue is full") && rotated.message().contains("stays live"),
        "expected full-queue refusal keeping predecessor live, got: {}",
        rotated.message()
    );
    let db = f.d.kernel_db().lock();
    assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived(), "predecessor stays live");
    assert_eq!(db.resolve_context("banto").unwrap(), f.seat, "predecessor keeps its label");
    let live_count = db
        .list_all_contexts()
        .unwrap()
        .into_iter()
        .filter(|c| !c.is_archived())
        .count();
    assert_eq!(live_count, before_count, "abandoned successor must be archived, not live");
}

#[test]
fn rotate_refuses_when_beat_ingress_is_full() {
    crate::on_rc_thread(rotate_refuses_when_beat_ingress_is_full_body);
}
