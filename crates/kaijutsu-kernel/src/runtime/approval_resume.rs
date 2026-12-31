//! Approval delivery and execution of approved source in its captured context.
//!
//! The ledger owns claims and answers; shared command execution owns settlement.
//! The kernel worker owns delivery, cancellation, and joined settlement.

use std::{collections::{HashMap, HashSet}, panic::AssertUnwindSafe, sync::Arc};
use futures::{FutureExt, StreamExt, future::{Fuse, FusedFuture}, stream::FuturesUnordered};
use crate::{Kernel, KernelDb};
use kaijutsu_types::{BlockId, ContextId, PrincipalId, SessionId, Status};
use kaijutsu_types::ToolKind as TypesToolKind;
use super::embedded_kaish::EmbeddedKaish;
use super::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
use super::command::CommandRunOptions;
use super::held_asks::HoldUntil;

/// Who a principal is, as a model should read it: the two sentinels, then
/// the character sheet, then the id's short form
/// (`KernelDb::name_for` — `docs/character.md`, "`auth.db` is a keyring").
/// `None` — a rule's auto-decision, or a row with no answerer — reads as
/// `a human`, which is all the ledger knows then.
fn answerer_name(
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    decided_by: Option<&[u8]>,
) -> String {
    let Some(id) = decided_by.and_then(PrincipalId::try_from_slice) else {
        return "a human".to_string();
    };
    kernel_db.lock().name_for(id)
}

pub(crate) fn with_denial_reason(mut message: String, reason: Option<&str>) -> String {
    if let Some(reason) = reason {
        message.push_str("\n\nReason: ");
        message.push_str(reason);
    }
    message
}

/// What a refused call reads: who refused it, that nothing ran, and why.
fn denial_text(who: &str, decided_option: Option<&str>, reason: Option<&str>) -> String {
    let message = match decided_option {
        Some("cancel") => format!("cancelled by {who} — nothing was run"),
        Some(option) => format!("denied by {who} ({option}) — nothing was run"),
        None => format!("denied by {who} — nothing was run"),
    };
    with_denial_reason(message, reason)
}

/// Spend an answered ask whose call will not run, announcing the change only
/// when this call inserted the redemption.
pub(crate) fn spend_unrun_answer(kernel: &Arc<Kernel>, request_id: &str) {
    let redeemed = kernel.kernel_db().lock().redeem_ask(request_id);
    match redeemed {
        Ok(true) => crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows()),
        Ok(false) => {}
        Err(error) => tracing::error!(ask = %request_id, %error, "could not spend an unrun answer a held turn read"),
    }
}

/// For a turn released from its hold on `request_id`: `None` when the ask
/// stored a command (the worker settled its pair), `Ok` with the ask's original
/// `(instance, tool)` when it was allowed and the call should be made again
/// (which spends the answer), and `Err` with the denial when it was refused or
/// lacks a complete target, which this spends.
pub(crate) fn answer_without_command(
    kernel: &Arc<Kernel>,
    request_id: &str,
) -> Option<Result<(crate::mcp::InstanceId, String), String>> {
    let db = kernel.kernel_db().lock();
    let row = match db.get_approval(request_id) {
        Ok(Some(row)) => row,
        result => return Some(Err(format!("ask {request_id} could not be read after its answer ({result:?}); nothing was run"))),
    };
    if row.exec_source.is_some() { return None; }
    if row.status == crate::ApprovalStatus::Allowed {
        return Some(match (row.instance, row.tool) {
            (Some(instance), Some(tool)) if !instance.is_empty() && !tool.is_empty() => {
                Ok((crate::mcp::InstanceId::new(instance), tool))
            }
            (instance, tool) => {
                drop(db);
                spend_unrun_answer(kernel, request_id);
                Err(format!(
                    "Approval {request_id} did not record a complete tool target ({instance:?}, {tool:?}); \
                     nothing was run. The approval is spent."
                ))
            }
        });
    }
    let reason = match approval_ledger::ask::denial_reason(db.conn_for_ledger(), request_id) {
        Ok(reason) => reason,
        Err(error) => {
            tracing::error!(ask = %request_id, %error, "could not read the denial reason");
            return Some(Err(format!("Could not read the denial for ask {request_id}; nothing was run.")));
        }
    };
    if let Err(error) = db.redeem_ask(request_id) {
        tracing::error!(ask = %request_id, %error, "could not spend a refused answer a held turn read");
    }
    drop(db);
    let who = answerer_name(kernel.kernel_db(), row.decided_by.as_deref());
    Some(Err(denial_text(&who, row.decided_option.as_deref(), reason.as_deref())))
}

/// What acting on one answered ask leaves for the driver to do.
#[derive(Debug)]
enum ExecAction {
    /// Handled to the end. The ask is redeemed and the blocks waiting on it
    /// carry the outcome, so the blocks settling IS the delivery and there
    /// is nobody left to wake.
    Settled,
    /// The action ran into a pair whose turn ended at the gate: one this
    /// driver authored for a caller with no pair, or a model turn's own
    /// linked pair (`PairOwner::Turn`). Either way nothing else will notice
    /// the filled blocks on its own, so the turn has to be told with this
    /// text.
    Tell(String),
    /// A detached turn needs the refusal, but its receipt is the only
    /// place for the command, output and reviewer's reason.
    MetadataRefusal(String),
    /// Not this branch's business: take the ordinary wake path, where the
    /// caller retries and its retry is what redeems.
    FallThrough,
    /// Nothing was done and nothing was consumed. Leave the answer
    /// outstanding and try again on the next ledger change.
    Deferred,
}

/// Immutable captured inputs used to prepare approved execution. Pair linkage
/// remains in the ledger and is read again under the claim's database guard.
struct ExecutableAsk {
    source: String,
    stdin: Option<String>,
    cwd: Option<String>,
    actor: PrincipalId,
    reviewer: PrincipalId,
    /// The denial as the model reads it on the output block's stderr. Short
    /// on purpose — `kj ledger show <id>` is where the whole ask lives.
    denial: String,
}

/// Whether an approved ask runs read-only: an ask runs under the policy of
/// the shell it was raised on, so an approval never widens what the call
/// could do. The recorded instance and tool must together name one of the
/// kernel's own shells; any other ask carrying a source is refused.
fn runs_read_only(
    origin: approval_ledger::types::Origin, instance: Option<&str>, tool: Option<&str>,
) -> Result<bool, String> {
    use approval_ledger::types::Origin;
    use crate::mcp::servers::shell::KernelShell;
    match (origin, instance.zip(tool).and_then(|(instance, tool)| KernelShell::named(instance, tool))) {
        (Origin::ShellGate | Origin::Hook, Some(KernelShell::Writable)) => Ok(false),
        (Origin::Hook, Some(KernelShell::ReadOnly)) => Ok(true),
        _ => Err(format!("a {origin:?} ask on instance {instance:?} and tool {tool:?} does not name one of the kernel's own shells")),
    }
}

fn approval_pair(
    command: Option<&str>,
    output: Option<&str>,
    owner: Option<crate::PairOwner>,
) -> Result<Option<(BlockId, BlockId, crate::PairOwner)>, &'static str> {
    match (command, output, owner) {
        (None, None, None) => Ok(None),
        (Some(command), Some(output), Some(owner)) => {
            let command = BlockId::from_key(command).ok_or("invalid command block ID")?;
            let output = BlockId::from_key(output).ok_or("invalid output block ID")?;
            Ok(Some((command, output, owner)))
        }
        _ => Err("incomplete approval block linkage"),
    }
}

#[cfg(test)]
mod approval_pair_tests {
    use super::*;

    #[test]
    fn only_a_complete_pair_or_no_pair_can_be_replayed() {
        let context = ContextId::new();
        let actor = PrincipalId::new();
        let command = BlockId::new(context, actor, 1);
        let output = BlockId::new(context, PrincipalId::system(), 1);
        let owner = crate::PairOwner::Turn;
        assert_eq!(approval_pair(None, None, None).unwrap(), None);
        assert_eq!(approval_pair(Some(&command.to_key()), Some(&output.to_key()), Some(owner)).unwrap(), Some((command, output, owner)));
        assert!(approval_pair(Some(&command.to_key()), None, Some(owner)).is_err());
        assert!(approval_pair(Some(&command.to_key()), Some(&output.to_key()), None).is_err());
        assert!(approval_pair(Some("invalid"), Some(&output.to_key()), Some(owner)).is_err());
    }

    #[test]
    fn no_shell_turn_seed_says_the_approved_action_did_not_run() {
        let context = ContextId::new();
        let output = BlockId::new(context, PrincipalId::system(), 1);
        let seed = no_shell_turn_seed(
            "gate-approver",
            "write the release",
            Some(&output),
            &"shell unavailable",
        );

        assert!(seed.contains("approved the action"), "{seed}");
        assert!(seed.contains("It did not run: no shell could be built"), "{seed}");
        assert!(seed.contains(&output.to_key()), "{seed}");
    }

    #[test]
    fn no_shell_seed_routes_to_turns_and_unlinked_asks_but_not_sessions() {
        let context = ContextId::new();
        let command = BlockId::new(context, PrincipalId::new(), 1);
        let output = BlockId::new(context, PrincipalId::system(), 2);

        assert!(needs_no_shell_turn_seed(None));
        assert!(needs_no_shell_turn_seed(Some((
            command.clone(),
            output.clone(),
            crate::PairOwner::Turn,
        ))));
        assert!(!needs_no_shell_turn_seed(Some((
            command,
            output,
            crate::PairOwner::Session,
        ))));

        let seed = no_shell_turn_seed(
            "gate-approver",
            "write the release",
            None,
            &"shell unavailable",
        );
        assert!(seed.contains("No output block was created"), "{seed}");
    }
}

/// Resume only live contexts whose durable archive timestamp is unset.
fn context_row_is_live(row: &crate::kernel_db::ContextRow) -> bool {
    row.context_state == kaijutsu_types::ContextState::Live && !row.is_archived()
}

/// Settle a pair to `Error` with `reason` on the output block's stderr —
/// the shape a refused `shellExecute` already uses, so a human reading the
/// conversation sees why nothing ran in the place the command would have
/// printed.
fn settle_operation_error(
    kernel: &Arc<Kernel>,
    receipt: &crate::shell_operations::ShellOperationReceipt,
    reason: String,
    redeem: Option<&str>,
) -> Result<(), String> {
    let mut outcome = crate::runtime::command_outcome::CommandOutcome::new(
        crate::runtime::command_outcome::CommandExecution::NotRun, 0);
    outcome.settlement_error = Some(reason);
    match redeem {
        Some(ask) => crate::runtime::command::settle_operation_redeeming(kernel, receipt, &outcome, ask)?,
        None => crate::runtime::command::settle_operation(kernel, receipt, &outcome, None)?,
    }
    // The pair may already be cached from an earlier turn as `Waiting`;
    // this settles it in place, so the next turn must hydrate cold to see
    // it (see `crate::runtime::turn_state::ConversationCache::evict`).
    kernel.turns().conversations().evict(receipt.context_id);
    Ok(())
}

/// Tell a model whose own tool pair was settled without execution. A turn's
/// cached mailbox cannot observe the in-place error edit, so this is the
/// durable conversation-side receipt that prevents it from retrying blindly.
fn unrun_turn_seed(
    who: &str,
    status: crate::ApprovalStatus,
    description: &str,
    output_block_id: &BlockId,
) -> String {
    let decision = match status {
        crate::ApprovalStatus::Abandoned => "cancelled",
        _ => "denied",
    };
    format!(
        "{who} {decision} the action you were waiting on: {description}\n\n\
         It did not run. Block {} carries the same message. Do not retry the \
         {decision} action.",
        output_block_id.to_key()
    )
}

/// Tell a model that its approved tool action could not acquire a shell.
/// Unlike an ordinary session pair, a turn pair was edited in place and needs
/// this new block to learn that the command did not run.
fn no_shell_turn_seed(
    who: &str,
    description: &str,
    output_block_id: Option<&BlockId>,
    error: &dyn std::fmt::Display,
) -> String {
    let receipt = match output_block_id {
        Some(output_block_id) => format!("Block {} carries the same message.", output_block_id.to_key()),
        None => "No output block was created because the shell was unavailable.".to_string(),
    };
    format!(
        "{who} approved the action you were waiting on: {description}\n\n\
         It did not run: no shell could be built ({error}). {receipt} Ask \
         again after fixing the context."
    )
}

/// Tell a model that its approved command ran, and what came of it, in as few
/// tokens as act on it. The full output is already in the tool result edited
/// in place; this names that block and repeats only what the outcome needs: a
/// success's last line, or a failure's last lines of its error stream.
fn executed_turn_seed(who: &str, source: &str, envelope: &kaijutsu_types::shell_envelope::ShellEnvelope, output_block_id: &BlockId) -> String {
    use kaijutsu_types::shell_envelope::ShellStatus;
    const TAIL_LINES: usize = 20;
    const LINE_CHARS: usize = 300;
    let mut lines = source.lines();
    let command = match (lines.next().unwrap_or(""), lines.next()) {
        (first, Some(_)) => format!("{first} …"),
        (first, None) => first.to_string(),
    };
    let block = output_block_id.to_key();
    let capped = if envelope.did_spill == Some(true) { " · output was capped" } else { "" };
    let Some(exit) = envelope.exit_code else {
        let reason = envelope.error.as_deref().unwrap_or("no reason recorded");
        return if envelope.status == ShellStatus::Rejected {
            format!("{who} approved: {command}\nit did not run: rejected: {reason} (block {block})")
        } else {
            format!("{who} approved and ran: {command}\nno exit code ({:?}): {reason} (block {block})", envelope.status)
        };
    };
    let secs = envelope.elapsed_ms.unwrap_or(0) / 1000;
    let elapsed = if secs < 60 { format!("{secs}s") } else { format!("{}m{:02}s", secs / 60, secs % 60) };
    let plural = |n: usize, word: &str| if n == 1 { format!("{n} {word} line") } else { format!("{n} {word} lines") };
    if exit == 0 {
        let total = envelope.stdout.lines().count() + envelope.stderr.lines().count();
        let lines = if total == 1 { "1 line".to_string() } else { format!("{total} lines") };
        let mut seed = format!("{who} approved and ran: {command}\nexit 0 in {elapsed} · {lines} in your tool result (block {block}){capped}");
        let last = |text: &str| text.lines().rev().map(str::trim).find(|line| !line.is_empty()).map(str::to_owned);
        if let Some(line) = last(&envelope.stdout).or_else(|| last(&envelope.stderr)) {
            seed.push_str("\nlast line: ");
            seed.push_str(&line.chars().take(LINE_CHARS).collect::<String>());
        }
        return seed;
    }
    let (name, stream) = if envelope.stderr.trim().is_empty() { ("stdout", &envelope.stdout) } else { ("stderr", &envelope.stderr) };
    let all: Vec<&str> = stream.lines().collect();
    if all.is_empty() {
        return format!("{who} approved and ran: {command}\nexit {exit} in {elapsed} · no output (block {block}){capped}");
    }
    let tail = &all[all.len().saturating_sub(TAIL_LINES)..];
    let count = if all.len() > tail.len() {
        format!("last {} of {} {name} lines", tail.len(), all.len())
    } else {
        plural(all.len(), name)
    };
    let mut seed = format!("{who} approved and ran: {command}\nexit {exit} in {elapsed} · {count} (all in block {block}){capped}:");
    for line in tail {
        seed.push('\n');
        seed.push_str(&line.chars().take(LINE_CHARS).collect::<String>());
    }
    seed
}

#[cfg(test)]
mod executed_turn_seed_tests {
    use super::*;
    use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};

    fn envelope(status: ShellStatus, exit: Option<i64>, stdout: &str, stderr: &str, elapsed_ms: u64) -> ShellEnvelope {
        let mut envelope = ShellEnvelope::new(status);
        envelope.exit_code = exit;
        envelope.stdout = stdout.into();
        envelope.stderr = stderr.into();
        envelope.elapsed_ms = Some(elapsed_ms);
        envelope.did_spill = Some(false);
        envelope
    }

    fn block() -> BlockId { BlockId::new(ContextId::new(), PrincipalId::new(), 7) }

    #[test]
    fn a_success_names_the_command_exit_and_last_line_only() {
        let progress: String = (0..83).map(|i| format!("    Checking crate{i} v0.1.0\n")).collect();
        let stderr = format!("{progress}    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 51s\n");
        let output = block();
        let seed = executed_turn_seed("ann", "cargo check -p kaijutsu-app",
            &envelope(ShellStatus::Done, Some(0), "", &stderr, 171_000), &output);
        assert_eq!(seed, format!(
            "ann approved and ran: cargo check -p kaijutsu-app\n\
             exit 0 in 2m51s · 84 lines in your tool result (block {})\n\
             last line: Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 51s",
            output.to_key()));
        assert!(!seed.contains("crate40"), "a success must not repeat its progress output");
    }

    #[test]
    fn a_failure_carries_the_last_twenty_lines_of_stderr() {
        let stderr: String = (1..=23).map(|i| format!("err line {i}\n")).collect();
        let output = block();
        let seed = executed_turn_seed("ann", "cargo check -p kaijutsu-types",
            &envelope(ShellStatus::Error, Some(101), "ignored stdout\n", &stderr, 4_200), &output);
        let expected_tail: String = (4..=23).map(|i| format!("\nerr line {i}")).collect();
        assert_eq!(seed, format!(
            "ann approved and ran: cargo check -p kaijutsu-types\n\
             exit 101 in 4s · last 20 of 23 stderr lines (all in block {}):{expected_tail}",
            output.to_key()));
    }

    #[test]
    fn a_failure_with_empty_stderr_tails_stdout_and_short_output_is_whole() {
        let seed = executed_turn_seed("ann", "false-ish", &envelope(ShellStatus::Error, Some(1), "only this\n", "", 12), &block());
        assert!(seed.contains("exit 1 in 0s · 1 stdout line (all in block "), "{seed}");
        assert!(seed.ends_with("):\nonly this"), "{seed}");
    }

    #[test]
    fn a_rejected_or_codeless_outcome_is_one_line_with_its_reason() {
        let mut rejected = envelope(ShellStatus::Rejected, None, "", "", 0);
        rejected.error = Some("parse error at 1:5".into());
        let seed = executed_turn_seed("ann", "echo (", &rejected, &block());
        assert!(seed.starts_with("ann approved: echo (\nit did not run: rejected: parse error at 1:5 (block "), "{seed}");
    }

    #[test]
    fn a_spilled_capture_says_the_output_was_capped() {
        let mut spilled = envelope(ShellStatus::Error, Some(2), "", "boom\n", 1_000);
        spilled.did_spill = Some(true);
        let seed = executed_turn_seed("ann", "make", &spilled, &block());
        assert!(seed.contains("output was capped"), "{seed}");
    }

    #[test]
    fn the_header_takes_the_first_line_of_a_multiline_source() {
        let seed = executed_turn_seed("ann", "cargo fmt --check\ncargo test", &envelope(ShellStatus::Done, Some(0), "", "", 0), &block());
        assert!(seed.starts_with("ann approved and ran: cargo fmt --check …\n"), "{seed}");
        assert!(seed.contains("0 lines in your tool result"), "{seed}");
        assert!(!seed.contains("last line"), "no output means no last line: {seed}");
    }
}

#[cfg(test)]
fn record_test_model_admission_for(
    db: &crate::KernelDb,
    request: &str,
    context_id: ContextId,
    actor: PrincipalId,
    origin: approval_ledger::types::Origin,
) {
    db.record_approval_admission(request, &crate::kernel_db::ApprovalAdmission {
        kind: crate::kernel_db::AdmissionKind::KernelModel,
        principal_id: actor,
        performer_id: Some(actor),
        key_fingerprint: None,
        owner_id: None,
        context_id,
        action_kind: crate::kernel_db::admission_action_kind(origin).into(),
        provider_id: String::new(),
    }).unwrap();
}

#[cfg(test)]
fn record_test_model_admission(db: &crate::KernelDb, request: &str, context_id: ContextId, actor: PrincipalId) {
    record_test_model_admission_for(db, request, context_id, actor, approval_ledger::types::Origin::ShellGate);
}

/// Outcome of re-verifying the exact original admission recorded with an ask.
enum AdmissionCheck {
    Ok(crate::kernel_db::ApprovalAdmission),
    /// Transient DB or keyring fault: defer without claiming the single-use ask.
    Defer(String),
    /// Permanent mismatch, missing record, or revoked key: refuse without running.
    Refuse(String),
}

/// Re-verify the exact original admission recorded atomically with `request_id`.
/// Fails closed if absent, if the target context/performer/action/provider
/// changed, or if the recorded key fingerprint is revoked, rebound, or demoted
/// (even when another valid key exists for the same character). Never consults
/// the reviewer's key, and separates transient read/keyring errors (`Defer`)
/// from permanent mismatches (`Refuse`).
fn verify_exact_admission_check(
    kernel: &Arc<Kernel>,
    request_id: &str,
    context_id: ContextId,
    expected_action_kind: &str,
) -> AdmissionCheck {
    let snapshot = admission_snapshot(&kernel.kernel_db().lock(), request_id, context_id);
    verify_exact_admission_snapshot(kernel, request_id, context_id, expected_action_kind, snapshot)
}

struct AdmissionSnapshot {
    admission: crate::kernel_db::ApprovalAdmission,
    current_performer: Option<PrincipalId>,
    current_root: Option<PrincipalId>,
    current_provider: String,
}

fn admission_snapshot(
    db: &KernelDb, request_id: &str, context_id: ContextId,
) -> Result<AdmissionSnapshot, AdmissionCheck> {
    let admission = match db.approval_admission(request_id) {
        Ok(Some(adm)) => adm,
        Ok(None) => return Err(AdmissionCheck::Refuse(format!("ask {request_id} recorded no original admission; nothing was run"))),
        Err(e) => return Err(AdmissionCheck::Defer(format!("could not read original admission for ask {request_id}: {e}; nothing was run"))),
    };
    let current_performer = db.get_context(context_id).map(|row| row.and_then(|r| r.performer))
        .map_err(|e| AdmissionCheck::Defer(format!("could not read context {context_id}: {e}; nothing was run")))?;
    let current_root = db.live_lineage_root(context_id)
        .map_err(|e| AdmissionCheck::Defer(format!("could not read lineage root of {context_id}: {e}; nothing was run")))?;
    // This snapshot checks identity only. A revoked project must settle its
    // receipt after the claim, rather than look like a transient DB failure.
    let current_provider = db.execution_binding(context_id)
        .map(|binding| binding.and_then(|b| serde_json::to_string(&b).ok()).unwrap_or_default())
        .map_err(|e| AdmissionCheck::Defer(format!("could not read remote provider binding for {context_id}: {e}; nothing was run")))?;
    Ok(AdmissionSnapshot { admission, current_performer, current_root, current_provider })
}

