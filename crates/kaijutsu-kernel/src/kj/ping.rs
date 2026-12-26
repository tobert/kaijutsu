//! `kj ping` — opaque wake signal between contexts.
//!
//! A ping tells another context to take a turn now or soon without carrying
//! sender-authored text. The kernel writes a trusted `Role::System` /
//! `BlockKind::Notification` notice naming who pinged and any recent shared
//! board activity, then wakes the target through the live-input / turn
//! admission path.

use clap::Parser;
use kaijutsu_types::{BlockKind, ContentType, ContextId, ContextState, PrincipalId, Role, Status, now_millis};

use super::effect::{Classify, Effect};
use super::rate_limit::RateLimiter;
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};

/// Default sliding-window rate limit: pings per `(sender, target)` pair.
pub(crate) const DEFAULT_PING_RATE_LIMIT: usize = 6;

/// Default sliding-window duration for pings (60 seconds).
pub(crate) const DEFAULT_PING_RATE_WINDOW_MS: i64 = 60_000;

/// Lookback window for recent shared board activity attached to a ping notice (15 minutes).
const BOARD_HINT_WINDOW_MS: i64 = 15 * 60 * 1000;

/// Maximum number of board topic pointers included in a single ping notice.
const MAX_BOARD_HINTS: usize = 5;

/// Per-`(sender, target)` sliding-window rate limiter for `kj ping`.
pub(crate) type PingRateLimiter = RateLimiter<(PrincipalId, ContextId)>;

#[derive(Parser, Debug)]
#[command(
    name = "ping",
    about = "Send an opaque wake signal to another context so it takes a turn soon.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct PingArgs {
    /// Target context to ping (label, hex prefix, `.supervisor`, or `.parent`).
    target: String,
}

impl Classify for PingArgs {
    fn effect(&self) -> Effect {
        Effect::Write
    }
}

enum PingDisposition {
    Client,
    Quiet,
    Wake,
}

struct PingRecipient {
    row: crate::kernel_db::ContextRow,
    name: String,
    disposition: PingDisposition,
}

impl KjDispatcher {
    pub(crate) async fn dispatch_ping(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_args::<PingArgs>("ping", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        match self.resolve_ping_target(&parsed.target, caller) {
            Ok(target) => self.ping_context(target, caller).await,
            Err(answer) => answer,
        }
    }

    fn resolve_ping_target(&self, query: &str, caller: &KjCaller) -> Result<ContextId, KjResult> {
        let source = caller.require_context()?;
        // A ping reads no content, so it resolves without the private-context read gate.
        let target = refs::resolve_context_arg_from(Some(query), Some(source), &self.kernel_db().lock())
            .map_err(|e| KjResult::Err(format!("kj ping: {e}")))?;
        if target == source {
            return Err(KjResult::Err("kj ping: cannot ping your own context".to_string()));
        }
        Ok(target)
    }

    // Pin the ID before the write. Check again at delivery: the recipient may
    // have opted out, or the post may have created its first working board.
    pub(super) async fn prepare_board_ping(&self, query: &str, caller: &KjCaller) -> Result<ContextId, KjResult> {
        let target = self.resolve_ping_target(query, caller)?;
        if let Err(why) = self.check_context_input(target, caller.inv.actor_id, caller).await {
            return Err(KjResult::Err(format!("kj ping: {why}")));
        }
        self.ping_recipient(target)?;
        Ok(target)
    }

    fn ping_recipient(&self, target: ContextId) -> Result<PingRecipient, KjResult> {
        let db = self.kernel_db().lock();
        let row = db.get_context(target)
            .map_err(|e| KjResult::Err(format!("kj ping: could not read context {}: {e}", target.short())))?
            .ok_or_else(|| KjResult::Err(format!("kj ping: context {} not found", target.short())))?;
        let name = row.label.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| target.short());
        let error = |e| KjResult::Err(format!("kj ping: {e}"));
        // Client placement wins even over opt-out and the rate limit, unless a
        // 1:1 sidecar driver is attached to run turns for it.
        if db.context_placement(target).map_err(error)? == crate::kernel_db::ContextPlacement::Client
            && !self.kernel().sidecars().is_attached(target)
        {
            return Ok(PingRecipient { row, name, disposition: PingDisposition::Client });
        }
        let facts = db.context_facts(target).map_err(error)?;
        if facts.is_root_console || facts.is_console {
            return Err(KjResult::Err(format!("kj ping: '{name}' is a console and does not accept pings")));
        }
        if let Some(performer) = row.performer
            && !db.character_accepts_pings(performer).map_err(error)?
        {
            return Err(KjResult::Err(format!("kj ping: '{}' does not accept pings", db.name_for(performer))));
        }
        let disposition = if !row.is_archived() && row.context_state == ContextState::Live
            && row.performer.is_some() && crate::runtime::turn_identity::refuse_a_persons_context(&db, target).is_ok()
        {
            PingDisposition::Wake
        } else {
            PingDisposition::Quiet
        };
        Ok(PingRecipient { row, name, disposition })
    }

