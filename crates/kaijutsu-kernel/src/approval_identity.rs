//! Resolve approval reviewers from the supervisor edge (`docs/approval-identity.md`).

use kaijutsu_types::{ContextId, PrincipalId};

use crate::kernel::Kernel;
use crate::kernel_db::{ReviewFrom, ReviewQuery};
use crate::llm::CharacterIdentity;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewSource {
    /// The holder of the nearest supervisor context that is not the actor
    /// (`docs/approval-identity.md`, "The supervisor edge and routing").
    Supervisor,
    /// The climb reached a context with no supervisor and the actor is a live
    /// root character: it confirms its own statement.
    SelfConfirmation,
    /// A non-root actor acts in a root context, and the live root that holds
    /// it reviews.
    TopHolder,
}

impl ReviewSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supervisor => "supervisor",
            Self::SelfConfirmation => "self_confirmation",
            Self::TopHolder => "top_holder",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedContextReview {
    pub reviewer: CharacterIdentity,
    pub source: ReviewSource,
}

impl Kernel {
    /// Resolve this context's reviewer for its own configured performer
    /// (`played_by`). A context with no performer has no actor to route for;
    /// that is an error, not a guess.
    pub async fn resolve_context_review(
        &self,
        context_id: ContextId,
    ) -> Result<ResolvedContextReview, String> {
        let row = self.kernel_db().lock().get_context(context_id)
            .map_err(|error| format!("could not read context review assignment: {error}"))?
            .ok_or_else(|| format!("no such context: {context_id}"))?;
        let Some(performer) = row.performer else {
            return Err(format!(
                "no reviewer: context {} has no performer, so there is no actor to route for",
                context_id.short()
            ));
        };
        self.resolve_review(ReviewFrom::Context(context_id), performer)
    }

    /// Resolve `context_id`'s reviewer for `actor` specifically, rather than
    /// the context's own configured performer — needed where the actor
    /// performing this particular invocation is not the context's
    /// `played_by`, e.g. a human's direct shell command in a context with no
    /// model performer set (`docs/approval-identity.md`, "Three identities").
    pub async fn resolve_context_review_for(
        &self,
        context_id: ContextId,
        actor: PrincipalId,
    ) -> Result<ResolvedContextReview, String> {
        self.resolve_review(ReviewFrom::Context(context_id), actor)
    }

    /// Require a model performer to differ from its resolved reviewer, for a
    /// context that exists or one about to be written under a supervisor.
    pub async fn validate_model_review_assignment(
        &self,
        from: ReviewFrom,
        performer: PrincipalId,
    ) -> Result<ResolvedContextReview, String> {
        let review = self.resolve_review(from, performer)?;
        if review.reviewer.principal_id == performer {
            return Err("the performer cannot review its own work; assign a different reviewer".into());
        }
        Ok(review)
    }

    /// The one place the kernel asks [`crate::kernel_db::KernelDb::route_review`]
    /// for a reviewer and checks the answer names a live character.
    fn resolve_review(&self, from: ReviewFrom, actor: PrincipalId) -> Result<ResolvedContextReview, String> {
        let routed = self.kernel_db().lock().route_review(ReviewQuery { from, actor, past: None, confirm_at_top: true })
            .map_err(|error| error.to_string())?;
        self.review_from_routed(routed)
    }

    /// The reviewer a routing answer names, as a live character, with where
    /// the answer came from.
    pub(crate) fn review_from_routed(&self, routed: crate::kernel_db::EffectiveReviewer) -> Result<ResolvedContextReview, String> {
        let source = match routed {
            crate::kernel_db::EffectiveReviewer::Assigned(_) => ReviewSource::Supervisor,
            crate::kernel_db::EffectiveReviewer::SelfConfirmation(_) => ReviewSource::SelfConfirmation,
            crate::kernel_db::EffectiveReviewer::TopHolder(_) => ReviewSource::TopHolder,
        };
        let reviewer = self.live_character(routed.reviewer(), "reviewer")?;
        Ok(ResolvedContextReview { reviewer, source })
    }