fn verify_exact_admission_snapshot(
    kernel: &Kernel,
    request_id: &str,
    context_id: ContextId,
    expected_action_kind: &str,
    snapshot: Result<AdmissionSnapshot, AdmissionCheck>,
) -> AdmissionCheck {
    use crate::kernel_db::AdmissionKind;
    let AdmissionSnapshot { admission, current_performer, current_root, current_provider } = match snapshot {
        Ok(snapshot) => snapshot,
        Err(failure) => return failure,
    };
    if admission.context_id != context_id {
        return AdmissionCheck::Refuse(format!("ask {request_id} target context changed since admission; nothing was run"));
    }
    if admission.action_kind != expected_action_kind {
        return AdmissionCheck::Refuse(format!(
            "ask {request_id} action kind changed since admission (recorded '{}', expected '{expected_action_kind}'); nothing was run",
            admission.action_kind
        ));
    }
    if admission.performer_id != current_performer {
        return AdmissionCheck::Refuse(format!("ask {request_id} performer changed since admission; nothing was run"));
    }
    if admission.provider_id != current_provider {
        return AdmissionCheck::Refuse(format!("ask {request_id} remote provider binding changed since admission; nothing was run"));
    }
    let key_check = kernel.key_admission();
    match admission.kind {
        AdmissionKind::OwnerUserKey => {
            let Some(fp) = admission.key_fingerprint.as_deref() else {
                return AdmissionCheck::Refuse(format!("ask {request_id} owner_user_key admission carries no key fingerprint; nothing was run"));
            };
            if admission.owner_id != current_root || current_root != Some(admission.principal_id) {
                return AdmissionCheck::Refuse(format!("ask {request_id} lineage owner changed since admission; nothing was run"));
            }
            let Some(checker) = key_check else {
                return AdmissionCheck::Refuse(format!("ask {request_id} cannot verify owner_user_key without a keyring; nothing was run"));
            };
            match checker.is_user_key(admission.principal_id, fp) {
                Ok(true) => {}
                Ok(false) => return AdmissionCheck::Refuse(format!("ask {request_id} original user key is no longer valid; nothing was run")),
                Err(e) => return AdmissionCheck::Defer(format!("ask {request_id} could not verify original user key ({e}); nothing was run")),
            }
        }
        AdmissionKind::EnrolledKey => {
            let Some(fp) = admission.key_fingerprint.as_deref() else {
                return AdmissionCheck::Refuse(format!("ask {request_id} enrolled_key admission carries no key fingerprint; nothing was run"));
            };
            let Some(owner) = admission.owner_id else {
                return AdmissionCheck::Refuse(format!("ask {request_id} enrolled_key admission carries no owner; nothing was run"));
            };
            if current_root != Some(owner) {
                return AdmissionCheck::Refuse(format!("ask {request_id} lineage owner changed since admission; nothing was run"));
            }
            let Some(checker) = key_check else {
                return AdmissionCheck::Refuse(format!("ask {request_id} cannot verify enrolled_key without a keyring; nothing was run"));
            };
            match checker.is_enrolled_key(admission.principal_id, owner, fp) {
                Ok(true) => {}
                Ok(false) => return AdmissionCheck::Refuse(format!("ask {request_id} original enrolled key is revoked or changed; nothing was run")),
                Err(e) => return AdmissionCheck::Defer(format!("ask {request_id} could not verify original enrolled key ({e}); nothing was run")),
            }
        }
        AdmissionKind::OwnContext => {
            if admission.performer_id != Some(admission.principal_id) {
                return AdmissionCheck::Refuse(format!("ask {request_id} own_context admission does not match performer; nothing was run"));
            }
            if let Some(fp) = admission.key_fingerprint.as_deref() {
                let Some(checker) = key_check else {
                    return AdmissionCheck::Refuse(format!("ask {request_id} cannot verify SSH key binding without a keyring; nothing was run"));
                };
                match checker.is_bound_key(admission.principal_id, fp) {
                    Ok(true) => {}
                    Ok(false) => return AdmissionCheck::Refuse(format!("ask {request_id} original key is no longer bound; nothing was run")),
                    Err(e) => return AdmissionCheck::Defer(format!("ask {request_id} could not verify original key ({e}); nothing was run")),
                }
            }
        }
        AdmissionKind::KernelModel => {
            if admission.key_fingerprint.is_some() {
                return AdmissionCheck::Refuse(format!("ask {request_id} kernel_model admission unexpectedly carries a key fingerprint; nothing was run"));
            }
            if current_performer.is_none() {
                return AdmissionCheck::Refuse(format!("ask {request_id} kernel_model admission has no performer; nothing was run"));
            }
        }
    }
    AdmissionCheck::Ok(admission)
}

/// Recheck the original approval under the same DB guard that orders enqueue.
pub(super) fn verify_commit_admission(
    kernel: &Kernel, db: &KernelDb, request_id: &str, context_id: ContextId, actor: PrincipalId,
    source: &str, mode: super::remote_run::RemoteRequestMode,
) -> Result<(), String> {
    let stale = || "the original commit approval is no longer valid; nothing ran. Send the command again.".to_string();
    let row = db.get_approval(request_id).map_err(|_| stale())?.ok_or_else(stale)?;
    if row.status != crate::ApprovalStatus::Allowed || row.exec_source.as_deref() != Some(source)
        || row.context_id.as_slice() != context_id.as_bytes().as_slice()
        || row.actor_id.as_deref() != Some(actor.as_bytes().as_slice())
        || !matches!(runs_read_only(row.origin, row.instance.as_deref(), row.tool.as_deref()), Ok(false))
        || !db.ask_redeemed(request_id).map_err(|_| stale())?
    {
        return Err(stale());
    }
    let rows = db.ask_env(request_id).map_err(|_| stale())?;
    if super::remote_run::RemoteRequestMode::recorded(&rows, kernel.timeouts().shell_command_max).ok() != Some(mode) {
        return Err(stale());
    }
    let action = crate::kernel_db::admission_action_kind(row.origin);
    match verify_exact_admission_snapshot(kernel, request_id, context_id, action, admission_snapshot(db, request_id, context_id)) {
        AdmissionCheck::Ok(admission) if row.principal_id.as_slice() == admission.principal_id.as_bytes().as_slice() => Ok(()),
        _ => Err(stale()),
    }
}

#[cfg(test)]
pub(crate) fn verify_exact_admission(
    kernel: &Arc<Kernel>,
    request_id: &str,
    context_id: ContextId,
    _expected_actor: PrincipalId,
) -> Result<crate::kernel_db::ApprovalAdmission, String> {
    match verify_exact_admission_check(kernel, request_id, context_id, "shell") {
        AdmissionCheck::Ok(adm) => Ok(adm),
        AdmissionCheck::Defer(reason) | AdmissionCheck::Refuse(reason) => Err(reason),
    }
}

/// A newly authored pair belongs to a model turn, so a shell failure before
/// authoring it needs a seed too. Only a connected session's existing pair
/// observes its own settled error without one.
fn needs_no_shell_turn_seed(linked: Option<(BlockId, BlockId, crate::PairOwner)>) -> bool {
    !matches!(linked, Some((_, _, crate::PairOwner::Session)))
}

/// Whether a turn holding this ask reads the settled result itself, so the
/// worker sends no notice or seed. A background hold is released when its
/// command starts; its completion still reaches the model as a notice.
fn reads_result(held: &Option<super::held_asks::HolderView>) -> bool {
    held.as_ref().is_some_and(|holder| holder.until == HoldUntil::Settled)
}

/// Owns a spent approval until shared command capture takes over.
struct ApprovalPreparation<'a> {
    kernel: &'a Arc<Kernel>,
    context: ContextId,
    actor: PrincipalId,
    receipt: Option<crate::shell_operations::ShellOperationReceipt>,
    armed: bool,
}

impl Drop for ApprovalPreparation<'_> {
    fn drop(&mut self) {
        if !self.armed || !std::thread::panicking() { return; }
        let reason = "Approved action preparation panicked; nothing was run. The approval is spent.";
        if let Some(receipt) = &self.receipt {
            if let Err(error) = settle_operation_error(self.kernel, receipt, reason.into(), None) {
                tracing::error!(%error, "could not persist approved preparation panic");
            }
        } else {
            let tail = self.kernel.blocks().last_block_id(self.context);
            if let Err(error) = self.kernel.blocks().insert_block_as(
                self.context, None, tail.as_ref(), kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Error, reason, Status::Error,
                kaijutsu_types::ContentType::Plain, Some(self.actor),
            ) {
                tracing::error!("could not record approved preparation panic: {error}");
            }
        }
    }
}

/// Preparation may stop immediately: its caller still owns the claimed ask
/// and reports that no source ran. Execution uses cooperative command settlement.
async fn prepare_while_running<T, E: std::fmt::Display>(
    stop: &tokio_util::sync::CancellationToken,
    prepare: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err("kernel runtime shut down before approved execution".into()),
        result = prepare => result.map_err(|error| error.to_string()),
    }
}

/// Run an answered ask that carries executable source, or settle the blocks
/// waiting on it when it was refused.
///
/// Claim before preparation or execution. The redemption primary key grants
/// one owner; a spent claim never authorizes replay. A crash before execution
/// can lose the action. Startup does not resume approved source across restart.
/// See `docs/approval-identity.md`.
async fn act_on_executable_answer(
    kernel: &Arc<Kernel>,
    context_id: ContextId,
    principal_id: PrincipalId,
    answer: &crate::UndeliveredAnswer,
    ask: &ExecutableAsk,
    who: &str,
    stop: &tokio_util::sync::CancellationToken,
) -> ExecAction {
    if stop.is_cancelled() { return ExecAction::Deferred; }
    let source = ask.source.as_str();
    // Derive expected action_kind from the stored ask origin (matching
    // `kj/gate.rs`) and verify exact original admission BEFORE claiming the
    // single-use ask so transient DB/keyring errors defer cleanly without
    // burning approval.
    let pre_verified_admission = if matches!(answer.status, crate::ApprovalStatus::Allowed) {
        let row_origin = match kernel.kernel_db().lock().get_approval(&answer.request_id) {
            Ok(Some(row)) => row.origin,
            Ok(None) => return ExecAction::Deferred,
            Err(error) => {
                tracing::error!(ask = %answer.request_id, %error, "could not read approval origin; retaining the answer");
                return ExecAction::Deferred;
            }
        };
        let expected_action_kind = crate::kernel_db::admission_action_kind(row_origin);
        let check = verify_exact_admission_check(kernel, &answer.request_id, context_id, expected_action_kind);
        if let AdmissionCheck::Defer(reason) = &check {
            tracing::warn!(ask = %answer.request_id, %reason, "deferring approved execution until exact admission can be verified");
            return ExecAction::Deferred;
        }
        Some((expected_action_kind, check))
    } else {
        None
    };

    // Linkage may have completed since the delivery scan. Read it with context
    // state and claim under one guard; never spend an answer using a stale pair.
    let (linked, receipt, claim, held, read_only) = {
        let db = kernel.kernel_db().lock();
        match db.approval_pair_ready(&answer.request_id) {
            Ok(true) => {}
            Ok(false) => return ExecAction::Deferred,
            Err(error) => {
                tracing::error!(ask = %answer.request_id, %error, "could not read approval handoff; retaining the answer");
                return ExecAction::Deferred;
            }
        }
        let row = match db.get_approval(&answer.request_id) {
            Ok(Some(row)) => row,
            result => {
                tracing::error!(ask = %answer.request_id, ?result, "could not read approval before claiming; retaining the answer");
                return ExecAction::Deferred;
            }
        };
        let read_only = runs_read_only(row.origin, row.instance.as_deref(), row.tool.as_deref());
        let linked = match approval_pair(row.command_block_id.as_deref(), row.output_block_id.as_deref(), row.pair_owner) {
            Ok(pair) => pair,
            Err(error) => {
                tracing::error!(ask = %answer.request_id, %error, "invalid approval linkage; retaining the answer");
                return ExecAction::Deferred;
            }
        };
        // A model turn holding on this ask reads the settled pair itself:
        // no notice, no seed, no follow-up turn. Its token stops the
        // command if the turn stops waiting.
        let held = match linked {
            Some((_, _, crate::PairOwner::Turn)) => kernel.held_asks().holder(&answer.request_id),
            _ => None,
        };
        let receipt = match linked {
            Some((command, output, _)) => match crate::shell_operations::ShellOperationRegistry::receipt_for_pair_in(&db, context_id, &command, &output) {
                Ok(Some(receipt)) => Some(receipt),
                result => {
                    tracing::error!(ask = %answer.request_id, ?result, "could not read approval execution owner; retaining the answer");
                    return ExecAction::Deferred;
                }
            },
            None => None,
        };
        let claim = if matches!(answer.status, crate::ApprovalStatus::Allowed) {
            match db.get_context(context_id) {
                Ok(Some(row)) if context_row_is_live(&row) => {
                    let admission = match super::admission::ContextAdmission::acquire(&db, context_id) {
                        Ok(admission) => admission,
                        Err(error) => {
                            tracing::error!(ask = %answer.request_id, %error, "could not admit approved execution; retaining the answer");
                            return ExecAction::Deferred;
                        }
                    };
                    let performer_changed = linked.is_some_and(|(_, _, owner)| owner == crate::PairOwner::Turn)
                        && row.performer != Some(ask.actor);
                    let claim = db.in_transaction(|db| {
                        if !db.redeem_ask(&answer.request_id)? { return Ok(false); }
                        let suppression = match linked {
                            Some((_, _, crate::PairOwner::Session)) => Some("session observes the command result directly"),
                            Some((_, _, crate::PairOwner::Turn)) if reads_result(&held) => Some("the holding turn reads the command result"),
                            _ => None,
                        };
                        super::completion_notice::reserve(db,
                            &super::completion_notice::Source::Approval(answer.request_id.clone()), suppression)?;
                        Ok(true)
                    });
                    Some((claim, performer_changed, admission))
                }
                Ok(_) => {
                    tracing::info!("gate-resume: {context_id} is no longer live; leaving ask {} unclaimed", answer.request_id);
                    return ExecAction::Deferred;
                }
                Err(error) => {
                    tracing::error!("gate-resume: could not read {context_id} before claiming ask {}: {error}", answer.request_id);
                    return ExecAction::Deferred;
                }
            }
        } else { None };
        (linked, receipt, claim, held, read_only)
    };

    // The receipt determines what a detached turn may learn from any
    // outcome, including cancellation or an error before execution starts.
    let metadata_operation = receipt.as_ref().filter(|receipt| {
        use super::completion_notice::{WakeOnCompletion, wake_on_completion};
        !matches!(wake_on_completion(&kernel.kernel_db().lock(), &receipt.operation_id),
            Ok(WakeOnCompletion::Omitted | WakeOnCompletion::False))
    }).map(|receipt| receipt.operation_id.clone());

    // A denial runs nothing. A connected session sees its settled pair
    // directly. A model turn does not: its cached mailbox cannot observe an
    // in-place edit, so it also receives an explicit no-run seed.
    if !matches!(answer.status, crate::ApprovalStatus::Allowed) {
        let Some((_, output_block_id, owner)) = linked else {
            return ExecAction::FallThrough;
        };
        // A session or a holding turn reads its pair directly, so settling
        // the pair delivers the refusal, and the same acceptance spends the
        // answer: no reader sees the pair settled with its answer still
        // undelivered. A turn's refusal seed spends it in the same
        // acceptance as the seed block.
        let turn_seeded = owner == crate::PairOwner::Turn && held.is_none();
        let redeem = (!turn_seeded).then_some(answer.request_id.as_str());
        if let Err(error) = settle_operation_error(kernel, receipt.as_ref().expect("linked ask has a receipt"), ask.denial.clone(), redeem) {
            tracing::error!(ask = %answer.request_id, %error, "refusal settlement failed; retaining the answer");
            return ExecAction::Deferred;
        }
        if turn_seeded {
            if let Some(id) = metadata_operation { return ExecAction::MetadataRefusal(id); }
            return ExecAction::Tell(unrun_turn_seed(who, answer.status, &answer.description, &output_block_id));
        }
        if held.is_some() { kernel.held_asks().release(&answer.request_id); }
        return ExecAction::Settled;
    }

    let (claim, performer_changed, admission) = claim.expect("allowed answers attempt a claim");
    debug_assert_eq!(admission.context(), context_id);
    match claim {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(
                "gate-resume: ask {} was already redeemed by someone else; not running it",
                answer.request_id
            );
            return ExecAction::Settled;
        }
        Err(e) => {
            // Fail closed. Running without the claim is the one outcome
            // this whole ordering exists to prevent.
            tracing::error!(
                "gate-resume: could not claim ask {} ({e}); not running it",
                answer.request_id
            );
            return ExecAction::Deferred;
        }
    }

    let failure = |legacy: String| match &metadata_operation {
        Some(id) => ExecAction::Tell(format!(
            "Approval {}: shell operation {id} encountered an error. Check its receipt with kj wait --operation '{id}' before retrying.",
            answer.request_id,
        )),
        None => ExecAction::Tell(legacy),
    };

    let read_only = if performer_changed {
        Err("The context's performer changed after this ask was raised; nothing was run.".to_string())
    } else {
        read_only.map_err(|error| format!("The stored command did not run: {error}. The approval is spent. \
            Make the call again if you still need it."))
    };
    let read_only = match read_only {
        Ok(read_only) => read_only,
        Err(reason) => {
            if let Some((_, output, _)) = linked
                && let Err(error) = settle_operation_error(kernel, receipt.as_ref().expect("linked ask has a receipt"), reason.clone(), None)
            {
                return failure(format!("{reason} Its result could not be persisted: {error}. Inspect block {}.", output.to_key()));
            }
            tracing::error!("gate-resume: ask {}: {reason}", answer.request_id);
            if held.is_some() {
                kernel.held_asks().release(&answer.request_id);
                return ExecAction::Settled;
            }
            return failure(reason);
        }
    };

    let mut preparation = ApprovalPreparation {
        kernel, context: context_id, actor: ask.actor,
        receipt: receipt.clone(), armed: true,
    };

    // Re-verify the exact original admission AFTER the single-use claim as
    // well, so a revocation, rebind, or performer/lineage change during the
    // write-lock wait is still caught. Never delegates the reviewer's `user`
    // bit and never runs as the reviewer.
    let (expected_action_kind, pre_check) =
        pre_verified_admission.expect("allowed answers verify admission before claim");
    let post_check = match pre_check {
        AdmissionCheck::Ok(_) => {
            verify_exact_admission_check(kernel, &answer.request_id, context_id, expected_action_kind)
        }
        other => other,
    };
    let verified_admission = match post_check {
        AdmissionCheck::Ok(adm) => adm,
        AdmissionCheck::Refuse(reason) | AdmissionCheck::Defer(reason) => {
            if let Some((_, output, _)) = linked
                && let Err(error) = settle_operation_error(
                    kernel,
                    receipt.as_ref().expect("linked ask has a receipt"),
                    reason.clone(),
                    None,
                )
            {
                return failure(format!("{reason} Its result could not be persisted: {error}. Inspect block {}.", output.to_key()));
            }
            tracing::error!("gate-resume: ask {}: {reason}", answer.request_id);
            if held.is_some() {
                kernel.held_asks().release(&answer.request_id);
                return ExecAction::Settled;
            }
            return failure(reason);
        }
    };

    // Ephemeral session id purely to key the runtime kaish context binding.
    // Identity and authority come strictly from `verified_admission`, never
    // from the reviewer or from a synthetic widened principal.
    let session_id = SessionId::new();
    let name = format!("{}-gate-{}", kernel.id(), session_id.short());
    // A bound context's workspace program goes to its provider. No kernel
    // shell is built for it, so it cannot run on this host.
    let remote = {
        let db = kernel.kernel_db().lock();
        db.ask_env(&answer.request_id).map_err(|e| format!("what this ask recorded could not be read: {e}")).and_then(|rows| {
            let now = super::remote_run::RemoteSubmission::capture(&db, context_id)?;
            let bound = now.is_some();
            let current_provider = now
                .as_ref()
                .and_then(|r| serde_json::to_string(&r.binding).ok())
                .unwrap_or_default();
            if current_provider != verified_admission.provider_id {
                return Err("the context's execution provider changed since this ask was recorded; nothing ran.".into());
            }
            let pinned = super::remote_run::RemoteSubmission::approved(now, &rows, source, kernel.timeouts().shell_command_max)?;
            let elsewhere = bound
                && kaish_kernel::plan_program(source).is_ok_and(|planned| {
                    matches!(crate::execution::classify_planned(&planned), crate::execution::ProgramTarget::Workspace)
                });
            match pinned {
                None if elsewhere => Err("this ask recorded no execution provider, so nothing ran. Send the command again.".into()),
                None => Ok(None),
                Some((submission, mode)) => {
                    if mode.review().is_some() {
                        super::commit_guard::authorize(kernel, &db, context_id, ask.actor, &submission)?;
                    }
                    Ok(Some((submission, mode)))
                }
            }
        })
    };
    let remote = match remote {
        Ok(Some((submission, mode))) if mode.review().is_some() => {
            let request = submission.request("approval-pickup".into(), source.into(), ask.stdin.clone(), read_only, mode);
            prepare_while_running(stop, super::commit_guard::verified_request(
                kernel, context_id, ask.actor, &submission, &request, mode.review(),
            )).await.and_then(|verified| {
                if verified.is_none() || receipt.as_ref().is_some_and(|receipt| receipt.ask_id.as_deref() != Some(answer.request_id.as_str())) {
                    return Err("the command does not match its commit approval; nothing ran".into());
                }
                Ok(Some((submission, mode)))
            })
        }
        other => other,
    };
    let kaish = match &remote {
        Ok(None) => Some(match prepare_while_running(stop, async {
        let dispatcher = kernel.broker().kj_dispatcher().await.ok_or_else(||
            anyhow::anyhow!("context shell requires a registered kj dispatcher"))?;
        EmbeddedKaish::for_context(
        &dispatcher,
        &name,
        ShellIdentity {
            requester: verified_admission.principal_id,
            performer: verified_admission.performer_id.unwrap_or(ask.actor),
            reviewer: Some(ask.reviewer),
            context: context_id,
            session: session_id,
        },
        if read_only {
            ShellPolicy::ReadOnly
        } else {
            ShellPolicy::Approved(crate::runtime::kj_builtin::ApprovedKj::planned_in(source)
                .allowed_by_person(false))
        },
        ShellCwd::Captured(ask.cwd.as_ref().map(std::path::PathBuf::from)),
        dispatcher.semantic_index(),
        dispatcher.block_source(),
        ).await
    }).await {
        Ok(kaish) => kaish,
        Err(e) => {
            tracing::error!(
                "gate-resume: could not materialize a shell for ask {} ({e}); the \
                 approval is spent and nothing ran",
                answer.request_id
            );
            if let Some((_, output_block_id, _owner)) = linked
                && let Err(error) = settle_operation_error(
                    kernel,
                    receipt.as_ref().expect("linked ask has a receipt"),
                    format!("approved, but no shell could be built to run it: {e}"),
                    None,
                )
            {
                return failure(format!("The approved action did not run because no shell could be built: {e}. Its result could not be persisted: {error}. Inspect block {}.", output_block_id.to_key()));
            }
            if held.is_some() {
                kernel.held_asks().release(&answer.request_id);
                return ExecAction::Settled;
            }
            if needs_no_shell_turn_seed(linked) {
                return failure(no_shell_turn_seed(
                    who,
                    &answer.description,
                    linked.as_ref().map(|(_, output_block_id, _)| output_block_id),
                    &e,
                ));
            }
            return ExecAction::Settled;
        }
    }),
        _ => None,
    };

    // `tell` is true for a pair whose turn ended at the gate: one this
    // driver authors fresh below, or a model turn's own linked pair
    // (`PairOwner::Turn`). A connected session's linked pair
    // (`PairOwner::Session`) watches its own blocks, so a fill tells
    // nobody.
    let (receipt, tell) = match receipt {
        Some(receipt) => (receipt, matches!(linked, Some((_, _, crate::PairOwner::Turn))) && !reads_result(&held)),
        None => match kernel.blocks().start_shell_operation(crate::shell_operations::ShellOperationStart {
            notify: false, issuing_epoch: None,
            context: context_id, principal: principal_id, actor: ask.actor, source,
            tool: "shell", input: serde_json::json!({"code": source}), kind: TypesToolKind::Shell,
            role: kaijutsu_types::Role::Model, excluded: false, status: Status::Running,
            ask: Some((&answer.request_id, crate::PairOwner::Turn)),
        }) {
            Ok(receipt) => (receipt, true),
            Err(e) => {
                tracing::error!(
                    "gate-resume: could not author blocks for ask {} ({e}); the approval \
                     is spent and nothing ran",
                    answer.request_id
                );
                return failure(format!(
                    "{who} approved the action you were waiting on: {}\n\nThe approval is spent and nothing ran: its command and result could not be recorded ({e}). Ask again after fixing storage.",
                    answer.description,
                ));
            }
        },
    };
    let output_block_id = receipt.output_block_id;
    preparation.receipt = Some(receipt.clone());

    // Cancellation after redemption spends the approval but settles its pair
    // without running the source. The run is held to the scripts the ask
    // recorded, a change since then taking a new answer, and is given the
    // values it recorded.
    // Bound first: the checks below take the database lock themselves.
    let recorded = crate::kj::gate::approved_check(&kernel.kernel_db().lock(), &answer.request_id);
    let restored = match recorded {
        Ok(check) => match crate::council::programs::verify_judged(kernel.vfs().as_ref(), &check.files).await {
            Ok(()) => prepare_while_running(stop, check.still_holds(kernel, context_id)).await.map(|()| check),
            Err(_) => Err(check.changed("a script this command runs")),
        },
        Err(why) => Err(why),
    };
    // A remote run is held to what was sent there, not to this host's values.
    let restored = match &remote {
        Ok(None) => restored,
        Ok(Some(_)) => Ok(Default::default()),
        Err(why) => Err(why.clone()),
    };
    let (check, failed): (crate::council::programs::RunCheck, _) = match restored {
        Ok(check) => (check, None),
        Err(why) => (Default::default(), Some(why)),
    };
    if let Some(why) = failed {
        let reason = format!("approved, but not run: {why}");
        if let Err(error) = settle_operation_error(kernel, &receipt, reason.clone(), None) {
            return failure(format!("{reason}. Its result could not be persisted: {error}. Inspect block {}.", output_block_id.to_key()));
        }
        if held.is_some() {
            kernel.held_asks().release(&answer.request_id);
            return ExecAction::Settled;
        }
        return if tell {
            failure(format!(
                "{who} approved the action you were waiting on: {}\n\n\
                 It did not run: {why}. Block {} carries the same message. Ask again.",
                answer.description,
                output_block_id.to_key()
            ))
        } else {
            ExecAction::Settled
        };
    }

    tracing::info!(
        "gate-resume: running approved ask {} in {context_id}",
        answer.request_id
    );
    // Shared capture owns unwinding after source execution can begin. Never
    // replace its captured output with a preparation-only no-run result.
    preparation.armed = false;
    // A holding turn that stops waiting stops the command it waits on.
    let run_cancel = stop.child_token();
    // A background hold is released as soon as the command starts.
    let (job_ready, started) = match &held {
        Some(holder) if holder.until == HoldUntil::Started => {
            let (ready, started) = tokio::sync::oneshot::channel();
            (Some(ready), Some(started))
        }
        _ => (None, None),
    };
    if let Some(started) = started {
        let kernel = kernel.clone();
        let request_id = answer.request_id.clone();
        tokio::spawn(async move {
            if started.await.is_ok() { kernel.held_asks().release(&request_id); }
        });
    }
    if let Some(holder) = held.as_ref().map(|holder| holder.stopped.clone()) {
        let run_cancel = run_cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = holder.cancelled() => run_cancel.cancel(),
                _ = run_cancel.cancelled() => {}
            }
        });
    }
    let outcome = match (&remote, &kaish) {
        (Ok(Some((submission, mode))), _) => {
            super::remote_run::run_approved(
                kernel, &receipt, submission, source, ask.stdin.clone(), read_only, *mode, run_cancel.clone(),
                ask.actor, job_ready,
            )
            .await
        }
        (_, Some(kaish)) => crate::runtime::command::run_into_blocks(
        kaish,
        source,
        &receipt,
        kernel,
        &crate::mcp::CallContext::new(principal_id, context_id, session_id, kernel.id())
            .with_actor(ask.actor, Some(ask.reviewer)),
        // A read-only ask leaves the context's cwd and env unchanged, as the
        // read-only shell it was raised on does.
        CommandRunOptions { stdin: ask.stdin.clone(), check, cancel: Some(run_cancel.clone()), job_ready,
            state_writeback: if read_only { crate::runtime::command::ShellStateWriteBack::Discard }
                else { crate::runtime::command::ShellStateWriteBack::Persist },
            ..Default::default() },
    )
    .await,
        _ => unreachable!("a run has a provider or a shell"),
    };
    run_cancel.cancel();
    // Released by now unless a background command never started.
    if held.is_some() { kernel.held_asks().release(&answer.request_id); }
    if let Ok(outcome) = &outcome {
        log_resumed_outcome(&answer.request_id, context_id, &output_block_id, outcome);
    }
    if reads_result(&held) {
        if let Err(error) = &outcome {
            tracing::error!(
                request_id = %answer.request_id,
                context_id = %context_id,
                output_block_id = %output_block_id.to_key(),
                %error,
                "approved command settlement failed for a holding turn"
            );
        }
        return ExecAction::Settled;
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::error!(
                request_id = %answer.request_id,
                context_id = %context_id,
                output_block_id = %output_block_id.to_key(),
                %error,
                "gate-resume: approved command settlement failed"
            );
            kernel.turns().conversations().evict(context_id);
            return failure(format!("Approved command settlement failed: {error}. Inspect operation output {} before retrying.", output_block_id.to_key()));
        }
    };

    // `run_into_blocks` just settled the pair in place. When it was
    // already `Waiting` in a cached mailbox, that edit is invisible to
    // `catch_up`; evict so the next turn hydrates cold and reads the real
    // output instead of the stale "waiting" text.
    kernel.turns().conversations().evict(context_id);

    if tell {
        // Either the output blocks reach the model as new blocks in its
        // context (driver-authored), or the fill is an in-place edit to a
        // model turn's own pair that its cached mailbox will not re-read on
        // its own (`PairOwner::Turn`); either way the seed names that block
        // and carries only what the outcome needs. A wake_on_completion: true
        // request keeps the approval wake eligible but carries metadata only.
        if metadata_operation.is_some() {
            ExecAction::Tell(super::completion_notice::approval_notice_message(
                &answer.request_id, &receipt.operation_id, &outcome.envelope(), true,
            ))
        } else {
            ExecAction::Tell(executed_turn_seed(who, source, &outcome.envelope(), &output_block_id))
        }
    } else {
        ExecAction::Settled
    }
}

