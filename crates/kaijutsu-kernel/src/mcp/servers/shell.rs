//! Broker tools for contextual shell execution.
//!
//! `shell` permits mutation, with host execution separately controlled by the
//! context's Exec capability. `shell_readonly` selects structural read-only
//! execution. Each call uses `EmbeddedKaish::for_context`, shared with RPC,
//! rc, hooks, and editor commands.
//!
//! The instances are facade projections: `facade:shell` and
//! `facade:shell_readonly` govern visibility and dispatch without a second
//! grant. Each rc directory's rc selects its contexts' loadout.

#[cfg(test)]
use crate::runtime::command_result::shell_result_to_envelope;
use crate::runtime::command_result::shell_envelope_to_tool_result as envelope_result;
use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
use crate::runtime::embedded_kaish::{EmbeddedKaish, PreviewLimit};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::super::broker::Broker;
use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use crate::kj::yield_intent::{self, standalone_yield, YieldIntent};
use kaijutsu_types::RefusalKind;
use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};
#[cfg(test)]
use super::super::types::ToolContent;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellParams {
    /// kaish command to run in this context.
    pub command: String,
    /// Optional stdin fed to the first stdin-reading command (e.g. `jq '.name'`,
    /// `grep foo`, `patch`). Ignored if nothing reads stdin.
    #[serde(default)]
    pub stdin: Option<String>,
    /// Return immediately with an operation ID instead of waiting. Default
    /// `false` (waits for completion). Use `true` for long-running work, then
    /// collect results with `kj wait --operation '<id>'` (add `--timeout <secs>`
    /// for a short peek; `--timeout 0` polls once). `read_shell_operation`
    /// is not loaded by default: load it with
    /// `kj tool load 'read_shell_operation'` to page stdout and stderr.
    #[serde(default)]
    pub run_in_background: bool,
    /// With `run_in_background: true`: omitted keeps the legacy completion
    /// notice with output; explicit false suppresses the direct background
    /// notice; true requests a metadata-only wake (normal continuation limits
    /// apply; read output with `kj wait --operation '<id>'`). Gated approvals
    /// keep their existing eligibility.
    #[serde(default)]
    pub wake_on_completion: bool,
    /// Milliseconds a waiting command may run before being killed (default
    /// 600000, max 3600000). Use `run_in_background: true` for longer work.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl ShellParams {
    /// Decode a call's arguments, refusing any the shell would not run.
    fn decode(arguments: &serde_json::Value) -> McpResult<Self> {
        let parsed: Self = serde_json::from_value(arguments.clone()).map_err(McpError::InvalidParams)?;
        parsed.check_wake()?;
        Ok(parsed)
    }

    pub(crate) fn remote_request_mode(
        &self,
        policy: &kaijutsu_types::TimeoutPolicy,
    ) -> Result<crate::runtime::remote_run::RemoteRequestMode, String> {
        use crate::runtime::remote_run::RemoteRequestMode;
        let timeout = resolve_command_timeout(self.timeout_ms, policy)?;
        if self.run_in_background {
            return Ok(RemoteRequestMode::Background {});
        }
        let timeout_ms = std::num::NonZeroU64::new(timeout.as_millis() as u64)
            .filter(|_| timeout <= policy.shell_command_max)
            .ok_or("the foreground shell timeout is outside the configured limits")?;
        Ok(RemoteRequestMode::Foreground { timeout_ms })
    }

    /// A waiting call has no completion to wake for. Refuse the flag before
    /// anything is dispatched.
    fn check_wake(&self) -> McpResult<()> {
        if self.wake_on_completion && !self.run_in_background {
            return Err(McpError::InvalidParams(serde::de::Error::custom(
                "wake_on_completion requires run_in_background: true",
            )));
        }
        Ok(())
    }
}

/// One of the shells this kernel runs itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KernelShell {
    Writable,
    ReadOnly,
}

impl KernelShell {
    /// The shell an instance and tool name together, if any. A tool name alone
    /// proves nothing: any server can call its tool `shell`.
    pub(crate) fn named(instance: &str, tool: &str) -> Option<Self> {
        match (instance, tool) {
            (ShellServer::INSTANCE, ShellServer::TOOL) => Some(Self::Writable),
            (ShellServer::INSTANCE_READONLY, ShellServer::TOOL_READONLY) => Some(Self::ReadOnly),
            _ => None,
        }
    }
}

/// Check a kernel shell call before a hook opens an ask: the approval worker
/// needs valid arguments and a valid program. Other tools validate their own inputs.
pub(crate) fn check_before_ask(params: &KernelCallParams) -> McpResult<Option<ShellParams>> {
    if KernelShell::named(params.instance.as_str(), &params.tool).is_none() {
        return Ok(None);
    }
    let parsed = ShellParams::decode(&params.arguments)?;
    crate::kj::shell_gate::build_shell_gate_spec_with_stdin(&parsed.command, None).map_err(|error|
        McpError::InvalidParams(serde::de::Error::custom(format!("{error}\nNo ask was opened and nothing was run."))))?;
    Ok(Some(parsed))
}

const YIELD_NOT_SOLE_CALL: &str = "kj yield requires a sole foreground model shell call; nothing was run";

pub(crate) fn rejected(reason: &str) -> KernelToolResult {
    let mut env = ShellEnvelope::new(ShellStatus::Rejected);
    env.error = Some(reason.into());
    envelope_result(env)
}

/// Validate `ShellParams` JSON arguments before hooks run.
pub(crate) fn validate_shell_params(params: &KernelCallParams) -> McpResult<ShellParams> {
    ShellParams::decode(&params.arguments)
}

/// Execute a shell call on a context bound to a remote `kaijutsu-kaishd` provider.
///
/// Runs inside `ShellServer::call_tool` so `kj yield` retains its sole-call turn
/// semantics, standalone `kj` dispatches directly through `KjDispatcher` without
/// mounting host files, and whole workspace programs route to `kernel.execution()`.
async fn run_bound_shell(
    server: &ShellServer,
    dispatcher: &Arc<crate::kj::KjDispatcher>,
    params: &KernelCallParams,
    parsed: ShellParams,
    ctx: &CallContext,
    cancel: CancellationToken,
) -> McpResult<KernelToolResult> {
    let context = ctx.require_context()?;
    let kernel = dispatcher.kernel();
    let _admission = kernel.admit_context(context).map_err(McpError::Protocol)?;

    // 1. Handle standalone `kj yield` identically to unbound contexts.
    let yielding = match standalone_yield(&parsed.command) {
        None if yield_intent::in_source(&parsed.command) => {
            return Ok(rejected(
                "kj yield must be the whole command: one literal call with no pipe, redirect, \
                 background, flag before `yield` or other command; nothing was run",
            ));
        }
        None => None,
        Some(args) => match yield_intent::parse(&args) {
            Ok(intent) => {
                if let Some(reason) = server
                    .yield_refusal(&parsed, &intent, ctx, kernel, context, &cancel)
                    .await
                {
                    return Ok(rejected(reason));
                }
                Some(Ok(intent))
            }
            Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => Some(Err(e.to_string())),
            Err(e) => return Ok(rejected(&format!("kj yield: {e}"))),
        },
    };
    if let Some(yielding) = yielding {
        let mut env = ShellEnvelope::new(ShellStatus::Done);
        let intent = match yielding {
            Ok(intent) => intent,
            Err(help) => {
                env.stdout = help;
                return Ok(envelope_result(env));
            }
        };
        if matches!(intent, YieldIntent::Wake { .. }) {
            return Ok(rejected("kj yield --wake-on is unavailable in a remotely bound shell"));
        }
        let Some(sink) = ctx.yield_intent.as_ref() else {
            return Ok(rejected(YIELD_NOT_SOLE_CALL));
        };
        let mut staged = sink.lock();
        if staged.is_some() || cancel.is_cancelled() {
            return Ok(rejected("kj yield: duplicate or interrupted call"));
        }
        *staged = Some(intent);
        env.exit_code = Some(0);
        return Ok(envelope_result(env));
    }

    // 2. Gate it, as a kernel shell's submission is gated. What the provider
    // is sent is read first, so a change while the judge read is seen.
    let target = crate::execution::classify_bound_program(&parsed.command);
    let review = ctx.reviewed_commit.get().copied();
    if (review.is_some() || ctx.reviewed_shell_binding.is_some())
        && !matches!(target, crate::execution::ProgramTarget::Workspace)
    {
        return Ok(rejected("the reviewed workspace command changed; nothing ran"));
    }
    let remote = if matches!(target, crate::execution::ProgramTarget::Workspace) {
        let mode = match parsed.remote_request_mode(kernel.timeouts()).and_then(|mode| mode.with_review(review)) {
            Ok(mode) => mode,
            Err(reason) => return Ok(rejected(&reason)),
        };
        let db = dispatcher.kernel_db().lock();
        crate::runtime::remote_run::authorize_project_shell(&db, kernel.execution(), context, ctx.inv.actor_id, server.read_only)
            .map_err(McpError::Protocol)?;
        let pinned = crate::runtime::remote_run::RemoteSubmission::capture(&db, context)
            .map_err(McpError::Protocol)?
            .ok_or_else(|| McpError::Protocol("the context's execution binding was removed".into()))?;
        if ctx.reviewed_shell_binding.as_ref().is_some_and(|binding| binding != &pinned.binding) {
            return Ok(rejected("the reviewed execution binding changed; nothing ran"));
        }
        let Some(info) = kernel.execution().info_for_binding(&pinned.binding) else {
            return Ok(rejected("execution environment unavailable or generation mismatch"));
        };
        if let Some(review) = review {
            use crate::runtime::commit_guard;
            use kaijutsu_types::kaishd::Profile;
            if server.read_only || info.profile != Profile::Exec || info.boot_id != review.boot_id {
                return Ok(rejected("the reviewed execution provider changed; nothing ran. Send the command again."));
            }
            let request = pinned.request("shell-review".into(), parsed.command.clone(), parsed.stdin.clone(), false, mode);
            if let Err(reason) = commit_guard::check_inputs(context, ctx.inv.actor_id, &pinned, &request, review) {
                return Ok(rejected(&reason));
            }
        }
        Some((pinned, info, mode))
    } else {
        None
    };
    let needs_gate = matches!(target, crate::execution::ProgramTarget::KernelKj(_))
        || remote.as_ref().is_some_and(|(_, info, _)| info.profile == kaijutsu_types::kaishd::Profile::Exec);
    if !server.read_only && needs_gate {
        let remote_mode = remote.as_ref().map(|(_, _, mode)| *mode);
        let mut origin = server.model_shell_origin(&parsed, &ctx.inv);
        if let Err(answered) =
            server.gate_writable(dispatcher, params, &parsed, ctx, &cancel, context, &mut origin, remote_mode).await?
        {
            return Ok(answered);
        }
        if let Some((pinned, _, mode)) = &remote {
            let now = crate::runtime::remote_run::RemoteSubmission::capture(&dispatcher.kernel_db().lock(), context)
                .map_err(McpError::Protocol)?;
            let still_matches = if mode.review().is_some() {
                now.as_ref() == Some(pinned)
            } else {
                match (now.as_ref(), kaish_kernel::plan_program(&parsed.command)) {
                    (Some(now), Ok(planned)) => pinned.matches_for(now, &planned),
                    _ => now.as_ref() == Some(pinned),
                }
            };
            if !still_matches {
                return Ok(rejected(
                    "the execution binding, directory or variables changed since this was judged, so nothing ran. \
                     Send the command again to have it judged.",
                ));
            }
        }
    }

    match target {
        crate::execution::ProgramTarget::Refused(reason) => Ok(rejected(&reason)),
        crate::execution::ProgramTarget::KernelKj(argvs) => {
            if parsed.run_in_background {
                return Ok(rejected(
                    "background `kj` commands are not supported on a bound execution context",
                ));
            }
            if parsed.stdin.is_some() {
                return Ok(rejected(
                    "stdin on standalone `kj` commands is not supported on a bound execution context",
                ));
            }
            if server.read_only {
                for argv in &argvs {
                    if !matches!(
                        crate::kj::effect::classify(argv),
                        Ok(crate::kj::effect::Effect::Read)
                    ) {
                        return Ok(rejected(
                            "mutating `kj` command is not available in `shell_readonly`",
                        ));
                    }
                }
            }
            let mut inv = ctx.inv.clone();
            if let Some(origin) = server.bound_wait_shell_origin(&parsed, &inv, &argvs) {
                inv = inv.with_shell_origin(Some(origin));
            }
            let caller = crate::kj::KjCaller {
                cancel,
                ..crate::kj::KjCaller::new(inv)
            };
            let mut combined_out = String::new();
            let mut last_data = None;
            for mut argv in argvs {
                use crate::kj::{effect, parse};
                // Bound `kj` bypasses kaish's output flags. Only lift JSON
                // for reads; writes keep the exact argv the gate judged.
                let json = parse::has_flag(&argv, &["--json"])
                    && (server.read_only || matches!(effect::classify(&argv), Ok(effect::Effect::Read)));
                if json {
                    parse::strip_flag(&mut argv, &["--json"]);
                    if parse::verb_declares_json(&argv) {
                        let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
                        argv.insert(end, "--json".into());
                    }
                }
                match dispatcher.dispatch(&argv, &caller).await {
                    crate::kj::KjResult::Ok { message, data, .. } => {
                        let output = if json {
                            match &data {
                                Some(value) => value.to_string(),
                                None if !message.is_empty() => serde_json::Value::String(message).to_string(),
                                None => message,
                            }
                        } else {
                            message
                        };
                        if !combined_out.is_empty() && !combined_out.ends_with('\n') {
                            combined_out.push('\n');
                        }
                        combined_out.push_str(&output);
                        last_data = data;
                    }
                    other => return Ok(rejected(other.message())),
                }
            }
            let mut env = ShellEnvelope::new(ShellStatus::Done);
            env.exit_code = Some(0);
            env.stdout = combined_out;
            env.data = last_data;
            Ok(envelope_result(env))
        }
        crate::execution::ProgramTarget::Workspace => {
            let (pinned, info, mode) = remote.expect("the workspace branch validated its remote request");
            let binding = pinned.binding.clone();
            let actor = ctx.inv.actor_id;
            let read_only = server.read_only;
            if matches!(mode, crate::runtime::remote_run::RemoteRequestMode::Background {}) {
                let wake = crate::runtime::completion_notice::wake_on_completion_from_arguments(
                    &params.arguments,
                );
                let deliver_notice =
                    wake != crate::runtime::completion_notice::WakeOnCompletion::False;
                let receipt = crate::runtime::tool_command::create_background_operation_with(
                    kernel,
                    ctx,
                    &parsed.command,
                    wake,
                )
                .map_err(McpError::Protocol)?;

                let op_id = receipt.operation_id.clone();
                let req = pinned.request(
                    op_id.clone(),
                    parsed.command,
                    parsed.stdin,
                    server.read_only || info.profile == kaijutsu_types::kaishd::Profile::ReadOnly,
                    mode,
                );

                let task_cancel = CancellationToken::new();
                let cancel_trigger = task_cancel.clone();
                let exec_for_cancel = kernel.execution_arc();
                let binding_for_cancel = binding.clone();
                let op_id_for_cancel = op_id.clone();
                kernel.shell_operations().attach_remote_cancel(
                    &op_id,
                    Box::new(move || {
                        cancel_trigger.cancel();
                        tokio::spawn(async move {
                            let _ = exec_for_cancel
                                .cancel(&binding_for_cancel, &op_id_for_cancel)
                                .await;
                        });
                    }),
                );

                let bg_kernel = Arc::clone(kernel);
                let bg_binding = binding.clone();
                let bg_receipt = receipt.clone();
                let (ready, started) = tokio::sync::oneshot::channel();
                let job = tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = task_cancel.cancelled() => {
                            let _ = bg_kernel.execution().cancel(&bg_binding, &bg_receipt.operation_id).await;
                            Err(crate::execution::RunError::StreamClosed("canceled by caller".into()))
                        }
                        res = pinned.dispatch(&bg_kernel, context, actor, read_only, req, mode, None, Some(ready)) => res,
                    };

                    let mut env = crate::runtime::remote_run::reply_to_envelope(result);
                    env.operation_id = Some(bg_receipt.operation_id.clone());
                    env.block_id = Some(bg_receipt.output_block_id.to_key());

                    let rendered = kaijutsu_types::shell_envelope::join_streams(
                        &env.stdout,
                        &env.stderr,
                    );
                    let block_status = if env.status == ShellStatus::Done {
                        kaijutsu_types::Status::Done
                    } else {
                        kaijutsu_types::Status::Error
                    };
                    let _ = bg_kernel.blocks().edit_text(
                        bg_receipt.context_id,
                        &bg_receipt.output_block_id,
                        0,
                        &rendered,
                        0,
                    );
                    let _ = bg_kernel.blocks().set_status(
                        bg_receipt.context_id,
                        &bg_receipt.output_block_id,
                        block_status,
                    );
                    if let Err(err) = bg_kernel
                        .shell_operations()
                        .complete_remote(&bg_receipt.operation_id, env)
                    {
                        tracing::error!(
                            "remote background shell operation {} settlement failed: {err}",
                            bg_receipt.operation_id
                        );
                    } else if deliver_notice {
                        let shutdown = CancellationToken::new();
                        if let Err(err) = crate::runtime::completion_notice::deliver(
                            &bg_kernel,
                            &crate::runtime::completion_notice::Source::Shell(
                                bg_receipt.operation_id.clone(),
                            ),
                            &shutdown,
                        )
                        .await
                        {
                            tracing::error!(
                                "remote shell completion notification failed: {err}"
                            );
                        }
                    }
                });

                // A refusal between receipt creation and enqueue settles the
                // same operation. Never report that it started.
                if started.await.is_err() {
                    let _ = job.await;
                    let state = kernel.shell_operations().get(&receipt.operation_id, context).map_err(McpError::Protocol)?;
                    let env = state.and_then(|s| s.envelope).ok_or_else(|| McpError::Protocol(format!(
                        "could not confirm shell operation {}; check its receipt before retrying", receipt.operation_id,
                    )))?;
                    return Ok(envelope_result(env));
                }
                let mut running_env = ShellEnvelope::new(ShellStatus::Running);
                running_env.operation_id = Some(receipt.operation_id);
                running_env.block_id = Some(receipt.output_block_id.to_key());
                return Ok(envelope_result(running_env));
            }

            let op_id = uuid::Uuid::now_v7().to_string();
            let req = pinned.request(
                op_id.clone(),
                parsed.command,
                parsed.stdin,
                server.read_only || info.profile == kaijutsu_types::kaishd::Profile::ReadOnly,
                mode,
            );

            let reply = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // Dropping a guarded dispatch cancels only on its reviewed boot.
                    if mode.review().is_none() {
                        let _ = kernel.execution().cancel(&binding, &op_id).await;
                    }
                    Err(crate::execution::RunError::StreamClosed("canceled by caller".into()))
                }
                res = pinned.dispatch(kernel, context, actor, read_only, req, mode, None, None) => res,
            };
            let new_cwd = match &reply {
                Ok(kaijutsu_types::kaishd::RunKaishReply::Completed(outcome)) => Some(outcome.cwd.clone()),
                _ => None,
            };
            let mut env = crate::runtime::remote_run::reply_to_envelope(reply);
            if mode.persists_cwd(server.read_only) && let Some(new_cwd) = new_cwd.as_deref() {
                env.cwd = crate::runtime::remote_run::update_cwd_if_current(
                    &dispatcher.kernel_db().lock(),
                    context,
                    &pinned,
                    &info.workspace_root,
                    new_cwd,
                );
            }
            Ok(envelope_result(env))
        }
    }
}

/// The limit a waiting command runs under: the call's `timeout_ms`, or the
/// kernel's default. Zero, or more than the kernel's maximum, is refused
/// with the maximum rather than adjusted.
pub(crate) fn resolve_command_timeout(
    timeout_ms: Option<u64>,
    policy: &kaijutsu_types::TimeoutPolicy,
) -> Result<std::time::Duration, String> {
    let max_ms = policy.shell_command_max.as_millis() as u64;
    match timeout_ms {
        None => Ok(policy.shell_command_default),
        Some(0) => Err("timeout_ms must be at least 1".to_string()),
        Some(ms) if ms > max_ms => Err(format!(
            "timeout_ms {ms} is more than the maximum of {max_ms}; pass run_in_background: true for longer work"
        )),
        Some(ms) => Ok(std::time::Duration::from_millis(ms)),
    }
}

// Shared kaish syntax and discovery rules carried by both `shell` and
// `shell_readonly`. Anything specific to writable execution (PATH programs,
// script files, gate/guard) stays in the writable prefix so `shell_readonly`
// never contradicts itself.
const ABOUT_KAISH_CORE: &str = "The shell is kaish (会sh): familiar shell syntax \
     with a JSON data model. kaish parses the whole command before running any \
     of it; syntax errors fail without running.\n\n\
     Examples:\n\
     - `grep -rn 'fn foo(' src/ | head -n 40` — single-quote literals with \
     spaces or punctuation (anything outside letters, digits, and \
     `_ . - / @ + ^ ~`).\n\
     - `echo \"$DIR/out\"` — double-quote strings with variables.\n\
     - `find src -name '*.rs' --json | jq 'length'` — builtins (`cat`, `grep`, \
     `sed`, `awk`, `find`, `jq`, `glob`) run in-process and emit JSON with \
     `--json`.\n\n\
     Run `help` for topics, `help <command>` for one builtin, and `kj help` \
     for contexts, drift, forks, and boards.";

