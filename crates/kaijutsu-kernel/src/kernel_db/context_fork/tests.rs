use super::*;

/// The composite fork — document row + context row + shell/env/binding + attachment
/// copy — lands in one shot. Insert a source with full config, fork it into a
/// brand-new target via `insert_forked_context`, and prove every piece arrived.
#[test]
fn insert_forked_context_creates_rows_and_copies_config() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let src = make_context_row(Some("ifc-src"));
    insert_context_with_doc(&db, &src, ws_id);

    db.upsert_context_shell(&ContextShellRow {
        context_id: src.context_id,
        cwd: Some("/work/kaijutsu".into()),
        updated_at: now_millis(),
    })
    .unwrap();
    db.set_context_env(src.context_id, "RUST_LOG", "debug").unwrap();
    db.upsert_context_binding(
        src.context_id,
        &binding_with(&["builtin.file"], &[("read", "builtin.file", "file_read")]),
    )
    .unwrap();
    // Attachment carries the track binding into the child — the child joins
    // the same clock domain the parent is on (docs/time.md §3).
    db.upsert_track(&make_track("bass", 500)).unwrap();
    db.upsert_attachment(&PersistedAttachment {
        wakeup_every: 8,
        rotate_every_phrases: Some(4),
        ooda_armed: true,
        ..make_attachment("bass", src.context_id)
    })
    .unwrap();

    // The target is a fresh context that does not yet exist in any table.
    let tgt = make_context_row(Some("ifc-tgt"));
    db.insert_forked_context(&tgt, ws_id, src.context_id, Some("/work/kaijutsu")).unwrap();

    // Both the document row and the context row were created.
    assert!(db.get_document(tgt.context_id).unwrap().is_some());
    assert!(db.get_context(tgt.context_id).unwrap().is_some());

    // The given cwd landed; env + binding followed the fork.
    assert_eq!(
        db.get_context_shell(tgt.context_id).unwrap().unwrap().cwd,
        Some("/work/kaijutsu".into()),
    );
    assert_eq!(db.get_context_env(tgt.context_id).unwrap().len(), 1);
    assert!(db.get_context_binding(tgt.context_id).unwrap().is_some());

    // Attachment followed the fork — child joins the same track (bass), keeping
    // the wakeup divisor and rotate cadence from the parent.
    let child_att = db.get_attachment("bass", tgt.context_id).unwrap().unwrap();
    assert_eq!(child_att.track_id, "bass", "child attached to parent's track");
    assert_eq!(child_att.wakeup_every, 8, "wakeup divisor carried");
    assert_eq!(child_att.rotate_every_phrases, Some(4), "rotate cadence carried");
    assert!(child_att.ooda_armed, "ooda_armed carried");
}

/// The whole fork is all-or-nothing: if a *later* write (the config copy)
/// fails, the context + document rows inserted *earlier* in the same
/// transaction must roll back too. Otherwise a fork could strand a
/// committed-but-misconfigured context — the exact gap this method closes.
/// Booby-trap the target's env INSERT, then prove neither row survived.
#[test]
fn insert_forked_context_rolls_back_rows_on_config_failure() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let src = make_context_row(Some("ifc-atomic-src"));
    insert_context_with_doc(&db, &src, ws_id);
    // Source has an env var, so the fork will attempt a target env write.
    db.set_context_env(src.context_id, "RUST_LOG", "debug").unwrap();

    // Abort any INSERT into context_env. The source's var is already in
    // place (inserted above); only the fork's target write trips this,
    // after the context + document rows have run in the transaction.
    db.conn
        .execute_batch(
            "CREATE TRIGGER boom BEFORE INSERT ON context_env
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();

    let tgt = make_context_row(Some("ifc-atomic-tgt"));
    let result = db.insert_forked_context(&tgt, ws_id, src.context_id, None);
    assert!(result.is_err(), "the aborted env write must surface as an error");

    db.conn.execute_batch("DROP TRIGGER boom;").unwrap();

    // The context + document inserts succeeded earlier in the tx, yet must
    // be gone: the transaction rolled back on drop. No half-built fork.
    assert!(
        db.get_context(tgt.context_id).unwrap().is_none(),
        "context row must roll back when the config copy fails",
    );
    assert!(
        db.get_document(tgt.context_id).unwrap().is_none(),
        "document row must roll back when the config copy fails",
    );
}

