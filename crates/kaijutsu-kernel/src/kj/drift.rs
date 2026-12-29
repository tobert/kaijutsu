//! Drift subcommands: push, flush, queue, cancel.
//!
//! One `DriftArgs` struct and `DriftCommand` enum; `dispatch_drift` checks the
//! `Drift` capability on push, pull, merge, flush and cancel.

use clap::{Parser, Subcommand};
use kaijutsu_types::DriftKind;
use kaijutsu_types::{ContextId, PrincipalId};

use super::effect::{Classify, Effect};
use super::format::format_drift_queue;
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};

mod actor;
pub(crate) use actor::ActorPlan;

enum DriftDeliveryOutcome {
    /// Delivered. `Some` names the ask that holds it for review.
    Complete(Option<String>),
    LifecycleCancelled(String),
    LifecycleFault(String),
}

/// Act on an answered drift ask: an allow releases its held block, which
/// becomes `Done` and included and is offered to a running turn, so it
/// joins at the next tool round or rides the next submit. A denial or a
/// cancellation dismisses it: `Done`, still excluded, kept in the log. Then
/// the answer is spent. A block already settled (a retry after a crash
/// between the two steps) is left as it is. The approval worker calls this
/// once per answer (`runtime/approval_resume.rs`).
pub(crate) fn settle_drift_answer(
    kernel: &crate::Kernel,
    request_id: &str,
    allowed: bool,
) -> Result<(), String> {
    let block = kernel.kernel_db().lock().approval_drift_block(request_id)
        .map_err(|e| format!("could not read the drift ask's block: {e}"))?
        .ok_or_else(|| format!("drift ask {request_id} records no block"))?;
    let context = block.context_id;
    let blocks = kernel.blocks();
    if !blocks.contains(context) {
        blocks.load_one_from_db(context).map_err(|e| format!("could not load context {}: {e}", context.short()))?;
    }
    let held = blocks.get_block_snapshot(context, &block)
        .map_err(|e| format!("could not read the drift block: {e}"))?
        .is_some_and(|b| b.is_held_drift());
    if held {
        kernel.blocks().settle_held_drift(context, &block, allowed)
            .map_err(|e| format!("could not settle the held drift: {e}"))?;
        if allowed {
            kernel.turns().offer_input(context, crate::runtime::turn_state::LiveInput {
                block, wake: crate::runtime::turn_state::Wake::Drift,
            });
        }
    }
    kernel.kernel_db().lock().redeem_ask(request_id)
        .map_err(|e| format!("could not spend the drift ask's answer: {e}"))?;
    crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
    Ok(())
}

/// At kernel start, dismiss every held drift in a console whose ask
/// cannot settle it: none was recorded (the kernel stopped between the
/// block's insert and its ask), or the ask closed without an answer the
/// approval worker acts on. A held drift whose ask is open, or answered and
/// not yet settled, is left for that answer. Returns how many it dismissed.
pub fn reconcile_root_held_drifts(kernel: &crate::Kernel) -> Result<usize, String> {
    let consoles: Vec<ContextId> = {
        let db = kernel.kernel_db().lock();
        let mut consoles = db.list_live_consoles()
            .map_err(|e| format!("could not list the consoles: {e}"))?;
        for sheet in db.list_characters(false)
            .map_err(|e| format!("could not list the characters: {e}"))? {
            let Some(root) = sheet.root_ctx else { continue };
            let live = db.get_context(root)
                .map_err(|e| format!("could not read console {}: {e}", root.short()))?
                .is_some_and(|row| !row.is_archived());
            if live && !consoles.contains(&root) {
                consoles.push(root);
            }
        }
        consoles
    };
    let mut dismissed = 0;
    for console in consoles {
        let live = {
            let db = kernel.kernel_db().lock();
            approval_ledger::ask::list_unsettled_asks(db.conn_for_ledger(), console.as_bytes(), approval_ledger::types::Origin::Drift)
                .map_err(|e| format!("could not read the console's drift asks: {e}"))?
        };
        let blocks = kernel.blocks();
        if !blocks.contains(console) {
            blocks.load_one_from_db(console).map_err(|e| format!("could not load the console: {e}"))?;
        }
        let held: Vec<_> = blocks.block_snapshots(console).map_err(|e| format!("could not read the console: {e}"))?
            .into_iter().filter(|b| b.is_held_drift()).map(|b| b.id).collect();
        for block in held {
            let ask = kernel.kernel_db().lock().approval_for_drift_block(&block)
                .map_err(|e| format!("could not read the ask for drift {}: {e}", block.to_key()))?;
            if ask.is_some_and(|ask| live.contains(&ask)) {
                continue;
            }
            blocks.settle_held_drift(console, &block, false)
                .map_err(|e| format!("could not dismiss drift {}: {e}", block.to_key()))?;
            dismissed += 1;
        }
    }
    Ok(dismissed)
}

/// What the caller reads about a drift held for the console's human: never its
/// content.
fn held_message(target: &str, ask: &str) -> String {
    format!("drifted → {target}, held for its human to read first (ask {ask}); the model there reads it only after an allow")
}

#[derive(Parser, Debug)]
#[command(
    name = "drift",
    about = "Move information between contexts: push text, or distill a context with a model",
    after_help = concat!(
        "Examples:\n",
        "  `kj fork --name 'approach-a' --prompt 'try X'`\n",
        "      Fork a child that runs its first turn; stays on the parent.\n",
        "  `kj drift pull 'approach-a' 'summarize what you tried'`\n",
        "      Distill the child's work into this context.\n",
        "  `kj drift push 'main' 'retry logic in client.rs:142 drops errors silently'`\n",
        "      Send a finding now, with no model. A turn running there reads it after its next tool round.\n",
        "  `kj drift merge`\n",
        "      From inside a fork, distill the fork's work back into its parent.",
    ),
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct DriftArgs {
    #[command(subcommand)]
    command: DriftCommand,
}

#[derive(Subcommand, Debug)]
enum DriftCommand {
    /// Send content to a target context now: it lands in the target's log,
    /// and a turn running there reads it after its next tool round. It does
    /// not start or extend a turn on its own. A drift into a console waits
    /// for its person: it reaches the console's model only after
    /// `kj ledger allow '<id>'`. With --summarize, distill the caller's whole
    /// context instead of sending literal content. With --stage, queue it for a later
    /// flush instead of delivering now. Refuses an archived or concluded
    /// target.
    Push {
        /// Destination context reference (`.supervisor` names the context this one answers to).
        dst: String,
        /// Distill the caller's context instead of using literal content.
        #[arg(long, short = 's')]
        summarize: bool,
        /// Queue for a later kj drift flush instead of delivering now.
        #[arg(long)]
        stage: bool,
        /// Open an assignment. Use one literal foreground model shell command.
        /// Put the options before the message. Cannot stage or summarize.
        #[arg(long)]
        assign: bool,
        /// Reply address for --assign. Only `.` (the sending actor, the default) is accepted.
        #[arg(long)]
        reply_to: Option<String>,
        /// With destination `.reply-to`, return one result to this assignment's sender.
        /// Use the full ID from `kj drift assignments` when several are open.
        #[arg(long)]
        assignment: Option<String>,
        /// Retry to the same recipient under current policy. Give a full message ID
        /// from `kj drift assignments` instead of content or other options.
        #[arg(long)]
        retry_message: Option<String>,
        /// Content to send (joined with spaces). Omit when using --summarize.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        content: Vec<String>,
    },
    /// List this actor's assignments, reply addresses, message IDs and completion records.
    Assignments,
    /// Send an intentional notification drift to a target context (typically
    /// `.supervisor` or a person's console). Writes a durable notification drift
    /// block directly into the target's log so a subscribed notifier can page
    /// the person. A notification into a console is held for its person like
    /// any other drift, with no prompt visibility, offer or drift rc before
    /// an allow. Refuses an archived or concluded target.
    Notify {
        /// Destination context reference (`.supervisor` names the context this one answers to).
        dst: String,
        /// Notification priority: low, default, high, or urgent.
        #[arg(long, default_value = "default")]
        priority: String,
        /// Notification category tag.
        #[arg(long, default_value = "attention")]
        category: String,
        /// Optional pending ask ID to link into the in-app ledger.
        #[arg(long)]
        ask: Option<String>,
        /// Optional short title shown on the notification.
        #[arg(long)]
        title: Option<String>,
        /// Notification message (joined with spaces). Stored in the target's durable log.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        content: Vec<String>,
    },
    /// Distill a source context into the caller's context.
    Pull {
        /// Source context reference.
        src: String,
        /// Optional directed prompt (joined with spaces).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// Distill this fork back into the parent context (or a given context).
    Merge {
        /// Target context (default: the context this one was forked from).
        ctx: Option<String>,
    },
    /// Deliver all staged drifts.
    Flush,
    /// Show the staged drifts, each with its queue id.
    Queue,
    /// Remove a staged drift before it is flushed.
    Cancel {
        /// Queue id of the staged drift, from kj drift queue.
        queue_id: String,
    },
    /// Show drift edges for a context, each with its edge UUID.
    History {
        /// Target context (default: the current context).
        ctx: Option<String>,
    },
    /// Manage post-flush drift edges.
    Edge {
        #[command(subcommand)]
        op: EdgeCommand,
    },
}

#[derive(Subcommand, Debug)]
enum EdgeCommand {
    /// Remove a post-flush drift edge by its UUID.
    #[command(alias = "remove")]
    Rm {
        /// Drift edge UUID.
        uuid: String,
    },
}

impl KjDispatcher {
    pub(crate) async fn dispatch_drift(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<DriftArgs>("drift", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        // The cross-context write surface (push/pull/merge/flush/cancel) is
        // gated on `drift`; the read-only views (queue/history/edge) are not.
        if matches!(
            parsed.command,
            DriftCommand::Push { .. }
                | DriftCommand::Notify { .. }
                | DriftCommand::Pull { .. }
                | DriftCommand::Merge { .. }
                | DriftCommand::Flush
                | DriftCommand::Cancel { .. }
        ) && let Err(denied) = self.require_cap(caller, crate::mcp::Capability::Drift, "drift")
        {
            return denied;
        }

        if parsed.command.addressed() {
            return self.actor_drift(argv, caller).await;
        }
        match parsed.command {
            DriftCommand::Assignments => self.drift_assignments(caller),
            DriftCommand::Push {
                dst,
                summarize,
                stage,
                content,
                ..
            } => {
                self.drift_push(&dst, summarize, stage, &content, caller)
                    .await
            }
            DriftCommand::Notify {
                dst,
                priority,
                category,
                ask,
                title,
                content,
            } => {
                self.drift_notify(
                    &dst,
                    &priority,
                    &category,
                    ask.as_deref(),
                    title.as_deref(),
                    &content,
                    caller,
                )
                .await
            }
            DriftCommand::Pull { src, prompt } => {
                self.drift_pull(&src, &prompt, caller).await
            }
            DriftCommand::Merge { ctx } => {
                self.drift_merge(ctx.as_deref(), caller).await
            }
            DriftCommand::Flush => self.drift_flush(caller).await,
            DriftCommand::Queue => self.drift_queue().await,
            DriftCommand::Cancel { queue_id } => self.drift_cancel(&queue_id).await,
            DriftCommand::History { ctx } => self.drift_history(ctx.as_deref(), caller),
            DriftCommand::Edge { op } => match op {
                EdgeCommand::Rm { uuid } => self.drift_edge_rm(&uuid),
            },
        }
    }

    /// Insert a drift block authored by `author` into `target_ctx`, record
    /// the `context_edges` row, run the target's `drift` rc lifecycle, and
    /// then offer the block to the target's running turn. Every non-held
    /// delivery (`push`, `pull`, `merge`, `flush`, `notify`) goes through
    /// here, so the turn wakes with the rc output already in the log.
    ///
    /// A drift into a console — either a person's root console (`root_ctx`)
    /// or a legacy model console (`console_ctx`) — is held instead, including
    /// a `Notification`: the block lands `Pending` and excluded, no prompt
    /// sees it, no drift rc runs before acceptance, nothing is offered, and an
    /// ask with origin `Drift` waits for the console's reviewer. The approval
    /// worker releases or dismisses the block once it is answered
    /// ([`settle_drift_answer`]). Held correspondence never runs the target's
    /// drift rc, so a held block cannot recursively trigger another wake.
    ///
    /// A failed admission or *insert* is returned to the caller so it can
    /// decide what to do with the content (immediate `push` stages it,
    /// `flush` requeues it). A failed edge write is logged; an rc fault or
    /// cancellation is reported as an outcome. Neither fails the delivery:
    /// the block is already durable, and refusing to acknowledge a
    /// delivered block would be the worse lie.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_drift(
        &self,
        source_ctx: ContextId,
        target_ctx: ContextId,
        content: &str,
        source_model: Option<String>,
        drift_kind: DriftKind,
        edge_metadata: String,
        author: PrincipalId,
        caller: &KjCaller,
    ) -> Result<DriftDeliveryOutcome, String> {
        self.check_context_input(target_ctx, author, caller).await?;
        let admission = self.kernel().admit_context(target_ctx)?;
        let held = {
            let db = self.kernel_db().lock();
            let facts = db.context_facts(target_ctx)
                .map_err(|e| format!("could not read whether the target is a console: {e}"))?;
            facts.is_root_console || facts.is_console
        };
        // Resolved before anything is written, so a refusal leaves no trace.
        let reviewer = if held { Some(self.drift_reviewer(target_ctx)?) } else { None };
        let after = self.block_store().last_block_id(target_ctx);
        // The drift block is the one block in the target that legitimately
        // belongs to an outsider, so it carries the SENDER: the caller's
        // performer, or whoever staged a flushed item — never the requester
        // that opened the connection (`docs/approval-identity.md`, "Three
        // identities"). Everything the arrival then triggers (the target's
        // `drift` rc scripts) belongs to the context owner instead — see
        // `rc::run`.
        let block = if held {
            self.block_store().insert_held_drift_block_as(
                target_ctx, after.as_ref(), content, source_ctx, source_model.clone(), drift_kind, author,
            )
        } else {
            self.block_store().insert_delivered_drift_as(
                target_ctx,
                after.as_ref(),
                content,
                source_ctx,
                source_model.clone(),
                drift_kind,
                author,
            )
        }
        .map_err(|e| format!("failed to insert drift block: {e}"))?;
        let held_by = if let Some(reviewer) = reviewer {
            match self.open_drift_ask(source_ctx, target_ctx, block, content, drift_kind, author, reviewer) {
                Ok(ask) => Some(ask),
                Err(e) => {
                    // A held block with no ask would wait for an answer
                    // nobody can give. Dismiss it, keep it in the log, and
                    // refuse the delivery.
                    if let Err(dismiss) = self.block_store().settle_held_drift(target_ctx, &block, false) {
                        tracing::error!(block = %block.to_key(), "could not dismiss a held drift with no ask: {dismiss}");
                    }
                    return Err(format!("could not hold the drift for review: {e}"));
                }
            }
        } else {
            None
        };

        let drift = crate::rc::DriftInfo { kind: drift_kind, source_ctx, target_ctx, source_model };
        self.publish_drift(admission, drift, block, edge_metadata, held_by, caller).await
    }

    async fn publish_drift(
        &self,
        admission: crate::runtime::admission::ContextAdmission,
        drift: crate::rc::DriftInfo,
        block: kaijutsu_types::BlockId,
        edge_metadata: String,
        held_by: Option<String>,
        caller: &KjCaller,
    ) -> Result<DriftDeliveryOutcome, String> {
        let source_ctx = drift.source_ctx;
        let target_ctx = drift.target_ctx;
        {
            let db = self.kernel_db().lock();
            let edge = crate::kernel_db::ContextEdgeRow {
                edge_id: uuid::Uuid::now_v7(),
                source_id: source_ctx,
                target_id: target_ctx,
                metadata: Some(edge_metadata),
                created_at: kaijutsu_types::now_millis() as i64,
            };
            if let Err(e) = db.insert_edge(&edge) {
                tracing::warn!(
                    "drift: failed to insert edge {} → {}: {e}",
                    source_ctx.short(),
                    target_ctx.short()
                );
            }
        }

        // A held block waits for its human: no drift rc runs and nothing is
        // offered before acceptance. An allow releases it through
        // `settle_drift_answer`.
        if let Some(ask) = held_by {
            return Ok(DriftDeliveryOutcome::Complete(Some(ask)));
        }

        let lifecycle = crate::rc::run(
            self,
            crate::rc::RcInvocation {
                drift: Some(drift),
                ..crate::rc::RcInvocation::new(crate::rc::VERB_DRIFT, &admission, &caller.cancel)
            },
            caller,
        )
            .await;
        // Offered after the drift rc output has landed, so it rides along.
        self.offer_drift(target_ctx, block);
        if caller.cancel.is_cancelled() {
            return Ok(DriftDeliveryOutcome::LifecycleCancelled(
                lifecycle.err().unwrap_or_else(|| "owner cancelled after rc completion".into()),
            ));
        }
        if let Err(error) = lifecycle {
            return Ok(DriftDeliveryOutcome::LifecycleFault(error));
        }

        Ok(DriftDeliveryOutcome::Complete(None))
    }

    /// The human who answers a drift into the console: whoever reviews
    /// the console's performer. Resolving for the sender instead would find
    /// the console's model, which plays the console. Refuses when that is
    /// not a live root character, since a model would then decide what
    /// the console's model reads. A console whose sheet names a person who
    /// is no longer a live root refuses first, naming both repairs.
    fn drift_reviewer(&self, target_ctx: ContextId) -> Result<PrincipalId, String> {
        let db = self.kernel_db().lock();
        if let Some(owner) = db.console_owner(target_ctx).map_err(|e| format!("could not read whose console it is: {e}"))? {
            let sheet = db.get_character(owner).map_err(|e| format!("could not read the console's person: {e}"))?;
            if !sheet.as_ref().is_some_and(|sheet| sheet.is_live_root()) {
                let label = db.get_context(target_ctx).ok().flatten().and_then(|row| row.label)
                    .unwrap_or_else(|| target_ctx.short());
                let why = match sheet {
                    Some(sheet) if sheet.retired_at.is_some() => "is retired",
                    Some(_) => "is no longer a root",
                    None => "has no character sheet",
                };
                return Err(format!(
                    "{label} is the console of {}, who {why}, so nobody releases a drift into it; \
                     `kj character set '<person>' --console '{label}'` gives it to a live person, \
                     or `kj context archive '{label}' --confirm` archives it",
                    db.name_for(owner)
                ));
            }
        }
        let performer = db.context_character(target_ctx)
            .map_err(|e| format!("could not read the console's character: {e}"))?
            .ok_or_else(|| {
                "The console has no performer, so nobody answers for it and a drift into it has no reviewer; \
                 `kj context create '<character>' --name console` and `kj character set '<person>' --console console` make one".to_string()
            })?
            .principal_id;
        let reviewer = db.route_review(crate::kernel_db::ReviewQuery::ask(target_ctx, performer))
            .map_err(|e| match e {
                crate::kernel_db::KernelDbError::Validation(why) | crate::kernel_db::KernelDbError::NoReviewerAbove(why) => {
                    format!("The console has no reviewer to release a drift: {why}")
                }
                other => format!("could not resolve a reviewer for the console: {other}"),
            })?
            .reviewer();
        let human = db.get_character(reviewer)
            .map_err(|e| format!("could not read the reviewer's sheet: {e}"))?
            .is_some_and(|sheet| sheet.root && sheet.retired_at.is_none());
        if !human {
            return Err(format!(
                "The console's reviewer resolves to {}, which is not a live root character, and only a human \
                 releases a drift into the console; set one with `kj context set 'console' --supervisor '<root-context>'`",
                db.name_for(reviewer)
            ));
        }
        Ok(reviewer)
    }

    /// Open the ask that holds a drift into the console: origin
    /// `Drift`, raised by the sender in the console, and reviewed by
    /// `reviewer` ([`Self::drift_reviewer`]). It carries no statement
    /// and no source, so no rule decides it and an allow runs nothing. The
    /// held block is recorded with the ask in the same transaction.
    #[allow(clippy::too_many_arguments)]
    fn open_drift_ask(
        &self,
        source_ctx: ContextId,
        target_ctx: ContextId,
        block: kaijutsu_types::BlockId,
        content: &str,
        drift_kind: DriftKind,
        sender: PrincipalId,
        reviewer: PrincipalId,
    ) -> Result<String, String> {
        use approval_ledger::types::{NewAsk, NewOption, Origin};
        let request_id = {
            let db = self.kernel_db().lock();
            let source = db.get_context(source_ctx).ok().flatten()
                .and_then(|row| row.label)
                .map_or_else(|| source_ctx.short(), |label| format!("{label} ({})", source_ctx.short()));
            let ask = NewAsk {
                context_id: target_ctx.as_bytes().to_vec(),
                actor_id: sender.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(),
                principal_id: sender.as_bytes().to_vec(),
                origin: Origin::Drift,
                instance: Some("builtin.kj".into()),
                tool: Some("drift".into()),
                hook_id: None,
                description: format!("{drift_kind} drift from {source}:\n{content}"),
                statements: vec![],
                authorized_label: None,
                rc_run_id: None,
                expires_at: None,
                options: vec![
                    NewOption { option_id: "allow_once".into(), label: "Release to the model".into(), kind: "allow_once".into() },
                    NewOption { option_id: "deny".into(), label: "Dismiss".into(), kind: "deny".into() },
                ],
                signals: vec![],
                cwd: None,
                exec_source: None,
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![],
            };
            db.create_approval_ask_recorded(&ask, false, |conn, request| {
                crate::kernel_db::record_approval_drift_block(conn, request, &block)
            })
            .map_err(|e| format!("could not record the ask: {e}"))?
        };
        crate::kj::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
        Ok(request_id)
    }

