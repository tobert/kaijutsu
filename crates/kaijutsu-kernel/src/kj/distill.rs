//! One-shot model calls made on a context's behalf: the distillations of
//! drift, compact forks, rotation and board promotion.

use std::sync::Arc;

use kaijutsu_types::ContextId;

use super::KjDispatcher;
use crate::drift::DEFAULT_DISTILL_INPUT_BYTES;
use crate::kernel::Kernel;
use crate::kernel_db::{ContextEnvRow, KernelDb};

const DRIFT_WORD_TARGET_ENV: &str = "KJ_DRIFT_WORD_TARGET";
const CONTINUATION_WORD_TARGET_ENV: &str = "KJ_CONTINUATION_WORD_TARGET";
const DISTILL_INPUT_BYTES_ENV: &str = "KJ_DISTILL_INPUT_BYTES";
const DEFAULT_DRIFT_WORD_TARGET: usize = 750;
const DEFAULT_CONTINUATION_WORD_TARGET: usize = 1_500;

#[derive(Clone, Copy)]
enum DistillationPurpose {
    DriftBrief,
    Continuation,
    /// The earlier conversation of a context being rotated with `--compact`.
    /// Its instruction is chosen by the rotation, which passes it in.
    Rotation,
    /// A board topic distilled for `kj board promote --summarize`.
    BoardPromote,
}

/// A one-shot call's open `turns` row. Dropped before [`Self::finish`] (the
/// caller dropped the call, or it panicked), it closes the row as cancelled,
/// as a cancelled turn's row is closed, so no row stays running.
pub(super) struct OpenTurnRow {
    pub(super) db: Arc<parking_lot::Mutex<KernelDb>>,
    pub(super) turn_id: kaijutsu_types::TurnId,
    pub(super) open: bool,
}

impl OpenTurnRow {
    pub(super) fn finish(mut self, stop_reason: &str) -> crate::kernel_db::KernelDbResult<()> {
        self.open = false;
        self.db.lock().finish_turn(self.turn_id, kaijutsu_types::now_millis() as i64, stop_reason)
    }
}

impl Drop for OpenTurnRow {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let cancelled = crate::flows::TurnStopReason::Cancelled { immediate: true }.as_str();
        if let Err(error) = self.db.lock().finish_turn(self.turn_id, kaijutsu_types::now_millis() as i64, cancelled) {
            tracing::error!(turn = %self.turn_id, "a dropped one-shot's turn record could not be closed: {error}");
        }
    }
}

impl DistillationPurpose {
    /// The role the call's `turns` row records.
    fn turn_role(self) -> &'static str {
        match self {
            Self::DriftBrief => crate::model_resolution::DISTILL,
            Self::Continuation => "continuation",
            Self::Rotation => "rotation",
            Self::BoardPromote => "board_promote",
        }
    }

    fn word_target_key(self) -> &'static str {
        match self {
            Self::DriftBrief | Self::BoardPromote => DRIFT_WORD_TARGET_ENV,
            Self::Continuation | Self::Rotation => CONTINUATION_WORD_TARGET_ENV,
        }
    }

    fn default_word_target(self) -> usize {
        match self {
            Self::DriftBrief | Self::BoardPromote => DEFAULT_DRIFT_WORD_TARGET,
            Self::Continuation | Self::Rotation => DEFAULT_CONTINUATION_WORD_TARGET,
        }
    }

    async fn load_system_prompt(self, kernel: &Kernel) -> Result<String, String> {
        match self {
            Self::DriftBrief => crate::config_seed::load_distillation_prompt(kernel.vfs().as_ref())
                .await
                .map_err(|e| format!("drift briefing prompt: {e}")),
            Self::Continuation => crate::config_seed::load_continuation_prompt(kernel.vfs().as_ref())
                .await
                .map_err(|e| format!("continuation prompt: {e}")),
            Self::Rotation => Err("a rotation summary runs under an instruction its caller chose".into()),
            Self::BoardPromote => Ok(
                "You are distilling a board topic into a concise, durable markdown knowledge entry. \
                 Preserve concrete decisions, findings, file paths, symbol names, and open questions. \
                 Omit chatter and repetition. Output markdown directly with no preamble."
                    .to_string(),
            ),
        }
    }
}

