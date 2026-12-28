//! Read-only selection waits. Events prompt a re-read; they are not receipts.

use std::collections::BTreeSet;

use kaijutsu_types::{BlockKind, ContextId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::flows::{BlockFlow, FlowRecv, Subscription};
use crate::kernel::ContextStatusBinding;
use crate::kernel_db::{KernelDb, actor_instance::ActorInstance};

use super::{ContentType, Instant, KjCaller, KjDispatcher, KjResult, QUIET, WaitArgs, wait_budget};

// A terminated subscription still causes a rescan; quiet polling covers later changes.
async fn invalidated<T: Clone + Send + 'static>(slot: &mut Option<Subscription<T>>) {
    let Some(sub) = slot else { return std::future::pending().await };
    if !matches!(sub.recv_event().await, Some(FlowRecv::Message(_))) {
        *slot = None;
    }
}

#[derive(Clone, Copy)]
enum Selection {
    Actors,
    Replies,
    ActorsOrReplies,
}

impl Selection {
    fn parse(raw: &str) -> Result<Self, String> {
        let (mut actors, mut replies) = (false, false);
        for selector in raw.split(',') {
            match selector.trim() {
                "@actors" | "@actors:attention" if !actors => actors = true,
                "@replies" if !replies => replies = true,
                _ => return Err("unsupported or duplicate --on selector; use '@actors', '@replies', or '@actors,@replies'".into()),
            }
        }
        match (actors, replies) {
            (true, false) => Ok(Self::Actors),
            (false, true) => Ok(Self::Replies),
            (true, true) => Ok(Self::ActorsOrReplies),
            (false, false) => unreachable!("split always yields at least one selector"),
        }
    }

    fn canonical(self) -> &'static str {
        match self {
            Self::Actors => "@actors:attention",
            Self::Replies => "@replies",
            Self::ActorsOrReplies => "@actors:attention,@replies",
        }
    }
}

struct SelectionPlan {
    binding: ContextStatusBinding,
    workers: Vec<ContextId>,
    recipient: Option<ActorInstance>,
}

#[derive(Default, Eq, PartialEq, Serialize, Deserialize)]
struct Position {
    attention: BTreeSet<Attention>,
    reply_seq: Option<i64>,
}

#[derive(Serialize)]
struct ReplyMatch {
    reason: &'static str,
    context_id: String,
    at_ms: i64,
    assignment_id: String,
    message_id: String,
    block_id: String,
}

impl SelectionPlan {
    fn read(&self, db: &KernelDb, after: &Position) -> Result<(Position, Vec<ReplyMatch>), String> {
        let attention = actor_attention(db, &self.workers)?;
        let mut replies = Vec::new();
        let mut reply_seq = after.reply_seq;
        if let Some(recipient) = self.recipient {
            if let Some(floor) = after.reply_seq {
                for reply in db.delivered_actor_replies_after(recipient, floor).map_err(|e| e.to_string())? {
                    reply_seq = Some(reply.position);
                    replies.push(ReplyMatch { reason: "assignment_reply", context_id: reply.source_context.to_hex(),
                        at_ms: reply.delivered_at, assignment_id: reply.assignment_id,
                        message_id: reply.message_id, block_id: reply.block_id });
                }
            } else {
                reply_seq = Some(db.tracked_reply_head(recipient.current_context).map_err(|e| e.to_string())?);
            }
        }
        Ok((Position { attention, reply_seq }, replies))
    }
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
struct Attention {
    context_id: String,
    #[serde(flatten)]
    reason: AttentionReason,
    at_ms: i64,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum AttentionReason {
    PendingAsk { request_id: String },
    Paused,
    Refused { turn_id: String },
    AbnormalStop { turn_id: String, stop: String },
}

fn actor_attention(db: &KernelDb, workers: &[ContextId]) -> Result<BTreeSet<Attention>, String> {
    let mut attention = BTreeSet::new();
    for &worker in workers {
        let mut add = |reason, at_ms| { attention.insert(Attention { context_id: worker.to_hex(), reason, at_ms }); };
        let row = db.get_context(worker).map_err(|e| e.to_string())?
            .ok_or_else(|| format!("direct worker {worker} is missing"))?;
        if let Some(at_ms) = row.paused_at {
            add(AttentionReason::Paused, at_ms);
        }
        for (request_id, at_ms) in approval_ledger::ask::pending_ids_for_context(db.conn_for_ledger(), worker.as_bytes())
            .map_err(|e| e.to_string())?
        {
            add(AttentionReason::PendingAsk { request_id }, at_ms);
        }
        if let Some((turn, Some(at_ms), Some(stop))) = db.latest_turn_for_hold(worker).map_err(|e| e.to_string())?
            && stop == "refused"
        {
            add(AttentionReason::Refused { turn_id: turn.to_hex() }, at_ms);
        }
        if let Some((turn, Some(at_ms), Some(stop))) = db.latest_chat_turn_for_attention(worker).map_err(|e| e.to_string())?
            && matches!(stop.as_str(), "failed" | "not_started" | "cancelled_soft" | "cancelled_immediate" | "max_tokens" | "max_iterations")
        {
            add(AttentionReason::AbnormalStop { turn_id: turn.to_hex(), stop }, at_ms);
        }
    }
    Ok(attention)
}

impl KjDispatcher {
    pub(crate) fn reply_wake_position(&self, caller: &KjCaller, token: &str) -> Result<(ActorInstance, i64), String> {
        let context = caller.inv.context_id.ok_or("no current context")?;
        let plan = self.resolve_wait_selection(&self.kernel_db().lock(), context, Selection::Replies, caller)?;
        let baseline = self.selection_cursor(&plan, Selection::Replies, token)?;
        Ok((plan.recipient.expect("reply selection has a recipient"),
            baseline.reply_seq.ok_or("--since cursor has no reply position")?))
    }

