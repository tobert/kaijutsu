//! The council: a System 1 model check on shell submissions the gate's
//! static rules leave uncovered. See `docs/approval-identity.md`.
//!
//! The wire types, spec ids, and pooling math are `nagaya_api`'s, the
//! council contract's crate.
//!
//! `sync` keeps the council server holding the council contexts and specs;
//! `projection` turns a kaijutsu context into a nagaya context;
//! `seat` builds a nagaya queue seat from that context; `gate` makes one
//! decision for a submission and records it; `shell_case` builds the
//! statements its shell case shows.

pub(crate) mod combine;
pub(crate) mod decisions_judge;
pub(crate) mod gate;
pub(crate) mod guardian;
#[cfg(test)]
pub(crate) mod gate_e2e;
pub(crate) mod observe;
pub(crate) mod panel;
pub(crate) mod programs;
pub(crate) mod questions;
mod projection;
pub(crate) mod report_stop;
mod retry;
pub(crate) mod reviewer_contexts;
mod seat;
pub(crate) mod shadow;
pub(crate) mod evidence;
mod quote;
pub(crate) mod secrets;
mod shell_case;
mod checkout;
mod unseen;
pub(crate) mod sync;
pub(crate) mod tool_action;
#[cfg(test)]
mod tool_action_tests;

/// The rules the kernel checks a spec against when it reads one: nagaya's
/// limits, with `text` questions allowed up to 4096 tokens. A server without
/// the `describe` capability refuses a `text` question itself.
pub(crate) const SPEC_RULES: nagaya_api::spec::SpecRules =
    nagaya_api::spec::SpecRules { questions_per_spec: 16, choice_options: 26, describe: true, text_tokens: 4096 };

/// Parses spec JSON text by [`SPEC_RULES`].
pub(crate) fn parse_spec(text: &str) -> Result<nagaya_api::spec::Spec, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("the spec is not JSON: {e}"))?;
    nagaya_api::spec::parse_spec(&value, &SPEC_RULES).map_err(|e| match e.param {
        Some(param) => format!("the spec breaks the contract at {param}: {}", e.message),
        None => format!("the spec breaks the contract: {}", e.message),
    })
}