fn parse_positive_context_env(
    env: &[ContextEnvRow],
    key: &str,
    default: usize,
    context_id: ContextId,
) -> Result<usize, String> {
    let Some(value) = env.iter().find(|row| row.key == key).map(|row| &row.value) else {
        return Ok(default);
    };
    let parsed = value.parse::<usize>().ok().filter(|value| *value > 0);
    parsed.ok_or_else(|| {
        format!(
            "{key}={value:?} in source context {} must be a positive integer",
            context_id.short()
        )
    })
}

impl KjDispatcher {
    /// Summarize a context's blocks via LLM, on the `distill` slot of the
    /// binding the context itself runs on.
    ///
    /// Used by `drift push --summarize`. A binding with no `distill` slot
    /// refuses, naming the character and the fix.
    pub(crate) async fn summarize(
        &self,
        context_id: ContextId,
        directed_prompt: Option<&str>,
    ) -> Result<String, String> {
        self.summarize_for_caller_purpose(
            context_id,
            directed_prompt,
            Some(context_id),
            DistillationPurpose::DriftBrief,
        )
        .await
    }

    /// Summarize a context for compact-fork continuation.
    ///
    /// This is deliberately separate from drift briefing: continuation has a
    /// structured handoff instruction and its own source-context word target.
    /// The forking context's instance pays: its `distill` slot runs it.
    pub(crate) async fn summarize_for_continuation(
        &self,
        context_id: ContextId,
    ) -> Result<String, String> {
        self.summarize_for_caller_purpose(
            context_id,
            None,
            Some(context_id),
            DistillationPurpose::Continuation,
        )
        .await
    }

    /// Summarize `context_id` on the `distill` slot of the CALLER's binding,
    /// which differs from the source for `drift pull`: the caller asked for
    /// the summary and pays for it, so a cheap caller can pull from an
    /// expensive context.
    pub(crate) async fn summarize_for_caller(
        &self,
        context_id: ContextId,
        directed_prompt: Option<&str>,
        caller_context_id: Option<ContextId>,
    ) -> Result<String, String> {
        self.summarize_for_caller_purpose(
            context_id,
            directed_prompt,
            caller_context_id,
            DistillationPurpose::DriftBrief,
        )
        .await
    }

    /// Summarize the earlier conversation of a context being rotated with
    /// `--compact`: the newest of `blocks` that fit `KJ_DISTILL_INPUT_BYTES`,
    /// under `instruction`, on the `distill` slot of the rotated context.
    /// Returns the summary and how many of the oldest turn groups the bound
    /// left out.
    pub(crate) async fn summarize_for_rotation(
        &self,
        context_id: ContextId,
        blocks: Vec<kaijutsu_types::BlockSnapshot>,
        instruction: String,
    ) -> Result<(String, usize), String> {
        self.summarize_blocks_for_purpose(
            context_id,
            blocks,
            None,
            Some(context_id),
            DistillationPurpose::Rotation,
            Some(instruction),
        )
        .await
    }

    /// Summarize a board topic's visible blocks on the caller context's `distill`
    /// slot for `kj board promote --summarize`.
    pub(crate) async fn summarize_board_topic(
        &self,
        caller_context_id: ContextId,
        blocks: Vec<kaijutsu_types::BlockSnapshot>,
        topic_title: &str,
    ) -> Result<String, String> {
        let directed = format!(
            "Distill board topic \"{topic_title}\" into a concise, self-contained knowledge entry."
        );
        self.summarize_blocks_for_purpose(
            caller_context_id,
            blocks,
            Some(&directed),
            Some(caller_context_id),
            DistillationPurpose::BoardPromote,
            None,
        )
        .await
        .map(|(summary, _)| summary)
    }

