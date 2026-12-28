use approval_ledger::types::{ApprovalStatus, Origin};
use serde_json::json;

use super::*;

struct Assisted {
    owner: PrincipalId,
    actor: PrincipalId,
    console: ContextId,
    assist: ContextId,
}

fn context_in(db: &KernelDb, ws: WorkspaceId, label: &str) -> ContextId {
    let row = make_context_row(Some(label));
    insert_context_with_doc(db, &row, ws);
    row.context_id
}

fn assisted(db: &KernelDb) -> Assisted {
    let ws = setup_test_db(db);
    let owner = PrincipalId::new();
    let console = context_in(db, ws, &format!("console-{}", owner.short()));
    let assist = context_in(db, ws, &format!("assist-{}", owner.short()));
    let actor = db.ensure_internal_actor(owner).unwrap();
    db.register_console_assist(assist, owner, console, actor).unwrap();
    Assisted { owner, actor, console, assist }
}

fn propose(db: &KernelDb, a: &Assisted, label: &str) -> String {
    db.create_console_proposal(
        a.assist,
        "create_collaborator",
        &json!({ "template": "kohai-tester", "label": label }),
        &format!("create collaborator '{label}'"),
    ).unwrap()
}

fn status(db: &KernelDb, request: &str) -> ApprovalStatus {
    db.get_approval(request).unwrap().expect("ask exists").status
}

fn refusals(db: &KernelDb, request: &str) -> Vec<String> {
    approval_ledger::ask::list_refusals(db.conn_for_ledger(), request)
        .unwrap().into_iter().map(|r| r.reason).collect()
}

fn refusal(result: Result<ConsoleDecided, ConsoleDecideError>) -> ConsoleRefusal {
    match result {
        Err(ConsoleDecideError::Refused(refusal)) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_proposal_is_an_ask_with_no_statements_and_no_source_for_the_owner() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");

    let ask = db.get_approval(&request).unwrap().unwrap();
    assert_eq!(ask.origin, Origin::ConsoleAssist);
    assert_eq!(ask.status, ApprovalStatus::Pending);
    assert_eq!(ask.actor_id.as_deref(), Some(a.actor.as_bytes().as_slice()));
    assert_eq!(ask.reviewer_id.as_deref(), Some(a.owner.as_bytes().as_slice()));
    assert_eq!(ask.continuation_epoch, Some(1));
    assert!(ask.exec_source.is_none() && ask.authorized_label.is_none());
    assert!(approval_ledger::ask::load_ask_statements(db.conn_for_ledger(), &request).unwrap().is_empty());

    let proposal = db.console_proposal(&request).unwrap().unwrap();
    assert_eq!(proposal.run_state, ProposalRunState::Waiting);
    assert_eq!(proposal.epoch, 1);
    assert_eq!(proposal.digest, payload_digest(&proposal.payload));
    assert_eq!(proposal.payload, r#"{"label":"scribe","template":"kohai-tester"}"#, "keys are sorted");
}

#[test]
fn a_stopped_assist_takes_no_proposal() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    db.stop_console_assist(a.assist).unwrap();
    let err = db.create_console_proposal(a.assist, "create_collaborator", &json!({}), "x").unwrap_err();
    assert!(err.to_string().contains("stopped"), "{err}");
    assert!(db.list_pending_asks().unwrap().is_empty());
}

#[test]
fn only_the_owner_decides_and_a_refused_decider_leaves_the_ask_open() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");

    let stranger = PrincipalId::new();
    assert_eq!(refusal(db.decide_console_proposal(&request, stranger, true)), ConsoleRefusal::NotOwner);
    // The internal actor that raised the ask is no more welcome than a stranger.
    assert_eq!(refusal(db.decide_console_proposal(&request, a.actor, true)), ConsoleRefusal::NotOwner);

    assert_eq!(status(&db, &request), ApprovalStatus::Pending);
    assert_eq!(db.console_proposal(&request).unwrap().unwrap().run_state, ProposalRunState::Waiting);
    assert_eq!(refusals(&db, &request), vec!["console_not_owner", "console_not_owner"]);
}

