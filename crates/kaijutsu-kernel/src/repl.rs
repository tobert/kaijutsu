//! Kernel-hosted persistent kaish REPL sessions (`Ctrl+Z`).
//!
//! A REPL session is a lightweight kernel object associated with a context,
//! not a child context: it creates no blocks, never hydrates into an LLM turn,
//! and follows its context across rotations (`ReplManager::rebind_context`).
//! Each session owns a persistent `EmbeddedKaish` (cwd, shell/env vars, `$?`,
//! dedicated `JobManager`) plus a bounded transcript and history buffer so a
//! player can `Ctrl+Z`, work in kaish, and `fg` back without losing state
//! across reconnects or client switches.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use async_trait::async_trait;
use kaijutsu_types::{ContextId, PrincipalId, SessionId};
use kaish_kernel::interpreter::ExecResult;
use kaish_kernel::scheduler::{JobId, JobManager, JobStatus};
use kaish_kernel::tools::{Tool, ToolArgs, ToolCtx, ToolSchema};
use kaish_kernel::ExecuteOptions;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::kj::KjDispatcher;
use crate::mcp::ShellHookVerdict;
use crate::runtime::context_engine::{session_context_map, SessionContextMap};
use crate::runtime::context_shell::{ContextShellInputs, ShellCwd, ShellIdentity};
use crate::runtime::embedded_kaish::{EmbeddedKaish, OutputProfile, ShellMode, ShellSpec};

/// Maximum transcript entries retained per REPL session.
const MAX_ENTRIES: usize = 200;
/// Maximum command history lines retained per REPL session.
const MAX_HISTORY: usize = 500;
/// Maximum bytes stored per entry for stdout or stderr (keeps `repl_attach`
/// snapshots well within Cap'n Proto traversal limits).
const MAX_ENTRY_STREAM_BYTES: usize = 64 * 1024;

/// Monotonic identifier for a live kernel REPL session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReplId(pub u64);

impl ReplId {
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for ReplId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Which kind of job a [`ReplJobInfo`] row represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplJobKind {
    /// The suspended client (TUI or GUI) that dropped into this REPL via `Ctrl+Z`.
    Client,
    /// A kaish background job running in this REPL's `JobManager`.
    Kaish,
    /// A suspended kernel `vi` editor session owned by this principal.
    Editor,
}

/// One row in the REPL's unified job table (`jobs` / status strip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplJobInfo {
    /// Job number (`0` for the suspended client, kaish `JobId` for bg jobs,
    /// or `EditorSessionId` for suspended `vi` sessions).
    pub id: u64,
    pub kind: ReplJobKind,
    pub status: String,
    pub command: String,
    /// True for the `+` (default `fg`) job.
    pub current: bool,
}

/// One executed command and its captured output in a REPL transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplEntry {
    pub id: u64,
    pub command: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    /// Serialized structured `ExecResult.data` when present and non-null.
    pub data_json: Option<String>,
}

/// Full client-facing state of a REPL session on attach or reset.
#[derive(Debug, Clone)]
pub struct ReplSnapshot {
    pub repl_id: ReplId,
    pub context_id: ContextId,
    pub cwd: String,
    pub last_exit_code: i32,
    pub entries: Vec<ReplEntry>,
    pub history: Vec<String>,
    pub jobs: Vec<ReplJobInfo>,
}

/// Result of executing one command in a REPL session.
#[derive(Debug, Clone)]
pub struct ReplExecReply {
    pub entry: ReplEntry,
    pub cwd: String,
    pub jobs: Vec<ReplJobInfo>,
    /// True when `fg` targeted the suspended client (return to TUI/app).
    pub resume_client: bool,
    /// True when `suspend` asked the client to raise `SIGTSTP`.
    pub host_suspend: bool,
}

/// Side-effect signal raised by a REPL job-control builtin (`fg`, `suspend`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplAction {
    ResumeClient,
    HostSuspend,
}

struct ReplBufferState {
    entries: VecDeque<ReplEntry>,
    history: VecDeque<String>,
    next_entry_id: u64,
    last_exit_code: i32,
}

impl Default for ReplBufferState {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            history: VecDeque::new(),
            next_entry_id: 1,
            last_exit_code: 0,
        }
    }
}

/// One live, persistent kaish REPL session owned by the kernel.
pub struct ReplSession {
    id: ReplId,
    context_id: Mutex<ContextId>,
    principal: PrincipalId,
    /// The REPL's own session, not a connection's.
    session_id: SessionId,
    opened_by: SessionId,
    suspended_client: Arc<Mutex<Option<String>>>,
    pending_action: Arc<Mutex<Option<ReplAction>>>,
    kaish: EmbeddedKaish,
    jobs: Arc<JobManager>,
    state: Mutex<ReplBufferState>,
    exec_lock: tokio::sync::Mutex<()>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

impl ReplSession {
    pub fn id(&self) -> ReplId {
        self.id
    }

    pub fn principal(&self) -> PrincipalId {
        self.principal
    }

    pub fn context_id(&self) -> ContextId {
        *self.context_id.lock()
    }

    /// The context the REPL's shell runs in now. `kj context switch` inside
    /// the REPL moves it without moving the associated context
    /// ([`Self::context_id`]); rotation moves both.
    pub fn running_context(&self) -> ContextId {
        // `build_session` and `rebind_context` always set the shell's context.
        self.kaish.context_id().unwrap_or_else(|| self.context_id())
    }

    /// Update the associated context (e.g., when a context rotates to a successor).
    pub fn rebind_context(&self, new_context: ContextId) {
        *self.context_id.lock() = new_context;
        self.kaish.set_context_id(new_context);
    }

