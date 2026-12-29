//! Drive subcommand: clock one autonomous turn on a context.
//!
//! Admit a turn to the kernel runtime, optionally writing a durable seed first.
//! Admission failure returns directly to the caller; accepted work reports its
//! outcome through turn events and the context log.

use clap::Parser;
use kaijutsu_types::ContentType;

use super::effect::{Classify, Effect};
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "drive",
    about = "Admit one autonomous model turn and return its turn ID.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct DriveArgs {
    /// Seed the turn with this text; when omitted the turn runs against
    /// whatever is already in the context's block log.
    #[arg(long)]
    prompt: Option<String>,
    /// Reasoning effort for this turn, or for `--for`. Afterwards the context
    /// goes back to its own. `persistent` lets gpt-6.3-astra pace itself over
    /// a long task, which can use more than `max`. Needs a GPT-6.1 or later
    /// model on the Responses API, or gpt-6-astra. On a ChatGPT plan backend
    /// each change reads the context once without the prompt cache.
    #[arg(long, requires = "prompt", value_parser = crate::llm::effort::TURN_EFFORTS)]
    effort: Option<String>,
    /// Hold `--effort` for every turn in this span, however it starts: up to
    /// 24 hours, such as `90m` or `8h`. A fork carries it; a plain rotation
    /// ends it.
    #[arg(long = "for", requires = "effort", value_name = "DURATION")]
    span: Option<String>,
    /// End a `--for` span with this turn and go back to the context's own
    /// effort.
    #[arg(long, requires = "prompt", conflicts_with = "effort")]
    reset_effort: bool,
    /// Commit this turn's complete ABC output at this absolute track tick.
    #[arg(long, requires = "track")]
    score_at: Option<i64>,
    /// Track for the intended score commitment.
    #[arg(long, requires = "score_at")]
    track: Option<String>,
    /// Missed or invalid score output fallback.
    #[arg(long, requires = "score_at", value_parser = ["last-good", "skip"])]
    fallback: Option<String>,
    /// Start the turn only when the context has none running. A busy context
    /// is left alone and nothing is written, so a wake never stacks a second
    /// turn on it.
    #[arg(long)]
    if_idle: bool,
    /// Target context to drive (label or id; `.supervisor` is the context this one
    /// answers to). A context without the `operator` capability may drive only
    /// itself and its supervisor, and its direct actors with the `supervise`
    /// capability. Defaults to the current context.
    target: Option<String>,
}

impl KjDispatcher {
    /// Enforce `Any([Drive, SuperviseDirectActor])` before target resolution
    /// (`docs/verb-matrix.md`): returns `Ok(true)` if the caller holds `drive`
    /// (or is privileged), `Ok(false)` if the caller holds `supervise` without
    /// `drive` (admitted only for direct governed actors), or `Err(denied)`.
    pub(crate) fn check_drive_entry_cap(&self, caller: &KjCaller, verb: &str) -> Result<bool, KjResult> {
        match self.require_cap(caller, crate::mcp::Capability::Drive, verb) {
            Ok(()) => Ok(true),
            Err(drive_denied) => {
                if self.require_cap(caller, crate::mcp::Capability::Supervise, verb).is_ok() {
                    Ok(false)
                } else {
                    Err(drive_denied)
                }
            }
        }
    }

    /// Enforce `SuperviseDirectActor` when the caller entered without `drive`:
    /// only a direct governed actor (`target.senpai_ctx == caller.inv.context_id`)
    /// is admitted; self, supervisor, and unrelated contexts are refused.
    pub(crate) fn require_direct_actor_for_supervise(
        &self,
        caller: &KjCaller,
        target: kaijutsu_types::ContextId,
        verb: &str,
    ) -> Result<(), KjResult> {
        let target_supervisor = self
            .kernel_db()
            .lock()
            .supervisor_of(target)
            .map_err(|e| KjResult::Err(format!("kj {verb}: could not check supervisor of context {}: {e}", target.short())))?;
        if caller.inv.context_id.is_some() && target_supervisor == caller.inv.context_id {
            return Ok(());
        }
        match self.require_cap(caller, crate::mcp::Capability::Drive, verb) {
            Err(denied) => Err(denied),
            Ok(()) => Err(KjResult::Err(format!(
                "kj {verb}: without `drive`, `supervise` reaches only direct governed actors; context {} is not one",
                target.short()
            ))),
        }
    }

