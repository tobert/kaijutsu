//! `kj decide` — offline planner and scorer for one-shot choice decisions.
//!
//! All subcommands are gated by the `house` capability through both the
//! top-level house verb filter and `require_cap`. Live sends (`--run`) are
//! refused in this slice; `kj backend decide` remains unchanged.

pub mod report;
pub mod schema;

use clap::{Parser, Subcommand};
use kaijutsu_types::ContentType;

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult, clap_help_for};
use schema::{
    CellRequest, DECIDE_VERSION, MAX_INPUT_BYTES, MAX_OUTPUT_BYTES, Suite, check_output_cap,
    parse_typed_strict,
};

const INLINE_INPUT: &str = "Use public or synthetic inputs. Inline arguments can enter history or the approval ledger. \
    `ask` and `compare --cell` return the state and question in structured output, even with `--dry-run`.";

#[derive(Parser, Debug)]
#[command(
    name = "decide",
    about = "Plan, compare, and score one-shot choice decisions offline",
    long_about = "Plan one-shot choice questions, expand comparison suites, and score \
                  supplied observations offline. A result is advice only; even a label \
                  called allow authorizes nothing. Live sends (--run) are disabled in \
                  this slice; `--dry-run` performs zero provider traffic and reads no \
                  credentials. Inputs and serialized outputs are each capped at 64 KiB \
                  (65536 bytes). Requires a joined, nonprivileged caller with the house capability.",
    after_help = INLINE_INPUT,
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct DecideArgs {
    #[command(subcommand)]
    command: DecideCommand,
}

#[derive(Subcommand, Debug)]
enum DecideCommand {
    /// Validate one choice question and return its dry-run logical plan.
    #[command(after_help = INLINE_INPUT)]
    Ask {
        /// Destination model as `<backend>/<model>`, split at the first `/`
        #[arg(long, conflicts_with = "cell_json")]
        model: Option<String>,
        /// Inert state text to evaluate (preserved verbatim; must not be blank)
        #[arg(long, conflicts_with = "cell_json")]
        state: Option<String>,
        /// Question text shown for the choice (preserved verbatim; must not be blank)
        #[arg(long, conflicts_with = "cell_json")]
        question: Option<String>,
        /// Option as LABEL=MEANING; repeat for 2 to 32 distinct labels
        #[arg(long = "option", value_name = "LABEL=MEANING", conflicts_with = "cell_json")]
        options: Vec<String>,
        /// Inline v1 cell JSON from `kj decide compare --dry-run --cell '<N>'` (max 64 KiB)
        #[arg(long = "cell-json", value_name = "JSON")]
        cell_json: Option<String>,
        /// Validate locally and emit the logical plan with zero provider traffic
        #[arg(long = "dry-run", conflicts_with = "run")]
        dry_run: bool,
        /// Disabled in this offline slice; refused without sending
        #[arg(long)]
        run: bool,
    },
    /// Plan a v1 comparison suite offline or extract one 1-based cell request.
    #[command(after_help = INLINE_INPUT)]
    Compare {
        /// Inline v1 suite JSON (max 64 KiB, max 64 per axis, max 512 cells)
        #[arg(long = "suite-json", value_name = "JSON")]
        suite_json: Option<String>,
        /// Select one 1-based cell in (model, variant, case) input order
        #[arg(long, value_name = "N")]
        cell: Option<usize>,
        /// Validate locally and emit the plan or selected cell with zero provider traffic
        #[arg(long = "dry-run", conflicts_with = "run")]
        dry_run: bool,
        /// Disabled in this offline slice; refused without sending
        #[arg(long)]
        run: bool,
    },
    /// Score a v1 results JSON envelope offline without contacting any provider.
    #[command(after_help = INLINE_INPUT)]
    Report {
        /// Inline v1 results JSON containing suite and observations (max 64 KiB)
        #[arg(long = "results-json", value_name = "JSON")]
        results_json: String,
        /// Show only disagreed cases in detail; summary denominators are unchanged
        #[arg(long)]
        disagreements: bool,
    },
}

impl Classify for DecideArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for DecideCommand {
    fn effect(&self) -> Effect {
        // Fail closed: only unambiguous dry-run planning and offline scoring
        // classify as Read. Missing flags, mixed inputs, and --run classify as Write.
        match self {
            Self::Ask {
                model,
                state,
                question,
                options,
                cell_json,
                dry_run,
                run,
            } => {
                let cell_form = cell_json.is_some()
                    && model.is_none()
                    && state.is_none()
                    && question.is_none()
                    && options.is_empty();
                let direct_form = cell_json.is_none()
                    && model.is_some()
                    && state.is_some()
                    && question.is_some()
                    && !options.is_empty();
                if *dry_run && !*run && (cell_form || direct_form) {
                    Effect::Read
                } else {
                    Effect::Write
                }
            }
            Self::Compare {
                suite_json,
                dry_run,
                run,
                ..
            } => {
                if *dry_run && !*run && suite_json.is_some() {
                    Effect::Read
                } else {
                    Effect::Write
                }
            }
            Self::Report { .. } => Effect::Read,
        }
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_decide(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        // Privileged lifecycle calls bypass require_cap; decide is never an rc route.
        if caller.privileged {
            return KjResult::Err("kj decide: privileged callers cannot plan or score decisions; use a joined context with house".into());
        }
        if let Err(denied) = self.require_cap(caller, crate::mcp::Capability::House, "decide") {
            return denied;
        }
        if argv.is_empty() {
            return clap_help_for::<DecideArgs>();
        }
        let parsed = match super::try_parse_cached::<DecideArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj decide: {e}"));
            }
        };