    async fn summarize_for_caller_purpose(
        &self,
        context_id: ContextId,
        directed_prompt: Option<&str>,
        caller_context_id: Option<ContextId>,
        purpose: DistillationPurpose,
    ) -> Result<String, String> {
        let blocks = self
            .blocks
            .block_snapshots(context_id)
            .map_err(|e| e.to_string())?;
        self.summarize_blocks_for_purpose(context_id, blocks, directed_prompt, caller_context_id, purpose, None)
            .await
            .map(|(summary, _)| summary)
    }

    /// Distill `blocks`, which come from `context_id`: its env sets the word
    /// target and input bound. `instruction` replaces the purpose's own
    /// system instruction. Returns the summary and how many of the oldest
    /// turn groups the input bound left out.
    async fn summarize_blocks_for_purpose(
        &self,
        context_id: ContextId,
        blocks: Vec<kaijutsu_types::BlockSnapshot>,
        directed_prompt: Option<&str>,
        caller_context_id: Option<ContextId>,
        purpose: DistillationPurpose,
        instruction: Option<String>,
    ) -> Result<(String, usize), String> {
        if blocks.is_empty() {
            return Err("context has no blocks to summarize".into());
        }

        let (word_target, input_bytes) = self.distillation_limits(context_id, purpose)?;
        let length_guidance = format!("about {word_target} words");
        let (user_prompt, omitted) = crate::drift::bounded_distillation_prompt(
            &blocks,
            directed_prompt,
            input_bytes,
            Some(&length_guidance),
        )?;
        let system_prompt = match instruction {
            Some(instruction) => instruction,
            None => purpose.load_system_prompt(self.kernel()).await?,
        };

        // The model comes from the `distill` slot of the caller's context and
        // nowhere else. No registry default or the source's model stands in.
        let caller = caller_context_id.unwrap_or(context_id);
        let bound = {
            let db = self.kernel_db().lock();
            crate::model_resolution::role_slot(&db, caller, crate::model_resolution::DISTILL)
                .map_err(|e| format!("could not read the distill slot: {e}"))?
        };
        let bound = match bound {
            crate::model_resolution::RoleSlot::Slot(bound) if bound.is_gate_only() => {
                return Err(crate::model_resolution::NoModel::no_max_tokens(&bound, crate::model_resolution::DISTILL)
                    .refusal_as("cannot distill"));
            }
            crate::model_resolution::RoleSlot::Slot(bound) => bound,
            crate::model_resolution::RoleSlot::None(none) => return Err(none.refusal_as("cannot distill")),
        };
        let max_tokens = bound.request_max_tokens(crate::model_resolution::DISTILL).map_err(|e| e.to_string())?;
        let provider_name = bound.backend.clone();
        let model = bound.slot.model.clone();
        let provider = self.kernel.llm().read().await.get(&provider_name).ok_or_else(|| {
            format!(
                "distillation: backend '{provider_name}' of the distill slot is not registered \
                 (missing key? see `kj backend show '{provider_name}'`)"
            )
        })?;

        // The call is a turn on the caller's context: the caller pays, and a
        // call that cannot be recorded does not run.
        let db = self.kernel_db().clone();
        let performer = db.lock().get_context(caller)
            .map_err(|e| format!("could not read the context that pays for the distillation: {e}"))?
            .and_then(|row| row.performer)
            .ok_or_else(|| format!("cannot distill: context {} has no performer to record the call against", caller.short()))?;
        let turn_id = kaijutsu_types::TurnId::new();
        let row = db.lock().begin_turn(&crate::TurnStart {
            turn_id,
            context_id: caller,
            performer,
            role: purpose.turn_role().to_string(),
            provider: provider_name.clone(),
            model: model.clone(),
            started_at: kaijutsu_types::now_millis() as i64,
        }).map(|()| OpenTurnRow { db: db.clone(), turn_id, open: true })
            .map_err(|e| format!("could not write the distillation's turn record: {e}. The call was not made."))?;

        // The slot's tunables ride on the request; with no effort and no
        // thinking style, the one-shot turns thinking off.
        let slot = &bound.slot;
        let tunables = crate::llm::SlotTunables {
            hosted: Vec::new(),
            max_tokens: None,
            temperature: slot.temperature,
            top_p: slot.top_p,
            effort: slot.effort.clone(),
            thinking_budget: slot.thinking_budget.and_then(|v| u64::try_from(v).ok()),
            thinking_style: slot.thinking_style.clone(),
            verbosity: None,
            reasoning_summary: None, replay_phase: None,
            decide: None,
        };
        let opts = crate::llm::apply_tunables(
            crate::llm::BuildOpts::with_output_limit(&model, max_tokens)
                .with_system(&system_prompt)
                .with_origin(crate::llm::session::Origin::turn(caller, turn_id)),
            &tunables,
        );
        let reply = provider.prompt_with_system(opts, &user_prompt).await;
        // A failed call that reported counts still spent them.
        let (usage, stop_reason) = match &reply {
            Ok(reply) => (
                Some(&reply.usage),
                crate::runtime::llm_stream::turn_stop_reason(reply.stop_reason.as_deref()).as_str(),
            ),
            Err(failed) => (failed.usage.as_ref(), "failed"),
        };
        let recorded = usage.map_or(Ok(()), |usage| {
            crate::runtime::llm_stream::record_turn_spend(
                &db, Some(turn_id), "distill", provider.name(), &model,
                usage.input_tokens, usage.output_tokens, &usage.extra,
            ).map(|_| ())
        });
        let finished = row.finish(stop_reason);
        let record = recorded
            .and(finished)
            .map_err(|e| format!("could not write the distillation's turn record: {e}"));
        if let Err(error) = &record {
            tracing::error!(context = %caller, turn = %turn_id, "{error}");
        }
        let reply = reply.map_err(|e| format!("LLM summarization failed on {provider_name}/{model}: {e}"))?;
        record?;
        Ok((reply.text, omitted))
    }