    fn selection_cursor(&self, plan: &SelectionPlan, selection: Selection, token: &str) -> Result<Position, String> {
        let command = format!("kj wait --on '{}' --timeout 0", selection.canonical());
        let (encoded, _) = self.kernel().validate_scoped_snapshot_cursor(token, &plan.binding, &command)
            .map_err(|why| format!("--since cursor {why}"))?;
        serde_json::from_str(&encoded).map_err(|_| "invalid --since snapshot; take a fresh snapshot without --since".into())
    }

    fn resolve_wait_selection(&self, db: &KernelDb, context: ContextId, selection: Selection, caller: &KjCaller)
        -> Result<SelectionPlan, String>
    {
        let row = db.get_context(context).map_err(|e| e.to_string())?.filter(|row| row.archived_at.is_none())
            .ok_or_else(|| "--on requires a live current context".to_string())?;
        let inv = &caller.inv;
        if row.performer != Some(inv.actor_id) && !(self.kernel().session_acts_as_owner(inv.session_id)
            && db.live_lineage_root(context).map_err(|e| e.to_string())? == Some(inv.principal_id))
        {
            return Err("--on requires a context you perform or own".into());
        }
        let mut workers = if matches!(selection, Selection::Replies) {
            Vec::new()
        } else {
            db.actors_of(context).map_err(|e| e.to_string())?
        };
        workers.sort_unstable();
        let recipient = if matches!(selection, Selection::Actors) {
            None
        } else {
            Some(db.actor_instance(context).map_err(|e| e.to_string())?
                .ok_or_else(|| "@replies requires a current actor address".to_string())?)
        };
        let roster = workers.iter().map(|id| id.to_hex()).collect::<Vec<_>>().join(",");
        let address = recipient.map(|a| format!("{}:{}", a.id.to_hex(), a.generation)).unwrap_or_default();
        let mut scope_ids = workers.clone();
        scope_ids.push(context);
        let binding = ContextStatusBinding {
            caller_context_id: Some(context),
            subject: format!("{}:{}:{}", inv.principal_id.to_hex(), inv.actor_id.to_hex(),
                row.performer.map(|id| id.to_hex()).unwrap_or_default()),
            scope: format!("wait-on-v1:{}:{roster}:{address}", selection.canonical()),
            scope_ids,
        };
        Ok(SelectionPlan { binding, workers, recipient })
    }

