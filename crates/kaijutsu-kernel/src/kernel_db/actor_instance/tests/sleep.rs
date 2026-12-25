//! Checkpoints preserve the worker, not its conversation or execution lease.

use super::*;
use super::routes::{issuing, rotated, started};
use crate::mcp::{Capability, ContextToolBinding};

mod answers;
mod inbox;
mod receipts;

struct Fixture {
    ws: WorkspaceId,
    console: ContextRow,
    lead: ContextId,
    worker: ContextId,
    sender: ContextId,
    requester: PrincipalId,
    drift: ContextToolBinding,
}

fn fixture(db: &mut KernelDb) -> Fixture {
    let ws = setup_test_db(db);
    let console = console_row(db);
    let chars = seed_characters(db, &["sender", "worker", "lead", "requester"]);
    let lead = started(db, ws, &console, chars[2], "lead");
    let lead_row = db.get_context(lead).unwrap().unwrap();
    let worker = started(db, ws, &lead_row, chars[1], "worker");
    let sender = started(db, ws, &console, chars[0], "sender");
    let mut drift = ContextToolBinding::new();
    drift.grant(Capability::Drift);
    for context in [worker, sender] {
        db.upsert_context_binding(context, &drift).unwrap();
    }
    Fixture { ws, console, lead, worker, sender, requester: chars[3], drift }
}

#[test]
fn dormant_actor_reopens_and_resumes_with_rotated_supervisor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let (id, old, generation, lead_next, performer, drift) = {
        let mut db = KernelDb::open(&path).unwrap();
        let f = fixture(&mut db);
        let before = membership(&db, f.worker).unwrap();
        let performer = db.context_holder(f.worker).unwrap().unwrap();
        let id = db.suspend_actor(f.worker, Some("resume checklist")).unwrap();
        assert_eq!(id, before.0);
        assert!(db.get_context(f.worker).unwrap().unwrap().is_archived());
        assert_eq!(membership(&db, f.worker), None);
        let lead_next = rotated(&db, f.ws, f.lead, "lead-next");
        assert!(!db.get_context(lead_next).unwrap().unwrap().is_archived());
        (id, f.worker, before.2, lead_next, performer, f.drift)
    };
    let db = KernelDb::open(&path).unwrap();
    let resumed = db.resume_actor(id).unwrap();
    assert_eq!((resumed.id, resumed.generation), (id, generation + 1));
    assert_ne!(resumed.current_context, old);
    let row = db.get_context(resumed.current_context).unwrap().unwrap();
    assert_eq!(row.label.as_deref(), Some("worker"));
    assert_eq!(row.performer, Some(performer));
    assert_eq!(db.supervisor_of(resumed.current_context).unwrap(), Some(lead_next));
    let after = db.get_context_binding(resumed.current_context).unwrap().unwrap();
    assert_eq!(after.capabilities(), drift.capabilities());
    assert_eq!(db.get_context(old).unwrap().unwrap().context_state, kaijutsu_types::ContextState::Archived);
    assert!(!after.allows(&Capability::Supervise));
    assert_eq!(membership(&db, old), None);
    assert_eq!(membership(&db, resumed.current_context),
        Some((id, resumed.current_context, generation + 1)));
    let current: i64 = db.conn.query_row(
        "SELECT count(*) FROM actor_memberships WHERE instance_id = ?1 AND current = 1",
        [blob_param(id.0.as_bytes())], |row| row.get(0)).unwrap();
    assert_eq!(current, 1, "one current writer after cold resume");
}

#[test]
fn stale_issuer_fails_on_the_suspended_context_after_resume() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let stale = issuing(&db, f.worker, f.requester);
    db.finish_turn(stale.turn.unwrap(), 2_000, "end_turn").unwrap();
    let id = db.suspend_actor(f.worker, None).unwrap();
    let resumed = db.resume_actor(id).unwrap();
    assert!(db.preview_actor_request(&stale, resumed.current_context).unwrap().is_none());
    assert!(db.reserve_actor_assignment(&stale, resumed.current_context, "late").is_err());
    let old_inv = issuing(&db, f.worker, f.requester);
    assert!(db.preview_actor_request(&old_inv, resumed.current_context).unwrap().is_none());
    let fresh = issuing(&db, resumed.current_context, f.requester);
    assert!(db.preview_actor_request(&fresh, resumed.current_context).unwrap().is_some());
}

#[test]
fn a_reused_label_never_inherits_sleeping_work() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let actor = db.suspend_actor(f.worker, None).unwrap();
    let sibling = started(&db, f.ws, &f.console, db.context_holder(f.worker).unwrap().unwrap(), "worker");
    assert_ne!(db.actor_instance(sibling).unwrap().unwrap().id, actor);
    assert!(db.resume_actor(actor).is_err());
    db.archive_context(sibling).unwrap();
    let resumed = db.resume_actor(actor).unwrap();
    assert_ne!(resumed.current_context, sibling);
    assert_eq!(resumed.id, actor);
}