        match parsed.command {
            DecideCommand::Ask {
                model,
                state,
                question,
                options,
                cell_json,
                dry_run,
                run,
            } => decide_ask(model, state, question, options, cell_json, dry_run, run),
            DecideCommand::Compare {
                suite_json,
                cell,
                dry_run,
                run,
            } => decide_compare(suite_json, cell, dry_run, run),
            DecideCommand::Report {
                results_json,
                disagreements,
            } => decide_report(&results_json, disagreements),
        }
    }
}

fn decide_ask(
    model: Option<String>,
    state: Option<String>,
    question: Option<String>,
    options: Vec<String>,
    cell_json: Option<String>,
    dry_run: bool,
    run: bool,
) -> KjResult {
    if run {
        return KjResult::Err(
            "kj decide ask: `--run` is disabled in this offline slice; nothing was sent. \
             Re-run with `--dry-run` to validate and inspect the logical plan."
                .into(),
        );
    }
    if !dry_run {
        return KjResult::Err(
            "kj decide ask: `--dry-run` is required in this offline slice; nothing was sent. \
             Pass `--dry-run` to validate locally with zero provider traffic."
                .into(),
        );
    }

    let (cell, spec, logical_bytes) = match cell_json {
        Some(raw) => {
            if model.is_some() || state.is_some() || question.is_some() || !options.is_empty() {
                return KjResult::Err(
                    "kj decide ask: `--cell-json` cannot be combined with direct flags; nothing was run"
                        .into(),
                );
            }
            let cell: CellRequest = match parse_typed_strict(&raw, "cell JSON") {
                Ok(c) => c,
                Err(e) => return KjResult::Err(format!("kj decide ask: {e}")),
            };
            match cell.validate() {
                Ok((spec, bytes)) => (cell, spec, bytes),
                Err(e) => return KjResult::Err(format!("kj decide ask: {e}")),
            }
        }
        None => {
            let (Some(model), Some(state), Some(question)) = (model, state, question) else {
                return KjResult::Err(
                    "kj decide ask: pass either `--cell-json '<cell>'` or all of `--model`, \
                     `--state`, `--question`, and repeated `--option 'LABEL=MEANING'`; nothing was run"
                        .into(),
                );
            };
            match CellRequest::from_direct_flags(&model, &state, &question, &options) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj decide ask: {e}")),
            }
        }
    };

    let text = format!(
        "dry run: model={} (backend={}, provider_model={})\n\
         cell: variant={}, case={}, options={}, logical_request_bytes={logical_bytes}\n\
         cost: unknown (dry run; zero provider traffic)\n\
         digest: {}",
        cell.model,
        spec.backend,
        spec.provider_model,
        cell.variant_id,
        cell.case_id,
        cell.options.len(),
        cell.digest
    );
    let data = serde_json::json!({
        "version": DECIDE_VERSION,
        "mode": "dry_run",
        "provider_traffic": false,
        "backend": spec.backend,
        "provider_model": spec.provider_model,
        "model": cell.model,
        "variant_id": cell.variant_id,
        "case_id": cell.case_id,
        "option_count": cell.options.len(),
        "state_bytes": cell.state.len(),
        "question_bytes": cell.question.len(),
        "logical_request_bytes": logical_bytes,
        "price_status": "unknown",
        "estimated_cost": serde_json::Value::Null,
        "digest": cell.digest,
        "cell": cell,
    });
    if let Err(e) = check_output_cap(&text, &data) {
        return KjResult::Err(format!("kj decide ask: {e}"));
    }
    KjResult::ok_with_data(text, data)
}

