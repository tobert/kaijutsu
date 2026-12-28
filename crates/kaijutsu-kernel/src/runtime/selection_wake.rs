//! One durable wake on a delivered assignment reply. The reply is the turn
//! anchor; a wake never creates or replays input.

use std::sync::Arc;

use kaijutsu_types::{BlockId, ContextId, ContextState, PrincipalId, TurnId, now_millis};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{Kernel, KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{ContextPlacement, KernelDb, KernelDbError, KernelDbResult};
use crate::kernel_db::actor_instance::ActorInstance;
use crate::kj::{gate, gate_policy::{self, GateConfig, Layers, RuleCaller}, shell_gate};
use crate::mcp::Capability;
use super::turn_request::{TurnAdmission, TurnRequest};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Interest {
    id: String,
    recipient: ActorInstance,
    performer: PrincipalId,
    requester: PrincipalId,
    epoch: i64,
    floor: i64,
    expires: i64,
}

struct Receipt {
    id: String,
    context: ContextId,
    actor_id: String,
    generation: i64,
    performer: PrincipalId,
    requester: PrincipalId,
    epoch: i64,
    floor: i64,
    expires: i64,
    state: String,
    message: Option<String>,
    block: Option<String>,
    turn: Option<String>,
    reason: Option<String>,
}

impl Receipt {
    fn data(&self) -> Value {
        json!({"wake_id": self.id, "on": "@replies", "context_id": self.context.to_hex(),
            "actor_id": self.actor_id, "actor_generation": self.generation, "performer_id": self.performer.to_hex(),
            "expires_at_ms": self.expires, "remaining_wakes": u8::from(self.state == "armed"), "state": self.state,
            "message_id": self.message, "block_id": self.block, "turn_id": self.turn, "reason": self.reason})
    }
}

const FIELDS: &str = "wake_id,context_id,actor_id,actor_generation,performer_id,requester_id,epoch,reply_floor,expires_at_ms,state,message_id,block_id,turn_id,reason";

fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Receipt> {
    let parse_error = |idx| rusqlite::Error::InvalidColumnType(idx, "selection wake identity".into(), rusqlite::types::Type::Text);
    Ok(Receipt {
        id: row.get(0)?, context: ContextId::parse(&row.get::<_, String>(1)?).map_err(|_| parse_error(1))?,
        actor_id: row.get(2)?, generation: row.get(3)?,
        performer: PrincipalId::parse(&row.get::<_, String>(4)?).map_err(|_| parse_error(4))?,
        requester: PrincipalId::parse(&row.get::<_, String>(5)?).map_err(|_| parse_error(5))?,
        epoch: row.get(6)?, floor: row.get(7)?, expires: row.get(8)?, state: row.get(9)?, message: row.get(10)?,
        block: row.get(11)?, turn: row.get(12)?, reason: row.get(13)?,
    })
}

fn by_id(db: &KernelDb, id: &str) -> KernelDbResult<Option<Receipt>> {
    Ok(db.conn_for_ledger().query_row(&format!("SELECT {FIELDS} FROM selection_wakes WHERE wake_id=?1"), [id], read).optional()?)
}

fn armed(db: &KernelDb, context: ContextId) -> KernelDbResult<Option<Receipt>> {
    Ok(db.conn_for_ledger().query_row(&format!("SELECT {FIELDS} FROM selection_wakes WHERE context_id=?1 AND state='armed'"),
        [context.to_hex()], read).optional()?)
}

fn refuse_pending(db: &KernelDb, context: ContextId, epoch: i64, now: i64) -> KernelDbResult<()> {
    if let Some(row) = armed(db, context)?.filter(|row| row.epoch == epoch && row.expires > now) {
        return Err(invalid(format!("reply wake {} is still armed; use `kj context wake-status '{}'` to inspect it or \
            `kj context wake-cancel '{}'` before arming another", row.id, row.id, row.id)));
    }
    Ok(())
}

enum ReplyCoverage {
    Empty,
    AllSeen { message: String, block: String },
    UnseenAfter(i64),
}

/// A wake is satisfied by the running turn only if it saw every reply in
/// this read. Advance only over a contiguous seen prefix; idle admission
/// can then use the first unseen reply without retaining a second inbox.
fn reply_coverage(db: &KernelDb, actor: ActorInstance, mut floor: i64, seen: impl Fn(BlockId) -> bool)
    -> KernelDbResult<ReplyCoverage>
{
    let mut first_seen = None;
    loop {
        let page = db.delivered_actor_replies_after(actor, floor)?;
        if page.is_empty() { break; }
        for reply in page {
            let block = BlockId::from_key(&reply.block_id).filter(|block| block.context_id == actor.current_context)
                .ok_or_else(|| invalid("reply has no valid delivery anchor"))?;
            if !seen(block) { return Ok(ReplyCoverage::UnseenAfter(floor)); }
            floor = reply.position;
            first_seen.get_or_insert((reply.message_id, reply.block_id));
        }
    }
    Ok(match first_seen {
        Some((message, block)) => ReplyCoverage::AllSeen { message, block },
        None => ReplyCoverage::Empty,
    })
}

fn for_turn(db: &KernelDb, turn: TurnId) -> KernelDbResult<Option<Receipt>> {
    Ok(db.conn_for_ledger().query_row(&format!("SELECT {FIELDS} FROM selection_wakes WHERE turn_id=?1"), [turn.to_hex()], read).optional()?)
}

fn invalid(why: impl Into<String>) -> KernelDbError { KernelDbError::Validation(why.into()) }

fn context_recipient(db: &KernelDb, context: ContextId, performer: PrincipalId) -> KernelDbResult<Option<ActorInstance>> {
    if db.context_placement(context)? != ContextPlacement::Kernel
        || !db.get_context(context)?.is_some_and(|row| !row.is_archived() && row.context_state == ContextState::Live
            && row.performer == Some(performer))
    {
        return Ok(None);
    }
    let facts = db.context_facts(context)?;
    if facts.is_console || facts.is_root_console || super::turn_identity::refuse_a_persons_context(db, context).is_err() {
        return Ok(None);
    }
    db.actor_instance(context)
}

fn policy(db: &KernelDb, config: &GateConfig, context: ContextId, actor: PrincipalId, principal: PrincipalId) -> KernelDbResult<()> {
    if !db.get_context_binding(context)?.is_some_and(|binding| binding.allows(&Capability::Drive)) {
        return Err(invalid("the performer needs the effective 'drive' capability"));
    }
    let performer = gate_policy::performer_of(db, Some(context)).map_err(invalid)?;
    let layers = Layers { config, performer: performer.as_ref() };
    let caller = RuleCaller { context_id: Some(context), principal_id: principal, actor_id: actor };
    let spec = shell_gate::build_shell_gate_spec_with_stdin("kj drive --if-idle", None).map_err(|e| invalid(e.to_string()))?;
    if gate::ask_holding_rule_caller(db, &spec, &caller)?.is_some()
        || gate_policy::evaluate(db, &spec, caller, layers)?.verdict() != approval_ledger::types::AskVerdict::Allow
    {
        return Err(invalid("current policy must allow 'kj drive --if-idle' without an ask"));
    }
    Ok(())
}

async fn config(kernel: &Kernel) -> Result<GateConfig, String> {
    gate_policy::load_config(kernel.vfs(), kernel.kernel_db()).await.map_err(|e| e.to_string())
}

fn deadline(db: &KernelDb, context: ContextId, epoch: i64, now: i64, window: i64) -> KernelDbResult<Option<i64>> {
    if !db.live_completion_allowed(context, epoch, now, window)? { return Ok(None); }
    Ok(db.conn_for_ledger().query_row(
        "SELECT last_request_at FROM context_continuations WHERE context_id = ?1 AND epoch = ?2",
        params![context.as_bytes().as_slice(), epoch], |row| row.get::<_, i64>(0),
    ).optional()?.and_then(|last| last.checked_add(window)))
}

impl Interest {
    pub(crate) async fn prepare(dispatcher: &KjDispatcher, caller: &KjCaller, since: &str, expires_ms: i64) -> Result<Self, String> {
        let (recipient, floor) = dispatcher.reply_wake_position(caller, since)?;
        let inv = &caller.inv;
        let epoch = inv.issuing_epoch().ok_or("wake requires a current continuation")?;
        dispatcher.check_context_input(recipient.current_context, inv.actor_id, caller).await?;
        let kernel = dispatcher.kernel();
        let (config, window) = authorization_inputs(kernel).await?;
        let db = dispatcher.kernel_db().lock();
        let check = || -> KernelDbResult<Self> {
            let now = now_millis() as i64;
            let context = recipient.current_context;
            if context_recipient(&db, context, inv.actor_id)? != Some(recipient) {
                return Err(invalid("wake requires a live kernel-placed model actor you perform"));
            }
            let limit = deadline(&db, context, epoch, now, window)?
                .filter(|limit| *limit > now).ok_or_else(|| invalid("current continuation is closed"))?;
            policy(&db, &config, context, inv.actor_id, inv.principal_id)?;
            refuse_pending(&db, context, epoch, now)?;
            Ok(Self { id: uuid::Uuid::now_v7().simple().to_string(), recipient, performer: inv.actor_id,
                requester: inv.principal_id, epoch, floor, expires: (now + expires_ms).min(limit) })
        };
        check().map_err(|e| e.to_string())
    }

    pub(crate) fn preview(&self) -> Value {
        json!({"wake_id": self.id, "on": "@replies", "expires_at_ms": self.expires})
    }

    pub(crate) fn preview_text(&self) -> String {
        format!("Wake {} prepared for @replies, expires at {} Unix ms. After this turn ends, check `kj context wake-status '{}'`.",
            self.id, self.expires, self.id)
    }

    pub(super) async fn settlement_inputs(&self, kernel: &Kernel) -> Result<(GateConfig, i64), String> {
        check_input(kernel, self.recipient.current_context, self.performer).await?;
        authorization_inputs(kernel).await
    }

    pub(super) fn arm(&self, db: &KernelDb, config: &GateConfig, window: i64, seen: impl Fn(BlockId) -> bool) -> KernelDbResult<()> {
        db.in_transaction(|db| {
            let now = now_millis() as i64;
            let context = self.recipient.current_context;
            if self.expires <= now || context_recipient(db, context, self.performer)? != Some(self.recipient)
                || !db.live_completion_allowed(context, self.epoch, now, window)?
            {
                return Err(invalid("the reply address or continuation changed before yield settlement"));
            }
            policy(db, config, context, self.performer, self.requester)?;
            refuse_pending(db, context, self.epoch, now)?;
            if let Some(old) = armed(db, context)? {
                if old.expires <= now {
                    stop(db, &old.id, "expired", "wake deadline elapsed")?;
                } else {
                    stop(db, &old.id, "declined", "superseded by a newer continuation")?;
                }
            }
            let (floor, matched) = match reply_coverage(db, self.recipient, self.floor, seen)? {
                ReplyCoverage::Empty => (self.floor, None),
                ReplyCoverage::UnseenAfter(floor) => (floor, None),
                ReplyCoverage::AllSeen { message, block } => (self.floor, Some((message, block))),
            };
            let coalesced = matched.is_some();
            let conn = db.conn_for_ledger();
            conn.execute("INSERT INTO selection_wakes
                (wake_id,context_id,actor_id,actor_generation,performer_id,requester_id,epoch,reply_floor,expires_at_ms,state,message_id,block_id,reason)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![self.id, context.to_hex(), self.recipient.id.to_hex(), self.recipient.generation,
                    self.performer.to_hex(), self.requester.to_hex(), self.epoch, floor, self.expires,
                    if coalesced { "coalesced" } else { "armed" }, matched.as_ref().map(|(message, _)| message),
                    matched.as_ref().map(|(_, block)| block), coalesced.then_some("replies already reached the yielding turn")])?;
            // Independent completion notices can still compete for the same idle lease.
            if !db.record_continuation_yield(context, self.epoch, now)? {
                return Err(invalid("the continuation closed before yield settlement"));
            }
            Ok(())
        })
    }
}

async fn check_input(kernel: &Kernel, context: ContextId, performer: PrincipalId) -> Result<(), String> {
    let dispatcher = kernel.broker().kj_dispatcher().await.ok_or("reply wake requires a registered kj dispatcher")?;
    let caller = KjCaller::new(crate::invocation::Invocation::new(performer, Some(context), kaijutsu_types::SessionId::new()));
    dispatcher.check_context_input(context, performer, &caller).await
}

async fn authorization_inputs(kernel: &Kernel) -> Result<(GateConfig, i64), String> {
    let window = window_ms(kernel).await?;
    Ok((config(kernel).await?, window))
}

async fn window_ms(kernel: &Kernel) -> Result<i64, String> {
    i64::try_from(kernel.gate_resume_window().await?.as_millis()).map_err(|e| e.to_string())
}

fn recipient(db: &KernelDb, receipt: &Receipt, now: i64, window: i64) -> KernelDbResult<Option<ActorInstance>> {
    if now >= receipt.expires || !db.live_completion_allowed(receipt.context, receipt.epoch, now, window)?
        || db.last_turn_was_refused(receipt.context)?
    {
        return Ok(None);
    }
    reply_address(db, receipt)
}

fn reply_address(db: &KernelDb, receipt: &Receipt) -> KernelDbResult<Option<ActorInstance>> {
    Ok(context_recipient(db, receipt.context, receipt.performer)?.filter(|actor| {
        actor.id.to_hex() == receipt.actor_id && actor.generation == receipt.generation
    }))
}

fn held(db: &KernelDb, context: ContextId) -> KernelDbResult<bool> {
    Ok(db.quiesce_state()?.is_some() || db.get_context(context)?.is_none_or(|row| row.paused_at.is_some()))
}

fn stop(db: &KernelDb, id: &str, state: &str, reason: &str) -> KernelDbResult<()> {
    db.conn_for_ledger().execute("UPDATE selection_wakes SET state=?2,reason=?3 WHERE wake_id=?1 AND state='armed'",
        params![id, state, reason])?;
    Ok(())
}

#[derive(PartialEq, Eq)]
struct ReplyAnchor {
    message: String,
    block: BlockId,
    position: i64,
}

fn first_reply(db: &KernelDb, actor: ActorInstance, floor: i64) -> KernelDbResult<Option<ReplyAnchor>> {
    // Settlement and live delivery only advance over a seen prefix.
    let Some(reply) = db.delivered_actor_replies_after(actor, floor)?.into_iter().next() else { return Ok(None); };
    let block = BlockId::from_key(&reply.block_id).filter(|block| block.context_id == actor.current_context)
        .ok_or_else(|| invalid("reply has no valid delivery anchor"))?;
    Ok(Some(ReplyAnchor { message: reply.message_id, block, position: reply.position }))
}

pub(super) struct Match {
    id: String,
    floor: i64,
    reply: ReplyAnchor,
    config: GateConfig,
    window: i64,
}

impl Match {
    /// The caller holds the DB guard and has just taken the idle turn lease.
    pub(super) fn claim(&self, db: &KernelDb, turn: TurnId) -> KernelDbResult<bool> {
        db.in_transaction(|db| {
            let Some(row) = by_id(db, &self.id)?.filter(|r| r.state == "armed" && r.floor == self.floor)
                else { return Ok(false); };
            let now = now_millis() as i64;
            let Some(actor) = recipient(db, &row, now, self.window)? else { return Ok(false); };
            if held(db, row.context)? || first_reply(db, actor, self.floor)?.as_ref() != Some(&self.reply) {
                return Ok(false);
            }
            policy(db, &self.config, row.context, row.performer, row.requester)?;
            if !db.claim_automatic_resume(row.context, row.epoch, now, self.window)? { return Ok(false); }
            Ok(db.conn_for_ledger().execute("UPDATE selection_wakes SET state='admitted',message_id=?2,block_id=?3,turn_id=?4,
                reason='turn reserved; inference not confirmed' WHERE wake_id=?1 AND state='armed'",
                params![self.id, self.reply.message, self.reply.block.to_key(), turn.to_hex()])? == 1)
        })
    }
}

async fn reconcile(kernel: &Arc<Kernel>, context: ContextId) -> Result<(), String> {
    if kernel.turn_in_flight(context) || kernel.turns().rotation_settling(context)
        || kernel.turns().reply_settling(context) { return Ok(()); }
    // Pin evidence before asynchronous policy reads. This scan cannot gain
    // authority for a reply that commits while it is reading the policy.
    let snapshot = || -> KernelDbResult<_> {
        let db = kernel.kernel_db().lock();
        if kernel.turn_in_flight(context) { return Ok(None); }
        let Some(row) = armed(&db, context)? else { return Ok(None); };
        if now_millis() as i64 >= row.expires {
            stop(&db, &row.id, "expired", "wake deadline elapsed")?;
            return Ok(None);
        }
        let Some(actor) = reply_address(&db, &row)? else {
            stop(&db, &row.id, "declined", "the reply address is no longer eligible")?;
            return Ok(None);
        };
        let reply = first_reply(&db, actor, row.floor)?;
        Ok(Some((row, reply)))
    };
    let Some((pinned, reply)) = snapshot().map_err(|e| e.to_string())? else { return Ok(()); };
    let intake_refusal = if reply.is_some() { check_input(kernel, context, pinned.performer).await.err() } else { None };
    let window = window_ms(kernel).await?;
    // Even without a match, retire an arm whose continuation closed. Only a
    // scan with a pinned reply reads the drive gate, after its other awaits.
    let config = if reply.is_some() && intake_refusal.is_none() { Some(config(kernel).await?) } else { None };
    let check = || -> KernelDbResult<bool> {
        let db = kernel.kernel_db().lock();
        if kernel.turn_in_flight(context) || kernel.turns().rotation_settling(context)
            || kernel.turns().reply_settling(context) { return Ok(false); }
        let Some(row) = by_id(&db, &pinned.id)?.filter(|row| row.state == "armed" && row.floor == pinned.floor)
            else { return Ok(false); };
        let now = now_millis() as i64;
        if now >= row.expires {
            stop(&db, &row.id, "expired", "wake deadline elapsed")?;
            return Ok(false);
        }
        let Some(actor) = recipient(&db, &row, now, window)? else {
            stop(&db, &row.id, "declined", "reply address or continuation is no longer eligible")?;
            return Ok(false);
        };
        if !db.automatic_resume_allowed(context, row.epoch, now, window)? {
            stop(&db, &row.id, "declined", "the continuation no longer has an idle yield")?;
            return Ok(false);
        }
        if held(&db, context)? { return Ok(false); }
        let Some(reply) = &reply else { return Ok(false); };
        if first_reply(&db, actor, row.floor)?.as_ref() != Some(reply) { return Ok(false); }
        if let Some(reason) = &intake_refusal {
            stop(&db, &row.id, "declined", reason)?;
            return Ok(false);
        }
        if let Some(config) = &config
            && let Err(error) = policy(&db, config, context, row.performer, row.requester)
        {
            stop(&db, &row.id, "declined", &error.to_string())?;
            return Ok(false);
        }
        Ok(true)
    };
    if check().map_err(|e| e.to_string())? && let (Some(reply), Some(config)) = (reply, config) {
        let request = TurnRequest { context_id: context, after_block_id: reply.block, content: String::new(),
            principal_id: pinned.requester, continuation_epoch: Some(pinned.epoch), score: None };
        let matched = Match { id: pinned.id, floor: pinned.floor, reply, config, window };
        match kernel.request_selection_wake(request, &matched)? {
            TurnAdmission::Accepted { .. } | TurnAdmission::AlreadyActive => {}
        }
    }
    Ok(())
}

pub(super) fn coalesce(db: &KernelDb, context: ContextId, epoch: i64, turn: TurnId,
    seen: impl Fn(BlockId) -> bool,
) -> KernelDbResult<()> {
    let Some(row) = armed(db, context)?.filter(|row| row.epoch == epoch && row.expires > now_millis() as i64)
        else { return Ok(()); };
    let Some(actor) = context_recipient(db, context, row.performer)?.filter(|actor|
        actor.id.to_hex() == row.actor_id && actor.generation == row.generation) else { return Ok(()); };
    match reply_coverage(db, actor, row.floor, seen)? {
        ReplyCoverage::AllSeen { message, block } => {
            db.conn_for_ledger().execute("UPDATE selection_wakes SET state='coalesced',message_id=?2,block_id=?3,
                reason=?4 WHERE wake_id=?1 AND state='armed'", params![row.id, message, block,
                format!("replies reached running turn {}", turn.to_hex())])?;
        }
        ReplyCoverage::UnseenAfter(floor) if floor > row.floor => {
            db.conn_for_ledger().execute("UPDATE selection_wakes SET reply_floor=?2 WHERE wake_id=?1 AND state='armed'",
                params![row.id, floor])?;
        }
        _ => {}
    }
    Ok(())
}