    fn distillation_limits(
        &self,
        context_id: ContextId,
        purpose: DistillationPurpose,
    ) -> Result<(usize, usize), String> {
        let env = self
            .kernel_db()
            .lock()
            .get_context_env(context_id)
            .map_err(|e| format!("read distillation context_env for {}: {e}", context_id.short()))?;
        let word_target = parse_positive_context_env(
            &env,
            purpose.word_target_key(),
            purpose.default_word_target(),
            context_id,
        )?;
        let input_bytes = parse_positive_context_env(
            &env,
            DISTILL_INPUT_BYTES_ENV,
            DEFAULT_DISTILL_INPUT_BYTES,
            context_id,
        )?;
        Ok((word_target, input_bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher};
    use kaijutsu_types::PrincipalId;

    #[tokio::test]
    async fn invalid_distillation_budget_fails_before_provider_selection() {
        let d = test_dispatcher().await;
        let context_id = register_context(&d, Some("budget-source"), None, PrincipalId::new());
        d.kernel_db()
            .lock()
            .set_context_env(context_id, DRIFT_WORD_TARGET_ENV, "not-a-number")
            .unwrap();

        let err = d
            .distillation_limits(context_id, DistillationPurpose::DriftBrief)
            .unwrap_err();
        assert!(err.contains(DRIFT_WORD_TARGET_ENV));
        assert!(err.contains("not-a-number"));
        assert!(err.contains(&context_id.short()));
    }

    #[test]
    fn absent_distillation_settings_use_the_operation_defaults() {
        let context_id = ContextId::new();
        assert_eq!(
            parse_positive_context_env(
                &[],
                DRIFT_WORD_TARGET_ENV,
                DEFAULT_DRIFT_WORD_TARGET,
                context_id,
            )
            .unwrap(),
            750
        );
        assert_eq!(
            parse_positive_context_env(
                &[],
                CONTINUATION_WORD_TARGET_ENV,
                DEFAULT_CONTINUATION_WORD_TARGET,
                context_id,
            )
            .unwrap(),
            1_500
        );
    }
}