#[test]
fn a_proposal_from_a_superseded_epoch_is_refused() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");
    // The only way a pending ask outlives its epoch is a bump that missed it;
    // simulate that, since bump_assist_epoch abandons the ask.
    db.conn.execute("UPDATE console_assists SET epoch = 2", []).unwrap();

    assert_eq!(
        refusal(db.decide_console_proposal(&request, a.owner, true)),
        ConsoleRefusal::StaleEpoch { proposal: 1, current: 2 }
    );
    assert_eq!(status(&db, &request), ApprovalStatus::Pending);
    assert_eq!(refusals(&db, &request), vec!["console_stale_epoch"]);
}

#[test]
fn a_stopped_assist_refuses_a_decision() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");
    // `stop_console_assist` abandons the ask; set only the flag to reach the check.
    db.conn.execute("UPDATE console_assists SET stopped_at = 1", []).unwrap();

    assert_eq!(refusal(db.decide_console_proposal(&request, a.owner, true)), ConsoleRefusal::Stopped);
    assert_eq!(status(&db, &request), ApprovalStatus::Pending);
    assert_eq!(refusals(&db, &request), vec!["console_stopped"]);
}

#[test]
fn a_tampered_payload_is_refused() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");
    db.conn.execute(
        "UPDATE approval_console_proposals SET payload = '{\"label\":\"other\",\"template\":\"kohai-tester\"}'",
        [],
    ).unwrap();

    assert_eq!(refusal(db.decide_console_proposal(&request, a.owner, true)), ConsoleRefusal::DigestMismatch);
    assert_eq!(status(&db, &request), ApprovalStatus::Pending);
    assert_eq!(db.console_proposal(&request).unwrap().unwrap().run_state, ProposalRunState::Waiting);
    assert_eq!(refusals(&db, &request), vec!["console_digest_mismatch"]);
}

#[test]
fn allow_marks_the_run_started_and_returns_the_stored_payload() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");

    let decided = db.decide_console_proposal(&request, a.owner, true).unwrap();
    assert!(decided.allowed);
    assert_eq!(decided.op, "create_collaborator");
    assert_eq!(decided.payload.as_deref(), Some(r#"{"label":"scribe","template":"kohai-tester"}"#));
    assert_eq!(status(&db, &request), ApprovalStatus::Allowed);
    assert_eq!(db.console_proposal(&request).unwrap().unwrap().run_state, ProposalRunState::Running);
    assert!(approval_ledger::ask::redeemed_at(db.conn_for_ledger(), &request).unwrap().is_some());
    assert!(db.undelivered_answers().unwrap().is_empty(), "the approval worker is never offered it");

    db.finish_console_proposal(&request, ProposalOutcome::Done, Some("ctx-1")).unwrap();
    let proposal = db.console_proposal(&request).unwrap().unwrap();
    assert_eq!((proposal.run_state, proposal.result.as_deref()), (ProposalRunState::Done, Some("ctx-1")));
    // The outcome is recorded once.
    assert!(db.finish_console_proposal(&request, ProposalOutcome::Failed, None).is_err());
}

#[test]
fn deny_redeems_and_nothing_runs() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");

    let decided = db.decide_console_proposal(&request, a.owner, false).unwrap();
    assert!(!decided.allowed && decided.payload.is_none());
    assert_eq!(status(&db, &request), ApprovalStatus::Denied);
    assert_eq!(db.console_proposal(&request).unwrap().unwrap().run_state, ProposalRunState::Waiting);
    assert!(approval_ledger::ask::redeemed_at(db.conn_for_ledger(), &request).unwrap().is_some());
    assert!(db.finish_console_proposal(&request, ProposalOutcome::Done, None).is_err(), "a denied proposal never runs");
}