    /// Record or update the suspended client label shown as job `[0]`.
    pub fn set_suspended_client(&self, label: Option<String>) {
        *self.suspended_client.lock() = label;
    }

    /// Cancel any currently executing foreground command without poisoning the session.
    pub fn interrupt(&self) -> bool {
        if let Some(cancel) = self.active_cancel.lock().as_ref() {
            cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Snapshot current cwd, entries, history, and unified jobs.
    pub async fn snapshot(&self, kernel: &crate::Kernel) -> ReplSnapshot {
        let cwd = self.kaish.cwd().await.to_string_lossy().into_owned();
        let jobs = self.list_jobs(kernel).await;
        let state = self.state.lock();
        ReplSnapshot {
            repl_id: self.id,
            context_id: self.context_id(),
            cwd,
            last_exit_code: state.last_exit_code,
            entries: state.entries.iter().cloned().collect(),
            history: state.history.iter().cloned().collect(),
            jobs,
        }
    }

    /// List unified jobs: suspended client (`[0]`), kaish bg jobs, and suspended `vi`.
    pub async fn list_jobs(&self, kernel: &crate::Kernel) -> Vec<ReplJobInfo> {
        let client_label = self.suspended_client.lock().clone();
        let kaish_jobs = self.jobs.list().await;
        let editor = kernel.most_recent_editor(self.principal);
        assemble_jobs(client_label.as_deref(), &kaish_jobs, editor)
    }

    /// Execute one kaish statement in this persistent REPL. The statement
    /// checks the running context's `shell` facade, runs `PreCall` hooks and
    /// gate tiers, records a durable receipt in `repl_receipts` (without
    /// adding blocks to the conversation log), and runs `PostCall` / `OnError`
    /// hooks. Anything but an allow returns `Err` with the refusal's text.
    pub async fn execute(&self, kernel: &crate::Kernel, code: &str) -> Result<ReplExecReply, String> {
        self.execute_for(kernel, code, self.opened_by).await
    }

    /// [`Self::execute`] for the connection `caller`.
    pub async fn execute_for(&self, kernel: &crate::Kernel, code: &str, caller: SessionId) -> Result<ReplExecReply, String> {
        let expected_ctx = self.running_context();
        self.execute_for_context(kernel, code, caller, expected_ctx).await
    }

    /// [`Self::execute_for`] pinned to the context `expected_ctx` that the
    /// caller already admitted, refusing if the REPL switched contexts before
    /// acquiring `exec_lock` or if `expected_ctx` holds only `shell_readonly`.
    pub async fn execute_for_context(
        &self,
        kernel: &crate::Kernel,
        code: &str,
        caller: SessionId,
        expected_ctx: ContextId,
    ) -> Result<ReplExecReply, String> {
        let _guard = self.exec_lock.lock().await;
        // The REPL outlives connections; its keys are the caller's.
        kernel.run_session_for(self.session_id, caller);
        let running_ctx = self.running_context();
        if running_ctx != expected_ctx {
            return Err("repl: running context changed during admission; retry".into());
        }
        kernel.kernel_db().lock().require_local_execution(running_ctx).map_err(|e| e.to_string())?;
        // Check the running context's shell facade on every execution (#18).
        let policy = kernel
            .broker()
            .check_shell_facade(&running_ctx)
            .await
            .map_err(|e| e.as_refusal().map_or_else(|| format!("shell: {e}"), |r| r.reason))?;
        if matches!(policy, crate::runtime::context_shell::ShellPolicy::ReadOnly) {
            return Err("repl: this context holds only shell_readonly; the persistent REPL is writable".into());
        }
        // The gate judges names against the running context's stored PATH, and
        // this shell outlives both a switch and a change to it.
        let inputs = ContextShellInputs::load(kernel, running_ctx, false, ShellCwd::Context)
            .await.map_err(|e| format!("could not read the context's PATH: {e}"))?;
        self.kaish.set_path(inputs.environment().remove("PATH")).await.map_err(|e| e.to_string())?;
        let trimmed = code.trim();
        if !trimmed.is_empty() {
            let mut st = self.state.lock();
            if st.history.back().map(String::as_str) != Some(trimmed) {
                st.history.push_back(trimmed.to_string());
                while st.history.len() > MAX_HISTORY {
                    st.history.pop_front();
                }
            }
        }
        *self.pending_action.lock() = None;

        let cancel = CancellationToken::new();
        *self.active_cancel.lock() = Some(cancel.clone());
        let created_at = kaijutsu_types::now_millis() as i64;
        // The hooks see the identity the REPL's shell runs `kj` as: the
        // principal and session that opened it (see `build_session`), in the
        // context the shell runs in now.
        let call = crate::mcp::CallContext::new(self.principal, running_ctx, self.session_id, kernel.id())
            .with_actor(self.principal, None);
        // The reply has no refusal arm and no place for a hook's substitute
        // result, so each of those fails the call instead.
        let mut approved = None;
        let admitted = match kernel.broker().shell_pre_call_hooks(code, &call, &cancel).await {
            ShellHookVerdict::Proceed(check) => {
                approved = check.approved.then(|| check.values.clone());
                self.kaish.hold_scripts(check.scripts.clone());
                match crate::council::programs::verify_judged(kernel.vfs().as_ref(), &check.files).await {
                    Ok(()) => check.still_holds(kernel, running_ctx).await,
                    changed => changed,
                }
            }
            ShellHookVerdict::ShortCircuit(_) => Err("nothing was run: a pre-call hook answered in the statement's place, \
                and the REPL has no reply for a substitute result".to_string()),
            ShellHookVerdict::Denied(refusal) => Err(refusal.to_string()),
        };
        if let Err(refusal) = admitted {
            *self.active_cancel.lock() = None;
            if let Err(e) = kernel.shell_operations().record_repl_receipt(
                self.id.as_u64(), running_ctx, self.principal, self.session_id, code,
                None, "refused", Some(&refusal), created_at,
            ) {
                tracing::warn!(%e, "failed to record refused REPL receipt");
            }
            return Err(refusal);
        }
        let opts = ExecuteOptions::new().with_cancel_token(cancel.clone());

        // An approved run gets the values the ask recorded, for this
        // statement; the REPL has its own again afterwards.
        let mut kept = Vec::new();
        if let Some(recorded) = approved.filter(|recorded| !recorded.is_empty()) {
            for (name, _) in &recorded {
                let value = match self.kaish.get_var(name).await {
                    Some(kaish_kernel::ast::Value::String(value)) => Some(value),
                    Some(other) => Some(kaish_kernel::interpreter::value_to_json(&other).to_string()),
                    None => None,
                };
                kept.push((name.clone(), value));
            }
            if let Err(error) = self.kaish.apply_ask_env(&recorded).await {
                *self.active_cancel.lock() = None;
                return Err(format!("the values this approval recorded could not be restored, so nothing ran: {error:#}"));
            }
        }
        let started = Instant::now();
        let outcome = self.kaish.execute_with_options(code, opts).await;
        if let Err(error) = self.kaish.apply_ask_env(&kept).await {
            tracing::warn!(%error, "the REPL's own values could not be restored after an approved statement");
        }
        let hook_params = crate::mcp::Broker::shell_hook_params(code);
        let post_verdict = match &outcome {
            Ok(result) => {
                let hook_result = crate::runtime::command_result::exec_result_to_hook_tool_result(result);
                kernel.broker().result_post_call_hooks(&hook_params, &call, &hook_result, None, &cancel).await
            }
            Err(err) => {
                let mcp_err = crate::mcp::McpError::Protocol(err.to_string());
                kernel.broker().result_error_hooks(&hook_params, &call, &mcp_err, None, &cancel).await
            }
        };
        *self.active_cancel.lock() = None;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let post_refusal = match post_verdict {
            ShellHookVerdict::Proceed(_) => None,
            ShellHookVerdict::ShortCircuit(_) => Some(
                "a post-call hook replaced the REPL result, which the REPL reply cannot carry".to_string(),
            ),
            ShellHookVerdict::Denied(refusal) => Some(refusal.to_string()),
        };

        let (stdout, stderr, exit_code, data_json) = match outcome {
            Ok(result) => {
                let data_json = result.data.as_ref().and_then(|v| {
                    let json = kaish_kernel::interpreter::value_to_json(v);
                    if json.is_null() {
                        None
                    } else {
                        serde_json::to_string(&json).ok()
                    }
                });
                (result.text_out().into_owned(), result.err, result.code as i32, data_json)
            }
            Err(err) => (String::new(), err.to_string(), 1, None),
        };
        if let Err(e) = kernel.shell_operations().record_repl_receipt(
            self.id.as_u64(),
            running_ctx,
            self.principal,
            self.session_id,
            code,
            Some(exit_code),
            if post_refusal.is_some() { "refused" } else if exit_code == 0 { "done" } else { "error" },
            post_refusal.as_deref(),
            created_at,
        ) {
            tracing::warn!(%e, "failed to record REPL receipt");
        }
        if let Some(refusal) = post_refusal {
            return Err(refusal);
        }

        let action = self.pending_action.lock().take();
        let resume_client = matches!(action, Some(ReplAction::ResumeClient));
        let host_suspend = matches!(action, Some(ReplAction::HostSuspend));

        let entry = {
            let mut st = self.state.lock();
            let id = st.next_entry_id;
            st.next_entry_id += 1;
            st.last_exit_code = exit_code;
            let entry = ReplEntry {
                id,
                command: code.trim().to_string(),
                stdout: truncate_stream(stdout, MAX_ENTRY_STREAM_BYTES),
                stderr: truncate_stream(stderr, MAX_ENTRY_STREAM_BYTES),
                exit_code,
                elapsed_ms,
                data_json,
            };
            // Don't clutter the transcript with bare `fg` that immediately leaves the REPL.
            if !resume_client {
                st.entries.push_back(entry.clone());
                while st.entries.len() > MAX_ENTRIES {
                    st.entries.pop_front();
                }
            }
            entry
        };

        let cwd = self.kaish.cwd().await.to_string_lossy().into_owned();
        let jobs = self.list_jobs(kernel).await;
        Ok(ReplExecReply {
            entry,
            cwd,
            jobs,
            resume_client,
            host_suspend,
        })
    }
}

/// Build the unified job list and mark the `+` (default `fg`) job.
///
/// Priority for `+`:
/// 1. Most recent running kaish background job (matches Unix shell `cmd &` → `fg`).
/// 2. Suspended kernel `vi` editor session.
/// 3. Suspended client (`[0]`, e.g. `kaijutsu-tui (coder-1)`).
fn assemble_jobs(
    client_label: Option<&str>,
    kaish_jobs: &[kaish_kernel::scheduler::JobInfo],
    editor: Option<(crate::editor::EditorSessionId, String)>,
) -> Vec<ReplJobInfo> {
    let mut rows = Vec::new();
    if let Some(label) = client_label {
        rows.push(ReplJobInfo {
            id: 0,
            kind: ReplJobKind::Client,
            status: "Stopped".to_string(),
            command: label.to_string(),
            current: false,
        });
    }
    for job in kaish_jobs {
        let status = match job.status {
            JobStatus::Running => "Running",
            JobStatus::Done => "Done",
            JobStatus::Failed => "Failed",
            JobStatus::Killed => "Killed",
            _ => "Unknown",
        };
        rows.push(ReplJobInfo {
            id: job.id.0,
            kind: ReplJobKind::Kaish,
            status: status.to_string(),
            command: job.command.clone(),
            current: false,
        });
    }
    if let Some((session_id, path)) = editor {
        rows.push(ReplJobInfo {
            id: session_id.as_u64(),
            kind: ReplJobKind::Editor,
            status: "Stopped".to_string(),
            command: format!("vi {path}"),
            current: false,
        });
    }

    // Mark the `+` job.
    let current_idx = rows
        .iter()
        .rposition(|j| j.kind == ReplJobKind::Kaish && j.status == "Running")
        .or_else(|| rows.iter().rposition(|j| j.kind == ReplJobKind::Editor))
        .or_else(|| rows.iter().position(|j| j.kind == ReplJobKind::Client));
    if let Some(idx) = current_idx {
        rows[idx].current = true;
    }
    rows
}

/// Unified `jobs` builtin inside a REPL session.
struct ReplJobsBuiltin {
    dispatcher: Arc<KjDispatcher>,
    principal: PrincipalId,
    suspended_client: Arc<Mutex<Option<String>>>,
    jobs: Arc<JobManager>,
}

#[async_trait]
impl Tool for ReplJobsBuiltin {
    fn name(&self) -> &str {
        "jobs"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "jobs",
            "List the suspended client, background kaish jobs, and suspended vi sessions.",
        )
    }

    async fn execute(&self, _args: ToolArgs, _ctx: &mut dyn ToolCtx) -> ExecResult {
        let client_label = self.suspended_client.lock().clone();
        let kaish_jobs = self.jobs.list().await;
        let editor = self.dispatcher.kernel().most_recent_editor(self.principal);
        let rows = assemble_jobs(client_label.as_deref(), &kaish_jobs, editor);

        if rows.is_empty() {
            let mut result = ExecResult::success(String::new());
            result.data = Some(kaish_kernel::interpreter::json_to_value(serde_json::Value::Array(Vec::new())));
            return result;
        }
        let mut out = String::new();
        let mut json_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let marker = if row.current { '+' } else { ' ' };
            let tag = match row.kind {
                ReplJobKind::Client => format!("[{}]{}", row.id, marker),
                ReplJobKind::Kaish => format!("[{}]{}", row.id, marker),
                ReplJobKind::Editor => format!("[vi:{}]{}", row.id, marker),
            };
            out.push_str(&format!("{tag:<8} {:<10} {}\n", row.status, row.command));
            json_rows.push(serde_json::json!({
                "id": row.id,
                "kind": match row.kind {
                    ReplJobKind::Client => "client",
                    ReplJobKind::Kaish => "kaish",
                    ReplJobKind::Editor => "editor",
                },
                "status": row.status,
                "command": row.command,
                "current": row.current,
            }));
        }
        let mut result = ExecResult::success(out);
        result.data = Some(kaish_kernel::interpreter::json_to_value(serde_json::Value::Array(json_rows)));
        result
    }
}

/// Unified `fg` builtin inside a REPL session.
struct ReplFgBuiltin {
    dispatcher: Arc<KjDispatcher>,
    principal: PrincipalId,
    suspended_client: Arc<Mutex<Option<String>>>,
    pending_action: Arc<Mutex<Option<ReplAction>>>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    jobs: Arc<JobManager>,
}

#[async_trait]
impl Tool for ReplFgBuiltin {
    fn name(&self) -> &str {
        "fg"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "fg",
            "Resume the suspended client (`fg`, `fg %0`, `fg tui`), a kaish background job (`fg %N`), or a suspended vi session (`fg vi`).",
        )
        .example("Return to the TUI", "fg")
        .example("Return to the TUI while leaving bg jobs running", "fg tui")
        .example("Foreground kaish background job 1", "fg %1")
    }

