//! Review a staged commit without giving the hook shell access to the provider.

use std::sync::Arc;
use std::time::Duration;

use kaijutsu_types::{ContextId, PrincipalId};
use kaijutsu_types::kaishd::{
    COMMIT_FINGERPRINT_VERSION, CommitFingerprint, CommitRequest, InspectCommitReply, Profile,
    RunKaishRequest, commit_message,
};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::remote_run::{RemoteSubmission, authorize_project_shell};
use crate::Kernel;
use crate::execution::commit::plan_commit;
use crate::kernel_db::KernelDb;
use crate::mcp::{CallContext, Capability, InstanceId, servers::shell::ShellParams};

mod policy;

const UNAVAILABLE: &str = "commit inspection unavailable on this execution provider; nothing ran";
const CHANGED: &str = "commit review no longer matches this call or workspace; nothing ran. Submit the commit again.";
const INVALID: &str = "commit inspection returned incomplete or invalid evidence; nothing ran";

/// Only this witness travels with an ask. The staged lines, identities and
/// remote URLs stay out of the ledger, hooks and council evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Review {
    pub(crate) boot_id: [u8; 16],
    pub(crate) fingerprint: CommitFingerprint,
    pub(crate) inputs: [u8; 32],
    pub(crate) policy: [u8; 32],
}

fn inputs(
    context: ContextId, actor: PrincipalId, submission: &RemoteSubmission, request: &RunKaishRequest,
) -> Result<[u8; 32], String> {
    // A receipt is allocated only when the gate allows the operation. Nothing
    // else about the call, including unnamed exports, can change under review.
    let mut run = request.clone();
    run.op_id.clear();
    let project = submission.project.as_ref().map(|p| (
        p.workspace_id, p.admitted_revision, p.grant_id, p.operations,
        p.pinned_export.as_ref().map(|pin| (&pin.accepted_root, pin.accepted_profile)),
    ));
    let bytes = serde_json::to_vec(&("commit-inputs-v1", context, actor, &submission.binding, project, run))
        .map_err(|_| CHANGED.to_string())?;
    Ok(Sha256::digest(bytes).into())
}

pub(crate) fn check_inputs(
    context: ContextId, actor: PrincipalId, submission: &RemoteSubmission, request: &RunKaishRequest, review: Review,
) -> Result<(), String> {
    if review.fingerprint.version != COMMIT_FINGERPRINT_VERSION || review.fingerprint.digest == [0; 32]
        || review.inputs != inputs(context, actor, submission, request)?
    {
        return Err(CHANGED.into());
    }
    Ok(())
}

/// Both explicit bindings and projects need current authority. Call with the
/// same database guard that orders the enqueue against a revocation.
pub(crate) fn authorize(
    kernel: &Kernel, db: &KernelDb, context: ContextId, actor: PrincipalId, submission: &RemoteSubmission,
) -> Result<(), String> {
    authorize_project_shell(db, kernel.execution(), context, actor, false)?;
    if db.context_holder(context).map_err(|_| CHANGED)? != Some(actor)
        || !db.get_context_binding(context).map_err(|_| CHANGED)?.is_some_and(|binding| {
            binding.allows_tool(&InstanceId::new("builtin.shell"), "shell") && binding.allows(&Capability::Exec)
        })
        || RemoteSubmission::capture(db, context)?.as_ref() != Some(submission)
    {
        return Err(CHANGED.into());
    }
    if !kernel.execution().info_for_binding(&submission.binding).is_some_and(|i| i.profile == Profile::Exec) {
        return Err(UNAVAILABLE.into());
    }
    Ok(())
}

pub(crate) async fn inspect(
    kernel: &Arc<Kernel>, ctx: &CallContext, parsed: &ShellParams,
    statements: &[kaish_kernel::PlannedStatement], cancel: &CancellationToken,
) -> Result<Option<Review>, String> {
    let Some(plan) = crate::execution::commit::planned_commit(statements)? else { return Ok(None) };
    if parsed.run_in_background || parsed.stdin.is_some() {
        return Err("a guarded commit requires a foreground call without stdin; nothing ran".into());
    }
    if cancel.is_cancelled() { return Err("commit inspection canceled; nothing ran".into()); }
    let mode = parsed.remote_request_mode(kernel.timeouts())?;
    let context = ctx.inv.context_id.ok_or(CHANGED)?;
    let actor = ctx.inv.actor_id;
    let submission = RemoteSubmission::capture(&kernel.kernel_db().lock(), context)?.ok_or(CHANGED)?;
    if ctx.reviewed_shell_binding.as_ref() != Some(&submission.binding) { return Err(CHANGED.into()); }
    let request = CommitRequest {
        run: submission.request(uuid::Uuid::now_v7().to_string(), parsed.command.clone(), None, false, mode),
        dirs: plan.dirs,
        messages: plan.messages,
    };
    request.validate()?;
    let message = commit_message(&request.messages)?;
    let inputs = inputs(context, actor, &submission, &request.run)?;
    let budget = Duration::from_millis(request.run.timeout_ms).min(Duration::from_secs(30));
    let (boot_id, reply) = {
        let db = kernel.kernel_db().lock();
        let _admission = super::admission::ContextAdmission::acquire(&db, context).map_err(|_| CHANGED)?;
        authorize(kernel, &db, context, actor, &submission)?;
        let expected = submission.project.as_ref().and_then(|p| p.pinned_export.as_ref())
            .map(|pin| (pin.accepted_root.as_str(), pin.accepted_profile));
        kernel.execution().queue_inspect_commit(&submission.binding, request, expected).map_err(|_| UNAVAILABLE)?
    };
    let check = async {
        let InspectCommitReply::Inspected(evidence) = reply.await.map_err(|_| UNAVAILABLE)? else {
            // Provider diagnostics can include repository values. Do not
            // stringify them in a tool result or approval description.
            return Err("the provider could not inspect this commit; check the staged files, repository identity, hooks and signing settings. Nothing ran.".into());
        };
        evidence.validate().map_err(|_| INVALID)?;
        if evidence.message != message { return Err(INVALID.into()); }
        let policy = policy::check(kernel, ctx, &evidence, cancel).await?;
        Ok(Some(Review { boot_id, fingerprint: evidence.fingerprint, inputs, policy }))
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("commit inspection canceled; nothing ran".into()),
        result = tokio::time::timeout(budget, check) => result.map_err(|_| "commit inspection timed out; nothing ran")?,
    }
}

/// Re-plan even when the stored mode predates commit review. Neither a
/// missing witness on a commit nor a witness on other source is executable.
pub(crate) async fn verified_request(
    kernel: &Kernel, context: ContextId, actor: PrincipalId, submission: &RemoteSubmission,
    request: &RunKaishRequest, review: Option<Review>,
) -> Result<Option<CommitRequest>, String> {
    let (plan, review) = match (plan_commit(&request.program)?, review) {
        (None, None) => return Ok(None),
        (Some(plan), Some(review)) => (plan, review),
        _ => return Err(CHANGED.into()),
    };
    let commit = CommitRequest { run: request.clone(), dirs: plan.dirs, messages: plan.messages };
    commit.validate()?;
    check_inputs(context, actor, submission, request, review)?;
    if policy::stamp(kernel).await? != review.policy { return Err(CHANGED.into()); }
    Ok(Some(commit))
}