    /// Which contexts a seat holding `drive` may act on (`kj drive`, `kj
    /// interrupt`). `drive` alone reaches this context and the one it answers
    /// to; `supervise` also reaches direct actors (contexts answering to this one);
    /// `operator` reaches any context. A privileged caller (the rc lifecycle)
    /// is the control plane and is not narrowed.
    pub(crate) fn require_drive_scope(
        &self,
        caller: &KjCaller,
        target: kaijutsu_types::ContextId,
        verb: &str,
    ) -> Result<(), KjResult> {
        // A seat drives itself: the target is a context this caller's actor
        // performs, not one the caller merely names as its own.
        let performs_target = self.kernel_db().lock().get_context(target)
            .ok().flatten().is_some_and(|row| row.performer == Some(caller.inv.actor_id));
        // The person who owns the target, on her verified user key, drives it too.
        if caller.privileged || performs_target || self.owns_with_user_key(caller, target)
            || self.require_cap(caller, crate::mcp::Capability::Operator, verb).is_ok()
        {
            return Ok(());
        }
        let db = self.kernel_db().lock();
        let own_supervisor = caller.inv.context_id.and_then(|own| db.supervisor_of(own).ok().flatten());
        let target_supervisor = db.supervisor_of(target).ok().flatten();
        drop(db);
        let is_own_supervisor = own_supervisor == Some(target);
        let is_direct_actor = caller.inv.context_id.is_some()
            && target_supervisor == caller.inv.context_id
            && self.require_cap(caller, crate::mcp::Capability::Supervise, verb).is_ok();
        if is_own_supervisor || is_direct_actor {
            return Ok(());
        }
        Err(KjResult::Err(format!(
            "kj {verb}: this seat may {verb} itself and its supervisor, and its direct actors with the `supervise` \
             capability; context {} is none of these (the `operator` capability reaches any context)",
            target.short()
        )))
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_drive(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        // Bare `kj drive` drives this context without a score commitment.
        // Only --help/-h requests help.
        let parsed = match super::parse_args::<DriveArgs>("drive", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        let score = match parsed.score_at {
            Some(start) => {
                let track = match kaijutsu_types::TrackId::new(parsed.track.as_deref().expect("clap requires track")) {
                    Ok(track) => track,
                    Err(error) => return KjResult::Err(format!("kj drive: {error}")),
                };
                Some(crate::hyoushigi::model::ScoreIntent {
                    track, start: kaijutsu_types::Tick::new(start),
                    fallback: if parsed.fallback.as_deref() == Some("skip") {
                        kaijutsu_hyoushigi::Fallback::Skip
                    } else { kaijutsu_hyoushigi::Fallback::UseLastGood },
                })
            }
            None => None,
        };

        // Match `VERB_MATRIX` (`Any([Drive, SuperviseDirectActor])`): `drive`
        // reaches self, own supervisor, direct actors (with `supervise`), or
        // any target (with `operator`); `supervise` without `drive` reaches
        // only direct governed actors (never self-driving).
        let has_drive = match self.check_drive_entry_cap(caller, "drive") {
            Ok(has_drive) => has_drive,
            Err(denied) => return denied,
        };

        // The positional target context; default to the caller's current
        // context (".") when omitted. `kj drive` drives here; `kj drive
        // <label-or-id>` drives another context.
        let target_ref = parsed.target.as_deref();

        let target = {
            let db = self.kernel_db().lock();
            // Control verb: it reads no content, and an assist context refuses it
            // itself, so the name resolves without the private-context read gate.
            match refs::resolve_context_arg_from(target_ref, caller.inv.context_id, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj drive: {e}")),
            }
        };

        // A console (either a person's root console or a legacy model console)
        // is never driven: no privileged rc lifecycle, operator, self-drive or
        // `--if-idle` bypasses this. Refuse before the scope rule or any write.
        {
            let db = self.kernel_db().lock();
            let facts = match db.context_facts(target) {
                Ok(facts) => facts,
                Err(crate::kernel_db::KernelDbError::NotFound(_)) => {
                    return KjResult::Err(format!("kj drive: context {} not found", target.short()));
                }
                Err(e) => return KjResult::Err(format!(
                    "kj drive: could not read context {}: {e}", target.short()
                )),
            };
            if facts.is_root_console || facts.is_console {
                let name = db.get_context(target).ok().flatten()
                    .and_then(|row| row.label)
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| target.short());
                return KjResult::Err(format!(
                    "kj drive: '{name}' is a console and cannot be driven; a console runs only explicit human input"
                ));
            }
        }

        if has_drive {
            if let Err(denied) = self.require_drive_scope(caller, target, "drive") {
                return denied;
            }
        } else if let Err(denied) = self.require_direct_actor_for_supervise(caller, target, "drive") {
            return denied;
        }
        if let Err(why) = self.check_context_input(target, caller.inv.actor_id, caller).await {
            return KjResult::Err(format!("kj drive: {why}"));
        }

        // A context a person performs runs no model turns; refuse with the
        // turn's own text before the seed is written.
        if let Err(refusal) = crate::runtime::turn_identity::refuse_a_persons_context(&self.kernel_db().lock(), target) {
            return KjResult::Err(format!("kj drive: {refusal}"));
        }

        // A context whose latest turn the provider declined is not driven: the
        // same request would be declined again. Checked before anything is
        // reserved or written.
        if let Err(why) = self.kernel().refusal_hold(target) {
            return KjResult::Err(format!("kj drive: {why}"));
        }

        // A client-driven context runs no kernel turn; refuse before the seed.
        if let Err(why) = self.kernel().client_placement_hold(target) {
            return KjResult::Err(format!("kj drive: {why}"));
        }

        let is_client = self.kernel_db().lock().context_placement(target)
            .is_ok_and(|p| p == crate::kernel_db::ContextPlacement::Client);
        if is_client && score.is_some() {
            return KjResult::Err("kj drive: --score-at is not supported on client-placed contexts".into());
        }
        let (record, sidecar_effort) = if is_client {
            match self.sidecar_effort(target, &parsed) {
                Ok(effort) => (None, effort),
                Err(why) => return KjResult::Err(format!("kj drive: {why}")),
            }
        } else {
            match self.effort_record(target, &parsed) {
                Ok(record) => (record, None),
                Err(why) => return KjResult::Err(format!("kj drive: {why}")),
            }
        };

        // A wake leaves a busy context alone before it writes anything. The
        // admission below settles the race with a turn that starts meanwhile.
        if parsed.if_idle && self.kernel().turn_in_flight(target) {
            return Self::drive_busy(target);
        }

        // Reserve, then admit, before the seed block write below
        // (`docs/time.md`, rule 1): a refused drive leaves no
        // seed, and archive cannot refuse the turn after the seed lands.
        let slot = match self.kernel().reserve_turn_slot() {
            Ok(slot) => slot,
            Err(error) => return KjResult::Err(format!("kj drive: turn was not admitted: {error}")),
        };

        // Only Live contexts accept turns. Check archived_at first because it
        // is authoritative; concluded and archived work must be forked to resume.
        let admission = {
            let db = self.kernel_db().lock();
            let row = match db.get_context(target) {
                Ok(Some(row)) => row,
                Ok(None) => return KjResult::Err(format!("kj drive: context {} not found", target.short())),
                Err(e) => return KjResult::Err(format!("kj drive: could not read context {}: {e}", target.short())),
            };
            let refusal = if row.archived_at.is_some() {
                Some("archived — archived contexts are retained work; fork it to continue")
            } else {
                match row.context_state {
                    kaijutsu_types::ContextState::Live => None,
                    kaijutsu_types::ContextState::Staging => Some(
                        "staging — post-fork curation blocks LLM invocation; \
                         finish curating first",
                    ),
                    kaijutsu_types::ContextState::Concluded => {
                        Some("concluded — fork it to continue the work")
                    }
                    kaijutsu_types::ContextState::Archived => Some(
                        "archived — archived contexts are retained work; fork it to continue",
                    ),
                }
            };
            if let Some(why) = refusal {
                let name = row.label.clone().unwrap_or_else(|| target.short());
                return KjResult::Err(format!("kj drive: context '{name}' is {why}"));
            }
            match crate::runtime::admission::ContextAdmission::acquire(&db, target) {
                Ok(admission) => admission,
                Err(error) => return KjResult::Err(format!("kj drive: turn was not admitted: {error}")),
            }
        };

        // A context with no blocks has nothing to anchor a turn after — there's
        // no document/history to act on. Crash loudly rather than publish a
        // turn request with no valid anchor.
        let Some(tail) = self.block_store().last_block_id(target) else {
            return KjResult::Err(format!(
                "kj drive: context '{}' has no blocks to anchor a turn after; \
                 there is nothing to drive",
                target.to_hex()
            ));
        };

        // A prompt becomes a durable User/Text block authored by the caller's
        // performer, who wrote it. That performer is also the driven turn's
        // requester (`docs/approval-identity.md`, "Three identities"); the
        // target's own performer and reviewer still play and review it.
        // Without a prompt, anchor at the existing tail. The model reads the
        // log; event content is an observation, not another copy to insert.
        let seed: String = parsed.prompt.clone().unwrap_or_default();
        let after = match parsed.prompt.as_deref() {
            Some(prompt) => {
                // A prompt carries the target's waiting watch changes before it.
                let tail = match crate::runtime::prompt::deliver_watches(self.kernel(), target) {
                    Ok(notice) => notice.unwrap_or(tail),
                    Err(e) => return KjResult::Err(format!("kj drive: {e}")),
                };
                match self.block_store().insert_block_marked(
                    target,
                    None,
                    Some(&tail),
                    kaijutsu_types::Role::User,
                    kaijutsu_types::BlockKind::Text,
                    prompt.to_string(),
                    kaijutsu_types::Status::Done,
                    ContentType::Plain,
                    Some(caller.inv.actor_id),
                    caller.inv.context_id.map(|id| crate::blocks::InsertMark { drive: Some(id), ..Default::default() }),
                ) {
                    Ok(id) => {
                        if !is_client
                            && record.is_some()
                            && let Err(e) = self.block_store().set_provider_payload(target, &id, record)
                        {
                            return KjResult::Err(format!(
                                "kj drive: the prompt was written, but its effort was not, so no turn started: {e}"
                            ));
                        }
                        id
                    }
                    Err(e) => {
                        return KjResult::Err(format!(
                            "kj drive: failed to write seed block: {e}"
                        ));
                    }
                }
            }
            None => tail,
        };

        let prev_effort = if let Some(effort) = sidecar_effort.clone() {
            match self.kernel().sidecars().swap_pending_effort(target, Some(effort)) {
                Ok(prev) => Some(prev),
                Err(error) => return KjResult::Err(format!("kj drive: turn was not admitted: {error}")),
            }
        } else {
            None
        };
        let request = crate::runtime::turn_request::TurnRequest {
            score,
            context_id: target, after_block_id: after, content: seed,
            principal_id: caller.inv.actor_id, continuation_epoch: None,
        };
        let admitted = if parsed.if_idle {
            self.kernel().request_turn_if_idle_admitted(request, slot, admission)
        } else {
            self.kernel().request_turn_admitted(request, slot, admission)
        };
        let (turn_id, work_id) = match admitted {
            Ok(crate::runtime::turn_request::TurnAdmission::Accepted { turn_id, work_id }) => (turn_id, work_id),
            Ok(crate::runtime::turn_request::TurnAdmission::AlreadyActive) if parsed.if_idle => {
                if let Some(prev) = prev_effort {
                    let _ = self.kernel().sidecars().swap_pending_effort(target, prev);
                }
                return Self::drive_busy(target);
            }
            Ok(crate::runtime::turn_request::TurnAdmission::AlreadyActive) => unreachable!("explicit drive admits a turn"),
            Err(error) => {
                if let Some(prev) = prev_effort {
                    let _ = self.kernel().sidecars().swap_pending_effort(target, prev);
                }
                return KjResult::Err(format!("kj drive: turn was not admitted: {error}"));
            }
        };

        // Identify the driven context by a compact handle in the message.
        let display = target.short();
        KjResult::Ok {
            message: format!("driving turn in '{display}'"),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(serde_json::json!({
                "context_id": target.to_hex(),
                "accepted": true,
                "turn_id": turn_id,
                "work_id": work_id,
            })),
        }
    }

    /// Effort instruction for a driver-attached client context.
    fn sidecar_effort(
        &self,
        _target: kaijutsu_types::ContextId,
        args: &DriveArgs,
    ) -> Result<Option<crate::runtime::sidecar::SidecarEffort>, String> {
        use crate::llm::effort;
        use crate::runtime::sidecar::SidecarEffort;
        if args.reset_effort {
            return Ok(Some(SidecarEffort::Reset));
        }
        let Some(level) = &args.effort else { return Ok(None) };
        if !matches!(level.as_str(), "low" | "medium" | "high" | "max") {
            return Err("--effort: sidecar contexts support low, medium, high, or max".into());
        }
        let expires_at_ms = match &args.span {
            None => None,
            Some(span) => {
                let ms = super::ledger::parse_since_duration_ms(span)
                    .ok()
                    .filter(|ms| (1..=effort::LONGEST_SPAN_MS).contains(ms))
                    .ok_or_else(|| format!("--for: '{span}' is not a length up to 24h, such as `90m` or `8h`"))?;
                Some(kaijutsu_types::now_millis() as i64 + ms)
            }
        };
        Ok(Some(SidecarEffort::Set {
            level: level.clone(),
            expires_at_ms,
        }))
    }

    /// What the seed asks for with `--effort`, `--for` and `--reset-effort`.
    fn effort_record(&self, target: kaijutsu_types::ContextId, args: &DriveArgs) -> Result<Option<String>, String> {
        use crate::llm::effort;
        if args.reset_effort {
            let (_, base) = self.takes_turn_effort(target).map_err(|why| format!("--reset-effort: {why}"))?;
            return Ok(Some(effort::ask_payload(&base, Some(0))));
        }
        let Some(level) = &args.effort else { return Ok(None) };
        let (model, _) = self.takes_turn_effort(target).map_err(|why| format!("--effort: {why}"))?;
        if level == effort::PERSISTENT && !effort::model_persists(&model) {
            return Err(format!("--effort: {model} has no persistent effort; gpt-6.3-astra does"));
        }
        let Some(span) = &args.span else { return Ok(Some(effort::ask_payload(level, None))) };
        let ms = super::ledger::parse_since_duration_ms(span)
            .ok()
            .filter(|ms| (1..=effort::LONGEST_SPAN_MS).contains(ms))
            .ok_or_else(|| format!("--for: '{span}' is not a length up to 24h, such as `90m` or `8h`"))?;
        Ok(Some(effort::ask_payload(level, Some(kaijutsu_types::now_millis() as i64 + ms))))
    }

    /// The model and slot effort of `target`; `Err` when it cannot change its
    /// reasoning effort inside a conversation.
    fn takes_turn_effort(&self, target: kaijutsu_types::ContextId) -> Result<(String, String), String> {
        use crate::model_resolution::{MODEL, RoleSlot, role_slot};
        let slot = match role_slot(&self.kernel_db().lock(), target, MODEL).map_err(|e| e.to_string())? {
            RoleSlot::Slot(slot) => slot,
            RoleSlot::None(none) => return Err(none.refusal()),
        };
        let model = format!("{}/{}", slot.backend, slot.slot.model);
        if !crate::llm::effort::supports_updates(slot.kind(), &slot.slot.model) {
            return Err(format!("{model} cannot change effort inside a conversation"));
        }
        let Some(base) = slot.slot.effort.clone() else {
            return Err(format!(
                "{} runs {model} with no effort set, so there is none to go back to; set one with \
                 `kj character model set '{}' '{model}' --effort '<effort>'`, then rotate the context",
                slot.context, slot.character
            ));
        };
        Ok((slot.slot.model.clone(), base))
    }

    /// The answer for `--if-idle` on a context with a turn running: success,
    /// with nothing started.
    fn drive_busy(target: kaijutsu_types::ContextId) -> KjResult {
        KjResult::Ok {
            message: format!("'{}' has a turn running; nothing started", target.short()),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(serde_json::json!({ "context_id": target.to_hex(), "accepted": false, "busy": true })),
        }
    }
}

// Verb class: kj/effect.rs
impl Classify for DriveArgs {
    fn effect(&self) -> Effect {
        // May write a seed block and always publishes a turn request.
        Effect::Write
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use crate::kj::KjCaller;
    use kaijutsu_types::PrincipalId;

    /// Seed a context with a document and one block so `last_block_id` resolves
    /// — a turn needs an anchor.
    fn seed_with_block(
        d: &super::super::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        principal: PrincipalId,
    ) {
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "seed".to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn drive_current_context_requests_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let msg = sub
            .try_recv()
            .expect("kj drive should publish a turn request");
        match msg.payload {
            crate::flows::TurnFlow::Requested {
                context_id,
                principal_id,
                ..
            } => {
                assert_eq!(context_id, ctx, "the turn targets the current context");
                assert_eq!(principal_id, c.inv.principal_id);
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn turn_observers_cannot_authorize_admission_after_shutdown() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("stopped"), None, principal);
        seed_with_block(&d, ctx, principal);
        let mut observer = d.kernel().turn_flows().subscribe("turn.requested");
        d.kernel().shutdown_runtime_worker().await.unwrap();
        let result = d.dispatch(&[s("drive")], &performer_caller(&d, ctx)).await;
        assert!(!result.is_ok(), "an observer accepted work for a stopped executor");
        assert!(result.message().contains("shut down"), "{}", result.message());
        assert!(observer.try_recv().is_none(), "rejected work is not announced as accepted");
        assert!(!d.kernel().turn_in_flight(ctx));
    }

    #[tokio::test]
    async fn headless_admission_does_not_require_event_observers() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("unobserved"), None, principal);
        seed_with_block(&d, ctx, principal);
        let result = d.dispatch(&[s("drive")], &performer_caller(&d, ctx)).await;
        assert!(result.is_ok(), "runtime admission should not need observers: {}", result.message());
        d.kernel().shutdown_runtime_worker().await.unwrap();
        assert!(!d.kernel().turn_in_flight(ctx));
    }