    async fn execute(&self, args: ToolArgs, _ctx: &mut dyn ToolCtx) -> ExecResult {
        let target = args
            .positional
            .first()
            .map(kaish_kernel::interpreter::value_to_string);

        match target.as_deref().map(str::trim) {
            None | Some("") | Some("%+") | Some("+") => {
                // Match `assemble_jobs` `+` priority: running kaish job > suspended vi > client.
                let kaish_jobs = self.jobs.list().await;
                if let Some(running) = kaish_jobs.iter().rev().find(|j| j.status == JobStatus::Running) {
                    let cancel = self.active_cancel.lock().clone();
                    return foreground_kaish_job(&self.jobs, running.id, cancel).await;
                }
                if self.dispatcher.kernel().most_recent_editor(self.principal).is_some() {
                    return foreground_editor(&self.dispatcher, self.principal).await;
                }
                if self.suspended_client.lock().is_some() {
                    *self.pending_action.lock() = Some(ReplAction::ResumeClient);
                    return ExecResult::success(String::new());
                }
                ExecResult::failure(1, "fg: no current job")
            }
            Some("0") | Some("%0") | Some("tui") | Some("%tui") | Some("app") | Some("%app") => {
                if self.suspended_client.lock().is_some() {
                    *self.pending_action.lock() = Some(ReplAction::ResumeClient);
                    ExecResult::success(String::new())
                } else {
                    ExecResult::failure(1, "fg: no suspended client")
                }
            }
            Some("vi") | Some("%vi") => foreground_editor(&self.dispatcher, self.principal).await,
            Some(spec) => {
                let raw = spec.strip_prefix('%').unwrap_or(spec);
                match raw.parse::<u64>() {
                    Ok(id) if id > 0 => {
                        let cancel = self.active_cancel.lock().clone();
                        foreground_kaish_job(&self.jobs, JobId(id), cancel).await
                    }
                    _ => ExecResult::failure(1, format!("fg: {spec}: no such job")),
                }
            }
        }
    }
}