// What a model turn reads after a command (`ShellEnvelope::model_text`),
// with the preview limit of the context that lists the tool.
fn result_contract(limit: PreviewLimit) -> String {
    let kib = |bytes: usize| match bytes % 1024 {
        0 => format!("{}", bytes / 1024),
        _ => format!("{:.1}", bytes as f64 / 1024.0),
    };
    format!(
        "A call returns the command's output, then `[stderr]` and the stderr \
         text if there is any. Each bracketed line changes your next \
         step:\n\
         - `[exit N]`: the command failed.\n\
         - `[rejected: the program did not run]`: kaish refused it.\n\
         - `[running in the background: operation ID]`: \
          `kj wait --operation '<id>' --timeout '<secs>'` (0 polls); \
          a timeout exits 0, `running`.\n\
         - `[cwd now DIR]`\n\
         - `[warning: …]`: fix it first.\n\
         - `[output truncated: …]`: output over {} KiB keeps its first {} KiB \
         and last {} KiB. A `[cut: lines A-B, …]` line marks the gap and gives \
         the `sed -n` command that prints it from the full copy in `/v/cas`.\n\
         A command that printed nothing returns `[no output]`.",
        kib(limit.bytes()),
        kib(limit.head()),
        kib(limit.tail()),
    )
}

/// The tool description of `shell`, or of `shell_readonly` when `read_only`,
/// for a context whose preview limit is `limit`.
fn description(read_only: bool, limit: PreviewLimit) -> String {
    if !read_only {
        return format!(
            "Run a command in this context. Read-only `kj` commands and \
             statically allowed commands run immediately; other commands \
             (including kaish builtins, writes, and host commands on PATH) \
             pass the approval gate and bound guardian. Never wrap commands \
             in `sh -c`, `bash -c`, or `python3 -c` — write kaish directly, \
             or put multi-step work in a script file and load `shell_check` \
             (`kj tool load 'shell_check'`) to check it before you run \
             it.\n\n{ABOUT_KAISH_CORE}\n\n{}",
            result_contract(limit)
        );
    }
    // Read-only seats do not hold `shell`; keep the description self-consistent
    // without advertising PATH execution or script file creation.
    format!(
        "Run a READ-ONLY command in this context. Cannot modify files, run \
         host programs on PATH, or run mutating `kj` verbs, `curl`, `vi`, or \
         MCP tools. Use filesystem builtins (`cat`, `grep`, `find`, `glob`, \
         `sed`, `awk`, `jq`), read-only `git` (`git status`, `git diff`, \
         `git log`), `/v/docs`, and read-only `kj` commands. `which` locates \
         host programs on PATH without running them.\n\n{ABOUT_KAISH_CORE}\n\n{}",
        result_contract(limit)
    )
}

/// The writable shell's description, for the primer duplication guard.
#[cfg(test)]
pub(crate) fn tool_description() -> String {
    description(false, PreviewLimit::DEFAULT)
}

/// Broker server for `shell` or `shell_readonly`, selected at construction.
/// A weak broker reference avoids a cycle; each call constructs its own shell.
pub struct ShellServer {
    instance_id: InstanceId,
    /// The model-facing tool name: `shell` or `shell_readonly`.
    tool: &'static str,
    /// When true, materialize a read-only context kaish (no writes, no external
    /// commands; reads — incl. document views — still work).
    read_only: bool,
    broker: Weak<Broker>,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl ShellServer {
    /// The gate a writable model shell call passes, for a kernel shell and for
    /// a bound one. `Err` is the reply to send instead of running.
    #[allow(clippy::too_many_arguments)]
    async fn gate_writable(
        &self,
        dispatcher: &Arc<crate::kj::KjDispatcher>,
        params: &KernelCallParams,
        parsed: &ShellParams,
        ctx: &CallContext,
        cancel: &CancellationToken,
        context: kaijutsu_types::ContextId,
        shell_origin: &mut Option<crate::invocation::ShellOrigin>,
        remote_mode: Option<crate::runtime::remote_run::RemoteRequestMode>,
    ) -> McpResult<Result<crate::kj::gate::GateOutcome, KernelToolResult>> {
            // A submission that does not parse is refused here, before the
            // gate — a human is never asked to approve text that cannot be
            // rendered. `ShellGateBuildError` has exactly one variant and it
            // is `Parse`, so this is always the model's mistake to fix and
            // never a fault: it takes the same `is_error` channel a
            // post-gate rejection takes, not `McpError::Protocol`.
            let mut spec = match crate::kj::shell_gate::build_shell_gate_spec_with_stdin(&parsed.command, parsed.stdin.clone()) {
                Ok(spec) => spec,
                Err(e) => {
                    let mut env = ShellEnvelope::new(ShellStatus::Rejected);
                    env.error = Some(format!("{e} — nothing was run"));
                    return Ok(Err(envelope_result(env)));
                }
            };
            if remote_mode.and_then(|mode| mode.review()).is_some() {
                spec.exec_source = Some(parsed.command.clone());
            }
            spec.publishes_pair = ctx.publishes_pair || parsed.run_in_background;
            spec.tool_call = ctx.inv.tool_call;
            let caller = crate::kj::KjCaller {
                cancel: cancel.clone(),
                ..crate::kj::KjCaller::new(
                    ctx.inv.clone(),
                )
            };
            if let Some(origin) = shell_origin.as_mut() {
                origin.delivery = match crate::kj::drift::ActorPlan::capture(&dispatcher.kernel_db().lock(), &caller, &parsed.command) {
                    Ok(plan) => plan.map(Arc::new),
                    Err(why) => return Ok(Err(rejected(&format!("kj drift: {why}; nothing was sent")))),
                };
            }
            // The gate records a durable ask without waiting. The ask carries
            // the command, so the approval worker runs it once when it is
            // allowed; a retry of the same call does not.
            let gate_config =
                crate::kj::gate_policy::load_config(dispatcher.kernel().vfs(), dispatcher.kernel().kernel_db()).await;
            if let Some(plan) = shell_origin.as_ref().and_then(|origin| origin.delivery.as_ref()) {
                match &gate_config {
                    Ok(config) => {
                        if let Err(why) = plan.authorize(&dispatcher.kernel_db().lock(), &caller, config) {
                            return Ok(Err(rejected(&format!("kj drift: {why}; assignments need a standing allow, not approval replay. Nothing was sent."))));
                        }
                    }
                    Err(e) => {
                        return Ok(Err(rejected(&format!("kj drift: cannot check delivery policy ({e}); nothing was sent."))));
                    }
                }
            }
            let outcome = crate::kj::gate::run_gate_with_remote_mode(
                dispatcher.kernel(),
                &caller,
                spec,
                dispatcher.kernel().ledger_flows(),
                &gate_config,
                remote_mode,
            )
            .await;
            if !outcome.allowed() {
                // Every non-allowed outcome fails closed, and each carries
                // its own kind: a pending ask is waiting, a ledger fault is
                // broken, and a denial is somebody's decision. This gate has
                // no hook behind it, so the tool it guards is the subject.
                let kind = match outcome.verdict {
                    crate::kj::gate::GateVerdict::Pending => RefusalKind::Pending,
                    crate::kj::gate::GateVerdict::Unavailable => RefusalKind::GateUnavailable,
                    crate::kj::gate::GateVerdict::Denied => {
                        return Err(McpError::submission_denied(self.tool, outcome.ask, outcome.reason));
                    }
                    // Guarded by `!outcome.allowed()` directly above. Reaching
                    // here means `allowed()` and this match disagree about
                    // which verdict lets a call through.
                    crate::kj::gate::GateVerdict::Allowed => unreachable!(
                        "an allowed gate outcome reached the refusal path"
                    ),
                };
                if kind == RefusalKind::Pending && parsed.run_in_background {
                    let ask = outcome.ask.as_ref().expect("a pending gate outcome has an ask");
                    let wake = crate::runtime::completion_notice::wake_on_completion_from_arguments(&params.arguments);
                    crate::runtime::tool_command::create_operation_with_wake(
                        dispatcher.kernel(), ctx, &parsed.command, Some(&ask.request_id), wake,
                    ).map_err(McpError::Protocol)?;
                }
                if kind == RefusalKind::Pending && parsed.run_in_background {
                    let receipt = dispatcher.kernel().shell_operations().get_by_ask(
                        &outcome.ask.as_ref().expect("pending gate outcome has an ask").request_id,
                        context,
                    ).map_err(|error| McpError::Protocol(format!(
                        "load waiting shell operation: {error}"
                    )))?.expect("pending shell gate registered its operation");
                    let mut env = ShellEnvelope::new(ShellStatus::Waiting);
                    env.operation_id = Some(receipt.receipt.operation_id);
                    env.ask_id = outcome.ask.as_ref().map(|ask| ask.request_id.clone());
                    env.block_id = Some(receipt.receipt.output_block_id.to_key());
                    env.stderr = outcome.reason.clone();
                    if parsed.wake_on_completion {
                        env.stderr.push_str("\nwake_on_completion not armed: approval pending; check the operation receipt.");
                    }
                    return Ok(Err(envelope_result(env)));
                }
                return Err(McpError::refused_gate(kind, self.tool, outcome.ask.clone(), &outcome.reason));
            }
        Ok(Ok(outcome))
    }

    /// Why this call cannot end its turn, or `None` when it can. Checked
    /// before the gate and again before the request is staged.
    async fn yield_refusal(
        &self, params: &ShellParams, intent: &YieldIntent, ctx: &CallContext, kernel: &crate::Kernel,
        context: kaijutsu_types::ContextId, cancel: &CancellationToken,
    ) -> Option<&'static str> {
        if ctx.yield_intent.is_none() {
            return Some(YIELD_NOT_SOLE_CALL);
        }
        if self.read_only || params.run_in_background || params.stdin.is_some()
            || ctx.inv.turn.is_none() || ctx.inv.tool_call.is_none() || cancel.is_cancelled() {
            return Some("kj yield: expected a current foreground model call without stdin");
        }
        if matches!(intent, YieldIntent::Report { .. })
            && !crate::runtime::llm_stream::can_report_yield(kernel, context, ctx.inv.actor_id).await {
            return Some("kj yield: reports require builtin.turn:done");
        }
        None
    }

    /// Writable execution; the context's Exec capability controls subprocesses.
    pub const INSTANCE: &'static str = "builtin.shell";
    pub const TOOL: &'static str = "shell";
    /// Read-only execution; host subprocesses are disabled.
    pub const INSTANCE_READONLY: &'static str = "builtin.shell_readonly";
    pub const TOOL_READONLY: &'static str = "shell_readonly";

    /// The writable `shell` tool (gated by `facade:shell`).
    pub fn new(broker: Weak<Broker>) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self {
            instance_id: InstanceId::new(Self::INSTANCE),
            tool: Self::TOOL,
            read_only: false,
            broker,
            notif_tx,
        }
    }

    /// The read-only `shell_readonly` tool (gated by `facade:shell_readonly`).
    pub fn new_read_only(broker: Weak<Broker>) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self {
            instance_id: InstanceId::new(Self::INSTANCE_READONLY),
            tool: Self::TOOL_READONLY,
            read_only: true,
            broker,
            notif_tx,
        }
    }

    fn broker(&self) -> McpResult<Arc<Broker>> {
        self.broker.upgrade().ok_or_else(|| McpError::InstanceDown {
            instance: self.instance_id.clone(),
            reason: "broker dropped".to_string(),
        })
    }

    /// Whether this shell call may carry a kernel-bound model request origin.
    /// Only the real writable foreground model shell qualifies: read-only,
    /// background, replay, hook, rc and joined shells never claim an origin.
    fn model_shell_origin(
        &self,
        params: &ShellParams,
        inv: &crate::invocation::Invocation,
    ) -> Option<crate::invocation::ShellOrigin> {
        if self.read_only || params.run_in_background || params.stdin.is_some() { return None; }
        yield_intent::standalone_kj(&params.command)?;
        inv.bound_shell_origin()
    }

    // The bound dispatcher also accepts sequences of literal `kj` calls.
    // Only one valid wait can use the foreground handoff; do not carry the
    // gate's actor-delivery plan into this direct dispatch.
    fn bound_wait_shell_origin(
        &self,
        params: &ShellParams,
        inv: &crate::invocation::Invocation,
        argvs: &[Vec<String>],
    ) -> Option<crate::invocation::ShellOrigin> {
        let [argv] = argvs else { return None };
        // Match the argv after the bound read path lifts `--json`.
        if argv.iter().find(|word| word.as_str() != "--json")? != "wait" { return None; }
        let mut argv = argv.clone();
        crate::kj::parse::strip_flag(&mut argv, &["--json"]);
        crate::kj::parse_args::<crate::kj::wait::WaitArgs>("wait", &argv[1..]).ok()?;
        self.model_shell_origin(params, inv)
    }

}

#[async_trait]
impl McpServerLike for ShellServer {
    fn result_hook_owner(&self) -> super::super::server_like::ResultHookOwner {
        super::super::server_like::ResultHookOwner::Execution
    }

    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        // Listing never fails: the broker snapshots tools before the
        // dispatcher is wired, a listing made for no context describes the
        // default, and a call that cannot read the limit fails when it builds
        // its shell.
        let limit = match (self.broker()?.kj_dispatcher().await, ctx.inv.context_id) {
            (Some(dispatcher), Some(context)) => PreviewLimit::for_context(&dispatcher.kernel_db().lock(), context)
                .unwrap_or_else(|error| {
                    tracing::warn!(%context, %error, "reading the preview limit failed; describing the default");
                    PreviewLimit::DEFAULT
                }),
            _ => PreviewLimit::DEFAULT,
        };
        Ok(vec![KernelTool {
            instance: self.instance_id.clone(),
            name: self.tool.to_string(),
            description: Some(description(self.read_only, limit)),
            input_schema: tool_input_schema::<ShellParams>(),
        }])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let context = ctx.require_context()?;
        if params.tool != self.tool {
            return Err(McpError::ToolNotFound {
                instance: self.instance_id.clone(),
                tool: params.tool,
            });
        }
        let parsed = ShellParams::decode(&params.arguments)?;

        // The dispatcher supplies the same context policy, index, and block
        // source used by other runtime callers.
        let broker = self.broker()?;
        let dispatcher = broker
            .kj_dispatcher()
            .await
            .ok_or_else(|| McpError::InstanceDown {
                instance: self.instance_id.clone(),
                reason: "kj dispatcher not wired (Broker::set_kj_dispatcher)".to_string(),
            })?;

        let bound = {
            let db = dispatcher.kernel_db().lock();
            let unread = |e: crate::kernel_db::KernelDbError| McpError::Protocol(e.to_string());
            db.has_project(context).map_err(unread)? || db.execution_binding(context).map_err(unread)?.is_some()
        };
        if bound {
            return run_bound_shell(self, &dispatcher, &params, parsed, ctx, cancel).await;
        }
        if ctx.reviewed_commit.get().is_some() || ctx.reviewed_shell_binding.is_some() {
            return Ok(rejected("the reviewed execution binding was removed; nothing ran"));
        }

        // Refuse a yield that could not end this turn before the gate, so it
        // leaves no ask and no receipt. PreCall has already applied a deny.
        let yielding = match standalone_yield(&parsed.command) {
            None if yield_intent::in_source(&parsed.command) => {
                return Ok(rejected("kj yield must be the whole command: one literal call with no pipe, redirect, \
                    background, flag before `yield` or other command; nothing was run"));
            }
            None => None,
            Some(args) => match yield_intent::parse(&args) {
                Ok(intent) => {
                    if let Some(reason) = self.yield_refusal(&parsed, &intent, ctx, dispatcher.kernel(), context, &cancel).await {
                        return Ok(rejected(reason));
                    }
                    Some(Ok(intent))
                }
                Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => Some(Err(e.to_string())),
                Err(e) => return Ok(rejected(&format!("kj yield: {e}"))),
            },
        };

        // Reserve before the admission mint, the gate's ask, and the pending
        // path's receipt. A pending
        // call drops the slot unspent: it runs nothing until an answer
        // executes it.
        let slot = dispatcher.kernel().reserve_runtime_slot().map_err(McpError::Protocol)?;
        let admission = dispatcher.kernel().admit_context(context).map_err(McpError::Protocol)?;

        // Writable submissions pass the source-program gate. Read-only shells
        // enforce their policy structurally and do not need execution approval.
        // An approved writable submission carries the directory it authorized.
        let mut cwd_source = ShellCwd::Context;
        let mut check = crate::council::programs::RunCheck::default();
        let mut shell_origin = self.model_shell_origin(&parsed, &ctx.inv);
        if !self.read_only {
            let outcome = match self.gate_writable(&dispatcher, &params, &parsed, ctx, &cancel, context, &mut shell_origin, None).await? {
                Ok(outcome) => outcome,
                Err(answered) => return Ok(answered),
            };
            // Preserve the directory attached to the approval; current context
            // state may have changed while its reviewer was deciding.
            cwd_source = outcome.cwd;
            check = outcome.check;
        }

        if let Some(yielding) = yielding {
            let mut env = ShellEnvelope::new(ShellStatus::Done);
            let intent = match yielding {
                Ok(intent) => intent,
                Err(help) => {
                    env.stdout = help;
                    return Ok(envelope_result(env));
                }
            };
            // Authority or the turn may have changed while the gate decided.
            if let Some(reason) = self.yield_refusal(&parsed, &intent, ctx, dispatcher.kernel(), context, &cancel).await {
                return Ok(rejected(reason));
            }
            let intent = if let YieldIntent::Wake { since, expires_ms } = intent {
                let caller = crate::KjCaller::new(ctx.inv.clone());
                match crate::runtime::selection_wake::Interest::prepare(&dispatcher, &caller, &since, expires_ms).await {
                    Ok(interest) => {
                        env.data = Some(interest.preview());
                        env.stdout = interest.preview_text();
                        YieldIntent::PreparedWake(interest)
                    }
                    Err(error) => return Ok(rejected(&format!("kj yield: {error}"))),
                }
            } else { intent };
            let Some(sink) = ctx.yield_intent.as_ref() else { return Ok(rejected(YIELD_NOT_SOLE_CALL)) };
            let mut staged = sink.lock();
            if staged.is_some() || cancel.is_cancelled() {
                return Ok(rejected("kj yield: duplicate or interrupted call"));
            }
            *staged = Some(intent);
            env.exit_code = Some(0);
            return Ok(envelope_result(env));
        }

        let semantic_index = dispatcher.semantic_index();
        let block_source = dispatcher.block_source();
        let identity = ShellIdentity {
            requester: ctx.inv.principal_id, performer: ctx.inv.actor_id, reviewer: ctx.inv.reviewer_id,
            context: context, session: ctx.inv.session_id,
        };
        let shell_name = if self.read_only { "model-shell-ro" } else { "model-shell" };
        let shell_policy = if self.read_only { ShellPolicy::ReadOnly } else { ShellPolicy::Agent };
        let timeout = resolve_command_timeout(parsed.timeout_ms, dispatcher.kernel().timeouts())
            .map_err(|message| McpError::InvalidParams(serde::de::Error::custom(message)))?;
        // A foreground call's watchdog fills this at execution start with the
        // same deadline it sleeps until; `kj wait` clamps below that anchor.
        // Background calls are not bound by `timeout` and leave it empty.
        let shell_deadline: Option<crate::invocation::ShellDeadlineCell> =
            (!parsed.run_in_background).then(|| Arc::new(std::sync::OnceLock::new()));
        let built = EmbeddedKaish::for_context_with_origin(
            &dispatcher, shell_name, identity, shell_policy, cwd_source, semantic_index, block_source,
            shell_origin, shell_deadline.clone(),
        )
        .await;
        let kaish = built.map_err(|e| McpError::Protocol(format!("materialize context shell: {e}")))?;

        crate::runtime::tool_command::ToolCommand {
            slot, admission,
            kernel: dispatcher.kernel().clone(), broker, kaish, params, call: ctx.clone(),
            code: parsed.command, stdin: parsed.stdin, background: parsed.run_in_background, read_only: self.read_only,
            timeout, shell_deadline, check,
        }.execute(cancel).await
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::ContextShellRow;
    use crate::kj::test_helpers::{register_context, test_caller, test_dispatcher_persistent};
    use crate::mcp::binding::{Capability, ContextToolBinding};
    use crate::mcp::{InstancePolicy, KernelCallParams};
    use kaijutsu_types::{ContextId, PrincipalId, SessionId};

    #[test]
    fn yield_is_one_literal_statement_not_text_or_nested_syntax() {
        let args = standalone_yield("kj yield --inert --reason 'awaiting review'").unwrap();
        assert_eq!(args, ["--inert", "--reason", "awaiting review"]);
        for source in ["echo 'kj yield --done'", "kj yield --done | cat", "kj yield --done; true",
            "kj yield --done &", "kj yield --done > file", "echo $(kj yield --done)",
            "kj yield --inert --reason $reason", "if true; then kj yield --done; fi"] {
            assert!(standalone_yield(source).is_none(), "{source}");
        }
    }

    #[test]
    fn bound_shell_params_rejects_foreground_wake() {
        for arguments in [
            serde_json::json!({"command": "pwd"}),
            serde_json::json!({"command": "pwd", "run_in_background": false}),
            serde_json::json!({"command": "pwd", "run_in_background": false, "wake_on_completion": false}),
        ] {
            let params = KernelCallParams { arguments: arguments.clone(), ..call_write("pwd") };
            assert!(validate_shell_params(&params).is_ok(), "{arguments}");
        }
        let mut params = call_write("pwd");
        params.arguments["wake_on_completion"] = true.into();
        assert!(matches!(validate_shell_params(&params), Err(McpError::InvalidParams(_))));
    }

    /// Omitting `run_in_background` must deserialize to `false` — the model
    /// waits for completion unless it opts into a receipt for long-running
    /// work.
    #[test]
    fn shell_params_omitted_run_in_background_defaults_to_false() {
        let parsed: ShellParams =
            serde_json::from_value(serde_json::json!({"command": "echo hi"})).unwrap();
        assert!(!parsed.run_in_background, "omitting run_in_background must wait for completion by default");
    }

    /// The retired `foreground` flag must be refused loudly, not silently
    /// ignored — `foreground: false` used to mean "run in the background",
    /// and ignoring it would run long work in the foreground instead.
    #[test]
    fn shell_params_rejects_the_retired_foreground_flag() {
        let error = serde_json::from_value::<ShellParams>(
            serde_json::json!({"command": "echo hi", "foreground": false}),
        ).unwrap_err();
        assert!(error.to_string().contains("run_in_background"), "{error}");
    }