/// Log rejected, faulted, refused, or erroring resumed command outcomes so
/// settlement with an empty stdout body is never silent.
fn log_resumed_outcome(
    request_id: &str,
    context_id: ContextId,
    output_block_id: &BlockId,
    outcome: &super::command_outcome::CommandOutcome,
) {
    use super::command_outcome::{CommandExecution, CommandHookEffect};
    let output_block = output_block_id.to_key();
    let mut logged = false;

    match &outcome.execution {
        CommandExecution::Rejected(reason) => {
            tracing::warn!(
                request_id = %request_id,
                context_id = %context_id,
                output_block_id = %output_block,
                reason = %reason,
                "gate-resume: approved command execution was rejected"
            );
            logged = true;
        }
        CommandExecution::Fault(reason) => {
            tracing::error!(
                request_id = %request_id,
                context_id = %context_id,
                output_block_id = %output_block,
                reason = %reason,
                "gate-resume: approved command execution faulted"
            );
            logged = true;
        }
        CommandExecution::NotRun | CommandExecution::Completed(_) => {}
    }

    if let Some(CommandHookEffect::Refused { reason, waiting, ask_id, .. }) = &outcome.hook {
        tracing::warn!(
            request_id = %request_id,
            context_id = %context_id,
            output_block_id = %output_block,
            waiting = *waiting,
            ask_id = ?ask_id,
            reason = %reason,
            "gate-resume: approved command outcome was refused by hook"
        );
        logged = true;
    }

    if let Some(reason) = &outcome.settlement_error {
        tracing::error!(
            request_id = %request_id,
            context_id = %context_id,
            output_block_id = %output_block,
            reason = %reason,
            "gate-resume: approved command settlement recorded an error"
        );
        logged = true;
    }

    let envelope = outcome.envelope();
    if !logged && envelope.is_error() {
        let reason = envelope
            .error
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let stderr = envelope.stderr.trim();
                (!stderr.is_empty()).then_some(stderr)
            })
            .unwrap_or("command finished with error status");
        tracing::warn!(
            request_id = %request_id,
            context_id = %context_id,
            output_block_id = %output_block,
            status = ?envelope.status,
            exit_code = ?envelope.exit_code,
            reason = %reason,
            "gate-resume: approved command finished with error"
        );
    }
}

/// No caller survives a kernel restart to finish an unpublished handoff.
/// Retain the reviewer's decision, but retire its invocation without execution.
/// Run after captured-result recovery and before settling other interruptions.
pub(crate) fn recover_unpublished_pairs(kernel: &Kernel) -> Result<usize, String> {
    let held = kernel.kernel_db().lock().unpublished_approval_pairs().map_err(|error| error.to_string())?;
    let reason = "Kernel restarted before the caller published its Waiting result. Source did not run.";
    for request in &held {
        let row = kernel.kernel_db().lock().get_approval(request).map_err(|error| error.to_string())?
            .ok_or_else(|| format!("unpublished approval {request} has no ask"))?;
        let pair = approval_pair(row.command_block_id.as_deref(), row.output_block_id.as_deref(), row.pair_owner)?;
        if let Some((command, output, owner)) = pair {
            let context = ContextId::try_from_slice(&row.context_id).ok_or("unpublished approval has an invalid context")?;
            if !kernel.blocks().contains(context) { kernel.blocks().load_one_from_db(context).map_err(|error| error.to_string())?; }
            let mut outcome = super::command_outcome::CommandOutcome::new(super::command_outcome::CommandExecution::NotRun, 0);
            outcome.hook = Some(super::command_outcome::CommandHookEffect::Refused {
                reason: reason.into(), waiting: false, ask_id: Some(request.clone()), refusal: None,
                interrupted: false,
            });
            super::command::settle_outcome(kernel, context, &command, &output, &outcome, Some(owner))?;
        } else {
            kernel.kernel_db().lock().in_transaction(|db| db.abandon_approval_pair(request, None, reason)).map_err(|error| error.to_string())?;
        }
    }
    Ok(held.len())
}

/// Delivery passes each kernel has finished. A test that expects the worker to
/// leave something alone waits for passes, not for time.
#[cfg(any(test, feature = "test-util"))]
static PASSES: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<kaijutsu_types::KernelId, u64>>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-util"))]
struct Pass(kaijutsu_types::KernelId);

#[cfg(any(test, feature = "test-util"))]
impl Drop for Pass {
    fn drop(&mut self) {
        *PASSES.lock().entry(self.0).or_default() += 1;
    }
}

/// Return once a delivery pass that started after this call has finished.
#[cfg(any(test, feature = "test-util"))]
pub async fn await_delivery_pass(kernel: &Kernel) {
    let finished = || PASSES.lock().get(&kernel.id()).copied().unwrap_or(0);
    // A pass may be under way; the second to finish from here started after.
    let wanted = finished() + 2;
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while finished() < wanted {
            kernel.ledger_flows().publish(crate::flows::LedgerFlow::Changed { generation: 0 });
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approval worker finishes a delivery pass");
}

/// Owned handle for the dedicated supervised approval-delivery task.
/// Unlike normal work, `run_delivery` is a process-lifetime daemon loop and
/// holds zero `RuntimePool` permits; shutdown cancels its token and joins this
/// handle directly.
pub(crate) struct ApprovalDeliveryHandle {
    thread_id: std::thread::ThreadId,
    joined: futures::future::Shared<futures::future::BoxFuture<'static, Result<(), String>>>,
}

impl ApprovalDeliveryHandle {
    pub(crate) async fn join(&self) -> Result<(), String> {
        if self.thread_id == std::thread::current().id() {
            return Err("approval delivery thread cannot wait for its own shutdown".into());
        }
        self.joined.clone().await
    }
}

/// Subscribe and snapshot old answers before accepting new delivery. Runs on
/// its own dedicated supervised thread (`LocalSet` + 16 MiB kaish stack) so it
/// permanently holds zero `RuntimePool` permits while preserving bounded fair
/// delivery (`DELIVERY_CAP_PER_SCAN` / `APPROVED_RUN_CAP` / round-robin
/// `scan_after`).
pub(crate) fn start(kernel: &Arc<Kernel>) -> Result<ApprovalDeliveryHandle, String> {
    let sub = kernel.ledger_flows().subscribe("ledger.changed");
    // Answers already outstanding belong to callers from the previous lifetime.
    // Never wake that backlog because an unrelated new answer arrives.
    // A drift answer has no caller to wake; its held block waits for it, so
    // it is settled whenever it was given.
    let woken = kernel.kernel_db().lock().undelivered_answers()
        .map_err(|error| format!("could not read approval backlog: {error}"))?
        .into_iter().filter(|answer| !matches!(
            answer.origin,
            approval_ledger::types::Origin::Drift
                | approval_ledger::types::Origin::Board
                | approval_ledger::types::Origin::ConsoleAssist
        ))
        .map(|answer| answer.request_id).collect();
    let owner = Arc::downgrade(kernel);
    let parent_stop = kernel.runtime_worker_shutdown_token().clone();
    if parent_stop.is_cancelled() {
        return Err("kernel runtime is shut down".into());
    }
    let child_stop = parent_stop.child_token();
    let (started, ready) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let thread = crate::spawn_kaish_thread("kernel-approval-delivery", move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                let message = format!("approval delivery runtime failed to start: {error}");
                let _ = started.send(Err(message.clone()));
                parent_stop.cancel();
                return Err(message);
            }
        };
        let _entered = runtime.enter();
        let local = tokio::task::LocalSet::new();
        if started.send(Ok(())).is_err() {
            return Err("approval delivery startup receiver disappeared".into());
        }
        let outcome = local.block_on(&runtime, async move {
            AssertUnwindSafe(run_delivery(owner, sub, woken, child_stop))
                .catch_unwind()
                .await
        });
        match outcome {
            Ok(()) => Ok(()),
            Err(panic) => {
                let detail = panic_message(panic.as_ref());
                tracing::error!("approval delivery task panicked: {detail}");
                parent_stop.cancel();
                Err(format!("approval delivery task panicked: {detail}"))
            }
        }
    }).map_err(|error| format!("could not spawn approval delivery thread: {error}"))?;
    ready.recv().map_err(|_| "approval delivery thread stopped during startup".to_string())??;
    let thread_id = thread.thread().id();
    let joined = async move {
        tokio::task::spawn_blocking(move || {
            thread.join().map_err(|_| "approval delivery thread panicked".to_string())?
        })
        .await
        .map_err(|error| format!("approval delivery join failed: {error}"))?
    }
    .boxed()
    .shared();
    Ok(ApprovalDeliveryHandle { thread_id, joined })
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

enum ApprovedDelivery {
    Settled,
    Deferred,
    Retain(super::completion_notice::Source, String),
}

async fn deliver_approved_answer(
    kernel: &Arc<Kernel>,
    context: ContextId,
    principal: PrincipalId,
    answer: &crate::UndeliveredAnswer,
    ask: &ExecutableAsk,
    who: &str,
    stop: &tokio_util::sync::CancellationToken,
) -> ApprovedDelivery {
    use super::completion_notice::{self, Source};
    match act_on_executable_answer(kernel, context, principal, answer, ask, who, stop).await {
        ExecAction::Settled => ApprovedDelivery::Settled,
        ExecAction::Deferred => ApprovedDelivery::Deferred,
        ExecAction::Tell(text) => {
            let source = Source::Approval(answer.request_id.clone());
            if let Err(error) = completion_notice::prepare(&kernel.kernel_db().lock(), &source, &text) {
                tracing::error!(%error, "approved completion could not be retained; recovery owns the pending notice");
                return ApprovedDelivery::Retain(source, text);
            }
            // The message is durable. Shutdown may cut short continuation
            // admission, but cannot interrupt the command that produced it.
            tokio::select! {
                biased;
                result = completion_notice::deliver(kernel, &source, stop) => {
                    if let Err(error) = result {
                        tracing::error!(%error, "approved completion delivery failed; retaining its owner");
                    }
                }
                _ = stop.cancelled() => {}
            }
            ApprovedDelivery::Settled
        }
        ExecAction::MetadataRefusal(_) | ExecAction::FallThrough => unreachable!("an allowed executable ask does not take the refusal path"),
    }
}