async fn foreground_kaish_job(
    jobs: &JobManager,
    id: JobId,
    cancel: Option<CancellationToken>,
) -> ExecResult {
    let waited = match cancel {
        Some(token) => {
            tokio::select! {
                res = jobs.wait(id) => res,
                _ = token.cancelled() => {
                    return ExecResult::failure(130, format!("fg: %{}: interrupted", id.0));
                }
            }
        }
        None => jobs.wait(id).await,
    };
    match waited {
        Some(result) => result,
        None => ExecResult::failure(1, format!("fg: %{}: no such job", id.0)),
    }
}

fn truncate_stream(s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push_str("\n… (truncated)");
    out
}

async fn foreground_editor(dispatcher: &KjDispatcher, principal: PrincipalId) -> ExecResult {
    match dispatcher.kernel().resume_editor(Some(principal)).await {
        Ok((id, st)) => {
            let mut result = ExecResult::success(format!("resuming editor session {}", id.as_u64()));
            result.data = Some(kaish_kernel::interpreter::json_to_value(st.to_json(id)));
            result
        }
        Err(e) => ExecResult::failure(1, e),
    }
}

/// `suspend` builtin: asks the client (TUI) to raise real Unix `SIGTSTP`.
struct ReplSuspendBuiltin {
    pending_action: Arc<Mutex<Option<ReplAction>>>,
}