    /// Offer a landed drift block to its context's running turn for delivery at
    /// the next tool round (or leave it in the log if idle).
    fn offer_drift(&self, context: ContextId, block: kaijutsu_types::BlockId) {
        self.kernel().turns().offer_input(context, crate::runtime::turn_state::LiveInput {
            block, wake: crate::runtime::turn_state::Wake::Drift,
        });
    }

    /// The refusal a drift delivery into a non-live target gets — the SAME
    /// states and wording `kj drive` refuses a turn into (`kj/drive.rs`):
    /// archived and concluded contexts are retained work, not a live
    /// mailbox, and landing a drift block plus a `context_edges` row into
    /// either would mutate a record meant to stay as-is. `Staging` is NOT
    /// refused here — it blocks a *turn* (`kj drive`), not a delivery.
    ///
    /// `None` for a `Live`/`Staging` target, and for a context row that
    /// cannot be read (the caller's own resolution has already failed, or
    /// will, through its own path).
    fn drift_target_refusal(&self, target: ContextId) -> Option<String> {
        let row = self.kernel_db().lock().get_context(target).ok().flatten()?;
        let why = if row.archived_at.is_some() {
            "archived — archived contexts are retained work; fork it to continue"
        } else if row.context_state == kaijutsu_types::ContextState::Concluded {
            "concluded — fork it to continue the work"
        } else {
            return None;
        };
        let name = row.label.clone().unwrap_or_else(|| target.short());
        Some(format!("context '{name}' is {why}"))
    }

    /// Enforce bidirectional isolation on `kj drift`: refuse both inbound
    /// (target is isolated) and outbound (source is isolated) transfers unless
    /// invoked directly by the isolated context owner's verified `user` key.
    fn drift_isolated_refusal(&self, source: ContextId, target: ContextId, caller: &KjCaller) -> Option<String> {
        let is_user_key = self.kernel().session_holds_user_key(caller.inv.session_id);
        let db = self.kernel_db().lock();
        for ctx in [source, target] {
            match db.isolated_context_owner(ctx) {
                Ok(None) => {}
                Ok(Some(owner)) if is_user_key && caller.inv.principal_id == owner => {}
                Ok(Some(_)) => {
                    return Some(
                        "context not found (drifts into and out of isolated contexts require the owner's verified user key)"
                            .to_string(),
                    );
                }
                Err(e) => {
                    return Some(format!("could not verify isolated context boundary: {e}"));
                }
            }
        }
        None
    }

    /// For a push to the caller's own archived supervisor, the two ways to reach
    /// a live supervisor again; empty for any other refused target.
    fn archived_supervisor_way_out(&self, from: ContextId, target: ContextId) -> &'static str {
        let db = self.kernel_db().lock();
        let archived_supervisor = db.get_context(from).ok().flatten().is_some_and(|row| row.supervisor_ctx == Some(target))
            && db.get_context(target).ok().flatten().is_some_and(|row| row.is_archived());
        if archived_supervisor {
            "; `kj context promote` it to reach it again, or move this context under a live supervisor with `kj context set '<ctx>' --supervisor '<ctx>'`"
        } else {
            ""
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn drift_notify(
        &self,
        dst_query: &str,
        priority: &str,
        category: &str,
        ask_id: Option<&str>,
        title: Option<&str>,
        content: &[String],
        caller: &KjCaller,
    ) -> KjResult {
        let context_id = match self.require_readable_context(caller) {
            Ok(id) => id,
            Err(e) => return e,
        };

        let priority = priority.trim().to_ascii_lowercase();
        if !matches!(priority.as_str(), "low" | "default" | "high" | "urgent") {
            return KjResult::Err(format!(
                "kj drift notify: unknown priority '{priority}'; use one of: low, default, high, urgent"
            ));
        }

        let category = category.trim();
        if category.is_empty()
            || !category
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return KjResult::Err(
                "kj drift notify: --category must be a single token (ASCII letters, digits, '-', '_', '.')"
                    .to_string(),
            );
        }

        if let Some(ask) = ask_id {
            let trimmed = ask.trim();
            if trimmed.is_empty()
                || !trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                return KjResult::Err(
                    "kj drift notify: --ask must be a single ask ID token without whitespace"
                        .to_string(),
                );
            }
        }

        if content.is_empty() || content.iter().all(|s| s.trim().is_empty()) {
            return KjResult::Err("kj drift notify: requires a message".to_string());
        }

        let owner_user_key = self
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let target_id = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg_for_owner(Some(dst_query), caller, &db, owner_user_key) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj drift notify: {e}")),
            }
        };

        let dst_shown = if dst_query.starts_with('.') {
            format!("{} ({dst_query})", self.kernel_db().lock().context_name(target_id))
        } else {
            dst_query.to_string()
        };

        if let Some(why) = self.drift_isolated_refusal(context_id, target_id, caller) {
            return KjResult::Err(format!("kj drift notify: {why}"));
        }

        if let Some(why) = self.drift_target_refusal(target_id) {
            return KjResult::Err(format!(
                "kj drift notify: {why}{}",
                self.archived_supervisor_way_out(context_id, target_id)
            ));
        }

        let body = content.join(" ");
        let header = format_notify_header(&priority, category, ask_id, title);
        let full_content = format!("{header}\n{body}");

        let source_model = self.bound_model_name(context_id);
        let edge_meta = serde_json::json!({
            "kind": "notification",
            "priority": priority,
            "category": category,
            "ask_id": ask_id,
            "title": title,
        })
        .to_string();

        match self
            .deliver_drift(
                context_id,
                target_id,
                &full_content,
                source_model,
                DriftKind::Notification,
                edge_meta,
                caller.inv.actor_id,
                caller,
            )
            .await
        {
            Ok(DriftDeliveryOutcome::Complete(None)) => {
                KjResult::ok(format!("notified → {dst_shown}"))
            }
            Ok(DriftDeliveryOutcome::Complete(Some(ask))) => {
                KjResult::ok(held_message(&dst_shown, &ask))
            }
            Ok(DriftDeliveryOutcome::LifecycleCancelled(error)) => KjResult::Err(format!(
                "kj drift notify: delivered to {dst_shown}, but its rc lifecycle was cancelled: {error}"
            )),
            Ok(DriftDeliveryOutcome::LifecycleFault(error)) => KjResult::Err(format!(
                "kj drift notify: delivered to {dst_shown}, but its rc lifecycle could not settle: {error}"
            )),
            Err(e) => KjResult::Err(format!("kj drift notify: delivery to {dst_shown} failed: {e}")),
        }
    }

    pub(super) async fn drift_push(
        &self,
        dst_query: &str,
        summarize: bool,
        stage: bool,
        content: &[String],
        caller: &KjCaller,
    ) -> KjResult {
        // The caller's own context is resolved first: you must be somewhere
        // to push from, and `.`/`.parent` below are relative to it. This also
        // keeps the friendly "no active context joined" error ahead of any
        // destination-lookup failure.
        let context_id = match self.require_readable_context(caller) {
            Ok(id) => id,
            Err(e) => return e,
        };

        // Resolve destination through the shared reference grammar (`.`,
        // `.parent`, UUIDs, labels, hex prefixes) via KernelDb so archived
        // contexts are caught by the state check rather than delivered through
        // a still-registered DriftRouter handle.
        let owner_user_key = self
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let target_id = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg_for_owner(Some(dst_query), caller, &db, owner_user_key) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj drift push: {e}")),
            }
        };

        // A relative reference (`.supervisor`, `.parent`) names nothing by itself:
        // the messages below say which context it reached.
        let dst_shown = if dst_query.starts_with('.') {
            format!("{} ({dst_query})", self.kernel_db().lock().context_name(target_id))
        } else {
            dst_query.to_string()
        };

        // Refuse before doing any work (including the `--summarize` distill
        // below, which would otherwise run an LLM call for content that can
        // never land) — on both the immediate-delivery and `--stage` paths,
        // since both share this one resolution point.
        if let Some(why) = self.drift_isolated_refusal(context_id, target_id, caller) {
            return KjResult::Err(format!("kj drift push: {why}"));
        }

        if let Some(why) = self.drift_target_refusal(target_id) {
            return KjResult::Err(format!("kj drift push: {why}{}", self.archived_supervisor_way_out(context_id, target_id)));
        }

        if let Err(why) = self.check_context_input(target_id, caller.inv.actor_id, caller).await {
            return KjResult::Err(format!("kj drift push: {why}"));
        }

        // Determine content and drift kind
        let (content, drift_kind) = if summarize {
            // LLM-distill the caller's context
            match self.summarize(context_id, None).await {
                Ok(s) => (s, DriftKind::Distill),
                Err(e) => return KjResult::Err(format!("kj drift push --summarize: {e}")),
            }
        } else {
            if content.is_empty() {
                return KjResult::Err(
                    "kj drift push: requires content (or use --summarize)".to_string(),
                );
            }
            (content.join(" "), DriftKind::Push)
        };

        // Get source model for provenance
        let source_model = self.bound_model_name(context_id);

        // Deliver immediately unless `--stage` was requested.
        if !stage {
            let stage_after_failure = |e: String| {
                // Attach durable backing before staging so parked items survive
                // restart; report attachment errors instead of refusing.
                let durable = self.ensure_drift_queue_persistence();
                let mut router = self.drift_router().write();
                // `staged_by` becomes the drift block's sender at flush time
                // (`flushed_drift_carries_the_stager_not_the_flusher`), so it
                // is the performer, matching every other drift send site.
                match router.stage(
                    context_id,
                    target_id,
                    content.clone(),
                    source_model.clone(),
                    drift_kind,
                    caller.inv.actor_id,
                ) {
                    // Loud, not silent: the push failed, but the content is
                    // parked in the queue that already knows how to retry
                    // and dead-letter rather than lose it. If the durable
                    // backing could not be attached, say so in the same
                    // breath — "staged" must not imply "will survive a
                    // restart" when it won't.
                    Ok(id) => KjResult::Err(match &durable {
                        Ok(()) => format!(
                            "kj drift push: delivery to {dst_query} failed: {e}; staged as \
                             #{id} — run `kj drift flush` to retry"
                        ),
                        Err(attach_err) => format!(
                            "kj drift push: delivery to {dst_query} failed: {e}; staged as \
                             #{id} — run `kj drift flush` to retry. WARNING: the durable \
                             drift queue could not be attached ({attach_err}), so this item \
                             will NOT survive a kernel restart"
                        ),
                    }),
                    Err(stage_err) => KjResult::Err(format!(
                        "kj drift push: delivery to {dst_query} failed: {e}; staging also \
                         failed: {stage_err} — CONTENT LOST"
                    )),
                }
            };

            return match self
                .deliver_drift(
                    context_id,
                    target_id,
                    &content,
                    source_model.clone(),
                    drift_kind,
                    drift_kind.to_string(),
                    caller.inv.actor_id,
                    caller,
                )
                .await
            {
                Ok(DriftDeliveryOutcome::Complete(None)) => KjResult::ok(format!("drifted → {}", dst_shown)),
                Ok(DriftDeliveryOutcome::Complete(Some(ask))) => KjResult::ok(held_message(&dst_shown, &ask)),
                Ok(DriftDeliveryOutcome::LifecycleCancelled(error)) => KjResult::Err(format!(
                    "kj drift push: delivered to {dst_shown}, but its rc lifecycle was cancelled: {error}"
                )),
                Ok(DriftDeliveryOutcome::LifecycleFault(error)) => KjResult::Err(format!(
                    "kj drift push: delivered to {dst_shown}, but its rc lifecycle could not settle: {error}"
                )),
                Err(e) => stage_after_failure(e),
            };
        }

        // Stage the drift after attaching durable backing; report attachment
        // failures in the result instead of implying durability.
        let durable = self.ensure_drift_queue_persistence();
        let staged_id = {
            let mut router = self.drift_router().write();
            match router.stage(
                context_id,
                target_id,
                content,
                source_model,
                drift_kind,
                caller.inv.actor_id,
            ) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj drift push: {e}")),
            }
        };

        match durable {
            Ok(()) => KjResult::ok(format!("staged drift #{} → {}", staged_id, dst_shown)),
            Err(attach_err) => KjResult::ok(format!(
                "staged drift #{} → {} — WARNING: the durable drift queue could not be \
                 attached ({}), so this item will NOT survive a kernel restart",
                staged_id, dst_shown, attach_err
            )),
        }
    }

    async fn drift_pull(
        &self,
        src_query: &str,
        prompt: &[String],
        caller: &KjCaller,
    ) -> KjResult {
        // Resolve source context
        let owner_user_key = self
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let source_id = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg_for_owner(Some(src_query), caller, &db, owner_user_key) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj drift pull: {e}")),
            }
        };

        let context_id = match self.require_readable_context(caller) {
            Ok(id) => id,
            Err(e) => return e,
        };

        if source_id == context_id {
            return KjResult::Err("kj drift pull: cannot pull from self".to_string());
        }

        if let Some(why) = self.drift_isolated_refusal(source_id, context_id, caller) {
            return KjResult::Err(format!("kj drift pull: {why}"));
        }

        // Directed prompt is everything after the source ref
        let directed_prompt = if prompt.is_empty() {
            None
        } else {
            Some(prompt.join(" "))
        };

        // Summarize source via LLM. The CALLER (context_id) is named
        // separately from the SOURCE (source_id) here: the caller's
        // instance pays, on its `distill` slot.
        let summary = match self
            .summarize_for_caller(source_id, directed_prompt.as_deref(), Some(context_id))
            .await
        {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj drift pull: {e}")),
        };

        // Insert drift block in caller's context
        let source_model = self.bound_model_name(source_id);

        // `pull` is a send the caller performs on their own behalf: they asked
        // for the summary and it lands in their context, so the performer
        // authors it — never the requester that opened the connection.
        match self
            .deliver_drift(source_id, context_id, &summary, source_model, DriftKind::Pull, "pull".into(), caller.inv.actor_id, caller)
            .await
        {
            // A held pull lands in the console, whose model would read a preview
            // here before its human does; it gets the ask instead.
            Ok(DriftDeliveryOutcome::Complete(Some(ask))) => return KjResult::ok(held_message(src_query, &ask)),
            Ok(DriftDeliveryOutcome::Complete(None)) => {}
            Ok(DriftDeliveryOutcome::LifecycleCancelled(error)) => {
                return KjResult::Err(format!(
                    "kj drift pull: delivery and edge were committed, but its rc lifecycle was cancelled: {error}"
                ));
            }
            Ok(DriftDeliveryOutcome::LifecycleFault(error)) => {
                return KjResult::Err(format!(
                    "kj drift pull: delivery and edge were committed, but its rc lifecycle could not settle: {error}"
                ));
            }
            Err(e) => return KjResult::Err(format!("kj drift pull: {e}")),
        }

        // Preview: first ~200 chars
        let preview = if summary.len() > 200 {
            let mut end = 200;
            while end > 0 && !summary.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...", &summary[..end])
        } else {
            summary
        };

        KjResult::ok(format!("pulled from {}:\n{}", src_query, preview))
    }

    async fn drift_merge(
        &self,
        target_arg: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let context_id = match self.require_readable_context(caller) {
            Ok(id) => id,
            Err(e) => return e,
        };

        // kj drift merge [ctx]
        // Default target = caller's forked_from parent
        let owner_user_key = self
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let target_id = if let Some(target_query) = target_arg {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg_for_owner(Some(target_query), caller, &db, owner_user_key) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj drift merge: {e}")),
            }
        } else {
            // Default: forked_from parent
            let db = self.kernel_db().lock();
            let row = match db.get_context(context_id) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return KjResult::Err(
                        "kj drift merge: current context not found in db".to_string(),
                    );
                }
                Err(e) => return KjResult::Err(format!("kj drift merge: {e}")),
            };
            match row.forked_from {
                Some(parent) => parent,
                None => return KjResult::Err("kj drift merge: not a fork (no parent context); use `kj drift merge '<ctx>'` to specify a target".to_string()),
            }
        };

        if target_id == context_id {
            return KjResult::Err("kj drift merge: cannot merge into self".to_string());
        }
        if let Some(why) = self.drift_isolated_refusal(context_id, target_id, caller) {
            return KjResult::Err(format!("kj drift merge: {why}"));
        }
        if let Some(why) = self.drift_target_refusal(target_id) {
            return KjResult::Err(format!("kj drift merge: {why}"));
        }

        if let Err(why) = self.check_context_input(target_id, caller.inv.actor_id, caller).await {
            return KjResult::Err(format!("kj drift merge: {why}"));
        }

        // Summarize caller's context on the caller's `distill` slot.
        let summary = match self
            .summarize_for_caller(context_id, None, Some(context_id))
            .await
        {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj drift merge: {e}")),
        };

        // Insert drift block into the TARGET (parent) context
        let source_model = self.bound_model_name(context_id);
        // `merge` sends the child's distillation up to the parent — the
        // performer is the sender, and the block lands in a context they may
        // not own.
        match self
            .deliver_drift(context_id, target_id, &summary, source_model, DriftKind::Merge, "merge".into(), caller.inv.actor_id, caller)
            .await
        {
            Ok(DriftDeliveryOutcome::Complete(Some(ask))) => {
                let target = target_arg.unwrap_or("the parent");
                return KjResult::ok(held_message(target, &ask));
            }
            Ok(DriftDeliveryOutcome::Complete(None)) => {}
            Ok(DriftDeliveryOutcome::LifecycleCancelled(error)) => {
                return KjResult::Err(format!(
                    "kj drift merge: delivery and edge were committed, but its rc lifecycle was cancelled: {error}"
                ));
            }
            Ok(DriftDeliveryOutcome::LifecycleFault(error)) => {
                return KjResult::Err(format!(
                    "kj drift merge: delivery and edge were committed, but its rc lifecycle could not settle: {error}"
                ));
            }
            Err(e) => return KjResult::Err(format!("kj drift merge: {e}")),
        }

        // Preview: first ~200 chars
        let target_label = {
            let db = self.kernel_db().lock();
            db.get_context(target_id)
                .ok()
                .flatten()
                .and_then(|r| r.label)
                .unwrap_or_else(|| target_id.short())
        };

        let preview = if summary.len() > 200 {
            let mut end = 200;
            while end > 0 && !summary.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...", &summary[..end])
        } else {
            summary
        };

        KjResult::ok(format!("merged into '{}':\n{}", target_label, preview))
    }

    async fn drift_flush(&self, caller: &KjCaller) -> KjResult {
        if caller.cancel.is_cancelled() {
            return KjResult::Err(
                "kj drift flush: owner cancelled before any queued delivery was claimed".into(),
            );
        }
        let staged = {
            let mut router = self.drift_router().write();
            router.drain(caller.inv.context_id)
        };

        // Staged queue drains per-caller; dead letters are kernel-global. Only
        // return early when both are empty.
        let has_dead = !self.drift_router().read().dead_letters().is_empty();
        if staged.is_empty() && !has_dead {
            return KjResult::ok("nothing to flush".to_string());
        }

        let count = staged.len();
        let mut injected = 0;
        let mut failed = Vec::new();
        let mut released = Vec::new();
        let mut lifecycle_cancelled = false;
        let mut lifecycle_fault = None;

        let mut staged = staged.into_iter();
        while let Some(drift) = staged.next() {
            if caller.cancel.is_cancelled() {
                released.push(drift);
                released.extend(staged);
                lifecycle_cancelled = true;
                break;
            }
            // Peer-origin items have no `ContextId`, which `insert_drift_block_as`
            // requires; fail/requeue like any undeliverable drift rather than
            // fabricating an origin context.
            let Some(source_ctx) = drift.origin.as_context() else {
                tracing::warn!(
                    origin = %drift.origin.short(),
                    target = %drift.target_ctx.short(),
                    "drift flush: peer-origin delivery is not wired yet, \
                     requeuing instead of fabricating a source context"
                );
                failed.push(drift);
                continue;
            };
            // Re-check the target's state at delivery time, not just at
            // stage time: a target archived or concluded between `push
            // --stage` and this `flush` must not receive the item either.
            // Treated as an ordinary delivery failure — it requeues and
            // converges on dead-letter/lost+found like any other
            // undeliverable item, rather than a new sink.
            if let Some(why) = self.drift_isolated_refusal(source_ctx, drift.target_ctx, caller) {
                tracing::warn!(
                    source = %source_ctx.short(),
                    target = %drift.target_ctx.short(),
                    "drift flush: {why}, requeuing"
                );
                failed.push(drift);
                continue;
            }
            if let Some(why) = self.drift_target_refusal(drift.target_ctx) {
                tracing::warn!(
                    target = %drift.target_ctx.short(),
                    "drift flush: {why}, requeuing"
                );
                failed.push(drift);
                continue;
            }
            // The author is whoever STAGED this item, not whoever is running
            // flush — see `StagedDrift::staged_by`. The pre-flush staged id
            // goes in the edge metadata so post-flush queries can trace back
            // to the staging event (the same namespace `kj drift cancel`
            // uses).
            let delivered = self
                .deliver_drift(
                    source_ctx,
                    drift.target_ctx,
                    &drift.content,
                    drift.source_model.clone(),
                    drift.drift_kind,
                    format!("{}#{}", drift.drift_kind, drift.id),
                    drift.staged_by,
                    caller,
                )
                .await;
            match delivered {
                Ok(outcome) => {
                    injected += 1;
                    // Delivered — clear the in-flight bookkeeping `drain`
                    // set so this item stops showing up in `queue()` and a
                    // stray `cancel` on its id becomes a normal "not found"
                    // instead of silently doing nothing.
                    self.drift_router().write().complete(drift.id);
                    match outcome {
                        DriftDeliveryOutcome::Complete(_) => {}
                        DriftDeliveryOutcome::LifecycleCancelled(_) => {
                            released.extend(staged);
                            lifecycle_cancelled = true;
                            break;
                        }
                        DriftDeliveryOutcome::LifecycleFault(error) => {
                            released.extend(staged);
                            lifecycle_fault = Some(error);
                            break;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "drift flush failed: {} → {}: {e}, requeuing",
                        source_ctx.short(),
                        drift.target_ctx.short()
                    );
                    failed.push(drift);
                }
            }
        }

        // Requeue failures and drain dead letters
        let fail_count = failed.len();
        if !failed.is_empty() {
            let mut router = self.drift_router().write();
            router.requeue(failed);
        }
        let release_count = released.len();
        if !released.is_empty() {
            self.drift_router().write().release(released);
        }
        if lifecycle_cancelled {
            return KjResult::Err(format!(
                "kj drift flush: delivered {injected}/{count} drift(s), but an rc lifecycle \
                 was cancelled; {fail_count} failed item(s) were requeued and {release_count} \
                 unattempted item(s) were released without consuming a retry"
            ));
        }
        if let Some(error) = lifecycle_fault {
            return KjResult::Err(format!(
                "kj drift flush: delivered {injected}/{count} drift(s), but an rc lifecycle could not settle: {error}; \
                 {fail_count} failed item(s) were requeued and {release_count} unattempted item(s) were released without consuming a retry"
            ));
        }

        // Drain dead letters (items that exceeded MAX_DRIFT_RETRIES, plus any
        // staged drift orphaned by `unregister`) into lost+found. Secure the
        // sink BEFORE draining: if lost+found can't be created, the queue must
        // keep its items rather than have them drained into a context that does
        // not exist. Re-read the flag — the loop above can dead-letter more.
        let dead_letter_count = self.drift_router().read().dead_letters().len();
        let has_dead = dead_letter_count > 0;
        let mut dead_written = 0usize;
        let mut dead_retained = 0usize;
        if has_dead {
            let lf_id = match self.ensure_lost_found_context() {
                Ok(id) => id,
                Err(e) => {
                    // Nothing between the count above and here can have
                    // touched dead_letter — ensure_lost_found_context only
                    // creates/claims the sink context, it never drains the
                    // queue — so the earlier count is still accurate; no
                    // need to re-acquire the read lock just to re-read it.
                    let retained = dead_letter_count;
                    tracing::error!("lost+found unavailable, {retained} dead letters retained: {e}");
                    return KjResult::Err(format!(
                        "kj drift flush: flushed {injected}/{count} drifts, but {retained} dead \
                         letter(s) could not be written — lost+found unavailable: {e} \
                         (they stay queued; run flush again)"
                    ));
                }
            };
            // Two-phase drain: `drain_dead_letter` checks
            // each item out WITHOUT marking its durable record consumed.
            // Only `ack_dead_letter`, called below after this loop's write
            // actually succeeds, does that — so a crash anywhere in this
            // loop leaves the durable record `Pending` (recovered as a dead
            // letter again on restart) rather than losing the item.
            let dead = {
                let mut router = self.drift_router().write();
                router.drain_dead_letter()
            };
            let dead_count = dead.len();
            let mut unwritten = Vec::new();
            for item in dead {
                // Peer-origin dead letters lack a `ContextId` for
                // `insert_drift_block_as`; keep them queued rather than fabricate one.
                let Some(source_ctx) = item.origin.as_context() else {
                    tracing::warn!(
                        origin = %item.origin.short(),
                        "drift flush: peer-origin dead letter can't be written to lost+found \
                         yet, retaining"
                    );
                    unwritten.push(item);
                    continue;
                };
                let after = self.block_store().last_block_id(lf_id);
                let content = format!(
                    "[DEAD LETTER] {} → {} (retries: {}, kind: {:?})\n\n{}",
                    item.origin.short(),
                    item.target_ctx.short(),
                    item.retry_count,
                    item.drift_kind,
                    item.content,
                );
                // A dead letter keeps its original sender. `lost+found` exists
                // to answer "whose message died?", which the flusher's identity
                // cannot.
                match self.block_store().insert_drift_block_as(
                    lf_id,
                    None,
                    after.as_ref(),
                    content,
                    source_ctx,
                    item.source_model.clone(),
                    item.drift_kind,
                    Some(item.staged_by),
                ) {
                    Ok(_) => {
                        // Ack the durable dead-letter record only after lost+found write succeeds.
                        self.drift_router().write().ack_dead_letter(item.id);
                    }
                    Err(e) => {
                        tracing::error!(
                            "failed to write dead letter to lost+found, retaining: {e}"
                        );
                        unwritten.push(item);
                    }
                }
            }
            dead_retained = unwritten.len();
            dead_written = dead_count - dead_retained;
            if !unwritten.is_empty() {
                self.drift_router().write().restore_dead_letters(unwritten);
            }
            tracing::warn!(
                count = dead_written,
                retained = dead_retained,
                context = %lf_id.short(),
                "wrote dead letter drifts to lost+found"
            );
        }

        // Include dead-letter counts in the user-facing result.
        let mut dead_note = String::new();
        if dead_written > 0 {
            dead_note.push_str(&format!(
                "; wrote {dead_written} dead letter(s) to lost+found"
            ));
        }
        if dead_retained > 0 {
            dead_note.push_str(&format!(
                "; {dead_retained} dead letter(s) retained for the next flush"
            ));
        }
        if fail_count > 0 {
            KjResult::ok(format!(
                "flushed {injected}/{count} drifts ({fail_count} requeued){dead_note}"
            ))
        } else {
            KjResult::ok(format!("flushed {injected} drift(s){dead_note}"))
        }
    }

    /// Ensure the drift router has durable backing before staging an item.
    ///
    /// Lazily creates the queue context on first stage so fresh kernels that
    /// never drift do not carry an extra infrastructure context. Fast no-op
    /// once attached; callers still stage in memory on `Err` but warn.
    fn ensure_drift_queue_persistence(&self) -> Result<(), String> {
        if self.drift_router().read().has_persistence() {
            return Ok(());
        }
        let queue_ctx = crate::drift::ensure_drift_queue_context(
            self.drift_router(),
            self.block_store(),
            self.kernel_db(),
        )
        .map_err(|e| e.to_string())?;
        self.drift_router()
            .write()
            .attach_persistence(self.block_store().clone(), queue_ctx);
        Ok(())
    }

    /// The lost+found context id; see [`crate::drift::ensure_lost_found_context`].
    fn ensure_lost_found_context(&self) -> Result<ContextId, String> {
        crate::drift::ensure_lost_found_context(
            self.drift_router(),
            self.block_store(),
            self.kernel_db(),
        )
        .map_err(|e| e.to_string())
    }

    async fn drift_queue(&self) -> KjResult {
        let router = self.drift_router().read();
        let queue = router.queue();
        let ids = serde_json::Value::Array(
            queue
                .iter()
                .map(|item| serde_json::Value::String(item.id.to_string()))
                .collect(),
        );
        KjResult::ok_with_data(format_drift_queue(queue), ids)
    }

    /// `kj drift history [ctx]` — show drift history (edges) for a context.
    fn drift_history(&self, target_arg: Option<&str>, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();

        let target_id = match super::refs::resolve_context_arg(target_arg, caller, &db) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj drift history: {e}")),
        };

        let (outgoing, incoming) = match db.drift_provenance(target_id).and_then(|out| Ok((out, db.edges_to(target_id)?))) {
            Ok(edges) => edges,
            Err(e) => return KjResult::Err(format!("kj drift history: {e}")),
        };

        let text = super::format::format_drift_history(&outgoing, &incoming, &db);

        // Iteration handle: full edge_id (UUID) for each drift edge,
        // outgoing first then incoming. Edge IDs are already full strings.
        let ids: Vec<serde_json::Value> = outgoing
            .iter()
            .chain(incoming.iter())
            .map(|e| serde_json::Value::String(e.edge_id.to_string()))
            .collect();

        KjResult::ok_with_data(text, serde_json::Value::Array(ids))
    }

    /// `kj drift edge rm <uuid>` — delete a post-flush drift edge by its
    /// UUID. The UUIDs come from `kj drift history`'s `.data` array, so
    /// `for e in $(kj drift history); do kj drift edge rm $e; done`
    /// round-trips. Distinct from `kj drift cancel` which takes the
    /// in-memory queue id (u64, pre-flush).
    fn drift_edge_rm(&self, id_str: &str) -> KjResult {
        let edge_id = match uuid::Uuid::parse_str(id_str) {
            Ok(u) => u,
            Err(_) => {
                return KjResult::Err(format!(
                    "kj drift edge rm: '{id_str}' is not a valid UUID"
                ));
            }
        };
        let db = self.kernel_db().lock();
        match db.delete_drift_edge(edge_id) {
            Ok(true) => KjResult::ok(format!("removed drift edge {edge_id}")),
            Ok(false) => KjResult::Err(format!(
                "kj drift edge rm: no drift edge {edge_id} (already removed, \
                 or wrong kind — only drift edges are eligible)"
            )),
            Err(e) => KjResult::Err(format!("kj drift edge rm: {e}")),
        }
    }

    async fn drift_cancel(&self, id_str: &str) -> KjResult {
        let id: u64 = match id_str.parse() {
            Ok(n) => n,
            Err(_) => {
                return KjResult::Err(format!(
                    "kj drift cancel: '{}' is not a valid drift ID",
                    id_str
                ));
            }
        };

        let mut router = self.drift_router().write();
        if router.cancel(id) {
            KjResult::ok(format!("cancelled drift #{}", id))
        } else {
            KjResult::Err(format!("kj drift cancel: drift #{} not found in queue", id))
        }
    }
}