async fn run_delivery(
    owner: std::sync::Weak<Kernel>,
    mut sub: crate::flows::Subscription<crate::flows::LedgerFlow>,
    mut woken: HashSet<String>,
    stop: tokio_util::sync::CancellationToken,
) {
    // Bound delivery work per scan. Periodic scans recover lost bus events
    // and drain ready notices without needing another reviewer decision.
    const DELIVERY_CAP_PER_SCAN: usize = 4;
    const APPROVED_RUN_CAP: usize = 4;
    // These futures belong to the singleton worker. A context keeps its lane
    // through settlement and notice delivery; different contexts may progress
    // while a command waits. There is no detached task or in-memory backlog.
    let mut in_flight = FuturesUnordered::new();
    let mut running_contexts = HashSet::new();
    let mut scan_after: Option<ContextId> = None;
    let mut pending_messages = HashMap::new();
    let mut reviewer_wake = super::reviewer_wake::Tracker::default();
    // A recovery scan can wait on policy files. Poll one batch alongside the
    // approval lanes, never inside a ledger pass. Shutdown can drop a pending
    // read: the wake stays durable until its synchronous claim.
    let mut selection_after = String::new();
    let selection = Fuse::terminated();
    tokio::pin!(selection);
    let mut retry = tokio::time::interval(std::time::Duration::from_secs(1));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stopping = false;
    let mut run_panic = None;
    loop {
        if stopping && in_flight.is_empty() {
            if let Some(panic) = run_panic { std::panic::resume_unwind(panic); }
            return;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled(), if !stopping => {
                stopping = true;
                continue;
            }
            Some((context, request, result)) = in_flight.next(), if !in_flight.is_empty() => {
                running_contexts.remove(&context);
                match result {
                    Ok(ApprovedDelivery::Settled) => { woken.insert(request); }
                    Ok(ApprovedDelivery::Deferred) => {}
                    Ok(ApprovedDelivery::Retain(source, message)) => { pending_messages.insert(source, message); }
                    Err(panic) => {
                        // Preserve the worker's panic policy, but cancel and
                        // join sibling runs before unwinding the scanner.
                        run_panic.get_or_insert(panic);
                        stop.cancel();
                    }
                }
                continue;
            }
            after = &mut selection, if !stopping => {
                selection_after = after;
                continue;
            }
            _ = retry.tick(), if !stopping => {
                if selection.is_terminated() {
                    let Some(kernel) = owner.upgrade() else { return; };
                    let mut after = std::mem::take(&mut selection_after);
                    selection.set(async move {
                        super::selection_wake::scan(&kernel, &mut after).await;
                        after
                    }.fuse());
                }
            }
            event = sub.recv(), if !stopping => if event.is_none() {
                stop.cancel();
                continue;
            },
        }
        let Some(owner) = owner.upgrade() else { return; };
        let kernel = &owner;
        #[cfg(any(test, feature = "test-util"))]
        let _pass = Pass(kernel.id());
        super::reviewer_wake::scan(kernel, &mut reviewer_wake);
        if let Err(error) = super::command::retry_retained_outcomes(kernel, DELIVERY_CAP_PER_SCAN) {
            tracing::error!(%error, "could not retry captured outcomes");
        }
        let retained: Vec<_> = pending_messages.keys().take(DELIVERY_CAP_PER_SCAN).cloned().collect();
        for source in retained {
            let message: &String = &pending_messages[&source];
            match super::completion_notice::prepare(&kernel.kernel_db().lock(), &source, message) {
                Ok(()) => { pending_messages.remove(&source); }
                Err(error) => tracing::error!(%error, "completion message persistence failed; retaining its live copy"),
            }
        }
        let ready = match super::completion_notice::sources(&kernel.kernel_db().lock(), true, DELIVERY_CAP_PER_SCAN) {
            Ok(ready) => ready,
            Err(error) => { tracing::error!(%error, "could not read completion notifications"); continue; }
        };
        let mut delivered_this_scan = ready.len();
        for source in ready {
            if stop.is_cancelled() { break; }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                result = super::completion_notice::deliver(kernel, &source, &stop) => {
                    if let Err(error) = result {
                        tracing::error!(?source, %error, "completion delivery failed; retaining its owner");
                    }
                }
            }
        }
        // The event carries only a generation; the ledger is the
        // authority, so re-read it rather than trusting the number.
        // `ledger.changed` is on the timing lane (lossy by design):
        // periodic scans also re-read outstanding work if no later event arrives.
        let answers = {
            let db = kernel.kernel_db().lock();
            match db.undelivered_answers() {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!("gate-resume: could not read the ledger: {e}");
                    continue;
                }
            }
        };

        // Walk the contexts from the last admission, not from the oldest
        // answer each time: permanently deferred runs must not spend every
        // scan's budget. Keep ledger order inside each context. These groups
        // are just a view of this scan's snapshot, not a queue of accepted work.
        let lanes = {
            let mut positions = HashMap::new();
            let mut lanes: Vec<Vec<_>> = Vec::new();
            for answer in answers.into_iter().filter(|answer| !woken.contains(&answer.request_id)) {
                let index = *positions.entry(answer.context_id.clone()).or_insert_with(|| {
                    lanes.push(Vec::new());
                    lanes.len() - 1
                });
                lanes[index].push(answer);
            }
            if let Some(&pivot) = scan_after.and_then(|context| positions.get(context.as_bytes().as_slice())) {
                let count = lanes.len();
                lanes.rotate_left((pivot + 1) % count);
            }
            lanes
        };
        let mut blocked_contexts = HashSet::new();
        for answer in lanes.into_iter().flatten() {
            if stop.is_cancelled() { break; }
            // The ledger query already leaves a console proposal out. The
            // console entry alone decides and runs one; nothing here may seed
            // or resume a context for it.
            if answer.origin == approval_ledger::types::Origin::ConsoleAssist {
                continue;
            }
            if delivered_this_scan >= DELIVERY_CAP_PER_SCAN {
                tracing::warn!(
                    "gate-resume: stopped at {DELIVERY_CAP_PER_SCAN} deliveries for one scan; the rest wait for the next scan"
                );
                break;
            }
            let Ok(bytes) = <[u8; 16]>::try_from(answer.context_id.as_slice()) else {
                tracing::error!(
                    "gate-resume: ask {} has a context_id that is not 16 bytes; skipping",
                    answer.request_id
                );
                continue;
            };
            let context_id = ContextId::from(uuid::Uuid::from_bytes(bytes));
            if running_contexts.contains(&context_id) || blocked_contexts.contains(&context_id) {
                continue;
            }

            // Preserve the requester: redemption is principal-scoped.
            let Ok(pbytes) = <[u8; 16]>::try_from(answer.principal_id.as_slice())
            else {
                tracing::error!(
                    "gate-resume: ask {} has a principal_id that is not 16 bytes; skipping",
                    answer.request_id
                );
                continue;
            };
            let principal_id =
                kaijutsu_types::PrincipalId::from(uuid::Uuid::from_bytes(pbytes));

            // A board ask holds a topic post block (its context_id is the topic's
            // document_id, which has no row in `contexts`). Normally settled
            // synchronously by `decide_ask_with_reason`; handle here too for
            // crash recovery between `decide` and `settle`.
            if answer.origin == approval_ledger::types::Origin::Board {
                let allowed = answer.status == crate::ApprovalStatus::Allowed;
                match crate::kj::board::settle_board_post_answer(kernel, &answer.request_id, allowed) {
                    Ok(()) => { woken.insert(answer.request_id.clone()); }
                    Err(error) => tracing::error!(ask = %answer.request_id, %error, "gate-resume: could not settle a board post answer; retrying"),
                }
                delivered_this_scan += 1;
                continue;
            }


            // Audit rows outlive their contexts. Only live contexts
            // may receive a seed or spend another provider request.
            match kernel.kernel_db().lock().get_context(context_id) {
                Ok(Some(row)) if context_row_is_live(&row) => {}
                Ok(Some(row)) => {
                    tracing::info!(
                        "gate-resume: {context_id} is {}; leaving ask {} uncollected",
                        if row.is_archived() {
                            "archived".to_string()
                        } else {
                            format!("{:?}, not Live", row.context_state)
                        },
                        answer.request_id
                    );
                    woken.insert(answer.request_id.clone());
                    continue;
                }
                Ok(None) => {
                    tracing::info!(
                        "gate-resume: {context_id} no longer exists; leaving ask {} \
                         uncollected",
                        answer.request_id
                    );
                    woken.insert(answer.request_id.clone());
                    continue;
                }
                Err(e) => {
                    // Fail closed: an unreadable context is not a
                    // reason to write into it.
                    tracing::error!(
                        "gate-resume: could not read context {context_id} ({e}); not waking"
                    );
                    continue;
                }
            }

            // The whole row, because the summary does not carry
            // `exec_source` — and whether an answer runs here or
            // sends its caller back to try again is exactly that
            // field.
            let row = match kernel.kernel_db().lock().get_approval(&answer.request_id) {
                Ok(Some(row)) => row,
                Ok(None) => {
                    tracing::error!(
                        "gate-resume: ask {} has an answer but no row; skipping",
                        answer.request_id
                    );
                    woken.insert(answer.request_id.clone());
                    continue;
                }
                Err(e) => {
                    // Fail closed: an unreadable row is not a reason
                    // to guess which branch it belongs in.
                    tracing::error!(
                        "gate-resume: could not read ask {} ({e}); not acting on it",
                        answer.request_id
                    );
                    continue;
                }
            };

            // A drift ask holds a block, not a caller: release or dismiss
            // it here, and wake nobody.
            if row.origin == approval_ledger::types::Origin::Drift {
                let allowed = answer.status == crate::ApprovalStatus::Allowed;
                // A failed settle stays unwoken, so the next scan retries it.
                match crate::kj::drift::settle_drift_answer(kernel, &answer.request_id, allowed) {
                    Ok(()) => { woken.insert(answer.request_id.clone()); }
                    Err(error) => tracing::error!(ask = %answer.request_id, %error, "gate-resume: could not settle a drift answer; retrying"),
                }
                delivered_this_scan += 1;
                continue;
            }

            // A refusal ask holds a context, not a caller: lift the hold or
            // leave it, and wake nobody.
            if row.origin == approval_ledger::types::Origin::Refusal {
                let allowed = answer.status == crate::ApprovalStatus::Allowed;
                match kernel.settle_refusal_answer(&answer.request_id, allowed) {
                    Ok(()) => { woken.insert(answer.request_id.clone()); }
                    Err(error) => tracing::error!(ask = %answer.request_id, %error, "gate-resume: could not settle a refusal answer"),
                }
                delivered_this_scan += 1;
                continue;
            }

            match kernel.kernel_db().lock().approval_pair_ready(&answer.request_id) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::error!(ask = %answer.request_id, %error, "could not read approval handoff");
                    continue;
                }
            }

            // Executable asks run here; other answers wake the
            // original caller to retry and redeem. Name the answerer
            // in the seed using its current character sheet.
            let who = answerer_name(kernel.kernel_db(), row.decided_by.as_deref());
            let actor = row.actor_id.as_deref().and_then(PrincipalId::try_from_slice);
            let reviewer = row.reviewer_id.as_deref().and_then(PrincipalId::try_from_slice);
            let (Some(actor), Some(reviewer)) = (actor, reviewer) else {
                tracing::error!("gate-resume: ask {} has no resolved actor/reviewer; nothing was run", answer.request_id);
                woken.insert(answer.request_id.clone());
                continue;
            };
            let reason = if answer.status == crate::ApprovalStatus::Denied {
                let db = kernel.kernel_db().lock();
                match approval_ledger::ask::denial_reason(db.conn_for_ledger(), &answer.request_id) {
                    Ok(reason) => reason,
                    Err(error) => {
                        tracing::error!(ask = %answer.request_id, %error, "could not read the denial reason; retaining the answer");
                        continue;
                    }
                }
            } else { None };
            let executable = row.exec_source.clone().map(|source| {
                let denial = denial_text(&who, row.decided_option.as_deref(), reason.as_deref());
                ExecutableAsk {
                    source,
                    stdin: row.exec_stdin.clone(),
                    cwd: row.cwd.clone(),
                    actor,
                    reviewer,
                    denial,
                }
            });

            let executed_seed = match executable {
                // A turn holding an ask with no stored command makes the
                // call itself once released; nothing to wake or seed.
                None if kernel.held_asks().release(&answer.request_id) => {
                    woken.insert(answer.request_id.clone());
                    delivered_this_scan += 1;
                    continue;
                }
                None => None,
                Some(ask) if answer.status == crate::ApprovalStatus::Allowed => {
                    if in_flight.len() >= APPROVED_RUN_CAP {
                        // The ledger keeps the backlog. Later answers in this
                        // context must not overtake its oldest eligible run.
                        blocked_contexts.insert(context_id);
                        continue;
                    }
                    running_contexts.insert(context_id);
                    scan_after = Some(context_id);
                    let kernel = kernel.clone();
                    let stop = stop.clone();
                    in_flight.push(async move {
                        let result = AssertUnwindSafe(deliver_approved_answer(
                            &kernel, context_id, principal_id, &answer, &ask, &who, &stop,
                        )).catch_unwind().await;
                        (context_id, answer.request_id, result)
                    });
                    delivered_this_scan += 1;
                    continue;
                }
                Some(ask) => {
                    match act_on_executable_answer(
                        kernel,
                        context_id,
                        principal_id,
                        &answer,
                        &ask,
                        &who,
                        &stop,
                    )
                    .await
                    {
                        ExecAction::Settled => {
                            woken.insert(answer.request_id.clone());
                            delivered_this_scan += 1;
                            continue;
                        }
                        ExecAction::Deferred => continue,
                        ExecAction::Tell(text) => Some(with_denial_reason(text, reason.as_deref())),
                        ExecAction::MetadataRefusal(id) => {
                            let decision = if answer.status == crate::ApprovalStatus::Abandoned { "cancelled" } else { "denied" };
                            Some(format!("Approval {}: shell operation {id} was {decision}. Nothing ran. \
                                Do not retry. Check the receipt with kj wait --operation '{id}'.", answer.request_id))
                        }
                        ExecAction::FallThrough => None,
                    }
                }
            };

            if stop.is_cancelled() && executed_seed.is_none() { break; }
            let turn_in_flight = kernel.turn_in_flight(context_id);

            // A plain wake is skipped while a turn is already
            // running: it will make its own next attempt, and if it
            // ends without retrying, the next ledger change picks
            // this up again. Not marked woken, so that retry stays
            // possible.
            //
            // An executed seed is never skipped this way, in flight
            // or not: filling a pair is an in-place edit, and a
            // running turn's cached mailbox does not re-read an
            // already-seen block on its own `catch_up`
            // (`llm/mailbox.rs`) — the seed is the only trace of the
            // fill that reaches it.
            if executed_seed.is_none() && turn_in_flight {
                continue;
            }

            let seed = executed_seed.unwrap_or_else(|| {
                let (decision, next) = match answer.status {
                    crate::ApprovalStatus::Allowed => ("approved", "Try the same call again; this approval authorizes it once."),
                    crate::ApprovalStatus::Abandoned => ("cancelled", "Do not retry the cancelled action. Continue with the rest of your work."),
                    _ => ("denied", "Do not retry the denied action. Continue with the rest of your work."),
                };
                let text = format!("{who} {decision} the action you were waiting on: {}\n\nNothing has run yet. {next}", answer.description);
                with_denial_reason(text, reason.as_deref())
            });

            let seed_result = if matches!(answer.status, crate::ApprovalStatus::Denied | crate::ApprovalStatus::Abandoned) {
                kernel.blocks().insert_refusal_seed(context_id, &answer.request_id, &seed)
            } else {
                let tail = kernel.blocks().last_block_id(context_id);
                kernel.blocks().insert_block_as(context_id, None, tail.as_ref(), kaijutsu_types::Role::User,
                    kaijutsu_types::BlockKind::Text, seed.clone(), Status::Done,
                    kaijutsu_types::ContentType::Plain, None).map(Some)
            };
            let seed_block = match seed_result {
                Ok(Some(id)) => id,
                Ok(None) => { woken.insert(answer.request_id.clone()); continue; }
                Err(error) => {
                    tracing::error!(%context_id, %error, "gate-resume: could not persist answer notification");
                    continue;
                }
            };

            // The seed is part of settling work already claimed. Shutdown
            // retains that fact, but never spends another model request on it.
            if stop.is_cancelled() { break; }

            // A turn is already in flight: the seed just written is
            // the trace of the fill, read on that turn's next
            // `catch_up` or on the next drive, and there is no turn
            // to request.
            if turn_in_flight {
                woken.insert(answer.request_id.clone());
                delivered_this_scan += 1;
                tracing::info!(
                    "gate-resume: left a seed for {context_id}'s in-flight turn, ask {}",
                    answer.request_id
                );
                continue;
            }

            let Some(continuation_epoch) = row.continuation_epoch else {
                woken.insert(answer.request_id.clone());
                delivered_this_scan += 1;
                tracing::info!(
                    "gate-resume: delivered {} to {context_id} without automatic continuation; the ask predates continuation epochs",
                    answer.request_id
                );
                continue;
            };
            let window = match prepare_while_running(&stop, kernel.gate_resume_window()).await {
                Ok(window) => window,
                Err(error) => {
                    woken.insert(answer.request_id.clone());
                    delivered_this_scan += 1;
                    tracing::error!(
                        "gate-resume: delivered {} but could not read continuation policy: {error}",
                        answer.request_id
                    );
                    continue;
                }
            };
            let window_ms = match i64::try_from(window.as_millis()) {
                Ok(window_ms) => window_ms,
                Err(_) => {
                    woken.insert(answer.request_id.clone());
                    delivered_this_scan += 1;
                    tracing::error!(
                        "gate-resume: delivered {} but continuation window is too large",
                        answer.request_id
                    );
                    continue;
                }
            };
            let automatic_resume_allowed = match kernel.kernel_db().lock()
                .automatic_resume_allowed(
                    context_id,
                    continuation_epoch,
                    kaijutsu_types::now_millis() as i64,
                    window_ms,
                )
            {
                Ok(allowed) => allowed,
                Err(error) => {
                    tracing::error!(
                        "gate-resume: delivered {} but could not check continuation epoch: {error}",
                        answer.request_id
                    );
                    false
                }
            };
            if !automatic_resume_allowed {
                woken.insert(answer.request_id.clone());
                delivered_this_scan += 1;
                tracing::info!(
                    "gate-resume: delivered {} to {context_id}; its continuation window is closed",
                    answer.request_id
                );
                continue;
            }

            // The durable seed delivered this answer. Turn admission cannot
            // undo that fact or authorize another copy on a later ledger event.
            woken.insert(answer.request_id.clone());
            delivered_this_scan += 1;
            if let Err(error) = kernel.request_turn(super::turn_request::TurnRequest {
                score: None,
                context_id, after_block_id: seed_block, content: seed,
                principal_id, continuation_epoch: Some(continuation_epoch),
            }) {
                tracing::warn!("gate-resume: {context_id} was not admitted: {error}");
                continue;
            }
            tracing::info!(
                "gate-resume: woke {context_id} for {:?} ask {}",
                answer.status,
                answer.request_id
            );
        }
    }
}


#[cfg(test)]
mod lifetime_tests {
    use super::*;

    fn test_pair(kernel: &Arc<Kernel>, context: ContextId, actor: PrincipalId, source: &str) -> (BlockId, BlockId) {
        let receipt = kernel.blocks().start_shell_operation(crate::shell_operations::ShellOperationStart {
            notify: false, issuing_epoch: None,
            context, principal: actor, actor, source, tool: "shell", input: serde_json::json!({"code": source}),
            kind: TypesToolKind::Shell, role: kaijutsu_types::Role::Model, excluded: false, status: Status::Running, ask: None,
        }).unwrap();
        (receipt.command_block_id, receipt.output_block_id)
    }