#[test]
fn a_second_decision_is_already_decided_and_runs_nothing() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");
    db.decide_console_proposal(&request, a.owner, true).unwrap();

    assert_eq!(
        refusal(db.decide_console_proposal(&request, a.owner, true)),
        ConsoleRefusal::AlreadyDecided("allowed".into())
    );
    assert_eq!(
        refusal(db.decide_console_proposal(&request, a.owner, false)),
        ConsoleRefusal::AlreadyDecided("allowed".into())
    );
    assert_eq!(status(&db, &request), ApprovalStatus::Allowed);
}

#[test]
fn an_ask_that_is_not_a_proposal_is_not_decided_here() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    assert_eq!(refusal(db.decide_console_proposal("no-such-ask", a.owner, true)), ConsoleRefusal::NotAProposal);
}

#[test]
fn a_new_epoch_abandons_pending_proposals_and_clears_the_stop() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let pending = propose(&db, &a, "one");
    let allowed = propose(&db, &a, "two");
    db.decide_console_proposal(&allowed, a.owner, true).unwrap();

    assert_eq!(db.bump_assist_epoch(a.assist).unwrap(), 2);
    assert_eq!(status(&db, &pending), ApprovalStatus::Abandoned);
    assert_eq!(status(&db, &allowed), ApprovalStatus::Allowed, "a decided ask is left alone");
    assert_eq!(refusal(db.decide_console_proposal(&pending, a.owner, true)), ConsoleRefusal::AlreadyDecided("abandoned".into()));

    db.stop_console_assist(a.assist).unwrap();
    assert!(db.console_assist_for_context(a.assist).unwrap().unwrap().stopped_at.is_some());
    assert_eq!(db.bump_assist_epoch(a.assist).unwrap(), 3);
    let row = db.console_assist_for_owner(a.owner).unwrap().unwrap();
    assert_eq!((row.epoch, row.stopped_at), (3, None));
    // The new epoch takes proposals again.
    let fresh = propose(&db, &a, "three");
    assert_eq!(db.console_proposal(&fresh).unwrap().unwrap().epoch, 3);
}

#[test]
fn stop_abandons_pending_proposals_and_refuses_later_decisions() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");

    db.stop_console_assist(a.assist).unwrap();
    assert_eq!(status(&db, &request), ApprovalStatus::Abandoned);
    assert!(matches!(
        refusal(db.decide_console_proposal(&request, a.owner, true)),
        ConsoleRefusal::AlreadyDecided(_)
    ));
    assert_eq!(db.console_proposal(&request).unwrap().unwrap().run_state, ProposalRunState::Waiting);
}

#[test]
fn restart_abandons_pending_marks_running_unknown_and_stops_every_assist() {
    let db = KernelDb::temporary().unwrap();
    let a = assisted(&db);
    let ws = setup_test_db(&db);
    let other_owner = PrincipalId::new();
    let other_actor = db.ensure_internal_actor(other_owner).unwrap();
    let other = Assisted {
        owner: other_owner, actor: other_actor,
        console: context_in(&db, ws, "other-console"), assist: context_in(&db, ws, "other-assist"),
    };
    db.register_console_assist(other.assist, other.owner, other.console, other.actor).unwrap();

    let running = propose(&db, &a, "running");
    db.decide_console_proposal(&running, a.owner, true).unwrap();
    let pending = propose(&db, &a, "pending");
    let denied = propose(&db, &other, "denied");
    db.decide_console_proposal(&denied, other.owner, false).unwrap();
    let done = propose(&db, &other, "done");
    db.decide_console_proposal(&done, other.owner, true).unwrap();
    db.finish_console_proposal(&done, ProposalOutcome::Done, None).unwrap();

    db.abandon_unresolved_asks_on_restart("kernel restarted").unwrap();

    let state = |id: &str| db.console_proposal(id).unwrap().unwrap().run_state;
    assert_eq!(state(&running), ProposalRunState::Unknown);
    assert_eq!(state(&pending), ProposalRunState::Waiting);
    assert_eq!(status(&db, &pending), ApprovalStatus::Abandoned);
    assert_eq!(state(&denied), ProposalRunState::Waiting);
    assert_eq!(state(&done), ProposalRunState::Done);
    for assist in [a.assist, other.assist] {
        assert!(db.console_assist_for_context(assist).unwrap().unwrap().stopped_at.is_some());
    }
    // Nothing from before the restart can be decided again.
    assert!(db.finish_console_proposal(&running, ProposalOutcome::Done, None).is_err());
}