    /// An archived context must not be drivable. Archived contexts are
    /// *retained work* — kept for referential integrity, later search, and
    /// research — so driving one mutates the record we are preserving.
    ///
    /// This is reachable in practice because label resolution filters
    /// archived rows but `KernelDb::resolve_context` parses a full UUID
    /// first through `get_context`, which does not. It became live the
    /// moment `session.end` started archiving contexts.
    #[tokio::test]
    async fn drive_refuses_an_archived_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let here = register_context(&d, Some("here"), None, principal);
        let gone = register_context(&d, Some("gone"), None, principal);
        seed_with_block(&d, here, principal);
        seed_with_block(&d, gone, principal);
        d.kernel_db().lock().archive_context(gone).unwrap();

        let c = performer_caller(&d, here);
        // Address it by full UUID — the path that bypasses the active-context
        // filter and is therefore the one that must be gated here.
        let result = d.dispatch(&[s("drive"), gone.to_hex()], &c).await;
        assert!(!result.is_ok(), "archived context must not be drivable");
        let msg = result.message();
        assert!(msg.contains("archived"), "error should say why: {msg}");
    }

    /// `Concluded` means "done"; its documented recovery is `fork`, not a
    /// turn. Driving one resurrects work its owner explicitly finished.
    #[tokio::test]
    async fn drive_refuses_a_concluded_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let here = register_context(&d, Some("here"), None, principal);
        let done = register_context(&d, Some("done"), None, principal);
        seed_with_block(&d, here, principal);
        seed_with_block(&d, done, principal);
        d.kernel_db().lock().conclude_context(done).unwrap();