    /// An approved ask runs under the shell policy it was raised under: a
    /// hook ask on the read-only `shell` tool stays read-only when the
    /// worker runs it, so the reviewer's "allow" never grants writes the
    /// call could not make. Falsified by running every ask as `Agent`.
    #[tokio::test]
    async fn an_approved_read_only_shell_ask_runs_read_only() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{ask::create_ask, decide::{decide, DecideInput}, types::{NewAsk, Origin}};
        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let kernel = dispatcher.kernel();
        kernel.broker().set_kj_dispatcher(&dispatcher).await;
        let dir = tempfile::tempdir().unwrap();
        kernel.mount("/policy-probe", crate::vfs::LocalBackend::new(dir.path())).await;
        let source = "cd /policy-probe; export READ_ONLY_PROBE=kept; echo written > /policy-probe/file";
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&dispatcher, Some("read-only-ask"), None, actor);
        kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let db = kernel.kernel_db().clone();
        let request = create_ask(db.lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: Origin::Hook, instance: Some("builtin.shell_readonly".into()), tool: Some("shell_readonly".into()),
            hook_id: Some("asks-on-shell".into()),
            description: "a hook asked about a read-only call".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        record_test_model_admission_for(&db.lock(), &request, context, actor, Origin::Hook);
        decide(db.lock().conn_for_ledger(), &request, DecideInput { allow: true, ..Default::default() }).unwrap();
        let answer = db.lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
        let row = db.lock().get_approval(&request).unwrap().unwrap();
        assert_eq!(runs_read_only(row.origin, row.instance.as_deref(), row.tool.as_deref()), Ok(true));
        let ask = ExecutableAsk { source: source.into(), stdin: None, cwd: None, actor, reviewer, denial: "not denied".into() };
        let stop = tokio_util::sync::CancellationToken::new();
        act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
        assert!(!dir.path().join("file").exists(), "an approved read-only ask must not write");
        let cwd = kernel.kernel_db().lock().get_context_shell(context).unwrap().and_then(|row| row.cwd);
        assert_eq!(cwd, None, "an approved read-only ask must not move the context's cwd");
        assert!(!kernel.kernel_db().lock().get_context_env(context).unwrap().iter().any(|row| row.key == "READ_ONLY_PROBE"),
            "an approved read-only ask must not change the context's env");
        assert_eq!(runs_read_only(Origin::Hook, Some("builtin.shell"), Some("shell")), Ok(false));
        assert_eq!(runs_read_only(Origin::ShellGate, Some("builtin.shell"), Some("shell")), Ok(false));
        assert!(runs_read_only(Origin::Hook, Some("builtin.file"), Some("write")).is_err(), "an unknown tool with a source is refused");
        kernel.shutdown_runtime_worker().await.ok();
    }

    /// Store and allow an ask per `(origin, instance, tool)`, each with a source
    /// naming its row, then one for each of the kernel's own shells. Return the
    /// sources the approval worker ran, less the trusted ones.
    async fn untrusted_sources_run(rows: &[(approval_ledger::types::Origin, Option<&str>, Option<&str>)]) -> Vec<String> {
        use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
        use approval_ledger::{ask::create_ask, decide::{decide, DecideInput}, types::{NewAsk, Origin}};
        let trusted = [
            (Origin::Hook, Some("builtin.shell"), Some("shell")),
            (Origin::Hook, Some("builtin.shell_readonly"), Some("shell_readonly")),
            (Origin::ShellGate, Some("builtin.shell"), Some("shell")),
        ];
        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let kernel = dispatcher.kernel();
        kernel.broker().set_kj_dispatcher(&dispatcher).await;
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&dispatcher, Some("ask-provenance"), None, actor);
        kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let named = |(origin, instance, tool): &(Origin, Option<&str>, Option<&str>)| format!("echo '{origin:?} {instance:?} {tool:?}'");
        let allow = |db: &crate::KernelDb, row: &(Origin, Option<&str>, Option<&str>)| {
            let (origin, instance, tool) = *row;
            let request = create_ask(db.conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin, instance: instance.map(str::to_owned), tool: tool.map(str::to_owned),
                hook_id: None, description: "stored ask".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some(named(row)), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            record_test_model_admission_for(db, &request, context, actor, origin);
            decide(db.conn_for_ledger(), &request, DecideInput { allow: true, ..Default::default() }).unwrap();
            request
        };
        let created = |request: &str| kernel.kernel_db().lock().get_approval(request).unwrap().unwrap().created_at;
        kernel.start_approval_delivery().unwrap();
        let untrusted: Vec<String> = {
            let db = kernel.kernel_db().lock();
            rows.iter().map(|row| allow(&db, row)).collect()
        };
        // A row the worker skips leaves nothing to wait for. The worker visits
        // answers oldest first, one at a time, so once it has run a trusted ask
        // newer than every untrusted row it has visited them all. Each trusted
        // ask is stored after the one before it has run.
        let mut last = String::new();
        for row in &trusted {
            let request = allow(&kernel.kernel_db().lock(), row);
            crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                while !kernel.shell_operations().get_by_ask(&request, context).unwrap()
                    .is_some_and(|operation| operation.completed_at.is_some()) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }).await.unwrap_or_else(|_| panic!("the kernel's own shell did not run its approved ask: {row:?}"));
            last = request;
        }
        assert!(untrusted.iter().all(|request| created(request) < created(&last)),
            "fixture order: the last trusted ask must be newer than every untrusted row");
        assert!(untrusted.iter().all(|request| kernel.kernel_db().lock().ask_redeemed(request).unwrap()),
            "a refused answer must be spent, so it cannot hold a later call");
        kernel.shutdown_runtime_worker().await.unwrap();
        let mut ran = Vec::new();
        for operation in kernel.shell_operations().list_for_context(context).unwrap() {
            if trusted.iter().any(|row| named(row) == operation.source) {
                assert_eq!(operation.envelope.unwrap().exit_code, Some(0), "{}", operation.source);
            } else {
                ran.push(operation.source);
            }
        }
        ran.sort();
        ran
    }

    /// A stored source runs only for an ask whose instance and tool together
    /// name one of the kernel's own shells. A bare tool name proves nothing.
    #[tokio::test]
    async fn an_approved_source_runs_only_for_the_kernels_own_shells() {
        use approval_ledger::types::Origin;
        let ran = untrusted_sources_run(&[
            (Origin::Hook, None, None),
            (Origin::Hook, None, Some("shell")),
            (Origin::Hook, None, Some("shell_readonly")),
            (Origin::Hook, Some("svc"), Some("shell")),
            (Origin::Hook, Some("svc"), Some("shell_readonly")),
            (Origin::Hook, Some("builtin.shell"), Some("shell_readonly")),
            (Origin::Hook, Some("builtin.shell_readonly"), Some("shell")),
            (Origin::ShellGate, Some("svc"), Some("shell")),
            (Origin::ShellGate, Some("builtin.shell_readonly"), Some("shell")),
        ]).await;
        assert!(ran.is_empty(), "ran in the kernel's shell without its identity: {ran:#?}");
    }

    /// The shell gate records its own instance and tool, so a shell-gate ask
    /// missing either was not written by it.
    #[tokio::test]
    async fn a_shell_gate_source_without_its_identity_does_not_run() {
        use approval_ledger::types::Origin;
        let ran = untrusted_sources_run(&[
            (Origin::ShellGate, None, None),
            (Origin::ShellGate, None, Some("shell")),
            (Origin::ShellGate, Some("builtin.shell"), None),
        ]).await;
        assert!(ran.is_empty(), "ran in the kernel's shell without its identity: {ran:#?}");
    }

    /// Run `source` as an allowed shell-gate ask in ann's root console, as
    /// ann, and return what the driver did. `/approved-kj` is mounted on
    /// `dir`.
    async fn run_allowed_as_amy(
        dispatcher: &Arc<crate::kj::KjDispatcher>, dir: &std::path::Path, source: &str,
    ) -> ExecAction {
        use approval_ledger::{ask::create_ask, decide::{decide, DecideInput}, types::{NewAsk, Origin}};
        let kernel = dispatcher.kernel();
        kernel.mount("/approved-kj", crate::vfs::LocalBackend::new(dir)).await;
        let context = crate::kj::test_helpers::register_root_context(dispatcher);
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let reviewer = PrincipalId::new();
        let _ = kernel.blocks().create_document(context, crate::DocKind::Conversation, None);
        let db = kernel.kernel_db().clone();
        let request = create_ask(db.lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: ann.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: ann.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()),
            hook_id: None, description: "an act that always asks".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        record_test_model_admission(&db.lock(), &request, context, ann);
        decide(db.lock().conn_for_ledger(), &request, DecideInput { allow: true, ..Default::default() }).unwrap();
        let answer = db.lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
        let ask = ExecutableAsk {
            source: source.into(), stdin: None, cwd: None, actor: ann, reviewer, denial: "not denied".into(),
        };
        let stop = tokio_util::sync::CancellationToken::new();
        act_on_executable_answer(kernel, context, ann, &answer, &ask, "reviewer", &stop).await
    }

    /// An approval confirms the `kj` statements the reviewer saw, not every
    /// `kj` the source reaches. A retirement in a file the approved source
    /// runs with `source` latches and retires nothing. Falsified by
    /// confirming every `kj` in the approved shell.
    #[tokio::test]
    async fn an_approval_does_not_confirm_a_kj_the_plan_did_not_contain() {
        let dispatcher = Arc::new(crate::kj::test_helpers::test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        dispatcher.kernel().broker().set_kj_dispatcher(&dispatcher).await;
        let victim = PrincipalId::new();
        dispatcher.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            principal_id: victim, name: "victim".into(), created_at: 0, retired_at: None, handoff_ctx: None,
            root: false, root_ctx: None, rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
        }).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("retire.kai"), "kj character retire victim\n").unwrap();
        run_allowed_as_amy(&dispatcher, dir.path(), "source /approved-kj/retire.kai").await;
        let sheet = dispatcher.kernel_db().lock().get_character(victim).unwrap().unwrap();
        assert!(sheet.retired_at.is_none(), "a kj the plan did not contain runs unconfirmed and latches");
        dispatcher.kernel().shutdown_runtime_worker().await.ok();
    }

    /// Each `kj` statement the approved plan contains runs confirmed: two
    /// planned archives, neither with `--confirm`, both archive. Falsified
    /// by confirming only the first planned statement.
    #[tokio::test]
    async fn an_approval_confirms_every_planned_kj_statement() {
        let dispatcher = Arc::new(crate::kj::test_helpers::test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        dispatcher.kernel().broker().set_kj_dispatcher(&dispatcher).await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let first = crate::kj::test_helpers::register_rooted_context(&dispatcher, Some("first-lane"), ann);
        let second = crate::kj::test_helpers::register_rooted_context(&dispatcher, Some("second-lane"), ann);
        let dir = tempfile::tempdir().unwrap();
        let source = format!("kj context archive {}\nkj context archive {}", first.to_hex(), second.to_hex());
        run_allowed_as_amy(&dispatcher, dir.path(), &source).await;
        let archived = |ctx: ContextId| dispatcher.kernel_db().lock().get_context(ctx).unwrap().unwrap().is_archived();
        assert!(archived(first) && archived(second), "both planned archives run confirmed");
        dispatcher.kernel().shutdown_runtime_worker().await.ok();
    }

    #[tokio::test]
    async fn claimed_completion_retains_delivery_without_replaying_source() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{ask::{create_ask, redeemed_at}, decide::{decide, DecideInput}, types::{NewAsk, Origin}};
        use super::super::completion_notice::{self, Source};
        for mode in ["live-retry", "live-message-retry", "restart-before-pair"] {
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            let kernel = dispatcher.kernel();
            if mode.starts_with("live-") {
                dispatcher.set_self_arc();
                kernel.broker().set_kj_dispatcher(&dispatcher).await;
            }
            let dir = tempfile::tempdir().unwrap();
            kernel.mount("/notice-probe", crate::vfs::LocalBackend::new(dir.path())).await;
            let source = "echo once >> /notice-probe/count; cat /notice-probe/count";
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let context = register_context(&dispatcher, Some("claimed-notice"), None, actor);
            kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let db = kernel.kernel_db().clone();
            let request = create_ask(db.lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()), hook_id: None,
                description: "durable completion".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            record_test_model_admission(&db.lock(), &request, context, actor);
            decide(db.lock().conn_for_ledger(), &request, DecideInput { allow: true, ..Default::default() }).unwrap();
            let answer = db.lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
            let ask = ExecutableAsk { source: source.into(), stdin: None, cwd: None, actor, reviewer, denial: "not denied".into() };
            let key = Source::Approval(request.clone());
            let stop = tokio_util::sync::CancellationToken::new();
            db.lock().conn_for_ledger().execute_batch("CREATE TRIGGER reject_notice_owner BEFORE INSERT ON execution_notifications
                BEGIN SELECT RAISE(ABORT, 'injected notification reservation fault'); END;").unwrap();
            assert!(matches!(act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await, ExecAction::Deferred));
            assert!(redeemed_at(db.lock().conn_for_ledger(), &request).unwrap().is_none(), "reservation failure must roll back the execution claim");
            assert!(completion_notice::read(&db.lock(), &key).unwrap().is_none());
            assert!(!dir.path().join("count").exists());
            db.lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_notice_owner").unwrap();
            if mode == "live-message-retry" {
                db.lock().conn_for_ledger().execute_batch(
                    "CREATE TABLE notification_fault_probe(attempts INTEGER); INSERT INTO notification_fault_probe VALUES(0);
                     CREATE TRIGGER reject_notice_message BEFORE UPDATE OF message ON execution_notifications
                     BEGIN UPDATE notification_fault_probe SET attempts=attempts+1;
                     SELECT RAISE(FAIL, 'injected notification message fault'); END;"
                ).unwrap();
                let owner = Arc::downgrade(kernel);
                let sub = kernel.ledger_flows().subscribe("ledger.changed");
                kernel.spawn_runtime_task(move |stop| run_delivery(owner, sub, Default::default(), stop)).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    loop {
                        let attempts: i64 = db.lock().conn_for_ledger().query_row("SELECT attempts FROM notification_fault_probe", [], |row| row.get(0)).unwrap();
                        if attempts > 0 { break; }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.expect("driver reached the injected message fault");
                assert!(completion_notice::read(&db.lock(), &key).unwrap().unwrap().message.is_none());
                assert!(redeemed_at(db.lock().conn_for_ledger(), &request).unwrap().is_some());
                db.lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_notice_message").unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while completion_notice::read(&db.lock(), &key).unwrap().unwrap().block.is_none() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.expect("driver retries the retained message without another event");
                assert_eq!(std::fs::read_to_string(dir.path().join("count")).unwrap(), "once\n");
                kernel.shutdown_runtime_worker().await.unwrap();
                continue;
            }
            let action = act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
            assert!(redeemed_at(db.lock().conn_for_ledger(), &request).unwrap().is_some());
            assert!(completion_notice::read(&db.lock(), &key).unwrap().unwrap().message.is_none());
            if mode == "live-retry" {
                let ExecAction::Tell(message) = action else { panic!("completed action must retain a model notice") };
                completion_notice::prepare(&db.lock(), &key, &message).unwrap();
                kernel.blocks().arm_accept_fault(1);
                assert!(completion_notice::deliver(kernel, &key, &stop).await.is_err());
                assert!(completion_notice::read(&db.lock(), &key).unwrap().unwrap().block.is_none());
                kernel.start_approval_delivery().unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while completion_notice::read(&db.lock(), &key).unwrap().unwrap().block.is_none() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.expect("periodic delivery does not need another ledger event");
                assert_eq!(std::fs::read_to_string(dir.path().join("count")).unwrap(), "once\n");
                assert!(matches!(act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await, ExecAction::Settled));
                let notice = completion_notice::read(&db.lock(), &key).unwrap().unwrap();
                let blocks = kernel.blocks().block_snapshots(context).unwrap();
                assert_eq!(blocks.iter().filter(|b| Some(&b.content) == notice.message.as_ref()).count(), 1);
                let shown = dispatcher.dispatch(&["ledger".into(), "show".into(), "--verbose".into(), request.clone()],
                    &crate::kj::test_helpers::performer_caller(&dispatcher, context)).await;
                assert!(shown.message().contains("completion: delivered"), "{}", shown.message());
                let crate::kj::KjResult::Ok { data: Some(data), .. } = shown else { panic!("completion disposition must be inspectable") };
                assert_eq!(data["status"], "allowed");
                assert_eq!(data["completion_notification"]["block_id"], notice.block.unwrap().to_key());
                kernel.shutdown_runtime_worker().await.unwrap();
            } else {
                assert!(matches!(action, ExecAction::Tell(_)));
                assert!(kernel.shell_operations().get_by_ask(&request, context).unwrap().is_none());
                let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
                let blocks = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
                let recovered = Arc::new(Kernel::new("notice-recovered", dir.path(), blocks, db.clone()).await);
                completion_notice::deliver(&recovered, &key, &stop).await.unwrap();
                let notice = completion_notice::read(&db.lock(), &key).unwrap().unwrap();
                assert!(notice.message.as_deref().unwrap().contains("outcome is unavailable"));
                assert!(notice.block.is_some());
                assert!(!notice.resume_allowed);
                assert!(!dir.path().join("count").exists(), "recovery cannot use the spent claim to run source");
            }
        }
    }

    #[tokio::test]
    async fn restart_retires_unpublished_asks_without_overwriting_answers() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{decide::{decide, DecideInput}, types::{NewAsk, Origin}};
        for mode in ["pending", "allowed", "denied", "linked", "released", "model-error", "model-wrong-actor", "model-wrong-context", "model-wrong-pair"] {
            let dispatcher = test_dispatcher_persistent().await;
            let kernel = dispatcher.kernel();
            let actor = PrincipalId::new();
            let context = register_context(&dispatcher, Some("orphaned-publication"), None, actor);
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let db = kernel.kernel_db().clone();
            let request = db.lock().create_approval_ask(&NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: PrincipalId::new().as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: "lost publisher".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some("never execute this orphan".into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }, true).unwrap();
            if mode != "pending" {
                decide(db.lock().conn_for_ledger(), &request, DecideInput { allow: mode != "denied", ..Default::default() }).unwrap();
            }
            let pair = if matches!(mode, "linked" | "released") {
                let (command, output) = test_pair(kernel, context, actor, "never execute this orphan");
                db.lock().link_ask_blocks(&request, &command, &output, crate::PairOwner::Session).unwrap();
                if mode == "released" { db.lock().in_transaction(|db| db.release_approval_pair(&request)).unwrap(); }
                Some((command, output))
            } else { None };
            if mode.starts_with("model-") {
                let invalid = mode != "model-error";
                let command_actor = if mode == "model-wrong-actor" { PrincipalId::new() } else { actor };
                let command_context = if mode == "model-wrong-context" {
                    let other = ContextId::new();
                    kernel.blocks().create_document(other, crate::DocKind::Conversation, None).unwrap();
                    other
                } else { context };
                if mode == "model-wrong-pair" {
                    let (command, output) = test_pair(kernel, context, actor, "never execute this orphan");
                    db.lock().link_ask_blocks(&request, &command, &output, crate::PairOwner::Session).unwrap();
                }
                let command = kernel.blocks().insert_tool_call_as(command_context, None, None, "shell",
                    serde_json::json!({"command": "never execute this orphan"}), None, Some(command_actor), None, None).unwrap();
                let output = kernel.blocks().insert_tool_result(command_context, &command, Some(&command), "", false, None, None).unwrap();
                let settled = kernel.blocks().settle_tool_result_as(command_context, &command, &output, "publisher stopped", Default::default(),
                    Status::Error, true, PrincipalId::system(), None, Some(&request));
                assert_eq!(settled.is_err(), invalid, "a different pair or performer cannot retire this invocation: {settled:?}");
                assert_eq!(db.lock().approval_pair_abandoned_reason(&request).unwrap().is_some(), !invalid);
                assert_eq!(approval_ledger::ask::redeemed_at(db.lock().conn_for_ledger(), &request).unwrap().is_some(), !invalid);
            }
            let principal = kernel.blocks().principal_id();
            let workspace = db.lock().get_or_create_default_workspace(principal).unwrap();
            let blocks = crate::block_store::shared_block_store_with_db(db.clone(), workspace, principal);
            let dir = tempfile::tempdir().unwrap();
            let recovered = Kernel::new("retire-orphaned-publication", dir.path(), blocks, db.clone()).await;
            assert_eq!(recover_unpublished_pairs(&recovered).unwrap(), 0, "retirement is idempotent and leaves released asks alone");
            assert_eq!(db.lock().approval_pair_abandoned_reason(&request).unwrap().is_some(), mode != "released");
            let row = db.lock().get_approval(&request).unwrap().unwrap();
            if mode == "pending" {
                assert_eq!(row.status, crate::ApprovalStatus::Abandoned);
            } else {
                assert_eq!(row.status, if mode == "denied" { crate::ApprovalStatus::Denied } else { crate::ApprovalStatus::Allowed });
                assert_eq!(approval_ledger::ask::redeemed_at(db.lock().conn_for_ledger(), &request).unwrap().is_some(), mode != "released");
            }
            if let Some((_, output)) = pair {
                if mode == "linked" {
                    assert_eq!(recovered.blocks().get_block_snapshot(context, &output).unwrap().unwrap().status, Status::Error);
                }
            } else if !mode.starts_with("model-") {
                assert!(recovered.blocks().block_snapshots(context).unwrap_or_default().is_empty(), "recovery must not manufacture execution");
            }
        }
    }

    #[tokio::test]
    async fn paired_approval_waits_for_original_result_publication() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        for mode in ["waiting", "link-fault", "release-fault", "stopped", "abandon-fault"] {
            let fail_link = matches!(mode, "link-fault" | "release-fault" | "abandon-fault");
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            dispatcher.set_self_arc();
            let kernel = dispatcher.kernel();
            kernel.broker().set_kj_dispatcher(&dispatcher).await;
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let context = register_context(&dispatcher, Some("pair-handoff"), None, actor);
            kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let source = "echo approved-once";
            let request = kernel.kernel_db().lock().create_approval_ask(&NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()), hook_id: None,
                description: "wait for the original pair".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }, true).unwrap();
            record_test_model_admission(&kernel.kernel_db().lock(), &request, context, actor);
            {
                let db = kernel.kernel_db().lock();
                decide(db.conn_for_ledger(), &request, DecideInput {
                    allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                    ..Default::default()
                }).unwrap();
            }
            let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
            let ask = ExecutableAsk { source: source.into(), stdin: None, cwd: None, actor, reviewer, denial: "not denied".into() };
            let stop = tokio_util::sync::CancellationToken::new();
            assert!(matches!(act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await, ExecAction::Deferred),
                "an early answer cannot take execution from a caller still publishing its pair");
            assert!(approval_ledger::ask::redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_none());
            assert!(kernel.blocks().block_snapshots(context).unwrap().is_empty());
            let sub = kernel.ledger_flows().subscribe("ledger.changed");
            let mut delivery = Box::pin(run_delivery(Arc::downgrade(kernel), sub, Default::default(), stop.clone()));
            crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
            assert!(futures::poll!(&mut delivery).is_pending());
            assert!(approval_ledger::ask::redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_none());
            let (command, output) = test_pair(kernel, context, actor, source);
            if fail_link {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(if mode == "abandon-fault" {
                    "CREATE TRIGGER fail_handoff BEFORE UPDATE OF abandoned_reason ON approval_pair_handoffs BEGIN SELECT RAISE(FAIL, 'handoff fault'); END;"
                } else if mode == "release-fault" {
                    "CREATE TRIGGER fail_handoff BEFORE UPDATE OF released ON approval_pair_handoffs BEGIN SELECT RAISE(FAIL, 'handoff fault'); END;"
                } else {
                    "CREATE TRIGGER fail_handoff BEFORE UPDATE OF command_block_id ON approvals BEGIN SELECT RAISE(FAIL, 'handoff fault'); END;"
                }).unwrap();
            }
            let mut waiting = super::super::command_outcome::CommandOutcome::new(super::super::command_outcome::CommandExecution::NotRun, 0);
            waiting.hook = Some(super::super::command_outcome::CommandHookEffect::Refused {
                reason: "waiting for review".into(), waiting: true, ask_id: Some(request.clone()), refusal: None,
                interrupted: false,
            });
            if matches!(mode, "stopped" | "abandon-fault") { waiting.settlement_error = Some("caller stopped before handing off execution".into()); }
            let result = super::super::command::settle_outcome(kernel, context, &command, &output, &waiting, Some(crate::PairOwner::Session));
            if fail_link {
                assert!(result.unwrap_err().contains("handoff fault"));
                assert!(matches!(act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await, ExecAction::Deferred));
                assert!(approval_ledger::ask::redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_none());
                if mode == "abandon-fault" {
                    let db = kernel.kernel_db().clone();
                    assert!(db.lock().approval_pair_abandoned_reason(&request).unwrap().is_none());
                    db.lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_handoff").unwrap();
                    let principal = kernel.blocks().principal_id();
                    let workspace = db.lock().get_or_create_default_workspace(principal).unwrap();
                    let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, principal);
                    restored.load_one_from_db(context).unwrap();
                    assert_eq!(restored.get_block_snapshot(context, &output).unwrap().unwrap().status, Status::Running);
                    let dir = tempfile::tempdir().unwrap();
                    let recovered = Kernel::new("recover-retirement", dir.path(), restored, db.clone()).await;
                    assert!(db.lock().approval_pair_abandoned_reason(&request).unwrap().is_some());
                    assert!(approval_ledger::ask::redeemed_at(db.lock().conn_for_ledger(), &request).unwrap().is_some());
                    assert_eq!(recovered.blocks().get_block_snapshot(context, &output).unwrap().unwrap().status, Status::Error);
                }
            } else if mode == "stopped" {
                result.unwrap();
                assert!(matches!(act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await, ExecAction::Deferred),
                    "a terminal caller failure must not release approved source");
                assert!(kernel.kernel_db().lock().approval_pair_expected(&request).unwrap());
                assert!(!kernel.kernel_db().lock().approval_pair_ready(&request).unwrap());
                assert!(approval_ledger::ask::redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_some());
                assert_eq!(kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap().status, Status::Error);
            } else {
                result.unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    tokio::select! {
                        _ = &mut delivery => panic!("delivery stopped before the accepted pair settled"),
                        _ = async {
                            loop {
                                if kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap().status == Status::Done { break; }
                                tokio::task::yield_now().await;
                            }
                        } => {}
                    }
                }).await.expect("publication itself must wake the deferred answer");
                assert!(matches!(act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await, ExecAction::Settled));
                let result = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
                assert_eq!(result.content, "approved-once\n");
                assert_eq!(result.status, Status::Done);
                assert_eq!(kernel.blocks().block_snapshots(context).unwrap().len(), 2);
            }
            stop.cancel();
            delivery.await;
        }
    }

    #[tokio::test]
    async fn approval_claim_rechecks_a_pair_linked_after_the_delivery_scan() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{ask::create_ask, decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        for changed_performer in [false, true] {
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            dispatcher.set_self_arc();
            let kernel = dispatcher.kernel();
            kernel.broker().set_kj_dispatcher(&dispatcher).await;
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let context = register_context(&dispatcher, Some("late-pair-link"), None, actor);
            // A context's character never changes, so the "changed performer"
            // case is a context performed by someone other than the ask's actor.
            let performer = if changed_performer { PrincipalId::new() } else { actor };
            kernel.kernel_db().lock().assign_test_review(context, Some(performer), Some(reviewer)).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let source = "echo approved-once";
            let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()), hook_id: None,
                description: "answer before original linkage".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            record_test_model_admission(&kernel.kernel_db().lock(), &request, context, actor);
            decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
                allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap();
            let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
            let scanned = ExecutableAsk { source: source.into(), stdin: None, cwd: None,
                actor, reviewer, denial: "not denied".into() };
            let (command, output) = test_pair(kernel, context, actor, source);
            let owner = if changed_performer { crate::PairOwner::Turn } else { crate::PairOwner::Session };
            kernel.kernel_db().lock().link_ask_blocks(&request, &command, &output, owner).unwrap();
            let action = act_on_executable_answer(kernel, context, actor, &answer, &scanned, "reviewer", &tokio_util::sync::CancellationToken::new()).await;
            assert!(if changed_performer { matches!(action, ExecAction::Tell(_)) } else { matches!(action, ExecAction::Settled) },
                "a fresh link determines session delivery or performer rejection");
            let blocks = kernel.blocks().block_snapshots(context).unwrap();
            assert_eq!(blocks.len(), 2, "the original pair must remain the only pair");
            let result = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
            if changed_performer {
                assert_eq!(result.status, Status::Error);
                assert!(result.stderr.as_deref().unwrap().contains("performer changed"));
                assert!(!result.content.contains("approved-once"), "a stale scan cannot bypass performer validation");
            } else {
                assert_eq!(result.status, Status::Done);
                assert_eq!(result.content, "approved-once\n");
            }
        }
    }

    #[tokio::test]
    async fn unlinked_approved_execution_retains_its_pair_and_outcome() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{ask::create_ask, decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        for fault in ["none", "setup", "projection"] {
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            dispatcher.set_self_arc();
            let kernel = dispatcher.kernel();
            kernel.broker().set_kj_dispatcher(&dispatcher).await;
            let execution_dir = tempfile::tempdir().unwrap();
            kernel.mount("/approved-probe", crate::vfs::LocalBackend::new(execution_dir.path())).await;
            let source = "echo approved-once >> /approved-probe/count; cat /approved-probe/count";
            let requester = PrincipalId::new();
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let context = register_context(&dispatcher, Some("unlinked-approval"), None, requester);
            kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: requester.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()), hook_id: None,
                description: "execute once with a durable result".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            record_test_model_admission(&kernel.kernel_db().lock(), &request, context, actor);
            decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
                allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap();
            let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
            let ask = ExecutableAsk { source: source.into(), stdin: None, cwd: None,
                actor, reviewer, denial: "not denied".into() };
            if fault == "setup" {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(
                    "CREATE TRIGGER reject_approved_receipt BEFORE INSERT ON shell_operations
                     BEGIN SELECT RAISE(FAIL, 'injected receipt fault'); END;"
                ).unwrap();
            }
            if fault == "projection" {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(
                    "CREATE TRIGGER reject_approved_projection BEFORE DELETE ON shell_operation_projections
                     BEGIN SELECT RAISE(FAIL, 'injected projection fault'); END;"
                ).unwrap();
            }
            let stop = tokio_util::sync::CancellationToken::new();
            let action = act_on_executable_answer(kernel, context, requester, &answer, &ask, "reviewer", &stop).await;
            let operation = kernel.shell_operations().get_by_ask(&request, context).unwrap();
            if fault == "setup" {
                assert!(matches!(action, ExecAction::Tell(ref seed) if seed.contains("nothing ran") && seed.contains("injected receipt fault")),
                    "failed setup must report that the spent approval ran nothing");
                assert!(operation.is_none());
                let db = kernel.blocks().db().unwrap().clone();
                let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
                let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
                restored.load_from_db().unwrap();
                assert!(restored.block_snapshots(context).unwrap().is_empty(), "failed setup must leave no partial pair");
                let row = kernel.kernel_db().lock().get_approval(&request).unwrap().unwrap();
                assert!(row.command_block_id.is_none() && row.output_block_id.is_none());
            } else {
                let operation = operation.expect("approved execution must have a recovery receipt");
                let receipt = operation.receipt;
                let rows = kernel
                    .kernel_db()
                    .lock()
                    .read_block_rows(context)
                    .expect("persisted block rows");
                let inserted: Vec<_> = rows
                    .live
                    .into_iter()
                    .filter(|block| block.id == receipt.command_block_id || block.id == receipt.output_block_id)
                    .collect();
                assert_eq!(inserted.len(), 2);
                for block in inserted {
                    assert_ne!(block.status, Status::Waiting, "a claimed command is no longer waiting for approval");
                }
                assert!(operation.completed_at.is_some());
                let outcome = kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap();
                assert_eq!(outcome.envelope().stdout, "approved-once\n");
                let recovered_dir = tempfile::tempdir().unwrap();
                let recovered = if fault == "projection" {
                    assert!(matches!(action, ExecAction::Tell(ref seed) if seed.contains("settlement failed") && seed.contains("injected projection fault")));
                    assert_eq!(kernel.shell_operations().pending_projections().unwrap().len(), 1);
                    let db = kernel.kernel_db().clone();
                    db.lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_approved_projection").unwrap();
                    let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
                    let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
                    let recovered = Kernel::new("approved-recovery", recovered_dir.path(), restored, db).await;
                    assert!(recovered.shell_operations().pending_projections().unwrap().is_empty());
                    assert_eq!(recovered.shell_operations().list_for_context(context).unwrap().len(), 1);
                    Some(recovered)
                } else {
                    assert!(matches!(action, ExecAction::Tell(ref seed) if seed.contains("approved and ran: ") && seed.contains("exit 0 in ")));
                    None
                };
                let settled = recovered.as_ref().unwrap_or(kernel.as_ref());
                let command = settled.blocks().get_block_snapshot(context, &receipt.command_block_id).unwrap().unwrap();
                let output = settled.blocks().get_block_snapshot(context, &receipt.output_block_id).unwrap().unwrap();
                assert_eq!(command.id.principal_id, actor);
                assert_eq!(command.role, kaijutsu_types::Role::Model);
                assert_eq!(output.id.principal_id, PrincipalId::system());
                assert_eq!(output.content, "approved-once\n");
                assert_eq!(output.status, Status::Done);
                let db = kernel.kernel_db().lock();
                let row = db.get_approval(&request).unwrap().unwrap();
                assert_eq!(row.command_block_id, Some(receipt.command_block_id.to_key()));
                assert_eq!(row.output_block_id, Some(receipt.output_block_id.to_key()));
                assert_eq!(row.pair_owner, Some(crate::PairOwner::Turn));
                let receipt_requester: Vec<u8> = db.conn_for_ledger().query_row(
                    "SELECT principal_id FROM shell_operations WHERE operation_id=?1", [&receipt.operation_id], |r| r.get(0)).unwrap();
                assert_eq!(receipt_requester, requester.as_bytes());
            }
            assert!(approval_ledger::ask::redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_some());
            assert!(matches!(act_on_executable_answer(kernel, context, requester, &answer, &ask, "reviewer", &stop).await,
                ExecAction::Settled), "a spent approval never authorizes another execution");
            let marker = execution_dir.path().join("count");
            if fault == "setup" { assert!(!marker.exists(), "setup failure must not execute source"); }
            else { assert_eq!(std::fs::read_to_string(marker).unwrap(), "approved-once\n", "recovery and redelivery must not execute source again"); }
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_refusal_settlement_keeps_the_answer_available() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{ask::create_ask, decide::{cancel, decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        for (owner, cancelled) in [crate::PairOwner::Turn, crate::PairOwner::Session].into_iter()
            .flat_map(|owner| [false, true].map(|cancelled| (owner, cancelled))) {
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            let kernel = dispatcher.kernel();
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let context = register_context(&dispatcher, Some("denial-write"), None, actor);
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let (command, output) = test_pair(kernel, context, actor, "echo must-not-run");
            for block in [&command, &output] { kernel.blocks().set_status(context, block, Status::Waiting).unwrap(); }
            let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: "run captured source".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some("echo must-not-run".into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            kernel.kernel_db().lock().link_ask_blocks(&request, &command, &output, owner).unwrap();
            if cancelled { cancel(kernel.kernel_db().lock().conn_for_ledger(), &request, actor.as_bytes()).unwrap(); }
            else { decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
                allow: false, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap(); }
            let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
            let ask = ExecutableAsk { source: "echo must-not-run".into(), stdin: None, cwd: None, actor, reviewer,
                denial: "denied; nothing ran".into() };
            kernel.blocks().arm_accept_fault(1);
            let stop = tokio_util::sync::CancellationToken::new();
            let action = act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
            assert!(matches!(action, ExecAction::Deferred), "failed settlement must retain delivery ownership");
            assert!(kernel.kernel_db().lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == request));
            let retried = act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
            assert!(matches!(retried, ExecAction::Tell(_) | ExecAction::Settled));
            for block in [&command, &output] { assert_eq!(kernel.blocks().get_block_snapshot(context, block).unwrap().unwrap().status, Status::Error); }
            let output = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
            assert!(output.is_error);
            assert_eq!(output.stderr.as_deref(), Some("command was not run\ndenied; nothing ran"));
            assert_eq!(kernel.kernel_db().lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == request),
                owner == crate::PairOwner::Turn, "a model denial still needs its durable notification");
        }
    }

    /// A denied ask whose pair a session owns, waiting: the ask, its pair,
    /// the undelivered answer and the ask as the worker reads it.
    fn denied_session_pair(
        dispatcher: &Arc<crate::kj::KjDispatcher>, label: &str,
    ) -> (ContextId, PrincipalId, String, BlockId, crate::UndeliveredAnswer, ExecutableAsk) {
        use crate::kj::test_helpers::register_context;
        use approval_ledger::{ask::create_ask, decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        let kernel = dispatcher.kernel();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(dispatcher, Some(label), None, actor);
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let (command, output) = test_pair(kernel, context, actor, "echo must-not-run");
        for block in [&command, &output] { kernel.blocks().set_status(context, block, Status::Waiting).unwrap(); }
        let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
            description: "run captured source".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some("echo must-not-run".into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        kernel.kernel_db().lock().link_ask_blocks(&request, &command, &output, crate::PairOwner::Session).unwrap();
        decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
            allow: false, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
            ..Default::default()
        }).unwrap();
        let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
        let ask = ExecutableAsk { source: "echo must-not-run".into(), stdin: None, cwd: None, actor, reviewer,
            denial: "denied; nothing ran".into() };
        (context, actor, request, output, answer, ask)
    }

    /// A denial settles its pair and spends its answer in one acceptance: a
    /// redemption that fails leaves the pair's operation incomplete and the
    /// answer retained, so no reader sees the pair settled with its answer
    /// undelivered. (A failed acceptance poisons its document until a
    /// restart, so the blocks are not read after the fault.)
    ///
    /// Falsified by redeeming after the settlement: the operation completes
    /// before the redemption fails.
    #[tokio::test]
    async fn a_denial_settles_its_pair_and_spends_its_answer_together() {
        use approval_ledger::ask::redeemed_at;
        let dispatcher = Arc::new(crate::kj::test_helpers::test_dispatcher_persistent().await);
        let kernel = dispatcher.kernel();
        let (context, actor, request, output, answer, ask) = denied_session_pair(&dispatcher, "denial-together");
        let stop = tokio_util::sync::CancellationToken::new();
        kernel.kernel_db().lock().conn_for_ledger().execute_batch("CREATE TRIGGER reject_redemption BEFORE INSERT ON approval_redemptions
            BEGIN SELECT RAISE(FAIL, 'injected redemption fault'); END;").unwrap();
        let first = act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
        assert!(matches!(first, ExecAction::Deferred), "the failed redemption retains the answer");
        assert!(redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_none());
        let operation = kernel.shell_operations().get_by_output(&output, context).unwrap().unwrap();
        assert!(operation.completed_at.is_none(), "the operation did not complete without its answer spent");
    }

    /// The state a settlement that committed without its redemption would
    /// leave, a pair settled by this denial with its answer unspent, is
    /// settled and spent by the next scan.
    ///
    /// Falsified by a settlement that refuses an already settled pair, which
    /// would defer the answer forever.
    #[tokio::test]
    async fn a_pair_settled_by_its_denial_with_the_answer_unspent_converges() {
        use approval_ledger::ask::redeemed_at;
        let dispatcher = Arc::new(crate::kj::test_helpers::test_dispatcher_persistent().await);
        let kernel = dispatcher.kernel();
        let (context, actor, request, output, answer, ask) = denied_session_pair(&dispatcher, "denial-converges");
        let stop = tokio_util::sync::CancellationToken::new();
        let status = || kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap().status;
        let receipt = kernel.shell_operations().get_by_output(&output, context).unwrap().unwrap().receipt;
        settle_operation_error(kernel, &receipt, ask.denial.clone(), None).unwrap();
        assert_eq!(status(), Status::Error);
        assert!(redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_none());
        let converged = act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
        assert!(matches!(converged, ExecAction::Settled), "a settled pair with an unspent answer converges");
        assert!(redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_some());
        assert_eq!(status(), Status::Error);
    }

    #[tokio::test]
    async fn refusal_notification_and_redemption_roll_back_and_retry_together() {
        use approval_ledger::{ask::{create_ask, redeemed_at}, decide::{cancel, decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        for cancelled in [false, true] {
            let kernel = Kernel::new_ephemeral("refusal-notification").await;
            let context = ContextId::new();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: "refused command".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: None, exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            {
                let db = kernel.kernel_db().lock();
                if cancelled { cancel(db.conn_for_ledger(), &request, actor.as_bytes()).unwrap(); }
                else { decide(db.conn_for_ledger(), &request, DecideInput {
                    allow: false, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                    ..Default::default()
                }).unwrap(); }
                db.conn_for_ledger().execute_batch("CREATE TRIGGER reject_redemption BEFORE INSERT ON approval_redemptions
                    BEGIN SELECT RAISE(FAIL, 'injected redemption fault'); END;").unwrap();
            }
            let error = kernel.blocks().insert_refusal_seed(context, &request, "nothing ran").unwrap_err();
            assert!(error.to_string().contains("injected redemption fault"), "{error}");
            assert!(redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_none());
            let db = kernel.blocks().db().unwrap().clone();
            let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
            restored.load_from_db().unwrap();
            assert!(restored.block_snapshots(context).unwrap().is_empty(), "failed redemption must roll back its notification");
            kernel.kernel_db().lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_redemption").unwrap();
            let id = restored.insert_refusal_seed(context, &request, "nothing ran").unwrap().unwrap();
            assert!(redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &request).unwrap().is_some());
            assert!(restored.insert_refusal_seed(context, &request, "duplicate notice").unwrap().is_none());
            let blocks = restored.block_snapshots(context).unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].id, id);
            assert_eq!(blocks[0].content, "nothing ran");
        }
    }

    #[tokio::test]
    async fn unreadable_preparation_preserves_approval_and_pair_for_retry() {
        use crate::kj::test_helpers::{test_dispatcher_persistent, register_context};
        use approval_ledger::{ask::create_ask, decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        for (fault, owner) in [
            ("context", Some(crate::PairOwner::Turn)), ("context", Some(crate::PairOwner::Session)), ("context", None),
            ("receipt", Some(crate::PairOwner::Turn)), ("receipt", Some(crate::PairOwner::Session)),
        ] {
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            dispatcher.set_self_arc();
            let kernel = dispatcher.kernel().clone();
            kernel.broker().set_kj_dispatcher(&dispatcher).await;
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let context = register_context(&dispatcher, Some("approval-fault"), None, actor);
            kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let pair = owner.map(|owner| {
                let (command, output) = test_pair(&kernel, context, actor, "echo approved-once");
                (command, output, owner)
            });
            let answer = {
                let db = kernel.kernel_db().lock();
                let request_id = create_ask(db.conn_for_ledger(), &NewAsk {
                    context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                    reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                    origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()), hook_id: None,
                    description: "run captured source".into(), statements: vec![], authorized_label: None,
                    rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                    exec_source: Some("echo approved-once".into()), exec_stdin: None,
                    continuation_epoch: None, env: vec![],
                }).unwrap();
                record_test_model_admission(&db, &request_id, context, actor);
                decide(db.conn_for_ledger(), &request_id, DecideInput {
                    allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                    ..Default::default()
                }).unwrap();
                if let Some((command, output, owner)) = pair {
                    db.link_ask_blocks(&request_id, &command, &output, owner).unwrap();
                }
                db.undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request_id).unwrap()
            };
            let ask = ExecutableAsk { source: "echo approved-once".into(), stdin: None, cwd: None,
                actor, reviewer, denial: "not denied".into() };
            let before = kernel.blocks().block_snapshots(context).unwrap();
            if fault == "context" {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(
                    "ALTER TABLE contexts RENAME TO unavailable_contexts"
                ).unwrap();
            } else {
                kernel.kernel_db().lock().conn_for_test_mut().authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                    AuthAction::Read { table_name: "shell_operations", column_name: "source", .. } => Authorization::Deny,
                    _ => Authorization::Allow,
                })).unwrap();
            }
            let stop = tokio_util::sync::CancellationToken::new();
            let action = act_on_executable_answer(&kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
            assert!(matches!(action, ExecAction::Deferred), "{owner:?}/{fault}: a read failure must defer the claim");
            let after = kernel.blocks().block_snapshots(context).unwrap();
            assert_eq!(after.len(), before.len());
            for (before, after) in before.iter().zip(after.iter()) {
                assert_eq!(after.status, before.status);
                assert_eq!(after.stderr, before.stderr);
                assert_eq!(after.content, before.content);
            }
            assert!(kernel.kernel_db().lock().undelivered_answers().unwrap().iter()
                .any(|a| a.request_id == answer.request_id), "read failure must not consume approval");
            assert!(approval_ledger::ask::redeemed_at(kernel.kernel_db().lock().conn_for_ledger(), &answer.request_id).unwrap().is_none(),
                "{owner:?}/{fault}: preparation must retain a redeemable answer");
            if fault == "context" {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(
                    "ALTER TABLE unavailable_contexts RENAME TO contexts"
                ).unwrap();
            } else {
                kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
            }
            let retried = act_on_executable_answer(&kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
            assert!(matches!(retried, ExecAction::Tell(_) | ExecAction::Settled));
            let completed = kernel.blocks().block_snapshots(context).unwrap();
            assert_eq!(completed.iter().filter(|b| b.content == "approved-once\n").count(), 1,
                "{owner:?}: approved source must run after storage recovers: {completed:?}");
            assert!(matches!(act_on_executable_answer(&kernel, context, actor, &answer, &ask, "reviewer", &stop).await,
                ExecAction::Settled));
            let repeated = kernel.blocks().block_snapshots(context).unwrap();
            assert_eq!(repeated.len(), completed.len());
            for (completed, repeated) in completed.iter().zip(repeated.iter()) {
                assert_eq!(repeated.status, completed.status, "a spent approval cannot overwrite accepted output when it is acted on again");
                assert_eq!(repeated.stderr, completed.stderr);
                assert_eq!(repeated.content, completed.content);
            }
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn rejected_turn_admission_does_not_repeat_a_delivered_answer() {
        use crate::kj::test_helpers::{test_dispatcher, register_context};
        use approval_ledger::{ask::create_ask, decide::{decide, Answerer, DecideInput}, types::{NewAsk, Origin}};
        let dispatcher = test_dispatcher().await;
        let kernel = dispatcher.kernel().clone();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&dispatcher, Some("wake-admission"), None, actor);
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let request_id = {
            let db = kernel.kernel_db().lock();
            let now = kaijutsu_types::now_millis() as i64;
            let epoch = db.begin_continuation(context, now).unwrap().epoch;
            assert!(db.record_continuation_request(context, epoch, now).unwrap());
            assert!(db.record_continuation_yield(context, epoch, now).unwrap());
            assert!(db.automatic_resume_allowed(context, epoch, now, 1_800_000).unwrap());
            let request_id = create_ask(db.conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                origin: Origin::KjVerb, instance: None, tool: None, hook_id: None,
                description: "wake once after approval".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: None, exec_stdin: None, continuation_epoch: Some(epoch), env: vec![],
            }).unwrap();
            decide(db.conn_for_ledger(), &request_id, DecideInput {
                allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap();
            request_id
        };
        // Drive delivery independently of the stopped worker so its attempt
        // to admit the automatic continuation reaches the rejection path.
        kernel.shutdown_runtime_worker().await.unwrap();
        let sub = kernel.ledger_flows().subscribe("ledger.changed");
        let stop = tokio_util::sync::CancellationToken::new();
        let delivery = run_delivery(Arc::downgrade(&kernel), sub, Default::default(), stop.clone());
        tokio::pin!(delivery);
        for generation in 1..=3 {
            // A later answer proves the scan passed admission for the first
            // answer, including any asynchronous configuration reads.
            let marker = format!("scan {generation} complete");
            {
                let db = kernel.kernel_db().lock();
                db.conn_for_ledger().execute("UPDATE approvals SET created_at = 0 WHERE request_id = ?1", [&request_id]).unwrap();
                let marker_id = create_ask(db.conn_for_ledger(), &NewAsk {
                    context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                    reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
                    origin: Origin::KjVerb, instance: None, tool: None, hook_id: None,
                    description: marker.clone(), statements: vec![], authorized_label: None,
                    rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                    exec_source: None, exec_stdin: None, continuation_epoch: None, env: vec![],
                }).unwrap();
                decide(db.conn_for_ledger(), &marker_id, DecideInput {
                    allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                    ..Default::default()
                }).unwrap();
            }
            kernel.ledger_flows().publish(crate::flows::LedgerFlow::Changed { generation });
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::select! {
                    _ = &mut delivery => panic!("delivery stopped before processing the scan"),
                    _ = async {
                        loop {
                            if kernel.blocks().block_snapshots(context).unwrap().iter()
                                .any(|block| block.content.contains(&marker)) { break; }
                            tokio::task::yield_now().await;
                        }
                    } => {}
                }
            }).await.expect("approval scan did not reach its final answer");
            let blocks = kernel.blocks().block_snapshots(context).unwrap();
            assert_eq!(blocks.iter().filter(|block| block.content.contains("wake once after approval")).count(), 1,
                "ledger change {generation} repeated an already durable delivery: {blocks:?}");
            assert!(!kernel.turn_in_flight(context));
            assert!(kernel.kernel_db().lock().undelivered_answers().unwrap().iter()
                .any(|answer| answer.request_id == request_id), "delivery must leave the answer redeemable by its caller");
        }
        stop.cancel();
        delivery.await;
    }

    #[tokio::test]
    async fn preparation_unwind_settles_only_its_owned_pair() {
        use futures::FutureExt;
        let kernel = Arc::new(Kernel::new_ephemeral("approval-preparation-panic").await);
        let context = ContextId::new();
        let actor = PrincipalId::new();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let owned = test_pair(&kernel, context, actor, "echo approved");
        let receipt = kernel.shell_operations().get_by_output(&owned.1, context).unwrap().unwrap().receipt;
        let other = test_pair(&kernel, context, actor, "echo unrelated");
        let snapshot = |id: &BlockId| kernel.blocks().get_block_snapshot(context, id).unwrap().unwrap();
        let before = snapshot(&other.1);
        let panic = std::panic::AssertUnwindSafe(async {
            let _preparation = ApprovalPreparation {
                kernel: &kernel, context, actor, receipt: Some(receipt), armed: true,
            };
            tokio::task::yield_now().await;
            panic!("preparation panic sentinel");
        }).catch_unwind().await.unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"preparation panic sentinel"));
        assert_eq!(snapshot(&owned.0).status, Status::Error);
        let output = snapshot(&owned.1);
        assert_eq!(output.status, Status::Error);
        assert!(output.stderr.unwrap_or_default().contains("preparation panicked"));
        assert_eq!(snapshot(&other.1).status, before.status);
        assert_eq!(snapshot(&other.1).content, before.content);
    }

    #[tokio::test]
    async fn preparation_unwind_without_a_pair_records_a_no_run_fact() {
        let kernel = Arc::new(Kernel::new_ephemeral("approval-unlinked-panic").await);
        let context = ContextId::new();
        let actor = PrincipalId::new();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _preparation = ApprovalPreparation {
                kernel: &kernel, context, actor, receipt: None, armed: true,
            };
            panic!("unlinked preparation panic");
        })).is_err());
        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, kaijutsu_types::BlockKind::Error);
        assert!(blocks[0].content.contains("nothing was run"));
        assert!(blocks[0].content.contains("approval is spent"));
    }

    #[tokio::test]
    async fn preparation_releases_ownership_before_command_capture() {
        let kernel = Arc::new(Kernel::new_ephemeral("approval-capture-owner").await);
        let context = ContextId::new();
        let actor = PrincipalId::new();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let pair = test_pair(&kernel, context, actor, "echo captured");
        let receipt = kernel.shell_operations().get_by_output(&pair.1, context).unwrap().unwrap().receipt;
        kernel.blocks().set_status(context, &pair.1, Status::Done).unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut preparation = ApprovalPreparation {
                kernel: &kernel, context, actor, receipt: Some(receipt), armed: true,
            };
            preparation.armed = false;
            panic!("command capture owns this panic");
        })).is_err());
        let output = kernel.blocks().get_block_snapshot(context, &pair.1).unwrap().unwrap();
        assert_eq!(output.status, Status::Done);
        assert!(output.stderr.is_none());
    }

    #[tokio::test]
    async fn worker_shutdown_removes_the_approval_subscription() {
        let kernel = Arc::new(Kernel::new_ephemeral("approval-shutdown").await);
        kernel.start_approval_delivery().unwrap();
        assert_eq!(kernel.ledger_flows().subscriber_count(), 1,
            "startup must install the subscription before returning");
        kernel.start_approval_delivery().unwrap();
        assert_eq!(kernel.ledger_flows().subscriber_count(), 1,
            "repeated startup must not create another delivery owner");
        kernel.shutdown_runtime_worker().await.unwrap();
        assert_eq!(kernel.ledger_flows().subscriber_count(), 0,
            "shutdown returned while approval delivery was still listening");
        assert!(kernel.start_approval_delivery().unwrap_err().contains("shut down"));
    }

    #[tokio::test]
    async fn unreadable_backlog_refuses_startup_without_a_subscription() {
        let kernel = Arc::new(Kernel::new_ephemeral("approval-startup-failure").await);
        kernel.kernel_db().lock().conn_for_ledger()
            .execute_batch("ALTER TABLE approvals RENAME TO inaccessible_approvals").unwrap();
        let error = kernel.start_approval_delivery().unwrap_err();
        assert!(error.contains("could not read approval backlog"), "{error}");
        assert_eq!(kernel.ledger_flows().subscriber_count(), 0);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn idle_delivery_does_not_keep_its_kernel_alive() {
        let kernel = Arc::new(Kernel::new_ephemeral("approval-weak-owner").await);
        kernel.start_approval_delivery().unwrap();
        let owner = Arc::downgrade(&kernel);
        drop(kernel);
        assert!(owner.upgrade().is_none(), "idle delivery must not own the kernel");
    }

    #[tokio::test]
    async fn shutdown_interrupts_pending_preparation() {
        let stop = tokio_util::sync::CancellationToken::new();
        let preparation = prepare_while_running(&stop,
            std::future::pending::<Result<(), String>>());
        tokio::pin!(preparation);
        assert!(futures::poll!(&mut preparation).is_pending());
        stop.cancel();
        assert!(preparation.await.unwrap_err().contains("shut down before approved execution"));
    }
}