// Verb class: kj/effect.rs
impl Classify for DriftArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for DriftCommand {
    fn effect(&self) -> Effect {
        match self {
            DriftCommand::Assignments => Effect::Read,
            DriftCommand::Queue | DriftCommand::History { .. } => Effect::Read,
            DriftCommand::Push { .. }
            | DriftCommand::Notify { .. }
            | DriftCommand::Pull { .. }
            | DriftCommand::Merge { .. }
            | DriftCommand::Flush
            | DriftCommand::Cancel { .. } => Effect::Write,
            DriftCommand::Edge { op } => op.effect(),
        }
    }
}

impl Classify for EdgeCommand {
    fn effect(&self) -> Effect {
        match self {
            // A hard delete of provenance metadata, not confirm-gated —
            // Write, not Destroy.
            EdgeCommand::Rm { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{DriftKind, PrincipalId};
    use super::{reconcile_root_held_drifts, settle_drift_answer};

    #[tokio::test]
    async fn drift_push_and_queue() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let _dst = register_context(&d, Some("dst"), None, principal);

        let c = performer_caller(&d, src);
        let result = d
            .dispatch(
                &[
                    s("drift"),
                    s("push"),
                    s("--stage"),
                    s("dst"),
                    s("hello from src"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "push failed: {}", result.message());
        assert!(result.message().contains("staged drift #1"));

        // Check queue
        let result = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert!(result.is_ok());
        let msg = result.message();
        assert!(msg.contains("hello from src"), "queue: {msg}");
    }

    /// `push` delivers immediately — no `flush` in between. This is the
    /// slice-1 contract from `docs/contexts.md`: the verb named `push` must
    /// push. Staging as the default meant a send could report success and
    /// deliver nothing, which in the music case is a dropped note.
    #[tokio::test]
    async fn drift_push_delivers_immediately() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, src);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("dst"), s("hello from src")], &c)
            .await;
        assert!(result.is_ok(), "push failed: {}", result.message());

        // Landed in the target document without a flush.
        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        let drifted: Vec<_> = blocks
            .iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .collect();
        assert_eq!(
            drifted.len(),
            1,
            "expected exactly one drift block, saw {} blocks total",
            blocks.len()
        );
        assert!(
            drifted[0].content.contains("hello from src"),
            "content: {}",
            drifted[0].content
        );

        // Nothing left staged.
        let queue = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert_eq!(queue.message(), "(queue empty)");
    }

    /// A drift into a context whose turn is running is offered to that turn,
    /// which delivers it at its next tool round; it does not wait for the
    /// next turn (`docs/contexts.md`, "Input during a turn").
    #[tokio::test]
    async fn drift_push_is_offered_to_the_targets_running_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        d.block_store().create_document(dst, crate::DocumentKind::Conversation, None).unwrap();
        let turns = d.kernel().turns();
        let lease = turns.begin(dst);
        turns.open_ingress(dst, lease.id(), lease.interrupt());