pub(crate) async fn reconsider(kernel: &Arc<Kernel>, context: ContextId) {
    if let Err(error) = reconcile(kernel, context).await {
        tracing::warn!(%context, %error, "could not reconcile reply wake");
    }
}

pub(super) async fn scan(kernel: &Arc<Kernel>, after: &mut String) {
    fn batch(db: &KernelDb, after: &str) -> KernelDbResult<Vec<String>> {
        let mut stmt = db.conn_for_ledger().prepare_cached(
            "SELECT context_id FROM selection_wakes WHERE state='armed' AND context_id>?1 ORDER BY context_id LIMIT 4")?;
        Ok(stmt.query_map([after], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
    }
    let result = batch(&kernel.kernel_db().lock(), after);
    match result {
        Ok(rows) => {
            *after = if rows.len() < 4 { String::new() } else { rows.last().unwrap().clone() };
            for raw in rows {
                match ContextId::parse(&raw) {
                    Ok(context) => reconsider(kernel, context).await,
                    Err(error) => tracing::error!(%error, "invalid context in reply wake"),
                }
            }
        }
        Err(error) => tracing::warn!(%error, "could not scan reply wakes"),
    }
}

pub(super) fn is_selection_turn(db: &KernelDb, turn: TurnId) -> KernelDbResult<bool> {
    Ok(for_turn(db, turn)?.is_some())
}

/// Recheck policy and the original window after startup/hydration, at the
/// first provider boundary. Never retry a claimed wake after restart.
pub(super) async fn start_inference(kernel: &Kernel, turn: TurnId, cancel: &tokio_util::sync::CancellationToken,
    seen: impl Fn(BlockId) -> bool,
) -> KernelDbResult<bool> {
    let row = for_turn(&kernel.kernel_db().lock(), turn)?;
    let Some(row) = row.filter(|row| row.state == "admitted") else { return Ok(false); };
    check_input(kernel, row.context, row.performer).await.map_err(invalid)?;
    let (config, window) = authorization_inputs(kernel).await.map_err(invalid)?;
    let db = kernel.kernel_db().lock();
    db.in_transaction(|db| {
        let Some(row) = for_turn(db, turn)?.filter(|row| row.state == "admitted") else { return Ok(false); };
        let now = now_millis() as i64;
        if cancel.is_cancelled() || held(db, row.context)? || recipient(db, &row, now, window)?.is_none() {
            return Ok(false);
        }
        policy(db, &config, row.context, row.performer, row.requester)?;
        if !row.block.as_deref().and_then(BlockId::from_key).is_some_and(seen) {
            return Err(invalid("the matched reply is not in the model's current history"));
        }
        if !db.admit_inference_request(row.context, row.epoch, now)? { return Ok(false); }
        db.conn_for_ledger().execute("UPDATE selection_wakes SET state='started',reason='inference admitted' WHERE turn_id=?1",
            [turn.to_hex()])?;
        Ok(true)
    })
}

pub(super) fn startup_stopped(db: &KernelDb, turn: TurnId, reason: &str) -> KernelDbResult<bool> {
    Ok(db.conn_for_ledger().execute("UPDATE selection_wakes SET state='declined',reason=?2 WHERE turn_id=?1 AND state='admitted'",
        params![turn.to_hex(), reason])? != 0)
}

impl KjDispatcher {
    pub(crate) fn reply_wake_receipt(&self, id: &str, cancel: bool, caller: &KjCaller) -> KjResult {
        let verb = if cancel { "wake-cancel" } else { "wake-status" };
        let lookup = || -> KernelDbResult<Option<Receipt>> {
            let db = self.kernel_db().lock();
            let Some(mut row) = by_id(&db, id)? else { return Ok(None); };
            let performer = caller.inv.actor_id == row.performer && db.get_context(row.context)?
                .is_some_and(|context| context.performer == Some(row.performer));
            let owner = self.kernel().session_acts_as_owner(caller.inv.session_id)
                && db.live_lineage_root(row.context)? == Some(caller.inv.principal_id);
            if !performer && !owner { return Ok(None); }
            if row.state == "armed" {
                let outcome = if now_millis() as i64 >= row.expires { Some(("expired", "wake deadline elapsed")) }
                    else if cancel { Some(("canceled", "canceled by the owner or performer")) } else { None };
                if let Some((state, reason)) = outcome {
                    if cancel { stop(&db, id, state, reason)?; }
                    row.state = state.into();
                    row.reason = Some(reason.into());
                }
            }
            Ok(Some(row))
        };
        match lookup() {
            Ok(Some(row)) => KjResult::ok_ephemeral_with_data(format!("{}: {}{}; @replies; expires at {} Unix ms", row.id, row.state,
                row.reason.as_ref().map(|r| format!(" ({r})")).unwrap_or_default(), row.expires),
                kaijutsu_types::ContentType::Plain, row.data()),
            Ok(None) => KjResult::Err(format!("kj context {verb}: no such wake")),
            Err(error) => KjResult::Err(format!("kj context {verb}: {error}")),
        }
    }
}