    fn live_character(&self, principal: PrincipalId, purpose: &str) -> Result<CharacterIdentity, String> {
        let character = self.kernel_db().lock().get_character(principal)
            .map_err(|error| format!("could not resolve {purpose}: {error}"))?
            .ok_or_else(|| format!("the assigned {purpose} {principal} has no character sheet"))?;
        if character.retired_at.is_some() {
            return Err(format!("the assigned {purpose} '{}' is retired", character.name));
        }
        Ok(CharacterIdentity { principal_id: character.principal_id, name: character.name })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_store::shared_block_store;
    use crate::kernel_db::{ContextRow, KernelDb};
    use std::path::Path;
    use std::sync::Arc;

    async fn kernel_with_characters(names: &[&str]) -> (Kernel, Vec<PrincipalId>) {
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let ids = names.iter().map(|name| {
            let principal_id = PrincipalId::new();
            db.lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None, principal_id, name: (*name).to_string(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false }).unwrap();
            principal_id
        }).collect();
        let kernel = Kernel::new("approval-test", Path::new("/tmp"), shared_block_store(PrincipalId::system()), db).await;
        (kernel, ids)
    }

    /// A live context under `senpai`, played by `played_by`.
    fn context(kernel: &Kernel, label: &str, supervisor: Option<ContextId>, played_by: Option<PrincipalId>) -> ContextId {
        let context_id = ContextId::new();
        let db = kernel.kernel_db().lock();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        db.insert_context_with_document(&ContextRow {
            context_id, label: Some(label.into()), system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64, created_by: PrincipalId::system(),
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None, preset_id: None,
            concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None,
            origin_host: None, performer: None, supervisor_ctx: None, persona: None, board_id: None,
        }, ws).unwrap();
        if let Some(performer) = played_by {
            db.update_performer(context_id, Some(performer)).unwrap();
        }
        if let Some(supervisor) = supervisor {
            db.set_context_supervisor(context_id, Some(supervisor)).unwrap();
        }
        context_id
    }

    #[tokio::test]
    async fn a_root_console_confirms_its_root_and_refuses_anyone_else() {
        let (kernel, ids) = kernel_with_characters(&["ann", "coder"]).await;
        let top = context(&kernel, "top", None, Some(ids[0]));
        let error = kernel.resolve_context_review_for(top, ids[1]).await.unwrap_err();
        assert!(error.contains("coder") && error.contains("top") && error.contains("root"), "{error}");
        assert!(kernel.resolve_context_review_for(top, ids[0]).await.is_err(), "ann is not a root yet");
        kernel.kernel_db().lock().update_character_root(ids[0], true).unwrap();
        let review = kernel.resolve_context_review_for(top, ids[0]).await.unwrap();
        assert_eq!((review.reviewer.principal_id, review.source), (ids[0], ReviewSource::SelfConfirmation));
        let review = kernel.resolve_context_review(top).await.unwrap();
        assert_eq!((review.reviewer.principal_id, review.source), (ids[0], ReviewSource::SelfConfirmation), "its own performer routes the same way");

        let bare = context(&kernel, "bare", None, None);
        let error = kernel.resolve_context_review(bare).await.unwrap_err();
        assert!(error.contains("no performer"), "a context nobody plays has no actor to route for: {error}");
        let error = kernel.resolve_context_review_for(bare, ids[0]).await.unwrap_err();
        assert!(error.contains("bare") && error.contains("no supervisor"), "a top that is no root console has nobody above it, even for a root: {error}");
    }

    #[tokio::test]
    async fn the_supervisors_holder_reviews_and_a_retired_or_unnamed_holder_refuses() {
        let (kernel, ids) = kernel_with_characters(&["ann", "lead", "coder"]).await;
        let [ann, lead, coder] = ids.as_slice() else { unreachable!() };
        kernel.kernel_db().lock().update_character_root(*ann, true).unwrap();
        let root = context(&kernel, "ann", None, Some(*ann));
        let seat = context(&kernel, "lead-seat", Some(root), Some(*lead));
        let lane = context(&kernel, "coder-lane", Some(seat), Some(*coder));
        let review = kernel.resolve_context_review(lane).await.unwrap();
        assert_eq!((review.reviewer.principal_id, review.source), (*lead, ReviewSource::Supervisor));
        let review = kernel.resolve_context_review_for(seat, *lead).await.unwrap();
        assert_eq!((review.reviewer.principal_id, review.source), (*ann, ReviewSource::Supervisor));

        kernel.kernel_db().lock().conn_for_ledger().execute(
            "UPDATE characters SET retired_at = 1 WHERE principal_id = ?1", [lead.as_bytes().as_slice()],
        ).unwrap();
        let error = kernel.resolve_context_review(lane).await.unwrap_err();
        assert!(error.contains("lead") && error.contains("retired"), "{error}");

        // A supervisor with no performer is climbed past: the child below it
        // answers to the performer above it.
        let unheld = context(&kernel, "unheld", Some(root), None);
        let child = context(&kernel, "child-of-unheld", Some(unheld), Some(*coder));
        let review = kernel.resolve_context_review(child).await.unwrap();
        assert_eq!((review.reviewer.principal_id, review.source), (*ann, ReviewSource::Supervisor));
    }