    pub(super) async fn ping_context(&self, target: ContextId, caller: &KjCaller) -> KjResult {
        if let Err(why) = self.check_context_input(target, caller.inv.actor_id, caller).await {
            return KjResult::Err(format!("kj ping: {why}"));
        }
        let PingRecipient { row: target_row, name: target_name, disposition } = match self.ping_recipient(target) {
            Ok(recipient) => recipient,
            Err(answer) => return answer,
        };
        if matches!(disposition, PingDisposition::Client) {
            return Self::client_driven_ack(target, &target_name);
        }

        if let Err(e) = self
            .ping_rate_limiter()
            .check_and_record((caller.inv.actor_id, target), now_millis() as i64)
        {
            return KjResult::Err(format!(
                "kj ping: rate limit exceeded: at most {} pings per {}s to the same target",
                e.limit, e.window_secs
            ));
        }

        // Contexts that cannot run turns (archived, concluded, staging, person,
        // no performer, refusal-held, or empty) accept the ping as a no-op
        // without leaking their state to the caller.
        if matches!(disposition, PingDisposition::Quiet) || self.kernel().refusal_hold(target).is_err() {
            return Self::ping_ack(target, &target_name);
        }
        if !self.block_store().contains(target)
            && self.block_store().load_one_from_db(target).is_err()
        {
            return Self::ping_ack(target, &target_name);
        }
        let Some(tail) = self.block_store().last_block_id(target) else {
            return Self::ping_ack(target, &target_name);
        };

        let notice = self.build_ping_notice(caller, &target_row);

        // If a turn is already in flight, write the trusted notice and offer it
        // to the running turn's ingress. It will be delivered on the next tool
        // round or start one coalesced follow-up turn when the current turn ends.
        if self.kernel().turn_in_flight(target) {
            let block = match self.insert_ping_block(target, &tail, &notice) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj ping: {e}")),
            };
            let live = crate::runtime::turn_state::LiveInput {
                block,
                wake: crate::runtime::turn_state::Wake::Ping {
                    principal: caller.inv.actor_id,
                },
            };
            if self.kernel().turns().offer_input(target, live.clone()) {
                return Self::ping_ack(target, &target_name);
            }
            // The turn finished or is stopping; start one if the context is idle.
            let request = crate::runtime::turn_request::TurnRequest {
                context_id: target,
                after_block_id: block,
                content: String::new(),
                principal_id: caller.inv.actor_id,
                continuation_epoch: None,
                score: None,
            };
            return match self.kernel().request_turn_if_idle(request) {
                Ok(crate::runtime::turn_request::TurnAdmission::Accepted { .. }) => Self::ping_ack(target, &target_name),
                Ok(crate::runtime::turn_request::TurnAdmission::AlreadyActive) => self.offer_to_running_turn(target, &target_name, live),
                Err(e) => KjResult::Err(Self::notice_without_turn(&target_name, &e)),
            };
        }