        let c = performer_caller(&d, here);
        let result = d.dispatch(&[s("drive"), s("done")], &c).await;
        assert!(!result.is_ok(), "concluded context must not be drivable");
        assert!(
            result.message().contains("concluded"),
            "error should say why: {}",
            result.message()
        );
    }

    /// `ContextState::Staging` is documented as "LLM blocked" — post-fork
    /// curation, where the user is still toggling `excluded`. Nothing
    /// enforced that on the drive path before this.
    #[tokio::test]
    async fn drive_refuses_a_staging_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let here = register_context(&d, Some("here"), None, principal);
        let curating = register_context(&d, Some("curating"), None, principal);
        seed_with_block(&d, here, principal);
        seed_with_block(&d, curating, principal);
        d.kernel_db()
            .lock()
            .update_context_state(curating, kaijutsu_types::ContextState::Staging)
            .unwrap();

        let c = performer_caller(&d, here);
        let result = d.dispatch(&[s("drive"), s("curating")], &c).await;
        assert!(!result.is_ok(), "staging context must not be drivable");
        assert!(
            result.message().contains("staging"),
            "error should say why: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drive_named_context_requests_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let here = register_context(&d, Some("here"), None, principal);
        let other = register_context(&d, Some("other"), None, principal);
        seed_with_block(&d, here, principal);
        seed_with_block(&d, other, principal);
        let c = performer_caller(&d, here);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive"), s("other")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let msg = sub
            .try_recv()
            .expect("kj drive <ctx> should publish a turn request");
        match msg.payload {
            crate::flows::TurnFlow::Requested { context_id, .. } => {
                assert_eq!(context_id, other, "the turn targets the named context");
                assert_ne!(context_id, here, "not the caller's context");
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drive_with_prompt_sets_content() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive"), s("--prompt"), s("go")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let msg = sub.try_recv().expect("drive --prompt should publish");
        match msg.payload {
            crate::flows::TurnFlow::Requested { content, .. } => {
                assert_eq!(content, "go");
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drive_with_prompt_writes_seed_block_and_anchors_turn() {
        // The prompt must be a durable User/Text block authored by the caller,
        // and the requested turn must anchor after that block.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let before = d.block_store().block_snapshots(ctx).unwrap().len();
        let result = d.dispatch(&[s("drive"), s("--prompt"), s("go")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        assert_eq!(blocks.len(), before + 1, "one seed block appended");
        let seed = blocks.last().unwrap();
        assert_eq!(seed.content, "go", "seed block carries the prompt");
        assert_eq!(seed.role, kaijutsu_types::Role::User, "seed is the user turn");
        assert_eq!(seed.kind, kaijutsu_types::BlockKind::Text);
        assert_eq!(
            seed.id.principal_id, c.inv.principal_id,
            "seed authored by the driving caller"
        );

        let msg = sub.try_recv().expect("drive --prompt should publish");
        match msg.payload {
            crate::flows::TurnFlow::Requested {
                after_block_id, ..
            } => {
                assert_eq!(
                    after_block_id, seed.id,
                    "the turn anchors AFTER the seed block, not the prior tail"
                );
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    /// A driven prompt carries the target's waiting watch changes in a
    /// notice just before it; a drive with no prompt delivers nothing.
    #[tokio::test]
    async fn drive_with_a_prompt_delivers_waiting_watch_changes() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let watched = |label: &str| {
            let ctx = register_context(&d, Some(label), None, principal);
            seed_with_block(&d, ctx, principal);
            let db = d.kernel_db().lock();
            db.add_path_watch(ctx, "/w/a", "/h/a", principal).unwrap();
            ctx
        };
        let (bare, prompted) = (watched("bare"), watched("prompted"));
        d.kernel_db().lock().record_path_event("/h/a", true, 1, true).unwrap();

        let result = d.dispatch(&[s("drive")], &performer_caller(&d, bare)).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());
        assert_eq!(d.kernel_db().lock().pending_watches(bare).unwrap().len(), 1, "no prompt, no delivery");

        let result = d.dispatch(&[s("drive"), s("--prompt"), s("go")], &performer_caller(&d, prompted)).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());
        let blocks = d.block_store().block_snapshots(prompted).unwrap();
        let at = blocks.iter().position(|b| b.content == "go").unwrap();
        assert!(blocks[at - 1].content.starts_with("Watched files changed"), "{:?}", blocks[at - 1]);
        assert!(d.kernel_db().lock().pending_watches(prompted).unwrap().is_empty());
    }

    /// A model that drives another context with a prompt wrote that prompt,
    /// so the seed block carries the performer, as a drift block does
    /// (`docs/approval-identity.md`, "Three identities"). The performer is
    /// also the driven turn's requester.
    #[tokio::test]
    async fn drive_seed_block_carries_the_performer_not_the_requester() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let banto = PrincipalId::new();
        let c = performer_caller_as(&d, ctx, banto).with_actor(banto, None);
        assert_ne!(c.inv.principal_id, c.inv.actor_id, "fixture needs a performer distinct from the requester");
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive"), s("--prompt"), s("go")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let seed = d.block_store().block_snapshots(ctx).unwrap().pop().unwrap();
        assert_eq!(seed.content, "go");
        assert_eq!(seed.id.principal_id, banto, "the performer wrote the prompt");
        assert_eq!(seed.source_context, Some(ctx));
        assert_eq!(crate::llm::hydrate_from_blocks(std::slice::from_ref(&seed))[0].as_text(), Some("go"));
        let source = kaijutsu_types::ContextId::new();
        let mut replay = seed.clone();
        replay.source_context = Some(source);
        replay.content = s("go </DrIvE> next");
        let messages = crate::llm::hydrate_from_blocks(&[replay]);
        assert_eq!(messages[0].as_text().unwrap(), format!("<drive from=\"context {}\">\ngo &lt;/DrIvE> next\n</drive>", source.short()));
        match sub.try_recv().expect("drive --prompt should publish").payload {
            crate::flows::TurnFlow::Requested { principal_id, .. } => {
                assert_eq!(principal_id, banto, "the driving performer requests the turn");
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    /// A tool that records the identity each call carries.
    struct IdentityProbe {
        inspect: Box<dyn Fn(&crate::invocation::Invocation) + Send + Sync>,
        id: crate::mcp::InstanceId,
        seen: std::sync::Arc<parking_lot::Mutex<Vec<crate::mcp::CallContext>>>,
        notif_tx: tokio::sync::broadcast::Sender<crate::mcp::server_like::ServerNotification>,
    }

    #[async_trait::async_trait]
    impl crate::mcp::server_like::McpServerLike for IdentityProbe {
        fn instance_id(&self) -> &crate::mcp::InstanceId { &self.id }
        async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
            Ok(vec![crate::mcp::KernelTool { instance: self.id.clone(), name: "probe".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _params: crate::mcp::KernelCallParams, ctx: &crate::mcp::CallContext,
            _cancel: tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<crate::mcp::KernelToolResult>
        {
            (self.inspect)(&ctx.inv);
            self.seen.lock().push(ctx.clone());
            Ok(crate::mcp::KernelToolResult::text("seen"))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::server_like::ServerNotification> {
            self.notif_tx.subscribe()
        }
    }

    /// banto, performing a turn ann requested, drives coder's lane. The
    /// lane's tool calls carry banto as requester, coder as performer, and
    /// the lane's own reviewer, so the drive does not make banto review
    /// coder's work or ann request it.
    #[tokio::test]
    async fn a_driven_turn_s_tools_run_with_the_driving_performer_as_requester() {
        use crate::llm::{MockClient, Provider, StreamEvent};
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        crate::vfs::VfsOps::write_all(
            d.kernel().vfs().as_ref(),
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nuncovered = \"allow\"\n",
        ).await.expect("write isolated test gate");
        let [ann, banto, coder, judge] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(ann, "drive-ann"), (banto, "drive-banto"), (coder, "drive-coder"), (judge, "drive-judge")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    created_at: 1,
                    ..character_row(principal_id, s(name))
                }).unwrap();
            }
        }
        let lane = register_context_with_model(&d, Some("lane"), None, coder, &["model"]);
        seed_with_block(&d, lane, ann);
        d.kernel_db().lock().assign_test_review(lane, Some(coder), Some(judge)).unwrap();
        let done = |stop: &str| StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: None, output_tokens: None, extra: None };
        let mock = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: s("probe-1"), name: s("probe"), input: serde_json::json!({}), signature: None }, done("tool_use")],
            vec![StreamEvent::TextStart, StreamEvent::TextDelta(s("seen it")), StreamEvent::TextEnd, done("end_turn")],
        ]);
        {
            let mut registry = d.kernel().llm().write().await;
            registry.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
        }
        let seen = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (notif_tx, _) = tokio::sync::broadcast::channel(1);
        // The driven model previews work for a third context. Its own
        // requester is not the performing actor or the worker's supervisor.
        let (worker, lead, inspect, previews) = {
            let lead = register_rooted_context(&d, Some("lead"), PrincipalId::new());
            let worker = register_rooted_context(&d, Some("worker"), PrincipalId::new());
            let db = d.kernel_db().clone();
            db.lock().in_transaction(|db| {
                db.set_context_supervisor(worker, Some(lead))?;
                for id in [lane, lead, worker] { db.start_actor_instance(id)?; }
                Ok(())
            }).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let inspect = move |inv: &crate::invocation::Invocation| {
                tx.send(db.lock().preview_actor_request(inv, worker)).unwrap();
            };
            (worker, lead, Box::new(inspect), rx)
        };
        d.kernel().broker().register(
            std::sync::Arc::new(IdentityProbe {
                inspect,
                id: crate::mcp::InstanceId::new("drive.probe"), seen: seen.clone(), notif_tx,
            }),
            crate::mcp::InstancePolicy::for_kernel(d.kernel()),
        ).await.unwrap();
        d.kernel().broker().set_binding(lane,
            crate::mcp::ContextToolBinding::with_instances(vec![crate::mcp::InstanceId::new("drive.probe")])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(d.kernel(), lane).await;

        let banto_seat = register_context(&d, Some("banto-seat"), None, banto);
        let mut caller = performer_caller_as(&d, banto_seat, banto).with_actor(banto, Some(ann));
        caller.inv.principal_id = ann;
        let result = d.dispatch(&[s("drive"), s("lane"), s("--prompt"), s("look")], &caller).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while seen.lock().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the driven turn never called the probe: {:#?}",
                d.block_store().block_snapshots(lane).unwrap().iter().map(|b| (b.role, b.kind, b.content.clone())).collect::<Vec<_>>());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let call = seen.lock()[0].clone();
        assert_eq!(call.inv.principal_id, banto, "the driving performer is the driven turn's requester");
        assert_eq!(call.inv.actor_id, coder, "the lane's performer performs its turn");
        assert!(call.inv.turn.is_some(), "a turn's tool call names its turn");
        assert_eq!(call.inv.reviewer_id, Some(judge), "the lane's own reviewer reviews it");
        {
            let request = previews.try_recv().unwrap().unwrap().expect("the tool call has a bound model turn");
            let routes = d.kernel_db().lock().actor_request_routes(&request).unwrap();
            assert_eq!(routes.requester, banto);
            assert_eq!(Some(routes.turn), call.inv.turn);
            assert_eq!(routes.reply_to.unwrap().current_context, lane);
            assert_eq!(routes.worker.unwrap().current_context, worker);
            assert_eq!(routes.supervisor.unwrap().current_context, lead);
        }
    }

    #[tokio::test]
    async fn drive_without_prompt_writes_no_block() {
        // The drift-then-drive path: bare `kj drive` runs against whatever is
        // already in the log and must NOT append a seed block.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        let before = d.block_store().block_snapshots(ctx).unwrap().len();
        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());
        let after = d.block_store().block_snapshots(ctx).unwrap().len();
        assert_eq!(after, before, "no --prompt means no seed block appended");
    }

    #[tokio::test]
    async fn drive_without_prompt_empty_content() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let msg = sub.try_recv().expect("drive should publish");
        match msg.payload {
            crate::flows::TurnFlow::Requested { content, .. } => {
                assert_eq!(
                    content, "",
                    "no --prompt means empty seed; the turn runs against the log"
                );
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drive_no_blocks_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        // Context with no document/blocks at all.
        let ctx = register_context(&d, Some("empty"), None, principal);
        let c = performer_caller(&d, ctx);
        // A subscriber exists, so failure must come from the no-blocks guard,
        // not from the no-driver path.
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(
            !result.is_ok(),
            "driving a context with no blocks must error, got: {}",
            result.message()
        );
        assert!(
            result.message().contains("no blocks"),
            "error should explain the missing anchor: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drive_stopped_runtime_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        d.kernel().shutdown_runtime_worker().await.unwrap();

        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(
            !result.is_ok(),
            "drive with a stopped runtime must error, got: {}",
            result.message()
        );
        assert!(
            result.message().contains("shut down"),
            "error should explain stopped admission: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drive_denied_without_drive_capability() {
        // The gate that makes narrowing a musician's binding actually stop its
        // OODA tick: a non-privileged caller whose loadout lacks `drive` is
        // refused before any turn is requested.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("nodrive"), None, principal);
        seed_with_block(&d, ctx, principal);
        // Replace the broad test loadout with everything EXCEPT drive, to prove
        // the denial is specific to the missing `drive` authority. Written to
        // the DB — the authoritative store require_cap reads (the broker's DB
        // handle is unset in test_dispatcher, so broker.set_binding alone would
        // only touch the cache require_cap doesn't consult).
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::AllInstances);
        binding.grant(crate::mcp::Capability::AllFacades);
        binding.grant(crate::mcp::Capability::Operator);
        // `house` lets the call reach the verb's own `drive` check.
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();

        let c = performer_caller(&d, ctx);
        // A subscriber exists, so a pass would actually publish — isolate the gate.
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(!result.is_ok(), "drive without the `drive` cap must be denied");
        assert!(
            result.message().contains("denied") && result.message().contains("drive"),
            "denial should name the missing capability: {}",
            result.message()
        );

        // Granting `drive` lets the same caller through.
        binding.grant(crate::mcp::Capability::Drive);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(result.is_ok(), "drive with the `drive` cap should pass: {}", result.message());
    }

    /// A seat that holds `drive` without `operator` (an actor) may drive itself
    /// and the context it answers to, and no other context. `operator` reaches
    /// any context.
    #[tokio::test]
    async fn drive_without_operator_reaches_only_itself_and_its_supervisor() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let supervisor = register_context(&d, Some("up"), None, principal);
        let actor = register_context(&d, Some("kohai"), None, principal);
        let other = register_context(&d, Some("other"), None, principal);
        for ctx in [supervisor, actor, other] {
            seed_with_block(&d, ctx, principal);
        }
        d.kernel_db().lock().set_context_supervisor(actor, Some(supervisor)).unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::AllInstances);
        binding.grant(crate::mcp::Capability::AllFacades);
        binding.grant(crate::mcp::Capability::House);
        binding.grant(crate::mcp::Capability::Drive);
        d.kernel_db().lock().upsert_context_binding(actor, &binding).unwrap();
        let c = performer_caller(&d, actor);
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        for reachable in [".supervisor", "up", "."] {
            let result = d.dispatch(&[s("drive"), s(reachable)], &c).await;
            assert!(result.is_ok(), "{reachable} should be drivable: {}", result.message());
        }
        let result = d.dispatch(&[s("drive"), s("other")], &c).await;
        assert!(!result.is_ok(), "a kohai must not drive a context that is not its senpai");
        assert!(
            result.message().contains("supervisor") && result.message().contains("operator"),
            "the refusal should say whom a seat may drive and what widens it: {}",
            result.message()
        );

        binding.grant(crate::mcp::Capability::Operator);
        d.kernel_db().lock().upsert_context_binding(actor, &binding).unwrap();
        let result = d.dispatch(&[s("drive"), s("other")], &c).await;
        assert!(result.is_ok(), "`operator` reaches any context: {}", result.message());
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A seat that holds `drive` + `supervise` (without `operator` or `house`)
    /// may drive itself, its supervisor, and any direct actor that answers to it,
    /// and no unrelated context.
    #[tokio::test]
    async fn drive_with_supervisor_reaches_direct_actor_but_not_unrelated() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let root = register_context(&d, Some("up"), None, principal);
        let supervisor = register_context(&d, Some("lead"), None, principal);
        let actor = register_context(&d, Some("worker"), None, principal);
        let other = register_context(&d, Some("other"), None, principal);
        for ctx in [root, supervisor, actor, other] {
            seed_with_block(&d, ctx, principal);
        }
        d.kernel_db().lock().set_context_supervisor(supervisor, Some(root)).unwrap();
        d.kernel_db().lock().set_context_supervisor(actor, Some(supervisor)).unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Drive);
        binding.grant(crate::mcp::Capability::Supervise);
        d.kernel_db().lock().upsert_context_binding(supervisor, &binding).unwrap();
        let c = performer_caller(&d, supervisor);
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        for reachable in [".", ".supervisor", "worker"] {
            let result = d.dispatch(&[s("drive"), s(reachable)], &c).await;
            assert!(result.is_ok(), "{reachable} should be drivable by senpai: {}", result.message());
        }
        let result = d.dispatch(&[s("drive"), s("other")], &c).await;
        assert!(!result.is_ok(), "senpai without operator must not drive an unrelated context");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// The denial and the help name every context the rule reaches.
    #[tokio::test]
    async fn drive_denial_and_help_name_direct_actor() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let me = register_context(&d, Some("me"), None, principal);
        let other = register_context(&d, Some("other"), None, principal);
        seed_with_block(&d, other, principal);
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Drive);
        d.kernel_db().lock().upsert_context_binding(me, &binding).unwrap();
        let c = performer_caller(&d, me);
        let result = d.dispatch(&[s("drive"), s("other")], &c).await;
        assert!(!result.is_ok() && result.message().contains("direct actors"), "{}", result.message());
        let help = d.dispatch(&[s("drive"), s("--help")], &c).await;
        assert!(help.message().contains("direct actors"), "{}", help.message());
    }

    /// An actor holding `drive` (without `house` or `supervise`) can wake `.supervisor`.
    #[tokio::test]
    async fn actor_with_drive_can_drive_supervisor_without_house_or_supervisor() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let supervisor = register_context(&d, Some("lead"), None, principal);
        let actor = register_context(&d, Some("worker"), None, principal);
        for ctx in [supervisor, actor] {
            seed_with_block(&d, ctx, principal);
        }
        d.kernel_db().lock().set_context_supervisor(actor, Some(supervisor)).unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Drive);
        d.kernel_db().lock().upsert_context_binding(actor, &binding).unwrap();
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("drive"), s(".supervisor")], &performer_caller(&d, actor)).await;
        assert!(result.is_ok(), "kohai with drive should drive .senpai without house: {}", result.message());
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    fn accepted(result: &super::super::KjResult) -> bool {
        let super::super::KjResult::Ok { data: Some(data), .. } = result else { panic!("no data: {result:?}") };
        data["accepted"].as_bool().expect("accepted")
    }

    /// `--if-idle` starts a turn only when none is running, so a wake never
    /// stacks a second turn on a busy context.
    #[tokio::test]
    async fn drive_if_idle_leaves_a_busy_context_alone() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("warm"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let running = d.kernel().turns().begin(ctx);
        let before = d.block_store().block_snapshots(ctx).unwrap().len();
        let result = d.dispatch(&[s("drive"), s("--if-idle"), s("--prompt"), s("status?")], &c).await;
        assert!(result.is_ok(), "a busy context is not an error: {}", result.message());
        assert!(result.message().contains("turn running"), "{}", result.message());
        assert_eq!(accepted(&result), false);
        assert!(sub.try_recv().is_none(), "no turn was requested");
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), before, "no seed was written");
        assert_eq!(d.kernel().turns().active_count(ctx), 1, "no second turn started");

        drop(running);
        let result = d.dispatch(&[s("drive"), s("--if-idle")], &c).await;
        assert!(result.is_ok(), "{}", result.message());
        assert_eq!(accepted(&result), true);
        assert!(sub.try_recv().is_some(), "an idle context takes the turn");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// An autonomous turn that ends by calling `done` runs the context's
    /// `done` rc verb, which reads the model's report from `KJ_DONE_*`.
    #[tokio::test]
    async fn a_turn_that_ends_with_done_runs_the_done_verb_with_the_report() {
        use crate::llm::{MockClient, Provider, StreamEvent};
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let principal = PrincipalId::new();
        let judge = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            ..character_row(judge, s("drive-judge"))
        }).unwrap();
        let ctx = register_context_with_model(&d, Some("worker"), None, principal, &["model"]);
        seed_with_block(&d, ctx, principal);
        d.kernel_db().lock().assign_test_review(ctx, Some(principal), Some(judge)).unwrap();
        crate::kj::test_helpers::install_rc_script_file(&d, "/config/rc/actor/done/S10-note.kai",
            "kj block create --role system --kind text --content \"verb:$KJ_DONE_STATUS:$KJ_DONE_FEEDBACK\"").await;
        let stop = |reason: &str| StreamEvent::Done { stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None };
        let mock = MockClient::new("").with_scripted_stream(vec![vec![
            StreamEvent::ToolUse { id: s("call_done"), name: s("done"),
                input: serde_json::json!({"status": "blocked", "feedback": "needs the key"}), signature: None },
            stop("tool_use"),
        ]]);
        d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
        d.kernel().broker().register(std::sync::Arc::new(crate::mcp::servers::BuiltinTurnServer::new()),
            crate::mcp::InstancePolicy::for_kernel(d.kernel())).await.unwrap();
        d.kernel().broker().set_binding(ctx, crate::mcp::ContextToolBinding::with_instances(
            vec![crate::mcp::InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE)])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(d.kernel(), ctx).await;

        let result = d.dispatch(&[s("drive")], &performer_caller(&d, ctx)).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            if blocks.iter().any(|b| b.content == "verb:blocked:needs the key") { break; }
            assert!(std::time::Instant::now() < deadline, "the done verb never ran: {:#?}",
                blocks.iter().map(|b| (b.role, b.kind, b.content.clone())).collect::<Vec<_>>());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A turn that fails before it starts still tells the `done` verb, so a
    /// supervisor hears about an actor that never got going.
    #[tokio::test]
    async fn a_turn_that_fails_to_start_runs_the_done_verb_as_failed() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let principal = PrincipalId::new();
        // No reviewer: the turn cannot start.
        let ctx = register_context_with_model(&d, Some("orphan"), None, principal, &["model"]);
        seed_with_block(&d, ctx, principal);
        crate::kj::test_helpers::install_rc_script_file(&d, "/config/rc/actor/done/S10-note.kai",
            "kj block create --role system --kind text --content \"verb:$KJ_DONE_STATUS\"").await;

        let result = d.dispatch(&[s("drive")], &performer_caller(&d, ctx)).await;
        assert!(result.is_ok(), "drive failed: {}", result.message());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            if blocks.iter().any(|b| b.content == "verb:failed") { break; }
            assert!(std::time::Instant::now() < deadline, "the done verb never ran: {:#?}",
                blocks.iter().map(|b| (b.role, b.kind, b.content.clone())).collect::<Vec<_>>());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A drive into a context whose latest turn the provider refused says so
    /// before it writes a seed or reserves anything.
    #[tokio::test]
    async fn drive_refuses_a_context_the_provider_declined_before_writing_a_seed() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("declined"), None, principal);
        seed_with_block(&d, ctx, principal);
        {
            let db = d.kernel_db().lock();
            let turn = crate::TurnStart { turn_id: kaijutsu_types::TurnId::new(), context_id: ctx, performer: principal,
                role: "coder".into(), provider: "mock".into(), model: "mock".into(), started_at: 1_000 };
            db.begin_turn(&turn).unwrap();
            db.finish_turn(turn.turn_id, 1_100, "refused").unwrap();
        }
        let mut observer = d.kernel().turn_flows().subscribe("turn.requested");
        let before = d.block_store().block_snapshots(ctx).unwrap().len();
        let result = d.dispatch(&[s("drive"), s("--prompt"), s("try again")], &performer_caller(&d, ctx)).await;
        assert!(!result.is_ok(), "a refused context must not be driven");
        assert!(result.message().contains("declined") && result.message().contains("prompt"), "{}", result.message());
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), before, "no seed was written");
        assert!(observer.try_recv().is_none(), "no turn was requested");
    }

    #[tokio::test]
    async fn drive_privileged_caller_bypasses_gate() {
        // The rc lifecycle (privileged kaish) drives without holding `drive` —
        // the control plane exercises loadouts it assigns.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("rc"), None, principal);
        seed_with_block(&d, ctx, principal);
        // Deny-all in the DB (the source require_cap reads) to prove the
        // privileged bypass holds even with zero granted capabilities.
        d.kernel_db()
            .lock()
            .upsert_context_binding(ctx, &crate::mcp::ContextToolBinding::new())
            .unwrap();
        let _sub = d.kernel().turn_flows().subscribe("turn.requested");

        let c = KjCaller {
            privileged: true,
            ..caller_with_context(ctx)
        };
        let result = d.dispatch(&[s("drive")], &c).await;
        assert!(
            result.is_ok(),
            "privileged caller should bypass the drive gate: {}",
            result.message()
        );
    }

    /// A context that cannot change effort for a turn refuses `--effort`
    /// before the prompt is written, and `--effort` needs a prompt to go on.
    #[tokio::test]
    async fn drive_effort_refuses_before_writing_the_prompt() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        seed_with_block(&d, ctx, principal);
        let c = performer_caller(&d, ctx);
        let before = d.block_store().block_snapshots(ctx).unwrap().len();
        for argv in [
            vec![s("drive"), s("--prompt"), s("go"), s("--effort"), s("max")],
            vec![s("drive"), s("--effort"), s("max")],
            vec![s("drive"), s("--prompt"), s("go"), s("--effort"), s("max"), s("--reset-effort")],
            vec![s("drive"), s("--prompt"), s("go"), s("--effort"), s("ultra")],
        ] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok() && result.message().contains("--effort"), "{argv:?}: {}", result.message());
        }
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), before, "a refused drive writes nothing");
    }

    /// A context a person performs runs no model turns, so `kj drive
    /// --prompt` into one refuses with the turn's own refusal before it
    /// writes the seed or requests a turn. Falsified by checking only after
    /// the seed lands.
    #[tokio::test]
    async fn drive_into_a_persons_context_refuses_before_writing() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let ann = test_reviewer_principal();
        let lane = register_context(&d, Some("ann-lane"), Some(root), ann);
        d.kernel_db().lock().assign_test_review(lane, Some(ann), None).unwrap();
        seed_with_block(&d, lane, ann);
        let before = d.block_store().block_snapshots(lane).unwrap().len();
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let c = { let base = caller_with_context(root); KjCaller { inv: crate::invocation::Invocation { actor_id: ann, ..base.inv.clone() }, ..base } };
        for argv in [vec![s("drive"), s("ann-lane"), s("--prompt"), s("hello")], vec![s("drive"), s("ann-lane")]] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "a person's context is not driven: {}", result.message());
            assert_eq!(result.message(), format!("kj drive: {}", crate::runtime::turn_identity::person_refusal("ann")));
        }
        assert_eq!(d.block_store().block_snapshots(lane).unwrap().len(), before, "no seed was written");
        assert!(sub.try_recv().is_none(), "no turn was requested");
    }

    /// Both console pointers, each performed by a model so the refusal is
    /// the console rule rather than the person rule.
    struct ConsoleFixture {
        d: crate::kj::KjDispatcher,
        ann: PrincipalId,
        root_console: kaijutsu_types::ContextId,
        legacy_console: kaijutsu_types::ContextId,
        lane: kaijutsu_types::ContextId,
    }

    async fn console_fixture() -> ConsoleFixture {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let model = PrincipalId::new();
        let coder = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(model, "drive-console-model"), (coder, "drive-lane-coder")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    created_at: 1,
                    ..character_row(principal_id, s(name))
                }).unwrap();
            }
        }
        let root_console = register_context(&d, Some("human-root-console"), None, ann);
        let legacy_console = register_context(&d, Some("legacy-model-console"), Some(root_console), ann);
        let lane = register_context(&d, Some("drive-lane"), Some(root_console), ann);
        {
            let db = d.kernel_db().lock();
            db.assign_test_review(root_console, Some(model), None).unwrap();
            db.assign_test_review(legacy_console, Some(model), None).unwrap();
            db.assign_test_review(lane, Some(coder), Some(ann)).unwrap();
            db.set_character_root_ctx(ann, Some(root_console)).unwrap();
            db.set_character_console_ctx(ann, Some(legacy_console)).unwrap();
        }
        for ctx in [root_console, legacy_console, lane] {
            seed_with_block(&d, ctx, ann);
        }
        ConsoleFixture { d, ann, root_console, legacy_console, lane }
    }

    /// A console is not driven — neither a root character's `root_ctx` console
    /// nor a legacy `console_ctx` one — even by a privileged caller or when it
    /// targets itself, and the refusal leaves no seed and starts no turn.
    #[tokio::test]
    async fn drive_refuses_both_console_kinds_before_writes_even_privileged() {
        let f = console_fixture().await;
        let mut requested = f.d.kernel().turn_flows().subscribe("turn.requested");
        let external = KjCaller { privileged: true, ..caller_with_context(f.lane) };
        for console in [f.root_console, f.legacy_console] {
            let before = f.d.block_store().block_snapshots(console).unwrap().len();
            let self_caller = KjCaller { privileged: true, ..caller_with_context(console) };
            let explicit = [s("drive"), s(&console.to_hex()), s("--if-idle"), s("--prompt"), s("wake")];
            for (argv, caller) in [
                (explicit.to_vec(), &external),
                (vec![s("drive"), s("--if-idle"), s("--prompt"), s("wake")], &self_caller),
            ] {
                let result = f.d.dispatch(&argv, caller).await;
                assert!(!result.is_ok(), "console {console:?} must refuse drive: {}", result.message());
                assert!(result.message().contains("console"), "{}", result.message());
                assert_eq!(f.d.block_store().block_snapshots(console).unwrap().len(), before, "no seed may be written");
                assert!(requested.try_recv().is_none(), "no turn may be requested");
            }
        }
    }

    /// The console refusal is only on the target: a human console can still
    /// drive a model context, and an ordinary context can still self-drive.
    #[tokio::test]
    async fn drive_still_allows_human_console_as_sender_and_normal_self_ticks() {
        let f = console_fixture().await;
        let mut requested = f.d.kernel().turn_flows().subscribe("turn.requested");
        // The person drives from her own root context, which she performs, on
        // her verified user key. The fixture's consoles and lane are held by
        // models, so none of them has a person to spend its loadout or own it.
        let human_base = caller_with_context(register_root_context(&f.d));
        let human = KjCaller {
            inv: crate::invocation::Invocation { principal_id: f.ann, actor_id: f.ann, ..human_base.inv.clone() },
            ..human_base
        };
        let owned_lane = register_rooted_context(&f.d, Some("owned-lane"), PrincipalId::new());
        seed_with_block(&f.d, owned_lane, f.ann);
        f.d.kernel().register_session_user_key(human.inv.session_id, std::sync::Arc::new(|| true));
        let drove = f.d.dispatch(&[s("drive"), s("owned-lane"), s("--if-idle"), s("--prompt"), s("hi")], &human).await;
        assert!(drove.is_ok(), "human console must still drive a model lane: {}", drove.message());
        assert_eq!(accepted(&drove), true);
        assert!(requested.try_recv().is_some(), "the model lane takes the turn");

        let normal = register_context(&f.d, Some("normal-tick"), None, f.ann);
        seed_with_block(&f.d, normal, f.ann);
        let tick = KjCaller { privileged: true, ..caller_with_context(normal) };
        let drove = f.d.dispatch(&[s("drive"), s("--if-idle"), s("--prompt"), s("tick")], &tick).await;
        assert!(drove.is_ok(), "ordinary self tick must still drive: {}", drove.message());
        assert_eq!(accepted(&drove), true);
        f.d.kernel().shutdown_runtime_worker().await.unwrap();
    }
}