        let result = d.dispatch(&[s("drift"), s("push"), s("dst"), s("mid-turn finding")], &performer_caller(&d, src)).await;
        assert!(result.is_ok(), "push failed: {}", result.message());
        let drift = d.block_store().block_snapshots(dst).unwrap().into_iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift).expect("drift block");
        let pending = turns.close_ingress(dst, lease.id());
        assert_eq!(pending, vec![crate::runtime::turn_state::LiveInput {
            block: drift.id, wake: crate::runtime::turn_state::Wake::Drift,
        }]);
    }

    /// The house a drift into the console meets: ann (a root) plays her human root
    /// `ann`; the console under it is played by the model
    /// `rootbot`; `lane`, a worker under ann, is played by `coder`.
    struct RootHouse {
        d: std::sync::Arc<crate::kj::KjDispatcher>,
        ann: PrincipalId,
        rootbot: PrincipalId,
        coder: PrincipalId,
        root: kaijutsu_types::ContextId,
        console: kaijutsu_types::ContextId,
        lane: kaijutsu_types::ContextId,
    }

    async fn root_house() -> RootHouse {
        root_house_with_dispatcher(test_dispatcher().await)
    }

    fn root_house_with_dispatcher(d: crate::kj::KjDispatcher) -> RootHouse {
        let d = std::sync::Arc::new(d);
        d.set_self_arc();
        let [ann, rootbot, coder] = std::array::from_fn(|_| PrincipalId::new());
        let root = register_context(&d, Some("ann"), None, ann);
        let console = register_context(&d, Some("console"), Some(root), ann);
        let lane = register_context(&d, Some("lane"), Some(root), ann);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name, root) in [(ann, "house-ann", true), (rootbot, "house-rootbot", false), (coder, "house-coder", false)] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some(if root { "person" } else { "kohai" }.into()),
                    created_at: 1,
                    root,
                    ..character_row(principal_id, s(name))
                }).unwrap();
            }
            for model in [rootbot, coder] {
                db.seed_test_slot_entries(model, &[("distill", "mock", "mock-model")]).unwrap();
            }
            for (context, performer, reviewer) in [(root, ann, None), (console, rootbot, Some(ann)), (lane, coder, Some(ann))] {
                db.assign_test_review(context, Some(performer), reviewer).unwrap();
            }
            // The console is the one ann's sheet points at.
            db.set_character_root_ctx(ann, Some(root)).unwrap();
            db.set_character_console_ctx(ann, Some(console)).unwrap();
        }
        for context in [root, console, lane] {
            d.block_store().create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        }
        RootHouse { d, ann, rootbot, coder, root, console, lane }
    }

    fn seat(context: kaijutsu_types::ContextId, actor: PrincipalId) -> crate::kj::KjCaller {
        { let base = caller_with_context(context); crate::kj::KjCaller { inv: crate::invocation::Invocation { actor_id: actor, ..base.inv.clone() }, ..base } }
    }

    /// [`seat`] on a connection whose key is a verified `user` key: the person's own.
    fn human_seat(d: &crate::kj::KjDispatcher, context: kaijutsu_types::ContextId, actor: PrincipalId) -> crate::kj::KjCaller {
        let mut caller = seat(context, actor);
        caller.inv.principal_id = actor;
        d.kernel().register_session_user_key(caller.inv.session_id, std::sync::Arc::new(|| true));
        caller
    }

    #[tokio::test]
    async fn human_only_refuses_model_push_ping_and_drive_before_any_write() {
        let h = root_house().await;
        perform_with_rc_dir(&h.d, h.lane, "private");
        install_rc_script_file(&h.d, "/config/rc/private/rc.toml", "[input]\nhuman_only = true\n").await;
        let tail = insert_text_block(&h.d, h.lane, "seed");
        let mut turns = h.d.kernel().turn_flows().subscribe("turn.requested");
        let mut model = human_seat(&h.d, h.console, h.ann);
        model.inv.actor_id = h.rootbot; // A model may run on the person's request.
        let mut bridge = seat(h.root, h.ann);
        bridge.inv.principal_id = h.ann;
        let mut turn = human_seat(&h.d, h.root, h.ann);
        turn.inv.turn = Some(kaijutsu_types::TurnId::new());
        let mut lifecycle = human_seat(&h.d, h.root, h.ann);
        lifecycle.inv.rc_depth = 1;
        let mut unexpected = Vec::new();
        for caller in [&model, &bridge, &turn, &lifecycle] {
            for cmd in [
                &["drift", "push", "lane", "change"][..], &["drift", "push", "--stage", "lane", "later"],
                &["drift", "push", "--summarize", "lane"], &["drift", "notify", "lane", "notice"],
                &["drift", "merge", "lane"], &["ping", "lane"], &["drive", "lane", "--prompt", "change"],
                &["drive", "lane", "--if-idle"],
            ] {
                let r = h.d.dispatch(&argv(cmd), caller).await;
                if r.is_ok() || !r.message().contains("human_only") {
                    unexpected.push(format!("{cmd:?}: {r:?}"));
                }
            }
        }
        assert!(unexpected.is_empty(), "{unexpected:#?}");
        assert_eq!(h.d.block_store().last_block_id(h.lane), Some(tail));
        assert!(turns.try_recv().is_none());
        assert!(h.d.drift_router().read().queue().is_empty());
    }

    #[tokio::test]
    async fn human_only_allows_the_person_with_the_normal_sender_grants() {
        for cmd in [
            &["drift", "push", "lane", "from person"][..], &["ping", "lane"], &["drive", "lane", "--prompt", "from person"],
        ] {
            let h = root_house().await;
            perform_with_rc_dir(&h.d, h.lane, "private");
            install_rc_script_file(&h.d, "/config/rc/private/rc.toml", "[input]\nhuman_only = true\n").await;
            let tail = insert_text_block(&h.d, h.lane, "seed");
            let mut turns = h.d.kernel().turn_flows().subscribe("turn.requested");
            let r = h.d.dispatch(&argv(cmd), &human_seat(&h.d, h.root, h.ann)).await;
            assert!(r.is_ok(), "{cmd:?}: {r:?}");
            assert_ne!(h.d.block_store().last_block_id(h.lane), Some(tail), "{cmd:?}");
            assert_eq!(turns.try_recv().is_some(), cmd[0] != "drift", "{cmd:?}");
        }
    }

    #[tokio::test]
    async fn human_only_rechecks_the_stager_not_just_the_person_flushing() {
        let h = root_house().await;
        perform_with_rc_dir(&h.d, h.lane, "private");
        let path = "/config/rc/private/rc.toml";
        install_rc_script_file(&h.d, path, "[input]\nhuman_only = false\n").await;
        let r = h.d.dispatch(&argv(&["drift", "push", "--stage", "lane", "later"]), &seat(h.console, h.rootbot)).await;
        assert!(r.is_ok(), "{r:?}");
        install_rc_script_file(&h.d, path, "[input]\nhuman_only = true\n").await;
        let flushed = h.d.dispatch(&argv(&["drift", "flush"]), &human_seat(&h.d, h.console, h.ann)).await;
        assert!(flushed.message().contains("1 requeued"), "{flushed:?}");
        assert!(h.d.block_store().last_block_id(h.lane).is_none());
        install_rc_script_file(&h.d, path, "[input]\nhuman_only = 'yes'\n").await;
        let r = h.d.dispatch(&argv(&["ping", "lane"]), &seat(h.console, h.rootbot)).await;
        assert!(!r.is_ok() && r.message().contains(path), "{r:?}");
    }

    fn drift_in(d: &crate::kj::KjDispatcher, context: kaijutsu_types::ContextId) -> kaijutsu_types::BlockSnapshot {
        d.block_store().block_snapshots(context).unwrap().into_iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift).expect("drift block")
    }

    fn drift_ask(d: &crate::kj::KjDispatcher) -> approval_ledger::types::ApprovalRow {
        let db = d.kernel_db().lock();
        let mut asks = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
        assert_eq!(asks.len(), 1, "one ask holds the drift: {asks:?}");
        asks.remove(0)
    }

    async fn settled(d: &crate::kj::KjDispatcher, context: kaijutsu_types::ContextId) -> kaijutsu_types::BlockSnapshot {
        for _ in 0..300 {
            let block = drift_in(d, context);
            if !block.is_held_drift() { return block; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the approval worker never settled the held drift");
    }

    /// A push into the console lands held: pending, excluded, not
    /// offered to the console's running turn, and an ask with origin
    /// `Drift` waits for the console's reviewer, the human, not the model.
    #[tokio::test]
    async fn a_push_into_the_root_console_waits_for_its_human() {
        let h = root_house().await;
        let turns = h.d.kernel().turns();
        let lease = turns.begin(h.console);
        turns.open_ingress(h.console, lease.id(), lease.interrupt());

        let result = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("please archive lane-b")], &seat(h.lane, h.coder)).await;
        assert!(result.is_ok(), "push failed: {}", result.message());
        assert!(result.message().contains("held"), "the sender learns it is held: {}", result.message());

        let drift = drift_in(&h.d, h.console);
        assert!(drift.is_held_drift() && drift.excluded, "{drift:?}");
        assert!(turns.close_ingress(h.console, lease.id()).is_empty(), "a held drift is not offered");
        let ask = drift_ask(&h.d);
        assert_eq!(ask.origin, approval_ledger::types::Origin::Drift);
        assert_eq!(ask.context_id, h.console.as_bytes().to_vec());
        assert_eq!(ask.actor_id.as_deref(), Some(h.coder.as_bytes().as_slice()));
        assert_eq!(ask.reviewer_id.as_deref(), Some(h.ann.as_bytes().as_slice()));
        assert!(ask.description.contains("lane") && ask.description.contains("please archive lane-b"), "{}", ask.description);
        assert_eq!(h.d.kernel_db().lock().approval_drift_block(&ask.request_id).unwrap(), Some(drift.id));
    }

    /// A notification into the console now holds like any other drift; a
    /// push into any other context is still not held.
    #[tokio::test]
    async fn notification_into_console_holds_and_non_console_drift_does_not() {
        let h = root_house().await;
        let outcome = h.d.deliver_drift(h.lane, h.console, "a resource changed", None, kaijutsu_types::DriftKind::Notification,
            "notification".into(), h.coder, &seat(h.lane, h.coder)).await.unwrap();
        assert!(matches!(outcome, super::DriftDeliveryOutcome::Complete(Some(_))),
            "notification into a console must be held");
        let drift = drift_in(&h.d, h.console);
        assert!(drift.is_held_drift() && drift.excluded, "{drift:?}");

        let result = h.d.dispatch(&[s("drift"), s("push"), s("lane"), s("for the lane")], &seat(h.console, h.rootbot)).await;
        assert!(result.is_ok(), "push failed: {}", result.message());
        let drift = drift_in(&h.d, h.lane);
        assert!(!drift.is_held_drift() && !drift.excluded, "{drift:?}");
        assert_eq!(approval_ledger::ask::list_pending(h.d.kernel_db().lock().conn_for_ledger()).unwrap().len(), 1,
            "only the console notification is held");
    }

    /// The human's allow releases the drift: `Done`, included, and offered
    /// to the console's running turn. A deny dismisses one: `Done`, still
    /// excluded, not offered. Both answers are spent.
    #[tokio::test]
    async fn an_allow_releases_a_held_drift_and_a_deny_dismisses_it() {
        for (verb, released) in [("allow", true), ("deny", false)] {
            let h = root_house().await;
            h.d.kernel().start_approval_delivery().unwrap();
            let turns = h.d.kernel().turns();
            let lease = turns.begin(h.console);
            turns.open_ingress(h.console, lease.id(), lease.interrupt());
            let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s(verb)], &seat(h.lane, h.coder)).await;
            assert!(pushed.is_ok(), "{}", pushed.message());
            let ask = drift_ask(&h.d);
            let answered = h.d.dispatch(&[s("ledger"), s(verb), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
            assert!(answered.is_ok(), "ann may {verb}: {}", answered.message());

            settled(&h.d, h.console).await;
            // The block settles first; the offer and the spent answer follow in
            // the same delivery pass.
            crate::runtime::approval_resume::await_delivery_pass(h.d.kernel()).await;
            let drift = drift_in(&h.d, h.console);
            assert_eq!(drift.status, kaijutsu_types::Status::Done);
            assert_eq!(drift.excluded, !released, "{verb}: {drift:?}");
            let offered = turns.close_ingress(h.console, lease.id());
            assert_eq!(offered.iter().any(|input| input.block == drift.id), released, "{verb}: {offered:?}");
            assert!(approval_ledger::ask::redeemed_at(h.d.kernel_db().lock().conn_for_ledger(), &ask.request_id).unwrap().is_some(),
                "{verb}: the answer is spent");
        }
    }

    /// The person's principal on a session with no verified user key (another
    /// key of hers, a model's turn, an rc script) neither releases nor dismisses
    /// a held drift, by `kj ledger` or by the shared `decide_ask`. The refusal reads
    /// as an ask that is not there, and the drift stays held. A ask of another
    /// origin ignores the fact.
    #[tokio::test]
    async fn a_session_without_a_user_key_cannot_answer_a_held_drift() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("hold me")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        for verb in ["allow", "deny"] {
            let refused = h.d.dispatch(&[s("ledger"), s(verb), ask.request_id.clone()], &seat(h.console, h.ann)).await;
            assert!(!refused.is_ok() && refused.message().contains("no such ask"), "{verb}: {}", refused.message());
        }
        let shared = crate::kj::ledger::decide_ask(h.d.kernel(), h.ann, Some(h.console), &ask.request_id,
            kaijutsu_types::AskVerdict::Allow, None, false);
        assert!(matches!(&shared, Err(failure) if failure.kind == kaijutsu_types::AskAnswerFailureKind::NotFound), "{shared:?}");
        assert_eq!(drift_ask(&h.d).request_id, ask.request_id, "the ask is still open");
        assert!(drift_in(&h.d, h.console).is_held_drift());
        // The same person with the key answers it.
        let answered = h.d.dispatch(&[s("ledger"), s("deny"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(answered.is_ok(), "{}", answered.message());
    }

    /// A loadout is spent by the context's performer, or by the person who owns
    /// it on her verified user key. A caller that only names the context holds
    /// neither, however much the context's loadout holds.
    #[tokio::test]
    async fn only_a_contexts_performer_or_verified_owner_spends_its_loadout() {
        use crate::mcp::{Capability, ContextToolBinding};
        let h = root_house().await;
        let mut loadout = ContextToolBinding::new();
        loadout.grant(Capability::Operator);
        h.d.kernel_db().lock().upsert_context_binding(h.lane, &loadout).unwrap();
        let stranger = PrincipalId::new();
        let spend = |who: &crate::kj::KjCaller| h.d.require_cap(who, Capability::Operator, "test").is_ok();

        assert!(spend(&seat(h.lane, h.coder)), "the performer spends its own loadout");
        assert!(!spend(&seat(h.lane, stranger)), "a stranger naming the context spends nothing");
        assert!(!spend(&seat(h.lane, h.rootbot)), "another character naming it spends nothing");
        let mut keyless = seat(h.lane, h.ann);
        keyless.inv.principal_id = h.ann;
        assert!(!spend(&keyless), "the owner without a verified user key spends nothing");
        assert!(spend(&human_seat(&h.d, h.lane, h.ann)), "the owner on her user key spends it");
        let mut elsewhere = human_seat(&h.d, h.lane, stranger);
        elsewhere.inv.principal_id = stranger;
        assert!(!spend(&elsewhere), "a user key of someone who does not own it spends nothing");
        // The named context must exist.
        assert!(!spend(&seat(kaijutsu_types::ContextId::new(), h.coder)));
    }

    /// Naming a context that holds `operator` lends it to no one: `kj context archive`
    /// run by a stranger from there archives nothing, and `kj interrupt .` is no
    /// shortcut for a caller who does not play the context.
    #[tokio::test]
    async fn naming_a_context_lends_neither_its_loadout_nor_its_seat() {
        use crate::mcp::{Capability, ContextToolBinding};
        let h = root_house().await;
        let mut loadout = ContextToolBinding::new();
        loadout.grant(Capability::Operator);
        loadout.grant(Capability::Drive);
        h.d.kernel_db().lock().upsert_context_binding(h.lane, &loadout).unwrap();
        let victim = register_context(&h.d, Some("victim"), Some(h.lane), h.coder);
        let stranger = PrincipalId::new();

        let archive = [s("context"), s("archive"), victim.to_hex(), s("--confirm")];
        let lent = h.d.dispatch(&archive, &seat(h.lane, stranger)).await;
        assert!(!lent.is_ok(), "a stranger archived a context with a borrowed operator: {}", lent.message());
        assert!(!h.d.kernel_db().lock().get_context(victim).unwrap().unwrap().is_archived());

        for verb in ["interrupt", "drive"] {
            let named = h.d.dispatch(&[s(verb), s(".")], &seat(h.lane, stranger)).await;
            // The verb gate refuses first (`verb_restrictions`); the handler's own scope check is behind it.
            assert!(!named.is_ok() && (named.message().contains("not one this caller performs") || named.message().contains("not part of this context's work")), "{verb}: {}", named.message());
        }
        // The performer still drives its own seat, and the owner on her key may too.
        let own = h.d.require_drive_scope(&seat(h.lane, h.coder), h.lane, "drive");
        assert!(own.is_ok(), "the performer drives itself");
        let owner = h.d.require_drive_scope(&human_seat(&h.d, h.lane, h.ann), h.lane, "drive");
        assert!(owner.is_ok(), "the owner on her user key drives it");
        let mut keyless = seat(h.lane, h.ann);
        keyless.inv.principal_id = h.ann;
        let keyless = h.d.require_drive_scope(&keyless, h.lane, "interrupt");
        assert!(keyless.is_err(), "the owner's principal without the user key drives nothing");
    }

    /// An answer given while no worker runs (a restart between the answer
    /// and its settling) is settled when the worker starts: a held drift
    /// has no caller to retry, so the backlog does not skip it.
    #[tokio::test]
    async fn an_answer_from_before_a_restart_still_releases_its_drift() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("early")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let answered = h.d.dispatch(&[s("ledger"), s("allow"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(answered.is_ok(), "{}", answered.message());
        assert!(drift_in(&h.d, h.console).is_held_drift(), "nothing settles it without the worker");
        h.d.kernel().start_approval_delivery().unwrap();
        let drift = settled(&h.d, h.console).await;
        assert!(!drift.excluded, "{drift:?}");
    }

    /// Only the console's reviewer answers. The console's own model is refused, and
    /// so is the sender; the drift stays held. A standing rule is refused
    /// loudly, and the ask stays open.
    #[tokio::test]
    async fn only_the_human_answers_a_drift_and_never_with_a_rule() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("hello")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        for (who, context) in [(h.rootbot, h.console), (h.coder, h.lane)] {
            let refused = h.d.dispatch(&[s("ledger"), s("allow"), ask.request_id.clone()], &seat(context, who)).await;
            assert!(!refused.is_ok(), "only the human answers: {}", refused.message());
        }
        let remembered = h.d.dispatch(&[s("ledger"), s("allow"), ask.request_id.clone(), s("--remember"), s("always")],
            &human_seat(&h.d, h.console, h.ann)).await;
        assert!(!remembered.is_ok() && remembered.message().contains("--remember"), "{}", remembered.message());
        assert_eq!(drift_ask(&h.d).request_id, ask.request_id, "the ask is still open");
        assert!(drift_in(&h.d, h.console).is_held_drift());

        let shown = h.d.dispatch(&[s("ledger"), s("show"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        // kj is keyless for held bodies (ReadAs::Other), so even the owner's kj ask view withholds the body.
        assert!(shown.is_ok() && shown.message().contains("drift:      held") && !shown.message().contains("hello"),
            "{}", shown.message());
    }

    /// A fresh kernel over the same database, as a cold start builds one:
    /// nothing is resident in its block store.
    async fn restarted(d: &crate::kj::KjDispatcher, dir: &std::path::Path) -> std::sync::Arc<crate::Kernel> {
        let db = d.kernel_db().clone();
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let blocks = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
        std::sync::Arc::new(crate::Kernel::new("drift-restarted", dir, blocks, db).await)
    }

    async fn settled_in(kernel: &crate::Kernel, context: kaijutsu_types::ContextId, block: kaijutsu_types::BlockId) -> kaijutsu_types::BlockSnapshot {
        for _ in 0..300 {
            if kernel.blocks().contains(context)
                && let Some(snapshot) = kernel.blocks().get_block_snapshot(context, &block).unwrap()
                && !snapshot.is_held_drift()
            {
                return snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the restarted kernel never settled the held drift");
    }

    /// A pending drift ask survives a cold start, which retires every other
    /// unresolved ask. The restarted kernel has not loaded the console, and its
    /// approval worker still releases the drift when the human allows it.
    #[tokio::test]
    async fn a_held_drift_survives_a_restart_and_its_allow_still_releases_it() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("across a restart")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let block = drift_in(&h.d, h.console).id;

        let dir = tempfile::tempdir().unwrap();
        let kernel = restarted(&h.d, dir.path()).await;
        assert_eq!(kernel.kernel_db().lock().abandon_unresolved_asks_on_restart("restart").unwrap(), 0,
            "a drift ask is not retired by a restart");
        assert_eq!(reconcile_root_held_drifts(&kernel).unwrap(), 0, "its drift still has a live ask");
        assert!(!kernel.blocks().contains(h.console) || kernel.blocks().get_block_snapshot(h.console, &block).unwrap().unwrap().is_held_drift());

        crate::kj::ledger::decide_ask(&kernel, h.ann, Some(h.console), &ask.request_id, kaijutsu_types::AskVerdict::Allow, None, true)
            .expect("ann releases it after the restart");
        // Unload the console again: the worker must load it itself.
        let fresh = restarted(&h.d, dir.path()).await;
        fresh.start_approval_delivery().unwrap();
        let drift = settled_in(&fresh, h.console, block).await;
        assert!(!drift.excluded, "{drift:?}");
    }

    /// Whether anyone but the console's owner may read `block`'s body in `kernel`.
    fn strangers_read(kernel: &crate::Kernel, console: kaijutsu_types::ContextId, block: &kaijutsu_types::BlockId) -> Vec<&'static str> {
        use crate::runtime::console_assist::{OwnerUserKey, ReadAs};
        let snapshot = kernel.blocks().get_block_snapshot(console, block).unwrap().expect("the block");
        let readers: [(&'static str, ReadAs); 4] = [
            ("another person's user key", ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(PrincipalId::new()))),
            ("the assist", ReadAs::KernelAssist(console)),
            ("a delegated guardian", ReadAs::DelegatedGuardian),
            ("anyone else", ReadAs::Other),
        ];
        readers.iter().filter(|(_, as_)| kernel.may_read_held(console, &snapshot, as_)).map(|(who, _)| *who).collect()
    }

    /// The answer is in the ledger and the kernel restarts before settling it.
    /// The new kernel has loaded nothing and its worker has not run: the body
    /// is private to every non-owner, and the generic readers see nothing.
    /// Once the worker settles it, the body has ordinary visibility, and a
    /// second settlement or a reconciliation changes nothing. Falsified by
    /// `is_held_private` trusting an `allowed` ask over the block's `Pending`
    /// status.
    #[tokio::test]
    async fn a_restarted_kernel_keeps_an_allowed_drift_private_until_it_settles_it_once() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("answered before the stop")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let block = drift_in(&h.d, h.console).id;
        let answered = h.d.dispatch(&[s("ledger"), s("allow"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(answered.is_ok(), "{}", answered.message());
        assert!(h.d.kernel_db().lock().drift_block_released(&block).unwrap(), "the ledger says released");

        let dir = tempfile::tempdir().unwrap();
        let kernel = restarted(&h.d, dir.path()).await;
        kernel.blocks().load_one_from_db(h.console).unwrap();
        assert_eq!(reconcile_root_held_drifts(&kernel).unwrap(), 0, "an answered, unsettled drift is left for its answer");
        assert!(kernel.blocks().get_block_snapshot(h.console, &block).unwrap().unwrap().is_held_drift());
        assert!(kernel.blocks().is_held_private_block(h.console, &block), "allowed in the ledger is not released");
        assert_eq!(strangers_read(&kernel, h.console, &block), Vec::<&str>::new());
        assert!(kernel.blocks().block_snapshots_without_held(h.console).unwrap().iter().all(|b| b.id != block));
        assert!(kernel.blocks().non_draft_snapshots(h.console).unwrap().iter().all(|b| b.id != block));

        kernel.start_approval_delivery().unwrap();
        let drift = settled_in(&kernel, h.console, block).await;
        assert!(!drift.excluded && drift.status == kaijutsu_types::Status::Done, "{drift:?}");
        assert!(!kernel.blocks().is_held_private_block(h.console, &block), "settled, so ordinary");
        assert_eq!(strangers_read(&kernel, h.console, &block).len(), 4, "ordinary reads are not gated");
        let version = kernel.blocks().version(h.console).unwrap();
        let count = kernel.blocks().block_snapshots(h.console).unwrap().len();

        settle_drift_answer(&kernel, &ask.request_id, true).unwrap();
        assert_eq!(reconcile_root_held_drifts(&kernel).unwrap(), 0);
        assert!(kernel.blocks().settle_held_drift(h.console, &block, true).is_err(), "a settled drift is not settled again");
        // A whole delivery pass later, the worker has had its chance to settle again.
        crate::runtime::approval_resume::await_delivery_pass(&kernel).await;
        assert_eq!(kernel.blocks().version(h.console).unwrap(), version, "a second settlement published a change");
        assert_eq!(kernel.blocks().block_snapshots(h.console).unwrap().len(), count, "a block was duplicated");
        assert!(!kernel.blocks().is_held_private_block(h.console, &block));
    }

    /// A denied answer the kernel restarts before settling: private before,
    /// dismissed (not released) by the new worker, and private after.
    #[tokio::test]
    async fn a_restarted_kernel_dismisses_a_denied_drift_and_releases_nothing() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("denied before the stop")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let block = drift_in(&h.d, h.console).id;
        let answered = h.d.dispatch(&[s("ledger"), s("deny"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(answered.is_ok(), "{}", answered.message());

        let dir = tempfile::tempdir().unwrap();
        let kernel = restarted(&h.d, dir.path()).await;
        kernel.blocks().load_one_from_db(h.console).unwrap();
        assert!(kernel.blocks().is_held_private_block(h.console, &block));
        assert_eq!(strangers_read(&kernel, h.console, &block), Vec::<&str>::new());

        kernel.start_approval_delivery().unwrap();
        let drift = settled_in(&kernel, h.console, block).await;
        assert!(drift.excluded && drift.status == kaijutsu_types::Status::Done, "dismissed, kept: {drift:?}");
        assert!(kernel.blocks().is_held_private_block(h.console, &block), "a dismissal stays private");
        assert_eq!(strangers_read(&kernel, h.console, &block), Vec::<&str>::new());
        assert!(!kernel.kernel_db().lock().drift_block_released(&block).unwrap());
        assert!(kernel.blocks().block_snapshots_without_held(h.console).unwrap().iter().all(|b| b.id != block));
    }

    /// Settlement runs from many places at once (the worker's scan, a retry,
    /// the reconciliation): several threads settle the same allowed answer
    /// while a reader watches the block. The drift is released once, exactly
    /// one block carries it, a second settlement and a reconciliation change
    /// nothing, and the reader never sees it private again after it was not.
    /// Falsified by `settle_held_drift` accepting a block that is not held.
    #[tokio::test]
    async fn concurrent_and_repeated_settlements_release_a_drift_once() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("settled by many")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let block = drift_in(&h.d, h.console).id;
        let answered = h.d.dispatch(&[s("ledger"), s("allow"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(answered.is_ok(), "{}", answered.message());
        let before = h.d.block_store().block_snapshots(h.console).unwrap().len();

        let done = std::sync::Arc::new(AtomicBool::new(false));
        let kernel = h.d.kernel().clone();
        let watcher = {
            let (kernel, done) = (kernel.clone(), done.clone());
            let console = h.console;
            std::thread::spawn(move || {
                let mut seen = vec![];
                while !done.load(Ordering::SeqCst) {
                    let private = kernel.blocks().is_held_private_block(console, &block);
                    if seen.last() != Some(&private) { seen.push(private); }
                }
                let private = kernel.blocks().is_held_private_block(console, &block);
                if seen.last() != Some(&private) { seen.push(private); }
                seen
            })
        };
        let settlers: Vec<_> = (0..6).map(|_| {
            let (kernel, request) = (kernel.clone(), ask.request_id.clone());
            std::thread::spawn(move || settle_drift_answer(&kernel, &request, true))
        }).collect();
        let results: Vec<_> = settlers.into_iter().map(|t| t.join().unwrap()).collect();
        done.store(true, Ordering::SeqCst);
        let seen = watcher.join().unwrap();
        assert!(results.iter().any(Result::is_ok), "one settlement wins: {results:?}");
        assert!(seen == [true, false] || seen == [false], "the drift never turned private again after its release: {seen:?}");

        let drift = h.d.block_store().get_block_snapshot(h.console, &block).unwrap().unwrap();
        assert!(!drift.excluded && drift.status == kaijutsu_types::Status::Done, "{drift:?}");
        let version = h.d.block_store().version(h.console).unwrap();
        settle_drift_answer(&kernel, &ask.request_id, true).unwrap();
        assert_eq!(reconcile_root_held_drifts(&kernel).unwrap(), 0);
        assert!(h.d.block_store().settle_held_drift(h.console, &block, true).is_err());
        assert_eq!(h.d.block_store().version(h.console).unwrap(), version, "a repeat published a change");
        assert_eq!(h.d.block_store().block_snapshots(h.console).unwrap().len(), before, "a block was duplicated");
        assert_eq!(h.d.block_store().block_snapshots(h.console).unwrap().iter().filter(|b| b.id == block).count(), 1);
    }

    /// A held drift with no ask (the kernel stopped between the block's
    /// insert and its ask), or whose ask closed unanswered, is dismissed at
    /// start; one with an open ask is left held.
    #[tokio::test]
    async fn a_held_drift_with_no_live_ask_is_dismissed_at_start() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("kept")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let kept = drift_in(&h.d, h.console).id;
        let orphan = h.d.block_store().insert_held_drift_block_as(h.console, None, "orphan", h.lane, None,
            DriftKind::Push, h.coder).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let kernel = restarted(&h.d, dir.path()).await;
        assert_eq!(reconcile_root_held_drifts(&kernel).unwrap(), 1);
        let orphan = kernel.blocks().get_block_snapshot(h.console, &orphan).unwrap().unwrap();
        assert!(!orphan.is_held_drift() && orphan.excluded, "dismissed and kept: {orphan:?}");
        assert!(kernel.blocks().get_block_snapshot(h.console, &kept).unwrap().unwrap().is_held_drift());

        let ask = drift_ask(&h.d);
        let allowed = h.d.dispatch(&[s("ledger"), s("allow"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(allowed.is_ok(), "{}", allowed.message());
        settle_drift_answer(&kernel, &ask.request_id, true).unwrap();
        kernel.blocks().set_excluded(h.console, &kept, true).unwrap();
        assert!(kernel.kernel_db().lock().archive_context(h.console).unwrap());
        assert!(!kernel.kernel_db().lock().context_facts(h.console).unwrap().is_console);

        let fresh = restarted(&h.d, dir.path()).await;
        fresh.blocks().load_one_from_db(h.console).unwrap();
        assert!(strangers_read(&fresh, h.console, &orphan.id).is_empty(), "the archived dismissal leaked");
        let visible = fresh.blocks().block_snapshots_without_held(h.console).unwrap();
        assert!(!visible.iter().any(|b| b.id == orphan.id));
        assert!(visible.iter().any(|b| b.id == kept && b.excluded), "the curated release must stay ordinary");
    }

    #[tokio::test]
    async fn a_failed_drift_ask_leaves_a_private_dismissal_after_console_removal() {
        let h = root_house().await;
        h.d.kernel_db().lock().conn_for_test_mut().execute_batch(
            "CREATE TEMP TRIGGER refuse_drift_ask BEFORE INSERT ON approval_drift_blocks
             BEGIN SELECT RAISE(ABORT, 'fixture refused the drift ask'); END;",
        ).unwrap();
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("unreviewed body")], &seat(h.lane, h.coder)).await;
        assert!(!pushed.is_ok() && pushed.message().contains("fixture refused the drift ask"), "{}", pushed.message());
        let drift = drift_in(&h.d, h.console);
        assert!(drift.status == kaijutsu_types::Status::Done && drift.excluded, "{drift:?}");
        assert!(h.d.kernel_db().lock().approval_for_drift_block(&drift.id).unwrap().is_none());
        assert!(approval_ledger::ask::list_pending(h.d.kernel_db().lock().conn_for_ledger()).unwrap().is_empty());

        let cleared = h.d.dispatch(&[s("character"), s("set"), s("house-ann"), s("--no-console")], &test_caller()).await;
        assert!(cleared.is_ok(), "{}", cleared.message());
        assert!(!h.d.kernel_db().lock().context_facts(h.console).unwrap().is_console);
        let read = h.d.dispatch(&[s("block"), s("read"), drift.id.to_key()], &seat(h.lane, h.coder)).await;
        assert!(!read.message().contains("unreviewed body") && read.message().contains("held"), "{}", read.message());
        assert!(h.d.block_store().set_excluded(h.console, &drift.id, false).is_err(), "dismissal cannot be included");
    }

    /// The console is not archived while it holds a drift: the archived context
    /// would answer nothing, and the drift would stay held with no ask to
    /// release it. Once the drift is answered and settled, it archives.
    #[tokio::test]
    async fn root_is_not_archived_while_it_holds_a_drift() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("hold")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let refused = h.d.kernel_db().lock().archive_context(h.console).unwrap_err();
        assert!(refused.to_string().contains("drift") && refused.to_string().contains("kj ledger"), "{refused}");
        assert!(!h.d.kernel_db().lock().get_context(h.console).unwrap().unwrap().is_archived());

        let denied = h.d.dispatch(&[s("ledger"), s("deny"), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(denied.is_ok(), "{}", denied.message());
        assert!(h.d.kernel_db().lock().archive_context(h.console).is_err(), "an answer the worker has not settled still holds it");
        settle_drift_answer(h.d.kernel(), &ask.request_id, false).unwrap();
        assert!(h.d.kernel_db().lock().archive_context(h.console).unwrap());
    }

    /// Rotating, archiving, or demoting the console past the rim while it holds a
    /// drift is refused before anything runs: no successor is made and no
    /// archive lifecycle starts.
    #[tokio::test]
    async fn root_is_not_rotated_or_archived_by_kj_while_it_holds_a_drift() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("hold")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let before = h.d.kernel_db().lock().list_all_contexts().unwrap().len();
        let mut ann = seat(h.console, h.ann);
        ann.confirmed = true;
        for argv in [vec![s("context"), s("rotate"), s("console")], vec![s("context"), s("archive"), s("console")]] {
            let refused = h.d.dispatch(&argv, &ann).await;
            assert!(!refused.is_ok(), "{argv:?} ran: {}", refused.message());
            assert!(refused.message().contains("kj ledger"), "{argv:?}: {}", refused.message());
        }
        assert_eq!(h.d.kernel_db().lock().list_all_contexts().unwrap().len(), before, "a successor was made");
        assert!(!h.d.kernel_db().lock().get_context(h.console).unwrap().unwrap().is_archived());
    }

    /// A pull and a merge into the console tell their caller the drift is held,
    /// with no preview of its content: a pull runs in the console, so its model
    /// would read the preview before its human does.
    #[tokio::test]
    async fn a_held_pull_or_merge_shows_no_preview() {
        let h = root_house().await;
        let child = register_context_with_model(&h.d, Some("child"), Some(h.console), h.coder, &["distill"]);
        h.d.block_store().create_document(child, crate::DocumentKind::Conversation, None).unwrap();
        for context in [h.lane, child, h.console] {
            h.d.block_store().insert_block(context, None, None, kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text,
                "material", kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain).unwrap();
        }
        mock_distiller(&h.d, "SECRET-SUMMARY").await;
        let pulled = h.d.dispatch(&[s("drift"), s("pull"), s("lane")], &seat(h.console, h.rootbot)).await;
        let merged = h.d.dispatch(&[s("drift"), s("merge")], &seat(child, h.coder)).await;
        for (verb, result) in [("pull", pulled), ("merge", merged)] {
            assert!(result.is_ok(), "{verb}: {}", result.message());
            assert!(result.message().contains("held") && !result.message().contains("SECRET-SUMMARY"),
                "{verb}: {}", result.message());
        }
    }

    /// `kj stage include` cannot release a held drift; the refusal names
    /// the ask that can. The block store refuses it for every caller.
    #[tokio::test]
    async fn stage_include_refuses_a_held_drift() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("stay held")], &seat(h.lane, h.coder)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let ask = drift_ask(&h.d);
        let block = drift_in(&h.d, h.console).id;
        let included = h.d.dispatch(&[s("stage"), s("include"), block.to_key()], &human_seat(&h.d, h.console, h.ann)).await;
        assert!(!included.is_ok() && included.message().contains(&format!("kj ledger allow '{}'", ask.request_id)),
            "{}", included.message());
        assert!(h.d.block_store().set_excluded(h.console, &block, false).is_err());
        assert!(drift_in(&h.d, h.console).is_held_drift() && drift_in(&h.d, h.console).excluded);
    }

    /// A drift into the console is refused, before anything is written, when the console's
    /// reviewer is not a human: a model would decide what the console's model reads.
    #[tokio::test]
    async fn a_drift_into_root_with_no_human_reviewer_is_refused() {
        let h = root_house().await;
        h.d.kernel_db().lock().assign_test_review(h.console, Some(h.rootbot), Some(h.coder)).unwrap();
        let outcome = h.d.deliver_drift(h.lane, h.console, "for a model", None, DriftKind::Push,
            "push".into(), h.coder, &seat(h.lane, h.coder)).await;
        let Err(error) = outcome else { panic!("a drift reviewed by a model must be refused") };
        assert!(error.contains("not a live root character"), "{error}");
        assert!(h.d.block_store().block_snapshots(h.console).unwrap().iter().all(|b| b.kind != kaijutsu_types::BlockKind::Drift));
        assert!(approval_ledger::ask::list_pending(h.d.kernel_db().lock().conn_for_ledger()).unwrap().is_empty());
    }

    /// A console with no performer has no one to answer for it, so
    /// a drift into it is refused with that reason, not by a fallback to the
    /// sender.
    #[tokio::test]
    async fn a_drift_into_a_root_console_with_no_character_is_refused() {
        let h = root_house().await;
        let bare = register_context(&h.d, Some("console-bare"), Some(h.console), h.ann);
        let outcome = h.d.drift_reviewer(bare);
        let error = outcome.expect_err("a console with no character has no reviewer");
        assert!(error.contains("no performer") && error.contains("kj context create"), "names the repair: {error}");
        assert!(!error.contains("validation error"), "not a flattened routing error: {error}");
    }

    /// A drift into a console whose sheet names a person who is no longer a
    /// live root is refused before anything is written, naming both
    /// repairs: re-own it with `kj character set <person> --console`, or
    /// archive it. Falsified by letting the reviewer walk refuse with a
    /// reason that names neither.
    #[tokio::test]
    async fn a_drift_into_a_console_whose_person_retired_names_the_fix() {
        let h = root_house().await;
        {
            let db = h.d.kernel_db().lock();
            db.retire_character(h.ann, 2).unwrap();
            db.set_character_console_ctx(h.ann, Some(h.console)).unwrap();
        }
        let result = h.d.dispatch(&[s("drift"), s("push"), s("console"), s("anyone there?")], &seat(h.lane, h.coder)).await;
        assert!(!result.is_ok(), "the drift is refused: {}", result.message());
        let message = result.message();
        assert!(message.contains("house-ann") && message.contains("retired"), "{message}");
        assert!(message.contains("kj character set '<person>' --console 'console'"), "names the re-own: {message}");
        assert!(message.contains("kj context archive 'console'"), "names the archive: {message}");
        assert!(
            h.d.block_store().block_snapshots(h.console).unwrap().iter().all(|b| b.kind != kaijutsu_types::BlockKind::Drift),
            "a refused drift writes nothing"
        );
    }

    /// Settling refuses a block that is not a held drift.
    #[tokio::test]
    async fn settling_refuses_a_block_that_is_not_held() {
        let h = root_house().await;
        let pushed = h.d.dispatch(&[s("drift"), s("push"), s("lane"), s("plain")], &seat(h.console, h.rootbot)).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let drift = drift_in(&h.d, h.lane);
        let error = h.d.block_store().settle_held_drift(h.lane, &drift.id, true).unwrap_err();
        assert!(error.to_string().contains("not a held drift"), "{error}");
    }

    /// The identity smear, drift half: the drift block is the ONE block in the
    /// target context that legitimately belongs to an outsider, so it must
    /// carry the *sending* principal. Before this it carried
    /// `BlockStore::principal_id()` — the kernel's own identity — so every
    /// drift in the system looked like it came from the same anonymous place
    /// and "who sent me this?" was unanswerable from the block alone.
    #[tokio::test]
    async fn drift_push_block_carries_the_sending_principal() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, owner);
        let dst = register_context(&d, Some("dst"), None, owner);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let sender = performer_caller(&d, src);
        assert_ne!(
            sender.inv.principal_id,
            d.block_store().principal_id(),
            "fixture must differ from the store's own principal or the assertion is vacuous"
        );

        let result = d
            .dispatch(&[s("drift"), s("push"), s("dst"), s("hello from src")], &sender)
            .await;
        assert!(result.is_ok(), "push failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        let drifted = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("drift block landed");
        assert_eq!(
            drifted.id.principal_id, sender.inv.principal_id,
            "drift block must carry the sending principal"
        );
    }

    /// The requester/performer split (`docs/approval-identity.md`, "Three
    /// identities"): a model turn's `kj drift push` is authored by the
    /// performer, never the connection that requested the turn. A caller
    /// built with `with_actor` pins a performer distinct from its
    /// requester; the landed drift block must carry the performer.
    #[tokio::test]
    async fn drift_push_block_carries_the_performer_not_the_requester() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let src = register_context(&d, Some("perf-src"), None, owner);
        let dst = register_context(&d, Some("perf-dst"), None, owner);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let performer = PrincipalId::new();
        let sender = performer_caller_as(&d, src, performer).with_actor(performer, None);
        assert_ne!(
            sender.inv.principal_id, sender.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        let result = d
            .dispatch(
                &[s("drift"), s("push"), s("perf-dst"), s("hello from performer")],
                &sender,
            )
            .await;
        assert!(result.is_ok(), "push failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        let drifted = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("drift block landed");
        assert_eq!(
            drifted.author(),
            performer,
            "drift block must carry the performer, not the requester"
        );
        assert_ne!(
            drifted.author(),
            sender.inv.principal_id,
            "drift block must not be attributed to the requester"
        );
    }

    /// Staging splits the sender from the flusher, and the *sender* is the one
    /// the block belongs to. Contexts are shared (many hands, one trust
    /// boundary), so "whoever ran flush" is a different principal often enough
    /// to matter — and attributing a batch to the flusher would silently
    /// relabel every message in it.
    #[tokio::test]
    async fn flushed_drift_carries_the_stager_not_the_flusher() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, owner);
        let dst = register_context(&d, Some("dst"), None, owner);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        // Two principals sharing one context: one stages, the other flushes.
        let stager = performer_caller(&d, src);
        // The flusher is the control plane, a different principal and actor.
        let flusher = crate::kj::KjCaller { privileged: true, ..caller_with_context(src) };
        assert_ne!(
            stager.inv.principal_id, flusher.inv.principal_id,
            "fixture must use two distinct principals or the assertion is vacuous"
        );

        let staged = d
            .dispatch(
                &[
                    s("drift"),
                    s("push"),
                    s("--stage"),
                    s("dst"),
                    s("batched note"),
                ],
                &stager,
            )
            .await;
        assert!(staged.is_ok(), "stage failed: {}", staged.message());

        let flushed = d.dispatch(&[s("drift"), s("flush")], &flusher).await;
        assert!(flushed.is_ok(), "flush failed: {}", flushed.message());

        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        let drifted = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("flushed drift block landed");
        assert_eq!(
            drifted.id.principal_id, stager.inv.principal_id,
            "flushed drift must carry the principal that STAGED it"
        );
        assert_ne!(
            drifted.id.principal_id, flusher.inv.principal_id,
            "flushed drift must not be relabelled with the flusher"
        );
    }

    /// The requester/performer split reaches staged drift too: `staged_by`
    /// must carry the stager's performer, not its requester, so a flushed
    /// item still lands under the right character.
    #[tokio::test]
    async fn staged_drift_carries_the_stagers_performer_not_its_requester() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let src = register_context(&d, Some("perf-stage-src"), None, owner);
        let dst = register_context(&d, Some("perf-stage-dst"), None, owner);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let performer = PrincipalId::new();
        let stager = performer_caller_as(&d, src, performer).with_actor(performer, None);
        assert_ne!(
            stager.inv.principal_id, stager.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        let staged = d
            .dispatch(
                &[
                    s("drift"),
                    s("push"),
                    s("--stage"),
                    s("perf-stage-dst"),
                    s("batched note"),
                ],
                &stager,
            )
            .await;
        assert!(staged.is_ok(), "stage failed: {}", staged.message());

        let flushed = d.dispatch(&[s("drift"), s("flush")], &stager).await;
        assert!(flushed.is_ok(), "flush failed: {}", flushed.message());

        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        let drifted = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("flushed drift block landed");
        assert_eq!(
            drifted.author(),
            performer,
            "flushed drift must carry the stager's performer"
        );
        assert_ne!(
            drifted.author(),
            stager.inv.principal_id,
            "flushed drift must not be attributed to the requester"
        );
    }

    /// `--stage` keeps the old batching behaviour: nothing reaches the
    /// target until `flush`. Staging is still worth having (it is what
    /// makes `cancel` possible and lets a sender batch); it just is not the
    /// default any more.
    #[tokio::test]
    async fn drift_push_stage_defers_delivery() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, src);
        let result = d
            .dispatch(
                &[s("drift"), s("push"), s("--stage"), s("dst"), s("later")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "push --stage failed: {}", result.message());
        assert!(
            result.message().contains("staged drift #1"),
            "msg: {}",
            result.message()
        );

        // Nothing delivered yet.
        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        assert!(
            !blocks
                .iter()
                .any(|b| b.kind == kaijutsu_types::BlockKind::Drift),
            "staged drift must not be delivered before flush"
        );

        // It is sitting in the queue, and flush delivers it.
        let queue = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert!(queue.message().contains("later"), "queue: {}", queue.message());
        let flush = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(flush.is_ok(), "flush: {}", flush.message());
        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        assert!(blocks
            .iter()
            .any(|b| b.kind == kaijutsu_types::BlockKind::Drift));
    }

    /// An immediate push whose delivery fails must not lose the content and
    /// must not pretend it worked. It falls back to the staging queue — the
    /// machinery that already knows how to retry and dead-letter — and says
    /// so loudly via `KjResult::Err`. Loud fallback, not silent.
    #[tokio::test]
    async fn drift_push_delivery_failure_stages_loudly() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("sender"), None, principal);
        // No document on the target — insertion cannot succeed.
        let _dst = register_context(&d, Some("nodoc"), None, principal);

        let c = performer_caller(&d, src);
        // Reject the target acceptance so the delivery-failure staging path runs.
        d.block_store().arm_accept_fault(1);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("nodoc"), s("precious")], &c)
            .await;
        assert!(
            !result.is_ok(),
            "a failed delivery must not report success: {}",
            result.message()
        );
        assert!(
            result.message().contains("staged"),
            "error must say the content was staged: {}",
            result.message()
        );

        // Content preserved, recoverable by flush.
        let queue = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert!(
            queue.message().contains("precious"),
            "content must survive a failed push: {}",
            queue.message()
        );
    }

    /// The delivery-failure fallback stages content too
    /// (`stage_after_failure`), and its `staged_by` must be the performer,
    /// not the requester — the same rule as every other drift send site.
    /// Once the target gains a document, `flush` delivers and the block
    /// must carry the performer.
    #[tokio::test]
    async fn drift_push_delivery_failure_stages_with_the_performer() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let src = register_context(&d, Some("perf-fail-src"), None, owner);
        // No document on the target yet — insertion cannot succeed, so this
        // exercises the delivery-failure staging fallback, not the plain
        // `--stage` path.
        let dst = register_context(&d, Some("perf-fail-dst"), None, owner);

        let performer = PrincipalId::new();
        let c = performer_caller_as(&d, src, performer).with_actor(performer, None);
        assert_ne!(
            c.inv.principal_id, c.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        // Reject the target acceptance so the delivery-failure staging path runs.
        d.block_store().arm_accept_fault(1);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("perf-fail-dst"), s("precious")], &c)
            .await;
        assert!(
            !result.is_ok(),
            "a failed delivery must not report success: {}",
            result.message()
        );
        assert!(
            result.message().contains("staged"),
            "error must say the content was staged: {}",
            result.message()
        );

        let flushed = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(flushed.is_ok(), "flush failed: {}", flushed.message());

        let blocks = d.block_store().block_snapshots(dst).expect("snapshots");
        let drifted = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("flushed drift block landed");
        assert_eq!(
            drifted.author(),
            performer,
            "delivery-failure staging must carry the performer"
        );
        assert_ne!(drifted.author(), c.inv.principal_id);
    }

    /// `push` must accept the same address grammar as `pull`/`merge`/
    /// `history` — including the structural `.parent` chain. Before this,
    /// `merge .parent` worked and `push .parent` did not, because push
    /// resolved through the in-memory router while everything else went
    /// through `refs::resolve_context_arg`. Structural refs also dodge label
    /// collisions entirely, which matters while the `cc-*` namespace is
    /// crowded (see `docs/contexts.md` gap #5).
    #[tokio::test]
    async fn drift_push_accepts_parent_ref() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let child = register_context(&d, Some("child"), Some(parent), principal);
        d.block_store()
            .create_document(parent, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, child);
        let result = d
            .dispatch(&[s("drift"), s("push"), s(".parent"), s("upward")], &c)
            .await;
        assert!(result.is_ok(), "push .parent failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(parent).expect("snapshots");
        assert!(
            blocks
                .iter()
                .any(|b| b.kind == kaijutsu_types::BlockKind::Drift
                    && b.content.contains("upward")),
            "drift should have landed in the parent context"
        );
    }

    /// `.` resolves to the caller's own context on `push` too. Pushing to
    /// yourself is odd but legal, and the point here is that the grammar is
    /// shared — `.` must not be read as a label.
    #[tokio::test]
    async fn drift_push_accepts_current_ref() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let me = register_context(&d, Some("me"), None, principal);
        d.block_store()
            .create_document(me, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, me);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("."), s("note to self")], &c)
            .await;
        assert!(result.is_ok(), "push . failed: {}", result.message());
        let blocks = d.block_store().block_snapshots(me).expect("snapshots");
        assert!(blocks
            .iter()
            .any(|b| b.kind == kaijutsu_types::BlockKind::Drift));
    }

    #[tokio::test]
    async fn cancelled_drift_reports_committed_delivery_without_staging_a_duplicate() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("cancelled-drift-source"), None, principal);
        let target = register_context(&d, Some("cancelled-drift-target"), None, principal);
        d.block_store()
            .create_document(target, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        c.cancel.cancel();

        let result = d.dispatch(
            &[s("drift"), s("push"), s("cancelled-drift-target"), s("delivered-once")],
            &c,
        ).await;

        assert!(!result.is_ok(), "cancelled lifecycle must report partial completion");
        assert!(result.message().contains("delivered to"), "{}", result.message());
        let delivered = d.block_store().block_snapshots(target).unwrap().into_iter()
            .filter(|block| block.kind == kaijutsu_types::BlockKind::Drift
                && block.content == "delivered-once")
            .count();
        assert_eq!(delivered, 1, "the accepted delivery is retained exactly once");
        assert!(
            d.drift_router().read().queue().is_empty(),
            "a committed delivery must not also be staged for retry"
        );
    }

    #[tokio::test]
    async fn rc_admission_fault_reports_committed_drift_without_staging_a_duplicate() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("rc-fault-drift-source"), None, principal);
        let target = register_context(&d, Some("rc-fault-drift-target"), None, principal);
        d.block_store().create_document(target, crate::DocumentKind::Conversation, None).unwrap();
        let c = performer_caller(&d, source);
        d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();

        let result = d.dispatch(
            &[s("drift"), s("push"), s("rc-fault-drift-target"), s("delivered-once")], &c,
        ).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        assert!(!result.is_ok(), "rc admission fault must report the committed delivery");
        assert!(result.message().contains("delivered to"), "{}", result.message());
        let delivered = d.block_store().block_snapshots(target).unwrap().into_iter()
            .filter(|block| block.kind == kaijutsu_types::BlockKind::Drift && block.content == "delivered-once")
            .count();
        assert_eq!(delivered, 1);
        assert!(d.drift_router().read().queue().is_empty(), "committed delivery must not be restaged");
    }

    /// An ambiguous label prefix must still report every candidate rather
    /// than silently picking one. This is the failure mode the crowded
    /// `cc-*` namespace produces in the field, so it is worth pinning.
    #[tokio::test]
    async fn drift_push_ambiguous_prefix_names_candidates() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let _a = register_context(&d, Some("cc-proj-aaaa"), None, principal);
        let _b = register_context(&d, Some("cc-proj-bbbb"), None, principal);

        let c = performer_caller(&d, src);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("cc-proj"), s("hi")], &c)
            .await;
        assert!(!result.is_ok(), "ambiguous prefix must not resolve");
        let msg = result.message();
        assert!(msg.contains("ambiguous"), "msg: {msg}");
        assert!(
            msg.contains("cc-proj-aaaa") && msg.contains("cc-proj-bbbb"),
            "error must name the candidates: {msg}"
        );
    }

    /// `drift push` must refuse an archived target, the same as `kj drive`
    /// (`kj/drive.rs`'s `drive_refuses_an_archived_context`). This used to be
    /// the receipt for a since-deleted router fallback: an
    /// archived-but-still-registered context resolved through
    /// `DriftRouter::resolve_context` and the drift landed anyway. The
    /// fallback is deleted now (see the comment at `drift_push`'s target
    /// resolution) — `KernelDb::resolve_context` already parses a full UUID
    /// through `get_context`, which does not filter archived rows, so this
    /// is reachable exactly the way `drive`'s own test reaches it: by full
    /// UUID, not by label (label resolution excludes archived rows via
    /// `list_active_contexts`, in both the DB resolver and, previously, the
    /// router's `resolve_context`, so the fallback was never reachable by
    /// label either — a genuinely live context has no case that resolves
    /// through the router and not the DB, since every production
    /// registration writes both in the same call).
    #[tokio::test]
    async fn drift_push_refuses_an_archived_target() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let target = register_context(&d, Some("target"), None, principal);
        let pusher = register_context(&d, Some("pusher"), None, principal);
        d.block_store()
            .create_document(target, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.kernel_db().lock().archive_context(target).unwrap();

        let c = performer_caller(&d, pusher);
        // Address it by full UUID — the path that bypasses the active-context
        // filter and is therefore the one that must be gated here.
        let result = d
            .dispatch(&[s("drift"), s("push"), target.to_hex(), s("hi")], &c)
            .await;
        assert!(!result.is_ok(), "an archived target must refuse a push");
        let msg = result.message();
        assert!(msg.contains("archived"), "error should say why: {msg}");
        assert!(
            msg.contains("fork it to continue"),
            "error should point at the recovery: {msg}"
        );

        let blocks = d.block_store().block_snapshots(target).expect("snapshots");
        assert!(
            !blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Drift),
            "a refused push must not insert a drift block: {blocks:?}"
        );
    }

    /// The `Concluded` half of the same refusal — reachable by LABEL,
    /// unlike the archived case, since `Concluded` does not set
    /// `archived_at` and so is not excluded by `list_active_contexts`.
    #[tokio::test]
    async fn drift_push_refuses_a_concluded_target() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let target = register_context(&d, Some("target"), None, principal);
        let pusher = register_context(&d, Some("pusher"), None, principal);
        d.block_store()
            .create_document(target, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.kernel_db().lock().conclude_context(target).unwrap();

        let c = performer_caller(&d, pusher);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("target"), s("hi")], &c)
            .await;
        assert!(!result.is_ok(), "a concluded target must refuse a push");
        let msg = result.message();
        assert!(msg.contains("concluded"), "error should say why: {msg}");
        assert!(
            msg.contains("fork it to continue"),
            "error should point at the recovery: {msg}"
        );

        let blocks = d.block_store().block_snapshots(target).expect("snapshots");
        assert!(
            !blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Drift),
            "a refused push must not insert a drift block: {blocks:?}"
        );
    }

    /// The `--stage` half must refuse too — a staged item must not deliver
    /// into an archived target just because the check at push time only
    /// covers the immediate path.
    #[tokio::test]
    async fn drift_push_stage_refuses_an_archived_target() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let target = register_context(&d, Some("target"), None, principal);
        let pusher = register_context(&d, Some("pusher"), None, principal);
        d.block_store()
            .create_document(target, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.kernel_db().lock().archive_context(target).unwrap();

        let c = performer_caller(&d, pusher);
        let result = d
            .dispatch(
                &[s("drift"), s("push"), s("--stage"), target.to_hex(), s("hi")],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "staging into an archived target must refuse");
        assert!(result.message().contains("archived"), "msg: {}", result.message());

        let result = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert_eq!(
            result.message(),
            "(queue empty)",
            "a refused stage must not queue anything"
        );
    }

    /// The TOCTOU half: a target that was LIVE when a drift was staged but
    /// is archived by the time `flush` runs must not receive it either —
    /// the check at push/stage time alone is not enough. The item requeues
    /// like any other undeliverable drift rather than being silently
    /// dropped or forced through.
    #[tokio::test]
    async fn drift_flush_refuses_a_target_archived_after_staging() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let target = register_context(&d, Some("target"), None, principal);
        let pusher = register_context(&d, Some("pusher"), None, principal);
        d.block_store()
            .create_document(target, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, pusher);
        let staged = d
            .dispatch(
                &[s("drift"), s("push"), s("--stage"), s("target"), s("hi")],
                &c,
            )
            .await;
        assert!(staged.is_ok(), "stage failed: {}", staged.message());

        // Archived AFTER staging, before flush.
        d.kernel_db().lock().archive_context(target).unwrap();

        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush call itself: {}", result.message());
        assert!(
            result.message().contains("0/1") && result.message().contains("requeued"),
            "the item must requeue, not deliver: {}",
            result.message()
        );

        let blocks = d.block_store().block_snapshots(target).expect("snapshots");
        assert!(
            !blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Drift),
            "a target archived before flush must not receive the drift: {blocks:?}"
        );
    }

    #[tokio::test]
    async fn drift_cancel() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("a"), None, principal);
        let _dst = register_context(&d, Some("b"), None, principal);

        let c = performer_caller(&d, src);
        d.dispatch(&[s("drift"), s("push"), s("--stage"), s("b"), s("content")], &c)
            .await;

        let result = d.dispatch(&[s("drift"), s("cancel"), s("1")], &c).await;
        assert!(result.is_ok(), "cancel: {}", result.message());
        assert!(result.message().contains("cancelled"));

        // Queue should be empty
        let result = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert_eq!(result.message(), "(queue empty)");
    }

    #[tokio::test]
    async fn drift_flush_empty() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("lonely"), None, principal);

        let c = performer_caller(&d, ctx);
        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok());
        assert!(result.message().contains("nothing to flush"));
    }

    #[tokio::test]
    async fn drift_flush_delivers() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("sender"), None, principal);
        let dst = register_context(&d, Some("receiver"), None, principal);

        // Create target document so flush can insert
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, src);
        d.dispatch(
            &[
                s("drift"),
                s("push"),
                s("--stage"),
                s("receiver"),
                s("important finding"),
            ],
            &c,
        )
        .await;

        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush: {}", result.message());
        assert!(result.message().contains("flushed 1 drift"));
    }

    /// A staged push that `flush` lands later still joins the target's
    /// running turn, the same as an immediate push.
    #[tokio::test]
    async fn drift_flush_is_offered_to_the_targets_running_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("sender"), None, principal);
        let dst = register_context(&d, Some("receiver"), None, principal);
        d.block_store().create_document(dst, crate::DocumentKind::Conversation, None).unwrap();
        let c = performer_caller(&d, src);
        d.dispatch(&[s("drift"), s("push"), s("--stage"), s("receiver"), s("staged finding")], &c).await;
        let turns = d.kernel().turns();
        let lease = turns.begin(dst);
        turns.open_ingress(dst, lease.id(), lease.interrupt());

        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush: {}", result.message());
        let drift = d.block_store().block_snapshots(dst).unwrap().into_iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift).expect("drift block");
        assert_eq!(turns.close_ingress(dst, lease.id()), vec![crate::runtime::turn_state::LiveInput {
            block: drift.id, wake: crate::runtime::turn_state::Wake::Drift,
        }]);
    }

    #[tokio::test]
    async fn cancelling_flush_after_first_delivery_releases_unattempted_remainder() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("cancel-flush-source"), None, principal);
        let dst = register_context(&d, Some("cancel-flush-target"), None, principal);
        crate::kj::test_helpers::perform_with_rc_dir(&d, dst, "cancel-flush");
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();
        install_rc_script_file(
            &d,
            "/config/rc/cancel-flush/drift/S00-block.kai",
            "kj block create --role system --kind notification --content flush-before-cancel; sleep 10",
        )
        .await;
        let caller = performer_caller(&d, src);
        for content in ["first-delivery", "unattempted-delivery"] {
            let staged = d.dispatch(
                &[s("drift"), s("push"), s("--stage"), s("cancel-flush-target"), s(content)],
                &caller,
            ).await;
            assert!(staged.is_ok(), "stage failed: {}", staged.message());
        }

        let flush_argv = [s("drift"), s("flush")];
        let flush = d.dispatch(&flush_argv, &caller);
        tokio::pin!(flush);
        let mut inspect = tokio::time::interval(std::time::Duration::from_millis(5));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut flush => panic!("flush ended before cancellation: {result:?}"),
                    _ = inspect.tick() => {
                        let blocks = d.block_store().block_snapshots(dst).unwrap_or_default();
                        if blocks.iter().any(|block| block.content == "flush-before-cancel") {
                            break;
                        }
                    }
                }
            }
        }).await.expect("first delivery lifecycle must reach its blocking script");

        caller.cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), &mut flush)
            .await.expect("flush cancellation must await rc cleanup");
        assert!(!result.is_ok(), "cancelled flush must report partial completion");
        assert!(result.message().contains("released without consuming a retry"), "{}", result.message());

        let blocks = d.block_store().block_snapshots(dst).unwrap();
        assert!(blocks.iter().any(|block| block.content == "first-delivery"));
        assert!(!blocks.iter().any(|block| block.content == "unattempted-delivery"));
        let router = d.drift_router().read();
        assert_eq!(router.queue().len(), 1);
        assert_eq!(router.queue()[0].content, "unattempted-delivery");
        assert_eq!(router.queue()[0].retry_count, 0);
        assert!(!router.queue()[0].in_flight);
    }

    #[tokio::test]
    async fn rc_admission_fault_flush_releases_unattempted_remainder_without_retry() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("rc-fault-flush-source"), None, principal);
        let dst = register_context(&d, Some("rc-fault-flush-target"), None, principal);
        d.block_store().create_document(dst, crate::DocumentKind::Conversation, None).unwrap();
        let caller = performer_caller(&d, src);
        for content in ["first-delivery", "unattempted-delivery"] {
            let staged = d.dispatch(
                &[s("drift"), s("push"), s("--stage"), s("rc-fault-flush-target"), s(content)], &caller,
            ).await;
            assert!(staged.is_ok(), "stage failed: {}", staged.message());
        }
        d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let result = d.dispatch(&[s("drift"), s("flush")], &caller).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        assert!(!result.is_ok(), "rc admission fault must stop flush after committed delivery");
        assert!(result.message().contains("released without consuming a retry"), "{}", result.message());
        let blocks = d.block_store().block_snapshots(dst).unwrap();
        assert!(blocks.iter().any(|block| block.content == "first-delivery"));
        assert!(!blocks.iter().any(|block| block.content == "unattempted-delivery"));
        let router = d.drift_router().read();
        assert_eq!(router.queue().len(), 1);
        assert_eq!(router.queue()[0].content, "unattempted-delivery");
        assert_eq!(router.queue()[0].retry_count, 0);
        assert!(!router.queue()[0].in_flight);
    }

    #[tokio::test]
    async fn drift_flush_persists_lost_found_context_row() {
        // A dead letter drained into lost+found must persist a real context
        // row, so the "registered handle implies a DB row" invariant holds and
        // the sink survives restart. This is the mixed case: one deliverable
        // item AND one dead letter in the same flush. (The dead-letters-only
        // case is `drift_flush_drains_dead_letters_with_nothing_staged`.)
        let d = test_dispatcher().await;
        d.kernel_db().lock().seed_test_root_console().unwrap();
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        // Force a dead letter: stage a victim, then cycle drain→requeue past
        // the retry ceiling so it lands in the dead-letter queue.
        {
            let mut router = d.drift_router().write();
            router
                .stage(
                    src,
                    dst,
                    "victim".into(),
                    None,
                    kaijutsu_types::DriftKind::Push,
                    PrincipalId::new(),
                )
                .unwrap();
            for _ in 0..8 {
                let drained = router.drain(None);
                router.requeue(drained);
            }
            assert_eq!(router.dead_letters().len(), 1, "victim should be dead-lettered");
        }

        // Stage a deliverable item so flush proceeds past the empty-staging guard.
        let c = performer_caller(&d, src);
        d.dispatch(&[s("drift"), s("push"), s("--stage"), s("dst"), s("ok")], &c)
            .await;
        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush: {}", result.message());

        // lost+found now exists with a persisted context row.
        let lf_id = d
            .drift_router()
            .read()
            .lost_found_id()
            .expect("lost+found created during flush");
        let row = d
            .kernel_db()
            .lock()
            .get_context(lf_id)
            .unwrap()
            .expect("lost+found has a persisted context row");
        assert_eq!(row.label.as_deref(), Some("lost+found"));
    }

    #[tokio::test]
    async fn drift_flush_drains_dead_letters_with_nothing_staged() {
        // FOUND LIVE 2026-08-04. The staged queue drains per-CALLER; the
        // dead-letter queue is kernel-global. The empty-staging early return
        // skipped the global half entirely, so in the case that matters most
        // — every drift dead-lettered, nothing left staged — `kj drift flush`
        // answered "nothing to flush" and the dead letters sat there forever,
        // with lost+found never written.
        let d = test_dispatcher().await;
        d.kernel_db().lock().seed_test_root_console().unwrap();
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        {
            let mut router = d.drift_router().write();
            router
                .stage(
                    src,
                    dst,
                    "victim".into(),
                    None,
                    kaijutsu_types::DriftKind::Push,
                    PrincipalId::new(),
                )
                .unwrap();
            for _ in 0..8 {
                let drained = router.drain(None);
                router.requeue(drained);
            }
            assert_eq!(router.dead_letters().len(), 1, "victim should be dead-lettered");
            assert!(router.queue().is_empty(), "nothing may remain staged");
        }

        let c = performer_caller(&d, src);
        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush: {}", result.message());
        assert!(
            result.message().contains("dead letter"),
            "the result must report the dead letters, not just the log: {}",
            result.message()
        );
        assert!(
            d.drift_router().read().dead_letters().is_empty(),
            "dead letters must be drained even with an empty staging queue"
        );

        // …into a lost+found that exists in both the router and the DB.
        let lf_id = d
            .drift_router()
            .read()
            .lost_found_id()
            .expect("lost+found created during flush");
        assert!(
            d.kernel_db().lock().get_context(lf_id).unwrap().is_some(),
            "lost+found handle implies a KernelDb row"
        );
        assert!(
            d.block_store().last_block_id(lf_id).is_some(),
            "the dead letter must actually be written into lost+found"
        );
    }

    #[tokio::test]
    async fn drift_history_empty() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);

        let c = performer_caller(&d, ctx);
        let result = d.dispatch(&[s("drift"), s("history")], &c).await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("no drift history"),
            "msg: {}",
            result.message()
        );
    }

    /// History reads the outgoing and the incoming edges; either one failing
    /// is an error. Each case damages a row only one of the two reads returns.
    #[tokio::test]
    async fn drift_history_refuses_edges_it_cannot_read() {
        for direction in ["outgoing", "incoming"] {
            let d = test_dispatcher().await;
            let principal = PrincipalId::new();
            let ctx = register_context(&d, Some("ctx"), None, principal);
            let other = register_context(&d, Some("other"), None, principal);
            let (source_id, target_id) = if direction == "outgoing" { (ctx, other) } else { (other, ctx) };
            {
                let db = d.kernel_db().lock();
                db.insert_edge(&crate::kernel_db::ContextEdgeRow {
                    edge_id: uuid::Uuid::new_v4(), source_id, target_id, metadata: None, created_at: 1,
                })
                .unwrap();
                db.conn_for_ledger().execute_batch("UPDATE context_edges SET metadata = x'ff'").unwrap();
            }

            let result = d.dispatch(&[s("drift"), s("history")], &performer_caller(&d, ctx)).await;

            assert!(
                matches!(&result, crate::kj::KjResult::Err(m) if m.starts_with("kj drift history:")),
                "{direction}: {result:?}"
            );
        }
    }

    /// `kj drift edge rm <uuid>` deletes a single drift edge and pairs
    /// with the UUIDs that `kj drift history` emits in `.data`. Full
    /// round-trip: push a drift → flush writes both the Drift block and
    /// the drift edge row → history surfaces the UUID → edge rm
    /// removes it → history is empty again. This is the user-facing path,
    /// not a hand-seeded edge.
    #[tokio::test]
    async fn drift_edge_rm_round_trip() {
        use crate::kj::KjResult;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);

        // Target document must exist for the flush to land.
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, src);

        // Push + flush is what writes the edge.
        let push = d
            .dispatch(
                &[s("drift"), s("push"), s("--stage"), s("dst"), s("payload")],
                &c,
            )
            .await;
        assert!(push.is_ok(), "push: {}", push.message());
        let flush = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(flush.is_ok(), "flush: {}", flush.message());

        // History on the source surfaces the edge written by flush.
        let history = d.dispatch(&[s("drift"), s("history")], &c).await;
        let edge_id_str = match history {
            KjResult::Ok { data: Some(v), .. } => {
                let ids: Vec<String> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                assert_eq!(ids.len(), 1, "expected one edge in .data: {ids:?}");
                ids.into_iter().next().unwrap()
            }
            other => panic!("expected Ok with data, got {other:?}"),
        };

        // The handle round-trips into `edge rm`.
        let rm = d
            .dispatch(&[s("drift"), s("edge"), s("rm"), edge_id_str.clone()], &c)
            .await;
        assert!(rm.is_ok(), "edge rm: {}", rm.message());
        assert!(
            rm.message().contains(&edge_id_str),
            "msg should echo the uuid: {}",
            rm.message()
        );

        // History is now empty.
        let again = d.dispatch(&[s("drift"), s("history")], &c).await;
        assert!(again.message().contains("no drift history"));
    }

    /// `drift_flush` must write a `context_edges` row alongside the
    /// injected Drift block — otherwise `kj drift history`
    /// (`drift_provenance` + `edges_to`) sees nothing. This test pins the
    /// flush write site: push one drift, flush, and verify exactly one
    /// Drift edge exists with the expected source/target and
    /// metadata stamped with the staged id.
    #[tokio::test]
    async fn drift_flush_writes_edge() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, src);
        let push = d
            .dispatch(
                &[s("drift"), s("push"), s("--stage"), s("dst"), s("finding")],
                &c,
            )
            .await;
        assert!(push.is_ok(), "push: {}", push.message());
        // First staged drift in a fresh router lands at id=1; we assert
        // metadata against that below.
        assert!(push.message().contains("#1"), "push id: {}", push.message());

        let flush = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(flush.is_ok(), "flush: {}", flush.message());

        let edges = {
            let db = d.kernel_db().lock();
            db.drift_provenance(src).expect("drift_provenance")
        };
        assert_eq!(edges.len(), 1, "expected one drift edge after flush: {edges:?}");
        let edge = &edges[0];
        assert_eq!(edge.source_id, src);
        assert_eq!(edge.target_id, dst);
        assert_eq!(
            edge.metadata.as_deref(),
            Some("push#1"),
            "metadata stamps kind + staged id: {:?}",
            edge.metadata
        );
    }

    /// Removing a non-existent edge UUID returns a friendly error (not
    /// a panic) and doesn't claim success.
    #[tokio::test]
    async fn drift_edge_rm_unknown_uuid_errors() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d
            .dispatch(
                &[
                    s("drift"),
                    s("edge"),
                    s("rm"),
                    s("00000000-0000-0000-0000-000000000000"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "must fail on unknown edge");
        assert!(
            result.message().contains("no drift edge"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_edge_rm_malformed_uuid_errors() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("drift"), s("edge"), s("rm"), s("not-a-uuid")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("valid UUID"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_pull_missing_source() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("drift"), s("pull"), s("nonexistent")], &c)
            .await;
        assert!(!result.is_ok());
        // Should fail on context resolution, not "not yet implemented"
        assert!(
            !result.message().contains("not yet implemented"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_pull_requires_source_arg() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("drift"), s("pull")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("required")
                || result.message().contains("<SRC>"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_pull_no_blocks_error() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src-ctx"), None, principal);
        let dst = register_context(&d, Some("dst-ctx"), None, principal);

        // Create empty documents
        d.block_store()
            .create_document(src, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .create_document(dst, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, dst);
        let result = d.dispatch(&[s("drift"), s("pull"), s("src-ctx")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("no blocks"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_pull_cannot_pull_from_self() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("self-ctx"), None, principal);

        let c = performer_caller(&d, ctx);
        let result = d
            .dispatch(&[s("drift"), s("pull"), s("self-ctx")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("cannot pull from self"),
            "msg: {}",
            result.message()
        );
    }

    /// End-to-end coverage for `summarize`'s pull path: the caller's
    /// `distill` slot runs it and the result lands as a Drift block.
    #[tokio::test]
    async fn drift_pull_summarizes_and_inserts_drift_block() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        let dest = register_context_with_model(&d, Some("dest"), None, principal, &["distill"]);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .create_document(dest, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block(
                source,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "material to distill",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .unwrap();

        d.kernel().llm().write().await.register(
            "mock",
            Arc::new(Provider::Mock(MockClient::new("PULL-SUMMARY"))),
        );

        let c = performer_caller(&d, dest);
        let result = d
            .dispatch(&[s("drift"), s("pull"), s("source")], &c)
            .await;
        assert!(result.is_ok(), "drift pull failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(dest).unwrap();
        let drift_block = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift);
        assert!(
            drift_block.is_some(),
            "drift pull must insert a Drift block into the caller's context: {blocks:?}"
        );
        assert!(
            drift_block.unwrap().content.contains("PULL-SUMMARY"),
            "drift block should carry the LLM's distilled summary: {:?}",
            drift_block.unwrap().content
        );
    }

    /// The requester/performer split for `drift pull`: the puller's
    /// performer authors the landed drift block, not the connection that
    /// requested the pull.
    #[tokio::test]
    async fn drift_pull_block_carries_the_performer_not_the_requester() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let source = register_context(&d, Some("perf-pull-source"), None, owner);
        let dest = register_context_with_model(&d, Some("perf-pull-dest"), None, owner, &["distill"]);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .create_document(dest, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block(
                source,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "material to distill",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .unwrap();

        d.kernel().llm().write().await.register(
            "mock",
            Arc::new(Provider::Mock(MockClient::new("PULL-SUMMARY-PERF"))),
        );

        let performer = PrincipalId::new();
        let c = performer_caller_as(&d, dest, performer).with_actor(performer, None);
        assert_ne!(
            c.inv.principal_id, c.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        let result = d
            .dispatch(&[s("drift"), s("pull"), s("perf-pull-source")], &c)
            .await;
        assert!(result.is_ok(), "drift pull failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(dest).unwrap();
        let drift_block = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("drift pull must insert a Drift block");
        assert_eq!(
            drift_block.author(),
            performer,
            "pulled drift must carry the performer, not the requester"
        );
        assert_ne!(drift_block.author(), c.inv.principal_id);
    }






    /// The caller asked for the summary and pays for it: `drift pull` runs on
    /// the `distill` slot of the PULLING context's binding, not the source's,
    /// so a cheap caller can pull from an expensive context.
    ///
    /// Falsified by distilling on the source's slot.
    #[tokio::test]
    async fn drift_pull_runs_on_the_callers_distill_slot_not_the_sources() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let other = PrincipalId::new();
        let source = register_context_with_models(&d, Some("source"), None, other, &[("distill", "expensive", "opus-5")]);
        let dest = register_context_with_models(&d, Some("dest"), None, principal, &[("distill", "cheap", "flash")]);
        for ctx in [source, dest] {
            d.block_store().create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        }
        d.block_store()
            .insert_block(
                source, None, None,
                kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material to distill",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        {
            let mut reg = d.kernel().llm().write().await;
            reg.register("expensive", Arc::new(Provider::Mock(MockClient::new("EXPENSIVE-DISTILL"))));
            reg.register("cheap", Arc::new(Provider::Mock(MockClient::new("CHEAP-DISTILL"))));
        }

        let c = performer_caller(&d, dest);
        let result = d.dispatch(&[s("drift"), s("pull"), s("source")], &c).await;
        assert!(result.is_ok(), "pull failed: {}", result.message());
        let blocks = d.block_store().block_snapshots(dest).unwrap();
        let drift_block = blocks.iter().find(|b| b.kind == kaijutsu_types::BlockKind::Drift).expect("drift block");
        assert!(drift_block.content.contains("CHEAP-DISTILL"), "the caller's slot runs it: {:?}", drift_block.content);
    }

    /// A caller whose binding has no `distill` slot cannot pull: the refusal
    /// names the character and the fix, lands before any mutation, and no
    /// registered provider stands in.
    ///
    /// Falsified by a pull that falls back to the source's or a default model.
    #[tokio::test]
    async fn drift_pull_without_a_distill_slot_refuses_naming_the_character_and_the_fix() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_model(&d, Some("source"), None, PrincipalId::new(), &["distill"]);
        let dest = register_context_with_model(&d, Some("dest"), None, principal, &[]);
        for ctx in [source, dest] {
            d.block_store().create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        }
        d.block_store()
            .insert_block(
                source, None, None,
                kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material to distill",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("MUST-NOT-RUN"))));

        let c = performer_caller(&d, dest);
        let result = d.dispatch(&[s("drift"), s("pull"), s("source")], &c).await;
        assert!(!result.is_ok(), "a pull with no distill slot must refuse");
        let msg = result.message();
        assert!(msg.contains("cannot distill"), "{msg}");
        assert!(msg.contains("has no distill slot") && msg.contains("kj context rotate"), "names the character and the fix: {msg}");
        let blocks = d.block_store().block_snapshots(dest).unwrap();
        assert!(
            !blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Drift),
            "a refused pull must not insert a drift block: {blocks:?}"
        );
    }

    /// Distillation reads the `distill` slot of the binding and no other:
    /// a context that holds both a `default` and a `distill` slot distills on
    /// the second.
    ///
    /// Falsified by reading the slot of the context's own type.
    #[tokio::test]
    async fn summarize_uses_the_distill_slot_not_the_chat_slot() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_models(
            &d, Some("source"), None, principal,
            &[("model", "chatbackend", "chat-model"), ("distill", "distillbackend", "distill-model")],
        );
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        d.block_store()
            .insert_block(
                source, None, None,
                kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material to distill",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        {
            let mut reg = d.kernel().llm().write().await;
            reg.register("chatbackend", Arc::new(Provider::Mock(MockClient::new("CHAT-ANSWER"))));
            reg.register("distillbackend", Arc::new(Provider::Mock(MockClient::new("DISTILL-ANSWER"))));
        }
        let summary = d.summarize(source, None).await.expect("summarize failed");
        assert!(summary.contains("DISTILL-ANSWER"), "{summary:?}");
    }

    /// A context whose `distill` slot is deepseek/deepseek-flash, with one
    /// block to distill, and a mock on that backend that streams `calls`.
    async fn distilling_context(
        d: &crate::kj::KjDispatcher,
        calls: Vec<Vec<crate::llm::StreamEvent>>,
    ) -> kaijutsu_types::ContextId {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;
        crate::test_backends::example_backends(&d.kernel_db().lock());
        d.reload_llm_registry().await.unwrap();
        let ctx = register_context_with_models(
            d, Some("payer"), None, PrincipalId::new(), &[("distill", "deepseek", "deepseek-flash")],
        );
        d.block_store().create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        d.block_store()
            .insert_block(
                ctx, None, None,
                kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material to distill",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        d.kernel().llm().write().await.register(
            "deepseek",
            Arc::new(Provider::Mock(MockClient::new("UNSCRIPTED").with_scripted_stream(calls))),
        );
        ctx
    }

    /// The events of a one-shot reply `text` that reports 1000 tokens in, 400
    /// of them a cache hit, and 500 out.
    fn reply_with_usage(text: &str) -> Vec<crate::llm::StreamEvent> {
        use crate::llm::{OpenAiCompatUsageExtra, StreamEvent, UsageExtra};
        vec![
            StreamEvent::TextStart,
            StreamEvent::TextDelta(text.into()),
            StreamEvent::TextEnd,
            StreamEvent::Done {
                stop_reason: Some("stop".into()),
                input_tokens: Some(1000),
                output_tokens: Some(500),
                extra: Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                    prompt_cache_hit_tokens: 400,
                    prompt_cache_miss_tokens: 600,
                    reasoning_tokens: 0,
                    prompt_cache_write_tokens: 0, ..Default::default()
                })),
            },
        ]
    }

    /// A summary is a model call, and the caller pays for it: it is a turn
    /// on the caller's context, in role `distill`, on the slot's backend and
    /// model, with the counts the provider reported. `kj context turns`
    /// lists it, and the context's cost includes it once a price exists.
    ///
    /// Falsified by a one-shot call that leaves no `turns` row.
    #[tokio::test]
    async fn a_summary_is_a_turn_on_the_callers_context_and_is_costed() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let ctx = distilling_context(&d, vec![reply_with_usage("BRIEF")]).await;
        let summary = d.summarize(ctx, None).await;

        let turns = d.kernel_db().lock().list_turns(ctx, 10).unwrap();
        assert_eq!(turns.len(), 1, "one turn recorded: {turns:?}");
        let turn = &turns[0];
        let performer = d.kernel_db().lock().get_context(ctx).unwrap().unwrap().performer.unwrap();
        assert_eq!(
            (turn.start.role.as_str(), turn.start.provider.as_str(), turn.start.model.as_str(), turn.start.performer),
            ("distill", "deepseek", "deepseek-flash", performer),
        );
        assert_eq!((turn.llm_calls, turn.input_tokens, turn.output_tokens, turn.cache_read_tokens), (1, 1000, 500, 400));
        assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
        assert!(turn.ended_at.is_some());
        assert!(summary.expect("summarize").contains("BRIEF"));

        let c = caller_with_context(ctx);
        let listed = d.dispatch(&[s("context"), s("turns")], &c).await;
        let line = listed.message().lines().find(|l| l.starts_with(&turn.start.turn_id.short()))
            .unwrap_or_else(|| panic!("the summary turn is listed: {}", listed.message())).to_string();
        assert!(line.contains("deepseek/deepseek-flash") && line.contains("(role distill)"), "{line}");

        d.kernel_db().lock().insert_model_price(&crate::kernel_db::NewModelPrice {
            provider: "deepseek".into(), model: "deepseek-flash".into(), effective_from: 0,
            input: 1_000_000, output: 2_000_000, cache_read: Some(100_000),
            cache_write_5m: None, cache_write_1h: None, source: "test".into(), set_by: None,
        }).unwrap();
        let info = d.dispatch(&[s("context"), s("info")], &c).await;
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("info carries a record: {}", info.message()) };
        // 600 uncached in at $1, 400 cached at $0.10, 500 out at $2.
        assert_eq!(data["cost"]["micros"], 1640, "{data}");
        assert_eq!(data["cost"]["priced_calls"], 1, "{data}");
    }

    /// A compact fork's continuation is recorded in role `continuation`.
    #[tokio::test]
    async fn a_continuation_summary_is_a_turn_in_role_continuation() {
        let d = test_dispatcher().await;
        let ctx = distilling_context(&d, vec![reply_with_usage("HANDOFF")]).await;
        let summary = d.summarize_for_continuation(ctx).await;
        let turns = d.kernel_db().lock().list_turns(ctx, 10).unwrap();
        assert_eq!(turns.len(), 1, "one turn recorded: {turns:?}");
        assert_eq!(turns[0].start.role, "continuation");
        assert!(summary.expect("summarize").contains("HANDOFF"));
    }

    /// A one-shot that fails after the provider reported counts still spent
    /// them: its turn carries them and ends `failed`, as a failed model turn
    /// does.
    ///
    /// Falsified by a failed summary whose spend is dropped.
    #[tokio::test]
    async fn a_failed_summary_records_the_usage_it_spent() {
        use crate::llm::{SpentUsage, StreamError, StreamErrorKind, StreamEvent};
        let d = test_dispatcher().await;
        let filtered = StreamError::new(StreamErrorKind::ContentFilter, "filtered")
            .with_usage(SpentUsage { input_tokens: Some(800), output_tokens: Some(20), extra: None });
        let ctx = distilling_context(&d, vec![vec![
            StreamEvent::TextStart, StreamEvent::TextDelta("part".into()), StreamEvent::Error(filtered),
        ]]).await;
        let summary = d.summarize(ctx, None).await;

        let turns = d.kernel_db().lock().list_turns(ctx, 10).unwrap();
        assert_eq!(turns.len(), 1, "one turn recorded: {turns:?}");
        assert_eq!((turns[0].llm_calls, turns[0].input_tokens, turns[0].output_tokens), (1, 800, 20));
        assert_eq!(turns[0].stop_reason.as_deref(), Some("failed"));
        let err = summary.expect_err("a filtered summary fails");
        assert!(err.contains("content_filter"), "{err}");
    }

    /// A reply with no text is not a summary: the pull fails, nothing lands in
    /// the caller's context, and the turn ends `failed` with what it spent.
    #[tokio::test]
    async fn an_empty_summary_fails_the_pull_and_its_turn() {
        let d = test_dispatcher().await;
        distilling_context(&d, vec![reply_with_usage("  \n")]).await;
        let dest = register_context_with_models(
            &d, Some("dest"), None, PrincipalId::new(), &[("distill", "deepseek", "deepseek-flash")],
        );
        d.block_store().create_document(dest, crate::DocumentKind::Conversation, None).unwrap();

        let c = performer_caller(&d, dest);
        let result = d.dispatch(&[s("drift"), s("pull"), s("payer")], &c).await;

        let blocks = d.block_store().block_snapshots(dest).unwrap();
        assert!(!result.is_ok(), "an empty summary was delivered: {} {blocks:?}", result.message());
        assert!(result.message().contains("empty"), "{}", result.message());
        assert!(!blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Drift), "{blocks:?}");
        let turns = d.kernel_db().lock().list_turns(dest, 10).unwrap();
        assert_eq!((turns[0].input_tokens, turns[0].output_tokens), (1000, 500), "{turns:?}");
        assert_eq!(turns[0].stop_reason.as_deref(), Some("failed"), "{turns:?}");
    }

    /// A summary whose caller drops it mid-call still closes its turn: the row
    /// ends cancelled instead of running forever.
    ///
    /// Falsified by a dropped summary that leaves its row open.
    #[tokio::test]
    async fn a_dropped_summary_closes_its_turn_as_cancelled() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;
        let d = test_dispatcher().await;
        let ctx = distilling_context(&d, vec![]).await;
        let (mock, hold) = MockClient::new("x").holding_call(0);
        d.kernel().llm().write().await.register("deepseek", Arc::new(Provider::Mock(mock)));
        let mut summary = Box::pin(d.summarize(ctx, None));
        tokio::select! {
            _ = &mut summary => panic!("the held call cannot finish"),
            _ = hold.entered.notified() => {}
        }
        drop(summary);
        let turns = d.kernel_db().lock().list_turns(ctx, 10).unwrap();
        assert_eq!(turns.len(), 1, "{turns:?}");
        assert!(turns[0].ended_at.is_some(), "the dropped call's row is closed: {turns:?}");
        assert_eq!(turns[0].stop_reason.as_deref(), Some("cancelled_immediate"));
    }

    /// The `distill` slot's tunables reach the request: temperature and
    /// top_p always, and an explicit effort or thinking style wins over the
    /// one-shot's thinking-off default, which applies only when the slot
    /// says nothing (`llm::tests::one_shot`). The example backends give
    /// deepseek-flash `effort: high` in its model row, which a slot copies.
    ///
    /// Falsified by a summary that ignores the slot's tunables.
    #[tokio::test]
    async fn a_summary_runs_with_the_distill_slots_tunables() {
        use crate::llm::{Provider, deepseek};
        use kaijutsu_council::test_server::{serve, sse};
        use std::sync::Arc;
        let d = test_dispatcher().await;
        let plain = distilling_context(&d, vec![]).await;
        let character = d.kernel_db().lock().get_context(plain).unwrap().unwrap().performer.unwrap();
        let name = d.kernel_db().lock().get_character(character).unwrap().unwrap().name;
        let set = d.dispatch(&[s("character"), s("slot"), s("set"), s(&name), s("distill"), s("deepseek/deepseek-flash"),
            s("--max-tokens"), s("512"), s("--temperature"), s("0.3"), s("--top-p"), s("0.8"), s("--effort"), s("low")],
            &test_caller()).await;
        assert!(set.is_ok(), "{}", set.message());
        let tuned = register_context(&d, Some("tuned"), None, character);
        d.kernel_db().lock().assign_stand_in_character(tuned, character).unwrap();
        d.block_store().create_document(tuned, crate::DocumentKind::Conversation, None).unwrap();
        d.block_store()
            .insert_block(
                tuned, None, None,
                kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material to distill",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        let done = || sse("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        let (base, seen) = serve(vec![done(), done()]).await;
        d.kernel().llm().write().await.register(
            "deepseek", Arc::new(Provider::DeepSeek(deepseek::Client::new("k").with_base_url(&base))),
        );
        d.summarize(tuned, None).await.expect("tuned summary");
        d.summarize(plain, None).await.expect("plain summary");
        let bodies: Vec<serde_json::Value> =
            seen.lock().unwrap().iter().map(|c| serde_json::from_str(&c.body).unwrap()).collect();
        assert_eq!((bodies[0]["temperature"].as_f64(), bodies[0]["top_p"].as_f64()), (Some(0.3), Some(0.8)), "{}", bodies[0]);
        assert_eq!(bodies[0]["reasoning_effort"], "low", "the slot's effort wins: {}", bodies[0]);
        assert!(bodies[0].get("thinking").is_none(), "{}", bodies[0]);
        assert_eq!(bodies[0]["max_tokens"], 512);
        assert_eq!(bodies[1]["reasoning_effort"], "high", "the model row's effort, copied into the slot, wins: {}", bodies[1]);
        assert!(bodies[1].get("thinking").is_none(), "{}", bodies[1]);
    }

    /// `--distill-model` is gone from `drift pull` and `drift merge`: the
    /// model a distillation runs on is the instance's `distill` slot. (A
    /// pull's trailing words are its directed prompt, so the flag is checked
    /// in its help there.)
    #[tokio::test]
    async fn drift_pull_and_merge_take_no_distill_model_flag() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("flagless"), None, principal);
        let c = caller_with_context(ctx);
        let merge = d.dispatch(&[s("drift"), s("merge"), s("--distill-model"), s("cheap/m")], &c).await;
        assert!(!merge.is_ok());
        assert!(merge.message().contains("unexpected argument"), "{}", merge.message());
        for verb in ["pull", "merge"] {
            let help = d.dispatch(&[s("drift"), s(verb), s("--help")], &c).await;
            assert!(!help.message().contains("distill-model"), "{verb}: {}", help.message());
        }
    }
    #[tokio::test]
    async fn drift_merge_no_parent() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("orphan"), None, principal);

        let c = performer_caller(&d, ctx);
        let result = d.dispatch(&[s("drift"), s("merge")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("not a fork"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_merge_no_blocks_error() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let child = register_context(&d, Some("child"), Some(parent), principal);

        // Create empty documents
        d.block_store()
            .create_document(parent, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .create_document(child, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, child);
        let result = d.dispatch(&[s("drift"), s("merge")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("no blocks"),
            "msg: {}",
            result.message()
        );
    }

    /// `drift merge` refuses an archived target the way `push` does, and
    /// before it distills anything: the child here has no blocks, so a
    /// merge that reached distillation would fail with "no blocks" instead.
    #[tokio::test]
    async fn drift_merge_refuses_an_archived_target_before_distilling() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let child = register_context(&d, Some("child"), Some(parent), principal);
        d.block_store().create_document(parent, crate::DocumentKind::Conversation, None).unwrap();
        d.block_store().create_document(child, crate::DocumentKind::Conversation, None).unwrap();
        d.kernel_db().lock().archive_context(parent).unwrap();

        let result = d.dispatch(&[s("drift"), s("merge")], &performer_caller(&d, child)).await;
        assert!(!result.is_ok(), "an archived target must refuse a merge");
        assert!(result.message().contains("archived"), "msg: {}", result.message());
        let blocks = d.block_store().block_snapshots(parent).unwrap();
        assert!(!blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Drift), "{blocks:?}");
    }

    /// Register a mock LLM answering every distillation with `summary`. The
    /// context that distills needs a `distill` slot from
    /// `register_context_with_model`.
    async fn mock_distiller(d: &crate::kj::KjDispatcher, summary: &str) {
        use crate::llm::{MockClient, Provider};
        let mut reg = d.kernel().llm().write().await;
        reg.register("mock", std::sync::Arc::new(Provider::Mock(MockClient::new(summary))));
    }

    /// Run `argv` as `caller` while `dst` has a running turn and a `drift` rc
    /// script that blocks, and return what that turn had been offered when
    /// the script ran. The caller is cancelled once the script is seen, so
    /// the verb returns without waiting for the script to end.
    async fn offered_while_drift_rc_runs(
        d: &std::sync::Arc<crate::kj::KjDispatcher>,
        dst: kaijutsu_types::ContextId,
        argv: &[String],
        caller: &crate::kj::KjCaller,
    ) -> Vec<crate::runtime::turn_state::LiveInput> {
        crate::kj::test_helpers::perform_with_rc_dir(d, dst, "drift-order");
        install_rc_script_file(
            d,
            "/config/rc/drift-order/drift/S00-block.kai",
            "kj block create --role system --kind notification --content drift-rc-ran; sleep 10",
        )
        .await;
        let turns = d.kernel().turns();
        let lease = turns.begin(dst);
        turns.open_ingress(dst, lease.id(), lease.interrupt());

        let verb = d.dispatch(argv, caller);
        tokio::pin!(verb);
        let mut inspect = tokio::time::interval(std::time::Duration::from_millis(5));
        let offered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut verb => panic!("the verb ended before its drift rc ran: {}", crate::kj::KjResult::message(&result)),
                    _ = inspect.tick() => {
                        let blocks = d.block_store().block_snapshots(dst).unwrap_or_default();
                        if blocks.iter().any(|block| block.content == "drift-rc-ran") {
                            break turns.close_ingress(dst, lease.id());
                        }
                    }
                }
            }
        })
        .await
        .expect("the drift rc script must run");
        caller.cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut verb)
            .await
            .expect("the verb must end after cancellation");
        offered
    }

    /// Pull, merge, and flush run the target's `drift` rc before they offer
    /// the drift block to its running turn, as push does, so the turn wakes
    /// with the rc output already in the log.
    #[tokio::test]
    async fn drift_pull_runs_its_rc_before_waking_the_turn() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("order-source"), None, principal);
        let dest = register_context_with_model(&d, Some("order-dest"), None, principal, &["distill"]);
        for ctx in [source, dest] {
            d.block_store().create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        }
        d.block_store()
            .insert_block(
                source, None, None, kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text,
                "material", kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        mock_distiller(&d, "PULL-SUMMARY").await;

        let argv = [s("drift"), s("pull"), s("order-source")];
        let offered = offered_while_drift_rc_runs(&d, dest, &argv, &performer_caller(&d, dest)).await;
        assert!(offered.is_empty(), "the drift was offered before its rc ran: {offered:?}");
    }

    #[tokio::test]
    async fn drift_merge_runs_its_rc_before_waking_the_turn() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("order-parent"), None, principal);
        let child = register_context_with_model(&d, Some("order-child"), Some(parent), principal, &["distill"]);
        for ctx in [parent, child] {
            d.block_store().create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        }
        d.block_store()
            .insert_block(
                child, None, None, kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text,
                "material", kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        mock_distiller(&d, "MERGE-SUMMARY").await;

        let argv = [s("drift"), s("merge")];
        let offered = offered_while_drift_rc_runs(&d, parent, &argv, &performer_caller(&d, child)).await;
        assert!(offered.is_empty(), "the drift was offered before its rc ran: {offered:?}");
    }

    #[tokio::test]
    async fn drift_flush_runs_its_rc_before_waking_the_turn() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("order-sender"), None, principal);
        let dst = register_context(&d, Some("order-receiver"), None, principal);
        d.block_store().create_document(dst, crate::DocumentKind::Conversation, None).unwrap();
        let caller = performer_caller(&d, src);
        let staged = d.dispatch(&[s("drift"), s("push"), s("--stage"), s("order-receiver"), s("staged")], &caller).await;
        assert!(staged.is_ok(), "stage failed: {}", staged.message());

        let argv = [s("drift"), s("flush")];
        let offered = offered_while_drift_rc_runs(&d, dst, &argv, &caller).await;
        assert!(offered.is_empty(), "the drift was offered before its rc ran: {offered:?}");
    }

    /// End-to-end coverage for `summarize`'s merge path (mirrors
    /// `drift_pull_summarizes_and_inserts_drift_block` above) — the
    /// sibling error-path tests (`drift_merge_no_parent`,
    /// `_no_blocks_error`) never exercise a successful distillation.
    #[tokio::test]
    async fn drift_merge_summarizes_and_inserts_drift_block() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let child = register_context_with_model(&d, Some("child"), Some(parent), principal, &["distill"]);
        d.block_store()
            .create_document(parent, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .create_document(child, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block(
                child,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "child material to distill",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .unwrap();

        d.kernel().llm().write().await.register(
            "mock",
            Arc::new(Provider::Mock(MockClient::new("MERGE-SUMMARY"))),
        );

        let c = performer_caller(&d, child);
        let result = d.dispatch(&[s("drift"), s("merge")], &c).await;
        assert!(result.is_ok(), "drift merge failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(parent).unwrap();
        let drift_block = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift);
        assert!(
            drift_block.is_some(),
            "drift merge must insert a Drift block into the parent context: {blocks:?}"
        );
        assert!(
            drift_block.unwrap().content.contains("MERGE-SUMMARY"),
            "drift block should carry the LLM's distilled summary: {:?}",
            drift_block.unwrap().content
        );
    }

    /// The requester/performer split for `drift merge`: the merging
    /// context's performer authors the landed drift block in the parent,
    /// not the connection that requested the merge.
    #[tokio::test]
    async fn drift_merge_block_carries_the_performer_not_the_requester() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let parent = register_context(&d, Some("perf-merge-parent"), None, owner);
        let child = register_context_with_model(&d, Some("perf-merge-child"), Some(parent), owner, &["distill"]);
        d.block_store()
            .create_document(parent, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .create_document(child, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block(
                child,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "child material to distill",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .unwrap();

        d.kernel().llm().write().await.register(
            "mock",
            Arc::new(Provider::Mock(MockClient::new("MERGE-SUMMARY-PERF"))),
        );

        let performer = PrincipalId::new();
        let c = performer_caller_as(&d, child, performer).with_actor(performer, None);
        assert_ne!(
            c.inv.principal_id, c.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        let result = d.dispatch(&[s("drift"), s("merge")], &c).await;
        assert!(result.is_ok(), "drift merge failed: {}", result.message());

        let blocks = d.block_store().block_snapshots(parent).unwrap();
        let drift_block = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("drift merge must insert a Drift block into the parent context");
        assert_eq!(
            drift_block.author(),
            performer,
            "merged drift must carry the performer, not the requester"
        );
        assert_ne!(drift_block.author(), c.inv.principal_id);
    }


    #[tokio::test]
    async fn drift_push_missing_content() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("x"), None, principal);
        let _dst = register_context(&d, Some("y"), None, principal);

        let c = performer_caller(&d, ctx);
        let result = d.dispatch(&[s("drift"), s("push"), s("y")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("requires content"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_push_missing_content_suggests_summarize() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("x"), None, principal);
        let _dst = register_context(&d, Some("y"), None, principal);

        let c = performer_caller(&d, ctx);
        let result = d.dispatch(&[s("drift"), s("push"), s("y")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("--summarize"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_push_summarize_empty_context_error() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("src"), None, principal);
        let _dst = register_context(&d, Some("dst"), None, principal);

        // Create empty document for source
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, ctx);
        let result = d
            .dispatch(&[s("drift"), s("push"), s("dst"), s("--summarize")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("no blocks"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_flush_delivers_to_existing_document() {
        // Verify the basic flush path works and requeues on missing document
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let src = register_context(&d, Some("sender"), None, principal);
        let _dst_no_doc = register_context(&d, Some("nodoc"), None, principal);

        let c = performer_caller(&d, src);

        // Stage to a context WITHOUT a document — insertion will fail at flush
        d.dispatch(
            &[
                s("drift"),
                s("push"),
                s("--stage"),
                s("nodoc"),
                s("will fail"),
            ],
            &c,
        )
        .await;

        // Reject the target acceptance on the first flush so it requeues.
        d.block_store().arm_accept_fault(1);
        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush: {}", result.message());
        assert!(
            result.message().contains("requeued"),
            "msg: {}",
            result.message()
        );

        // The item should be back in the queue
        let result = d.dispatch(&[s("drift"), s("queue")], &c).await;
        assert!(
            result.message().contains("will fail"),
            "queue: {}",
            result.message()
        );

        // Now flush again without the fault; the persisted document accepts it.
        let result = d.dispatch(&[s("drift"), s("flush")], &c).await;
        assert!(result.is_ok(), "flush2: {}", result.message());
        assert!(
            result.message().contains("flushed 1 drift"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn drift_notify_to_non_console_stays_unheld_and_validates_priority() {
        let h = root_house().await;
        // Invalid priority fails loudly before writing anything.
        let bad = h
            .d
            .dispatch(
                &[
                    s("drift"),
                    s("notify"),
                    s("console"),
                    s("--priority"),
                    s("scream"),
                    s("hello"),
                ],
                &seat(h.lane, h.coder),
            )
            .await;
        assert!(!bad.is_ok(), "invalid priority must fail loudly");
        assert!(bad.message().contains("scream"), "got: {}", bad.message());

        // Valid notify into a non-console still delivers unheld.
        let ok = h
            .d
            .dispatch(
                &[
                    s("drift"),
                    s("notify"),
                    s("lane"),
                    s("--priority"),
                    s("high"),
                    s("--category"),
                    s("review"),
                    s("--title"),
                    s("Astra"),
                    s("PR is green"),
                ],
                &seat(h.console, h.rootbot),
            )
            .await;
        assert!(ok.is_ok(), "notify failed: {}", ok.message());
        assert!(ok.message().contains("notified → lane"), "got: {}", ok.message());

        let blocks = h.d.block_store().block_snapshots(h.lane).unwrap();
        let notif = blocks
            .iter()
            .find(|b| b.drift_kind == Some(DriftKind::Notification))
            .expect("notification drift block must land in lane");
        assert!(!notif.is_held_drift() && !notif.excluded, "notification drift to a non-console must not be held");
        assert!(notif.content.contains("priority=high"), "got: {}", notif.content);
        assert!(notif.content.contains("PR is green"), "got: {}", notif.content);
        assert!(approval_ledger::ask::list_pending(h.d.kernel_db().lock().conn_for_ledger()).unwrap().is_empty());
    }

    /// An ordinary drift into the root console (`characters.root_ctx`) is held
    /// like the legacy `console_ctx` console: pending, excluded, not offered
    /// to a running turn, and an ask waits for the person.
    #[tokio::test]
    async fn non_notification_drift_into_root_ctx_console_is_held_and_starts_no_turn() {
        let h = root_house().await;
        let turns = h.d.kernel().turns();
        let lease = turns.begin(h.root);
        turns.open_ingress(h.root, lease.id(), lease.interrupt());
        let mut requested = h.d.kernel().turn_flows().subscribe("turn.requested");
        let result = h.d.dispatch(&[s("drift"), s("push"), s("ann"), s("for the human console")], &seat(h.lane, h.coder)).await;
        assert!(result.is_ok(), "push failed: {}", result.message());
        assert!(result.message().contains("held"), "the sender learns it is held: {}", result.message());
        let drift = drift_in(&h.d, h.root);
        assert!(drift.is_held_drift() && drift.excluded, "{drift:?}");
        assert!(turns.close_ingress(h.root, lease.id()).is_empty(), "a held drift is not offered");
        assert!(requested.try_recv().is_none(), "no turn is requested");
        let ask = drift_ask(&h.d);
        assert_eq!(ask.origin, approval_ledger::types::Origin::Drift);
        assert_eq!(ask.context_id, h.root.as_bytes().to_vec());
        assert_eq!(ask.reviewer_id.as_deref(), Some(h.ann.as_bytes().as_slice()));
        drop(lease);
    }

    /// User- or worker-authored `kj drift notify` into either console kind is
    /// held like other correspondence, including from a privileged script
    /// caller: pending and excluded, no offer before acceptance, and no drift
    /// rc. It opens an ask for the human reviewer and starts no turn.
    #[tokio::test]
    async fn notification_drift_into_both_consoles_holds_without_offer_or_drift_rc() {
        for (label, target_is_root, privileged, user_sender) in [
            ("console", false, false, false),
            ("ann", true, true, false),
            ("console", false, false, true),
        ] {
            let h = root_house().await;
            install_rc_script_file(&h.d, "/config/rc/kohai/drift/S00-marker.kai",
                "kj block create --role system --kind text --content CONSOLE-NOTIFY-RC").await;
            install_rc_script_file(&h.d, "/config/rc/person/drift/S00-marker.kai",
                "kj block create --role system --kind text --content CONSOLE-NOTIFY-RC").await;
            let target = if target_is_root { h.root } else { h.console };
            let turns = h.d.kernel().turns();
            let lease = turns.begin(target);
            turns.open_ingress(target, lease.id(), lease.interrupt());
            let mut requested = h.d.kernel().turn_flows().subscribe("turn.requested");
            let mut caller = if user_sender {
                // A person in their own root console sends the notification.
                seat(h.root, h.ann)
            } else {
                seat(h.lane, h.coder)
            };
            caller.privileged = privileged;
            let result = h.d.dispatch(
                &[
                    s("drift"), s("notify"), s(label),
                    s("--priority"), s("high"), s("--category"), s("review"),
                    s("--title"), s("Astra"), s("Sensitive body that must stay off prompt"),
                ],
                &caller,
            ).await;
            assert!(result.is_ok(), "{label}/{privileged}: {}", result.message());
            assert!(result.message().contains("held") && !result.message().contains("notified →"),
                "{label}/{privileged}: {}", result.message());
            let drift = drift_in(&h.d, target);
            assert_eq!(drift.drift_kind, Some(DriftKind::Notification));
            assert!(drift.is_held_drift() && drift.excluded, "{label}/{privileged}: {drift:?}");
            assert!(turns.close_ingress(target, lease.id()).is_empty(), "{label}/{privileged}: no pre-acceptance offer");
            assert!(requested.try_recv().is_none(), "{label}/{privileged}: no wake");
            let blocks = h.d.block_store().block_snapshots(target).unwrap();
            assert!(!blocks.iter().any(|b| b.content.contains("CONSOLE-NOTIFY-RC")),
                "{label}/{privileged}: drift rc ran before acceptance");
            let ask = drift_ask(&h.d);
            assert_eq!(ask.origin, approval_ledger::types::Origin::Drift);
            assert_eq!(ask.context_id, target.as_bytes().to_vec());
            assert_eq!(ask.reviewer_id.as_deref(), Some(h.ann.as_bytes().as_slice()));
            assert_eq!(h.d.kernel_db().lock().approval_drift_block(&ask.request_id).unwrap(), Some(drift.id));
            drop(lease);
        }
    }

    /// A privileged rc script caller's `kj drift notify` into a console is
    /// held exactly like a worker's.
    #[tokio::test]
    async fn notification_from_privileged_rc_script_into_console_holds() {
        let h = root_house().await;
        install_rc_script_file(&h.d, "/config/rc/kohai/tick/S00-notify.kai",
            &format!("kj drift notify {} --priority high 'script notice'", h.console.to_hex())).await;
        let admission = h.d.kernel().admit_context(h.lane).unwrap();
        let caller = crate::kj::KjCaller::new(crate::invocation::Invocation::new(
            PrincipalId::system(), Some(h.lane), kaijutsu_types::SessionId::new(),
        ));
        let result = crate::rc::run(
            &h.d,
            crate::rc::RcInvocation::new(crate::rc::VERB_TICK, &admission, &caller.cancel),
            &caller,
        ).await;
        assert!(result.is_ok(), "rc script notification failed: {result:?}");
        let drift = h.d.block_store().block_snapshots(h.console).unwrap().into_iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .unwrap_or_else(|| panic!("no drift; lane blocks: {:#?}", h.d.block_store().block_snapshots(h.lane).unwrap()));
        assert!(drift.is_held_drift() && drift.excluded, "{drift:?}");
        assert!(drift.content.contains("script notice"), "{}", drift.content);
        assert_eq!(approval_ledger::ask::list_pending(h.d.kernel_db().lock().conn_for_ledger()).unwrap().len(), 1);
    }

    /// An allowed held notification releases once without waking a turn; a
    /// denied one never delivers to a turn or the prompt.
    #[tokio::test]
    async fn held_notification_allow_delivers_once_without_wake_and_deny_never_delivers() {
        for (verb, released) in [("allow", true), ("deny", false)] {
            let h = root_house().await;
            h.d.kernel().start_approval_delivery().unwrap();
            let turns = h.d.kernel().turns();
            let lease = turns.begin(h.console);
            turns.open_ingress(h.console, lease.id(), lease.interrupt());
            let mut requested = h.d.kernel().turn_flows().subscribe("turn.requested");
            let notified = h.d.dispatch(
                &[s("drift"), s("notify"), s("console"), s("--priority"), s("high"), s("--title"), s("Astra"), s(verb)],
                &seat(h.lane, h.coder),
            ).await;
            assert!(notified.is_ok(), "{verb}: {}", notified.message());
            assert!(notified.message().contains("held"), "{verb}: {}", notified.message());
            let ask = drift_ask(&h.d);
            let answered = h.d.dispatch(&[s("ledger"), s(verb), ask.request_id.clone()], &human_seat(&h.d, h.console, h.ann)).await;
            assert!(answered.is_ok(), "{verb}: {}", answered.message());
            let drift = settled(&h.d, h.console).await;
            assert_eq!(drift.status, kaijutsu_types::Status::Done);
            assert_eq!(drift.excluded, !released, "{verb}: {drift:?}");
            if released {
                // Replaying the settled answer must not deliver the block twice.
                let _ = settle_drift_answer(h.d.kernel(), &ask.request_id, true);
            }
            let offered = turns.close_ingress(h.console, lease.id());
            let deliveries = offered.iter().filter(|input| input.block == drift.id).count();
            assert_eq!(deliveries, usize::from(released), "{verb}: {offered:?}");
            assert!(requested.try_recv().is_none(), "{verb}: no wake");
            drop(lease);
        }
    }

    /// Notification drifts into the root console are held and start no turn.
    #[tokio::test]
    async fn notification_drift_into_root_ctx_console_is_held_and_starts_no_turn() {
        let h = root_house().await;
        let mut requested = h.d.kernel().turn_flows().subscribe("turn.requested");
        let result = h.d.dispatch(
            &[s("drift"), s("notify"), s("ann"), s("--priority"), s("high"), s("--title"), s("Astra"), s("PR is green")],
            &seat(h.lane, h.coder),
        ).await;
        assert!(result.is_ok(), "notify failed: {}", result.message());
        assert!(result.message().contains("held"), "{}", result.message());
        let drift = drift_in(&h.d, h.root);
        assert_eq!(drift.drift_kind, Some(DriftKind::Notification));
        assert!(drift.is_held_drift() && drift.excluded, "{drift:?}");
        assert!(requested.try_recv().is_none(), "no turn is requested");
        assert_eq!(approval_ledger::ask::list_pending(h.d.kernel_db().lock().conn_for_ledger()).unwrap().len(), 1);
    }

    /// Startup reconciliation includes root consoles (`root_ctx`), not only
    /// legacy `console_ctx` consoles, when dismissing an orphan held drift.
    #[test]
    fn an_orphan_held_drift_stays_private_when_the_root_console_rotates() {
        crate::on_rc_thread(an_orphan_held_drift_stays_private_when_the_root_console_rotates_body);
    }

    async fn an_orphan_held_drift_stays_private_when_the_root_console_rotates_body() {
        let h = root_house_with_dispatcher(test_dispatcher_rc().await);
        h.d.kernel().broker().set_db(h.d.kernel_db().clone()).await;
        let orphan = h.d.block_store().insert_held_drift_block_as(h.root, None, "orphan body", h.lane, None,
            DriftKind::Push, h.coder).unwrap();
        assert_eq!(reconcile_root_held_drifts(h.d.kernel()).unwrap(), 1);
        let drift = h.d.block_store().get_block_snapshot(h.root, &orphan).unwrap().unwrap();
        assert!(!drift.is_held_drift() && drift.excluded, "dismissed and kept: {drift:?}");

        let rotated = h.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &human_seat(&h.d, h.root, h.ann)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let successor = {
            let db = h.d.kernel_db().lock();
            assert!(!db.context_facts(h.root).unwrap().is_root_console);
            db.get_character(h.ann).unwrap().unwrap().root_ctx.unwrap()
        };
        assert_ne!(successor, h.root);
        assert!(h.d.block_store().block_snapshots(successor).unwrap().iter().all(|b| !b.content.contains("orphan body")));
        assert!(strangers_read(h.d.kernel(), h.root, &orphan).is_empty(), "the rotated predecessor leaked the dismissal");
    }

    #[tokio::test]
    async fn refusing_the_dismissal_record_leaves_the_drift_held_in_storage() {
        let h = root_house().await;
        let orphan = h.d.block_store().insert_held_drift_block_as(h.root, None, "orphan body", h.lane, None,
            DriftKind::Push, h.coder).unwrap();
        h.d.kernel_db().lock().conn_for_test_mut().execute_batch(
            "CREATE TEMP TRIGGER refuse_dismissal BEFORE INSERT ON dismissed_held_drifts
             BEGIN SELECT RAISE(ABORT, 'fixture refused the dismissal record'); END;",
        ).unwrap();
        let error = reconcile_root_held_drifts(h.d.kernel()).unwrap_err();
        assert!(error.contains("fixture refused the dismissal record"), "{error}");

        let dir = tempfile::tempdir().unwrap();
        let fresh = restarted(&h.d, dir.path()).await;
        fresh.blocks().load_one_from_db(h.root).unwrap();
        let drift = fresh.blocks().get_block_snapshot(h.root, &orphan).unwrap().unwrap();
        assert!(drift.is_held_drift() && drift.excluded, "failed settlement did not commit: {drift:?}");
        assert!(strangers_read(&fresh, h.root, &orphan).is_empty());
    }
}

/// Format a bracketed metadata line for notification drifts so external
/// subscribers (such as `kaijutsu-notify`) can parse priority, category, ask
/// link, and title unambiguously. Always emitted (even for default fields) so
/// body text on line 1 can never be interpreted as control metadata.
fn format_notify_header(
    priority: &str,
    category: &str,
    ask_id: Option<&str>,
    title: Option<&str>,
) -> String {
    let mut parts = vec![
        format!("priority={priority}"),
        format!("category={category}"),
    ];
    if let Some(ask) = ask_id.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("ask={ask}"));
    }
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        let safe = t.replace(['\n', '\r', ']'], " ");
        parts.push(format!("title={safe}"));
    }
    format!("[notify {}]", parts.join(" "))
}