#[test]
fn the_internal_actor_is_one_per_owner_and_hidden_from_name_lookups() {
    let db = KernelDb::temporary().unwrap();
    let owner = PrincipalId::new();
    let actor = db.ensure_internal_actor(owner).unwrap();
    assert_eq!(db.ensure_internal_actor(owner).unwrap(), actor, "idempotent");
    assert_ne!(db.ensure_internal_actor(PrincipalId::new()).unwrap(), actor);
    assert!(db.is_internal_actor(actor).unwrap());
    assert!(!db.is_internal_actor(owner).unwrap());
    assert_eq!(db.internal_actor_owner(actor).unwrap(), Some(owner));
    assert_eq!(db.internal_actor_owner(owner).unwrap(), None);

    let sheet = db.get_character(actor).unwrap().expect("found by id for turn identity");
    assert_eq!(sheet.name, format!("assist.{}", owner.short()));
    assert!(!sheet.root && sheet.rc_dir.is_none());
    assert!(db.get_character_by_name(&sheet.name).unwrap().is_none());
    for include_retired in [false, true] {
        assert!(db.list_characters(include_retired).unwrap().iter().all(|c| c.principal_id != actor));
    }
}

#[test]
fn a_registered_assist_must_use_the_owners_actor() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let owner = PrincipalId::new();
    let other_actor = db.ensure_internal_actor(PrincipalId::new()).unwrap();
    let (console, assist) = (context_in(&db, ws, "c"), context_in(&db, ws, "a"));
    let err = db.register_console_assist(assist, owner, console, other_actor).unwrap_err();
    assert!(err.to_string().contains("not the internal actor"), "{err}");
    let err = db.register_console_assist(assist, owner, console, owner).unwrap_err();
    assert!(err.to_string().contains("not the internal actor"), "{err}");
}

#[test]
fn insert_character_refuses_the_reserved_prefix() {
    let db = KernelDb::temporary().unwrap();
    let row = CharacterRow {
        principal_id: PrincipalId::new(), name: "assist.abcd1234".into(), created_at: 0, retired_at: None,
        handoff_ctx: None, root_ctx: None, root: false, rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
    };
    let err = db.insert_character(&row).unwrap_err();
    assert!(err.to_string().contains("reserved"), "{err}");
    assert!(db.get_character(row.principal_id).unwrap().is_none());
}

#[test]
fn guardian_listing_does_not_name_an_internal_actor() {
    let db = KernelDb::temporary().unwrap();
    let guardian = PrincipalId::new();
    let actor = db.ensure_internal_actor(PrincipalId::new()).unwrap();
    db.conn.execute(
        "UPDATE characters SET guardian_id = ?1 WHERE principal_id = ?2",
        params![blob_param(guardian.as_bytes()), blob_param(actor.as_bytes())],
    ).unwrap();
    assert!(db.list_characters_using_guardian(guardian).unwrap().is_empty());
}