    #[tokio::test]
    async fn emitted_shell_tools_do_not_advertise_compose_draft() {
        let ctx = CallContext::new(
            PrincipalId::new(), ContextId::new(), SessionId::new(),
            kaijutsu_types::KernelId::new(),
        );
        let (broker, _d) = wired().await;
        for server in [ShellServer::new(Arc::downgrade(&broker)), ShellServer::new_read_only(Arc::downgrade(&broker))] {
            let tools = server.list_tools(&ctx).await.unwrap();
            assert_eq!(tools.len(), 1);
            let tool = &tools[0];
            let description = tool.description.as_deref().unwrap();
            assert!(!description.contains("/v/input"), "{}: {description}", tool.name);
            assert!(!tool.input_schema.to_string().contains("/v/input"));
            let wake = &tool.input_schema["properties"]["wake_on_completion"];
            assert_eq!(wake["type"], "boolean");
            assert_eq!(wake["default"], false);
            if tool.name == ShellServer::TOOL_READONLY {
                assert!(!description.contains("script file"), "read-only shell must not suggest writing script files: {description}");
                assert!(description.contains("git status"), "read-only shell should advertise read-only git: {description}");
            } else {
                assert!(description.contains("shell_check"), "writable shell should advertise shell_check: {description}");
                assert!(description.contains("sh -c"), "writable shell should warn against sh -c wrappers: {description}");
            }
            println!("{} description: {description}\nschema: {}", tool.name, tool.input_schema);
        }
    }

    /// `shell_check` and `read_shell_operation` ride with `facade:shell` but
    /// are not loaded by default; the shell names the command that loads one.
    #[test]
    fn unloaded_shell_helpers_name_the_load_command() {
        let text = description(false, PreviewLimit::DEFAULT);
        assert!(text.contains("kj tool load 'shell_check'"), "{text}");
        let schema = tool_input_schema::<ShellParams>();
        let background = schema["properties"]["run_in_background"]["description"].as_str().unwrap();
        assert!(
            background.contains("read_shell_operation")
                && background.contains("kj tool load 'read_shell_operation'"),
            "{background}"
        );
    }

    /// The description names every fact line a model turn reads after a
    /// command's output (`ShellEnvelope::model_text`), so the two cannot drift.
    #[test]
    fn the_description_names_the_facts_a_turn_reads() {
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
        let mut error = ShellEnvelope::new(ShellStatus::Error);
        error.exit_code = Some(2);
        let mut running = ShellEnvelope::new(ShellStatus::Running);
        running.operation_id = Some("ID".into());
        for (env, fact) in [(error, "[exit 2]"), (ShellEnvelope::new(ShellStatus::Rejected), "[rejected: the program did not run]"),
            (running, "[running in the background: operation ID]")]
        {
            assert!(env.model_text("").contains(fact), "model_text no longer writes {fact}");
        }
        assert_eq!(ShellEnvelope::new(ShellStatus::Done).model_text(""), "[no output]");
        let mut both = ShellEnvelope::new(ShellStatus::Done);
        both.stdout = "out".into();
        both.stderr = "err".into();
        assert_eq!(both.readable_output(), "out\n[stderr]\nerr");
        for text in [description(false, PreviewLimit::DEFAULT), description(true, PreviewLimit::DEFAULT)] {
            for fact in ["`[exit N]`", "`[rejected: the program did not run]`", "`[running in the background: operation ID]`",
                "`[output truncated: …]`", "`[cut: lines A-B, …]`", "`[cwd now DIR]`", "`[stderr]`", "`[no output]`"]
            {
                assert!(text.contains(fact), "missing {fact}: {text}");
            }
            let limit = format!("over {} KiB", PreviewLimit::DEFAULT.bytes() / 1024);
            assert!(text.contains(&limit), "the description states the preview limit: {text}");
        }
    }

    /// One short statement per flavour: every request carries it.
    #[test]
    fn descriptions_stay_short_and_carry_the_kaijutsu_facts() {
        let text = &description(false, PreviewLimit::DEFAULT);
        assert!(text.len() < 1800, "{} chars: {text}", text.len());
        assert!(text.contains("in this context") && text.contains("`kj help`"), "{text}");
        assert!(text.contains("familiar shell syntax with a JSON data model"), "{text}");
        // kaish refuses a program that does not parse, before any of it runs.
        // The details live in `help`.
        assert!(text.contains("syntax errors fail without running"), "{text}");
        assert!(text.contains("`help <command>`") && text.contains("script file"), "{text}");
        assert!(text.contains("glob") && text.contains("`--json`"), "{text}");
        let ro_text = &description(true, PreviewLimit::DEFAULT);
        // kaish is described by what it is, never by comparison to another shell.
        // Naming the `bash -c` wrapper to forbid it is not a comparison.
        for description in [text, ro_text] {
            let lower = description.to_lowercase().replace("`bash -c`", "");
            for other in ["bash", "zsh", "posix", "bourne", "fish"] {
                assert!(!lower.contains(other), "names {other}: {description}");
            }
        }
        assert!(ro_text.len() < 2300, "{} chars: {ro_text}", ro_text.len());
        assert!(ro_text.contains("Cannot modify files") && ro_text.contains("/v/docs"), "{ro_text}");
        assert!(!ro_text.contains("`shell`") && ro_text.contains("`which` locates host programs on PATH"), "{ro_text}");
    }

    /// Fractional preview sizes print decimal KiB, lengthening the limit
    /// sentence slightly; every supported size must still fit the guard.
    #[test]
    fn descriptions_fit_under_1800_chars_at_every_preview_size() {
        for kib in PreviewLimit::MIN_KIB..=PreviewLimit::MAX_KIB {
            let limit = PreviewLimit::from_kib(kib as usize);
            let writable = description(false, limit);
            assert!(
                writable.len() < 1800,
                "{kib} KiB: {} chars: {writable}",
                writable.len()
            );
            let read_only = description(true, limit);
            assert!(
                read_only.len() < 2300,
                "{kib} KiB read-only: {} chars: {read_only}",
                read_only.len()
            );
        }
    }

    /// An `Arc<KjDispatcher>` wired into a fresh broker with BOTH the writable
    /// and read-only `ShellServer`s registered — the runtime shape
    /// (`set_self_arc` + `set_kj_dispatcher`), so facade gating across the two
    /// can be exercised together.
    async fn wired() -> (Arc<Broker>, Arc<crate::kj::KjDispatcher>) {
        let d = Arc::new(test_dispatcher_persistent().await);
        d.set_self_arc();
        let broker = Arc::new(Broker::new());
        broker.set_kj_dispatcher(&d).await;
        broker
            .register(
                Arc::new(ShellServer::new(Arc::downgrade(&broker))),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register(
                Arc::new(ShellServer::new_read_only(Arc::downgrade(&broker))),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        (broker, d)
    }

    /// Params targeting the read-only `shell_readonly` tool (`ExternalExec::Deny`).
    fn call(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE_READONLY),
            tool: ShellServer::TOOL_READONLY.to_string(),
            arguments: serde_json::json!({ "command": command, "run_in_background": false }),
        }
    }