#[test]
fn racing_wakes_claim_one_fresh_context() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let mut db = KernelDb::open(&path).unwrap();
    let f = fixture(&mut db);
    let actor = db.suspend_actor(f.worker, None).unwrap();
    let other = KernelDb::open(&path).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|s| {
        let wake = |db: KernelDb| { barrier.wait(); db.resume_actor(actor).map_err(|e| e.to_string()) };
        let t = s.spawn(move || wake(other));
        [wake(db), t.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
    let db = KernelDb::open(&path).unwrap();
    let active = db.actor_by_id(actor).unwrap().unwrap();
    assert_eq!(active.current_context, db.resolve_context("worker").unwrap());
    assert_eq!(active.generation, 2);
}

#[test]
fn ordinary_archived_context_is_not_resumable() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let id = membership(&db, f.worker).unwrap().0;
    db.archive_context(f.worker).unwrap();
    assert_eq!(membership(&db, f.worker), None);
    assert!(db.resume_actor(id).is_err());
    assert!(db.retire_actor(id).is_err());
}

#[test]
fn suspend_resume_reject_invalid_states() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let id = membership(&db, f.worker).unwrap().0;
    assert!(db.suspend_actor(f.console.context_id, None).is_err());
    let raw = seed_performed(&db, f.ws, &f.console, f.requester, "raw");
    assert!(db.suspend_actor(raw, None).is_err());
    assert!(db.resume_actor(id).is_err(), "awake actor cannot resume");
    let open = issuing(&db, f.worker, f.requester);
    assert!(db.suspend_actor(f.worker, None).is_err(), "in-flight turn blocks suspension");
    db.finish_turn(open.turn.unwrap(), 2_000, "end_turn").unwrap();
    assert_eq!(db.suspend_actor(f.worker, None).unwrap(), id);
    assert!(db.suspend_actor(f.worker, None).is_err(), "already dormant");
    let resumed = db.resume_actor(id).unwrap();
    assert_eq!(resumed.id, id);
    assert_eq!(db.resolve_context("worker").unwrap(), resumed.current_context);
    assert!(db.resume_actor(id).is_err(), "already awake");
    assert!(db.retire_actor(id).is_err(), "retire works only while dormant");
    let more = seed_characters(&db, &["lead2", "worker2"]);
    let lead2 = started(&db, f.ws, &f.console, more[0], "lead2");
    let lead2_row = db.get_context(lead2).unwrap().unwrap();
    let worker2 = started(&db, f.ws, &lead2_row, more[1], "worker2");
    db.archive_context(lead2).unwrap();
    assert!(db.suspend_actor(worker2, None).is_err(), "supervisor must be live");
}

#[test]
fn retire_refuses_unanswered_assignment() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let inv = issuing(&db, f.sender, f.requester);
    let assignment = db.reserve_actor_assignment(&inv, f.worker, "review").unwrap();
    assert!(assignment.content.contains("review"));
    assert_eq!(db.actor_assignments(&inv).unwrap()[0].state, "queued");
    let id = db.suspend_actor(f.worker, None).unwrap();
    assert!(db.retire_actor(id).is_err(), "unanswered assignment blocks retirement");
    assert_eq!(membership(&db, f.worker), None, "failed retirement keeps dormancy");
}

#[test]
fn retire_refuses_dependent_children_and_succeeds_when_clear() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let child_performer = seed_characters(&db, &["child"])[0];
    let worker_row = db.get_context(f.worker).unwrap().unwrap();
    let child = started(&db, f.ws, &worker_row, child_performer, "child");
    assert!(membership(&db, child).is_some());
    let id = db.suspend_actor(f.worker, None).unwrap();
    assert!(db.retire_actor(id).is_err(), "dependent child blocks retirement");
    let clear_performer = seed_characters(&db, &["clear"])[0];
    let lead_row = db.get_context(f.lead).unwrap().unwrap();
    let clear_worker = started(&db, f.ws, &lead_row, clear_performer, "worker-clear");
    let clear_id = membership(&db, clear_worker).unwrap().0;
    assert_eq!(db.suspend_actor(clear_worker, None).unwrap(), clear_id);
    db.retire_actor(clear_id).unwrap();
    assert!(db.retire_actor(clear_id).is_err(), "already retired");
    assert!(db.resume_actor(clear_id).is_err(), "retired actor cannot resume");
    assert!(db.get_context(clear_worker).unwrap().unwrap().is_archived());
}