    pub(super) async fn wait_for_selection(&self, selectors: &str, args: &WaitArgs, caller: &KjCaller) -> KjResult {
        let err = |why| KjResult::Err(format!("kj wait: {why}"));
        let selection = match Selection::parse(selectors) {
            Ok(selection) => selection,
            Err(why) => return err(why),
        };
        let context = match caller.require_context() {
            Ok(context) => context,
            Err(result) => return result,
        };
        if args.timeout > 7 * 24 * 60 * 60 {
            return err("--on timeout must be at most 7d".into());
        }
        let started = Instant::now();
        let deadline = started + wait_budget(args.timeout, caller);
        let mut plan = match self.resolve_wait_selection(&self.kernel_db().lock(), context, selection, caller) {
            Ok(plan) => plan,
            Err(why) => return err(why),
        };
        let mut baseline = if let Some(token) = args.since.as_deref() {
            match self.selection_cursor(&plan, selection, token) {
                Ok(baseline) => baseline,
                Err(why) => return err(why),
            }
        } else {
            Position::default()
        };
        // Subscribe before taking the delivery floor or reading current attention.
        let subscribe_turns = |workers: &[ContextId]| (args.timeout != 0 && !workers.is_empty()).then(|| {
            let workers = workers.to_vec();
            self.kernel().turn_flows().subscribe_filtered("turn.*", move |ev| workers.binary_search(&ev.context_id()).is_ok())
        });
        let mut turn = subscribe_turns(&plan.workers);
        let mut ledger = (args.timeout != 0 && !matches!(selection, Selection::Replies))
            .then(|| self.kernel().ledger_flows().subscribe("ledger.changed"));
        let mut blocks = (args.timeout != 0 && plan.recipient.is_some()).then(|| {
            self.kernel().block_flows().subscribe_filtered("block.inserted", move |ev| {
                ev.context_id() == context && matches!(ev, BlockFlow::Inserted { block, .. } if block.kind == BlockKind::Drift)
            })
        });
        let mut membership = self.kernel().subscribe_context_membership();
        let mut membership_open = true;

        loop {
            if caller.cancel.is_cancelled() {
                return err("cancelled".into());
            }
            let (current, replies) = {
                let db = self.kernel_db().lock();
                let checked = match self.resolve_wait_selection(&db, context, selection, caller) {
                    Ok(checked) => checked,
                    Err(why) => return err(why),
                };
                if checked.binding.subject != plan.binding.subject || checked.recipient != plan.recipient {
                    return err("caller or reply address changed while waiting".into());
                }
                if checked.workers != plan.workers {
                    if args.since.is_some() {
                        return err("direct workers changed; take a fresh snapshot without --since".into());
                    }
                    // Change only the worker scope. A union must keep the
                    // reply floor from its first read, even on this rescan.
                    turn = subscribe_turns(&checked.workers);
                    plan = checked;
                }
                match plan.read(&db, &baseline) {
                    Ok(read) => read,
                    Err(why) => return err(why),
                }
            };
            if caller.cancel.is_cancelled() {
                return err("cancelled".into());
            }
            let attention: Vec<_> = current.attention.difference(&baseline.attention).collect();
            let count = attention.len() + replies.len();
            let now = Instant::now();
            let status = if args.timeout == 0 && args.since.is_none() {
                "snapshot"
            } else if count != 0 {
                "matched"
            } else if args.timeout == 0 {
                "unchanged"
            } else if now >= deadline {
                "timeout"
            } else {
                // No positive matches to emit. Keep the initial reply floor
                // and forget attention that has cleared, not any unseen reply.
                baseline = current;
                tokio::select! {
                    _ = caller.cancel.cancelled() => return err("cancelled".into()),
                    _ = tokio::time::sleep_until(deadline.min(now + QUIET)) => {}
                    _ = invalidated(&mut turn) => {}
                    _ = invalidated(&mut ledger) => {}
                    _ = invalidated(&mut blocks) => {}
                    changed = membership.changed(), if membership_open => membership_open = changed.is_ok(),
                }
                continue;
            };
            let encoded = serde_json::to_string(&current).expect("selection position is serializable");
            let cursor = self.kernel().issue_context_status_cursor(plan.binding, encoded);
            let on = selection.canonical();
            let mut text = format!("{on}: {status} ({count} matches); cursor: {cursor}");
            for item in &attention {
                text.push_str(&format!("\n{} ", item.context_id));
                match &item.reason {
                    AttentionReason::PendingAsk { request_id } => text.push_str(&format!("pending_ask {request_id}")),
                    AttentionReason::Paused => text.push_str("paused"),
                    AttentionReason::Refused { turn_id } => text.push_str(&format!("refused {turn_id}")),
                    AttentionReason::AbnormalStop { turn_id, stop } => text.push_str(&format!("abnormal_stop {turn_id} ({stop})")),
                }
            }
            for reply in &replies {
                text.push_str(&format!("\n{} {} {} message {} block {}", reply.context_id, reply.reason,
                    reply.assignment_id, reply.message_id, reply.block_id));
            }
            let matches: Vec<_> = attention.into_iter().map(|a| json!(a)).chain(replies.iter().map(|r| json!(r))).collect();
            return KjResult::ok_ephemeral_with_data(
                text,
                ContentType::Plain,
                json!({"kind":"selection", "status":status, "on":on, "context_id":context.to_hex(),
                    "matches":matches, "cursor":cursor, "elapsed_ms":started.elapsed().as_millis() as u64}),
            );
        }
    }
}
