//! Held-post review: who decides, the ask, and settling its answer.

use super::*;

/// Settle an answered `Origin::Board` ask: an allow releases the held post
/// (`Status::Done`, `excluded = false`, emitting `StatusChanged` for the
/// semantic index and updating `board_topics.last_post_at`), while a denial or
/// cancellation dismisses it (`Status::Done`, keeping `excluded = true`).
/// Idempotent if already settled.
pub(crate) fn settle_board_post_answer(
    kernel: &crate::Kernel,
    request_id: &str,
    allowed: bool,
) -> Result<(), String> {
    let post = kernel
        .kernel_db()
        .lock()
        .approval_board_post(request_id)
        .map_err(|e| format!("could not read the board ask's post: {e}"))?
        .ok_or_else(|| format!("board ask {request_id} records no post"))?;
    let blocks = kernel.blocks();
    if !blocks.contains(post.document_id) {
        blocks
            .load_one_from_db(post.document_id)
            .map_err(|e| format!("could not load topic {}: {e}", post.document_id.short()))?;
    }
    let held = blocks
        .get_block_snapshot(post.document_id, &post.block_id)
        .map_err(|e| format!("could not read the board post block: {e}"))?
        .is_some_and(|b| b.status == Status::Pending && b.excluded);
    if held {
        blocks
            .settle_held_board_post(post.document_id, &post.block_id, allowed)
            .map_err(|e| format!("could not settle the held board post: {e}"))?;
    }
    if allowed {
        refresh_topic_post_count(kernel, post.document_id, Some(now_millis() as i64))?;
    }
    kernel
        .kernel_db()
        .lock()
        .redeem_ask(request_id)
        .map_err(|e| format!("could not spend the board ask's answer: {e}"))?;
    Ok(())
}

impl KjDispatcher {
    /// Turn an admitted write into its landing: direct, or held with the
    /// reviewer its ask routes to.
    pub(super) fn write_decision(
        &self,
        admit: Admit,
        board: &BoardRow,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<WriteDecision, String> {
        #[cfg(feature = "actor-delivery")]
        if db.actor_board_owner(board.board_id).map_err(|e| e.to_string())?.is_some() {
            return match admit {
                Admit::Direct => Ok(WriteDecision::PublishActor),
                Admit::Hold => Err("an actor board post cannot be held for character review".into()),
            };
        }
        match admit {
            Admit::Direct => Ok(WriteDecision::PublishDirect),
            Admit::Hold => Ok(WriteDecision::HoldForReview {
                reviewer: self.resolve_board_reviewer(board, caller, db)?,
            }),
        }
    }

    /// Resolve who reviews a held post on `board`: the board's live owning
    /// character (when distinct from the caller), otherwise its supervisor chain,
    /// otherwise the caller's supervisor chain, otherwise any live root character.
    pub(super) fn resolve_board_reviewer(
        &self,
        board: &BoardRow,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<PrincipalId, String> {
        if let Some(owner_id) = board.owner_character {
            if owner_id != caller.inv.actor_id
                && db
                    .get_character(owner_id)
                    .map_err(|e| e.to_string())?
                    .is_some_and(|c| c.retired_at.is_none())
            {
                return Ok(owner_id);
            }
            // Owner is retired or is the caller themselves: climb from any live
            // context performed by the owner.
            let contexts = db.list_active_contexts().map_err(|e| e.to_string())?;
            for ctx in contexts.iter().filter(|c| c.performer == Some(owner_id)) {
                if let Ok(route) = db.route_review(crate::kernel_db::ReviewQuery::ask(
                    ctx.context_id,
                    caller.inv.actor_id,
                )) {
                    let reviewer = route.reviewer();
                    if reviewer != caller.inv.actor_id {
                        return Ok(reviewer);
                    }
                }
            }
        } else {
            // Context board: first live owning context's performer or its supervisor.
            let owners = db
                .contexts_for_board(board.board_id)
                .map_err(|e| e.to_string())?;
            for ctx in owners.iter().filter(|c| !c.is_archived()) {
                if let Some(perf) = ctx.performer
                    && perf != caller.inv.actor_id
                    && db
                        .get_character(perf)
                        .map_err(|e| e.to_string())?
                        .is_some_and(|c| c.retired_at.is_none())
                {
                    return Ok(perf);
                }
                if let Ok(route) = db.route_review(crate::kernel_db::ReviewQuery::ask(
                    ctx.context_id,
                    caller.inv.actor_id,
                )) {
                    let reviewer = route.reviewer();
                    if reviewer != caller.inv.actor_id {
                        return Ok(reviewer);
                    }
                }
            }
        }

        if let Some(ctx_id) = caller.inv.context_id
            && let Ok(route) =
                db.route_review(crate::kernel_db::ReviewQuery::ask(ctx_id, caller.inv.actor_id))
        {
            let reviewer = route.reviewer();
            if reviewer != caller.inv.actor_id {
                return Ok(reviewer);
            }
        }

        if let Some(root) = db
            .list_characters(false)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|c| c.is_live_root() && c.principal_id != caller.inv.actor_id)
        {
            return Ok(root.principal_id);
        }

        Err(format!(
            "no live reviewer is available for board '{}'; ensure its owner or a live root character exists",
            format_board_label(db, board.board_id)
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_board_post_ask(
        &self,
        board: &BoardRow,
        board_label: &str,
        document_id: ContextId,
        slug: &str,
        topic_title: &str,
        block_id: BlockId,
        content: &str,
        verb: &str,
        caller: &KjCaller,
        reviewer: PrincipalId,
    ) -> Result<String, String> {
        use approval_ledger::types::{NewAsk, NewOption, Origin};
        let preview = backref_preview(content);
        let request_id = {
            let db = self.kernel_db().lock();
            let ask = NewAsk {
                context_id: document_id.as_bytes().to_vec(),
                actor_id: caller.inv.actor_id.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(),
                principal_id: caller.inv.principal_id.as_bytes().to_vec(),
                origin: Origin::Board,
                instance: Some("builtin.kj".into()),
                tool: Some(format!("board.{verb}")),
                hook_id: None,
                description: format!(
                    "board {verb} on '{board_label}/{slug}' (\"{topic_title}\"): {preview}"
                ),
                statements: vec![],
                authorized_label: None,
                rc_run_id: None,
                expires_at: None,
                options: vec![
                    NewOption {
                        option_id: "allow_once".into(),
                        label: "Publish post".into(),
                        kind: "allow_once".into(),
                    },
                    NewOption {
                        option_id: "deny".into(),
                        label: "Dismiss".into(),
                        kind: "deny".into(),
                    },
                ],
                signals: vec![],
                cwd: None,
                exec_source: None,
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![],
            };
            db.create_approval_ask_recorded(&ask, false, |conn, request| {
                crate::kernel_db::record_approval_board_post(
                    conn,
                    request,
                    document_id,
                    &block_id,
                    board.board_id,
                )
            })
            .map_err(|e| format!("could not record the ask: {e}"))?
        };
        crate::kj::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
        Ok(request_id)
    }
}

pub(super) enum WriteDecision {
    PublishDirect,
    #[cfg(feature = "actor-delivery")]
    PublishActor,
    HoldForReview { reviewer: PrincipalId },
}

impl WriteDecision {
    pub(super) fn records_topic(&self) -> bool {
        #[cfg(feature = "actor-delivery")]
        if matches!(self, Self::PublishActor) { return true; }
        false
    }
}