    #[tokio::test]
    async fn a_root_resolves_but_is_never_a_model_performer() {
        let (kernel, ids) = kernel_with_characters(&["ann", "lead", "coder"]).await;
        let [ann, lead, coder] = ids.as_slice() else { unreachable!() };
        kernel.kernel_db().lock().update_character_root(*ann, true).unwrap();
        let root = context(&kernel, "ann", None, Some(*ann));
        let seat = context(&kernel, "lead-seat", Some(root), Some(*lead));
        assert!(kernel.validate_model_review_assignment(ReviewFrom::Supervisor(seat), *coder).await.is_ok());
        // The performer is the holder of its own supervisor: the climb goes past it.
        let review = kernel.validate_model_review_assignment(ReviewFrom::Supervisor(seat), *lead).await.unwrap();
        assert_eq!(review.reviewer.principal_id, *ann);
        // A model acting in a root's console is reviewed by that root, and the
        // source says so.
        let review = kernel.resolve_context_review_for(root, *coder).await.unwrap();
        assert_eq!((review.reviewer.principal_id, review.source), (*ann, ReviewSource::TopHolder));
        // A root confirms its own direct statements, but is never a model performer.
        assert!(kernel.resolve_context_review_for(root, *ann).await.is_ok());
        let error = kernel.validate_model_review_assignment(ReviewFrom::Context(root), *ann).await.unwrap_err();
        assert!(error.contains("cannot review its own work"), "{error}");
    }

    #[tokio::test]
    async fn gate_routes_new_asks_to_the_current_supervisor_not_a_running_turns_snapshot() {
        use crate::kj::{gate, gate_policy, test_helpers};
        let dispatcher = test_helpers::test_dispatcher().await;
        let ann = test_helpers::test_reviewer_principal();
        let lead = PrincipalId::new();
        let coder = PrincipalId::new();
        {
            let db = dispatcher.kernel_db().lock();
            for (principal_id, name) in [(ann, "ann"), (lead, "lead"), (coder, "coder")] {
                if db.get_character(principal_id).unwrap().is_none() {
                    db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                        principal_id, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                    }).unwrap();
                }
            }
        }
        let root = test_helpers::register_root_context(&dispatcher);
        let seat = test_helpers::register_context(&dispatcher, Some("lead-seat"), Some(root), ann);
        let context = test_helpers::register_context(&dispatcher, Some("coder-work"), Some(seat), ann);
        {
            let db = dispatcher.kernel_db().lock();
            db.assign_test_review(seat, Some(lead), None).unwrap();
            db.assign_test_review(context, Some(coder), None).unwrap();
        }
        let before = dispatcher.kernel().resolve_context_review(context).await.unwrap();
        assert_eq!(before.reviewer.principal_id, lead);
        let stale_caller = test_helpers::caller_with_context(context).with_actor(coder, Some(lead));
        dispatcher.kernel_db().lock().set_context_supervisor(context, Some(root)).unwrap();
        let spec = || gate::GateSpec {
            publishes_pair: false, tool_call: None, origin: approval_ledger::types::Origin::Hook,
            instance: "builtin.test".into(), tool: "approval-policy-test".into(), hook_id: None,
            description: "review work after the senpai changed".into(), authorized_label: "work".into(),
            statements: vec![gate::GatedStatement {
                rendered: "work".into(), statement_kind: "test".into(), vars: vec![], source_index: None,
            }], exec_source: None, exec_stdin: None, planned: vec![],
        };
        let result = gate::run_gate(dispatcher.kernel(), &stale_caller, spec(), dispatcher.kernel().ledger_flows(), &gate_policy::no_config()).await;
        let request = result.ask.expect("new ask is routed after the move");
        let row = dispatcher.kernel_db().lock().get_approval(&request.request_id).unwrap().unwrap();
        assert_eq!(row.reviewer_id.as_deref(), Some(ann.as_bytes().as_slice()));
        assert_eq!(row.actor_id.as_deref(), Some(coder.as_bytes().as_slice()));

        let unknown = test_helpers::caller_with_context(ContextId::new()).with_actor(coder, Some(lead));
        let result = gate::run_gate(dispatcher.kernel(), &unknown, spec(), dispatcher.kernel().ledger_flows(), &gate_policy::no_config()).await;
        assert!(result.ask.is_none(), "a missing context must not use the stale caller's reviewer");
        assert_eq!(dispatcher.kernel_db().lock().list_pending_asks().unwrap().len(), 1);
    }
}
