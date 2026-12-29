//! Wake an idle model reviewer for answerable pending asks.
//!
//! `approval_resume` already subscribes to `ledger.changed` and scans the
//! ledger on a bounded interval. This module is the reviewer-side complement:
//! a pending ask that addresses a model reviewer must not sit unseen just
//! because the reviewer has no beat watch. The scan wakes only a live model
//! context performed by the ask's assigned reviewer, coalescing all waiting
//! ask ids for that context into one kernel-authored notice that names no ask
//! body or description.
//!
//! Dedupe here is local to this worker, keyed by `(reviewer, ask id)`.
//! There is no trusted structured delivery record shared with a review watch,
//! and text matching, history scans, or track-name heuristics would be false
//! evidence. A reviewer whose separate watch tick already woke it can
//! therefore still receive one kernel wake; a later shared structured
//! delivery record can replace the local tracking.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use kaijutsu_types::{BlockId, ContextId, PrincipalId, TurnId};

use crate::Kernel;

/// A wake whose turn was admitted but has not yet been shown to start.
///
/// Admission only queues startup; quiesce or another startup error can still
/// end it before a turn record exists. Keeping the turn id lets a later scan
/// tell a started turn from a failed one and retry with the same notice.
struct AcceptedWake {
    context: ContextId,
    reviewer: PrincipalId,
    ids: Vec<String>,
    notice: BlockId,
}

/// What one delivery scan remembers between ledger events and periodic ticks.
#[derive(Default)]
pub(crate) struct Tracker {
    /// `(reviewer, ask id)` already accepted by a turn, even across rotation.
    notified: HashSet<(PrincipalId, String)>,
    /// Failed startups follow the ask across rotations and changing batches.
    failures: HashMap<(PrincipalId, String), u8>,
    /// Notices written to a context log but not yet started by a turn.
    pending: HashMap<(ContextId, PrincipalId), (Vec<String>, BlockId)>,
    /// Admitted wakes awaiting proof that their turn started.
    accepted: HashMap<TurnId, AcceptedWake>,
    faults: Faults,
}

/// What a scan could not read or write.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Fault {
    Quiesce,
    Generation,
    Asks,
    Ask(String),
    Turn(TurnId),
    Seat(ContextId, &'static str),
}

/// The faults already logged, by their error. A scan runs about once a
/// second, so a fault that persists is logged once, and again only when its
/// error changes or after it cleared.
#[derive(Default)]
struct Faults(HashMap<Fault, String>);

impl Faults {
    fn report(&mut self, fault: Fault, what: &str, error: impl std::fmt::Display) {
        let error = error.to_string();
        if self.0.get(&fault) != Some(&error) {
            tracing::error!(%error, subject = ?fault, "reviewer wake: {what}");
            self.0.insert(fault, error);
        }
    }

    /// The value of `result`, reporting its error or clearing the fault.
    fn check<T, E: std::fmt::Display>(&mut self, fault: Fault, what: &str, result: Result<T, E>) -> Option<T> {
        match result {
            Ok(value) => {
                self.0.remove(&fault);
                Some(value)
            }
            Err(error) => {
                self.report(fault, what, error);
                None
            }
        }
    }
}

/// Never select a context by character alone. Multiple seats can share a
/// performer. Walk the asking context's current supervision chain, including
/// any rotation or escalation, to the nearest matching live model seat. A
/// legacy console is refused. `Ok(None)` means no seat takes the ask; an
/// `Err` means the database could not say, and nobody is woken.
fn target(
    db: &crate::kernel_db::KernelDb,
    ask: &approval_ledger::types::ApprovalRow,
) -> crate::kernel_db::KernelDbResult<Option<ContextId>> {
    use approval_ledger::types::Origin;
    use kaijutsu_types::ContextState;
    if !matches!(ask.origin, Origin::ShellGate | Origin::Hook | Origin::KjVerb | Origin::Refusal)
        || ask.expires_at.is_some_and(|end| end <= kaijutsu_types::now_millis() as i64)
    { return Ok(None); }
    let principal = |id: Option<&[u8]>| id.and_then(PrincipalId::try_from_slice);
    let (Some(reviewer), Some(actor)) = (principal(ask.reviewer_id.as_deref()), principal(ask.actor_id.as_deref())) else {
        return Ok(None);
    };
    if reviewer == actor || reviewer == PrincipalId::system() { return Ok(None); }
    let Some(character) = db.get_character(reviewer)? else { return Ok(None) };
    if character.root || character.retired_at.is_some() { return Ok(None); }
    let Some(source) = ContextId::try_from_slice(&ask.context_id) else { return Ok(None) };
    let Some(mut row) = db.get_context(source)? else { return Ok(None) };
    let mut seen = HashSet::new();
    if row.is_archived() || row.context_state != ContextState::Live || row.performer == Some(reviewer) { return Ok(None); }
    while seen.insert(row.context_id) {
        if row.performer == Some(reviewer) {
            if row.context_state != ContextState::Live || row.is_archived() || row.paused_at.is_some() { return Ok(None); }
            if db.is_console(row.context_id)? { return Ok(None); }
            return Ok(db.context_slot(row.context_id, "model")?.map(|_| row.context_id));
        }
        let Some(supervisor) = row.supervisor_ctx else { return Ok(None) };
        let Some(next) = db.get_context(supervisor)? else { return Ok(None) };
        row = next;
    }
    Ok(None)
}