        // Idle path: reserve runtime slot and context admission before writing
        // the block (`docs/resource-admission.md`, rule 1).
        let slot = match self.kernel().reserve_runtime_slot() {
            Ok(slot) => slot,
            Err(e) => return KjResult::Err(format!("kj ping: turn was not admitted: {e}")),
        };
        let admission = {
            let db = self.kernel_db().lock();
            match crate::runtime::admission::ContextAdmission::acquire(&db, target) {
                Ok(admission) => admission,
                Err(e) => return KjResult::Err(format!("kj ping: turn was not admitted: {e}")),
            }
        };

        let block = match self.insert_ping_block(target, &tail, &notice) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj ping: {e}")),
        };

        let request = crate::runtime::turn_request::TurnRequest {
            context_id: target,
            after_block_id: block,
            content: String::new(),
            principal_id: caller.inv.actor_id,
            continuation_epoch: None,
            score: None,
        };
        match self.kernel().request_turn_if_idle_admitted(request, slot, admission) {
            Ok(crate::runtime::turn_request::TurnAdmission::Accepted { .. }) => {}
            Ok(crate::runtime::turn_request::TurnAdmission::AlreadyActive) => {
                // A turn started in the window between our check and admission.
                let live = crate::runtime::turn_state::LiveInput {
                    block,
                    wake: crate::runtime::turn_state::Wake::Ping {
                        principal: caller.inv.actor_id,
                    },
                };
                return self.offer_to_running_turn(target, &target_name, live);
            }
            Err(e) => return KjResult::Err(Self::notice_without_turn(&target_name, &e)),
        }

        Self::ping_ack(target, &target_name)
    }

    /// The error for a notice that is in the target's log while no turn was
    /// admitted to read it.
    fn notice_without_turn(target_name: &str, reason: &str) -> String {
        format!(
            "kj ping: the notice was written to '{target_name}' but no turn was admitted: {reason}; \
             it waits in its log until its next turn starts"
        )
    }

    /// Hand a written notice to the turn that kept a new one from starting.
    /// A turn that does not take it leaves it in the log until the target's
    /// next turn starts, and the ack says so.
    fn offer_to_running_turn(
        &self,
        target: ContextId,
        target_name: &str,
        live: crate::runtime::turn_state::LiveInput,
    ) -> KjResult {
        if self.kernel().turns().offer_input(target, live) {
            return Self::ping_ack(target, target_name);
        }
        KjResult::Ok {
            message: format!(
                "pinged '{target_name}'; the running turn did not take the notice, \
                 so it waits in its log until its next turn starts"
            ),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(serde_json::json!({
                "context_id": target.to_hex(),
            })),
        }
    }

    fn client_driven_ack(target: ContextId, target_name: &str) -> KjResult {
        KjResult::Ok {
            message: format!(
                "'{target_name}' is driven by an external client: no turn started and nothing was written; \
                 send content with `kj drift push '{target_name}' '<text>'`"
            ),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(serde_json::json!({
                "context_id": target.to_hex(),
                "client_driven": true,
                "turn": "none",
            })),
        }
    }

    fn ping_ack(target: ContextId, target_name: &str) -> KjResult {
        KjResult::Ok {
            message: format!("pinged '{target_name}'"),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(serde_json::json!({
                "context_id": target.to_hex(),
            })),
        }
    }

    fn insert_ping_block(
        &self,
        target: ContextId,
        after: &kaijutsu_types::BlockId,
        notice: &str,
    ) -> Result<kaijutsu_types::BlockId, String> {
        self.block_store()
            .insert_block_as(
                target,
                None,
                Some(after),
                Role::System,
                BlockKind::Notification,
                notice.to_string(),
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .map_err(|e| format!("failed to write ping notice: {e}"))
    }

    /// Assemble the kernel-authored notice delivered to the pinged context.
    /// Names the sender and attaches compact pointers (never bodies) to any
    /// recent posts the sender wrote on boards shared with the target.
    fn build_ping_notice(
        &self,
        caller: &KjCaller,
        target: &crate::kernel_db::ContextRow,
    ) -> String {
        let now_ms = now_millis() as i64;
        let cutoff = now_ms.saturating_sub(BOARD_HINT_WINDOW_MS);

        let (sender_desc, candidate_topics) = {
            let db = self.kernel_db().lock();
            let sender_char = db.name_for(caller.inv.actor_id);
            let (sender_ctx_name, relation) = match caller.inv.context_id {
                Some(src) => {
                    let src_name = db
                        .get_context(src)
                        .ok()
                        .flatten()
                        .and_then(|r| r.label)
                        .filter(|l| !l.is_empty())
                        .unwrap_or_else(|| src.short());
                    let src_supervisor = db.supervisor_of(src).ok().flatten();
                    let rel = if target.supervisor_ctx == Some(src) {
                        Some("your supervisor")
                    } else if src_supervisor == Some(target.context_id) {
                        Some("your actor")
                    } else if target.supervisor_ctx.is_some() && target.supervisor_ctx == src_supervisor {
                        Some("sibling")
                    } else {
                        None
                    };
                    (Some(src_name), rel)
                }
                None => (None, None),
            };
            let desc = match (sender_ctx_name, relation) {
                (Some(ctx), Some(rel)) => format!("{ctx} ({sender_char}, {rel})"),
                (Some(ctx), None) => format!("{ctx} ({sender_char})"),
                (None, _) => sender_char.clone(),
            };

            // Collect shared boards visible to the target: its own working
            // board, its supervisor's working board, and boards owned by its
            // performer character.
            let mut boards: Vec<kaijutsu_types::BoardId> = Vec::new();
            if let Some(bid) = target.board_id {
                boards.push(bid);
            }
            if let Some(supervisor_ctx) = target.supervisor_ctx
                && let Ok(Some(supervisor_row)) = db.get_context(supervisor_ctx)
                && let Some(bid) = supervisor_row.board_id
                && !boards.contains(&bid)
            {
                boards.push(bid);
            }
            if let Some(performer) = target.performer
                && let Ok(char_boards) = db.list_character_boards(performer, false)
            {
                for b in char_boards {
                    if !boards.contains(&b.board_id) {
                        boards.push(b.board_id);
                    }
                }
            }

            let mut topics: Vec<(i64, String, ContextId)> = Vec::new();
            for bid in boards {
                if let Ok(rows) = db.list_topics(bid, None, None, Some(10)) {
                    for topic in rows {
                        if topic.status == kaijutsu_types::TopicStatus::Archived
                            || topic.last_post_at < cutoff
                        {
                            continue;
                        }
                        topics.push((topic.last_post_at, topic.title, topic.document_id));
                    }
                }
            }
            topics.sort_by_key(|t| std::cmp::Reverse(t.0));
            ((desc, sender_char), topics)
        };

        let (desc, sender_char) = sender_desc;
        let mut hints: Vec<String> = Vec::new();
        for (_ts, title, doc_id) in candidate_topics {
            if hints.len() >= MAX_BOARD_HINTS {
                break;
            }
            if !self.block_store().contains(doc_id)
                && self.block_store().load_one_from_db(doc_id).is_err()
            {
                continue;
            }
            let Ok(snaps) = self.block_store().non_draft_snapshots(doc_id) else {
                continue;
            };
            // Number before filtering, just like `kj board read`.
            if let Some((idx, _)) = snaps
                .iter()
                .enumerate()
                .rev()
                .find(|(_, b)| !b.excluded && b.id.principal_id == caller.inv.actor_id && b.created_at as i64 >= cutoff)
            {
                hints.push(format!(
                    "- \"{title}\" #{} — `kj board read '{}'`",
                    idx + 1,
                    doc_id.short()
                ));
            }
        }

        if hints.is_empty() {
            format!("Ping from {desc}.")
        } else {
            format!(
                "Ping from {desc}.\nRecent board posts by {sender_char}:\n{}",
                hints.join("\n")
            )
        }
    }
}

#[cfg(test)]
mod tests;