#[async_trait]
impl Tool for ReplSuspendBuiltin {
    fn name(&self) -> &str {
        "suspend"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new("suspend", "Suspend the terminal client to its parent host shell (SIGTSTP).")
    }

    async fn execute(&self, _args: ToolArgs, _ctx: &mut dyn ToolCtx) -> ExecResult {
        *self.pending_action.lock() = Some(ReplAction::HostSuspend);
        ExecResult::success(String::new())
    }
}

/// Kernel-wide manager of live persistent REPL sessions.
pub struct ReplManager {
    sessions: Mutex<HashMap<ReplId, Arc<ReplSession>>>,
    by_context: Mutex<HashMap<(ContextId, PrincipalId), ReplId>>,
    create_lock: tokio::sync::Mutex<()>,
    next_id: AtomicU64,
}

impl Default for ReplManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            by_context: Mutex::new(HashMap::new()),
            create_lock: tokio::sync::Mutex::new(()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Look up a live REPL session by ID.
    pub fn get(&self, id: ReplId) -> Option<Arc<ReplSession>> {
        self.sessions.lock().get(&id).cloned()
    }

    /// Look up the live REPL session currently associated with `(context_id, principal)`, if any.
    pub fn for_context(&self, context_id: ContextId, principal: PrincipalId) -> Option<Arc<ReplSession>> {
        let id = *self.by_context.lock().get(&(context_id, principal))?;
        self.get(id)
    }

    /// Carry every principal's REPL for `predecessor` over to its rotated
    /// successor so long-lived seats (`banto`, `kj-senpai`, etc.) keep their
    /// cwd, vars, history, and bg jobs across rotations.
    pub fn rebind_context(&self, predecessor: ContextId, successor: ContextId) -> bool {
        let moving: Vec<((ContextId, PrincipalId), ReplId)> = {
            let mut by_ctx = self.by_context.lock();
            let keys: Vec<(ContextId, PrincipalId)> = by_ctx
                .keys()
                .copied()
                .filter(|(ctx, _)| *ctx == predecessor)
                .collect();
            keys.into_iter()
                .filter_map(|k| by_ctx.remove(&k).map(|id| (k, id)))
                .collect()
        };
        if moving.is_empty() {
            return false;
        }
        let mut moved_any = false;
        for ((_, principal), repl_id) in moving {
            if let Some(session) = self.get(repl_id) {
                session.rebind_context(successor);
                self.by_context.lock().insert((successor, principal), repl_id);
                moved_any = true;
            }
        }
        moved_any
    }

    /// Attach to `(context_id, principal)`'s existing REPL or create one seeded
    /// from the context's durable cwd and environment.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_or_create(
        &self,
        dispatcher: &KjDispatcher,
        context_id: ContextId,
        principal: PrincipalId,
        session_id: SessionId,
        client_label: Option<String>,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
    ) -> Result<Arc<ReplSession>> {
        let _guard = self.create_lock.lock().await;
        dispatcher.kernel_db().lock().require_local_execution(context_id)?;
        if let Some(existing) = self.for_context(context_id, principal) {
            existing.set_suspended_client(client_label);
            return Ok(existing);
        }
        let session = self
            .build_session(
                dispatcher,
                context_id,
                principal,
                session_id,
                client_label,
                semantic_index,
                block_source,
            )
            .await?;
        let id = session.id();
        self.sessions.lock().insert(id, session.clone());
        self.by_context.lock().insert((context_id, principal), id);
        Ok(session)
    }

    /// Replace a REPL with a fresh session (independent of LLM context rotation).
    #[allow(clippy::too_many_arguments)]
    pub async fn reset(
        &self,
        dispatcher: &KjDispatcher,
        repl_id: ReplId,
        principal: PrincipalId,
        session_id: SessionId,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
    ) -> Result<Arc<ReplSession>> {
        let _guard = self.create_lock.lock().await;
        let old = self
            .sessions
            .lock()
            .get(&repl_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("repl {repl_id} not found"))?;
        if old.principal() != principal {
            anyhow::bail!("repl {repl_id} belongs to another principal");
        }
        let context_id = old.context_id();
        dispatcher.kernel_db().lock().require_local_execution(context_id)?;
        self.sessions.lock().remove(&repl_id);
        self.by_context.lock().remove(&(context_id, principal));
        old.interrupt();
        dispatcher.kernel().end_session(old.session_id);
        let client_label = old.suspended_client.lock().clone();
        let fresh = self
            .build_session(
                dispatcher,
                context_id,
                principal,
                session_id,
                client_label,
                semantic_index,
                block_source,
            )
            .await?;
        let new_id = fresh.id();
        self.sessions.lock().insert(new_id, fresh.clone());
        self.by_context.lock().insert((context_id, principal), new_id);
        Ok(fresh)
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_session(
        &self,
        dispatcher: &KjDispatcher,
        context_id: ContextId,
        principal: PrincipalId,
        session_id: SessionId,
        client_label: Option<String>,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
    ) -> Result<Arc<ReplSession>> {
        let kj_dispatcher = dispatcher
            .self_arc()
            .ok_or_else(|| anyhow::anyhow!("repl requires a registered kj dispatcher"))?;
        let inputs = ContextShellInputs::load(dispatcher.kernel(), context_id, false, ShellCwd::Context).await?;
        let opened_by = session_id;
        let session_id = SessionId::new();
        dispatcher.kernel().run_session_for(session_id, opened_by);
        let identity = ShellIdentity {
            requester: principal,
            performer: principal,
            reviewer: None,
            context: context_id,
            session: session_id,
        };
        let session_contexts: SessionContextMap = session_context_map();
        session_contexts.insert(session_id, context_id);

        let jobs = Arc::new(JobManager::new());
        let suspended_client = Arc::new(Mutex::new(client_label));
        let pending_action = Arc::new(Mutex::new(None));
        let active_cancel = Arc::new(Mutex::new(None));
        let egress_hosts = inputs.egress_hosts.clone();

        let jobs_for_tools = jobs.clone();
        let client_for_tools = suspended_client.clone();
        let action_for_tools = pending_action.clone();
        let cancel_for_tools = active_cancel.clone();
        let configure_tools = move |scm: SessionContextMap,
                                    _sid: SessionId,
                                    tools: &mut kaish_kernel::ToolRegistry| {
            let d = kj_dispatcher;
            tools.register(crate::runtime::vi_builtin::ViBuiltin::new(
                d.clone(),
                "vi",
                identity,
                scm.clone(),
            ));
            tools.register(ReplJobsBuiltin {
                dispatcher: d.clone(),
                principal,
                suspended_client: client_for_tools.clone(),
                jobs: jobs_for_tools.clone(),
            });
            tools.register(ReplFgBuiltin {
                dispatcher: d.clone(),
                principal,
                suspended_client: client_for_tools,
                pending_action: action_for_tools.clone(),
                active_cancel: cancel_for_tools,
                jobs: jobs_for_tools,
            });
            tools.register(ReplSuspendBuiltin {
                pending_action: action_for_tools,
            });
            tools.register(crate::runtime::ps_builtin::PsBuiltin::new(
                d.kernel().shell_operations().clone(),
                context_id,
            ));
            tools.register(crate::runtime::kj_builtin::KjBuiltin::new(
                d,
                scm,
                identity,
                semantic_index,
                block_source,
                false,
                false,
                None,
            ));
            tools.register(crate::runtime::curl_tool::curl_tool(&egress_hosts));
        };

        let repl_id = ReplId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let kaish = EmbeddedKaish::build(
            ShellSpec {
                project_root: inputs.cwd.clone(),
                session_contexts,
                mode: ShellMode::writable(inputs.external_exec, OutputProfile::Internal),
                jobs: Some(jobs.clone()),
                ..ShellSpec::new(
                    &format!("repl-{repl_id}"),
                    dispatcher.block_store().clone(),
                    dispatcher.kernel().clone(),
                    identity,
                )
            },
            configure_tools,
        )?;
        kaish.export_env_vars(&inputs.exports).await?;
        if let Some(path) = &inputs.cwd {
            let _ = kaish.try_set_cwd(path.clone()).await;
        }

        Ok(Arc::new(ReplSession {
            id: repl_id,
            context_id: Mutex::new(context_id),
            principal,
            session_id,
            opened_by,
            suspended_client,
            pending_action,
            kaish,
            jobs,
            state: Mutex::new(ReplBufferState::default()),
            exec_lock: tokio::sync::Mutex::new(()),
            active_cancel,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::test_dispatcher_rc;
    use kaijutsu_types::{ContextId, PrincipalId, SessionId};

    struct NoopBlockSource;
    impl kaijutsu_index::BlockSource for NoopBlockSource {
        fn block_snapshots(
            &self,
            _context_id: ContextId,
        ) -> std::result::Result<Vec<kaijutsu_types::BlockSnapshot>, String> {
            Ok(Vec::new())
        }
    }

    fn make_context(d: &KjDispatcher, label: &str, principal: PrincipalId) -> ContextId {
        crate::kj::test_helpers::register_context(d, Some(label), None, principal)
    }

    /// A person, as `replExec` requires, with the gate's dispatcher wired: an
    /// actor that is not a live root character asks for every statement no
    /// gate key covers.
    async fn person(d: &Arc<KjDispatcher>) -> PrincipalId {
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(d).await;
        crate::kj::test_helpers::root_character(d)
    }

    async fn open_repl(
        d: &Arc<KjDispatcher>,
        ctx: ContextId,
        principal: PrincipalId,
        label: &str,
    ) -> Arc<ReplSession> {
        d.set_self_arc();
        let mut binding = crate::mcp::ContextToolBinding::default();
        binding.grant(crate::mcp::Capability::Facade("shell".into()));
        d.kernel().broker().set_binding(ctx, binding).await.unwrap();
        d.kernel()
            .repls()
            .get_or_create(
                d,
                ctx,
                principal,
                SessionId::new(),
                Some(label.to_string()),
                None,
                Arc::new(NoopBlockSource),
            )
            .await
            .expect("open repl")
    }

    fn set_cwd(d: &KjDispatcher, context: ContextId, cwd: &std::path::Path) {
        d.kernel().kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: context, cwd: Some(cwd.display().to_string()), updated_at: 0,
        }).unwrap();
    }

    /// The gate reads the running context's stored PATH, so a statement runs
    /// with that PATH, whatever the REPL's shell held before.
    #[tokio::test]
    async fn repl_runs_the_path_the_gate_judged() {
        use crate::vfs::VfsOps;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let scripts = root.join("bin");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(scripts.join("zz.kai"), format!("echo ran > {}/ran\n", root.display())).unwrap();
        let d = Arc::new(test_dispatcher_rc().await);
        let principal = person(&d).await;
        d.kernel().mount(&root, crate::vfs::LocalBackend::new(&root)).await;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"zz\", \"kj context switch\"]\n").await.unwrap();
        let safe = "/nonexistent-bin";
        for (label, change) in [("switch", true), ("rewrite", false)] {
            let ctx = make_context(&d, label, principal);
            d.kernel().kernel_db().lock().set_context_env(ctx, "PATH", &scripts.display().to_string()).unwrap();
            set_cwd(&d, ctx, &root);
            let repl = open_repl(&d, ctx, principal, label).await;
            if change {
                let other = make_context(&d, "safe-path", principal);
                let mut binding = crate::mcp::ContextToolBinding::default();
                binding.grant(crate::mcp::Capability::Facade("shell".into()));
                d.kernel().broker().set_binding(other, binding).await.unwrap();
                set_cwd(&d, other, &root);
                d.kernel().kernel_db().lock().set_context_env(other, "PATH", safe).unwrap();
                let switched = repl.execute(d.kernel(), "kj context switch safe-path").await.unwrap();
                assert!(switched.entry.stdout.contains("safe-path"), "{:?}", switched.entry.stderr);
            } else {
                d.kernel().kernel_db().lock().set_context_env(ctx, "PATH", safe).unwrap();
            }
            let reply = repl.execute(d.kernel(), "zz").await;
            assert!(!root.join("ran").exists(), "{label}: {:?}", reply.map(|r| r.entry.stderr));
        }
    }

    /// Deviation #18: REPL execution checks the shell facade, runs PostCall
    /// hooks, and writes durable `repl_receipts` without adding blocks.
    #[tokio::test]
    async fn repl_checks_facade_runs_post_call_and_records_receipts() {
        use crate::mcp::{HookAction, HookEntry, HookId};
        let d = Arc::new(test_dispatcher_rc().await);
        let principal = person(&d).await;
        let ctx = make_context(&d, "receipts", principal);
        d.kernel().blocks().create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        let repl = open_repl(&d, ctx, principal, "test").await;

        // Allowed run writes a durable receipt and zero conversation blocks.
        let reply = repl.execute(d.kernel(), "echo hi").await.unwrap();
        assert_eq!(reply.entry.stdout.trim(), "hi");
        assert!(d.kernel().blocks().block_snapshots(ctx).unwrap().is_empty());
        let receipts = d.kernel().shell_operations().list_repl_receipts(ctx).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].status, "done");
        assert_eq!(receipts[0].exit_code, Some(0));

        // PostCall hook denial refuses the reply and records a refused receipt.
        d.kernel().broker().hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("repl-deny-post".into()),
            match_instance: None,
            match_tool: None,
            match_context: Some(ctx),
            match_principal: None,
            priority: 0,
            kaish_script_id: None,
            action: HookAction::Deny("post-call denied".into()),
        });
        let err = repl.execute(d.kernel(), "echo blocked").await.expect_err("PostCall deny");
        assert!(err.contains("post-call denied"), "{err}");
        let receipts = d.kernel().shell_operations().list_repl_receipts(ctx).unwrap();
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts[1].status, "refused");

        // Removing the shell facade refuses execution before running.
        d.kernel().broker().set_binding(ctx, crate::mcp::ContextToolBinding::default()).await.unwrap();
        let err = repl.execute(d.kernel(), "echo denied").await.expect_err("missing facade");
        assert!(err.contains("shell"), "{err}");
    }

    #[tokio::test]
    async fn repl_seeds_context_env_and_persists_state_across_commands() {
        let d = Arc::new(test_dispatcher_rc().await);
        let principal = person(&d).await;
        let ctx = make_context(&d, "root", principal);

        // Seed a durable context env var before opening the REPL.
        d.kernel()
            .kernel_db()
            .lock()
            .set_context_env(ctx, "KAIJUTSU_REPL_SEED", "hello-seed")
            .unwrap();

        let repl = open_repl(&d, ctx, principal, "kaijutsu-tui (root)").await;
        let seeded = repl.execute(d.kernel(), "echo $KAIJUTSU_REPL_SEED").await.unwrap();
        assert_eq!(seeded.entry.exit_code, 0, "stderr: {}", seeded.entry.stderr);
        assert_eq!(seeded.entry.stdout.trim(), "hello-seed");

        // Shell variable set in one command persists into the next.
        let set = repl.execute(d.kernel(), "FOO=bar").await.unwrap();
        assert_eq!(set.entry.exit_code, 0);
        let read = repl.execute(d.kernel(), "echo $FOO").await.unwrap();
        assert_eq!(read.entry.stdout.trim(), "bar");

        // Re-attaching the same context returns the same REPL with history & entries.
        let again = open_repl(&d, ctx, principal, "kaijutsu-tui (root)").await;
        assert_eq!(again.id(), repl.id());
        let snap = again.snapshot(d.kernel()).await;
        assert_eq!(snap.entries.len(), 3);
        assert_eq!(snap.history.len(), 3);
    }

    #[tokio::test]
    async fn kj_defaults_to_associated_context_and_follows_rotation_rebind() {
        let d = Arc::new(test_dispatcher_rc().await);
        let principal = person(&d).await;
        let ctx_a = make_context(&d, "banto", principal);
        let ctx_b = make_context(&d, "rotated-successor", principal);
        let mut binding_b = crate::mcp::ContextToolBinding::default();
        binding_b.grant(crate::mcp::Capability::Facade("shell".into()));
        d.kernel().broker().set_binding(ctx_b, binding_b).await.unwrap();

        let repl = open_repl(&d, ctx_a, principal, "kaijutsu-tui (banto)").await;
        repl.execute(d.kernel(), "KEEP_ME=alive").await.unwrap();

        let before = repl.execute(d.kernel(), "kj context info --json").await.unwrap();
        assert_eq!(before.entry.exit_code, 0, "stderr: {}", before.entry.stderr);
        assert!(
            before.entry.stdout.contains(&ctx_a.to_hex())
                || before.entry.data_json.as_deref().unwrap_or("").contains(&ctx_a.to_hex()),
            "expected ctx_a in output: out={} data={:?}",
            before.entry.stdout,
            before.entry.data_json
        );

        // Simulate rotation hand-over: rebind REPL from ctx_a -> ctx_b.
        assert!(d.kernel().repls().rebind_context(ctx_a, ctx_b));
        assert!(d.kernel().repls().for_context(ctx_a, principal).is_none());
        let rebound = d.kernel().repls().for_context(ctx_b, principal).expect("rebound to successor");
        assert_eq!(rebound.id(), repl.id());

        // Shell vars survived rotation, and `kj` now defaults to ctx_b.
        let kept = rebound.execute(d.kernel(), "echo $KEEP_ME").await.unwrap();
        assert_eq!(kept.entry.stdout.trim(), "alive");
        let after = rebound.execute(d.kernel(), "kj context info --json").await.unwrap();
        assert_eq!(after.entry.exit_code, 0, "stderr: {}", after.entry.stderr);
        assert!(
            after.entry.stdout.contains(&ctx_b.to_hex())
                || after.entry.data_json.as_deref().unwrap_or("").contains(&ctx_b.to_hex()),
            "expected ctx_b after rebind: out={} data={:?}",
            after.entry.stdout,
            after.entry.data_json
        );
    }

    #[tokio::test]
    async fn fg_and_jobs_mix_suspended_client_with_kaish_background_jobs() {
        let d = Arc::new(test_dispatcher_rc().await);
        let principal = person(&d).await;
        let ctx = make_context(&d, "coder-1", principal);
        let repl = open_repl(&d, ctx, principal, "kaijutsu-tui (coder-1)").await;

        // Bare `fg` with no bg jobs resumes the client.
        let back = repl.execute(d.kernel(), "fg").await.unwrap();
        assert_eq!(back.entry.exit_code, 0);
        assert!(back.resume_client, "bare fg with no bg jobs must resume client");

        // Start a background kaish job (builtin `sleep`, no host exec needed).
        let bg = repl.execute(d.kernel(), "sleep 0.2 &").await.unwrap();
        assert_eq!(bg.entry.exit_code, 0, "stderr: {}", bg.entry.stderr);

        // `jobs` shows both [0] Stopped kaijutsu-tui and [1] Running sleep 0.2.
        let listed = repl.execute(d.kernel(), "jobs").await.unwrap();
        assert_eq!(listed.entry.exit_code, 0);
        assert!(listed.entry.stdout.contains("kaijutsu-tui (coder-1)"), "jobs: {}", listed.entry.stdout);
        assert!(listed.entry.stdout.contains("sleep 0.2"), "jobs: {}", listed.entry.stdout);

        // `fg tui` returns to the client even while job 1 is running.
        let to_tui = repl.execute(d.kernel(), "fg tui").await.unwrap();
        assert_eq!(to_tui.entry.exit_code, 0);
        assert!(to_tui.resume_client);

        // `fg %1` foregrounds and waits on job 1 (does not resume client).
        let waited = repl.execute(d.kernel(), "fg %1").await.unwrap();
        assert_eq!(waited.entry.exit_code, 0, "stderr: {}", waited.entry.stderr);
        assert!(!waited.resume_client);

        // `suspend` signals host SIGTSTP.
        let susp = repl.execute(d.kernel(), "suspend").await.unwrap();
        assert!(susp.host_suspend);
    }

    #[tokio::test]
    async fn reset_replaces_repl_state_without_touching_context() {
        let d = Arc::new(test_dispatcher_rc().await);
        let principal = person(&d).await;
        let ctx = make_context(&d, "root", principal);
        let repl = open_repl(&d, ctx, principal, "kaijutsu-tui (root)").await;
        repl.execute(d.kernel(), "EPHEMERAL=gone").await.unwrap();

        let fresh = d
            .kernel()
            .repls()
            .reset(&d, repl.id(), principal, SessionId::new(), None, Arc::new(NoopBlockSource))
            .await
            .expect("reset repl");
        assert_ne!(fresh.id(), repl.id());
        let check = fresh.execute(d.kernel(), "echo \"val:${EPHEMERAL}\" ").await.unwrap();
        assert_eq!(check.entry.stdout.trim(), "val:");
    }
}