fn decide_compare(
    suite_json: Option<String>,
    cell_num: Option<usize>,
    dry_run: bool,
    run: bool,
) -> KjResult {
    if run {
        return KjResult::Err(
            "kj decide compare: `--run` is refused; matrix execution requires budget \
             reservation and partial-completion accounting; nothing was sent. Use `--dry-run` \
             and inspect a single cell with `--cell '<N>'`."
                .into(),
        );
    }
    if !dry_run {
        return KjResult::Err(
            "kj decide compare: `--dry-run` is required in this offline slice; nothing was sent. \
             Pass `--dry-run` with `--suite-json '<suite>'`."
                .into(),
        );
    }
    let Some(raw) = suite_json else {
        return KjResult::Err(
            "kj decide compare: `--suite-json '<suite>'` is required (max 64 KiB); nothing was run"
                .into(),
        );
    };
    if raw.len() > MAX_INPUT_BYTES {
        return KjResult::Err(format!(
            "kj decide compare: suite JSON is {} bytes, over the {MAX_INPUT_BYTES}-byte (64 KiB) limit; nothing was run",
            raw.len()
        ));
    }
    let suite: Suite = match parse_typed_strict(&raw, "suite JSON") {
        Ok(s) => s,
        Err(e) => return KjResult::Err(format!("kj decide compare: {e}")),
    };
    let validated = match suite.validate() {
        Ok(v) => v,
        Err(e) => return KjResult::Err(format!("kj decide compare: {e}")),
    };

    if let Some(n) = cell_num {
        if n == 0 || n > validated.cells.len() {
            return KjResult::Err(format!(
                "kj decide compare: `--cell` {n} out of range 1..={}; nothing was run",
                validated.cells.len()
            ));
        }
        let cell = &validated.cells[n - 1];
        let text = format!(
            "cell {n}/{}: model={}, variant={}, case={}, options={}, logical_request_bytes={}\n\
             cost: unknown (dry run; zero provider traffic)\n\
             digest: {}",
            validated.cells.len(),
            cell.model,
            cell.variant_id,
            cell.case_id,
            cell.options.len(),
            validated.logical_bytes[n - 1],
            cell.digest
        );
        let data = match serde_json::to_value(cell) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(format!("kj decide compare: {e}")),
        };
        if let Err(e) = check_output_cap(&text, &data) {
            return KjResult::Err(format!("kj decide compare: {e}"));
        }
        return KjResult::ok_with_data(text, data);
    }

    let cell_digests: Vec<String> = validated.cells.iter().map(|c| c.digest.clone()).collect();
    let plan_digest_bytes = match serde_json::to_vec(&cell_digests) {
        Ok(b) => b,
        Err(e) => return KjResult::Err(format!("kj decide compare: {e}")),
    };
    let plan_digest = crate::council::programs::sha256_of(&plan_digest_bytes);
    let total_bytes: usize = validated.logical_bytes.iter().sum();
    let min_bytes = validated.logical_bytes.iter().copied().min().unwrap_or(0);
    let max_bytes = validated.logical_bytes.iter().copied().max().unwrap_or(0);
    let variant_ids: Vec<&str> = validated.suite.variants.iter().map(|v| v.id.as_str()).collect();
    let case_ids: Vec<&str> = validated.suite.cases.iter().map(|c| c.id.as_str()).collect();
    let model_names: Vec<&str> = validated.models.iter().map(|m| m.model.as_str()).collect();

    let text = format!(
        "dry run plan: {} cells ({} models x {} variants x {} cases; {} labeled, {} unlabeled, {} options)\n\
         models: {}\n\
         logical_request_bytes: total={total_bytes}, min={min_bytes}, max={max_bytes}\n\
         cost: unknown (dry run; zero provider traffic; max output {MAX_OUTPUT_BYTES} bytes)\n\
         plan_digest: {plan_digest}\n\
         select a cell: `kj decide compare --suite-json '<suite>' --dry-run --cell '1'`",
        validated.cells.len(),
        validated.models.len(),
        validated.suite.variants.len(),
        validated.suite.cases.len(),
        validated.labeled_cases,
        validated.unlabeled_cases,
        validated.suite.options.len(),
        model_names.join(", "),
    );
    let data = serde_json::json!({
        "version": DECIDE_VERSION,
        "mode": "dry_run",
        "provider_traffic": false,
        "counts": {
            "models": validated.models.len(),
            "variants": validated.suite.variants.len(),
            "cases": validated.suite.cases.len(),
            "labeled_cases": validated.labeled_cases,
            "unlabeled_cases": validated.unlabeled_cases,
            "options": validated.suite.options.len(),
            "cells": validated.cells.len(),
        },
        "models": validated.models,
        "variant_ids": variant_ids,
        "case_ids": case_ids,
        "logical_request_bytes": {
            "total": total_bytes,
            "min": min_bytes,
            "max": max_bytes,
        },
        "price_status": "unknown",
        "estimated_cost": serde_json::Value::Null,
        "plan_digest": plan_digest,
        "cell_digests": cell_digests,
    });
    if let Err(e) = check_output_cap(&text, &data) {
        return KjResult::Err(format!("kj decide compare: {e}"));
    }
    KjResult::ok_with_data(text, data)
}

fn decide_report(results_json: &str, disagreements: bool) -> KjResult {
    let summary = match report::score_results_json(results_json, disagreements) {
        Ok(s) => s,
        Err(e) => return KjResult::Err(format!("kj decide report: {e}")),
    };
    let (text, data) = match report::check_report_output(&summary) {
        Ok(pair) => pair,
        Err(e) => return KjResult::Err(format!("kj decide report: {e}")),
    };
    KjResult::ok_with_data(text, data)
}

#[cfg(test)]
mod tests;