/// Use the approval worker's periodic tick as well as ledger events: becoming
/// idle or rotating need not change the ledger. Never decide or claim an ask.
pub(crate) fn scan(kernel: &Arc<Kernel>, tracker: &mut Tracker) {
    use super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};
    let mut groups = HashMap::<(ContextId, PrincipalId), Vec<String>>::new();
    let mut live = HashSet::new();
    let generation = {
        let db = kernel.kernel_db().lock();
        let Some(None) = tracker.faults.check(Fault::Quiesce, "the quiesce flag was not read", db.quiesce_state()) else { return };
        // Admission only queued startup. A turn that wrote its durable record
        // started; one whose lease is gone without a record (or with the
        // `not_started` close) failed before running and must retry.
        let mut started = Vec::new();
        let mut retry = Vec::new();
        for (turn_id, wake) in &tracker.accepted {
            // An open row can still close as not_started. Wait for the lease
            // to drop before treating the persisted outcome as final.
            if kernel.turn_in_flight(wake.context) { continue; }
            match tracker.faults.check(Fault::Turn(*turn_id), "the turn record was not read", db.get_turn(*turn_id)) {
                Some(Some(row)) if row.stop_reason.as_deref() != Some("not_started") => started.push(*turn_id),
                Some(_) if !kernel.turn_in_flight(wake.context) => retry.push(*turn_id),
                _ => {}
            }
        }
        for turn_id in started {
            let Some(wake) = tracker.accepted.remove(&turn_id) else { continue };
            let seat = (wake.context, wake.reviewer);
            if tracker.pending.get(&seat).is_some_and(|(_, block)| *block == wake.notice) {
                tracker.pending.remove(&seat);
            }
        }
        for turn_id in retry {
            let Some(wake) = tracker.accepted.remove(&turn_id) else { continue };
            for ask_id in &wake.ids {
                // Each failed startup can write an Error block and run rc.
                // After two retries leave the key suppressed until settlement.
                let key = (wake.reviewer, ask_id.clone());
                let failures = tracker.failures.entry(key.clone()).or_default();
                *failures += 1;
                if *failures < 3 {
                    tracker.notified.remove(&key);
                }
            }
        }
        let current = approval_ledger::generation::current(db.conn_for_ledger());
        let Some(generation) = tracker.faults.check(Fault::Generation, "the ledger generation was not read", current) else { return };
        let Some(asks) = tracker.faults.check(Fault::Asks, "pending asks were not listed", db.list_pending_asks()) else { return };
        for ask in asks {
            let Some(reviewer) = ask.reviewer_id.as_deref().and_then(PrincipalId::try_from_slice) else { continue };
            let key = (reviewer, ask.request_id.clone());
            if !tracker.notified.contains(&key) {
                let seat = target(&db, &ask);
                let fault = Fault::Ask(ask.request_id.clone());
                if let Some(Some(ctx)) = tracker.faults.check(fault, "no seat was chosen", seat) {
                    groups.entry((ctx, reviewer)).or_default().push(ask.request_id);
                }
            }
            live.insert(key);
        }
        generation
    };
    tracker.faults.0.retain(|fault, _| match fault {
        Fault::Ask(id) => live.iter().any(|(_, ask)| ask == id),
        Fault::Turn(turn) => tracker.accepted.contains_key(turn),
        Fault::Seat(context, _) => groups.keys().any(|(seat, _)| seat == context),
        Fault::Quiesce | Fault::Generation | Fault::Asks => true,
    });
    tracker.notified.retain(|key| live.contains(key));
    tracker.failures.retain(|key, _| live.contains(key));
    let held: HashSet<(ContextId, PrincipalId, BlockId)> = tracker.accepted.values()
        .map(|wake| (wake.context, wake.reviewer, wake.notice)).collect();
    tracker.pending.retain(|seat, (ids, block)| {
        groups.get(seat) == Some(ids) || held.contains(&(seat.0, seat.1, *block))
    });
    for (seat @ (ctx, reviewer), ids) in groups {
        if kernel.turn_in_flight(ctx) { continue; }
        // A hold answers `Err` both when it holds and when it could not read,
        // so a held seat is read again to tell which. The assist hold's first
        // read is the context row, which `target` has already read.
        if kernel.client_placement_hold(ctx).is_err() {
            let read = kernel.kernel_db().lock().context_placement(ctx);
            tracker.faults.check(Fault::Seat(ctx, "placement"), "the context's placement was not read", read);
            continue;
        }
        if super::console_assist::assist_hold(kernel, ctx).is_err() { continue; }
        if kernel.refusal_hold(ctx).is_err() {
            let read = kernel.kernel_db().lock().last_turn_was_refused(ctx);
            tracker.faults.check(Fault::Seat(ctx, "refusal"), "the last turn was not read", read);
            continue;
        }
        let Ok(slot) = kernel.reserve_background_admitted_slot() else { break };
        let Ok(admission) = kernel.admit_context(ctx) else { continue };
        if !kernel.blocks().contains(ctx)
            && tracker.faults.check(Fault::Seat(ctx, "load"), "the context did not load", kernel.blocks().load_one_from_db(ctx)).is_none()
        {
            continue;
        }
        let Some(tail) = kernel.blocks().last_block_id(ctx) else { continue };
        {
            let db = kernel.kernel_db().lock();
            let quiesce = tracker.faults.check(Fault::Quiesce, "the quiesce flag was not read", db.quiesce_state());
            let current = approval_ledger::generation::current(db.conn_for_ledger());
            let current = tracker.faults.check(Fault::Generation, "the ledger generation was not read", current);
            if !matches!(quiesce, Some(None)) || current != Some(generation) { break; }
        }
        let message = format!("Pending approval asks: {}. Inspect each with `kj ledger show '<id>'` before deciding.", ids.join(", "));
        let block = match tracker.pending.get(&seat) {
            Some((_, block)) => *block,
            None => {
                let written = kernel.blocks().insert_block_as(ctx, None, Some(&tail), Role::System,
                    BlockKind::Notification, message.clone(), Status::Done, ContentType::Plain,
                    Some(PrincipalId::system()));
                let Some(block) = tracker.faults.check(Fault::Seat(ctx, "notice"), "the notice was not written", written) else { continue };
                kernel.turns().conversations().evict(ctx);
                tracker.pending.insert(seat, (ids.clone(), block));
                block
            }
        };
        let request = TurnRequest { context_id: ctx, after_block_id: block, content: message,
            principal_id: PrincipalId::system(), continuation_epoch: None, score: None };
        let requested = kernel.request_turn_if_idle_admitted(request, slot, admission);
        if let Some(TurnAdmission::Accepted { turn_id, .. }) =
            tracker.faults.check(Fault::Seat(ctx, "request"), "the turn was not requested", requested)
        {
            tracker.notified.extend(ids.iter().cloned().map(|id| (reviewer, id)));
            tracker.accepted.insert(turn_id, AcceptedWake {
                context: ctx, reviewer, ids, notice: block,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use kaijutsu_types::{BlockKind, BlockSnapshot, ContentType, ContextId, PrincipalId, Role, Status, TurnId};
    use approval_ledger::types::{NewAsk, Origin};

    use crate::flows::TurnFlow;
    use crate::kj::KjDispatcher;
    use crate::kernel_db::{CharacterRow, PersistedAttachment, PersistedTrack};
    use crate::kj::test_helpers::{
        register_context, register_context_with_model, register_root_context, test_dispatcher_persistent,
        test_reviewer_principal,
    };
    use crate::llm::{MockClient, Provider};

    struct Rig {
        d: Arc<KjDispatcher>,
        root: ContextId,
        reviewer: PrincipalId,
        reviewer_ctx: ContextId,
        lane: ContextId,
        actor: PrincipalId,
    }

    fn seed_conversation(d: &KjDispatcher, context: ContextId, principal: PrincipalId, text: &str) {
        d.block_store()
            .create_document(context, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block_as(
                context, None, None, Role::User, BlockKind::Text, text.to_string(),
                Status::Done, ContentType::Plain, Some(principal),
            )
            .unwrap();
    }

    /// A live, non-console model seat under `parent`, with a committed block so
    /// a wake that slipped through would leave a notice and a turn request.
    fn model_seat(h: &Rig, label: &str, parent: ContextId) -> (PrincipalId, ContextId) {
        let reviewer = PrincipalId::new();
        let seat = register_context_with_model(&h.d, Some(label), Some(parent), reviewer, &["model"]);
        seed_conversation(&h.d, seat, reviewer, "seat ready");
        (reviewer, seat)
    }

    /// An asking lane under `senpai`, performed by `h.actor`.
    fn lane_under(h: &Rig, label: &str, supervisor: ContextId) -> ContextId {
        let lane = register_context(&h.d, Some(label), Some(supervisor), h.actor);
        h.d.kernel_db().lock().assign_stand_in_character(lane, h.actor).unwrap();
        seed_conversation(&h.d, lane, h.actor, "lane ready");
        lane
    }

    fn try_target_for(h: &Rig, request_id: &str) -> crate::kernel_db::KernelDbResult<Option<ContextId>> {
        let db = h.d.kernel_db().lock();
        let ask = db.list_pending_asks().unwrap().into_iter()
            .find(|ask| ask.request_id == request_id)
            .expect("the ask is pending");
        target(&db, &ask)
    }

    fn target_for(h: &Rig, request_id: &str) -> Option<ContextId> {
        try_target_for(h, request_id).unwrap()
    }

    async fn rig() -> Rig {
        let d = Arc::new(test_dispatcher_persistent().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("ok"))));

        let root = register_root_context(&d);
        let reviewer = PrincipalId::new();
        let actor = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            for (principal_id, name, rc_dir) in [(reviewer, "reviewer", "senpai"), (actor, "worker", "kohai")] {
                db.insert_character(&CharacterRow {
                    rc_dir: Some(rc_dir.into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id, name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
            db.seed_test_slot_entries(reviewer, &[("model", "mock", "mock-model")]).unwrap();
        }
        let reviewer_ctx = register_context(&d, Some("reviewer"), Some(root), reviewer);
        d.kernel_db().lock().assign_stand_in_character(reviewer_ctx, reviewer).unwrap();
        seed_conversation(&d, reviewer_ctx, reviewer, "reviewer ready");
        let lane = register_context(&d, Some("lane"), Some(reviewer_ctx), actor);
        d.kernel_db().lock().assign_stand_in_character(lane, actor).unwrap();
        Rig { d, root, reviewer, reviewer_ctx, lane, actor }
    }

    fn add_ask(rig: &Rig, reviewer: PrincipalId, origin: Origin, description: &str) -> String {
        add_ask_at(rig, rig.lane, rig.actor, reviewer, origin, description)
    }

    fn add_ask_at(
        rig: &Rig, context: ContextId, actor: PrincipalId, reviewer: PrincipalId,
        origin: Origin, description: &str,
    ) -> String {
        let db = rig.d.kernel_db().lock();
        db.create_approval_ask(&NewAsk {
            context_id: context.as_bytes().to_vec(),
            actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(),
            principal_id: actor.as_bytes().to_vec(),
            origin, instance: Some("builtin.kj".into()), tool: Some("shell_write".into()), hook_id: None,
            description: description.into(), statements: vec![], authorized_label: None, rc_run_id: None,
            expires_at: None, options: vec![], signals: vec![], cwd: None, exec_source: None, exec_stdin: None,
            continuation_epoch: None, env: vec![],
        }, false).unwrap()
    }

    fn wake_notices(d: &KjDispatcher, context: ContextId) -> Vec<BlockSnapshot> {
        d.block_store().block_snapshots(context).unwrap_or_default().into_iter()
            .filter(|b| b.role == Role::System && b.kind == BlockKind::Notification
                && b.id.principal_id == PrincipalId::system()
                && b.content.contains("Pending approval asks"))
            .collect()
    }

    fn requested_contexts(events: &mut crate::flows::Subscription<TurnFlow>) -> Vec<ContextId> {
        let mut requested = Vec::new();
        while let Some(event) = events.try_recv() {
            if let TurnFlow::Requested { context_id, .. } = event.payload {
                requested.push(context_id);
            }
        }
        requested
    }

    fn requested_for(events: &mut crate::flows::Subscription<TurnFlow>, context: ContextId) -> bool {
        requested_contexts(events).contains(&context)
    }

    /// A kernel database that cannot be read is not "no reviewer seat": the
    /// scan says which ask it could not place.
    ///
    /// Falsified by a scan that wakes nobody and logs nothing.
    #[tokio::test]
    async fn an_unreadable_reviewer_seat_is_logged() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "ask");
        h.d.kernel_db().lock().conn_for_ledger()
            .execute_batch("ALTER TABLE context_slots RENAME TO unreadable_slots")
            .unwrap();
        crate::test_logs::pin_interest();
        let (logs, guard) = crate::test_logs::capture_logs();
        scan(kernel, &mut Tracker::default());
        drop(guard);
        let logs = logs.text();
        assert!(logs.contains("reviewer wake") && logs.contains(&request_id), "{logs}");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A fault that persists is logged once per ask, not on every scan, and
    /// again when the error changes.
    ///
    /// Falsified by a second line for the same error, or none for a new one.
    #[tokio::test]
    async fn a_persistent_fault_is_logged_once_until_it_changes() {
        let h = rig().await;
        let kernel = h.d.kernel();
        add_ask(&h, h.reviewer, Origin::ShellGate, "ask");
        let sql = |sql: &str| h.d.kernel_db().lock().conn_for_ledger().execute_batch(sql).unwrap();
        sql("ALTER TABLE context_slots RENAME TO unreadable_slots");
        crate::test_logs::pin_interest();
        let (logs, guard) = crate::test_logs::capture_logs();
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        scan(kernel, &mut tracker);
        let lines = |needle: &str| logs.text().lines().filter(|line| line.contains(needle)).count();
        assert_eq!(lines("no seat was chosen"), 1, "{}", logs.text());

        sql("ALTER TABLE unreadable_slots RENAME TO context_slots");
        {
            let mut db = h.d.kernel_db().lock();
            db.set_character_console_ctx(test_reviewer_principal(), Some(h.reviewer_ctx)).unwrap();
            db.conn_for_test_mut().execute(
                "UPDATE characters SET console_ctx = ?1 WHERE principal_id = ?2",
                rusqlite::params![h.reviewer_ctx.as_bytes().to_vec(), h.actor.as_bytes().to_vec()],
            ).unwrap();
        }
        scan(kernel, &mut tracker);
        scan(kernel, &mut tracker);
        drop(guard);
        assert_eq!(lines("no seat was chosen"), 2, "{}", logs.text());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A refusal hold that could not be read is told from one that holds: the
    /// scan logs it, once.
    ///
    /// Falsified by no line, or one per scan.
    #[tokio::test]
    async fn an_unreadable_hold_is_logged_once() {
        let h = rig().await;
        let kernel = h.d.kernel();
        add_ask(&h, h.reviewer, Origin::ShellGate, "ask");
        h.d.kernel_db().lock().conn_for_ledger()
            .execute_batch("ALTER TABLE turns RENAME TO unreadable_turns")
            .unwrap();
        crate::test_logs::pin_interest();
        let (logs, guard) = crate::test_logs::capture_logs();
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        scan(kernel, &mut tracker);
        drop(guard);
        let logs = logs.text();
        assert_eq!(logs.lines().filter(|line| line.contains("the last turn was not read")).count(), 1, "{logs}");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// One pending ask wakes an idle reviewer with no watch once, carrying only
    /// its id and never its description's body.
    #[tokio::test]
    async fn pending_ask_wakes_idle_reviewer_with_ids_only_and_no_repeat() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "SECRET-BODY-MUST-NOT-LEAK");
        let mut tracker = Tracker::default();

        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).contains(&h.reviewer_ctx), "idle reviewer must be woken");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1, "one coalesced notice: {notices:?}");
        assert!(notices[0].content.contains(&request_id), "{}", notices[0].content);
        assert!(!notices[0].content.contains("SECRET-BODY-MUST-NOT-LEAK"), "IDs only: {}", notices[0].content);

        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).is_empty(), "a pending ask must not wake again");
        assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1, "no duplicate notice");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Pending shell_gate, hook, kj_verb, and refusal asks for one reviewer
    /// become one notice and one turn, with all their ids.
    #[tokio::test]
    async fn multiple_pending_asks_coalesce_into_one_wake() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let first = add_ask(&h, h.reviewer, Origin::ShellGate, "first body");
        let second = add_ask(&h, h.reviewer, Origin::Hook, "second body");
        let third = add_ask(&h, h.reviewer, Origin::KjVerb, "third body");
        let fourth = add_ask(&h, h.reviewer, Origin::Refusal, "fourth body");
        let mut tracker = Tracker::default();

        scan(kernel, &mut tracker);
        assert_eq!(requested_contexts(&mut events), vec![h.reviewer_ctx]);
        let mut notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1, "asks for one reviewer coalesce into one notice: {notices:?}");
        let content = notices.pop().unwrap().content;
        for id in [&first, &second, &third, &fourth] {
            assert!(content.contains(id), "{content}");
        }
        assert!(
            !content.contains("first body")
                && !content.contains("second body")
                && !content.contains("third body")
                && !content.contains("fourth body"),
            "{content}"
        );
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A provider refusal ask opened by `open_refusal_ask` wakes the idle model
    /// reviewer once with IDs only (never the ask body), and never wakes a
    /// person's root console.
    #[tokio::test]
    async fn refusal_ask_wakes_idle_model_reviewer_with_ids_only() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let turn = TurnId::new();
        {
            let db = h.d.kernel_db().lock();
            db.begin_turn(&crate::TurnStart {
                turn_id: turn, context_id: h.lane, performer: h.actor,
                role: "model".into(), provider: "mock".into(), model: "mock-model".into(), started_at: 1_000,
            }).unwrap();
            db.finish_turn(turn, 2_000, "refused").unwrap();
        }
        let request_id = kernel.open_refusal_ask(h.lane, turn).unwrap().expect("a refusal opens an ask");
        assert_eq!(target_for(&h, &request_id), Some(h.reviewer_ctx));

        let human_lane = register_context(&h.d, Some("human-refused-lane"), Some(h.root), h.actor);
        h.d.kernel_db().lock().assign_stand_in_character(human_lane, h.actor).unwrap();
        let human_turn = TurnId::new();
        {
            let db = h.d.kernel_db().lock();
            db.begin_turn(&crate::TurnStart {
                turn_id: human_turn, context_id: human_lane, performer: h.actor,
                role: "model".into(), provider: "mock".into(), model: "mock-model".into(), started_at: 3_000,
            }).unwrap();
            db.finish_turn(human_turn, 4_000, "refused").unwrap();
        }
        let human_ask = kernel.open_refusal_ask(human_lane, human_turn).unwrap().expect("a root-reviewed refusal opens an ask");
        assert_eq!(target_for(&h, &human_ask), None, "a person's root console is never woken");

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert_eq!(requested_contexts(&mut events), vec![h.reviewer_ctx], "idle model reviewer must be woken for a refusal ask");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1, "one notice: {notices:?}");
        assert!(notices[0].content.contains(&request_id), "{}", notices[0].content);
        assert!(!notices[0].content.contains("declined") && !notices[0].content.contains("kj context rotate"),
            "IDs only, never the ask body: {}", notices[0].content);
        assert!(wake_notices(&h.d, h.root).is_empty(), "root console gets no notice");

        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).is_empty(), "a pending refusal ask must not wake again");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Only the ask's assigned reviewer is woken: unrelated reviewers,
    /// self-confirmations, and retired characters stay asleep.
    #[tokio::test]
    async fn only_the_assigned_reviewer_is_woken() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let _ = add_ask(&h, h.reviewer, Origin::ShellGate, "assigned");
        let _self_confirm = add_ask(&h, h.actor, Origin::ShellGate, "own work");

        // Another live model seat of the same reviewer, off the ask's chain:
        // the walk must select the nearest chain seat, not every seat of the character.
        let second_seat = register_context(&h.d, Some("second-seat"), Some(h.root), h.reviewer);
        h.d.kernel_db().lock().assign_stand_in_character(second_seat, h.reviewer).unwrap();
        seed_conversation(&h.d, second_seat, h.reviewer, "second seat ready");

        // A pending ask whose chain carries another reviewer's live model seat:
        // that seat is not the ask's assigned reviewer.
        let (_other, other_ctx) = model_seat(&h, "other-reviewer", h.root);
        let other_lane = lane_under(&h, "other-lane", other_ctx);
        let _other_lane_ask = add_ask_at(&h, other_lane, h.actor, h.reviewer, Origin::ShellGate, "not on this chain");
        let retired = PrincipalId::new();
        {
            let db = h.d.kernel_db().lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("senpai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: retired, name: "retired-reviewer".into(), created_at: 0, retired_at: Some(1),
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let _retired_ask = add_ask(&h, retired, Origin::ShellGate, "retired");

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let requested = requested_contexts(&mut events);
        assert_eq!(requested, vec![h.reviewer_ctx],
            "only the assigned reviewer's nearest chain seat wakes: {requested:?}");
        assert!(wake_notices(&h.d, second_seat).is_empty(), "another seat of the same reviewer stays asleep");
        assert!(wake_notices(&h.d, other_ctx).is_empty(), "an unassigned reviewer stays asleep");
        assert!(wake_notices(&h.d, h.lane).is_empty(), "the asking context gets no notice");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A person (root reviewer), legacy console, client-driven context,
    /// ConsoleAssist, and out-of-scope origins all sit on the asking context's
    /// supervision chain; none is driven or written to.
    #[tokio::test]
    async fn never_wakes_console_person_client_assist_or_out_of_scope_asks() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        seed_conversation(&h.d, h.root, test_reviewer_principal(), "root ready");

        // A person (root reviewer) reached through a real supervisor edge.
        let human_lane = register_context(&h.d, Some("human-lane"), Some(h.root), h.actor);
        h.d.kernel_db().lock().assign_stand_in_character(human_lane, h.actor).unwrap();
        let _human_ask = add_ask_at(&h, human_lane, h.actor, test_reviewer_principal(), Origin::ShellGate, "SECRET-CONSOLE-BODY");

        // Out-of-scope origins addressed to an otherwise wakable model reviewer.
        for origin in [Origin::ConsoleAssist, Origin::Board, Origin::HookResult, Origin::Drift] {
            let what = format!("{origin:?}");
            let id = add_ask(&h, h.reviewer, origin, "out of scope");
            assert_eq!(target_for(&h, &id), None, "{what} is out of scope");
        }

        // A real console assist context as the chain seat.
        let model = h.d.kernel_db().lock().get_character_model(h.reviewer).unwrap()
            .expect("the reviewer has a model");
        let origin = crate::runtime::console_assist::HumanOrigin::for_test(test_reviewer_principal());
        let assist_ctx = crate::runtime::console_assist::ensure_child(kernel, &origin, h.root, model)
            .expect("console assist child");
        let assist_actor = h.d.kernel_db().lock().console_assist_for_context(assist_ctx).unwrap()
            .expect("assist registration").actor;
        let assist_lane = lane_under(&h, "assist-lane", assist_ctx);
        let assist_id = add_ask_at(&h, assist_lane, h.actor, assist_actor, Origin::ShellGate, "assist work");
        assert_eq!(target_for(&h, &assist_id), Some(assist_ctx),
            "the assist seat is reached and only the assist hold keeps it asleep");

        // A client-driven reviewer context as the chain seat.
        let client_reviewer = PrincipalId::new();
        {
            let db = h.d.kernel_db().lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("senpai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: client_reviewer, name: "client-reviewer".into(), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let client_seat = register_context(&h.d, Some("client-seat"), Some(h.root), client_reviewer);
        h.d.kernel_db().lock().write_context_character_client(client_seat, client_reviewer, Some(h.root)).unwrap();
        seed_conversation(&h.d, client_seat, client_reviewer, "client seat ready");
        assert_eq!(h.d.kernel_db().lock().context_placement(client_seat).unwrap(),
            crate::kernel_db::ContextPlacement::Client);
        let client_lane = lane_under(&h, "client-lane", client_seat);
        let client_id = add_ask_at(&h, client_lane, h.actor, client_reviewer, Origin::ShellGate, "client work");
        assert_eq!(target_for(&h, &client_id), None, "a client-driven context is no model turn target");

        // A legacy console (`console_ctx`) performed by a live model as the chain seat.
        let (legacy_reviewer, legacy_seat) = model_seat(&h, "legacy-seat", h.root);
        let legacy_lane = lane_under(&h, "legacy-lane", legacy_seat);
        let legacy_id = add_ask_at(&h, legacy_lane, h.actor, legacy_reviewer, Origin::ShellGate, "legacy console work");
        h.d.kernel_db().lock().set_character_console_ctx(test_reviewer_principal(), Some(legacy_seat)).unwrap();
        assert!(h.d.kernel_db().lock().is_console(legacy_seat).unwrap(), "the seat is a legacy console");
        assert_eq!(target_for(&h, &legacy_id), None, "a legacy console seat is never a wake target");

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let requested = requested_contexts(&mut events);
        assert!(requested.is_empty(), "no negative subject may wake: {requested:?}");
        for ctx in [h.reviewer_ctx, h.root, human_lane, assist_ctx, client_seat, legacy_seat] {
            assert!(wake_notices(&h.d, ctx).is_empty(), "no notice may be written to {ctx}");
        }
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A busy reviewer is left alone; the idle rescan wakes once with one notice.
    #[tokio::test]
    async fn busy_reviewer_is_woken_by_the_idle_rescan() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "busy body");
        let lease = kernel.turns().begin(h.reviewer_ctx);
        kernel.turns().open_ingress(h.reviewer_ctx, lease.id(), lease.interrupt());

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).is_empty(), "busy target takes no second turn");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "busy target gets no notice yet");
        assert!(kernel.turns().pending_inputs(h.reviewer_ctx, lease.id()).is_empty());
        let _ = kernel.turns().close_ingress(h.reviewer_ctx, lease.id());
        drop(lease);

        scan(kernel, &mut tracker);
        assert_eq!(requested_contexts(&mut events), vec![h.reviewer_ctx], "the idle rescan wakes the reviewer");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].content.contains(&request_id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A resolved ask is pruned; a replacement ask wakes again.
    #[tokio::test]
    async fn resolved_ask_is_pruned_and_a_replacement_wakes() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let first = add_ask(&h, h.reviewer, Origin::ShellGate, "old request");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert_eq!(requested_contexts(&mut events), vec![h.reviewer_ctx]);
        approval_ledger::decide::cancel(
            h.d.kernel_db().lock().conn_for_ledger(), &first, h.actor.as_bytes(),
        ).unwrap();
        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).is_empty(), "the closed ask does not wake again");

        // Cancelling an ask does not end the mock reviewer's first turn.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while kernel.turn_in_flight(h.reviewer_ctx) { tokio::task::yield_now().await; }
        }).await.expect("first reviewer turn settles");
        let replacement = add_ask(&h, h.reviewer, Origin::ShellGate, "new request");
        scan(kernel, &mut tracker);
        assert_eq!(requested_contexts(&mut events), vec![h.reviewer_ctx],
            "a new ask wakes after the old one closes");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 2, "one notice per wake: {notices:?}");
        assert!(notices[1].content.contains(&replacement));
        assert!(!notices[1].content.contains(&first), "the closed ask is not repeated");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Rotation moves a pending ask to the live successor: the archived
    /// predecessor gets no wake, the successor gets one.
    #[tokio::test]
    async fn rotation_wakes_the_live_successor_not_the_archived_predecessor() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "rotated request");
        let successor = register_context(&h.d, None, Some(h.root), h.reviewer);
        h.d.kernel_db().lock().assign_stand_in_character(successor, h.reviewer).unwrap();
        seed_conversation(&h.d, successor, h.reviewer, "successor ready");

        kernel.kernel_db().lock().commit_rotation(h.reviewer_ctx, successor).unwrap();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let requested = requested_contexts(&mut events);
        assert_eq!(requested, vec![successor], "the rotated reviewer wakes on the live successor only");
        assert!(!requested.contains(&h.reviewer_ctx), "the archived predecessor stays silent");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty());
        assert_eq!(wake_notices(&h.d, successor).len(), 1);
        assert!(wake_notices(&h.d, successor)[0].content.contains(&request_id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn rotation_does_not_replay_a_wake_already_accepted_by_the_reviewer() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let id = add_ask(&h, h.reviewer, Origin::ShellGate, "already delivered");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(tracker.notified.contains(&(h.reviewer, id.clone())));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while kernel.turn_in_flight(h.reviewer_ctx) { tokio::task::yield_now().await; }
        }).await.expect("first reviewer turn settles");
        let successor = register_context(&h.d, None, Some(h.root), h.reviewer);
        kernel.kernel_db().lock().assign_stand_in_character(successor, h.reviewer).unwrap();
        seed_conversation(&h.d, successor, h.reviewer, "successor ready");
        kernel.kernel_db().lock().commit_rotation(h.reviewer_ctx, successor).unwrap();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).is_empty(), "the accepted wake is not replayed on the successor");
        assert!(wake_notices(&h.d, successor).is_empty());
        assert!(kernel.kernel_db().lock().list_pending_asks().unwrap().iter().any(|a| a.request_id == id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A playing track, even one named like a watch, is not trusted evidence
    /// that a review watcher delivered the ask: the kernel still wakes once.
    #[tokio::test]
    async fn a_playing_track_name_is_not_delivery_evidence() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        {
            let db = h.d.kernel_db().lock();
            db.upsert_track(&PersistedTrack {
                track_id: "astra-watch".into(), period_ms: 1_000, beats_per_phrase: 64,
                playhead_tick: None, playing: true, score_context_id: None, clock_kind: "system".into(),
            }).unwrap();
            db.upsert_attachment(&PersistedAttachment {
                track_id: "astra-watch".into(), context_id: h.reviewer_ctx,
                wakeup_every: 60, rotate_every_phrases: None, ooda_armed: false,
            }).unwrap();
        }
        let _ask = add_ask(&h, h.reviewer, Origin::ShellGate, "played request");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).contains(&h.reviewer_ctx), "a track name must not suppress the wake");
        assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// The kernel wake requests the turn as system, keeps the reviewer as
    /// the context's performer, and grants no binding or authority change.
    #[tokio::test]
    async fn wake_uses_system_requester_without_changing_reviewer_authority() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let before = h.d.kernel_db().lock().binding_generation(h.reviewer_ctx);
        let _ask = add_ask(&h, h.reviewer, Origin::ShellGate, "attributed request");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let event = events.try_recv().expect("the wake requests a turn");
        let principal = match &event.payload {
            TurnFlow::Requested { context_id, principal_id, .. } if *context_id == h.reviewer_ctx => *principal_id,
            other => panic!("unexpected turn event: {other:?}"),
        };
        assert_eq!(principal, PrincipalId::system(), "the kernel wake is attributed to system");
        let db = h.d.kernel_db().lock();
        assert_eq!(db.get_context(h.reviewer_ctx).unwrap().unwrap().performer, Some(h.reviewer),
            "the reviewer stays the performing actor");
        assert_eq!(db.route_review(crate::kernel_db::ReviewQuery::ask(h.lane, h.actor)).unwrap(),
            crate::kernel_db::EffectiveReviewer::Assigned(h.reviewer));
        assert_eq!(db.binding_generation(h.reviewer_ctx), before, "the wake changes no binding");
        drop(db);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Quiesce and refusal holds suppress wakes without writing notices, and
    /// releasing either lets the pending ask wake.
    #[tokio::test]
    async fn holds_suppress_notices_and_release_resumes_wake() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let ask_id = add_ask(&h, h.reviewer, Origin::ShellGate, "held request");
        let mut tracker = Tracker::default();

        h.d.kernel_db().lock().set_quiesced(test_reviewer_principal(), Some("hold")).unwrap();
        scan(kernel, &mut tracker);
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "quiesce writes no wake");
        h.d.kernel_db().lock().clear_quiesced().unwrap();

        let turn = TurnId::new();
        {
            let db = h.d.kernel_db().lock();
            db.begin_turn(&crate::TurnStart {
                turn_id: turn, context_id: h.reviewer_ctx, performer: h.reviewer,
                role: "model".into(), provider: "mock".into(), model: "mock-model".into(), started_at: 1_000,
            }).unwrap();
            db.finish_turn(turn, 2_000, "refused").unwrap();
        }
        assert_eq!(target_for(&h, &ask_id), Some(h.reviewer_ctx),
            "the refused reviewer remains the chain target; only the refusal hold suppresses it");
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        scan(kernel, &mut tracker);
        assert!(requested_contexts(&mut events).is_empty(), "refusal hold suppresses wake");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "refusal hold writes no notice");
        h.d.kernel_db().lock().release_refusal_hold(h.reviewer_ctx, turn).unwrap();
        scan(kernel, &mut tracker);
        assert_eq!(requested_contexts(&mut events), vec![h.reviewer_ctx], "released hold lets the ask wake");
        assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Paused and archived reviewer seats on the supervision chain are never
    /// wake targets, even with a model slot and a committed block.
    #[tokio::test]
    async fn paused_and_archived_reviewer_seats_on_the_chain_stay_asleep() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");

        let (paused_reviewer, paused_seat) = model_seat(&h, "paused-seat", h.root);
        let paused_lane = lane_under(&h, "paused-lane", paused_seat);
        let paused_id = add_ask_at(&h, paused_lane, h.actor, paused_reviewer, Origin::ShellGate, "paused work");
        h.d.kernel_db().lock().set_context_paused(paused_seat, true).unwrap();

        let (archived_reviewer, archived_seat) = model_seat(&h, "archived-seat", h.root);
        let archived_lane = lane_under(&h, "archived-lane", archived_seat);
        let archived_id = add_ask_at(&h, archived_lane, h.actor, archived_reviewer, Origin::ShellGate, "archived work");
        assert!(h.d.kernel_db().lock().archive_context(archived_seat).unwrap());

        assert_eq!(target_for(&h, &paused_id), None, "a paused seat is not a wake target");
        assert_eq!(target_for(&h, &archived_id), None, "an archived seat is not a wake target");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let requested = requested_contexts(&mut events);
        assert!(requested.is_empty(), "paused and archived seats stay asleep: {requested:?}");
        for seat in [paused_seat, archived_seat] {
            assert!(wake_notices(&h.d, seat).is_empty(), "no notice may be written to {seat}");
        }
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A console read that fails (two sheets naming the seat) fails closed:
    /// the reviewer is not woken and no notice is written.
    #[tokio::test]
    async fn unreadable_console_marker_on_a_reviewer_seat_fails_closed() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "console corruption");
        {
            let mut db = h.d.kernel_db().lock();
            db.set_character_console_ctx(test_reviewer_principal(), Some(h.reviewer_ctx)).unwrap();
            // The setter refuses a second holder; plant the corrupt state directly.
            db.conn_for_test_mut().execute(
                "UPDATE characters SET console_ctx = ?1 WHERE principal_id = ?2",
                rusqlite::params![
                    h.reviewer_ctx.as_bytes().to_vec(),
                    h.actor.as_bytes().to_vec(),
                ],
            ).unwrap();
            assert!(db.is_console(h.reviewer_ctx).is_err(), "two console owners is unreadable");
        }
        assert!(try_target_for(&h, &request_id).is_err(), "an unreadable console marker names no seat");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let requested = requested_contexts(&mut events);
        assert!(requested.is_empty(), "a console read fault wakes nothing: {requested:?}");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "a console read fault writes no notice");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// The production approval-delivery worker invokes the reviewer wake on
    /// ledger changes, without a separate timer or watch.
    #[tokio::test]
    async fn approval_delivery_worker_wakes_on_a_new_ask() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        kernel.start_approval_delivery().unwrap();
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "worker body");
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if requested_for(&mut events, h.reviewer_ctx) { break; }
            assert!(std::time::Instant::now() < deadline, "approval delivery did not wake the reviewer");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].content.contains(&request_id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// `open_refusal_ask` wakes the idle model reviewer through the production
    /// approval-delivery worker, with IDs only and no separate watch.
    #[tokio::test]
    async fn approval_delivery_worker_wakes_on_a_refusal_ask() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        kernel.start_approval_delivery().unwrap();
        let turn = TurnId::new();
        {
            let db = h.d.kernel_db().lock();
            db.begin_turn(&crate::TurnStart {
                turn_id: turn, context_id: h.lane, performer: h.actor,
                role: "model".into(), provider: "mock".into(), model: "mock-model".into(), started_at: 1_000,
            }).unwrap();
            db.finish_turn(turn, 2_000, "refused").unwrap();
        }
        let request_id = kernel.open_refusal_ask(h.lane, turn).unwrap().expect("a refusal opens an ask");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if requested_for(&mut events, h.reviewer_ctx) { break; }
            assert!(std::time::Instant::now() < deadline, "approval delivery did not wake the reviewer for a refusal ask");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].content.contains(&request_id));
        assert!(!notices[0].content.contains("declined"), "IDs only: {}", notices[0].content);
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}