/// `builtin.perform` is granted by name to one context. A fork copies the
/// loadout but not that grant, in every build, whether the grant is the whole
/// instance or one tool. Rotation and the rc lifecycle grant it again by name.
#[test]
fn insert_forked_context_drops_the_perform_grant() {
    use crate::mcp::{Capability, ContextToolBinding, InstanceId};
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let src = make_context_row(Some("ifc-perform-src"));
    insert_context_with_doc(&db, &src, ws_id);
    let perform = InstanceId::new("builtin.perform");
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Facade("shell".into()));
    binding.grant(Capability::Instance(perform.clone()));
    binding.grant(Capability::Tool { instance: perform.clone(), tool: "play_note".into() });
    db.upsert_context_binding(src.context_id, &binding).unwrap();
    assert!(db.get_context_binding(src.context_id).unwrap().unwrap().allows_tool(&perform, "play_note"));

    let tgt = make_context_row(Some("ifc-perform-tgt"));
    db.insert_forked_context(&tgt, ws_id, src.context_id, None).unwrap();

    let child = db.get_context_binding(tgt.context_id).unwrap().unwrap();
    assert!(child.allows(&Capability::Facade("shell".into())), "the loadout follows the fork");
    assert!(!child.allows_tool(&perform, "play_note"), "the perform grant must not follow the fork");
    assert!(!child.allows(&Capability::Instance(perform)), "no instance grant either");
}

/// A fork keeps its parent's loadout but not the grants for MCP servers
/// a client declared for the parent alone.
#[test]
fn insert_forked_context_drops_context_scoped_mcp_grants() {
    use crate::mcp::{Capability, ContextToolBinding, InstanceId};
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let src = make_context_row(Some("ifc-scoped-src"));
    insert_context_with_doc(&db, &src, ws_id);
    let scoped = InstanceId::new(format!("context.{}.fixture", src.context_id.to_hex()));
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::AllInstances);
    binding.grant(Capability::Instance(scoped.clone()));
    db.upsert_context_binding(src.context_id, &binding).unwrap();

    let tgt = make_context_row(Some("ifc-scoped-tgt"));
    db.insert_forked_context(&tgt, ws_id, src.context_id, None).unwrap();

    let child = db.get_context_binding(tgt.context_id).unwrap().unwrap();
    assert!(child.all_instances, "the loadout follows the fork");
    assert!(
        !child.allows(&Capability::Instance(scoped)),
        "a parent's context-scoped MCP grant must not follow the fork"
    );
}

/// A fork of a context bound to a remote `kaijutsu-kaishd` provider inherits
/// its `context_execution` binding and workspace-relative `rel_cwd` atomically.
#[test]
fn insert_forked_context_inherits_execution_binding_and_rel_cwd() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let src = make_context_row(Some("ifc-exec-src"));
    insert_context_with_doc(&db, &src, ws_id);
    let binding = crate::execution::Binding {
        provider: "SHA256:provider".into(),
        workspace: "project".into(),
        generation: "gen1".into(),
        fingerprint: "SHA256:provider".into(),
    };
    db.insert_execution_binding(src.context_id, &binding).unwrap();
    db.set_execution_rel_cwd(src.context_id, "crates/app").unwrap();

    let tgt = make_context_row(Some("ifc-exec-tgt"));
    db.insert_forked_context(&tgt, ws_id, src.context_id, None).unwrap();

    assert_eq!(db.execution_binding(tgt.context_id).unwrap().as_ref(), Some(&binding));
    assert_eq!(db.execution_rel_cwd(tgt.context_id).unwrap().as_deref(), Some("crates/app"));
}

/// If copying `context_execution` fails during fork, the child context and
/// document rows roll back atomically.
#[test]
fn insert_forked_context_rolls_back_on_execution_copy_failure() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let src = make_context_row(Some("ifc-exec-rb-src"));
    insert_context_with_doc(&db, &src, ws_id);
    let binding = crate::execution::Binding {
        provider: "SHA256:provider".into(),
        workspace: "project".into(),
        generation: "gen1".into(),
        fingerprint: "SHA256:provider".into(),
    };
    db.insert_execution_binding(src.context_id, &binding).unwrap();

    db.conn
        .execute_batch(
            "CREATE TRIGGER boom_exec BEFORE INSERT ON context_execution
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();

    let tgt = make_context_row(Some("ifc-exec-rb-tgt"));
    let result = db.insert_forked_context(&tgt, ws_id, src.context_id, None);
    assert!(result.is_err(), "aborted context_execution copy must fail the fork");

    db.conn.execute_batch("DROP TRIGGER boom_exec;").unwrap();
    assert!(db.get_context(tgt.context_id).unwrap().is_none());
    assert!(db.get_document(tgt.context_id).unwrap().is_none());
    assert!(db.execution_binding(tgt.context_id).unwrap().is_none());
}