    /// Params targeting the writable `shell` tool (in-kernel `ExternalExec::Deny`;
    /// external commands run through a bound `kaijutsu-kaishd` provider).
    fn call_write(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE),
            tool: ShellServer::TOOL.to_string(),
            arguments: serde_json::json!({ "command": command, "run_in_background": false }),
        }
    }

    /// Explicit background calls — `run_in_background: true` — distinct from
    /// `call`/`call_write`'s explicit wait.
    fn call_async(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE_READONLY),
            tool: ShellServer::TOOL_READONLY.to_string(),
            arguments: serde_json::json!({ "command": command, "run_in_background": true }),
        }
    }

    fn call_write_async(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE),
            tool: ShellServer::TOOL.to_string(),
            arguments: serde_json::json!({ "command": command, "run_in_background": true }),
        }
    }

    /// Params with no `run_in_background` key at all — the omission a caller
    /// hits under the default (`ShellParams`'s `#[serde(default)]`), distinct
    /// from `call_async`'s explicit opt-in.
    fn call_omitted(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE_READONLY),
            tool: ShellServer::TOOL_READONLY.to_string(),
            arguments: serde_json::json!({ "command": command }),
        }
    }

    /// The sandbox posture: every uncovered statement is allowed without an
    /// ask, for tests whose subject is what happens after the gate.
    async fn allow_uncovered(d: &crate::kj::KjDispatcher) {
        use crate::vfs::VfsOps;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nuncovered = \"allow\"\n").await.unwrap();
    }

    /// An approved `shell` ask runs in the approval worker, never in
    /// the caller's retry: the retry is refused and the answer stays for the
    /// worker.
    fn assert_retry_leaves_it_to_the_worker(err: &McpError) {
        assert!(err.is_refusal(RefusalKind::GateUnavailable), "{err:?}");
        assert!(err.to_string().contains("approval worker"), "{err}");
    }

    /// `shell` is gated, and `run_gate` never waits: a test that calls
    /// it synchronously gets `Pending`/`GatePending` back immediately, with
    /// nothing run, and a durable ask already sitting in the ledger. Answer
    /// that ask directly — no poll loop, no spawned task — the way a human
    /// running `kj ledger allow` would from another shell.
    fn answer_pending_ask(
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        allow: bool,
    ) -> String {
        let db = db.lock();
        let conn = db.conn_for_ledger();
        let row = approval_ledger::ask::list_pending(conn)
            .unwrap()
            .into_iter()
            .next()
            .expect("the gate must have left exactly one pending ask");
        let reviewer = row.reviewer_id.as_deref().expect("test ask has a reviewer");
        approval_ledger::claim::claim(conn, &row.request_id, reviewer).unwrap();
        approval_ledger::decide::decide(
            conn,
            &row.request_id,
            approval_ledger::decide::DecideInput {
                allow,
                decided_by: Some(approval_ledger::decide::Answerer {
                    principal: reviewer,
                    context: Some(b"another-seat"),
                }),
                decided_option: Some(if allow { "allow_once" } else { "deny" }),
                remember_scope: None,
                auto_reason: None,
            },
        )
        .unwrap();
        row.request_id
    }

    /// End-to-end through `broker.call_tool`: `facade:shell_readonly` alone
    /// (no `*`, no instance grant) lets the model run a command through the
    /// read-only tool.
    #[tokio::test]
    async fn facade_shell_runs_a_command_through_the_broker() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx_id = register_context(&d, Some("sh"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));
        let result = broker
            .call_tool(call("echo hello-shell"), &cc, CancellationToken::new())
            .await
            .expect("shell call should succeed");

        assert!(!result.is_error, "echo should not be an error");
        let out = body_of(&result)["stdout"].as_str().unwrap_or_default().to_string();
        assert!(out.contains("hello-shell"), "stdout missing, got: {out:?}");
    }

    const PRICE_PREVIEW_CSV: &str = concat!(
        "provider,model,meter,unit,per,rate,from,source\n",
        "local,small,input,usd,1000000,2.5,,rate card\n",
        "local,small,output,usd,1000000,4,,rate card\n",
        "local,,tool:lookup,usd,1,0.02,,\"rate card, page 2\"\n",
    );
    const PRICE_PREVIEW_COMMAND: &str = "kj price import '-' --dry-run";

    async fn price_preview_rig() -> (Arc<Broker>, Arc<crate::kj::KjDispatcher>) {
        let (broker, d) = wired().await;
        // Shell dispatch and `kj` must see the same binding. The bare broker
        // only caches set_binding, leaving the context fixture's DB grants.
        broker.set_db(d.kernel_db().clone()).await;
        crate::test_backends::backend(&d.kernel_db().lock(), "local", "openai", Some("https://api.example/v1"), None, None, true);
        (broker, d)
    }

    async fn price_preview_performer(
        broker: &Arc<Broker>, d: &crate::kj::KjDispatcher, facade: &str, cap: Option<Capability>,
    ) -> CallContext {
        let principal = PrincipalId::new();
        let ctx = crate::kj::test_helpers::register_rooted_context(d, Some(facade), principal);
        d.block_store().load_one_from_db(ctx).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade(facade.into()));
        if let Some(cap) = &cap {
            binding.grant(cap.clone());
        }
        broker.set_binding(ctx, binding).await.unwrap();
        {
            let db = d.kernel_db().lock();
            assert_eq!(db.get_context(ctx).unwrap().unwrap().performer, Some(principal));
            assert!(!db.get_character(principal).unwrap().unwrap().is_live_root());
            let effective = db.get_context_binding(ctx).unwrap().unwrap();
            for checked in [Capability::House, Capability::Catalog, Capability::ConfigWrite] {
                assert_eq!(effective.allows(&checked), cap.as_ref() == Some(&checked), "{checked:?}");
            }
        }
        CallContext::new(principal, ctx, SessionId::new(), d.kernel_id())
    }

    fn price_preview_params(mut params: KernelCallParams, csv: &str) -> KernelCallParams {
        params.arguments["stdin"] = csv.into();
        params
    }

    #[tokio::test]
    async fn price_import_stdin_previews_without_writing() {
        use crate::kernel_db::{NewModelPrice, NewToolPrice};
        use crate::vfs::VfsOps;
        let (broker, d) = price_preview_rig().await;
        let history = {
            let db = d.kernel_db().lock();
            db.insert_prices(&[NewModelPrice {
                provider: "local".into(), model: "small".into(), effective_from: 1,
                input: 3_000_000, output: 4_000_000, cache_read: Some(300_000),
                cache_write_5m: None, cache_write_1h: None, source: "previous rates".into(), set_by: None,
            }], &[NewToolPrice {
                provider: "local".into(), tool: "lookup".into(), effective_from: 1,
                per_call: 10_000, source: "previous rates".into(), set_by: None,
            }]).unwrap();
            (db.list_model_prices(None).unwrap(), db.list_tool_prices(None).unwrap())
        };
        d.kernel().mount("/work", crate::vfs::MemoryBackend::new()).await;
        d.kernel().vfs().write_all(std::path::Path::new("/work/prices.csv"), PRICE_PREVIEW_CSV.as_bytes()).await.unwrap();

        let catalog = price_preview_performer(&broker, &d, "shell", Some(Capability::Catalog)).await;
        let house = price_preview_performer(&broker, &d, "shell_readonly", Some(Capability::House)).await;
        let file = broker.call_tool(call_write("kj price import '/work/prices.csv' --dry-run"),
            &catalog, CancellationToken::new()).await.unwrap();
        assert!(!file.is_error, "file preview control: {file:?}");
        let expected = body_of(&file);
        let stdout = expected["stdout"].as_str().unwrap();
        assert!(stdout.contains("input $3.00 -> $2.50  cache_read $0.30 -> unknown"), "{stdout}");
        assert!(stdout.contains("local tool lookup  $0.01 -> $0.02 per call"), "{stdout}");
        assert!(stdout.contains("2 would change (dry run, nothing written), 0 unchanged"), "{stdout}");
        assert_eq!(expected["data"], serde_json::json!(["local/small", "local tool lookup"]));

        for (params, cc) in [(call_write(PRICE_PREVIEW_COMMAND), &catalog), (call(PRICE_PREVIEW_COMMAND), &house)] {
            let result = broker.call_tool(price_preview_params(params, PRICE_PREVIEW_CSV), cc,
                CancellationToken::new()).await.unwrap();
            assert!(!result.is_error, "stdin preview should produce the file preview: {result:?}");
            let body = body_of(&result);
            assert_eq!(body["exit_code"], 0);
            assert_eq!(body["stdout"], expected["stdout"]);
            assert_eq!(body["data"], expected["data"]);
        }
        let piped = broker.call_tool(call("cat '/work/prices.csv' | kj price import '-' --dry-run"),
            &house, CancellationToken::new()).await.unwrap();
        assert!(!piped.is_error, "piped preview should produce the file preview: {piped:?}");
        assert_eq!(body_of(&piped)["stdout"], expected["stdout"]);

        let db = d.kernel_db().lock();
        assert_eq!(history, (db.list_model_prices(None).unwrap(), db.list_tool_prices(None).unwrap()));
        assert!(approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn price_import_stdin_refuses_invalid_sources() {
        let (broker, d) = price_preview_rig().await;
        let cc = price_preview_performer(&broker, &d, "shell", Some(Capability::Catalog)).await;
        let malformed = PRICE_PREVIEW_CSV.replace("input,usd", "input,eur");
        let past = PRICE_PREVIEW_CSV.replace("1,0.02,,", "1,0.02,1000,");
        let limit = format!("{PRICE_PREVIEW_CSV}{}", "\n".repeat(64 * 1024 - PRICE_PREVIEW_CSV.len()));
        let oversize = format!("{limit}\n");
        let result = broker.call_tool(price_preview_params(call_write(PRICE_PREVIEW_COMMAND), &limit),
            &cc, CancellationToken::new()).await.unwrap();
        assert!(!result.is_error && streams_of(&result).contains("2 would change"), "{result:?}");
        for (command, input, expected) in [
            (PRICE_PREVIEW_COMMAND, None, "stdin"),
            (PRICE_PREVIEW_COMMAND, Some(""), "stdin"),
            (PRICE_PREVIEW_COMMAND, Some(malformed.as_str()), "unit 'eur'"),
            (PRICE_PREVIEW_COMMAND, Some(past.as_str()), "--backdate"),
            (PRICE_PREVIEW_COMMAND, Some(oversize.as_str()), "64 KiB"),
            ("kj price import '/work/missing.csv' --dry-run", Some(PRICE_PREVIEW_CSV), "/work/missing.csv"),
        ] {
            let mut params = call_write(command);
            if let Some(csv) = input {
                params = price_preview_params(params, csv);
            }
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            assert!(result.is_error && streams_of(&result).contains(expected), "{command}: {result:?}");
        }
        let result = broker.call_tool(price_preview_params(call_write("kj price import '-' --dry-run --backdate"), &past),
            &cc, CancellationToken::new()).await.unwrap();
        assert!(!result.is_error && streams_of(&result).contains("(from 1000)"), "{result:?}");

        // Let the writable invocation reach the handler, where even a catalog
        // caller must name a file to make a live import.
        allow_uncovered(&d).await;
        let result = broker.call_tool(price_preview_params(call_write("kj price import '-'"), PRICE_PREVIEW_CSV),
            &cc, CancellationToken::new()).await.unwrap();
        assert!(result.is_error && streams_of(&result).contains("--dry-run"), "{result:?}");
        let db = d.kernel_db().lock();
        assert!(db.list_model_prices(None).unwrap().is_empty());
        assert!(db.list_tool_prices(None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn price_import_stdin_requires_price_grant() {
        let (broker, d) = price_preview_rig().await;
        let cc = price_preview_performer(&broker, &d, "shell_readonly", None).await;
        for params in [call("kj price list"), price_preview_params(call(PRICE_PREVIEW_COMMAND), PRICE_PREVIEW_CSV)] {
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            assert!(result.is_error && streams_of(&result).contains("not part of this context's work"), "{result:?}");
        }
    }

    #[tokio::test]
    async fn price_import_stdin_is_documented_in_leaf_help() {
        let (broker, d) = price_preview_rig().await;
        let cc = price_preview_performer(&broker, &d, "shell_readonly", Some(Capability::House)).await;
        let result = broker.call_tool(call("kj price import --help"), &cc, CancellationToken::new()).await.unwrap();
        assert!(!result.is_error, "{result:?}");
        let help = streams_of(&result);
        assert!(help.contains("`-`") && help.contains("64 KiB") && help.contains("stdin")
            && help.contains("requires --dry-run"), "{help}");
    }

    #[tokio::test]
    async fn board_ping_cannot_use_a_board_allow_to_bypass_a_ping_deny() {
        use crate::kj::test_helpers::register_rooted_context;
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nuncovered = 'allow'\nallow = ['kj board post', 'kj board reply']\ndeny = ['kj ping']\n").await.unwrap();
        let writer = PrincipalId::new();
        let ctx = register_rooted_context(&d, Some("writer"), writer);
        let target = register_rooted_context(&d, Some("reader"), PrincipalId::new());
        d.block_store().load_one_from_db(target).unwrap();
        crate::kj::test_helpers::insert_text_block(&d, target, "seed");
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx, binding).await.unwrap();
        let cc = CallContext::new(writer, ctx, SessionId::new(), d.kernel_id());
        let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
        for source in [
            "kj board post . --title Ready --ping reader first",
            "kj board reply './ready' --ping reader second",
            "option='--ping'; kj board post . --title Ready $option reader first",
        ] {
            let err = broker.call_tool(call_write(source), &cc, CancellationToken::new()).await.unwrap_err();
            assert!(err.is_refusal(RefusalKind::Denied), "{source}: {err:?}");
        }
        assert!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().board_id.is_none());
        assert_eq!(d.block_store().block_snapshots(target).unwrap().len(), 1);
        assert!(requested.try_recv().is_none());
    }

    #[tokio::test]
    async fn human_only_refuses_actor_assignments_even_with_a_standing_allow() {
        use crate::kj::test_helpers::{install_rc_script_file, perform_with_rc_dir, register_rooted_context};
        let (broker, d) = wired().await;
        install_rc_script_file(&d, "/config/kernel/gate.toml", "[global]\nallow = ['kj drift push']\n").await;
        let sender = register_rooted_context(&d, Some("sender"), PrincipalId::new());
        let worker = register_rooted_context(&d, Some("worker"), PrincipalId::new());
        let cc = actor_caller(&broker, &d, sender).await;
        d.kernel_db().lock().in_transaction(|tx| tx.start_actor_instance(worker)).unwrap();
        d.block_store().load_one_from_db(worker).unwrap();
        perform_with_rc_dir(&d, worker, "private");
        install_rc_script_file(&d, "/config/rc/private/rc.toml", "[input]\nhuman_only = true\n").await;
        let result = broker.call_tool(call_write("kj drift push worker --assign 'review'"), &cc, CancellationToken::new()).await.unwrap();
        assert!(result.is_error && body_of(&result).to_string().contains("human_only"), "{}", body_of(&result));
        assert!(d.kernel_db().lock().actor_assignments(&cc.inv).unwrap().is_empty());
    }

    #[tokio::test]
    async fn actor_delivery_crosses_the_gated_shell_as_one_literal_call() {
        use crate::kj::test_helpers::register_rooted_context;
        use crate::vfs::VfsOps;
        use kaijutsu_types::BlockKind;
        let (broker, d) = wired().await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"kj drift push\"]\n").await.unwrap();
        let sender = register_rooted_context(&d, Some("sender"), PrincipalId::new());
        let worker = register_rooted_context(&d, Some("worker"), PrincipalId::new());
        let mut cc = actor_caller(&broker, &d, sender).await;
        d.kernel_db().lock().in_transaction(|tx| tx.start_actor_instance(worker)).unwrap();
        d.block_store().load_one_from_db(worker).unwrap();
        let command = "kj drift push 'worker' --assign --reply-to . 'review this'";
        let drifts = || d.block_store().block_snapshots(worker).unwrap().into_iter()
            .filter(|b| b.kind == BlockKind::Drift).collect::<Vec<_>>();
        let result = broker.call_tool(call_write(command), &cc, CancellationToken::new()).await.unwrap();
        let response = body_of(&result);
        let received = drifts();
        assert_eq!(received.len(), 1, "{response}");
        assert!(received[0].content.starts_with("[assignment "), "{response}: {:?}", received[0].content);
        assert!(received[0].content.ends_with("]\nreview this"));
        assert!(response["stdout"].as_str().unwrap().contains("delivered"), "{response}");
        for source in [
            "kj drift push worker --assign --reply-to worker 'wrong route'",
            "kj drift push worker --assign --stage 'no staging'",
            "kj drift push worker --assignment nope 'not a reply'",
            "kj drift push worker --assign 'before'; kj drift push worker --assign 'after'",
        ] {
            let result = broker.call_tool(call_write(source), &cc, CancellationToken::new()).await.unwrap();
            assert!(result.is_error, "{source}: {}", body_of(&result));
            assert_eq!(drifts().len(), 1, "{source}");
        }
        cc.inv.continuation = None;
        let result = broker.call_tool(call_write(command), &cc, CancellationToken::new()).await.unwrap();
        assert!(result.is_error, "a turn variable is not a bound origin: {}", body_of(&result));
        assert_eq!(drifts().len(), 1);
    }

    async fn actor_caller(broker: &Arc<Broker>, d: &crate::kj::KjDispatcher, context: ContextId) -> CallContext {
        use crate::kj::test_helpers::test_reviewer_principal;
        use kaijutsu_types::{BlockId, TurnId};
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Drift);
        broker.set_binding(context, binding.clone()).await.unwrap();
        let mut db = d.kernel_db().lock();
        db.upsert_context_binding(context, &binding).unwrap();
        db.in_transaction(|tx| tx.start_actor_instance(context)).unwrap();
        let who = db.context_holder(context).unwrap().unwrap();
        let mut caller = CallContext::new(test_reviewer_principal(), context, SessionId::new(), d.kernel_id())
            .with_actor(who, Some(test_reviewer_principal()));
        let turn = TurnId::new();
        let epoch = db.begin_continuation(context, 1).unwrap().epoch;
        db.begin_turn(&crate::TurnStart {
            turn_id: turn, context_id: context, performer: who, role: crate::model_resolution::MODEL.into(),
            provider: "mock".into(), model: "fixture".into(), started_at: 1,
        }).unwrap();
        caller.inv.bind_turn(turn, Some(epoch));
        caller.inv.tool_call = Some(BlockId::new(context, who, 1));
        caller
    }

    #[tokio::test]
    async fn actor_delivery_retry_uses_the_original_push_policy_and_exact_message() {
        use crate::kj::test_helpers::register_rooted_context;
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"kj drift push\"]\n").await.unwrap();
        let sender = register_rooted_context(&d, Some("sender"), PrincipalId::new());
        let worker = register_rooted_context(&d, Some("worker"), PrincipalId::new());
        let mut cc = actor_caller(&broker, &d, sender).await;
        d.kernel_db().lock().in_transaction(|tx| tx.start_actor_instance(worker)).unwrap();
        // Reserve before the worker's document is resident. No drift can land yet.
        assert!(!d.block_store().is_loaded(worker));
        // Reject the first target acceptance so the assignment stays queued for retry.
        d.block_store().arm_accept_fault(1);
        let first = broker.call_tool(call_write("kj drift push worker --assign 'one'"), &cc, CancellationToken::new()).await.unwrap();
        assert!(first.is_error, "{}", body_of(&first));
        let pending = d.kernel_db().lock().actor_assignments(&cc.inv).unwrap().remove(0);
        assert_eq!(pending.state, "queued");
        let id = pending.goal_id.to_hex();
        d.block_store().load_one_from_db(worker).unwrap();
        let wrong = format!("kj drift push 'sender' --retry-message '{id}'");
        cc.inv.tool_call.as_mut().unwrap().seq += 1;
        let refused = broker.call_tool(call_write(&wrong), &cc, CancellationToken::new()).await.unwrap();
        assert!(refused.is_error && body_of(&refused).to_string().contains("original recipient"));
        let retry = format!("kj drift push 'worker' --retry-message '{id}'");
        cc.inv.tool_call.as_mut().unwrap().seq += 1;
        let recovered = broker.call_tool(call_write(&retry), &cc, CancellationToken::new()).await.unwrap();
        let receipt = body_of(&recovered);
        assert_eq!(receipt["data"]["message"], id, "{receipt}");
        cc.inv.tool_call.as_mut().unwrap().seq += 1;
        let duplicate = broker.call_tool(call_write(&retry), &cc, CancellationToken::new()).await.unwrap();
        assert!(body_of(&duplicate).to_string().contains("already delivered"));
        let blocks = d.block_store().block_snapshots(worker).unwrap();
        let received: Vec<_> = blocks.iter().filter(|b| b.kind == kaijutsu_types::BlockKind::Drift).collect();
        assert_eq!(received.len(), 1);
        assert!(received[0].content.ends_with("]\none"));
        assert_eq!(d.kernel_db().lock().actor_assignments(&cc.inv).unwrap()[0].state, "open");
    }

    #[tokio::test]
    async fn actor_delivery_reply_can_use_an_actual_direct_edge_but_not_a_label() {
        use crate::kj::test_helpers::register_rooted_context;
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"), b"[global]\n").await.unwrap();
        let parent = register_rooted_context(&d, Some("parent"), PrincipalId::new());
        let worker = register_rooted_context(&d, Some("worker"), PrincipalId::new());
        d.kernel_db().lock().set_context_supervisor(worker, Some(parent)).unwrap();
        let sender = actor_caller(&broker, &d, parent).await;
        let reviewer = actor_caller(&broker, &d, worker).await;
        for ctx in [parent, worker] { d.block_store().load_one_from_db(ctx).unwrap(); }
        let sent = broker.call_tool(call_write("kj drift push worker --assign 'review'"), &sender, CancellationToken::new()).await.unwrap();
        assert!(!sent.is_error, "{}", body_of(&sent));
        let decoy = register_rooted_context(&d, Some(".reply-to"), PrincipalId::new());
        d.kernel_db().lock().set_context_supervisor(worker, Some(decoy)).unwrap();
        let blocked = broker.call_tool(call_write("kj drift push .reply-to 'no grant'"), &reviewer, CancellationToken::new()).await.unwrap();
        assert!(blocked.is_error && body_of(&blocked).to_string().contains("standing allow"), "{}", body_of(&blocked));
        assert_eq!(d.kernel_db().lock().actor_assignments(&sender.inv).unwrap()[0].state, "open");
        assert!(approval_ledger::ask::list_pending(d.kernel_db().lock().conn_for_ledger()).unwrap().is_empty());
        d.kernel_db().lock().set_context_supervisor(worker, Some(parent)).unwrap();
        let reply = broker.call_tool(call_write("kj drift push .reply-to 'accepted'"), &reviewer, CancellationToken::new()).await.unwrap();
        assert!(!reply.is_error, "{}", body_of(&reply));
        let rows = d.kernel_db().lock().actor_assignments(&sender.inv).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "complete");
        assert_eq!(rows[0].supervisor, Some(parent));
        assert_eq!(d.block_store().block_snapshots(parent).unwrap().iter().filter(|b| b.kind == kaijutsu_types::BlockKind::Drift).count(), 1);
    }

    /// Only the real writable foreground model shell can hand the bound
    /// request origin to its `kj` builtin. Read-only and background calls,
    /// unbound invocations, and shells rebuilt from variables carry nothing.
    #[test]
    fn only_a_writable_foreground_model_shell_carries_request_origin() {
        use crate::invocation::Invocation;
        use kaijutsu_types::{BlockId, TurnId};
        let principal = PrincipalId::new();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = ContextId::new();
        let session = SessionId::new();
        let turn = TurnId::new();
        let call = BlockId::new(context, actor, 1);
        let mut inv = Invocation::new(principal, Some(context), session).with_actor(actor, Some(reviewer));
        inv.tool_call = Some(call);
        inv.bind_turn(turn, Some(7));
        let identity = ShellIdentity {
            requester: principal, performer: actor, reviewer: Some(reviewer), context, session,
        };
        let params = |run_in_background| ShellParams {
            command: "kj context info .".into(),
            stdin: None,
            run_in_background,
            wake_on_completion: false,
            timeout_ms: None,
        };
        let foreground = params(false);
        let background = params(true);
        let writable = ShellServer::new(Weak::new());
        let read_only = ShellServer::new_read_only(Weak::new());
        assert!(writable.model_shell_origin(&foreground, &inv).is_some());
        for source in ["kj drift push worker --assign 'x' &", "kj context info .; kj drift push worker --assign 'x'",
            "kj drift push $worker --assign 'x'", "echo $(kj drift push worker --assign 'x')", "kj drift push worker --assign 'x' > file"] {
            let mut other = params(false);
            other.command = source.to_string();
            assert!(writable.model_shell_origin(&other, &inv).is_none(), "{source}");
        }
        assert!(writable.model_shell_origin(&background, &inv).is_none(), "background cannot claim");
        assert!(read_only.model_shell_origin(&foreground, &inv).is_none(), "read-only cannot claim");
        let unbound = Invocation::new(principal, Some(context), session);
        assert!(writable.model_shell_origin(&foreground, &unbound).is_none());
        let vars = inv.shell_vars();
        let vars_only = Invocation::from_shell(&identity, Some(context), |name| vars.get(name).cloned()).unwrap();
        assert!(writable.model_shell_origin(&foreground, &vars_only).is_none(), "KJ_TURN alone cannot claim");
        let delivered = vars_only.with_shell_origin(writable.model_shell_origin(&foreground, &inv));
        assert_eq!(delivered.request_origin(), Some((context, turn, 7)));
        assert_eq!(delivered.request_origin_tool_call(), Some(call));
    }

    #[test]
    fn only_one_valid_bound_wait_gets_the_foreground_shell_handoff() {
        use crate::execution::{ProgramTarget, classify_bound_program};
        use crate::invocation::Invocation;
        use kaijutsu_types::{BlockId, TurnId};

        let context = ContextId::new();
        let turn = TurnId::new();
        let actor = PrincipalId::new();
        let mut inv = Invocation::new(PrincipalId::new(), Some(context), SessionId::new())
            .with_actor(actor, Some(PrincipalId::new()));
        inv.tool_call = Some(BlockId::new(context, actor, 1));
        inv.bind_turn(turn, Some(7));
        assert_eq!(inv.request_origin(), Some((context, turn, 7)));
        assert_eq!(inv.foreground_shell_turn(), None);

        let writable = ShellServer::new(Weak::new());
        let read_only = ShellServer::new_read_only(Weak::new());
        for (source, eligible) in [
            ("kj wait", true),
            ("kj --json wait --operation 'fixture' --brief --timeout 8", true),
            ("kj wait --operation 'fixture' --brief --timeout 8 --json", true),
            ("kj wait --help", false),
            ("kj wait --brief", false),
            ("kj context current; kj wait --timeout 8", false),
            ("kj drift push 'worker' --assign 'review'", false),
            ("kj context info 'wait'", false),
        ] {
            let params = ShellParams::decode(&call_write(source).arguments).unwrap();
            let ProgramTarget::KernelKj(argvs) = classify_bound_program(source) else {
                panic!("expected a kernel program: {source}");
            };
            let origin = writable.bound_wait_shell_origin(&params, &inv, &argvs);
            assert!(origin.as_ref().is_none_or(|origin| origin.delivery.is_none()));
            let dispatched = inv.clone().with_shell_origin(origin);
            assert_eq!(dispatched.foreground_shell_turn(), eligible.then_some((context, turn)), "{source}");
            assert_eq!(dispatched.request_origin(), inv.request_origin());
            assert_eq!(dispatched.request_origin_tool_call(), inv.request_origin_tool_call());
            assert_eq!(dispatched.issuing_epoch(), inv.issuing_epoch());
            assert!(read_only.bound_wait_shell_origin(&params, &inv, &argvs).is_none(), "{source}");
        }
    }

    /// A model's shell command sees the turn it runs in as `KJ_TURN`, and
    /// a command outside a turn sees it unset.
    #[tokio::test]
    async fn a_turns_shell_sees_its_turn() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("sh"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let turn = kaijutsu_types::TurnId::new();
        for named in [Some(turn), None] {
            let mut cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
                .with_actor(principal, Some(PrincipalId::new()));
            cc.inv.turn = named;
            let result = broker
                .call_tool(call("echo \"turn=${KJ_TURN:-none}\""), &cc, CancellationToken::new())
                .await
                .expect("shell call should succeed");
            let out = body_of(&result)["stdout"].as_str().unwrap_or_default().to_string();
            let want = named.map_or("turn=none".to_string(), |t| format!("turn={t}"));
            assert!(out.contains(&want), "want {want:?}, got {out:?}");
        }
    }

    /// A foreground command that outlives its `timeout_ms` is killed, and
    /// the model reads what it printed before that, with a line naming the
    /// limit and how to ask for more.
    #[tokio::test]
    async fn a_command_past_its_timeout_is_killed_with_partial_output() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("sh"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(PrincipalId::new()));
        let mut params = call("echo before-the-limit; sleep 30; echo after-the-limit");
        params.arguments["timeout_ms"] = serde_json::json!(500);
        let started = std::time::Instant::now();
        let result = broker.call_tool(params, &cc, CancellationToken::new()).await
            .expect("a timed-out command is a result, not a fault");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "the limit stopped it: {:?}", started.elapsed());
        let body = body_of(&result);
        assert!(result.is_error, "{body}");
        assert!(body["stdout"].as_str().unwrap_or_default().contains("before-the-limit"), "{body}");
        assert!(!body["stdout"].as_str().unwrap_or_default().contains("after-the-limit"), "{body}");
        let stderr = body["stderr"].as_str().unwrap_or_default();
        assert!(stderr.contains("killed after timeout_ms 500:"), "names the limit: {body}");
    }

    /// A timeout above the kernel's maximum is refused with the maximum, not
    /// silently lowered.
    #[test]
    fn a_timeout_above_the_maximum_is_refused() {
        let policy = kaijutsu_types::TimeoutPolicy::default();
        let max_ms = policy.shell_command_max.as_millis() as u64;
        assert_eq!(resolve_command_timeout(None, &policy).unwrap(), policy.shell_command_default);
        assert_eq!(resolve_command_timeout(Some(max_ms), &policy).unwrap(), policy.shell_command_max);
        let error = resolve_command_timeout(Some(max_ms + 1), &policy).unwrap_err();
        assert!(error.contains(&max_ms.to_string()), "{error}");
        assert!(resolve_command_timeout(Some(0), &policy).is_err());
    }

    /// The broker and kaish's watchdog are backstops: both sit above the
    /// longest timeout a call may ask for, so the call's own limit fires
    /// first and returns partial output.
    #[test]
    fn backstops_sit_above_the_longest_command_timeout() {
        let policy = kaijutsu_types::TimeoutPolicy::default();
        assert!(policy.shell_command_default >= std::time::Duration::from_secs(600));
        assert!(policy.kaish_request_timeout > policy.shell_command_max);
        assert!(crate::mcp::InstancePolicy::shell_call_timeout(&policy) > policy.shell_command_max);
    }

    /// `facade:shell` with the `exec` authority runs a host command through
    /// the `shell` tool.
    #[tokio::test]
    async fn facade_shell_write_runs_a_command_through_the_broker() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("shw"), principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));
        let pending = broker
            .call_tool(call_write("echo hello-shell-write"), &cc, CancellationToken::new())
            .await
            .expect_err("an uncovered shell_write submission must escalate and return \
                         immediately, nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "an open ask is a pending verdict, not a fault: {pending:?}"
        );
        assert!(
            pending.as_refusal().and_then(|r| r.ask_id().map(str::to_owned)).is_some(),
            "the caller gets the ask id as a handle, not as prose: {pending:?}"
        );

        answer_pending_ask(d.kernel_db().clone(), true);
        let retry = broker
            .call_tool(call_write("echo hello-shell-write"), &cc, CancellationToken::new())
            .await
            .expect_err("the approved command runs in the approval worker, not in a retry");
        assert_retry_leaves_it_to_the_worker(&retry);

        allow_uncovered(&d).await;
        let result = broker
            .call_tool(call_write("echo hello-shell-write-allowed"), &cc, CancellationToken::new())
            .await
            .expect("an allowed shell_write call runs through the broker");

        assert!(!result.is_error, "echo should not be an error");
        let out = body_of(&result)["stdout"].as_str().unwrap_or_default().to_string();
        assert!(out.contains("hello-shell-write-allowed"), "stdout missing, got: {out:?}");
    }


    /// An uncovered `shell` submission escalates
    /// and returns IMMEDIATELY, refusing — proven through the real
    /// `ShellServer` → `build_shell_gate_spec` → `run_gate` wiring, not just
    /// `run_gate` in isolation (`kj::gate`'s own
    /// `an_uncovered_multi_statement_submission_escalates` covers the
    /// underlying mechanism). Nothing here times out: `run_gate` never waits.
    /// The POST-gate half of the same rule: a program that parses, passes
    /// the gate, and is then refused by kaish's validator.
    ///
    /// The pre-gate test below cannot reach this branch — an unparseable
    /// program never builds a gate spec, so it never gets as far as
    /// `execute_with_options`. `break` outside a loop is the opposite shape:
    /// it parses cleanly (a human is shown it and approves it) and the
    /// validator rejects it before any statement runs. That is the case
    /// `KernelError::is_rejected()` exists to separate from a real fault.
    #[tokio::test]
    async fn a_validator_rejection_after_approval_is_also_a_tool_failure() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("validrej"), principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));
        let bad = "break";
        allow_uncovered(&d).await;

        let result = broker
            .call_tool(call_write(bad), &cc, CancellationToken::new())
            .await
            .expect("a validator rejection must come back as a result, not an Err");

        assert!(result.is_error, "a rejected program must set is_error");
        let envelope = body_of(&result);
        assert_eq!(
            envelope["status"],
            serde_json::json!("rejected"),
            "a refused program is `rejected`, distinct from a command that ran and failed"
        );
        let body = envelope["error"]
            .as_str()
            .expect("a rejection names why in `error`")
            .to_string();
        assert!(
            !body.contains("mcp protocol error"),
            "broker-internal vocabulary must not reach the model; got: {body}"
        );
    }

    /// A program kaish REFUSES reaches the model as a tool failure it can
    /// read, not as a broker protocol fault.
    ///
    /// Before the 0.16 error split, every kaish failure — parse, validation,
    /// genuine IO fault alike — was wrapped in `McpError::Protocol`, whose
    /// Display prepends `mcp protocol error:`. That is broker-internal
    /// vocabulary its own doc says must be converted at the LLM boundary, and
    /// it made "your command was rejected, fix it and retry" read like
    /// kaijutsu was broken. This pins the two halves that matter: `is_error`
    /// is set, and the internal prefix is absent.
    #[tokio::test]
    async fn a_rejected_program_is_a_tool_failure_not_a_protocol_fault() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("reject"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());

        // An unterminated quote. This is refused BEFORE the gate — a human
        // is never asked to approve text that cannot be rendered — so there
        // is no ask to answer, and the refusal must still not wear protocol
        // clothes.
        let result = broker
            .call_tool(call_write("echo 'unclosed"), &cc, CancellationToken::new())
            .await
            .expect("a refused program must come back as a result, not an Err");

        assert!(result.is_error, "a rejected program must set is_error");
        let envelope = body_of(&result);
        assert_eq!(
            envelope["status"],
            serde_json::json!("rejected"),
            "a refused program is `rejected`, distinct from a command that ran and failed"
        );
        let body = envelope["error"]
            .as_str()
            .expect("a rejection names why in `error`")
            .to_string();
        assert!(
            !body.contains("mcp protocol error"),
            "broker-internal vocabulary must not reach the model; got: {body}"
        );
        assert!(
            !body.is_empty(),
            "kaish's own rejection text must survive; got an empty body"
        );
    }

    #[tokio::test]
    async fn shell_write_with_no_answer_escalates_and_returns_pending_refusing_the_call() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("pending-shw"), principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());

        let err = broker
            .call_tool(call_write("echo nobody-answers"), &cc, CancellationToken::new())
            .await
            .expect_err("an unanswered gate must refuse immediately, never hang or silently run");
        assert!(
            err.is_refusal(RefusalKind::Pending),
            "an unanswered gate is waiting, distinguishably from a hard denial: {err:?}"
        );
    }

    /// A multi-statement `shell` submission a
    /// human denies refuses the WHOLE call — the gate runs entirely before
    /// `execute_with_options` is ever called for this submission, so there
    /// is no partial-execution window to prove separately; this asserts the
    /// refusal itself reaches the caller through the real MCP wiring. The
    /// RULE-covered "one denied statement denies the whole ask" composition
    /// is unit-tested directly against `run_gate` in `kj::gate`
    /// (`a_denied_statement_among_several_refuses_the_whole_submission_and_names_it`).
    /// First call escalates and returns immediately (nothing run); the
    /// retry after a human denies is the one that carries the verdict.
    #[tokio::test]
    async fn shell_write_deny_refuses_the_whole_multi_statement_submission() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("deny-multi"), principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));

        let pending = broker
            .call_tool(
                call_write("echo one\necho two"),
                &cc,
                CancellationToken::new(),
            )
            .await
            .expect_err("an uncovered submission must escalate and return immediately, nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected a pending verdict, got {pending:?}"
        );

        answer_pending_ask(d.kernel_db().clone(), false);

        let err = broker
            .call_tool(
                call_write("echo one\necho two"),
                &cc,
                CancellationToken::new(),
            )
            .await
            .expect_err("a denied gate must refuse the whole submission, not run any of it");
        assert!(
            err.is_refusal(RefusalKind::Denied),
            "a human's no is a denial, never merely unavailable: {err:?}"
        );
        assert!(!err.to_string().contains("denied by hook"), "{err}");
        assert!(err.to_string().contains("assigned reviewer"), "{err}");
    }

    /// `kj ledger` (the SAME verb `kj cc
    /// send`'s ask is answered through) must see and answer a `shell`
    /// ask with no special-casing by origin: one answering surface for
    /// every gated producer. No concurrency needed any more: the first call
    /// escalates and returns with the ask already durable, `kj ledger`
    /// answers it directly, and the answer waits for the approval worker.
    #[tokio::test]
    async fn kj_ledger_answers_a_shell_write_ask_like_a_cc_send_ask() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx_id = register_context(&d, Some("ledger-shw"), None, principal);
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: reviewer, name: "reviewer".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().assign_test_review(ctx_id, Some(principal), Some(reviewer)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));

        let pending = broker
            .call_tool(
                call_write("echo answered-like-cc-send"),
                &cc,
                CancellationToken::new(),
            )
            .await
            .expect_err("an uncovered submission must escalate and return immediately, nothing run");
        // The id comes back on the refusal itself. Recovering it by
        // splitting a `kj ledger list` line — which this test used to do —
        // is the symptom the refusal shape exists to remove.
        let request_id = pending
            .as_refusal()
            .and_then(|r| r.ask_id().map(str::to_owned))
            .expect("a pending gate hands the caller its ask id");

        let ledger_caller = test_caller().with_actor(reviewer, None);
        let listing = d
            .dispatch(&["ledger".to_string(), "list".to_string()], &ledger_caller)
            .await;
        assert!(
            listing.message().contains("shell_gate"),
            "kj ledger list must show the shell_write ask: {}",
            listing.message()
        );
        assert!(
            listing.message().contains(&request_id),
            "the id the caller was handed must be the id the ledger lists: {}",
            listing.message()
        );

        let allow = d
            .dispatch(
                &["ledger".to_string(), "allow".to_string(), request_id.clone()],
                &ledger_caller,
            )
            .await;
        assert!(allow.is_ok(), "kj ledger allow must answer a shell_write ask: {allow:?}");
        let answers = d.kernel_db().lock().undelivered_answers().unwrap();
        assert!(answers.iter().any(|a| a.request_id == request_id), "the answer waits for the worker");

        let retry = broker
            .call_tool(call_write("echo answered-like-cc-send"), &cc, CancellationToken::new())
            .await
            .expect_err("the approved command runs in the approval worker, not in a retry");
        assert_retry_leaves_it_to_the_worker(&retry);
    }

    #[tokio::test]
    async fn auto_allowed_shell_write_uses_the_current_context_cwd() {
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"pwd\"]\n").await.unwrap();
        d.kernel().mount("/working", crate::vfs::backends::MemoryBackend::new()).await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("auto-cwd"), principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        d.kernel_db().lock().upsert_context_shell(&ContextShellRow {
            context_id: context, cwd: Some("/working".into()), updated_at: 0,
        }).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(context, binding).await.unwrap();
        let call = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let result = broker.call_tool(call_write("pwd"), &call, CancellationToken::new()).await.unwrap();
        assert!(!result.is_error, "{result:?}");
        assert_eq!(body_of(&result)["stdout"].as_str().unwrap().trim(), "/working");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A context cwd that no longer exists (the model removed it) wedges no
    /// shell: the first call refuses, running nothing, and names the nearest
    /// ancestor it moved the context to; the next call runs there. A
    /// read-only shell moves it too: the move repairs state, it is not the
    /// command's write.
    #[tokio::test]
    async fn a_removed_context_cwd_refuses_once_and_moves_to_its_ancestor() {
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"pwd\"]\n").await.unwrap();
        d.kernel().mount("/working", crate::vfs::backends::MemoryBackend::new()).await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("gone-cwd"), principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(context, binding).await.unwrap();
        let call_ctx = CallContext::new(principal, context, SessionId::new(), d.kernel_id());

        for read_only in [true, false] {
            d.kernel_db().lock().upsert_context_shell(&ContextShellRow {
                context_id: context, cwd: Some("/working/neg/ssl".into()), updated_at: 0,
            }).unwrap();
            let params = || if read_only { call("pwd") } else { call_write("pwd") };
            let refused = broker.call_tool(params(), &call_ctx, CancellationToken::new()).await
                .expect_err("a command meant for the removed directory does not run elsewhere");
            let message = refused.to_string();
            assert!(message.contains("/working/neg/ssl") && message.contains("nothing was run")
                && message.contains("now '/working'"), "read_only={read_only}: {message}");
            let result = broker.call_tool(params(), &call_ctx, CancellationToken::new()).await.unwrap();
            assert!(!result.is_error, "read_only={read_only}: {result:?}");
            assert_eq!(body_of(&result)["stdout"].as_str().unwrap().trim(), "/working", "read_only={read_only}");
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A `kj` verb's structured `.data` must survive into the tool result's
    /// `structured` envelope — consumers read full context handles from `data`
    /// instead of scraping stdout (which renders short ids in a table).
    #[tokio::test]
    async fn kj_data_payload_reaches_structured_envelope() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("alpha"), None, principal);
        register_context(&d, Some("beta"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        let result = broker
            .call_tool(call("kj context list"), &cc, CancellationToken::new())
            .await
            .expect("kj context list should succeed");

        assert!(!result.is_error, "kj context list errored: {result:?}");
        let structured = result.structured.expect("structured envelope present");
        let data = structured
            .get("data")
            .and_then(|d| d.as_array())
            .unwrap_or_else(|| panic!("data must be a JSON array, got: {structured}"));
        let labels: Vec<&str> = data.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            labels.contains(&"alpha") && labels.contains(&"beta"),
            "structured data must carry context handles: {labels:?}"
        );
    }

    /// `cwd` names the shell's directory after a `shell` call that
    /// changed it, and is null after one that did not. The read-only shell
    /// discards a `cd`, so it never reports one.
    #[tokio::test]
    async fn a_call_that_changes_the_cwd_names_it() {
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        broker.register(Arc::new(ShellServer::new_read_only(Arc::downgrade(&broker))), InstancePolicy::default())
            .await.unwrap();
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"cd\", \"echo\", \"false\"]\n").await.unwrap();
        d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        d.kernel().vfs().mkdir(std::path::Path::new("/work/sub"), 0o755).await.unwrap();
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("cwd-change"), principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        for (params, cwd) in [
            (call_write("cd /work/sub"), serde_json::json!("/work/sub")),
            (call_write("echo hi"), serde_json::Value::Null),
            (call_write("cd /work/sub"), serde_json::Value::Null),
            (call_write("cd /work; false"), serde_json::json!("/work")),
            (call("cd /work/sub"), serde_json::Value::Null),
        ] {
            let command = params.arguments["command"].clone();
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            assert_eq!(body_of(&result)["cwd"], cwd, "{command}: {}", body_of(&result));
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A shell left at `/` says so on every call, not only the one that went
    /// there. The read-only shell discards a `cd`, so it warns about the cwd
    /// it started in, which is where its next call starts too.
    #[tokio::test]
    async fn a_shell_at_the_root_warns_on_every_call() {
        use crate::vfs::VfsOps;
        let (broker, d) = wired().await;
        broker.register(Arc::new(ShellServer::new_read_only(Arc::downgrade(&broker))), InstancePolicy::default())
            .await.unwrap();
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"cd\", \"echo\", \"false\"]\n").await.unwrap();
        d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("cwd-root"), principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        d.kernel_db().lock().upsert_context_shell(&ContextShellRow {
            context_id: context, cwd: Some("/work".into()), updated_at: 0,
        }).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let warning = serde_json::json!("cwd is /, which is almost always a mistake; cd to your work tree");
        for (params, expected) in [
            (call_write("echo hi"), serde_json::Value::Null),
            (call_write("cd /"), warning.clone()),
            (call_write("echo hi"), warning.clone()),
            (call_write("cd /; false"), warning.clone()),
            (call("cd /work"), warning.clone()),
            (call("echo hi"), warning.clone()),
            (call_write("cd /work"), serde_json::Value::Null),
            (call("cd /"), serde_json::Value::Null),
        ] {
            let command = params.arguments["command"].clone();
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            assert_eq!(body_of(&result)["warning"], expected, "{command}: {}", body_of(&result));
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// An `echo` (no structured data) leaves `data` null — the field is present
    /// but empty, never fabricated.
    #[tokio::test]
    async fn plain_command_leaves_data_null() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("sh"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        let result = broker
            .call_tool(call("echo hi"), &cc, CancellationToken::new())
            .await
            .expect("echo should succeed");
        let structured = result.structured.expect("structured envelope present");
        assert!(
            structured.get("data").is_some_and(|d| d.is_null()),
            "echo must leave data null, got: {structured}"
        );
    }

    /// Deny-by-default: a context WITHOUT `facade:shell` (here a read-only-ish
    /// loadout) must be refused at the broker capability gate — the projection
    /// is the only path to the tool, so no facade means no shell.
    #[tokio::test]
    async fn no_facade_is_denied_at_the_gate() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("noshell"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Tool {
            instance: InstanceId::new("builtin.file"),
            tool: "read".to_string(),
        });
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        let err = broker
            .call_tool(call("echo nope"), &cc, CancellationToken::new())
            .await
            .expect_err("must be denied without facade:shell");
        assert!(
            matches!(err, McpError::CapabilityDenied { .. }),
            "expected CapabilityDenied, got {err:?}"
        );
    }

    /// The tool must be advertised to a `facade:shell` context (so it lands in
    /// the model's roster + `<tools>` system-prompt line) and hidden otherwise.
    #[tokio::test]
    async fn tool_is_listed_only_with_the_facade() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();

        let with = register_context(&d, Some("with"), None, principal);
        let mut b = ContextToolBinding::new();
        b.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(with, b).await.unwrap();
        let cc = CallContext::new(principal, with, SessionId::new(), d.kernel_id());
        let visible = broker.list_visible_tools(with, &cc).await.unwrap();
        assert!(
            visible.iter().any(|(name, _)| name == "shell_readonly"),
            "facade:shell context should see the shell tool: {visible:?}"
        );

        let without = register_context(&d, Some("without"), None, principal);
        broker.set_binding(without, ContextToolBinding::new()).await.unwrap();
        let cc2 = CallContext::new(principal, without, SessionId::new(), d.kernel_id());
        let visible2 = broker.list_visible_tools(without, &cc2).await.unwrap();
        assert!(
            !visible2.iter().any(|(name, _)| name == "shell_readonly"),
            "no-facade context must not see the shell tool: {visible2:?}"
        );
    }

    /// A character's model sets the preview limit of the contexts it plays
    /// (`kj character model set --preview-kib`). The shell cuts that
    /// context's output at the limit, and its tool description states it. A
    /// context whose model sets none keeps the kernel default.
    ///
    /// Falsified by a shell that reads the kernel constant, a description
    /// that does not follow the context, or a context slot that drops the
    /// value when it is copied.
    #[tokio::test]
    async fn a_models_preview_limit_cuts_its_contexts_output() {
        use crate::kj::KjResult;
        let (broker, d) = wired().await;
        crate::test_backends::example_backends(&d.kernel_db().lock());
        d.reload_llm_registry().await.unwrap();
        let caller = test_caller();
        for argv in [
            &["character", "create", "terse", "--rc", "actor"][..],
            &["character", "model", "set", "terse", "deepseek/deepseek-flash", "--preview-kib", "4"],
            &["character", "create", "roomy", "--rc", "actor"],
            &["character", "model", "set", "roomy", "deepseek/deepseek-flash"],
        ] {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let r = d.dispatch(&argv, &caller).await;
            assert!(matches!(r, KjResult::Ok { .. }), "{argv:?}: {}", r.message());
        }
        // Past 48 KiB the broker's result budget would cut the preview.
        let argv: Vec<String> = ["character", "model", "set", "terse", "deepseek/deepseek-flash", "--preview-kib", "64"]
            .iter().map(|s| s.to_string()).collect();
        assert!(matches!(d.dispatch(&argv, &caller).await, KjResult::Err(m) if m.contains("4..=48")),
            "a limit past the broker budget is refused");
        let principal = PrincipalId::new();
        let server = ShellServer::new(Arc::downgrade(&broker));
        // `seq 1 3000` prints 13,893 bytes: over 4 KiB, under the default.
        for (name, limit) in [("terse", 4096), ("roomy", PreviewLimit::DEFAULT.bytes())] {
            let context = register_context(&d, Some(name), None, principal);
            {
                let db = d.kernel_db().lock();
                let performer = db.get_character_by_name(name).unwrap().unwrap().principal_id;
                db.write_context_character(context, performer, None, None).unwrap();
                let slot = db.context_slot(context, crate::model_resolution::MODEL).unwrap().expect("a model slot");
                assert_eq!(slot.preview_kib, (name == "terse").then_some(4), "{name}: the context copies its model's limit");
            }
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Facade("shell_readonly".into()));
            broker.set_binding(context, binding).await.unwrap();
            let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());

            let result = broker.call_tool(call("seq 1 3000"), &cc, CancellationToken::new()).await.unwrap();
            let stdout = body_of(&result)["stdout"].as_str().unwrap().to_string();
            let cut = stdout.contains(&format!("over the {limit}-byte limit"));
            assert_eq!(cut, limit < 13_893, "{name}: {} bytes read: {}", stdout.len(), &stdout[stdout.len().saturating_sub(200)..]);
            assert!(!cut || stdout.len() < limit, "{name}: a {}-byte preview is over the limit", stdout.len());

            let tools = server.list_tools(&cc).await.unwrap();
            let description = tools[0].description.as_deref().unwrap();
            assert!(description.contains(&format!("over {} KiB", limit / 1024)), "{name}: {description}");
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// Helper: the envelope a completed `ExecResult` produces.
    fn envelope_of(r: kaish_kernel::interpreter::ExecResult) -> serde_json::Value {
        shell_result_to_envelope(r, 0).to_value()
    }

    /// Helper: the envelope a `shell` call returned. Every return is one
    /// JSON object, so a test that used to match on a text body reads fields
    /// here instead.
    fn body_of(result: &KernelToolResult) -> serde_json::Value {
        match result.content.as_slice() {
            [ToolContent::Json(v)] => v.clone(),
            other => panic!("a shell result must be one JSON value, got {other:?}"),
        }
    }

    /// Helper: everything the command wrote, both streams. For assertions
    /// about whether some text appeared at all.
    fn streams_of(result: &KernelToolResult) -> String {
        let body = body_of(result);
        format!(
            "{}{}",
            body["stdout"].as_str().unwrap_or_default(),
            body["stderr"].as_str().unwrap_or_default()
        )
    }

    /// Every `shell` return is one JSON object with every key present. This
    /// is the fix for the shape flip a worknote reported: the body used to be
    /// prose, and a command with no output fell through to a pretty-printed
    /// envelope while every other command produced text.
    #[test]
    fn every_return_is_one_json_object_with_every_key() {
        let cases = vec![
            (
                "silent success",
                envelope_result(shell_result_to_envelope(
                    kaish_kernel::interpreter::ExecResult::success(""),
                    0,
                )),
            ),
            (
                "output",
                envelope_result(shell_result_to_envelope(
                    kaish_kernel::interpreter::ExecResult::success("hi"),
                    0,
                )),
            ),
            (
                "failure",
                envelope_result(shell_result_to_envelope(
                    kaish_kernel::interpreter::ExecResult::failure(1, "boom"),
                    0,
                )),
            ),
            ("rejection", {
                let mut env = ShellEnvelope::new(ShellStatus::Rejected);
                env.error = Some("parse error".into());
                envelope_result(env)
            }),
            ("operation", {
                let mut env = ShellEnvelope::new(ShellStatus::Running);
                env.operation_id = Some("operation-1".into());
                envelope_result(env)
            }),
        ];
        for (label, kr) in cases {
            let body = match kr.content.as_slice() {
                [ToolContent::Json(v)] => v.clone(),
                other => panic!("{label}: body must be one JSON value, got {other:?}"),
            };
            let obj = body
                .as_object()
                .unwrap_or_else(|| panic!("{label}: body must be an object, got {body}"));
            for key in ShellEnvelope::KEYS {
                assert!(obj.contains_key(*key), "{label}: key {key} missing");
            }
            assert_eq!(
                kr.structured.as_ref().expect("structured present"),
                &body,
                "{label}: structured and the model-facing body are one value"
            );
        }
    }

    /// A silent success and a refused program both have empty stdout. Before
    /// the shared envelope they were told apart only by whether the body
    /// happened to be empty, which is what made the shape flip.
    #[test]
    fn silent_success_and_rejection_are_told_apart_by_status() {
        let quiet = envelope_of(kaish_kernel::interpreter::ExecResult::success(""));
        assert_eq!(quiet["stdout"], serde_json::json!(""));
        assert_eq!(quiet["status"], serde_json::json!("done"));
        assert_eq!(quiet["exit_code"], serde_json::json!(0));
        assert_eq!(quiet["error"], serde_json::Value::Null);

        let mut env = ShellEnvelope::new(ShellStatus::Rejected);
        env.error = Some("parse error at 1:6".into());
        let refused = envelope_result(env);
        assert!(refused.is_error, "a refused program is an error");
        let body = refused.structured.unwrap();
        assert_eq!(body["stdout"], serde_json::json!(""));
        assert_eq!(body["status"], serde_json::json!("rejected"));
        assert_eq!(
            body["exit_code"],
            serde_json::Value::Null,
            "nothing ran, so there is no exit code to report"
        );
        assert!(body["error"].as_str().unwrap().contains("parse error"));
    }

    #[test]
    fn conversion_success_with_warnings_keeps_exit_zero_and_surfaces_stderr() {
        let mut r = kaish_kernel::interpreter::ExecResult::success("the-output");
        r.err = "a-warning".to_string();
        let kr = envelope_result(shell_result_to_envelope(r, 0));
        assert!(!kr.is_error, "exit 0 stays non-error even with stderr");
        let body = kr.structured.unwrap();
        assert_eq!(body["stdout"], serde_json::json!("the-output"));
        assert_eq!(
            body["stderr"],
            serde_json::json!("a-warning"),
            "stderr is its own field, never folded into stdout"
        );
    }

    #[test]
    fn conversion_surfaces_latch_request_structurally() {
        // A latched destructive op (exit 2) carries its gate on kaish's opaque
        // `baggage` channel (kaish 0.14 deleted the typed `.latch` field). The
        // envelope must surface it so a batch loop reads the gate structurally
        // instead of scraping the confirmation prose out of stdout. This test
        // is the regression guard for that.
        let r = crate::runtime::kj_builtin::latch_result(
            "kj context archive",
            "doomed",
            "removing a context is destructive",
            "kj context archive doomed --confirm".to_string(),
        );
        let structured = envelope_of(r);
        assert_eq!(
            structured["latch"]["command"],
            serde_json::json!("kj context archive")
        );
        assert_eq!(structured["latch"]["target"], serde_json::json!("doomed"));
        assert_eq!(
            structured["latch"]["hint"],
            serde_json::json!("kj context archive doomed --confirm"),
            "the ready-to-run confirmation command must ride the envelope"
        );

        // A non-latched result carries an explicit null — present as a key so a
        // consumer can test `latch == null` rather than guess at omission.
        let plain = envelope_of(kaish_kernel::interpreter::ExecResult::success("ok"));
        assert_eq!(
            plain["latch"],
            serde_json::Value::Null,
            "a non-latched result leaves `latch` explicitly null"
        );
    }

    #[test]
    fn conversion_nonzero_exit_is_error_and_status_agrees() {
        let r = kaish_kernel::interpreter::ExecResult::failure(3, "boom");
        let kr = envelope_result(shell_result_to_envelope(r, 0));
        assert!(kr.is_error, "nonzero exit must be an error");
        let body = kr.structured.unwrap();
        assert_eq!(body["exit_code"], serde_json::json!(3));
        assert_eq!(
            body["status"],
            serde_json::json!("error"),
            "the flag and the status field must never disagree"
        );
    }

    #[test]
    fn conversion_spilled_success_is_not_error_but_signals_truncation() {
        // kaish remaps a capped/spilled result to exit 3, stashing the real
        // exit in `original_code`. Truncation is not failure: flagging it an
        // error tempts a model into re-running a command that succeeded.
        // The truncation must still be unmissable — a model reasoning over a
        // head+tail excerpt as if it were complete output hallucinates.
        let mut r = kaish_kernel::interpreter::ExecResult::success(
            "head…\n[output truncated: spilled to /v/spill/abc]",
        );
        r.did_spill = true;
        r.original_code = Some(r.code);
        r.code = 3;
        let kr = envelope_result(shell_result_to_envelope(r, 0));
        assert!(!kr.is_error, "a spilled successful command is not an error");
        let structured = kr.structured.unwrap();
        assert_eq!(
            structured["exit_code"],
            serde_json::json!(0),
            "envelope carries the command's real exit, not kaish's spill marker"
        );
        assert_eq!(structured["status"], serde_json::json!("done"));
        assert_eq!(
            structured["did_spill"],
            serde_json::json!(true),
            "truncation stays unmissable as a field"
        );
    }

    #[test]
    fn conversion_spilled_failure_stays_error_with_original_code() {
        let mut r = kaish_kernel::interpreter::ExecResult::failure(3, "tail of a real failure");
        r.did_spill = true;
        r.original_code = Some(1);
        let kr = envelope_result(shell_result_to_envelope(r, 0));
        assert!(kr.is_error, "a spilled FAILING command is still an error");
        let structured = kr.structured.unwrap();
        assert_eq!(
            structured["exit_code"],
            serde_json::json!(1),
            "the real code, not the spill marker"
        );
        assert_eq!(structured["status"], serde_json::json!("error"));
        assert_eq!(structured["did_spill"], serde_json::json!(true));
    }

    #[test]
    fn conversion_unspilled_results_report_did_spill_false() {
        let plain = envelope_of(kaish_kernel::interpreter::ExecResult::success("ok"));
        assert_eq!(
            plain["did_spill"],
            serde_json::json!(false),
            "did_spill is always present so consumers can test it directly"
        );
    }

    /// A loadout with `facade:shell_readonly` alone sees the `shell_readonly`
    /// tool and not `shell`: one shell or the other for a narrow role.
    #[tokio::test]
    async fn safe_role_sees_only_the_shell_tool() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("ro"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        let visible = broker.list_visible_tools(ctx_id, &cc).await.unwrap();
        assert!(
            visible.iter().any(|(name, _)| name == "shell_readonly"),
            "facade:shell_readonly must expose shell_readonly: {visible:?}"
        );
        assert!(
            !visible.iter().any(|(name, _)| name == "shell"),
            "facade:shell_readonly must NOT expose shell: {visible:?}"
        );
    }

    /// The mirror: `facade:shell` alone sees `shell` and not
    /// `shell_readonly`. Together with the test above, this is the "one shell or
    /// the other" invariant for the narrow roles.
    #[tokio::test]
    async fn shell_write_role_does_not_see_the_safe_shell() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("rw"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        let visible = broker.list_visible_tools(ctx_id, &cc).await.unwrap();
        assert!(
            visible.iter().any(|(name, _)| name == "shell"),
            "facade:shell must expose shell: {visible:?}"
        );
        assert!(
            !visible.iter().any(|(name, _)| name == "shell_readonly"),
            "facade:shell must NOT expose shell_readonly: {visible:?}"
        );
    }

    /// End-to-end through `broker.call_tool`: `facade:shell` lets the model
    /// run a *read* command and get its output through the safe, unmarked
    /// tool. Refusal of writes / external commands is enforced structurally
    /// and unit-tested at the `MountBackend` / `ReadOnlyFs` layers; here we
    /// prove the gate opens for a read and the command actually runs in the
    /// read-only materialization.
    #[tokio::test]
    async fn safe_shell_runs_a_read_command() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("roexec"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();

        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        let result = broker
            .call_tool(call("echo hello-ro"), &cc, CancellationToken::new())
            .await
            .expect("safe shell call should succeed");

        assert!(!result.is_error, "echo should not be an error: {result:?}");
        let out = body_of(&result)["stdout"].as_str().unwrap_or_default().to_string();
        assert!(out.contains("hello-ro"), "stdout missing, got: {out:?}");
    }

    /// The read-only shell's refusals of a host program and of a git write
    /// name `shell`, so a model learns the write path from the refusal
    /// instead of probing for it.
    #[tokio::test]
    async fn read_only_refusals_name_shell_write() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("rohint"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());

        for command in ["id", "git commit -m x"] {
            let result = broker.call_tool(call(command), &cc, CancellationToken::new()).await
                .expect("a refused command is a tool result, not a fault");
            assert!(result.is_error, "{command} must fail on the read-only shell: {result:?}");
            let streams = streams_of(&result);
            assert!(streams.contains("with `shell`"), "{command}: the refusal must name `shell`: {streams}");
        }

        let result = broker.call_tool(call("cat /nonexistent-rohint"), &cc, CancellationToken::new()).await.unwrap();
        assert!(!streams_of(&result).contains("with `shell`"), "an ordinary failure gets no write-path hint");
    }

    /// `which` on the read-only shell finds a program the host has, from the
    /// host `PATH` the writable shell uses, and running that program is still
    /// refused with the write-path hint. A lookup that misses an installed
    /// program sends a model on a `find /` hunt.
    #[tokio::test]
    async fn read_only_which_finds_host_programs_it_cannot_run() {
        let (broker, d) = wired().await;
        // A real cwd, as in production: a refusal must come from the
        // read-only policy, not from a virtual cwd with nowhere to spawn.
        d.kernel().mount("/", crate::vfs::backends::LocalBackend::read_only("/")).await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("rowhich"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());

        let result = broker.call_tool(call("which id"), &cc, CancellationToken::new()).await.unwrap();
        let found = body_of(&result)["stdout"].as_str().unwrap_or_default().trim().to_string();
        assert!(!result.is_error && found.ends_with("/id") && std::path::Path::new(&found).is_file(),
            "which must report the host's id: {}", streams_of(&result));

        let result = broker.call_tool(call(&found), &cc, CancellationToken::new()).await.unwrap();
        let streams = streams_of(&result);
        assert!(result.is_error && !streams.contains("uid="), "the read-only shell must not run {found}: {streams}");
        assert!(streams.contains("with `shell`"), "the refusal must name `shell`: {streams}");
    }

    /// A `facade:shell_readonly` grant gives no way to the writable `shell`
    /// tool, visible or callable.
    #[tokio::test]
    async fn stale_facade_shell_grant_loses_write_keeps_the_name() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("stale"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());

        // The writable tool is neither visible...
        let visible = broker.list_visible_tools(ctx_id, &cc).await.unwrap();
        assert!(
            !visible.iter().any(|(name, _)| name == "shell"),
            "facade:shell_readonly must not expose shell: {visible:?}"
        );
        // ...nor callable.
        let err = broker
            .call_tool(call_write("echo should-not-run"), &cc, CancellationToken::new())
            .await
            .expect_err("facade:shell_readonly must not reach shell");
        assert!(
            matches!(err, McpError::CapabilityDenied { .. }),
            "expected CapabilityDenied, got {err:?}"
        );

        // The read-only tool works.
        let result = broker
            .call_tool(call("echo still-works"), &cc, CancellationToken::new())
            .await
            .expect("the grant must reach shell_readonly");
        assert!(!result.is_error);
        match result.content.first().expect("content") {
            _ => {
                let out = streams_of(&result);
                assert!(out.contains("still-works"), "got: {out:?}");
            }
        }
    }

    /// `facade:shell` with the `exec` authority never spawns host binaries
    /// in-kernel (`ContextShellInputs::load` forces `ExternalExec::Deny`).
    ///
    /// The `exec` grant must land on TWO brokers: `wired()`'s standalone
    /// broker (what `call_tool` gates against) AND `d.kernel().broker()`
    /// (what `EmbeddedKaish::for_context`'s exec-authority check reads,
    /// via `self.kernel().broker()` — a different `Arc<Broker>` than the one
    /// `ShellServer` was registered on for the *synchronous* path).
    #[tokio::test]
    async fn shell_write_grant_gets_full_external_exec_under_the_new_name() {
        let (broker, d) = wired().await;
        // Real host root so the shell's default cwd resolves to a real
        // directory and `id` can actually spawn (mirrors
        // `runtime/context_shell.rs`'s `unknown_command_fails_fast_exec_granted_shell`).
        d.kernel()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("write-exec"), principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Exec);
        broker.set_binding(ctx_id, binding.clone()).await.unwrap();
        d.kernel().broker().set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));

        allow_uncovered(&d).await;
        let result = broker
            .call_tool(call_write("id"), &cc, CancellationToken::new())
            .await
            .expect("the call itself returns structurally while ExternalExec::Deny refuses `id`");
        assert!(result.is_error, "in-kernel host exec must be disabled: {result:?}");
        let out = streams_of(&result);
        assert!(!out.contains("uid="), "`id` must never spawn in-kernel, got: {out:?}");
        assert!(
            out.contains("external commands are disabled"),
            "expected external-command denial, got: {out:?}"
        );
    }

    /// The read-only tool under a `facade:shell_readonly` grant never spawns
    /// host binaries. Same real-binary probe as the test above (`id`) on the
    /// same real host mount. `exec` is granted too, to prove the refusal
    /// follows from the tool and not from a missing authority.
    #[tokio::test]
    async fn stale_shell_name_never_reaches_external_exec_allow() {
        let (broker, d) = wired().await;
        d.kernel()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("stale-exec"), None, principal);

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        binding.grant(Capability::Exec);
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());

        let result = broker
            .call_tool(call("id"), &cc, CancellationToken::new())
            .await
            .expect("the call itself succeeds structurally — the shell runs, `id` just can't spawn");
        let out = streams_of(&result);
        assert!(
            !out.contains("uid="),
            "a stale `shell` request must NEVER reach ExternalExec::Allow \
             and spawn a real process, got: {out:?}"
        );
    }

    async fn wait_for_operation(
        d: &Arc<crate::kj::KjDispatcher>,
        context: kaijutsu_types::ContextId,
        operation_id: &str,
    ) -> crate::shell_operations::ShellOperationState {
        let started = std::time::Instant::now();
        loop {
            let state = d
                .kernel()
                .shell_operations()
                .get(operation_id, context)
                .expect("operation lookup")
                .expect("operation receipt remains durable");
            if state.completed_at.is_some() {
                return state;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(5),
                "timed out waiting for shell operation {operation_id}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn worker_shutdown_settles_running_shell_jobs() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("shutdown-tool"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let receipt = broker.call_tool(call_async("echo started; sleep 30; echo never"), &cc, CancellationToken::new()).await.unwrap();
        let id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
        let state = d.kernel().shell_operations().get(&id, context).unwrap().unwrap();
        let jobs = d.kernel().context_job_manager(context);
        let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while jobs.read_stdout(job.id).await.unwrap().is_empty() { tokio::task::yield_now().await; }
        }).await.unwrap();
        d.kernel().stop_runtime_worker();
        let state = wait_for_operation(&d, context, &id).await;
        let envelope = state.envelope.unwrap();
        assert!(envelope.is_error());
        assert_eq!(envelope.exit_code, Some(130), "preserve kaish's cancellation result");
        assert!(!envelope.stdout.contains("never"));
        let outcome = d.kernel().shell_operations().outcome(&id, context).unwrap().unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), jobs.wait(job.id)).await.unwrap().unwrap();
        assert_eq!(result, outcome.exec_result(), "job and durable result must agree");
        let streams = jobs.streams(job.id).await.unwrap();
        assert!(streams.stdout.is_closed().await && streams.stderr.is_closed().await);
        assert_eq!(streams.stdout.read().await, b"started\n");
        for block in [&state.receipt.command_block_id, &state.receipt.output_block_id] {
            assert_eq!(d.block_store().get_block_snapshot(context, block).unwrap().unwrap().status, kaijutsu_types::Status::Error);
        }
    }

    #[tokio::test]
    async fn asynchronous_shell_keeps_live_statement_output() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("live-tool"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let receipt = broker.call_tool(call_async("echo first; sleep 30; echo last"), &cc, CancellationToken::new()).await.unwrap();
        let id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
        let state = d.kernel().shell_operations().get(&id, context).unwrap().unwrap();
        let jobs = d.kernel().context_job_manager(context);
        let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
        let progress = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let output = jobs.read_stdout(job.id).await.unwrap();
                if !output.is_empty() { break output; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await;
        assert!(d.kernel().shell_operations().get(&id, context).unwrap().unwrap().completed_at.is_none());
        assert!(d.kernel().shell_operations().cancel(&id, context).await.unwrap());
        wait_for_operation(&d, context, &id).await;
        assert_eq!(progress.expect("running jobs expose completed statement output"), b"first\n");
    }

    /// A full worker pool refuses a gated `shell` before the gate
    /// writes its ask or the pending path registers a receipt. Background calls once
    /// returned Waiting with no reservation at all; calls that wait were
    /// refused after the ask was already durable and redeemable.
    #[tokio::test]
    async fn full_pool_refuses_gated_shell_write_before_any_ask_or_receipt() {
        for run_in_background in [false, true] {
            let (broker, d) = wired().await;
            let principal = PrincipalId::new();
            let context = crate::kj::test_helpers::register_rooted_context(&d, Some("pool-full-gate"), principal);
            d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Facade("shell".into()));
            broker.set_binding(context, binding).await.unwrap();
            let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
            let releases = d.kernel().fill_runtime_pool_for_test().await;
            let mut params = call_write("echo nobody-answers");
            params.arguments["run_in_background"] = serde_json::json!(run_in_background);
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await;
            drop(releases);
            let asks = d.kernel_db().lock().list_pending_asks().unwrap();
            d.kernel().shutdown_runtime_worker().await.unwrap();
            let error = result.expect_err("a full pool must refuse, not wait on an ask");
            assert!(error.to_string().contains("at capacity"), "run_in_background={run_in_background}: {error}");
            assert!(asks.is_empty(), "run_in_background={run_in_background}: a refused call left an ask: {asks:?}");
            assert!(d.kernel().shell_operations().list_for_context(context).unwrap().is_empty(),
                "run_in_background={run_in_background}: a refused call left a receipt");
        }
    }

    #[tokio::test]
    async fn bound_kj_renders_json_only_when_requested() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("bound-json"), principal);
        crate::kj::test_helpers::register_rooted_context(&d, Some("--json"), principal);
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id()).with_actor(principal, None);
        d.kernel_db().lock().insert_execution_binding(context, &crate::execution::Binding {
            provider: "key".into(), workspace: "project".into(), generation: "one".into(), fingerprint: "key".into(),
        }).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        allow_uncovered(&d).await;
        let run = |params| async {
            let reply = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            let body = body_of(&reply);
            assert!(!reply.is_error, "{body}");
            body
        };
        let as_json = |body: &serde_json::Value| {
            let stdout = body["stdout"].as_str().unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(stdout).unwrap(), body["data"], "{body}");
        };

        let plain = run(call("kj context list")).await;
        assert!(plain["stdout"].as_str().unwrap().contains("bound-json"), "{plain}");
        assert!(plain["data"].is_array(), "{plain}");
        for params in [call_write("kj context list --json"), call("kj --json context list")] {
            let json = run(params).await;
            assert_eq!(json["data"], plain["data"]);
            as_json(&json);
        }

        let literal = run(call("kj context info -- '--json'")).await;
        assert!(literal["stdout"].as_str().unwrap().contains("--json"), "{literal}");
        let json = run(call("kj context info --json -- '--json'")).await;
        assert_eq!(json["data"], literal["data"]);
        as_json(&json);

        let status = run(call("kj context status --delta")).await;
        assert!(status["data"].is_null(), "{status}");
        let status = run(call("kj context status --delta --json")).await;
        assert!(status["data"]["cursor"].is_string(), "{status}");
        as_json(&status);

        let wait = run(call("kj wait --on '@actors' --timeout 0 --json")).await;
        assert_eq!(wait["data"]["status"], "snapshot", "{wait}");
        assert!(wait["data"]["cursor"].is_string(), "{wait}");
        as_json(&wait);

        let current = run(call("kj context current")).await;
        let json = run(call("kj context current --json")).await;
        assert!(json["data"].is_null(), "{json}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(json["stdout"].as_str().unwrap()).unwrap(), current["stdout"]);
        let compound = run(call("kj context list --json; kj context current")).await;
        assert_eq!(compound["stdout"], format!("{}\n{}", plain["data"], current["stdout"].as_str().unwrap()));
        assert!(compound["data"].is_null(), "{compound}");

        let refused = broker.call_tool(call("kj context list --json; kj context create 'not-run'"), &cc,
            CancellationToken::new()).await.unwrap();
        assert!(refused.is_error, "the whole read-only program must be checked");
        assert!(body_of(&refused)["stdout"].as_str().unwrap().is_empty());
        let write = broker.call_tool(call_write("kj context create 'not-run' --json"), &cc,
            CancellationToken::new()).await.unwrap();
        assert!(write.is_error, "a write must keep its original arguments");
        assert!(d.kernel_db().lock().find_context_by_label("not-run").unwrap().is_none());
    }

    #[tokio::test]
    async fn bound_shell_schema_offers_only_command_without_changing_local_tools() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("bound-schema"), principal);
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id()).with_actor(principal, None);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Exec);
        broker.set_binding(context, binding).await.unwrap();
        let list = || async {
            broker.list_visible_tools(context, &cc).await.unwrap().into_iter()
                .find(|(_, tool)| tool.name == ShellServer::TOOL).expect("writable shell").1
        };
        let local = list().await;
        assert_eq!(local.input_schema["properties"]["wake_on_completion"]["type"], "boolean");
        let (info, _jobs) = d.kernel().execution().register("key".into(), kaijutsu_types::kaishd::Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "key".into(),
            workspace: "project".into(),
            workspace_root: "/work/project".into(),
            generation: "one".into(),
            boot_id: [1u8; 16],
            conn_seq: 1,
            profile: kaijutsu_types::kaishd::Profile::ReadOnly,
            max_concurrent_ops: 4,
            confinement_backend: "none".into(),
            label: None,
        }).await.unwrap();
        d.kernel_db().lock().insert_execution_binding(context, &info.binding).unwrap();
        let bound = list().await;
        let desc = bound.description.as_deref().unwrap();
        assert!(desc.contains("read-only remote workspace"), "{desc}");
        assert!(desc.contains("NO system commands"), "{desc}");
        assert!(desc.contains("Local `/v/cas` paths do not exist"), "{desc}");
        let schema = &bound.input_schema;
        assert_eq!(schema["properties"]["command"]["type"], "string");
        assert_eq!(schema["properties"]["stdin"]["type"], "string");
    }

    #[tokio::test]
    async fn bound_foreground_wake_is_rejected_before_provider_dispatch() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("bound-wake"), principal);
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id()).with_actor(principal, None);
        let (info, mut jobs) = d.kernel().execution().register("key".into(), kaijutsu_types::kaishd::Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "key".into(),
            workspace: "project".into(),
            workspace_root: "/work/provider".into(),
            generation: "one".into(),
            boot_id: [2u8; 16],
            conn_seq: 1,
            profile: kaijutsu_types::kaishd::Profile::ReadOnly,
            max_concurrent_ops: 4,
            confinement_backend: "none".into(),
            label: None,
        }).await.unwrap();
        d.kernel_db().lock().insert_execution_binding(context, &info.binding).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(context, binding).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(crate::kj::gate_policy::GATE_CONFIG_FILE), "[global]\n").unwrap();
        assert!(d.kernel().mount(kaijutsu_types::paths::CONFIG_ROOT, crate::vfs::LocalBackend::new(dir.path())).await);
        let control = broker.call_tool(call_write("pwd"), &cc, CancellationToken::new());
        let answer = async {
            let Some(crate::execution::ProviderCommand::RunKaish { request, reply }) = jobs.recv().await else {
                panic!("provider disconnected before control");
            };
            assert_eq!(request.program, "pwd");
            reply.send(Ok(kaijutsu_types::kaishd::RunKaishReply::Completed(kaijutsu_types::kaishd::RunOutcome {
                exit_code: 0,
                termination: kaijutsu_types::kaishd::Termination::Normal,
                stdout: b"/work/provider".to_vec(),
                stderr: Vec::new(),
                data_json: None,
                content_type: None,
                cwd: String::new(),
                truncated: false,
                duration_us: 10,
                source_head: None,
            }))).unwrap();
        };
        let (reply, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(control, answer)
        }).await.expect("ordinary bound pwd did not reach the provider");
        let reply = reply.expect("ordinary bound pwd must be allowed");
        assert!(!reply.is_error);
        assert_eq!(reply.structured.unwrap()["stdout"], "/work/provider");
        let mut params = call_write("pwd");
        params.arguments["wake_on_completion"] = true.into();
        let call = broker.call_tool(params, &cc, CancellationToken::new());
        let result = tokio::select! {
            result = call => result,
            job = jobs.recv() => {
                assert!(job.is_some(), "provider disconnected");
                panic!("foreground wake reached the remote provider");
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("bound rejection stalled"),
        };
        assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        assert!(d.kernel().shell_operations().list_for_context(context).unwrap().is_empty());
        let db = d.kernel_db().lock();
        assert!(db.list_unresolved_asks().unwrap().is_empty());
        assert!(approval_ledger::ask::list_history(db.conn_for_ledger(), 1).unwrap().is_empty());
        match result {
            Ok(reply) => assert_eq!(reply.structured.unwrap()["status"], "rejected"),
            Err(McpError::InvalidParams(e)) => assert!(e.to_string().contains("wake_on_completion")),
            Err(e) => panic!("expected a foreground wake rejection, got {e}"),
        }
    }

    #[tokio::test]
    async fn kaishd_bound_shell_never_falls_back_or_opens_an_ask() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("probe"), principal);
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id()).with_actor(principal, None);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(crate::kj::gate_policy::GATE_CONFIG_FILE),
            "[global]\nask = [\"git push\"]\ndeny = [\"dd\"]\n").unwrap();
        assert!(d.kernel().mount(kaijutsu_types::paths::CONFIG_ROOT, crate::vfs::LocalBackend::new(dir.path())).await);
        // S45's path is deliberately unmounted. Uncovered read-only workspace commands
        // must take the fast path without opening the local hook file.
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId, GlobPattern};
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId("shell-escape-guard".into()), match_instance: None,
            match_tool: Some(GlobPattern("shell".into())), match_context: None, match_principal: None,
            priority: 0, kaish_script_id: None,
            action: HookAction::Invoke(HookBody::KaishPath("/config/rc/lib/hooks/shell-guard.kai".into())),
        });
        let (info, mut jobs) = d.kernel().execution().register("key".into(), kaijutsu_types::kaishd::Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "key".into(),
            workspace: "project".into(),
            workspace_root: "/work/provider".into(),
            generation: "one".into(),
            boot_id: [3u8; 16],
            conn_seq: 1,
            profile: kaijutsu_types::kaishd::Profile::ReadOnly,
            max_concurrent_ops: 4,
            confinement_backend: "none".into(),
            label: None,
        }).await.unwrap();
        d.kernel_db().lock().insert_execution_binding(context, &info.binding).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        // No Capability::Exec needed for kaibo-style Profile::ReadOnly!
        broker.set_binding(context, binding).await.unwrap();
        let run = |params| broker.call_tool(params, &cc, CancellationToken::new());
        // Mixed programs and unsafe kj redirects are rejected before dispatch.
        for params in [
            call_write("pwd; kj context list"),
            call_write("kj context info . | cat"),
            call_write("kj context info $(cat .kaishd-sentinel)"),
            call_write("kj context info . > /tmp/pwn"),
        ] {
            assert!(run(params).await.unwrap().is_error);
        }
        // Explicit gate `ask` (`git push`) and `deny` (`dd`) still refuse at PreCall!
        for command in ["git push origin main", "dd if=/dev/zero"] {
            assert!(run(call_write(command)).await.is_err(), "{command} must be refused by gate");
        }
        assert!(jobs.try_recv().is_err());
        let answer = async {
            let Some(crate::execution::ProviderCommand::RunKaish { request, reply }) = jobs.recv().await else {
                panic!("expected RunKaish");
            };
            assert_eq!(request.program, "pwd");
            reply.send(Ok(kaijutsu_types::kaishd::RunKaishReply::Completed(kaijutsu_types::kaishd::RunOutcome {
                exit_code: 0,
                termination: kaijutsu_types::kaishd::Termination::Normal,
                stdout: b"/work/provider".to_vec(),
                stderr: Vec::new(),
                data_json: None,
                content_type: None,
                cwd: String::new(),
                truncated: false,
                duration_us: 10,
                source_head: None,
            }))).unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(run(call_write("pwd")), answer)
        }).await.unwrap();
        assert_eq!(result.unwrap().structured.unwrap()["stdout"], "/work/provider");
        drop(jobs);
        assert!(run(call_write("pwd")).await.unwrap().is_error);
        assert!(d.kernel().shell_operations().list_for_context(context).unwrap().is_empty());
        assert!(approval_ledger::ask::list_pending(d.kernel_db().lock().conn_for_ledger()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn bound_foreground_workspace_cancel_cancels_remote_op_and_returns_stream_closed() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("bound-cancel"), principal);
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id()).with_actor(principal, None);
        let (info, mut jobs) = d.kernel().execution().register("key".into(), kaijutsu_types::kaishd::Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "key".into(),
            workspace: "project".into(),
            workspace_root: "/work/provider".into(),
            generation: "one".into(),
            boot_id: [4u8; 16],
            conn_seq: 1,
            profile: kaijutsu_types::kaishd::Profile::ReadOnly,
            max_concurrent_ops: 4,
            confinement_backend: "none".into(),
            label: None,
        }).await.unwrap();
        d.kernel_db().lock().insert_execution_binding(context, &info.binding).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(context, binding).await.unwrap();

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let call_fut = broker.call_tool(call_write("pwd"), &cc, cancel);
        let provider_fut = async {
            let Some(crate::execution::ProviderCommand::RunKaish { request, reply: run_reply }) = jobs.recv().await else {
                panic!("expected RunKaish");
            };
            assert_eq!(request.program, "pwd");
            cancel_trigger.cancel();
            let Some(crate::execution::ProviderCommand::Cancel { op_id, reply }) = jobs.recv().await else {
                panic!("expected Cancel after caller cancellation");
            };
            assert_eq!(op_id, request.op_id);
            let _ = reply.send(Ok(true));
            run_reply
        };
        let (result, _keep_run_reply) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(call_fut, provider_fut)
        }).await.expect("bound foreground cancel stalled");
        assert!(matches!(result, Err(crate::mcp::McpError::Cancelled)), "expected McpError::Cancelled, got {result:?}");
    }

    #[tokio::test]
    async fn archived_context_refuses_both_shell_tools_without_receipts() {
        for read_only in [true, false] {
            for run_in_background in [true, false] {
                let (broker, d) = wired().await;
                let principal = PrincipalId::new();
                let context = crate::kj::test_helpers::register_rooted_context(&d, Some("archived-tool"), principal);
                d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
                let mut binding = ContextToolBinding::new();
                binding.grant(Capability::Facade(if read_only { "shell_readonly" } else { "shell" }.into()));
                broker.set_binding(context, binding).await.unwrap();
                d.kernel_db().lock().archive_context(context).unwrap();
                let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id())
                    .with_actor(principal, Some(PrincipalId::new()));
                let mut params = if read_only { call("echo must-not-run") } else { call_write("echo must-not-run") };
                params.arguments["run_in_background"] = serde_json::json!(run_in_background);
                let result = broker.call_tool(params, &cc, CancellationToken::new()).await;
                d.kernel().shutdown_runtime_worker().await.unwrap();
                let error = result.expect_err("archived context cannot start a new shell tool");
                assert!(error.to_string().contains("archived"), "{error}");
                assert!(d.kernel().shell_operations().list_for_context(context).unwrap().is_empty());
                assert!(d.block_store().block_snapshots(context).unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn shell_state_writeback_respects_read_only_policy() {
        for read_only in [true, false] {
            for run_in_background in [false, true] {
                let (broker, d) = wired().await;
                let principal = PrincipalId::new();
                let context = crate::kj::test_helpers::register_rooted_context(&d, Some("tool-state"), principal);
                d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
                let mut binding = ContextToolBinding::new();
                binding.grant(Capability::Facade(if read_only { "shell_readonly" } else { "shell" }.into()));
                broker.set_binding(context, binding).await.unwrap();
                let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id())
                    .with_actor(principal, Some(PrincipalId::new()));
                let code = "export TOOL_STATE=kept; echo $TOOL_STATE";
                if !read_only {
                    allow_uncovered(&d).await;
                }
                let mut params = if read_only { call(code) } else { call_write(code) };
                params.arguments["run_in_background"] = run_in_background.into();
                let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
                let body = body_of(&result);
                let envelope = if run_in_background {
                    wait_for_operation(&d, context, body["operation_id"].as_str().unwrap()).await.envelope.unwrap().to_value()
                } else { body };
                assert_eq!(envelope["stdout"], "kept\n");
                let env = d.kernel_db().lock().get_context_env(context).unwrap();
                assert_eq!(env.iter().find(|row| row.key == "TOOL_STATE").map(|row| row.value.as_str()),
                    if read_only { None } else { Some("kept") });
            }
        }
    }

    struct AfterCallerDrop(Arc<tokio::sync::Notify>);

    #[tokio::test]
    async fn worker_shutdown_settles_a_paused_result_hook() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId, GlobPattern};
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("shutdown-hook"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("shutdown-hook".into()), match_instance: None,
            match_tool: Some(GlobPattern("shell_readonly".into())), match_context: Some(context), match_principal: None,
            priority: 0, kaish_script_id: None, action: HookAction::Invoke(HookBody::Builtin {
                name: "shutdown-hook".into(), hook: Arc::new(ShutdownHook { entered: entered.clone(), release: release.clone() }) }),
        });
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let receipt = broker.call_tool(call_async("echo captured"), &cc, CancellationToken::new()).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await.unwrap();
        d.kernel().stop_runtime_worker();
        let id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
        let settled = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(outcome) = d.kernel().shell_operations().outcome(&id, context).unwrap() { break outcome; }
                tokio::task::yield_now().await;
            }
        }).await;
        release.notify_one();
        let outcome = settled.expect("shutdown must interrupt a hook that never returns");
        assert!(outcome.envelope().is_error());
        let crate::runtime::command_outcome::CommandExecution::Completed(raw) = outcome.execution
            else { panic!("shutdown discarded captured execution") };
        assert_eq!(raw.text_out(), "captured\n");
        wait_for_operation(&d, context, &id).await;
    }

    struct ShutdownHook {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl crate::mcp::Hook for ShutdownHook {
        async fn invoke(&self, _: &KernelCallParams, _: &CallContext, cancel: &tokio_util::sync::CancellationToken) -> McpResult<()> {
            self.entered.notify_one();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(crate::mcp::McpError::Cancelled),
                _ = self.release.notified() => {}
            }
            Ok(())
        }
    }

    #[async_trait]
    impl crate::mcp::Hook for AfterCallerDrop {
        async fn invoke(&self, _: &KernelCallParams, _: &CallContext, cancel: &tokio_util::sync::CancellationToken) -> McpResult<()> {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(crate::mcp::McpError::Cancelled),
                _ = self.0.notified() => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn asynchronous_shell_outlives_the_submitting_runtime() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId, GlobPattern};
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("detached-tool"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let release = Arc::new(tokio::sync::Notify::new());
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("after-caller-drop".into()), match_instance: None,
            match_tool: Some(GlobPattern("shell_readonly".into())), match_context: Some(context), match_principal: None,
            priority: 0, kaish_script_id: None, action: HookAction::Invoke(HookBody::Builtin {
                name: "after-caller-drop".into(), hook: Arc::new(AfterCallerDrop(release.clone())) }),
        });
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let (sent, received) = std::sync::mpsc::channel();
        crate::spawn_kaish_thread("tool-caller-test", move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let receipt = rt.block_on(broker.call_tool(call_async("echo caller-gone"), &cc, CancellationToken::new())).unwrap();
            sent.send(receipt).unwrap();
        }).unwrap().join().unwrap();
        let receipt = received.recv().unwrap();
        release.notify_one();
        let id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
        let result = wait_for_operation(&d, context, &id).await.envelope.unwrap();
        assert_eq!(result.stdout, "caller-gone\n");
        assert_eq!(result.status, ShellStatus::Done);
    }

    struct ReenterShell {
        broker: Weak<Broker>,
        count: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl crate::mcp::Hook for ReenterShell {
        async fn invoke(&self, params: &KernelCallParams, ctx: &CallContext, cancel: &tokio_util::sync::CancellationToken) -> McpResult<()> {
            let count = self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if count >= 8 { return Err(McpError::Protocol("test stopped unbounded shell hook recursion".into())); }
            let result = self.broker.upgrade().unwrap().call_tool(params.clone(), ctx, cancel.child_token()).await?;
            if result.is_error { Err(McpError::Protocol("nested shell tool failed".into())) } else { Ok(()) }
        }
    }

    #[tokio::test]
    async fn retained_shell_workers_preserve_the_hook_recursion_limit() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId, GlobPattern};
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("shell-hook-depth"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("reenter-shell".into()), match_instance: None,
            match_tool: Some(GlobPattern("shell_readonly".into())), match_context: Some(context), match_principal: None,
            priority: 0, kaish_script_id: None,
            action: HookAction::Invoke(HookBody::Builtin { name: "reenter-shell".into(),
                hook: Arc::new(ReenterShell { broker: Arc::downgrade(&broker), count: count.clone() }) }),
        });
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let result = broker.call_tool(call("echo depth"), &cc, CancellationToken::new()).await;
        assert!(count.load(std::sync::atomic::Ordering::SeqCst) <= crate::mcp::broker::MAX_HOOK_DEPTH as usize,
            "moving execution to a worker must not reset recursive hook depth");
        assert!(result.is_err());
    }

    struct PanickingResultHook;

    #[async_trait]
    impl crate::mcp::Hook for PanickingResultHook {
        async fn invoke(&self, _: &KernelCallParams, _: &CallContext, _cancel: &tokio_util::sync::CancellationToken) -> McpResult<()> {
            panic!("post-review hook panic sentinel");
        }
    }

    #[tokio::test]
    async fn result_review_checkpoint_failure_leaves_no_actionable_ask() {
        use crate::mcp::{HookAction, HookEntry, HookId, GlobPattern, AskSpec};
        for run_in_background in [true, false] {
            for table in ["shell_result_reviews", "shell_result_review_asks"] {
                let (broker, d) = wired().await;
                let principal = PrincipalId::new();
                let context = crate::kj::test_helpers::register_rooted_context(&d, Some("failed-review-admission"), principal);
                d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
                let mut binding = ContextToolBinding::new();
                binding.grant(Capability::Facade("shell_readonly".into()));
                broker.set_binding(context, binding).await.unwrap();
                broker.hooks().write().await.post_call.entries.push(HookEntry {
                    id: HookId("failed-review-checkpoint".into()), match_instance: None,
                    match_tool: Some(GlobPattern("shell_readonly".into())), match_context: Some(context), match_principal: None,
                    action: HookAction::Ask(AskSpec { description: Some("Review captured output".into()) }),
                    priority: 0, kaish_script_id: None,
                });
                d.kernel_db().lock().conn_for_ledger().execute_batch(&format!(
                    "CREATE TRIGGER fail_checkpoint BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'injected checkpoint fault'); END;"
                )).unwrap();
                let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
                let params = if run_in_background { call_async("echo captured") } else { call("echo captured") };
                let result = broker.call_tool(params, &cc, CancellationToken::new()).await;
                if !run_in_background {
                    let Err(McpError::Refused(refusal)) = result else {
                        panic!("failed checkpoint must refuse review (table={table}): {result:?}");
                    };
                    assert!(refusal.reason.contains("injected checkpoint fault"), "{refusal:?}");
                } else {
                    let id = body_of(&result.unwrap())["operation_id"].as_str().unwrap().to_owned();
                    let state = wait_for_operation(&d, context, &id).await;
                    assert!(state.envelope.unwrap().is_error());
                    let raw = d.kernel().shell_operations().outcome(&id, context).unwrap().unwrap();
                    let crate::runtime::command_outcome::CommandExecution::Completed(result) = raw.execution else { panic!("lost capture") };
                    assert_eq!(result.text_out(), "captured\n");
                }
                let asks: i64 = d.kernel_db().lock().conn_for_ledger().query_row(
                    "SELECT COUNT(*) FROM approvals WHERE origin='hook_result'", [], |row| row.get(0)).unwrap();
                assert_eq!(asks, 0, "checkpoint failure must roll back its ask, including abandoned rows");
                let reviews: i64 = d.kernel_db().lock().conn_for_ledger().query_row(
                    "SELECT COUNT(*) FROM shell_result_reviews", [], |row| row.get(0)).unwrap();
                assert_eq!(reviews, 0, "link failure must roll back its captured review too");
                d.kernel_db().lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_checkpoint").unwrap();
                d.kernel().shutdown_runtime_worker().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn tool_result_reviews_retain_execution_for_waiting_and_background_calls() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId, GlobPattern, AskSpec};
        for run_in_background in [true, false] {
            for decision in ["deny", "allow", "cancel", "shutdown", "panic"] {
                // The whole chain runs before its one ask, so a hook after
                // the reviewer that panics does so before anyone is asked.
                let allow = decision == "allow";
                let (broker, d) = wired().await;
                let principal = PrincipalId::new();
                let reviewer = PrincipalId::new();
                let context = crate::kj::test_helpers::register_rooted_context(&d, Some("tool-review"), principal);
                d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
                d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: reviewer, name: "tool-reviewer".into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
                let mut binding = ContextToolBinding::new();
                binding.grant(Capability::Facade("shell_readonly".into()));
                broker.set_binding(context, binding).await.unwrap();
                let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id()).with_actor(principal, Some(reviewer));
                let mut hooks = broker.hooks().write().await;
                for (id, action, priority) in [
                    ("tool-review", HookAction::Ask(AskSpec { description: Some("Review captured shell".into()) }), 0),
                    ("after-review", if decision == "panic" {
                        HookAction::Invoke(HookBody::Builtin { name: "panic-test".into(), hook: Arc::new(PanickingResultHook) })
                    } else { HookAction::ShortCircuit(KernelToolResult::text("reviewed tool output")) }, 1),
                ] {
                    hooks.post_call.entries.push(HookEntry { id: HookId(id.into()), match_instance: None,
                        match_tool: Some(GlobPattern("shell_readonly".into())), match_context: Some(context), match_principal: None,
                        action, priority, kaish_script_id: None });
                }
                drop(hooks);
                let params = if run_in_background { call_async("echo captured") } else { call("echo captured") };
                let cancel = CancellationToken::new();
                let result = tokio::time::timeout(std::time::Duration::from_secs(5),
                    broker.call_tool(params, &cc, cancel.clone())).await.expect("review releases the tool call");
                if decision == "panic" {
                    if run_in_background {
                        let operation = body_of(&result.unwrap())["operation_id"].as_str().unwrap().to_owned();
                        let state = wait_for_operation(&d, context, &operation).await;
                        assert!(state.envelope.unwrap().is_error(), "a panicking hook settles the operation as an error");
                    } else {
                        assert!(result.is_err(), "a panicking hook fails the call: {result:?}");
                    }
                    assert!(d.kernel_db().lock().list_pending_asks().unwrap().is_empty(), "nobody is asked");
                    assert!(d.kernel().shutdown_runtime_worker().await.is_err(), "the panic is reported at shutdown");
                    continue;
                }
                let operation = if run_in_background {
                    Some(body_of(&result.unwrap())["operation_id"].as_str().unwrap().to_owned())
                } else {
                    assert!(matches!(result, Err(McpError::Refused(ref r)) if r.kind == RefusalKind::Pending));
                    None
                };
                let ask = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let asks = d.kernel_db().lock().list_pending_asks().unwrap();
                        if let Some(ask) = asks.into_iter().find(|row| row.hook_id.as_deref() == Some("tool-review"))
                            && d.kernel().shell_operations().result_review_for_ask(&ask.request_id, context).unwrap().is_some() {
                            break ask;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.unwrap();
                assert!(ask.exec_source.is_none());
                let record = d.kernel().shell_operations().result_review_for_ask(&ask.request_id, context).unwrap().unwrap();
                assert_eq!(record.operation_id, operation);
                assert!(record.settled.is_none());
                if decision == "shutdown" {
                    d.kernel().stop_runtime_worker();
                } else if decision == "cancel" {
                    if let Some(operation) = &operation {
                        assert!(d.kernel().shell_operations().cancel(operation, context).await.unwrap());
                    } else { cancel.cancel(); }
                } else { answer_pending_ask(d.kernel_db().clone(), allow || decision == "panic"); }
                let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        if let Some(outcome) = d.kernel().shell_operations().result_review_for_ask(&ask.request_id, context)
                            .unwrap().unwrap().settled { break outcome; }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.unwrap();
                if matches!(decision, "cancel" | "shutdown") {
                    assert_eq!(d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap().status,
                        approval_ledger::types::ApprovalStatus::Abandoned);
                    assert!(d.kernel_db().lock().redeem_ask(&ask.request_id).is_err(), "cancellation must not authorize anything");
                }
                let envelope = settled.envelope();
                let expected_job = settled.exec_result();
                assert_eq!(envelope.is_error(), !allow);
                assert_eq!(envelope.stdout, if allow { "reviewed tool output" } else { "" });
                let crate::runtime::command_outcome::CommandExecution::Completed(raw) = settled.execution
                    else { panic!("lost captured tool execution") };
                assert_eq!(raw.text_out(), "captured\n");
                if decision == "panic" { assert!(d.kernel().shutdown_runtime_worker().await.is_err()); }
                if let Some(operation) = operation {
                    let state = wait_for_operation(&d, context, &operation).await;
                    let jobs = d.kernel().context_job_manager(context);
                    let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
                    let actual = tokio::time::timeout(std::time::Duration::from_secs(3), jobs.wait(job.id)).await.unwrap().unwrap();
                    assert_eq!(actual, expected_job, "job completion must preserve the retained review outcome");
                }
                else { assert!(d.block_store().block_snapshots(context).unwrap().is_empty()); }
            }
        }
    }

    #[tokio::test]
    async fn result_hooks_settle_the_command_instead_of_replacing_its_receipt() {
        use crate::mcp::{HookAction, HookEntry, HookId, GlobPattern};
        for (run_in_background, input) in [(true, ""), (true, "captured input"), (false, "captured input")] {
            let (broker, d) = wired().await;
            let principal = PrincipalId::new();
            let context = register_context(&d, Some("settled-tool"), None, principal);
            d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Facade("shell_readonly".into()));
            broker.set_binding(context, binding).await.unwrap();
            let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
            let replacement = serde_json::json!({"reviewed": true});
            broker.hooks().write().await.post_call.entries.push(HookEntry {
                id: HookId("replace-shell-result".into()), match_instance: Some(GlobPattern(ShellServer::INSTANCE_READONLY.into())),
                match_tool: Some(GlobPattern("shell_readonly".into())), match_context: Some(context), match_principal: None,
                priority: 0, kaish_script_id: None,
                action: HookAction::ShortCircuit(KernelToolResult { is_error: false,
                    content: vec![ToolContent::Text("replacement".into())], structured: Some(replacement.clone()) }),
            });
            let params = KernelCallParams { instance: InstanceId::new(ShellServer::INSTANCE_READONLY), tool: "shell_readonly".into(),
                arguments: serde_json::json!({"command": "cat", "stdin": input, "run_in_background": run_in_background}) };
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            let body = body_of(&result);
            let settled = if run_in_background {
                assert_eq!(body["status"], "running", "PostCall must not replace an admission receipt");
                let id = body["operation_id"].as_str().unwrap();
                let state = wait_for_operation(&d, context, id).await;
                let captured = d.kernel().shell_operations().outcome(id, context).unwrap().unwrap();
                let crate::runtime::command_outcome::CommandExecution::Completed(raw) = captured.execution
                    else { panic!("lost captured execution") };
                assert_eq!(raw.text_out(), input);
                let jobs = d.kernel().context_job_manager(context);
                let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
                assert_eq!(jobs.read_stdout(job.id).await.unwrap(), input.as_bytes(), "job streams retain raw observations");
                assert_eq!(jobs.wait(job.id).await.unwrap().text_out(), "replacement", "final job result honors hooks");
                let output = d.block_store().get_block_snapshot(context, &state.receipt.output_block_id).unwrap().unwrap();
                assert_eq!(output.content, "replacement");
                assert_eq!(output.output.unwrap().rich_json, Some(replacement.clone()));
                state.envelope.unwrap().to_value()
            } else { body };
            assert_eq!(settled["stdout"], "replacement");
            assert_eq!(settled["data"], replacement);
            assert!(settled["exit_code"].is_null(), "replacement has no physical exit");
        }
    }

    #[tokio::test]
    async fn completion_wake_requires_background_before_receipt_admission() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wake-foreground"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let mut params = call_omitted("echo never");
        params.arguments["wake_on_completion"] = true.into();
        let error = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap_err();
        assert!(error.to_string().contains("requires run_in_background"), "{error}");
        assert!(d.kernel().shell_operations().list_for_context(context).unwrap().is_empty());
    }

    #[tokio::test]
    async fn fast_background_completion_keeps_receipts_and_only_opt_in_omits_output() {
        use crate::runtime::completion_notice::{self, Source};
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wake-fast"), None, principal);
        let kernel = d.kernel();
        kernel.blocks().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        d.kernel_db().lock().assign_test_review(context, Some(principal), Some(PrincipalId::new())).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        for (wake, command, status, expect_notice, expect_output) in [
            (None, "echo receipt-canary", ShellStatus::Done, true, true),
            (Some(false), "echo receipt-canary", ShellStatus::Done, false, false),
            (Some(true), "echo receipt-canary", ShellStatus::Done, true, false),
            (Some(true), "echo receipt-canary; false", ShellStatus::Error, true, false),
        ] {
            let mut params = call_async(command);
            if let Some(value) = wake { params.arguments["wake_on_completion"] = value.into(); }
            let result = broker.call_tool(params, &cc, CancellationToken::new()).await.unwrap();
            let body = body_of(&result);
            let id = body["operation_id"].as_str().unwrap();
            let state = wait_for_operation(&d, context, id).await;
            let envelope = state.envelope.unwrap();
            assert_eq!(envelope.operation_id.as_deref(), Some(id));
            assert_eq!(envelope.status, status);
            assert!(envelope.stdout.contains("receipt-canary"));
            let notice = completion_notice::read(&d.kernel_db().lock(), &Source::Shell(id.into())).unwrap();
            if !expect_notice {
                assert!(notice.is_none(), "explicit false must suppress the direct background notice");
                continue;
            }
            let message = notice.expect("notice reserved").message.unwrap();
            assert!(message.contains(id) && message.contains(status.as_str()), "{message}");
            assert_eq!(message.contains("receipt-canary"), expect_output, "{message}");
            assert_eq!(message.contains("Output block:"), expect_output, "{message}");
        }
        assert_eq!(kernel.shell_operations().list_for_context(context).unwrap().len(), 4);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn async_default_runs_the_full_kaish_program_and_records_one_operation() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("async-program"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let epoch = d.kernel_db().lock().begin_continuation(context, 1).unwrap().epoch;
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let mut cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        cc.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(epoch));
        d.kernel_db().lock().begin_continuation(context, 2).unwrap();

        let receipt = broker.call_tool(call_async("echo first; echo second"), &cc, CancellationToken::new())
            .await.expect("async safe shell starts a kaish program");
        assert!(!receipt.is_error, "a receipt is not command failure: {receipt:?}");
        let body = body_of(&receipt);
        assert_eq!(body["status"], serde_json::json!("running"));
        let operation_id = body["operation_id"].as_str().expect("stable operation id").to_owned();
        assert!(body["ask_id"].is_null(), "safe builtin needs no approval");
        let state = d.kernel().shell_operations().get(&operation_id, context).unwrap().unwrap();
        assert_eq!(state.continuation_epoch, Some(epoch));

        let completed = wait_for_operation(&d, context, &operation_id).await;
        let envelope = completed.envelope.expect("completion envelope");
        assert_eq!(envelope.status, ShellStatus::Done);
        assert!(envelope.stdout.contains("first"));
        assert!(envelope.stdout.contains("second"));
        assert_eq!(d.kernel().shell_operations().list_for_context(context).unwrap().len(), 1);
    }

    /// A real model shell run whose output exceeds the cap spills, keeps the
    /// command's real exit code (not kaish's spill marker), and the durable
    /// output block, the operation envelope and the job agree.
    #[tokio::test]
    async fn spilled_output_keeps_the_real_exit_and_block_and_job_agree() {
        for (command, real_exit) in [("seq 1 12000", 0)] {
            // Foreground `call`.
            let (broker, d) = wired().await;
            let principal = PrincipalId::new();
            let context = register_context(&d, Some("spill-sync"), None, principal);
            d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Facade("shell_readonly".into()));
            broker.set_binding(context, binding).await.unwrap();
            let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
            let result = broker.call_tool(call(command), &cc, CancellationToken::new()).await.unwrap();
            let body = body_of(&result);
            assert_eq!(body["did_spill"], serde_json::json!(true), "`{command}` must spill: {body}");
            assert_eq!(body["exit_code"], serde_json::json!(real_exit), "`{command}` real exit: {body}");
            assert_eq!(result.is_error, real_exit != 0, "`{command}`: {body}");
            assert_eq!(body["status"], serde_json::json!(if real_exit == 0 { "done" } else { "error" }));
            let stdout = body["stdout"].as_str().unwrap();
            assert!(stdout.len() < 12000 * 5, "spilled stdout must be capped, got {} bytes", stdout.len());
            assert!(stdout.starts_with("1\n"), "the head is kept: {:?}", &stdout[..stdout.len().min(40)]);
            d.kernel().shutdown_runtime_worker().await.unwrap();

            // Background `call_async`.
            let (broker, d) = wired().await;
            let context = register_context(&d, Some("spill-async"), None, principal);
            d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Facade("shell_readonly".into()));
            broker.set_binding(context, binding).await.unwrap();
            let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
            let receipt = broker.call_tool(call_async(command), &cc, CancellationToken::new()).await.unwrap();
            let id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
            let state = wait_for_operation(&d, context, &id).await;
            let envelope = state.envelope.clone().expect("completion envelope");
            assert_eq!(envelope.did_spill, Some(true), "`{command}` async envelope must record the spill");
            assert_eq!(envelope.exit_code, Some(real_exit), "`{command}` async real exit");
            assert_eq!(envelope.status, if real_exit == 0 { ShellStatus::Done } else { ShellStatus::Error });

            let block = d.block_store().get_block_snapshot(context, &state.receipt.output_block_id).unwrap().unwrap();
            assert_eq!(
                block.status,
                if real_exit == 0 { kaijutsu_types::Status::Done } else { kaijutsu_types::Status::Error },
                "the output block's status must follow the real exit, not the spill marker"
            );
            assert_eq!(block.content, envelope.stdout, "block and envelope must carry the same capped text");

            let jobs = d.kernel().context_job_manager(context);
            let job = jobs.list().await.into_iter()
                .find(|job| Some(job.id.to_string()) == state.receipt.job_id)
                .expect("the operation's job");
            let result = jobs.wait(job.id).await.unwrap();
            assert!(result.did_spill, "the job's own result must record the spill");
            assert_eq!(result.original_code.unwrap_or(result.code), real_exit, "job real exit");
            assert_eq!(result.text_out(), envelope.stdout, "job and envelope must carry the same capped text");
            d.kernel().shutdown_runtime_worker().await.unwrap();
        }
    }

    /// A capped result is judged by the program's real exit, which is the
    /// last statement's. A spilled statement followed by a failing one reports
    /// the failure and still says output was capped. kaish assigns
    /// `original_code` per statement, so the envelope's
    /// `original_code.unwrap_or(code)` reads the last statement's exit.
    #[tokio::test]
    async fn spilled_statement_does_not_mask_a_later_failure() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("spill-mask"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let result = broker.call_tool(call("seq 1 12000; false"), &cc, CancellationToken::new()).await.unwrap();
        let body = body_of(&result);
        assert_eq!(body["did_spill"], serde_json::json!(true));
        assert_eq!(body["exit_code"], serde_json::json!(1), "the last statement failed: {body}");
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn async_safe_shell_denies_external_commands_without_host_fallback() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("async-safe-external"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        binding.grant(Capability::Exec);
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());

        let receipt = broker.call_tool(call_async("id"), &cc, CancellationToken::new())
            .await.expect("the async receipt is returned before kaish rejects external dispatch");
        let operation_id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
        let completed = wait_for_operation(&d, context, &operation_id).await;
        let envelope = completed.envelope.unwrap();
        assert!(envelope.is_error());
        assert!(!envelope.stdout.contains("uid="), "safe shell must not spawn id");
        assert!(envelope.stderr.contains("external") || envelope.stdout.contains("external"),
            "kaish must name the configured external-command refusal: {envelope:?}");
    }

    #[tokio::test]
    async fn pending_async_shell_write_has_a_durable_waiting_operation_and_ask() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&d, Some("async-pending"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: reviewer, name: "reviewer".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().assign_test_review(context, Some(principal), Some(reviewer)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id())
            .with_actor(principal, Some(reviewer));

        let mut params = call_write_async("echo waits-for-approval");
        params.arguments["wake_on_completion"] = true.into();
        let pending = broker.call_tool(params, &cc, CancellationToken::new())
            .await.expect("uncovered async write returns a durable waiting receipt");
        assert!(!pending.is_error, "waiting for approval is not execution failure: {pending:?}");
        let pending_body = body_of(&pending);
        assert!(pending_body["stderr"].as_str().unwrap().contains("wake_on_completion not armed"));
        assert_eq!(pending_body["status"], serde_json::json!("waiting"));
        let ask_id = pending_body["ask_id"].as_str().expect("ask id");
        assert!(d.kernel_db().lock().approval_pair_expected(ask_id).unwrap());
        assert!(d.kernel_db().lock().approval_pair_ready(ask_id).unwrap());
        let operation = d.kernel().shell_operations().get_by_ask(ask_id, context).unwrap()
            .expect("pending ask has a durable operation receipt");
        assert_eq!(operation.receipt.ask_id.as_deref(), Some(ask_id));
        assert!(operation.receipt.job_id.is_none(), "a pending ask must not start kaish");
        assert!(operation.completed_at.is_none());
        assert!(
            crate::runtime::completion_notice::read(
                &d.kernel_db().lock(),
                &crate::runtime::completion_notice::Source::Shell(operation.receipt.operation_id.clone()),
            ).unwrap().is_none(),
            "pending approval must not arm a separate direct shell notice"
        );
        let output = d.block_store().get_block_snapshot(context, &operation.receipt.output_block_id).unwrap().unwrap();
        assert_eq!(output.status, kaijutsu_types::Status::Waiting);
    }

    /// A context shares one kaish JobManager across ephemeral shell
    /// materializations. The read-only façade must never turn that shared
    /// manager into a cancellation handle for another operation.
    #[tokio::test]
    async fn safe_shell_cannot_cancel_a_context_operation_through_kaish_job_control() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("safe-job-control"), None, principal);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());

        let receipt = broker.call_tool(call_async("sleep 2"), &cc, CancellationToken::new())
            .await.expect("safe shell may run a read-only builtin asynchronously");
        let operation_id = body_of(&receipt)["operation_id"].as_str().unwrap().to_owned();
        let state = d.kernel().shell_operations().get(&operation_id, context).unwrap().unwrap();
        let job_id = state.receipt.job_id.expect("operation is attached to shared kaish job");

        let attempt = broker.call_tool(call(&format!("kill %{job_id}")), &cc, CancellationToken::new())
            .await.expect("job-control refusal is a shell result");
        assert!(attempt.is_error, "read-only shell must refuse cancellation through the shared manager");
        assert!(streams_of(&attempt).contains("job control") || streams_of(&attempt).contains("read-only"),
            "the refusal must name its capability boundary: {attempt:?}");
        let still_running = d.kernel().shell_operations().get(&operation_id, context).unwrap().unwrap();
        assert!(still_running.completed_at.is_none(), "a read-only job-control attempt must not cancel the operation");

        let write_attempt = broker.call_tool(
            call(&format!("echo altered > /v/jobs/{job_id}/stdout")),
            &cc,
            CancellationToken::new(),
        ).await.expect("read-only jobfs refusal is a shell result");
        assert!(write_attempt.is_error, "a safe shell must not write the shared job filesystem");
        assert!(streams_of(&write_attempt).contains("read-only") || streams_of(&write_attempt).contains("permission denied"),
            "jobfs write must fail loudly: {write_attempt:?}");
        d.kernel().shell_operations().cancel(&operation_id, context).await.unwrap();
    }

    #[tokio::test]
    async fn run_in_background_false_keeps_the_completed_result_contract() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("explicit-wait"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let result = broker.call_tool(call("echo explicit-wait"), &cc, CancellationToken::new()).await.unwrap();
        assert_eq!(body_of(&result)["status"], serde_json::json!("done"));
        assert!(streams_of(&result).contains("explicit-wait"));
        assert!(body_of(&result)["operation_id"].is_null());
    }

    /// The default itself, exercised through the broker: a call that omits
    /// `run_in_background` entirely must behave exactly like
    /// `run_in_background: false` — the finished envelope, not a receipt —
    /// because that is what the default means. Falsified by a broker call
    /// returning `running` with an `operation_id` for an omitted field.
    #[tokio::test]
    async fn omitted_run_in_background_waits_for_completion_by_default() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("default-run-in-background"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let result = broker.call_tool(call_omitted("echo default-run-in-background"), &cc, CancellationToken::new()).await.unwrap();
        assert_eq!(body_of(&result)["status"], serde_json::json!("done"),
            "omitting run_in_background must wait for completion, not return a receipt: {result:?}");
        assert!(streams_of(&result).contains("default-run-in-background"));
        assert!(body_of(&result)["operation_id"].is_null(),
            "a call that omits run_in_background must not mint an operation receipt");
    }

    /// A running operation receipt in `context` that occupies no runtime worker
    /// thread, so the `shell` call under test gets one immediately.
    fn running_operation(
        d: &Arc<crate::kj::KjDispatcher>,
        context: ContextId,
        principal: PrincipalId,
    ) -> String {
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let call = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        crate::runtime::tool_command::create_operation(d.kernel(), &call, "sleep 30", None)
            .expect("register a running operation")
            .operation_id
    }

    #[tokio::test]
    async fn brief_operation_wait_reports_the_exit_without_replaying_the_command_or_output() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-brief"), None, principal);
        d.kernel_db().lock().update_performer(context, Some(principal)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let id = running_operation(&d, context, principal);
        d.kernel().shell_operations().mark_waiting(&id, "ask-for-build").unwrap();
        let command = format!("kj wait --operation '{id}' --timeout 0");
        let brief = format!("{command} --brief");
        let poll = broker.call_tool(call(&brief), &cc, CancellationToken::new()).await.unwrap();
        assert!(!poll.is_error, "{}", streams_of(&poll));
        let body = body_of(&poll);
        assert_eq!(body["data"]["status"], "running", "{body}");
        assert_eq!(body["data"]["timed_out"], true);
        assert!(body["data"]["state"]["envelope"].is_null());
        assert!(!body.to_string().contains("sleep 30"));
        assert!(streams_of(&poll).contains("last ask: ask-for-build"), "{body}");

        let mut envelope = kaijutsu_types::shell_envelope::ShellEnvelope::new(
            kaijutsu_types::shell_envelope::ShellStatus::Error,
        );
        envelope.exit_code = Some(3);
        envelope.stdout = "stdout-marker".repeat(1000);
        envelope.stderr = "stderr-marker".into();
        envelope.data = Some(serde_json::json!({"nested-marker":true}));
        d.kernel().shell_operations().complete(&id, envelope).unwrap();
        let result = broker.call_tool(call(&brief), &cc, CancellationToken::new()).await.unwrap();
        let body = body_of(&result);
        assert_eq!(body["exit_code"], 0, "the wait itself succeeded: {body}");
        assert_eq!(body["data"]["id"], id);
        assert_eq!(body["data"]["status"], "done");
        assert_eq!(body["data"]["state"]["envelope"]["status"], "error");
        assert_eq!(body["data"]["state"]["envelope"]["exit_code"], 3);
        assert!(streams_of(&result).contains("error, exit 3"));
        assert!(streams_of(&result).contains("last ask: ask-for-build"), "{body}");
        assert!(!body.to_string().contains("-marker"));
        assert!(!body.to_string().contains("sleep 30"));
        let full = broker.call_tool(call(&command), &cc, CancellationToken::new()).await.unwrap();
        assert_eq!(body_of(&full)["data"]["state"]["envelope"]["stdout"], "stdout-marker".repeat(1000));
    }

    /// A `kj wait` inside a shell call with a short `timeout_ms` must return
    /// its status cleanly, not be killed by the shell harness. The outer shell
    /// timeout is a budget for the wait to finish inside, not a failure.
    ///
    /// Falsified before the fix: `kj wait`'s default 120s deadline outlived
    /// `timeout_ms: 250`, so the shell killed it as an error with
    /// `killed after timeout_ms 250: pass a larger timeout_ms ...`.
    #[tokio::test]
    async fn wait_inside_a_short_shell_timeout_returns_status_not_a_kill() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-budget"), None, principal);
        d.kernel_db().lock().update_performer(context, Some(principal)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let operation_id = running_operation(&d, context, principal);

        let mut params = call(&format!("kj wait --operation '{operation_id}'"));
        params.arguments["timeout_ms"] = serde_json::json!(250);
        let started = std::time::Instant::now();
        let result = broker
            .call_tool(params, &cc, CancellationToken::new())
            .await
            .expect("a wait that reaches its budget is a result, not a fault");
        let body = body_of(&result);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "the wait obeyed its budget: {:?}", started.elapsed());
        assert!(!result.is_error, "a wait timeout is clean, not an error: {body}");
        assert_eq!(body["status"], serde_json::json!("done"), "the kj wait command itself succeeded: {body}");
        assert_eq!(body["exit_code"], serde_json::json!(0), "{body}");
        let stdout = body["stdout"].as_str().unwrap_or_default();
        assert!(stdout.contains(&format!("operation {operation_id}: running")), "status readout missing: {body}");
        assert!(stdout.contains("Timeout reached."), "a crisp timeout note, not an error trace: {body}");
        let stderr = body["stderr"].as_str().unwrap_or_default();
        assert!(!stderr.contains("killed after timeout_ms"), "must not be killed as an error: {body}");
        assert!(!stderr.contains("pass a larger timeout_ms"), "{body}");
    }

    /// A statement before `kj wait` spends the same budget: the wait clamps
    /// against the watchdog's execution-start anchor, so a compound
    /// `sleep; kj wait` still returns cleanly rather than being killed.
    #[tokio::test]
    async fn a_statement_before_wait_uses_the_shared_execution_deadline_anchor() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-compound"), None, principal);
        d.kernel_db().lock().update_performer(context, Some(principal)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let operation_id = running_operation(&d, context, principal);

        let mut params = call(&format!("sleep 0.3; kj wait --operation '{operation_id}'"));
        params.arguments["timeout_ms"] = serde_json::json!(1500);
        let started = std::time::Instant::now();
        let result = broker
            .call_tool(params, &cc, CancellationToken::new())
            .await
            .expect("a wait that reaches the budget is a result, not a fault");
        let body = body_of(&result);
        let elapsed = started.elapsed();
        assert!(elapsed >= std::time::Duration::from_millis(800), "the wait used the remaining budget: {elapsed:?} {body}");
        assert!(elapsed < std::time::Duration::from_secs(5), "the wait stayed inside its shell budget: {elapsed:?} {body}");
        assert!(!result.is_error, "the preceding statement must not push the wait into a kill: {body}");
        assert_eq!(body["status"], serde_json::json!("done"), "{body}");
        assert_eq!(body["exit_code"], serde_json::json!(0), "{body}");
        let stdout = body["stdout"].as_str().unwrap_or_default();
        assert!(stdout.contains(&format!("operation {operation_id}: running")), "{body}");
        assert!(stdout.contains("Timeout reached."), "{body}");
        assert!(!body["stderr"].as_str().unwrap_or_default().contains("killed after timeout_ms"), "{body}");
    }

    /// `--timeout 0` is an instant poll: it reports a running operation with
    /// exit 0 and no error envelope.
    #[tokio::test]
    async fn wait_timeout_zero_polls_without_blocking_or_error() {
        let (broker, d) = wired().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-zero"), None, principal);
        d.kernel_db().lock().update_performer(context, Some(principal)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell_readonly".into()));
        broker.set_binding(context, binding).await.unwrap();
        let cc = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        let operation_id = running_operation(&d, context, principal);

        let started = std::time::Instant::now();
        let result = broker
            .call_tool(call(&format!("kj wait --operation '{operation_id}' --timeout 0")), &cc, CancellationToken::new())
            .await
            .unwrap();
        let body = body_of(&result);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "zero timeout must not block: {:?}", started.elapsed());
        assert!(!result.is_error, "{body}");
        assert_eq!(body["status"], serde_json::json!("done"), "{body}");
        assert_eq!(body["exit_code"], serde_json::json!(0), "{body}");
        let stdout = body["stdout"].as_str().unwrap_or_default();
        assert!(stdout.contains(&format!("operation {operation_id}: running")), "{body}");
        assert!(stdout.contains("Timeout reached."), "{body}");
        assert_eq!(body["stderr"], serde_json::json!(""), "a normal timeout writes no stderr block: {body}");
    }

    #[test]
    fn writable_shell_description_matches_gate_routing_for_kaish_builtins() {
        let desc = tool_description();
        assert!(
            !desc.contains("Read-only builtins and `kj` reads run immediately"),
            "writable shell description must not claim kaish read-only builtins bypass the gate: {desc}"
        );
        assert!(desc.contains("Read-only `kj` commands"), "{desc}");
        assert!(desc.contains("kaish builtins"), "{desc}");
        assert!(desc.contains("approval gate"), "{desc}");
    }

}