#[cfg(test)]
mod answerer_tests {
    use super::*;
    /// The seed a model reads names its answerer: the character sheet's
    /// name, the short id for a principal with no sheet, and `a human` only
    /// when the row names nobody (`KernelDb::name_for` —
    /// `docs/character.md`, "`auth.db` is a keyring").
    #[test]
    fn answerer_name_prefers_the_character_sheet_then_short_id() {
        let kdb = KernelDb::temporary().unwrap();
        let ann = PrincipalId::new();
        kdb.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: ann,
            name: "ann".to_string(),
            created_at: 1000,
            retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        })
        .unwrap();
        let kdb = std::sync::Arc::new(parking_lot::Mutex::new(kdb));
        assert_eq!(super::answerer_name(&kdb, Some(ann.as_bytes())), "ann");
        let stranger = PrincipalId::new();
        assert_eq!(super::answerer_name(&kdb, Some(stranger.as_bytes())), stranger.short());
        assert_eq!(super::answerer_name(&kdb, None), "a human");
        assert_eq!(super::answerer_name(&kdb, Some(&[1, 2, 3])), "a human", "a malformed id names nobody");
    }

}

#[cfg(test)]
pub(super) use resumed_outcome_log_tests::approved_echo_in_new_context;

#[cfg(test)]
mod resumed_outcome_log_tests {
    use super::*;
    use crate::runtime::command_outcome::{CommandExecution, CommandHookEffect, CommandOutcome};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct LogBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_log(f: impl FnOnce()) -> String {
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(sub, f);
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn rejected_fault_refused_and_error_outcomes_emit_diagnostics() {
        let ctx = ContextId::new();
        let out = BlockId::new(ctx, PrincipalId::system(), 4);
        let key = out.to_key();

        let rejected = CommandOutcome::new(CommandExecution::Rejected("script changed".into()), 0);
        let log = capture_log(|| log_resumed_outcome("ask-rej", ctx, &out, &rejected));
        assert!(log.contains("ask-rej") && log.contains(&ctx.to_string()) && log.contains(&key) && log.contains("script changed"), "{log}");

        let fault = CommandOutcome::new(CommandExecution::Fault("shell panicked".into()), 0);
        let log = capture_log(|| log_resumed_outcome("ask-flt", ctx, &out, &fault));
        assert!(log.contains("ask-flt") && log.contains(&ctx.to_string()) && log.contains(&key) && log.contains("shell panicked"), "{log}");

        let mut refused = CommandOutcome::new(
            CommandExecution::Completed(kaish_kernel::interpreter::ExecResult::success("")),
            1,
        );
        refused.hook = Some(CommandHookEffect::Refused {
            reason: "blocked by result hook".into(),
            waiting: false,
            ask_id: None,
            refusal: None,
            interrupted: false,
        });
        let log = capture_log(|| log_resumed_outcome("ask-hook", ctx, &out, &refused));
        assert!(log.contains("ask-hook") && log.contains(&ctx.to_string()) && log.contains(&key) && log.contains("blocked by result hook"), "{log}");

        let err_exec = CommandOutcome::new(
            CommandExecution::Completed(kaish_kernel::interpreter::ExecResult::failure(2, "permission denied")),
            1,
        );
        let log = capture_log(|| log_resumed_outcome("ask-err", ctx, &out, &err_exec));
        assert!(log.contains("ask-err") && log.contains(&ctx.to_string()) && log.contains(&key) && log.contains("permission denied"), "{log}");

        let ok = CommandOutcome::new(
            CommandExecution::Completed(kaish_kernel::interpreter::ExecResult::success("ok")),
            1,
        );
        let log = capture_log(|| log_resumed_outcome("ask-ok", ctx, &out, &ok));
        assert!(log.is_empty(), "healthy completion should not warn: {log}");
    }

    #[tokio::test]
    async fn act_on_executable_answer_logs_stderr_error_when_returning_settled() {
        use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
        use approval_ledger::{ask::create_ask, decide::{Answerer, DecideInput, decide}, types::{NewAsk, Origin}};
        use tracing::instrument::WithSubscriber;

        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let kernel = dispatcher.kernel();
        kernel.broker().set_kj_dispatcher(&dispatcher).await;
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&dispatcher, Some("settled-error-log"), None, actor);
        kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();

        let source = "echo boom >&2; false";
        let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(),
            actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(),
            principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate,
            instance: Some("builtin.shell".into()),
            tool: Some("shell".into()),
            hook_id: None,
            description: "failing resumed command".into(),
            statements: vec![],
            authorized_label: None,
            rc_run_id: None,
            expires_at: None,
            options: vec![],
            signals: vec![],
            cwd: None,
            exec_source: Some(source.into()),
            exec_stdin: None,
            continuation_epoch: None,
            env: vec![],
        }).unwrap();
        record_test_model_admission(&kernel.kernel_db().lock(), &request, context, actor);
        decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
            allow: true,
            decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
            ..Default::default()
        }).unwrap();
        let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
        let ask = ExecutableAsk {
            source: source.into(),
            stdin: None,
            cwd: None,
            actor,
            reviewer,
            denial: "not denied".into(),
        };
        let receipt = kernel.blocks().start_shell_operation(crate::shell_operations::ShellOperationStart {
            notify: false, issuing_epoch: None,
            context,
            principal: actor,
            actor,
            source,
            tool: "shell",
            input: serde_json::json!({"code": source}),
            kind: TypesToolKind::Shell,
            role: kaijutsu_types::Role::Model,
            excluded: false,
            status: Status::Running,
            ask: None,
        }).unwrap();
        kernel.kernel_db().lock().link_ask_blocks(&request, &receipt.command_block_id, &receipt.output_block_id, crate::PairOwner::Session).unwrap();

        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_ansi(false).finish();
        let action = act_on_executable_answer(
            kernel,
            context,
            actor,
            &answer,
            &ask,
            "reviewer",
            &tokio_util::sync::CancellationToken::new(),
        )
        .with_subscriber(sub)
        .await;
        assert!(matches!(action, ExecAction::Settled));
        let snap = kernel.blocks().get_block_snapshot(context, &receipt.output_block_id).unwrap().unwrap();
        assert_eq!(snap.content, "");
        assert_eq!(snap.stderr.as_deref(), Some("boom\n"));
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains(&request)
                && log.contains(&context.to_string())
                && log.contains(&receipt.output_block_id.to_key())
                && log.contains("boom"),
            "{log}"
        );
    }

    // A turn that no longer holds its ask cannot observe the in-place edit.
    // Check the user block the worker actually delivers, including any reason
    // it appends after it has settled the receipt.
    async fn detached_refusal_notice(wake: super::super::completion_notice::WakeOnCompletion, cancelled: bool) {
        use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
        use approval_ledger::{ask::create_ask, decide::{Answerer, DecideInput, cancel, decide_with_denial_reason}, types::{NewAsk, Origin}};
        use super::super::completion_notice::WakeOnCompletion;
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&dispatcher, Some("detached-refusal"), None, actor);
        kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let source = "echo command-canary";
        let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()),
            hook_id: None, description: "description-canary".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        let call = crate::mcp::CallContext::new(actor, context, SessionId::new(), kernel.id());
        let receipt = crate::runtime::tool_command::create_operation_with_wake(
            kernel, &call, source, Some(request.as_str()), wake).unwrap();
        assert!(kernel.held_asks().holder(&request).is_none());
        {
            let db = kernel.kernel_db().lock();
            if cancelled {
                cancel(db.conn_for_ledger(), &request, actor.as_bytes()).unwrap();
            } else {
                decide_with_denial_reason(db.conn_for_ledger(), &request, DecideInput {
                    allow: false, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                    ..Default::default()
                }, Some("reason-canary")).unwrap();
            }
        }
        let stop = tokio_util::sync::CancellationToken::new();
        let sub = kernel.ledger_flows().subscribe("ledger.changed");
        let delivery = run_delivery(Arc::downgrade(kernel), sub, Default::default(), stop.clone());
        tokio::pin!(delivery);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut delivery => panic!("delivery ended before the refusal"),
                _ = async {
                    while !kernel.kernel_db().lock().ask_redeemed(&request).unwrap() {
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
        }).await.expect("the refusal was not delivered");
        stop.cancel();
        delivery.await;
        let seeds: Vec<_> = kernel.blocks().block_snapshots(context).unwrap().into_iter()
            .filter(|block| block.role == kaijutsu_types::Role::User).collect();
        let [seed] = seeds.as_slice() else { panic!("expected one refusal, got {}", seeds.len()) };
        let message = &seed.content;
        let outcome = kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().envelope.unwrap();
        assert_eq!(outcome.status, kaijutsu_types::shell_envelope::ShellStatus::Error);
        if !cancelled { assert!(outcome.error.as_deref().unwrap().contains("reason-canary")); }
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(message.contains(if cancelled { "cancelled" } else { "denied" }), "{message}");
        if wake == WakeOnCompletion::True {
            assert!(!message.contains("canary") && !message.contains(&receipt.output_block_id.to_key())
                && !message.contains(&receipt.command_block_id.to_key()), "{message}");
            assert!(message.contains(&request) && message.contains(&receipt.operation_id), "{message}");
        } else {
            assert!(message.contains("description-canary") && message.contains(&receipt.output_block_id.to_key()), "{message}");
            assert_eq!(message.contains("reason-canary"), !cancelled, "{message}");
        }
    }

    #[tokio::test]
    async fn approval_wake_detached_denial_keeps_detail_on_the_receipt() {
        detached_refusal_notice(super::super::completion_notice::WakeOnCompletion::True, false).await;
    }

    #[tokio::test]
    async fn approval_wake_detached_cancellation_keeps_detail_on_the_receipt() {
        detached_refusal_notice(super::super::completion_notice::WakeOnCompletion::True, true).await;
    }

    #[tokio::test]
    async fn approval_wake_detached_legacy_refusals_still_include_detail() {
        use super::super::completion_notice::WakeOnCompletion;
        for wake in [WakeOnCompletion::Omitted, WakeOnCompletion::False] {
            for cancelled in [false, true] { detached_refusal_notice(wake, cancelled).await; }
        }
    }

    struct PausedApprovalResult {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl crate::mcp::Hook for PausedApprovalResult {
        async fn invoke(&self, _: &crate::mcp::KernelCallParams, _: &crate::mcp::CallContext,
            cancel: &tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<()> {
            self.entered.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => Err(crate::mcp::McpError::Cancelled),
                _ = self.release.notified() => Ok(()),
            }
        }
    }

    fn delivery_fixture_context(dispatcher: &crate::kj::KjDispatcher, label: &str, actor: PrincipalId, reviewer: PrincipalId) -> ContextId {
        let kernel = dispatcher.kernel();
        let id = crate::kj::test_helpers::register_context(dispatcher, Some(label), None, actor);
        kernel.kernel_db().lock().assign_test_review(id, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(id, crate::DocKind::Conversation, None).unwrap();
        id
    }

    fn delivery_fixture_answer(kernel: &Kernel, context: ContextId, actor: PrincipalId, reviewer: PrincipalId,
        source: &str, allow: bool) -> (String, crate::shell_operations::ShellOperationReceipt) {
        use approval_ledger::{ask::create_ask, decide::{Answerer, DecideInput, decide}, types::{NewAsk, Origin}};
        let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()),
            hook_id: None, description: "stored shell ask".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        record_test_model_admission(&kernel.kernel_db().lock(), &request, context, actor);
        let call = crate::mcp::CallContext::new(actor, context, SessionId::new(), kernel.id());
        let receipt = super::super::tool_command::create_operation_with_wake(
            kernel, &call, source, Some(&request), super::super::completion_notice::WakeOnCompletion::True).unwrap();
        decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
            allow, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }), ..Default::default()
        }).unwrap();
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        (request, receipt)
    }

    pub(in crate::runtime) fn approved_echo_in_new_context(dispatcher: &crate::kj::KjDispatcher)
        -> crate::shell_operations::ShellOperationReceipt
    {
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = delivery_fixture_context(dispatcher, "other-operation", actor, reviewer);
        delivery_fixture_answer(dispatcher.kernel(), context, actor, reviewer, "echo approved", true).1
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_approvals_do_not_keep_budget_from_healthy_contexts() {
        use std::time::Duration;
        let dispatcher = crate::kj::test_helpers::test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let mut fences = Vec::new();
        let mut blocked = Vec::new();
        let order = |ask: &str, at: i64| {
            kernel.kernel_db().lock().conn_for_ledger().execute(
                "UPDATE approvals SET created_at = ?1 WHERE request_id = ?2", rusqlite::params![at, ask],
            ).unwrap();
        };
        for slot in 0..8 {
            let ctx = delivery_fixture_context(&dispatcher, &format!("deferred-{slot}"), actor, reviewer);
            fences.push(super::super::admission::fence_actor(ctx).unwrap());
            let (ask, _) = delivery_fixture_answer(kernel, ctx, actor, reviewer, "echo deferred", true);
            order(&ask, slot);
            blocked.push((ctx, ask));
        }
        let (same, same_receipt) = delivery_fixture_answer(kernel, blocked[0].0, actor, reviewer, "echo same-lane", false);
        order(&same, 8);
        let healthy = delivery_fixture_context(&dispatcher, "healthy-approval", actor, reviewer);
        let (other, other_receipt) = delivery_fixture_answer(kernel, healthy, actor, reviewer, "echo other-lane", false);
        order(&other, 9);

        // Drive the real scanner on this test's clock. Only the interval can
        // wake it: the subscriber starts after all fixture answers were given.
        let sub = kernel.ledger_flows().subscribe("ledger.changed");
        let stop = tokio_util::sync::CancellationToken::new();
        let delivery = run_delivery(Arc::downgrade(kernel), sub, Default::default(), stop.clone());
        tokio::pin!(delivery);
        let passes = || PASSES.lock().get(&kernel.id()).copied().unwrap_or_default();
        let complete = |receipt: &crate::shell_operations::ShellOperationReceipt| {
            kernel.shell_operations().get(&receipt.operation_id, receipt.context_id).unwrap().unwrap().completed_at.is_some()
        };
        assert!(futures::poll!(&mut delivery).is_pending());
        assert_eq!(passes(), 1, "deferred runs must not trigger an immediate retry scan");
        assert!(!complete(&other_receipt));
        for pass in 2..=3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(futures::poll!(&mut delivery).is_pending());
            assert_eq!(passes(), pass);
        }
        assert!(complete(&other_receipt), "three timed scans must reach the ninth context");
        assert!(!complete(&same_receipt), "a denial cannot overtake the deferred run in its context");
        assert!(blocked.iter().all(|(_, ask)| !kernel.kernel_db().lock().ask_redeemed(ask).unwrap()));
        stop.cancel();
        delivery.await;
        drop(fences);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn an_approved_lane_rechecks_live_context_on_its_first_poll() {
        let dispatcher = crate::kj::test_helpers::test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = delivery_fixture_context(&dispatcher, "archived-approval", actor, reviewer);
        let source = "echo must-not-run";
        let (request, receipt) = delivery_fixture_answer(kernel, context, actor, reviewer, source, true);
        let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter()
            .find(|answer| answer.request_id == request).unwrap();
        let ask = ExecutableAsk { source: source.into(), stdin: None, cwd: None, actor, reviewer, denial: "not denied".into() };
        let stop = tokio_util::sync::CancellationToken::new();
        let lane = deliver_approved_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop);
        assert!(kernel.kernel_db().lock().archive_context(context).unwrap());
        assert!(matches!(lane.await, ApprovedDelivery::Deferred));
        assert!(!kernel.kernel_db().lock().ask_redeemed(&request).unwrap());
        assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_none());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_paused_approved_operation_does_not_hold_other_contexts_answers() {
        use crate::kj::test_helpers::test_dispatcher_persistent;
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId};
        use std::time::Duration;

        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let kernel = dispatcher.kernel();
        kernel.broker().set_kj_dispatcher(&dispatcher).await;
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = |label| delivery_fixture_context(&dispatcher, label, actor, reviewer);
        let paused_context = context("paused-operation");
        let allowed_context = context("allowed-operation");
        let denied_context = context("denied-operation");
        let hook = Arc::new(PausedApprovalResult { entered: Default::default(), release: Default::default() });
        kernel.broker().hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("pause-approval-result".into()), match_instance: None, match_tool: None,
            match_context: Some(paused_context), match_principal: None, priority: 0, kaish_script_id: None,
            action: HookAction::Invoke(HookBody::Builtin { name: "pause-approval-result".into(), hook: hook.clone() }),
        });
        let answer = |context, source, allow| delivery_fixture_answer(kernel, context, actor, reviewer, source, allow);
        let outcome = |receipt: &crate::shell_operations::ShellOperationReceipt| {
            kernel.shell_operations().get(&receipt.operation_id, receipt.context_id).unwrap().unwrap().envelope
        };
        kernel.start_approval_delivery().unwrap();
        let (paused_ask, paused) = answer(paused_context, "echo paused", true);
        tokio::time::timeout(Duration::from_secs(5), hook.entered.notified()).await
            .expect("the first approved command reached its result hook");
        assert!(kernel.kernel_db().lock().ask_redeemed(&paused_ask).unwrap());
        assert!(outcome(&paused).is_none());

        let (_, same_context) = answer(paused_context, "echo same-context", false);
        let (_, allowed) = answer(allowed_context, "echo allowed", true);
        let (_, denied) = answer(denied_context, "echo denied", false);
        let settled = |receipts: &[&crate::shell_operations::ShellOperationReceipt]| {
            receipts.iter().all(|receipt| outcome(receipt).is_some())
        };
        let before_release = tokio::time::timeout(Duration::from_secs(3), async {
            while !settled(&[&allowed, &denied]) { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await;
        let paused_at_release = outcome(&paused).is_none();
        let allowed_at_release = outcome(&allowed).is_some();
        let denied_at_release = outcome(&denied).is_some();
        let same_context_at_release = outcome(&same_context).is_some();
        hook.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !settled(&[&paused, &allowed, &denied, &same_context]) { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.expect("all operations settle after opening the latch");
        assert_eq!(outcome(&paused).unwrap().exit_code, Some(0));
        assert_eq!(outcome(&allowed).unwrap().exit_code, Some(0));
        assert!(outcome(&denied).unwrap().is_error());
        assert!(outcome(&same_context).unwrap().is_error());
        assert!(paused_at_release, "the first operation must stay pending until released");
        assert!(!same_context_at_release, "an answer must not overtake an unfinished operation in its own context");
        assert!(before_release.is_ok(), "the approval worker held unrelated answers behind an unfinished run (allowed settled: {allowed_at_release}; denied settled: {denied_at_release})");

        // A later run in the same lane may enter, but shutdown must cancel
        // and join its settlement without anyone releasing the result hook.
        let (_, cancelled) = answer(paused_context, "echo cancelled", true);
        tokio::time::timeout(Duration::from_secs(5), hook.entered.notified()).await
            .expect("the next approval in this lane reached its result hook");
        tokio::time::timeout(Duration::from_secs(5), kernel.shutdown_runtime_worker()).await
            .expect("shutdown drains the running lane").unwrap();
        assert!(outcome(&cancelled).expect("shutdown joins receipt settlement").is_error());
        let owner = Arc::downgrade(kernel);
        drop(dispatcher);
        assert!(owner.upgrade().is_none(), "the drained worker must not retain its kernel");
    }

    async fn approved_background_notice(
        wake: super::super::completion_notice::WakeOnCompletion, wire_shell: bool,
    ) -> (Arc<crate::kj::KjDispatcher>, String, crate::shell_operations::ShellOperationReceipt, String) {
        use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
        use approval_ledger::{ask::create_ask, decide::{Answerer, DecideInput, decide}, types::{NewAsk, Origin}};

        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        let kernel = dispatcher.kernel();
        if wire_shell {
            dispatcher.set_self_arc();
            kernel.broker().set_kj_dispatcher(&dispatcher).await;
        } else {
            assert!(kernel.broker().kj_dispatcher().await.is_none());
        }
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&dispatcher, Some("approval-wake"), None, actor);
        kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let source = "echo approval-canary";
        let request = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: Some("builtin.shell".into()), tool: Some("shell".into()),
            hook_id: None, description: "approval-description-probe".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some(source.into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        record_test_model_admission(&kernel.kernel_db().lock(), &request, context, actor);
        let call = crate::mcp::CallContext::new(actor, context, SessionId::new(), kernel.id());
        let receipt = crate::runtime::tool_command::create_operation_with_wake(
            kernel, &call, source, Some(request.as_str()), wake).unwrap();
        decide(kernel.kernel_db().lock().conn_for_ledger(), &request, DecideInput {
            allow: true, decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }), ..Default::default()
        }).unwrap();
        let answer = kernel.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == request).unwrap();
        let ask = ExecutableAsk { source: source.into(), stdin: None, cwd: None,
            actor, reviewer, denial: "not denied".into() };
        let stop = tokio_util::sync::CancellationToken::new();
        let action = act_on_executable_answer(kernel, context, actor, &answer, &ask, "reviewer", &stop).await;
        let ExecAction::Tell(text) = action else { panic!("approved background must retain a model notice") };
        (dispatcher, request, receipt, text)
    }

    /// Gated approval keeps its existing eligibility for every mode, but true
    /// makes both the execution notice and startup recovery metadata-only;
    /// omitted and explicit false keep the legacy output-bearing approval notice.
    #[tokio::test]
    async fn gated_approval_wake_true_is_metadata_only_while_false_and_omitted_stay_legacy() {
        use super::super::completion_notice::{self, Source, WakeOnCompletion};

        for (wake, metadata_only) in [
            (WakeOnCompletion::Omitted, false),
            (WakeOnCompletion::False, false),
            (WakeOnCompletion::True, true),
        ] {
            let (dispatcher, request, receipt, text) = approved_background_notice(wake, true).await;
            let kernel = dispatcher.kernel();
            if metadata_only {
                assert!(text.contains(&request) && text.contains(&receipt.operation_id), "{text}");
                assert!(!text.contains("approval-canary") && !text.contains(&receipt.output_block_id.to_key()), "{text}");
            } else {
                assert!(text.contains("approved and ran: ") && text.contains("approval-canary"), "{text}");
                assert!(text.contains(&receipt.output_block_id.to_key()), "{text}");
            }

            let key = Source::Approval(request.clone());
            assert!(completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap().is_some(),
                "approval eligibility must not depend on wake_on_completion");
            kernel.kernel_db().lock().conn_for_ledger().execute(
                "UPDATE execution_notifications SET message=NULL WHERE kind='approval' AND source_id=?1",
                [&request]).unwrap();
            completion_notice::recover(kernel).unwrap();
            let notice = completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap().unwrap();
            let message = notice.message.unwrap();
            assert!(message.contains(&request) && message.contains(&receipt.operation_id), "{message}");
            assert_eq!(message.contains("approval-canary"), !metadata_only, "{message}");
            assert_eq!(message.contains("Output block:"), !metadata_only, "{message}");
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn approval_wake_without_a_shell_keeps_failure_detail_on_the_receipt() {
        use super::super::completion_notice::{self, Source, WakeOnCompletion};
        use kaijutsu_types::shell_envelope::ShellStatus;

        let (dispatcher, request, receipt, live) = approved_background_notice(WakeOnCompletion::True, false).await;
        let kernel = dispatcher.kernel();
        let outcome = kernel.shell_operations().get(&receipt.operation_id, receipt.context_id).unwrap().unwrap().envelope.unwrap();
        assert_eq!(outcome.status, ShellStatus::Error);
        assert!(outcome.error.as_deref().unwrap().contains("registered kj dispatcher"));
        completion_notice::recover(kernel).unwrap();
        let recovered = completion_notice::read(&kernel.kernel_db().lock(), &Source::Approval(request.clone()))
            .unwrap().unwrap().message.unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
        for message in [live, recovered] {
            assert!(!message.contains("approval-description-probe") && !message.contains("approval-canary"), "{message}");
            assert!(!message.contains("registered kj dispatcher") && !message.contains(&receipt.output_block_id.to_key()), "{message}");
            assert!(message.contains(&request) && message.contains(&receipt.operation_id) && message.contains("error"), "{message}");
        }
    }

    #[tokio::test]
    async fn approval_recovery_with_unreadable_wake_input_never_copies_output() {
        use super::super::completion_notice::{self, Source, WakeOnCompletion};

        let (dispatcher, request, receipt, live) = approved_background_notice(WakeOnCompletion::True, true).await;
        let kernel = dispatcher.kernel();
        let key = Source::Approval(request.clone());
        let block = receipt.command_block_id;
        let outcome = kernel.shell_operations().get(&receipt.operation_id, receipt.context_id).unwrap().unwrap().envelope.unwrap();
        assert!(outcome.readable_output().contains("approval-canary"));
        assert!(live.contains(&receipt.operation_id) && !live.contains("approval-canary"));
        let mut leaks = Vec::new();
        for damaged in [None, Some("{"), Some("{}"), Some(r#"{"command":"echo approval-canary","wake_on_completion":"unknown"}"#)] {
            // Simulate a lost admission record, not a legacy call that omitted the flag.
            {
                let db = kernel.kernel_db().lock();
                let conn = db.conn_for_ledger();
                assert_eq!(conn.execute("UPDATE block_payloads SET tool_input=?1 WHERE document_id=?2 AND principal_id=?3 AND seq=?4",
                    rusqlite::params![damaged, block.context_id.as_bytes(), block.principal_id.as_bytes(), block.seq as i64]).unwrap(), 1);
                assert_eq!(conn.execute("UPDATE execution_notifications SET message=NULL WHERE kind='approval' AND source_id=?1",
                    [&request]).unwrap(), 1);
            }
            completion_notice::recover(kernel).unwrap();
            let message = completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap().unwrap().message.unwrap();
            assert!(message.contains(&request) && message.contains(&receipt.operation_id), "{message}");
            if message.contains("approval-canary") || message.contains("Output block:") || message.contains(&receipt.output_block_id.to_key()) {
                leaks.push(damaged);
            }
        }
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(leaks.is_empty(), "recovery included output for damaged input: {leaks:?}");
    }

    #[tokio::test]
    async fn verify_exact_admission_refuses_missing_revoked_and_changed_paths() {
        use crate::kernel_db::{AdmissionKind, ApprovalAdmission};
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let kernel = d.kernel().clone();
        let (owner, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
        let agent = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            principal_id: agent, name: "adm-agent".into(), root: false, root_ctx: None,
            handoff_ctx: None, created_at: 0, retired_at: None, rc_dir: Some("actor".into()),
            console_ctx: None, mcp_hub_ctx: None,
        }).unwrap();
        let seat = ContextId::new();
        let ws = d.kernel_db().lock().get_or_create_default_workspace(owner).unwrap();
        d.kernel_db().lock().insert_placed_context(&crate::kernel_db::ContextRow {
            context_id: seat, label: Some("adm-seat".into()), system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live, created_at: 1, created_by: owner,
            forked_from: Some(console), fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
            pinned_slot: None, demoted_at: None, paused_at: None, origin_host: None,
            performer: Some(agent), supervisor_ctx: Some(console), persona: None, board_id: None,
        }, ws).unwrap();

        let make_ask = |tag: &str| {
            let db = d.kernel_db().lock();
            approval_ledger::ask::create_ask(db.conn_for_ledger(), &approval_ledger::types::NewAsk {
                context_id: seat.as_bytes().to_vec(),
                principal_id: agent.as_bytes().to_vec(),
                actor_id: agent.as_bytes().to_vec(),
                reviewer_id: owner.as_bytes().to_vec(),
                origin: approval_ledger::types::Origin::ShellGate,
                instance: Some("builtin.shell".into()),
                tool: Some("shell".into()),
                hook_id: None,
                authorized_label: Some(format!("adm-{tag}")),
                description: format!("test {tag}"),
                rc_run_id: None,
                expires_at: None,
                signals: vec![],
                exec_source: Some(format!("echo {tag}")),
                exec_stdin: None,
                cwd: None,
                continuation_epoch: None,
                options: vec![],
                statements: vec![],
                env: vec![],
            }).unwrap()
        };

        // Two keys exist for the same agent; only fp-revoked is recorded on the ask.
        struct TwoKeyCheck {
            agent: PrincipalId,
            owner: PrincipalId,
            user_ok: std::sync::atomic::AtomicBool,
        }
        impl crate::KeyAdmissionCheck for TwoKeyCheck {
            fn is_user_key(&self, p: PrincipalId, fp: &str) -> Result<bool, String> {
                Ok(p == self.owner && fp == "fp-user" && self.user_ok.load(std::sync::atomic::Ordering::SeqCst))
            }
            fn is_bound_key(&self, p: PrincipalId, fp: &str) -> Result<bool, String> {
                Ok(p == self.agent && fp == "fp-valid")
            }
            fn is_enrolled_key(&self, a: PrincipalId, o: PrincipalId, fp: &str) -> Result<bool, String> {
                // fp-valid is still enrolled, fp-revoked is NOT.
                Ok(a == self.agent && o == self.owner && fp == "fp-valid")
            }
            fn is_agent_enrolled(&self, a: PrincipalId, o: PrincipalId) -> Result<bool, String> {
                Ok(a == self.agent && o == self.owner)
            }
        }
        let check = Arc::new(TwoKeyCheck {
            agent, owner, user_ok: std::sync::atomic::AtomicBool::new(true),
        });
        kernel.register_key_admission(check.clone());

        // 1. Missing admission record refuses.
        let req_missing = make_ask("missing");
        assert!(verify_exact_admission(&kernel, &req_missing, seat, agent).is_err());

        // 2. Revoked enrolled key fingerprint refuses even though fp-valid exists.
        let req_revoked = make_ask("revoked");
        d.kernel_db().lock().record_approval_admission(&req_revoked, &ApprovalAdmission {
            kind: AdmissionKind::EnrolledKey,
            principal_id: agent,
            performer_id: Some(agent),
            key_fingerprint: Some("fp-revoked".into()),
            owner_id: Some(owner),
            context_id: seat,
            action_kind: "shell".into(),
            provider_id: String::new(),
        }).unwrap();
        assert!(verify_exact_admission(&kernel, &req_revoked, seat, agent).is_err());

        // 3. Valid enrolled key fingerprint passes.
        let req_valid = make_ask("valid");
        d.kernel_db().lock().record_approval_admission(&req_valid, &ApprovalAdmission {
            kind: AdmissionKind::EnrolledKey,
            principal_id: agent,
            performer_id: Some(agent),
            key_fingerprint: Some("fp-valid".into()),
            owner_id: Some(owner),
            context_id: seat,
            action_kind: "shell".into(),
            provider_id: String::new(),
        }).unwrap();
        assert!(verify_exact_admission(&kernel, &req_valid, seat, agent).is_ok());

        // 4. Demoted owner user key refuses.
        let req_owner = make_ask("owner");
        d.kernel_db().lock().record_approval_admission(&req_owner, &ApprovalAdmission {
            kind: AdmissionKind::OwnerUserKey,
            principal_id: owner,
            performer_id: Some(agent),
            key_fingerprint: Some("fp-user".into()),
            owner_id: Some(owner),
            context_id: seat,
            action_kind: "shell".into(),
            provider_id: String::new(),
        }).unwrap();
        assert!(verify_exact_admission(&kernel, &req_owner, seat, agent).is_ok());
        check.user_ok.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(verify_exact_admission(&kernel, &req_owner, seat, agent).is_err());

        // 5. KernelModel carrying a key fingerprint refuses.
        let req_model_fp = make_ask("model-fp");
        d.kernel_db().lock().record_approval_admission(&req_model_fp, &ApprovalAdmission {
            kind: AdmissionKind::KernelModel,
            principal_id: agent,
            performer_id: Some(agent),
            key_fingerprint: Some("fp-unexpected".into()),
            owner_id: Some(owner),
            context_id: seat,
            action_kind: "shell".into(),
            provider_id: String::new(),
        }).unwrap();
        assert!(verify_exact_admission(&kernel, &req_model_fp, seat, agent).is_err());

        // 6. OwnerUserKey acting in an agent-performed context (actor != performer) passes.
        check.user_ok.store(true, std::sync::atomic::Ordering::SeqCst);
        let req_owner_cross = {
            let db = d.kernel_db().lock();
            approval_ledger::ask::create_ask(db.conn_for_ledger(), &approval_ledger::types::NewAsk {
                context_id: seat.as_bytes().to_vec(),
                actor_id: owner.as_bytes().to_vec(),
                reviewer_id: owner.as_bytes().to_vec(),
                principal_id: owner.as_bytes().to_vec(),
                origin: approval_ledger::types::Origin::ShellGate,
                instance: Some("builtin.shell".into()),
                tool: Some("shell".into()),
                hook_id: None,
                description: "owner in agent seat".into(),
                statements: vec![],
                authorized_label: None,
                rc_run_id: None,
                expires_at: None,
                options: vec![],
                signals: vec![],
                cwd: None,
                exec_source: Some("true".into()),
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![],
            }).unwrap()
        };
        d.kernel_db().lock().record_approval_admission(&req_owner_cross, &ApprovalAdmission {
            kind: AdmissionKind::OwnerUserKey,
            principal_id: owner,
            performer_id: Some(agent),
            key_fingerprint: Some("fp-user".into()),
            owner_id: Some(owner),
            context_id: seat,
            action_kind: "shell".into(),
            provider_id: String::new(),
        }).unwrap();
        assert!(
            verify_exact_admission(&kernel, &req_owner_cross, seat, owner).is_ok(),
            "OwnerUserKey ask where actor ({owner:?}) != performer ({agent:?}) must verify"
        );
    }

    #[tokio::test]
    async fn transient_keyring_error_defers_without_burning_ask() {
        use crate::kj::test_helpers::test_dispatcher_persistent;
        use crate::kernel_db::{AdmissionKind, ApprovalAdmission};
        use approval_ledger::{ask::create_ask, decide::{Answerer, DecideInput, decide}, types::{NewAsk, Origin}};

        let d = Arc::new(test_dispatcher_persistent().await);
        d.set_self_arc();
        let kernel = d.kernel();
        kernel.broker().set_kj_dispatcher(&d).await;
        let owner = crate::kj::test_helpers::test_reviewer_principal();
        let reviewer = owner;
        let ctx = crate::kj::test_helpers::register_rooted_context(&d, Some("defer-ctx"), owner);
        d.kernel_db().lock().assign_test_review(ctx, Some(owner), Some(reviewer)).unwrap();
        kernel.blocks().create_document(ctx, crate::DocKind::Conversation, None).unwrap();

        struct BusyKeyring;
        impl crate::KeyAdmissionCheck for BusyKeyring {
            fn is_user_key(&self, _: PrincipalId, _: &str) -> Result<bool, String> {
                Err("auth.db is locked".into())
            }
            fn is_bound_key(&self, _: PrincipalId, _: &str) -> Result<bool, String> {
                Err("auth.db is locked".into())
            }
            fn is_enrolled_key(&self, _: PrincipalId, _: PrincipalId, _: &str) -> Result<bool, String> {
                Err("auth.db is locked".into())
            }
            fn is_agent_enrolled(&self, _: PrincipalId, _: PrincipalId) -> Result<bool, String> {
                Err("auth.db is locked".into())
            }
        }
        kernel.register_key_admission(Arc::new(BusyKeyring));

        let req = {
            let db = d.kernel_db().lock();
            let req = create_ask(db.conn_for_ledger(), &NewAsk {
                context_id: ctx.as_bytes().to_vec(),
                actor_id: owner.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(),
                principal_id: owner.as_bytes().to_vec(),
                origin: Origin::ShellGate,
                instance: Some("builtin.shell".into()),
                tool: Some("shell".into()),
                hook_id: None,
                description: "transient keyring".into(),
                statements: vec![],
                authorized_label: None,
                rc_run_id: None,
                expires_at: None,
                options: vec![],
                signals: vec![],
                cwd: None,
                exec_source: Some("true".into()),
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![],
            }).unwrap();
            db.record_approval_admission(&req, &ApprovalAdmission {
                kind: AdmissionKind::OwnerUserKey,
                principal_id: owner,
                performer_id: Some(owner),
                key_fingerprint: Some("fp-user".into()),
                owner_id: Some(owner),
                context_id: ctx,
                action_kind: "shell".into(),
                provider_id: String::new(),
            }).unwrap();
            decide(db.conn_for_ledger(), &req, DecideInput {
                allow: true,
                decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap();
            req
        };
        let answer = d.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == req).unwrap();
        let ask = ExecutableAsk { source: "true".into(), stdin: None, cwd: None, actor: owner, reviewer, denial: "no".into() };
        let stop = tokio_util::sync::CancellationToken::new();
        let action = act_on_executable_answer(kernel, ctx, owner, &answer, &ask, "rev", &stop).await;
        assert!(matches!(action, ExecAction::Deferred), "transient keyring error must defer, got {action:?}");
        assert!(
            approval_ledger::ask::redeemed_at(d.kernel_db().lock().conn_for_ledger(), &req).unwrap().is_none(),
            "transient keyring error must not burn the single-use ask"
        );
    }

    #[tokio::test]
    async fn hook_origin_shell_ask_verifies_mcp_call_action_kind() {
        use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
        use crate::kernel_db::{AdmissionKind, ApprovalAdmission};
        use approval_ledger::{ask::create_ask, decide::{Answerer, DecideInput, decide}, types::{NewAsk, Origin}};

        let d = Arc::new(test_dispatcher_persistent().await);
        d.set_self_arc();
        let kernel = d.kernel();
        kernel.broker().set_kj_dispatcher(&d).await;
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx = register_context(&d, Some("hook-action-kind"), None, actor);
        d.kernel_db().lock().assign_test_review(ctx, Some(actor), Some(reviewer)).unwrap();
        kernel.blocks().create_document(ctx, crate::DocKind::Conversation, None).unwrap();

        let req = {
            let db = d.kernel_db().lock();
            let req = create_ask(db.conn_for_ledger(), &NewAsk {
                context_id: ctx.as_bytes().to_vec(),
                actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(),
                principal_id: actor.as_bytes().to_vec(),
                origin: Origin::Hook,
                instance: Some("builtin.shell".into()),
                tool: Some("shell".into()),
                hook_id: Some("asks-on-shell".into()),
                description: "hook shell ask".into(),
                statements: vec![],
                authorized_label: None,
                rc_run_id: None,
                expires_at: None,
                options: vec![],
                signals: vec![],
                cwd: None,
                exec_source: Some("echo hook-ok".into()),
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![],
            }).unwrap();
            // `kj/gate.rs` records `mcp_call` for `Origin::Hook`.
            db.record_approval_admission(&req, &ApprovalAdmission {
                kind: AdmissionKind::KernelModel,
                principal_id: actor,
                performer_id: Some(actor),
                key_fingerprint: None,
                owner_id: None,
                context_id: ctx,
                action_kind: "mcp_call".into(),
                provider_id: String::new(),
            }).unwrap();
            decide(db.conn_for_ledger(), &req, DecideInput {
                allow: true,
                decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap();
            req
        };
        let answer = d.kernel_db().lock().undelivered_answers().unwrap().into_iter().find(|a| a.request_id == req).unwrap();
        let ask = ExecutableAsk { source: "echo hook-ok".into(), stdin: None, cwd: None, actor, reviewer, denial: "no".into() };
        let stop = tokio_util::sync::CancellationToken::new();
        let action = act_on_executable_answer(kernel, ctx, actor, &answer, &ask, "rev", &stop).await;
        assert!(
            matches!(action, ExecAction::Tell(ref seed) if seed.contains("approved and ran")),
            "Origin::Hook ask recorded with action_kind='mcp_call' must execute, got {action:?}"
        );
    }

    /// `approval_resume::run_delivery` is a process-lifetime daemon
    /// loop and runs on its own dedicated supervised task, holding zero
    /// `RuntimePool` permits across all three classes.
    #[tokio::test]
    async fn approval_delivery_holds_zero_runtime_pool_permits() {
        let kernel = Arc::new(Kernel::new_ephemeral_with_threads("delivery-zero-permits", 1).await);
        kernel.start_approval_delivery().unwrap();
        let depths = kernel.runtime_queue_depths();
        assert_eq!(depths.turn.reserved, 0, "approval delivery must hold zero Turn permits");
        assert_eq!(depths.burst.reserved, 0, "approval delivery must hold zero Burst permits");
        assert_eq!(depths.background.reserved, 0, "approval delivery must hold zero Background permits");
        let held: Result<Vec<_>, _> = (0..crate::runtime::worker::BURST_ADMISSION_CAPACITY)
            .map(|_| kernel.reserve_runtime_slot())
            .collect();
        assert!(
            held.is_ok(),
            "approval delivery must hold zero RuntimePool permits, so all {} Burst slots stay free: {:?}",
            crate::runtime::worker::BURST_ADMISSION_CAPACITY,
            held.err()
        );
        drop(held);
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}