#[test]
fn everything_survives_a_reopen_of_the_file_and_the_guards_still_hold() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let (owner, actor, assist, allowed, pending, name);
    {
        let db = KernelDb::open(&path).unwrap();
        let a = assisted(&db);
        (owner, actor, assist) = (a.owner, a.actor, a.assist);
        allowed = propose(&db, &a, "one");
        db.decide_console_proposal(&allowed, owner, true).unwrap();
        pending = propose(&db, &a, "two");
        name = db.get_character(actor).unwrap().unwrap().name;
    }
    let db = KernelDb::open(&path).unwrap();

    assert_eq!(db.ensure_internal_actor(owner).unwrap(), actor);
    let row = db.console_assist_for_owner(owner).unwrap().unwrap();
    assert_eq!((row.assist_ctx, row.actor, row.epoch, row.stopped_at), (assist, actor, 1, None));
    let proposal = db.console_proposal(&allowed).unwrap().unwrap();
    assert_eq!(proposal.run_state, ProposalRunState::Running);
    assert_eq!(proposal.digest, payload_digest(&proposal.payload));
    assert_eq!(status(&db, &allowed), ApprovalStatus::Allowed);
    assert_eq!(status(&db, &pending), ApprovalStatus::Pending);

    assert!(db.get_character_by_name(&name).unwrap().is_none());
    assert!(db.list_characters(true).unwrap().iter().all(|c| c.principal_id != actor));
    assert!(db.insert_character(&CharacterRow {
        principal_id: PrincipalId::new(), name: name.clone(), created_at: 0, retired_at: None, handoff_ctx: None,
        root_ctx: None, root: false, rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
    }).is_err());

    assert_eq!(refusal(db.decide_console_proposal(&pending, PrincipalId::new(), true)), ConsoleRefusal::NotOwner);
    assert_eq!(refusal(db.decide_console_proposal(&allowed, owner, true)), ConsoleRefusal::AlreadyDecided("allowed".into()));
    db.conn.execute("UPDATE approval_console_proposals SET payload = '{}' WHERE request_id = ?1", [&pending]).unwrap();
    assert_eq!(refusal(db.decide_console_proposal(&pending, owner, true)), ConsoleRefusal::DigestMismatch);
}

#[test]
fn a_database_from_before_console_assist_gains_its_tables_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let (sheet, ctx);
    {
        let db = KernelDb::open(&path).unwrap();
        let ws = setup_test_db(&db);
        ctx = context_in(&db, ws, "before");
        sheet = CharacterRow {
            principal_id: PrincipalId::new(), name: "before-sheet".into(), created_at: 7, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false, rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
        };
        db.insert_character(&sheet).unwrap();
        db.conn.execute_batch(
            "DROP TABLE approval_console_proposals; DROP TABLE console_assists; DROP TABLE internal_actors;",
        ).unwrap();
    }
    let db = KernelDb::open(&path).unwrap();
    for table in ["internal_actors", "console_assists", "approval_console_proposals"] {
        assert!(KernelDb::has_table(&db.conn, table).unwrap(), "{table} is added on open");
    }
    assert_eq!(db.get_character_by_name("before-sheet").unwrap(), Some(sheet));
    assert!(db.get_context(ctx).unwrap().is_some());

    // The added tables work end to end.
    let a = assisted(&db);
    let request = propose(&db, &a, "scribe");
    assert!(db.decide_console_proposal(&request, a.owner, true).unwrap().allowed);
}

#[test]
fn isolated_prefix_is_case_sensitive_and_matches_owner_lookup() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let mixed = context_in(&db, ws, "Isolated-Case");
    let lower = context_in(&db, ws, "isolated-lower");
    assert_eq!(db.isolated_context_owner(mixed).unwrap(), None);
    assert!(db.isolated_context_owner(lower).unwrap().is_some());
    let listed: Vec<ContextId> = db.isolated_contexts().unwrap().into_iter().map(|(id, _)| id).collect();
    assert!(!listed.contains(&mixed), "SQLite LIKE matched mixed-case Isolated-Case: {listed:?}");
    assert!(listed.contains(&lower));
}
