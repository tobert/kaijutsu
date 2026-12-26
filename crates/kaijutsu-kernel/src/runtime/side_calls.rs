//! Spend outside a turn: a provider call the kernel makes about a context's
//! work rather than as it.
//!
//! A guardian's judgment, a decisions judge's answer, a gate replay and a hand
//! probe are not turns of the context, so they stay out of `turns` and out of
//! everything that reads it (refusal holds, turn lists, the context's own
//! subtotal). Each reply is one `side_calls` row and one reading on the meter.
//!
//! A failure to record is logged and goes no further: accounting never changes
//! what a gate decides.

use kaijutsu_types::ContextId;

use crate::kernel_db::{KernelDb, NewSideCall};
use crate::llm::UsageExtra;
use crate::llm::decisions::Decided;

/// What a call outside a turn was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SideRole {
    /// A chat guardian judging a submission.
    Guardian,
    /// A decisions judge judging a submission.
    Judge,
    /// `kj gate replay` asking again about recorded evidence.
    Replay,
    /// `kj backend decide`, asked by hand.
    Probe,
}

impl SideRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Guardian => "guardian",
            Self::Judge => "judge",
            Self::Replay => "replay",
            Self::Probe => "probe",
        }
    }
}

/// One attempt at a call, made before it is sent so `started_at` picks the
/// price in force then.
pub(crate) struct SideCall<'a> {
    db: &'a parking_lot::Mutex<KernelDb>,
    /// The context the call was about; for a replay or a probe, the one that asked.
    context: Option<ContextId>,
    role: SideRole,
    /// The backend's name, which is what prices and turns are keyed by.
    /// `Provider::name` is the kind for some backends and matches no price.
    backend: &'a str,
    model: &'a str,
    started_at: i64,
}

impl<'a> SideCall<'a> {
    pub(crate) fn begin(
        db: &'a parking_lot::Mutex<KernelDb>,
        context: Option<ContextId>,
        role: SideRole,
        backend: &'a str,
        model: &'a str,
    ) -> Self {
        Self { db, context, role, backend, model, started_at: kaijutsu_types::now_millis() as i64 }
    }

    /// Record a chat reply's usage. `None` counts are kept as unknown. These
    /// calls offer no hosted tools, so there are no per-call uses to keep.
    pub(crate) fn chat(&self, input: Option<u64>, output: Option<u64>, extra: &Option<UsageExtra>) {
        self.record(input, output, extra, None, None);
    }

    /// Record a decisions reply, whether or not its answers were usable. A
    /// call the provider refused with no usage spent nothing we know of and
    /// leaves no row.
    pub(crate) fn decided(&self, decided: &Decided) {
        if !decided.answered && decided.usage.is_none() {
            return;
        }
        let usage = decided.usage.as_ref();
        // Both cache counts are inside `input_tokens`, as on the
        // OpenAI-compatible chat APIs.
        let extra = usage
            .filter(|u| u.cached_tokens.is_some() || u.cache_write_tokens.is_some())
            .map(|u| {
                let hit = u.cached_tokens.unwrap_or(0);
                UsageExtra::OpenAiCompat(crate::llm::stream::OpenAiCompatUsageExtra {
                    prompt_cache_hit_tokens: hit,
                    prompt_cache_miss_tokens: u.input_tokens.saturating_sub(hit),
                    prompt_cache_write_tokens: u.cache_write_tokens.unwrap_or(0),
                    ..Default::default()
                })
            });
        self.record(usage.map(|u| u.input_tokens), usage.map(|u| u.output_tokens), &extra, decided.served_model.as_deref(), usage.and_then(|u| u.cost));
    }

    fn record(
        &self,
        input: Option<u64>,
        output: Option<u64>,
        extra: &Option<UsageExtra>,
        served_model: Option<&str>,
        reported_usd: Option<f64>,
    ) {
        let role = self.role.as_str();
        let written = super::llm_stream::record_turn_spend(self.db, None, role, self.backend, self.model, input, output, extra)
            .and_then(|raw| {
                self.db.lock().insert_side_call(&NewSideCall {
                    context_id: self.context,
                    role,
                    provider: self.backend,
                    model: self.model,
                    served_model,
                    started_at: self.started_at,
                    input_tokens: input,
                    output_tokens: output,
                    counts: raw,
                    reported_usd,
                })
            });
        if let Err(error) = written {
            tracing::error!(%error, role, provider = self.backend, model = self.model, "a call's spend could not be recorded");
        } else if let Some(usd) = reported_usd {
            kaijutsu_telemetry::record_llm_reported_cost(self.backend, self.model, role, usd);
        }
    }
}
