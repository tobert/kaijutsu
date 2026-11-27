//! `Broker` — the one tool-call pipeline (§4.2, D-02).
//!
//! Responsibilities beyond §4.2 `call_tool`:
//! - Subscribes to per-server `ServerNotification` streams and synthesizes
//!   per-tool `ToolsChanged` diffs on `register`/`unregister` (D-35).
//! - Coalesces Log/PromptsChanged bursts via `NotificationCoalescer` (§5.3,
//!   D-39) and emits a single summary block on window close.
//! - Routes every emitted notification into `BlockKind::Notification` blocks
//!   in contexts whose binding allows the emitting instance.
//! - Evaluates hooks at PreCall, PostCall, OnError, OnNotification, and
//!   ListTools.
//! - Persists per-context `ContextToolBinding`s and tracks resource
//!   subscriptions, re-reading a resource into a context on `ResourceUpdated`.

use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
use crate::runtime::embedded_kaish::EmbeddedKaish;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use std::collections::HashSet;

use kaijutsu_types::{AskRef, BlockId, ContextId, NotificationPayload, RefusalKind, ResourcePayload};
use tokio::sync::{Mutex, RwLock, Semaphore, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::binding::{ContextToolBinding, ResolvedName};
use super::coalescer::{NotificationCoalescer, ObserveOutcome};
use super::context::CallContext;
use super::error::{GATE_POLICY_SUBJECT, HookId, McpError, McpResult, PolicyError};
use super::hook_table::{AskSpec, HookAction, HookBody, HookEntry, McpHookPhase, HookTables};
use super::hooks_builtin::BuiltinHookRegistry;
use super::policy::InstancePolicy;
use super::server_like::{McpServerLike, ServerNotification};
use super::types::{
    InstanceId, KernelCallParams, KernelNotification, KernelReadResource, KernelResourceContents,
    KernelResourceList, KernelTool, KernelToolResult, LogLevel, NotifKind, ToolContent,
};
use crate::block_store::{DbHandle, SharedBlockStore};

/// Coerce a candidate visible tool name into the alphabet Anthropic accepts
/// for `tools[].custom.name`: `^[a-zA-Z0-9_-]{1,128}$`. Replaces any other
/// character with `_` and truncates to 128 chars. Anthropic is the strictest
/// of our providers — cleaning once here keeps the broker's `name_map` the
/// canonical visible-name table without per-provider rewriting.
fn clean_visible_tool_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.len() > 128 {
        cleaned.chars().take(128).collect()
    } else {
        cleaned
    }
}

/// Default notification channel capacity.
const NOTIF_CAPACITY: usize = 256;

/// Bound on the `unsubscribe` calls made when an instance is unregistered.
const SUBSCRIPTION_TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Max `HookAction::Invoke` depth per tokio task (§4.3, D-29, D-47).
/// The counter lives in a task-local `Cell<u32>`; `enter_hook_depth`
/// increments on entry, a drop guard decrements on exit (surviving panic
/// unwind). Recursion that would exceed this cap returns
/// `McpError::HookRecursionLimit`.
pub(crate) const MAX_HOOK_DEPTH: u32 = 4;

tokio::task_local! {
    static HOOK_DEPTH: std::cell::Cell<u32>;
}

pub(crate) fn current_hook_depth() -> u32 {
    HOOK_DEPTH.try_with(|depth| depth.get()).unwrap_or(0)
}

pub(crate) async fn inherit_hook_depth<F: std::future::Future>(depth: u32, work: F) -> F::Output {
    HOOK_DEPTH.scope(std::cell::Cell::new(depth), work).await
}

#[cfg(test)]
pub(crate) static HOOK_DEPTH_OVERRIDE: std::sync::OnceLock<u32> =
    std::sync::OnceLock::new();

fn max_hook_depth() -> u32 {
    #[cfg(test)]
    {
        HOOK_DEPTH_OVERRIDE.get().copied().unwrap_or(MAX_HOOK_DEPTH)
    }
    #[cfg(not(test))]
    {
        MAX_HOOK_DEPTH
    }
}

struct HookDepthGuard;
impl Drop for HookDepthGuard {
    fn drop(&mut self) {
        // `try_with` returns Err outside the scope; safe to ignore in that
        // case (the guard has outlived its scope — impossible via the
        // public API, but robust against future refactors).
        let _ = HOOK_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Increment the per-task hook depth counter. Returns a guard that
/// decrements on drop (including panic unwind). `McpError::HookRecursionLimit`
/// if the increment would exceed the cap.
fn enter_hook_depth() -> McpResult<HookDepthGuard> {
    let current = HOOK_DEPTH.try_with(|d| d.get()).unwrap_or(0);
    let next = current.saturating_add(1);
    if next > max_hook_depth() {
        return Err(McpError::HookRecursionLimit { depth: next });
    }
    // The public evaluator installs the scope before an
    // Invoke body can re-enter the broker.
    let _ = HOOK_DEPTH.try_with(|d| d.set(next));
    Ok(HookDepthGuard)
}

/// Flush-timer key. `uri` is `Some(...)` for `NotifKind::ResourceUpdated`
/// (per-URI coalescing, D-40); `None` for Log / PromptsChanged.
type FlushKey = (InstanceId, NotifKind, Option<String>);

#[derive(Clone)]
enum NotificationBlock {
    Notification {
        parent: Option<BlockId>,
        payload: NotificationPayload,
        summary: String,
    },
    Resource {
        parent: BlockId,
        payload: ResourcePayload,
        summary: String,
    },
}

pub struct Broker {
    instances: RwLock<HashMap<InstanceId, Arc<dyn McpServerLike>>>,
    bindings: RwLock<HashMap<ContextId, ContextToolBinding>>,
    policies: RwLock<HashMap<InstanceId, InstancePolicy>>,
    semaphores: RwLock<HashMap<InstanceId, Arc<Semaphore>>>,
    hooks: RwLock<HookTables>,
    coalescer: Arc<NotificationCoalescer>,
    notif_tx: broadcast::Sender<KernelNotification>,
    /// Block store used to emit `BlockKind::Notification` blocks. Set via
    /// `set_documents` at kernel bootstrap (D-37). `None` → emission is a
    /// no-op, which keeps `Broker::new()` workable for tests that don't
    /// care about notifications.
    documents: RwLock<Option<SharedBlockStore>>,
    /// Per-instance pump task that subscribes to
    /// `server.notifications()` and fans events out to emission. Aborted
    /// on `unregister`.
    pump_handles: Mutex<HashMap<InstanceId, JoinHandle<()>>>,
    /// Per-(instance, kind) flush timers used to fire a single Coalesced
    /// summary once a window closes (D-39).
    flush_timers: Mutex<HashMap<FlushKey, JoinHandle<()>>>,
    /// Last-seen tool list per instance, used to diff ToolsChanged into
    /// per-tool ToolAdded/ToolRemoved emissions (D-35).
    tool_snapshots: Mutex<HashMap<InstanceId, Vec<KernelTool>>>,
    /// Tool lists of instances taken down by `unregister_for_restart`, kept
    /// until the instance registers again so that registration can report
    /// the difference instead of every tool as new.
    parked_snapshots: Mutex<HashMap<InstanceId, Vec<KernelTool>>>,
    /// (D-44) Live resource subscriptions tied to `ContextToolBinding`.
    /// `clear_binding` / `unregister` walk this table and call
    /// `server.unsubscribe` on each matching entry.
    subscriptions: Mutex<HashMap<ContextId, HashSet<(InstanceId, String)>>>,
    /// (D-43) Parent block id for each subscribed resource. Used
    /// when `ResourceUpdated` fires: the re-read emits a child resource
    /// block threaded under the initial read.
    resource_parents: Mutex<HashMap<(ContextId, InstanceId, String), BlockId>>,
    /// (D-50) Named builtin hook registry. Admin RPC looks up hook
    /// bodies by name so the wire never carries `Arc<dyn Hook>`. Frozen
    /// after construction.
    builtin_hooks: BuiltinHookRegistry,
    /// (D-54) Kernel DB handle used to persist `ContextToolBinding`
    /// across kernel restart. Set via `set_db` at kernel bootstrap (same
    /// D-37 setter pattern as `documents`). `None` → persistence is a
    /// no-op, which keeps `Broker::new()` workable for tests.
    db: RwLock<Option<DbHandle>>,
    /// Weak handle to the owning kernel — used to construct `EmbeddedKaish`
    /// when firing `HookBody::Kaish`. `Weak` because `Kernel` owns this
    /// `Broker` (`Arc<Broker>`); a strong ref would leak. Set via
    /// `set_kernel` at bootstrap; `None` → kaish hooks return Unsupported.
    kernel: RwLock<Option<Weak<crate::Kernel>>>,
    /// Weak handle to `KjDispatcher` so kaish hook bodies can register
    /// the `kj` tool (which needs `Arc<KjDispatcher>`). Set via
    /// `set_kj_dispatcher` at bootstrap; `None` → hook scripts run
    /// without `kj` in their tool registry.
    kj_dispatcher: RwLock<Option<Weak<crate::kj::KjDispatcher>>>,
    /// Deny-by-default switch for *unbound* contexts at `call_tool`. A real
    /// kernel engages this in `Kernel::new` (`engage_unbound_deny`), so a
    /// context with no binding is refused. Bare `Broker::new()` unit tests —
    /// which exercise the hook/policy/notification pipeline, not the capability
    /// gate — leave it off so they need no per-test binding. A context that
    /// *has* a binding is always enforced against it (an empty binding denies),
    /// regardless of this flag.
    enforce_unbound_deny: std::sync::atomic::AtomicBool,
    /// `(server name, error)` for every entry the most recent external-MCP
    /// reconcile pass (boot or `kj mcp reload`) could not bring up —
    /// `external_registry::reconcile_with_toml`'s write side. `None` before
    /// the first reconcile ever runs. Exists so a configured-but-unstartable
    /// server (wrong binary path, crashed handshake) is queryable via
    /// `kj mcp list` instead of requiring a log grep — "loud, not silent"
    /// extends to *after* the boot log has scrolled by.
    external_mcp_failures: RwLock<Option<Vec<(String, String)>>>,
}

impl Default for Broker {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Broker").finish_non_exhaustive()
    }
}

/// What [`Broker::run_permission_ask`] decided, distinguishing a real
/// verdict from a broken control — see `docs/gate-resume.md`, "The refusal
/// contract and approval execution". One
/// producer, one consumer, both in this file.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PermissionAskOutcome {
    /// A durable ask is recorded and nobody has answered yet. Nothing ran,
    /// and nothing is waiting — the call returns now and the action runs
    /// when the answer lands. Distinct from `Denied` and `Unavailable`
    /// because the three teach a model three different next moves. `ask`
    /// is the durable row this outcome belongs to.
    Pending { reason: String, ask: Option<AskRef> },
    /// The gate resolved `Allowed`. The call proceeds; it runs only while
    /// each program file the council judged still holds the bytes it read.
    Proceed { judged: Vec<crate::council::programs::JudgedFile> },
    /// The gate resolved `Denied` — a real verdict. `reason` is
    /// tracing/hook-visible prose, not shown to the model directly.
    Denied { reason: String, ask: Option<AskRef> },
    /// The gate resolved `Unavailable`, or no `KjDispatcher` was wired at
    /// all. Both mean "the gate could not do its job" to a caller deciding
    /// what to do next, so they collapse to one variant here; `reason`
    /// keeps the specific flavor for tracing. `ask` is `None` when the
    /// fault happened before anything durable existed (no dispatcher at
    /// all).
    Unavailable { reason: String, ask: Option<AskRef> },
}

/// What `run_kaish_hook` decided from one `HookBody::Kaish` run. Exit 0
/// continues; exit 3, timeout 124, and runtime faults escalate through the
/// same ledger ask as `HookAction::Ask`. Other nonzero exits deny. Owner
/// cancellation is returned separately after cleanup.
enum KaishHookOutcome {
    /// Exit 0. The phase continues.
    Continue,
    /// A non-zero, non-3 exit. `reason` carries the exit code and stderr
    /// tail — a real "no" from the body.
    Deny(String),
    /// Exit 3, or the body could not run at all. `description` is the
    /// stderr tail (exit 3) or the fault reason (couldn't run), fed to
    /// `run_permission_ask` as the ask's description exactly like
    /// `HookAction::Ask` does.
    Escalate(String),
}

/// kaish's per-call timeout surfaces as exit 124 (`TimeoutPolicy`), not as
/// `Err`, so it is classified here with the other exit codes.
const KAISH_TIMEOUT_EXIT: i64 = 124;

/// Escape control characters in a hook body's stderr before it can reach a
/// human as an ask description (`kj ledger`) or a denial reason — both are
/// hook-body-controlled text that can otherwise carry ANSI escapes, CR, NUL,
/// and the like straight into whatever terminal reads them. `\n` passes
/// through unescaped: a stderr tail is legitimately multi-line, and a bare
/// newline cannot reposition a cursor or hide prior output the way `\r` or an
/// escape sequence can. Every other control character becomes its Rust debug
/// escape, with ESC rendered as the visible `␛` (matching `kj block
/// original`'s convention for showing bytes without replaying them).
fn sanitize_control_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\x1b' => out.push('␛'),
            '\n' => out.push('\n'),
            c if c.is_control() => out.extend(c.escape_debug()),
            c => out.push(c),
        }
    }
    out
}

/// Map a hook body's exit to an outcome: 0 continues; 3 escalates with the
/// stderr tail as the ask description (`fallback` when stderr is empty);
/// 124 — the body timed out — escalates, because a body that could not
/// finish is a fault, not a verdict; any other non-zero exit denies. The tail
/// is control-char-sanitized before it reaches any of the three outcomes —
/// see [`sanitize_control_chars`].
fn classify_kaish_hook_exit(code: i64, stderr: &str, fallback: &str) -> KaishHookOutcome {
    let char_count = stderr.chars().count();
    let stderr_tail: String = stderr.chars().skip(char_count.saturating_sub(512)).collect();
    let tail = sanitize_control_chars(stderr_tail.trim());
    let tail = tail.as_str();
    match code {
        0 => KaishHookOutcome::Continue,
        3 => KaishHookOutcome::Escalate(if tail.is_empty() {
            fallback.to_string()
        } else {
            tail.to_string()
        }),
        KAISH_TIMEOUT_EXIT => KaishHookOutcome::Escalate(format!(
            "kaish hook body timed out ({fallback}){}{}",
            if tail.is_empty() { "" } else { ": " },
            tail
        )),
        other => KaishHookOutcome::Deny(format!("kaish hook exit {other}: {tail}")),
    }
}

/// Why a `HookBody::KaishPath` body's read failure denies, rather than
/// escalating. This is the one place that decision lives.
/// `HookBody::Kaish` follows a different rule instead, documented on
/// `HookActionWire::Kaish`: a fault running an inline body escalates rather
/// than denies, because a runtime/DB fault is never a verdict — and
/// reconciling the two is a one-line change here. See `docs/rc-on-disk.md`.
fn unreadable_hook_body_reason(path: &str, err: &str) -> String {
    format!("kaish hook body at {path:?} could not be read: {err}")
}

/// The phase's result when the walk ended without a terminal outcome.
/// Add a hook's ask to the chain's one ask: the first asking hook owns it,
/// and each later one adds its reason.
fn add_escalation(escalation: &mut Option<(HookId, String)>, hook_id: &HookId, description: String) {
    match escalation {
        None => *escalation = Some((hook_id.clone(), description)),
        Some((_, merged)) => merged.push_str(&format!("\nalso asked by hook `{hook_id}`: {description}")),
    }
}

/// A command hook verdict. The execution owner applies replacement/refusal
/// to its captured outcome before publishing any terminal projection.
#[derive(Debug)]
pub enum ShellHookVerdict {
    /// No hook fired, or every matching hook let the call through. The
    /// list names each program file the council judged, by the hash of the
    /// bytes it read; the caller runs the command only while each file still
    /// holds them (`docs/council.md`, "Programs are cases of their own").
    Proceed(Vec<crate::council::programs::JudgedFile>),
    /// A hook produced a synthetic result in lieu of the real command —
    /// the caller must use this instead of running/having run anything.
    ShortCircuit(KernelToolResult),
    /// A real "no" (`RefusalKind::Denied`) or a broken control
    /// (`RefusalKind::GateUnavailable`) — same distinction `call_tool` makes.
    Denied(McpError),
}

/// The gate-policy ask a shell submission raises on the RPC paths.
struct AskTier {
    /// The ask's description: each asking statement's layer and key.
    description: String,
    /// The council reads the submission before the ask: the context is
    /// under a council (`gate.toml` enables it for the caller's performer
    /// and the context is neither a console nor a root console) and the
    /// actor is not a live root character.
    council: bool,
}

impl Broker {
    pub fn new() -> Self {
        let (notif_tx, _) = broadcast::channel(NOTIF_CAPACITY);
        Self {
            instances: RwLock::new(HashMap::new()),
            bindings: RwLock::new(HashMap::new()),
            policies: RwLock::new(HashMap::new()),
            semaphores: RwLock::new(HashMap::new()),
            hooks: RwLock::new(HookTables::default()),
            coalescer: Arc::new(NotificationCoalescer::default()),
            notif_tx,
            documents: RwLock::new(None),
            pump_handles: Mutex::new(HashMap::new()),
            flush_timers: Mutex::new(HashMap::new()),
            tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
            subscriptions: Mutex::new(HashMap::new()),
            resource_parents: Mutex::new(HashMap::new()),
            builtin_hooks: BuiltinHookRegistry::new(),
            db: RwLock::new(None),
            kernel: RwLock::new(None),
            kj_dispatcher: RwLock::new(None),
            enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
            external_mcp_failures: RwLock::new(None),
        }
    }

    /// Engage deny-by-default for unbound contexts at `call_tool`. Called once
    /// by `Kernel::new` so every real kernel refuses a context that has no
    /// binding. Idempotent.
    pub fn engage_unbound_deny(&self) {
        self.enforce_unbound_deny
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Relax the unbound-deny gate. Test-only: a kernel-backed test broker is
    /// engaged by `Kernel::new`, but tests exercising the hook/policy pipeline
    /// (not capabilities) call this so an unbound `CallContext::test()` is not
    /// refused before the pipeline runs.
    #[cfg(test)]
    pub(crate) fn relax_unbound_deny_for_test(&self) {
        self.enforce_unbound_deny
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Wire a `Weak<Kernel>` so `HookBody::Kaish` evaluation can construct
    /// an `EmbeddedKaish`. Called at kernel bootstrap. Stored as `Weak`
    /// to avoid the `Kernel`/`Broker` cycle (Kernel holds `Arc<Broker>`).
    pub async fn set_kernel(&self, kernel: &Arc<crate::Kernel>) {
        *self.kernel.write().await = Some(Arc::downgrade(kernel));
    }

    /// Wire a `Weak<KjDispatcher>` so kaish hook bodies can call the
    /// `kj` tool. Called at server bootstrap after `Arc::new(KjDispatcher::new(...))`.
    pub async fn set_kj_dispatcher(&self, dispatcher: &Arc<crate::kj::KjDispatcher>) {
        *self.kj_dispatcher.write().await = Some(Arc::downgrade(dispatcher));
    }

    /// Upgrade the stashed `Weak<KjDispatcher>` (set via [`Self::set_kj_dispatcher`]).
    /// `None` if it was never wired (bare-broker unit tests) or the dispatcher
    /// has been dropped. The `builtin.shell` server uses this to materialize a
    /// per-context kaish on demand.
    pub async fn kj_dispatcher(&self) -> Option<Arc<crate::kj::KjDispatcher>> {
        self.kj_dispatcher
            .read()
            .await
            .as_ref()
            .and_then(|w| w.upgrade())
    }

    /// Wire the kernel DB handle used to persist `ContextToolBinding` and
    /// `HookTables` across kernel restart (D-54, D-37 setter pattern, hook
    /// persistence follow-up). Call before first binding/hook mutation at
    /// kernel bootstrap; until this is set, mutation still works on the
    /// in-memory maps but persistence is a no-op.
    ///
    /// Hooks are eagerly hydrated from the DB at wire-time since the
    /// tables are global (not per-context sharded) and small. Unknown
    /// `action_builtin_name` rows or shape violations `tracing::warn!` +
    /// skip rather than crash — sqlite surgery is the intended recovery
    /// path for bad rows.
    pub async fn set_db(self: &Arc<Self>, db: DbHandle) {
        *self.db.write().await = Some(db.clone());
        self.hydrate_hooks_from_db(&db).await;
    }

    /// Load every persisted hook row and reconstruct `HookTables` in
    /// place. Called from `set_db` at bootstrap. Rows whose action
    /// shape can't be reified (unknown builtin name, invalid enum
    /// field, kaish body) are logged at WARN and skipped individually —
    /// one bad row must not brick the whole hook table.
    async fn hydrate_hooks_from_db(self: &Arc<Self>, db: &DbHandle) {
        let rows = {
            let guard = db.lock();
            match guard.load_all_hooks() {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(
                        error = ?e,
                        "failed to load hooks from DB; hook tables remain empty",
                    );
                    return;
                }
            }
        };
        if rows.is_empty() {
            return;
        }
        // Snapshot semantics for `HookBody::Kaish`: each kaish hook row
        // carries its own `action_kaish_body` snapshot taken at install
        // time. We do NOT re-resolve `action_kaish_script_id` against the
        // current hook_scripts table here — that would let script edits
        // leak into existing hooks across restarts, violating
        // [[feedback_script_snapshot_on_instantiation]]. The script_id
        // column is read by `row_to_entry` purely as provenance and
        // surfaced on `HookEntry.kaish_script_id`.
        //
        // `HookBody::KaishPath` is the deliberate opposite: hydrate just
        // reconstructs the path reference (`row_to_entry`, `action_kind =
        // "kaish_path"`), and the body is read fresh from the VFS at every
        // fire (`Broker::read_kaish_hook_body`), not at hydrate time. A
        // restart never staled a `KaishPath` hook because it never cached
        // anything to begin with.
        let mut hooks = self.hooks.write().await;
        // Reconstruct in place: clear persisted entries first so `set_db` is
        // idempotent (it may be called more than once — e.g. bootstrap wiring
        // plus an explicit re-hydrate — without double-loading the same rows).
        hooks.pre_call.entries.clear();
        hooks.post_call.entries.clear();
        hooks.on_error.entries.clear();
        hooks.on_notification.entries.clear();
        hooks.list_tools.entries.clear();
        let mut loaded = 0usize;
        let mut skipped = 0usize;
        for row in rows {
            match super::hook_persist::row_to_entry(&row, &self.builtin_hooks) {
                Ok((phase, entry)) => {
                    let table = match phase {
                        McpHookPhase::PreCall => &mut hooks.pre_call,
                        McpHookPhase::PostCall => &mut hooks.post_call,
                        McpHookPhase::OnError => &mut hooks.on_error,
                        McpHookPhase::OnNotification => &mut hooks.on_notification,
                        McpHookPhase::ListTools => &mut hooks.list_tools,
                    };
                    table.entries.push(entry);
                    loaded += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        hook_id = %row.hook_id,
                        phase = %row.phase,
                        action_kind = %row.action_kind,
                        reason = %e,
                        "skipping persisted hook row",
                    );
                    skipped += 1;
                }
            }
        }
        tracing::debug!(
            loaded,
            skipped,
            "hydrated hook tables from DB",
        );
    }

    /// Look up a hook_script body by id, returning `None` if no DB is
    /// wired or the script doesn't exist. Used by the admin surface to
    /// resolve `HookActionWire::KaishScript` at hook_add time so the
    /// resulting `HookBody::Kaish` carries a runnable body even before
    /// the next hydrate.
    pub async fn get_hook_script_body(&self, script_id: &str) -> Option<String> {
        let db = self.db.read().await.clone()?;
        let guard = db.lock();
        match guard.get_hook_script(script_id) {
            Ok(Some(row)) => Some(row.body),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(
                    script_id = %script_id,
                    error = ?e,
                    "failed to load hook_script",
                );
                None
            }
        }
    }

    /// Insert a new shared hook script. Returns the `HookScriptRow` as
    /// stored. Used by the admin surface; live hook entries that already
    /// reference this id pick up the body on next hydrate.
    pub async fn insert_hook_script(
        &self,
        row: crate::kernel_db::HookScriptRow,
    ) -> McpResult<crate::kernel_db::HookScriptRow> {
        let db = self.db.read().await.clone().ok_or_else(|| McpError::InstanceDown {
            instance: InstanceId::new("builtin.hooks"),
            reason: "no DB wired; cannot persist hook scripts".to_string(),
        })?;
        let guard = db.lock();
        guard.insert_hook_script(&row).map_err(|e| McpError::Protocol(format!("insert_hook_script: {e}")))?;
        Ok(row)
    }

    /// Update an existing script body (and optional description),
    /// bumping `updated_at`. Returns `false` if the id doesn't exist.
    /// Live entries built from this script keep the *old* body until
    /// the kernel re-hydrates; the docstring on `HookEntry.kaish_
    /// script_id` calls this out.
    pub async fn update_hook_script(
        &self,
        script_id: &str,
        body: &str,
        description: Option<&str>,
    ) -> McpResult<bool> {
        let db = self.db.read().await.clone().ok_or_else(|| McpError::InstanceDown {
            instance: InstanceId::new("builtin.hooks"),
            reason: "no DB wired; cannot update hook scripts".to_string(),
        })?;
        let guard = db.lock();
        guard
            .update_hook_script(script_id, body, description)
            .map_err(|e| McpError::Protocol(format!("update_hook_script: {e}")))
    }

    /// List all shared hook scripts in the DB.
    pub async fn list_hook_scripts(
        &self,
    ) -> McpResult<Vec<crate::kernel_db::HookScriptRow>> {
        let db = self.db.read().await.clone().ok_or_else(|| McpError::InstanceDown {
            instance: InstanceId::new("builtin.hooks"),
            reason: "no DB wired".to_string(),
        })?;
        let guard = db.lock();
        guard.list_all_hook_scripts().map_err(|e| McpError::Protocol(format!("list_hook_scripts: {e}")))
    }

    /// Delete a shared hook script. Refuses (returns
    /// `McpError::Protocol`) if any persisted hook still references the
    /// id — callers must drop the referencing hooks first.
    pub async fn delete_hook_script(&self, script_id: &str) -> McpResult<bool> {
        let db = self.db.read().await.clone().ok_or_else(|| McpError::InstanceDown {
            instance: InstanceId::new("builtin.hooks"),
            reason: "no DB wired".to_string(),
        })?;
        let guard = db.lock();
        let refs = guard
            .count_hooks_referencing_script(script_id)
            .map_err(|e| McpError::Protocol(format!("delete_hook_script: {e}")))?;
        if refs > 0 {
            return Err(McpError::Protocol(format!(
                "hook script '{script_id}' is referenced by {refs} hook(s); \
                 drop the referencing hooks before deleting"
            )));
        }
        guard
            .delete_hook_script(script_id)
            .map_err(|e| McpError::Protocol(format!("delete_hook_script: {e}")))
    }

    /// Persist one hook entry to the DB. The caller must run this BEFORE
    /// mutating the in-memory `HookTables`, and must surface an `Err`
    /// instead of touching the mirror: a failed durable write is a major
    /// error the operator has to observe, and a mirror that diverges from
    /// the DB would silently vanish (or resurrect) hooks on the next
    /// restart. `Ok(())` when no DB is wired (bootstrap / tests) — in-memory
    /// is legitimately authoritative there.
    pub async fn persist_hook_insert(
        &self,
        phase: McpHookPhase,
        entry: &HookEntry,
    ) -> crate::kernel_db::KernelDbResult<()> {
        let db = match self.db.read().await.clone() {
            Some(h) => h,
            None => return Ok(()),
        };
        let row = super::hook_persist::entry_to_row(phase, entry);
        db.lock().insert_hook(&row)
    }

    /// Drop a hook from the DB. Mirror of [`Self::persist_hook_insert`]:
    /// run it before the in-memory removal and surface `Err` rather than
    /// diverging the mirror. Idempotent — deleting an unknown id is `Ok`.
    /// `Ok(())` when no DB is wired.
    pub async fn persist_hook_delete(
        &self,
        hook_id: &str,
    ) -> crate::kernel_db::KernelDbResult<()> {
        let db = match self.db.read().await.clone() {
            Some(h) => h,
            None => return Ok(()),
        };
        db.lock().delete_hook(hook_id).map(|_| ())
    }

    pub fn coalescer(&self) -> &Arc<NotificationCoalescer> {
        &self.coalescer
    }

    /// Named builtin hook factories (D-50). The admin surface
    /// (`BuiltinHooksServer`) looks hooks up here by string name.
    pub fn builtin_hooks(&self) -> &BuiltinHookRegistry {
        &self.builtin_hooks
    }

    pub fn notifications(&self) -> broadcast::Receiver<KernelNotification> {
        self.notif_tx.subscribe()
    }

    /// Wire the block store used to emit `BlockKind::Notification` blocks
    /// (D-37). Call before registering servers at kernel bootstrap; until
    /// this is set, `register`/`unregister` still work but no blocks emit.
    pub async fn set_documents(self: &Arc<Self>, docs: SharedBlockStore) {
        *self.documents.write().await = Some(docs);
    }

    /// Register a server instance under `id`. Replaces any existing instance
    /// with the same id (no implicit merge). Emits a `ToolAdded` notification
    /// block into every bound context for each tool the server advertises
    /// (D-35).
    pub async fn register(
        self: &Arc<Self>,
        server: Arc<dyn McpServerLike>,
        policy: InstancePolicy,
    ) -> McpResult<()> {
        self.register_inner(server, policy, /* emit_tool_added = */ true)
            .await
    }

    /// Like `register` but skips synthetic `ToolAdded` emission (D-38).
    /// Used at kernel bootstrap for the three builtin MCP servers so a
    /// persistent context does not accumulate bootstrap noise on every
    /// restart.
    pub async fn register_silently(
        self: &Arc<Self>,
        server: Arc<dyn McpServerLike>,
        policy: InstancePolicy,
    ) -> McpResult<()> {
        self.register_inner(server, policy, /* emit_tool_added = */ false)
            .await
    }

    async fn register_inner(
        self: &Arc<Self>,
        server: Arc<dyn McpServerLike>,
        policy: InstancePolicy,
        emit_tool_added: bool,
    ) -> McpResult<()> {
        let id = server.instance_id().clone();
        let permits = policy.max_concurrency;

        self.instances.write().await.insert(id.clone(), server.clone());
        self.policies.write().await.insert(id.clone(), policy);
        self.semaphores
            .write()
            .await
            .insert(id.clone(), Arc::new(Semaphore::new(permits)));

        // Snapshot the initial tool list for future diffs (D-35).
        let initial_tools = server
            .list_tools(&CallContext::system())
            .await
            .unwrap_or_default();
        self.tool_snapshots
            .lock()
            .await
            .insert(id.clone(), initial_tools.clone());

        // An instance returning from `unregister_for_restart` reports what
        // differs from the list it had before. Any other registration
        // emits a single synthetic ToolAdded block listing every tool the
        // server exposes, unless it is silent. One block per
        // (instance, batch) keeps the conversation document small when an
        // instance exposes many tools (D-35 coalesced).
        let parked = self.parked_snapshots.lock().await.remove(&id);
        if let Some(before) = parked {
            if emit_tool_added {
                let delta = tool_delta(&before, &initial_tools);
                self.emit_restart_notice(&id, &delta, initial_tools.len()).await;
                self.emit_tool_delta(&id, delta).await;
            }
        } else if emit_tool_added && !initial_tools.is_empty() {
            let names: Vec<String> = initial_tools.iter().map(|t| t.name.clone()).collect();
            let count = names.len();
            let payload = NotificationPayload {
                instance: id.as_str().to_string(),
                kind: kaijutsu_types::NotificationKind::ToolAdded,
                level: None,
                tools: names,
                count: Some(count),
                detail: None,
            };
            self.emit_for_bindings(&id, payload).await;
        }

        // Spawn pump subscribed to this server's notification stream. Aborted
        // on unregister (or when the broker is dropped) — and here, on a
        // re-`register` over the same id: a spawned task runs independently
        // of its `JoinHandle`, so replacing the map entry without aborting
        // the displaced handle first would leave the old pump still polling
        // the old server's notification stream indefinitely (until whoever
        // else holds that server's `Arc` drops it), rather than stopping the
        // moment this id changes hands.
        let rx = server.notifications();
        let broker = Arc::clone(self);
        let id_for_pump = id.clone();
        let handle = tokio::spawn(async move {
            pump_loop(broker, id_for_pump, rx).await;
        });
        if let Some(displaced) = self.pump_handles.lock().await.insert(id.clone(), handle) {
            displaced.abort();
        }

        // (D-55) Publish a kernel-level ToolsChanged so
        // `builtin.bindings`'s bridge task can turn this into a
        // `ResourceUpdated { uri: "kj://kernel/tools" }` and subscribers
        // to the kernel-wide tools resource see the new instance.
        let _ = self
            .notif_tx
            .send(KernelNotification::ToolsChanged { instance: id });
        Ok(())
    }

    /// Walk `subscriptions` and call `server.unsubscribe` on every entry
    /// that points at `instance`. Tolerates errors — the server
    /// may already be down. Also drops matching rows from `resource_parents`.
    async fn teardown_subscriptions_for_instance(
        self: &Arc<Self>,
        instance: &InstanceId,
        server: Option<&Arc<dyn McpServerLike>>,
    ) {
        // Collect (context_id, uri) pairs we need to tear down, then drop
        // the lock before awaiting on the server.
        let to_teardown: Vec<(ContextId, String)> = {
            let mut subs = self.subscriptions.lock().await;
            let mut hits = Vec::new();
            for (ctx, set) in subs.iter_mut() {
                let matching: Vec<String> = set
                    .iter()
                    .filter(|(i, _)| i == instance)
                    .map(|(_, uri)| uri.clone())
                    .collect();
                for uri in &matching {
                    hits.push((*ctx, uri.clone()));
                }
                set.retain(|(i, _)| i != instance);
            }
            subs.retain(|_, set| !set.is_empty());
            hits
        };
        // Drop parent-block entries regardless of whether unsubscribe succeeds.
        self.resource_parents
            .lock()
            .await
            .retain(|(_, i, _), _| i != instance);
        if let Some(server) = server {
            // Together, under one bound: N unresponsive subscriptions must not
            // cost N waits.
            let unsubscribe_all = futures::future::join_all(to_teardown.into_iter().map(
                |(ctx_id, uri)| async move {
                    let sys = CallContext::system_for_context(ctx_id);
                    if let Err(e) = server.unsubscribe(&uri, &sys).await {
                        tracing::debug!(
                            context_id = %ctx_id,
                            instance = %instance,
                            uri = %uri,
                            error = ?e,
                            "unsubscribe during unregister failed (best-effort)",
                        );
                    }
                },
            ));
            if tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT, unsubscribe_all)
                .await
                .is_err()
            {
                tracing::warn!(
                    instance = %instance,
                    "unsubscribing during unregister did not finish within \
                     {SUBSCRIPTION_TEARDOWN_TIMEOUT:?}; abandoning the rest",
                );
            }
        }
    }

    pub async fn unregister(self: &Arc<Self>, id: &InstanceId) -> McpResult<()> {
        self.unregister_inner(id, /* park_snapshot = */ false).await
    }

    /// Like `unregister`, for a restart: the tool list is parked instead of
    /// announced as removed, and the next `register` of this id reports only
    /// what differs from it. The caller must register the instance again.
    pub async fn unregister_for_restart(self: &Arc<Self>, id: &InstanceId) -> McpResult<()> {
        self.unregister_inner(id, /* park_snapshot = */ true).await
    }

    async fn unregister_inner(
        self: &Arc<Self>,
        id: &InstanceId,
        park_snapshot: bool,
    ) -> McpResult<()> {
        // Abort the pump first so no new events slip through during teardown.
        if let Some(handle) = self.pump_handles.lock().await.remove(id) {
            handle.abort();
        }
        // Abort any pending flush timers for this instance (D-39, R2).
        let flush_keys: Vec<FlushKey> = self
            .flush_timers
            .lock()
            .await
            .keys()
            .filter(|(i, _, _)| i == id)
            .cloned()
            .collect();
        for key in flush_keys {
            if let Some(h) = self.flush_timers.lock().await.remove(&key) {
                h.abort();
            }
        }

        // Pull the last-seen tool snapshot so we can emit per-tool
        // ToolRemoved events (D-35).
        let mut removed_tools = self.tool_snapshots.lock().await.remove(id).unwrap_or_default();
        if park_snapshot {
            self.parked_snapshots
                .lock()
                .await
                .insert(id.clone(), std::mem::take(&mut removed_tools));
        }

        // Remove from `instances` FIRST so any concurrent `subscribe()` that
        // has not yet reached `resolve_instance` fails fast with
        // `InstanceNotFound`. Only then tear down subscriptions using the
        // Arc we took out. Running teardown before the remove left a race
        // window where a concurrent subscribe could: (1) resolve the
        // instance, (2) call `server.subscribe`, and (3) write to
        // `self.subscriptions` AFTER our teardown swept the table, leaving
        // a stale row pointing at a removed instance.
        let server_arc = self.instances.write().await.remove(id);
        self.policies.write().await.remove(id);
        self.semaphores.write().await.remove(id);
        self.teardown_subscriptions_for_instance(id, server_arc.as_ref())
            .await;
        // Defensive second sweep: any `subscribe()` that was already past
        // `resolve_instance` before our remove may have just now finished
        // its `server.subscribe` await and landed its row after the first
        // sweep. Sweep once more to clean those up. Bounded by the
        // in-flight subscribe count at the moment of remove.
        self.teardown_subscriptions_for_instance(id, server_arc.as_ref())
            .await;

        // Explicitly stop the server rather than relying on its `Arc`
        // eventually reaching a zero refcount. For `ExternalMcpServer` that
        // distinction is a real subprocess: dropping the transport merely
        // closes stdin/stdout, and many MCP servers do not exit on EOF, so
        // without this the child could outlive `unregister` indefinitely —
        // e.g. until an in-flight call holding its own `Arc` clone finishes,
        // which may be much later or never. `shutdown()` is called on our
        // own `Arc` clone, independent of any other holder; a concurrent
        // in-flight call using a different clone of the same `Arc` may then
        // see its call fail (the transport was just torn down) — that's the
        // acceptable "fail loudly" outcome CLAUDE.md prefers over a silent
        // hang, not something this call waits on or is blocked by.
        if let Some(server) = &server_arc
            && let Err(e) = server.shutdown().await
        {
            tracing::warn!(
                instance = %id,
                error = %e,
                "unregister: server shutdown failed — its process may outlive \
                 unregister until every Arc clone is dropped",
            );
        }

        if !removed_tools.is_empty() {
            let names: Vec<String> = removed_tools.into_iter().map(|t| t.name).collect();
            let count = names.len();
            let payload = NotificationPayload {
                instance: id.as_str().to_string(),
                kind: kaijutsu_types::NotificationKind::ToolRemoved,
                level: None,
                tools: names,
                count: Some(count),
                detail: None,
            };
            self.emit_for_bindings(id, payload).await;
        }
        // (D-55) Same kernel-level signal as `register_inner` —
        // `kj://kernel/tools` subscribers get notified via the bindings
        // server's bridge task.
        let _ = self
            .notif_tx
            .send(KernelNotification::ToolsChanged { instance: id.clone() });
        // Bindings keep their stickies; tools-removed error reports at call
        // time (D-06).
        Ok(())
    }

    pub async fn list_instances(&self) -> Vec<InstanceId> {
        self.instances
            .read()
            .await
            .keys()
            .cloned()
            .collect()
    }

    /// Snapshot a registered instance's current `InstancePolicy`. Returns
    /// `None` when the instance hasn't been registered (M3-D5).
    pub async fn policy_of(&self, instance: &InstanceId) -> Option<InstancePolicy> {
        self.policies.read().await.get(instance).cloned()
    }

    /// Update `call_timeout` and `max_result_bytes` for a registered
    /// instance (M3-D5). `max_concurrency` is intentionally not mutable
    /// here — resizing the semaphore mid-flight would race in-flight
    /// permits; that knob is set at registration time only.
    ///
    /// Returns `Ok(())` on update, `Err(InstanceNotFound)` when the
    /// instance isn't registered.
    pub async fn update_policy(
        &self,
        instance: &InstanceId,
        call_timeout: Option<std::time::Duration>,
        max_result_bytes: Option<usize>,
    ) -> McpResult<()> {
        let mut policies = self.policies.write().await;
        let policy = policies
            .get_mut(instance)
            .ok_or_else(|| McpError::InstanceNotFound(instance.clone()))?;
        if let Some(t) = call_timeout {
            policy.call_timeout = t;
        }
        if let Some(b) = max_result_bytes {
            policy.max_result_bytes = b;
        }
        Ok(())
    }

    /// Record the most recent external-MCP reconcile pass's per-server
    /// failures (`external_registry::reconcile_with_toml`'s write side).
    /// Replaces whatever the previous pass recorded — a name that failed
    /// last time and succeeds this time must not linger here.
    pub async fn set_external_mcp_failures(&self, failures: Vec<(String, String)>) {
        *self.external_mcp_failures.write().await = Some(failures);
    }

    /// The most recent external-MCP reconcile pass's failures, or `None` if
    /// no reconcile has run yet this boot. See [`Self::set_external_mcp_failures`].
    pub async fn external_mcp_failures(&self) -> Option<Vec<(String, String)>> {
        self.external_mcp_failures.read().await.clone()
    }

    /// Clone of the instance registry for callers that want to call
    /// `list_tools` on each server without holding the broker's RwLock.
    pub async fn instances_snapshot(&self) -> HashMap<InstanceId, Arc<dyn McpServerLike>> {
        self.instances.read().await.clone()
    }

    /// Replace a context's binding wholesale. Sticky resolutions on the
    /// incoming binding are preserved as-is; the broker does not recompute.
    ///
    /// (D-54) Persists to `KernelDb` if a handle is installed.
    ///
    /// (D-35 reuse) Computes the `(instance, tool_name)` diff
    /// against the previous binding and fires per-tool `ToolAdded` /
    /// `ToolRemoved` notifications into this specific context so the LLM
    /// sees the change on the next turn without new notification kinds.
    /// R1 mitigation: the diff is per-pair, not per-instance, so
    /// `unbind → rebind` of the same instance is a no-op emission
    /// (identical pairs, empty set difference).
    pub async fn set_binding(
        self: &Arc<Self>,
        context_id: ContextId,
        binding: ContextToolBinding,
    ) -> McpResult<()> {
        let old = self
            .bindings
            .read()
            .await
            .get(&context_id)
            .cloned()
            .unwrap_or_default();

        let old_pairs = self.binding_visible_tool_pairs(&old).await;
        let new_pairs = self.binding_visible_tool_pairs(&binding).await;

        // Instances this context can no longer reach. A binding carries its
        // own cleanup for the state it owns (tool grants, `name_map`, in
        // `ContextToolBinding::revoke`); the broker holds the rest keyed by
        // context, and that half has to be swept here or it outlives the
        // grant that justified it.
        let kept = binding.candidate_instances();
        let departed: Vec<InstanceId> = old
            .candidate_instances()
            .into_iter()
            .filter(|i| !kept.contains(i))
            .collect();

        // Durable row first, cache second: a caller that gets `Ok` holds a
        // loadout that survives a restart, and one that gets `Err` holds
        // the loadout it had.
        self.persist_binding(context_id, &binding).await?;

        self.bindings
            .write()
            .await
            .insert(context_id, binding.clone());

        self.emit_binding_diff(context_id, &old_pairs, &new_pairs)
            .await;

        // After the binding is in place, so a concurrent reader never sees
        // the subscription gone while the grant still looks present.
        for instance in &departed {
            self.teardown_subscriptions_for_context(context_id, instance)
                .await;
        }
        Ok(())
    }

    /// Of `uris` (all on `instance`), keep only those no remaining context
    /// in `subs` still subscribes to.
    ///
    /// The refcount that makes a per-context teardown safe. `unsubscribe` on
    /// a server takes an instance and a uri and has no notion of which
    /// context asked, so it is the *last* subscriber's call to make.
    fn unwatched_only(
        subs: &HashMap<ContextId, HashSet<(InstanceId, String)>>,
        instance: &InstanceId,
        uris: Vec<String>,
    ) -> Vec<String> {
        uris.into_iter()
            .filter(|uri| {
                !subs
                    .values()
                    .any(|set| set.contains(&(instance.clone(), uri.clone())))
            })
            .collect()
    }

    /// Drop this ONE context's resource subscriptions to `instance`, and ask
    /// the server to unsubscribe.
    ///
    /// Scoped to one context on purpose.
    /// [`Self::teardown_subscriptions_for_instance`] sweeps every context and
    /// is right for unregister, where the instance itself is going away;
    /// using it here would tear down a sibling context's subscriptions to an
    /// instance that context still binds.
    ///
    /// Best-effort against the server, like every other teardown path: an
    /// instance that is gone or failing still gets its local rows dropped,
    /// because the alternative is a subscription this context can neither
    /// receive correctly nor clear.
    async fn teardown_subscriptions_for_context(
        &self,
        context_id: ContextId,
        instance: &InstanceId,
    ) {
        let uris: Vec<String> = {
            let mut subs = self.subscriptions.lock().await;
            let Some(set) = subs.get_mut(&context_id) else {
                return;
            };
            let hits: Vec<String> = set
                .iter()
                .filter(|(i, _)| i == instance)
                .map(|(_, uri)| uri.clone())
                .collect();
            set.retain(|(i, _)| i != instance);
            if set.is_empty() {
                subs.remove(&context_id);
            }
            // Only the ones nobody else is watching. An upstream
            // `unsubscribe` is per (instance, uri) and knows nothing about
            // contexts, so sending it while a sibling context still
            // subscribes would stop that sibling's updates too.
            Self::unwatched_only(&subs, instance, hits)
        };
        if uris.is_empty() {
            return;
        }
        self.resource_parents
            .lock()
            .await
            .retain(|(c, i, _), _| !(*c == context_id && i == instance));

        let server = self.instances.read().await.get(instance).cloned();
        if let Some(server) = server {
            let sys = CallContext::system_for_context(context_id);
            for uri in uris {
                if let Err(e) = server.unsubscribe(&uri, &sys).await {
                    tracing::debug!(
                        context_id = %context_id,
                        instance = %instance,
                        uri = %uri,
                        error = ?e,
                        "unsubscribe while narrowing a binding failed (best-effort)",
                    );
                }
            }
        }
    }

    /// Add an instance to a context's binding (idempotent). Triggers the
    /// same diff + persistence + notification pipeline as `set_binding`.
    pub async fn bind(self: &Arc<Self>, context_id: ContextId, instance: InstanceId) -> McpResult<()> {
        // A read failure must not stand in for an empty binding: the write
        // below replaces the whole persisted loadout.
        let mut binding = self.binding_checked(&context_id).await?;
        binding.allow(instance);
        self.set_binding(context_id, binding).await
    }

    /// Remove an instance from a context's binding (idempotent if absent).
    /// Also evicts `name_map` entries pointing at the dropped instance so
    /// follow-up calls surface the removed-tool error cleanly.
    pub async fn unbind(self: &Arc<Self>, context_id: ContextId, instance: &InstanceId) -> McpResult<()> {
        // A read failure must not stand in for an empty binding: the write
        // below replaces the whole persisted loadout.
        let mut binding = self.binding_checked(&context_id).await?;
        binding.revoke(instance);
        self.set_binding(context_id, binding).await
    }

    /// Expand a binding into its `(instance, tool_name)` pair set using the
    /// cached `tool_snapshots` map. Used for diff computation on binding
    /// mutation. A `*` binding spans every snapshotted instance, the same
    /// expansion `list_visible_tools` applies, because `candidate_instances`
    /// cannot enumerate the registry.
    async fn binding_visible_tool_pairs(
        &self,
        binding: &ContextToolBinding,
    ) -> HashSet<(InstanceId, String)> {
        let snapshots = self.tool_snapshots.lock().await;
        let instances: Vec<InstanceId> = if binding.all_instances {
            snapshots.keys().cloned().collect()
        } else {
            binding.candidate_instances()
        };
        let mut pairs = HashSet::new();
        for instance in &instances {
            if let Some(tools) = snapshots.get(instance) {
                for kt in tools {
                    if binding.allows_tool(instance, &kt.name) {
                        pairs.insert((instance.clone(), kt.name.clone()));
                    }
                }
            }
        }
        pairs
    }

    /// Fire per-instance `ToolAdded` / `ToolRemoved` into a specific context
    /// for the set-difference between old and new pair sets. Tool names are
    /// grouped by instance so each instance's diff is one notification block
    /// — not one block per tool (D-35 coalesced). Tool names within a batch
    /// are sorted for stable summary lines across runs.
    async fn emit_binding_diff(
        self: &Arc<Self>,
        context_id: ContextId,
        old_pairs: &HashSet<(InstanceId, String)>,
        new_pairs: &HashSet<(InstanceId, String)>,
    ) {
        // A context whose model has not run has no roster to change: its first
        // request carries the whole tool list. An rc create script grants
        // several instances, and announcing each would hand the model a stack
        // of notices about tools it already has.
        if !self.model_has_run(context_id).await {
            return;
        }
        let added = group_pairs_by_instance(new_pairs.difference(old_pairs));
        let removed = group_pairs_by_instance(old_pairs.difference(new_pairs));
        for (instance, tools) in added {
            let count = tools.len();
            let payload = NotificationPayload {
                instance: instance.as_str().to_string(),
                kind: kaijutsu_types::NotificationKind::ToolAdded,
                level: None,
                tools,
                count: Some(count),
                detail: None,
            };
            self.emit_for_context(context_id, &instance, payload).await;
        }
        for (instance, tools) in removed {
            let count = tools.len();
            let payload = NotificationPayload {
                instance: instance.as_str().to_string(),
                kind: kaijutsu_types::NotificationKind::ToolRemoved,
                level: None,
                tools,
                count: Some(count),
                detail: None,
            };
            self.emit_for_context(context_id, &instance, payload).await;
        }
    }

    /// D-56: walk `list_tools` hook entries and strip any `KernelTool`
    /// whose `(instance, name)` matches a `Deny` entry. `Log` fires a
    /// `tracing::event!` and keeps the tool. `BuiltinInvoke` /
    /// `ShortCircuit` / `Kaish` are rejected at `hook_add` time (D-56,
    /// `validate_action_for_phase`) so they never reach this path;
    /// unreachable arms are skipped here rather than panicking, since
    /// a broker loaded with pre-D-56 state could in principle carry one.
    async fn apply_list_tools_filter(&self, ctx: &CallContext, tools: &mut Vec<KernelTool>) {
        let entries = {
            let guard = self.hooks.read().await;
            if guard.list_tools.entries.is_empty() {
                return;
            }
            guard.list_tools.entries.clone()
        };
        // Sort once: priority asc, insertion order tiebreak. Log entries
        // execute before Deny at the same priority so observability fires
        // before mutation. Within a single tool, the first matching Deny
        // terminates further evaluation for that tool (no point running
        // more filters after we've stripped it).
        let mut ordered: Vec<(usize, super::hook_table::HookEntry)> =
            entries.into_iter().enumerate().collect();
        ordered.sort_by_key(|(idx, e)| (e.priority, *idx));

        tools.retain(|kt| {
            let synth_params = KernelCallParams {
                instance: kt.instance.clone(),
                tool: kt.name.clone(),
                arguments: serde_json::Value::Null,
            };
            for (_idx, entry) in &ordered {
                if !hook_matches(entry, &synth_params, ctx) {
                    continue;
                }
                match &entry.action {
                    HookAction::Log(spec) => match spec.level {
                        tracing::Level::TRACE => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::TRACE,
                            phase = "list_tools",
                            hook_id = %entry.id,
                            instance = %kt.instance,
                            tool = %kt.name,
                            "{}", spec.target,
                        ),
                        tracing::Level::DEBUG => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::DEBUG,
                            phase = "list_tools",
                            hook_id = %entry.id,
                            instance = %kt.instance,
                            tool = %kt.name,
                            "{}", spec.target,
                        ),
                        tracing::Level::INFO => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::INFO,
                            phase = "list_tools",
                            hook_id = %entry.id,
                            instance = %kt.instance,
                            tool = %kt.name,
                            "{}", spec.target,
                        ),
                        tracing::Level::WARN => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::WARN,
                            phase = "list_tools",
                            hook_id = %entry.id,
                            instance = %kt.instance,
                            tool = %kt.name,
                            "{}", spec.target,
                        ),
                        tracing::Level::ERROR => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::ERROR,
                            phase = "list_tools",
                            hook_id = %entry.id,
                            instance = %kt.instance,
                            tool = %kt.name,
                            "{}", spec.target,
                        ),
                    },
                    HookAction::Deny(reason) => {
                        tracing::debug!(
                            phase = "list_tools",
                            hook_id = %entry.id,
                            instance = %kt.instance,
                            tool = %kt.name,
                            reason = %reason,
                            "tool hidden by ListTools Deny hook",
                        );
                        return false;
                    }
                    // Never reached in normal operation (D-56 rejects these
                    // at add time). Defensive no-op if somehow present.
                    HookAction::ShortCircuit(_) | HookAction::Invoke(_) | HookAction::Ask(_) => {}
                }
            }
            true
        });
    }

    /// Persist a binding to the kernel DB. No-op when the DB handle is
    /// not set (tests, early bootstrap). A failed write is the caller's
    /// error: the in-memory cache is only updated after this succeeds.
    async fn persist_binding(
        &self,
        context_id: ContextId,
        binding: &ContextToolBinding,
    ) -> McpResult<()> {
        let db = match self.db.read().await.clone() {
            Some(h) => h,
            None => return Ok(()),
        };
        let mut guard = db.lock();
        guard
            .upsert_context_binding(context_id, binding)
            .map_err(|e| McpError::BindingNotPersisted {
                context: context_id,
                reason: e.to_string(),
            })
    }

    /// Drop a binding. D-44: walk any live subscriptions for this context
    /// and best-effort unsubscribe on each server. Subscription drops are
    /// not replayed from the oplog — they are a live side effect.
    ///
    /// Upstream `unsubscribe` goes out only for a `(instance, uri)` no other
    /// context still watches: the server call is per resource and knows
    /// nothing about contexts, so sending it while a sibling subscribes
    /// would silently stop that sibling's updates.
    pub async fn clear_binding(&self, context_id: &ContextId) -> McpResult<()> {
        // Drain this context's set, then keep only what nobody else watches.
        let pending = {
            let mut subs = self.subscriptions.lock().await;
            subs.remove(context_id).map(|set| {
                set.into_iter()
                    .filter(|(instance, uri)| {
                        !subs
                            .values()
                            .any(|other| other.contains(&(instance.clone(), uri.clone())))
                    })
                    .collect::<HashSet<(InstanceId, String)>>()
            })
        };
        if let Some(set) = pending {
            let system_ctx = CallContext::system_for_context(*context_id);
            for (instance, uri) in set {
                let server = self.instances.read().await.get(&instance).cloned();
                if let Some(server) = server
                    && let Err(e) = server.unsubscribe(&uri, &system_ctx).await
                {
                    tracing::debug!(
                        context_id = %context_id,
                        instance = %instance,
                        uri = %uri,
                        error = ?e,
                        "unsubscribe during clear_binding failed (best-effort)",
                    );
                }
            }
        }
        // Drop any parent-block entries for this context.
        self.resource_parents
            .lock()
            .await
            .retain(|(ctx, _, _), _| ctx != context_id);
        // Durable row first, cache second, as in `set_binding`.
        self.forget_persisted_binding(context_id).await?;
        self.bindings.write().await.remove(context_id);
        Ok(())
    }

    /// Delete the durable binding row, so a cleared binding STAYS cleared.
    ///
    /// Dropping only the in-memory entry does not reset anything: `binding()`
    /// re-hydrates from the kernel DB on a cache miss, so the very next read
    /// would resurrect the row this call is meant to remove.
    ///
    /// A failed delete is the caller's error, as in [`Self::persist_binding`]:
    /// the row would outlive the reset and the next read would show the prior
    /// loadout, so the reset must not report success.
    async fn forget_persisted_binding(&self, context_id: &ContextId) -> McpResult<()> {
        let db = match self.db.read().await.clone() {
            Some(h) => h,
            None => return Ok(()),
        };
        let guard = db.lock();
        guard
            .delete_context_binding(*context_id)
            .map(|_deleted| ())
            .map_err(|e| McpError::BindingNotPersisted {
                context: *context_id,
                reason: e.to_string(),
            })
    }

    /// Read a context's binding, hydrating from the kernel DB on cache miss.
    /// (D-54) First-touch loads from persistent storage so
    /// curation survives kernel restart. Callers that fall back to "bind
    /// all registered" on `None` will observe the persisted binding here.
    /// Returns `None` if no row exists in DB (never-bound context) or the
    /// DB is not wired (tests).
    pub async fn binding(&self, context_id: &ContextId) -> Option<ContextToolBinding> {
        if let Some(b) = self.bindings.read().await.get(context_id).cloned() {
            return Some(b);
        }
        let db = self.db.read().await.clone()?;
        let loaded = {
            let guard = db.lock();
            match guard.get_context_binding(*context_id) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        context_id = %context_id,
                        error = ?e,
                        "failed to load context binding; treating as absent",
                    );
                    return None;
                }
            }
        };
        if let Some(loaded) = loaded {
            // Cache in memory for subsequent lookups.
            self.bindings
                .write()
                .await
                .insert(*context_id, loaded.clone());
            Some(loaded)
        } else {
            None
        }
    }

    /// Like [`Self::binding`], but surfaces a genuine DB read failure as an
    /// error instead of silently treating it the same as "never bound".
    /// `binding()` stays `Option`-returning for its many read-only call
    /// sites (`kj binding show`, the bindings MCP server, tests) where "no
    /// row" and "DB trouble" are both correctly deny-by-default; this
    /// variant is for call sites — like tool dispatch — where conflating a
    /// storage fault with a legitimate empty binding surfaces later as a
    /// confusing "tool not found" with no clue a DB read failed.
    pub async fn binding_checked(&self, context_id: &ContextId) -> McpResult<ContextToolBinding> {
        if let Some(b) = self.bindings.read().await.get(context_id).cloned() {
            return Ok(b);
        }
        let Some(db) = self.db.read().await.clone() else {
            // No DB wired (tests / ephemeral broker) — never-bound is the
            // only possible state; deny-by-default.
            return Ok(ContextToolBinding::default());
        };
        let loaded = {
            let guard = db.lock();
            guard
                .get_context_binding(*context_id)
                .map_err(|e| McpError::BindingUnavailable {
                    context: *context_id,
                    reason: e.to_string(),
                })?
        };
        match loaded {
            Some(loaded) => {
                self.bindings
                    .write()
                    .await
                    .insert(*context_id, loaded.clone());
                Ok(loaded)
            }
            None => Ok(ContextToolBinding::default()),
        }
    }

    /// Capability gate for facade tools (`shell`, `edit_input`, `submit_input`)
    /// — the non-broker-routed surface that reaches the kernel over the shared
    /// RPC handlers (`shell_execute`/`edit_input`/`submit_input`), which both
    /// the human app and external agents cross. Deny-by-default through the one
    /// [`ContextToolBinding::allows`] predicate: a facade is refused unless the
    /// context's binding positively grants it (an absent binding grants
    /// nothing). Facades never enter `call_tool`.
    pub async fn check_facade(&self, context_id: &ContextId, facade: &str) -> McpResult<()> {
        // Surface a genuine binding-fetch failure (a real DB read error) as
        // this call's own error instead of letting `binding()` collapse it
        // to an empty (deny-all) binding, which read later as an
        // indistinguishable `FacadeDenied` instead of a storage fault. This
        // also warms the in-memory binding cache `binding()` reads next
        // (same pattern as `dispatch_tool_via_broker_with_cancel` in
        // `kernel.rs`).
        self.binding_checked(context_id).await?;
        let binding = self.binding(context_id).await.unwrap_or_default();
        if !binding.allows(&super::binding::Capability::Facade(facade.to_string())) {
            return Err(McpError::FacadeDenied {
                facade: facade.to_string(),
            });
        }
        Ok(())
    }

    /// The RPC shell's gate and policy: either shell facade opens it, and the
    /// facade chooses the shell. `facade:shell_write` gives the writable shell,
    /// so a context granted only it (a coder, whose model sees one shell tool)
    /// keeps the person's shell box. `facade:shell` alone gives the read-only
    /// shell, the same one the model's `shell` tool runs, so a read-only seat
    /// (a toolie) has no write path through the person's box or
    /// `kaijutsu-mcp`. A refusal names `shell`.
    pub async fn check_shell_facade(
        &self,
        context_id: &ContextId,
    ) -> McpResult<crate::runtime::context_shell::ShellPolicy> {
        use crate::runtime::context_shell::ShellPolicy;
        match self.check_facade(context_id, "shell").await {
            Ok(()) => Ok(ShellPolicy::Agent),
            Err(McpError::FacadeDenied { .. }) => self.check_facade(context_id, "shell_readonly").await
                .map(|()| ShellPolicy::ReadOnly),
            Err(other) => Err(other),
        }
    }

    /// Compute the visible tool list for `context_id` by walking the
    /// binding's `allowed_instances` and applying sticky `Auto` resolution
    /// (D-20). Updates the sticky `name_map` side-effectfully with
    /// freshly-resolved names, and persists the binding when it gains any.
    /// A fault reading or persisting the binding is this call's error, and
    /// nothing is cached for it. The list is sorted by visible name.
    pub async fn list_visible_tools(
        &self,
        context_id: ContextId,
        ctx: &CallContext,
    ) -> McpResult<Vec<(String, KernelTool)>> {
        // The hydrating accessor, so the first listing in a fresh process
        // reads the persisted binding, and the checked one, so a DB fault is
        // not listed (and cached) as an empty deny-all binding.
        let binding = self.binding_checked(&context_id).await?;
        // Candidate servers span every instance referenced by a grant —
        // instance-wide *or* tool-granular — so a context that was granted a
        // single `instance:tool` still has that instance's server queried.
        // `all_instances` ("*") means every registered instance, which
        // `candidate_instances()` cannot enumerate, so query the full registry.
        let servers: Vec<Arc<dyn McpServerLike>> = {
            let guard = self.instances.read().await;
            if binding.all_instances {
                guard.values().cloned().collect()
            } else {
                binding
                    .candidate_instances()
                    .iter()
                    .filter_map(|id| guard.get(id).cloned())
                    .collect()
            }
        };

        // Gather advertised tools, keeping only those the binding allows.
        // For a pure instance grant `allows()` is true for every tool (same
        // surface as before); a tool grant narrows to the named tool.
        let mut all: Vec<KernelTool> = Vec::new();
        for server in servers {
            let tools = server.list_tools(ctx).await?;
            all.extend(
                tools
                    .into_iter()
                    .filter(|kt| binding.allows_tool(&kt.instance, &kt.name)),
            );
        }

        // (D-56) Apply `ListTools` hook filter before resolution
        // so denied tools never enter `name_map` — they become uncallable
        // via `call_tool` in the same stroke, because `binding.resolve`
        // has no entry for them. Matches on raw (instance, tool_name) per
        // D-56; sticky visible name is irrelevant here.
        self.apply_list_tools_filter(ctx, &mut all).await;

        // Auto-resolve: unqualified if unique across visible set, else
        // qualified as `instance__tool`. Names are cleaned so each visible
        // name matches `^[a-zA-Z0-9_-]{1,128}$` — Anthropic's tool-name
        // pattern, the strictest of our providers. Anthropic rejects any
        // request containing a non-conforming tool name, so an uncleaned
        // name like `builtin.block.create` (instance `builtin.block`
        // contains `.`) fails the request server-side with no per-tool fallback.
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for kt in &all {
            *counts.entry(kt.name.as_str()).or_insert(0) += 1;
        }
        let mut resolutions: Vec<(ResolvedName, String)> = Vec::new();
        for kt in &all {
            let raw = if counts.get(kt.name.as_str()).copied().unwrap_or(0) > 1 {
                format!("{}__{}", kt.instance.as_str(), kt.name)
            } else {
                kt.name.clone()
            };
            let visible = clean_visible_tool_name(&raw);
            resolutions.push(((kt.instance.clone(), kt.name.clone()), visible));
        }

        // Merge stickily into the binding, persist any new names, and cache.
        let mut binding = binding;
        let names_before = binding.name_map.len();
        binding.apply_resolutions(resolutions);
        if binding.name_map.len() != names_before {
            self.persist_binding(context_id, &binding).await?;
        }
        self.bindings
            .write()
            .await
            .insert(context_id, binding.clone());

        // Build the visible-name → KernelTool map.
        let mut out: Vec<(String, KernelTool)> = Vec::new();
        for kt in all {
            let key = (kt.instance.clone(), kt.name.clone());
            if let Some((visible_name, _)) = binding
                .name_map
                .iter()
                .find(|(_, v)| **v == key)
            {
                out.push((visible_name.clone(), kt));
            }
        }
        // Sorted by visible name: a model request carries this list near
        // the top of its prompt, and the instance map's order changes with
        // registration and restarts, which would break a provider's prefix
        // cache.
        out.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(out)
    }

    /// The one tool-call pipeline. Hook evaluation runs at three
    /// pinch points: `PreCall` before the server call, `PostCall` on success,
    /// `OnError` on failure. ShortCircuit in any phase bypasses the server
    /// (or converts an error to a success in OnError). Deny terminates with
    /// `McpError::denied_by_hook`.
    ///
    /// Outer wrapper installs the per-task `HOOK_DEPTH` scope on first
    /// entry, reuses it on recursive re-entry from hook bodies so the depth
    /// counter survives `broker.call_tool(...)` calls from inside an
    /// `Invoke` body (D-47).
    pub async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        if HOOK_DEPTH.try_with(|_| ()).is_ok() {
            self.call_tool_inner(params, ctx, cancel).await
        } else {
            HOOK_DEPTH
                .scope(
                    std::cell::Cell::new(0),
                    self.call_tool_inner(params, ctx, cancel),
                )
                .await
        }
    }

    #[tracing::instrument(
        name = "broker.call_tool",
        skip(self, ctx, cancel),
        fields(
            instance = %params.instance,
            tool = %params.tool,
            context.id = %ctx.context_id,
            principal.id = %ctx.principal_id,
            actor.id = %ctx.actor_id,
            reviewer.id = tracing::field::Empty,
        )
    )]
    async fn call_tool_inner(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if let Some(reviewer) = ctx.reviewer_id {
            tracing::Span::current().record("reviewer.id", tracing::field::display(reviewer));
        }
        let server = {
            let guard = self.instances.read().await;
            guard
                .get(&params.instance)
                .cloned()
                .ok_or_else(|| McpError::InstanceNotFound(params.instance.clone()))?
        };

        // Capability refuse (defense-in-depth). `list_visible_tools` already
        // hides un-granted tools from the in-kernel model, but `call_tool` is
        // also reachable by anything that can name an `(instance, tool)` pair
        // directly (external agents, hook `Invoke` bodies). Enforce the same
        // allow-set here so both drivers converge on one predicate.
        // Deny-by-default: refuse unless the context's binding positively
        // allows this `(instance, tool)`. No bypass — a hook `Invoke` body runs
        // subject to its context's own binding. A context that HAS a binding is
        // always enforced (an empty binding denies). An *unbound* context is
        // refused only on a real kernel (`engage_unbound_deny`); bare-broker
        // unit tests that don't touch the gate leave it permissive.
        // Surface a genuine binding-fetch failure (a real DB read error) as
        // this call's own error instead of letting it collapse into the
        // `None` arm below and read as an ordinary unbound context. This
        // also warms the in-memory binding cache `self.binding()` reads
        // next (same pattern as `dispatch_tool_via_broker_with_cancel` in
        // `kernel.rs`). A context with no binding row is not cached, so an
        // unbound context costs two reads, not one.
        self.binding_checked(&ctx.context_id).await?;
        let allowed = match self.binding(&ctx.context_id).await {
            Some(binding) => binding.allows_tool(&params.instance, &params.tool),
            None => !self
                .enforce_unbound_deny
                .load(std::sync::atomic::Ordering::Relaxed),
        };
        if !allowed {
            return Err(McpError::CapabilityDenied {
                instance: params.instance.clone(),
                tool: params.tool.clone(),
            });
        }

        let policy = self
            .policies
            .read()
            .await
            .get(&params.instance)
            .cloned()
            .unwrap_or_default();

        let sem = self
            .semaphores
            .read()
            .await
            .get(&params.instance)
            .cloned();
        let _permit = match sem {
            Some(sem) => match sem.try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    return Err(McpError::Policy(PolicyError::ConcurrencyCap {
                        instance: params.instance.clone(),
                        max: policy.max_concurrency,
                    }));
                }
            },
            None => None,
        };

        // PreCall — may short-circuit the call entirely, or deny it outright.
        match self
            .evaluate_phase(McpHookPhase::PreCall, &params, ctx, PhasePayload::None, &cancel)
            .await?
        {
            PhaseOutcome::Continue => {}
            PhaseOutcome::ShortCircuit { hook_id, result } => {
                emit_short_circuit_attribution(McpHookPhase::PreCall, &hook_id);
                // PostCall still runs on short-circuit per §4.3 evaluation law
                // — it observes that a (synthetic) result was produced.
                // Result can itself short-circuit or deny.
                return match self
                    .evaluate_phase(
                        McpHookPhase::PostCall,
                        &params,
                        ctx,
                        PhasePayload::Result(&result, None),
                        &cancel,
                    )
                    .await?
                {
                    PhaseOutcome::Continue => Ok(result),
                    PhaseOutcome::ShortCircuit { hook_id, result: r2 } => {
                        emit_short_circuit_attribution(McpHookPhase::PostCall, &hook_id);
                        Ok(r2)
                    }
                    PhaseOutcome::Deny { hook_id, reason, ask } => {
                        emit_deny_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                        Err(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
                    }
                    PhaseOutcome::GateUnavailable { hook_id, reason, ask } => {
                        emit_gate_unavailable_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                        Err(McpError::gate_unavailable(Some(hook_id), ask, reason))
                    }
                    PhaseOutcome::GatePending { hook_id, reason, ask } => {
                        emit_gate_pending_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                        Err(McpError::gate_pending(Some(hook_id), ask, reason))
                    }
                };
            }
            PhaseOutcome::Deny { hook_id, reason, ask } => {
                emit_deny_attribution(McpHookPhase::PreCall, &hook_id, &reason);
                return Err(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason));
            }
            PhaseOutcome::GateUnavailable { hook_id, reason, ask } => {
                emit_gate_unavailable_attribution(McpHookPhase::PreCall, &hook_id, &reason);
                return Err(McpError::gate_unavailable(Some(hook_id), ask, reason));
            }
            PhaseOutcome::GatePending { hook_id, reason, ask } => {
                emit_gate_pending_attribution(McpHookPhase::PreCall, &hook_id, &reason);
                return Err(McpError::gate_pending(Some(hook_id), ask, reason));
            }
        }

        let instance_for_timeout = params.instance.clone();
        let timeout_ms = policy.call_timeout.as_millis() as u64;
        let call_params_for_hooks = params.clone();
        let cancel_for_call = cancel.clone();
        let span = tracing::info_span!(
            "server.call_tool",
            instance = %params.instance,
            tool = %params.tool,
            context.id = %ctx.context_id,
            principal.id = %ctx.principal_id,
            actor.id = %ctx.actor_id,
            reviewer.id = tracing::field::Empty,
        );
        if let Some(reviewer) = ctx.reviewer_id {
            span.record("reviewer.id", tracing::field::display(reviewer));
        }
        let execution_owns_hooks = server.result_hook_owner() == super::server_like::ResultHookOwner::Execution;
        let call_fut = server.call_tool(params, ctx, cancel_for_call).instrument(span);

        // Race the call against (a) the per-instance timeout and (b) an
        // externally-supplied cancellation (M2-B5). Without (b) a hard
        // interrupt would wait the full call_timeout for builtin servers
        // that don't observe the token themselves.
        let call_result: Result<McpResult<KernelToolResult>, McpError> = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            r = tokio::time::timeout(policy.call_timeout, call_fut) => {
                r.map_err(|_| McpError::Policy(PolicyError::Timeout {
                    instance: instance_for_timeout.clone(),
                    timeout_ms,
                }))
            }
        };

        match call_result {
            Ok(Ok(result)) => {
                // Size check — pathological output must not OOM the kernel.
                // M3-D4: instead of erroring, truncate the result text in
                // place (head + tail, see `truncate_result_to_budget`) so
                // the model still sees useful data plus a clear note about
                // what was cut, instead of losing the whole call.
                let mut result = result;
                let size = estimate_result_size(&result);
                if size > policy.max_result_bytes {
                    truncate_result_to_budget(&mut result, policy.max_result_bytes);
                }
                if execution_owns_hooks { return Ok(result); }
                match self
                    .evaluate_phase(
                        McpHookPhase::PostCall,
                        &call_params_for_hooks,
                        ctx,
                        PhasePayload::Result(&result, None),
                        &cancel,
                    )
                    .await?
                {
                    PhaseOutcome::Continue => Ok(result),
                    PhaseOutcome::ShortCircuit { hook_id, result: r2 } => {
                        emit_short_circuit_attribution(McpHookPhase::PostCall, &hook_id);
                        Ok(r2)
                    }
                    PhaseOutcome::Deny { hook_id, reason, ask } => {
                        emit_deny_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                        Err(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
                    }
                    PhaseOutcome::GateUnavailable { hook_id, reason, ask } => {
                        emit_gate_unavailable_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                        Err(McpError::gate_unavailable(Some(hook_id), ask, reason))
                    }
                    PhaseOutcome::GatePending { hook_id, reason, ask } => {
                        emit_gate_pending_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                        Err(McpError::gate_pending(Some(hook_id), ask, reason))
                    }
                }
            }
            Ok(Err(McpError::Cancelled)) | Err(McpError::Cancelled) => Err(McpError::Cancelled),
            Ok(Err(e)) => {
                if execution_owns_hooks { return Err(e); }
                self.run_on_error_then_err(&call_params_for_hooks, ctx, e, &cancel)
                    .await
            }
            Err(timeout_err) => {
                if execution_owns_hooks { return Err(timeout_err); }
                self.run_on_error_then_err(&call_params_for_hooks, ctx, timeout_err, &cancel)
                    .await
            }
        }
    }

    /// Run `OnError` and return either a short-circuited success (converting
    /// the error) or the original error. `Deny` on the error path still
    /// returns `McpError::denied_by_hook` — a denial overrides the
    /// original error in the attribution channel. An `Ask` that never
    /// reached a verdict overrides it with `McpError::gate_unavailable`
    /// instead, same override, honest reason.
    async fn run_on_error_then_err(
        &self,
        params: &KernelCallParams,
        ctx: &CallContext,
        err: McpError,
        cancel: &CancellationToken,
    ) -> McpResult<KernelToolResult> {
        match self
            .evaluate_phase(McpHookPhase::OnError, params, ctx, PhasePayload::Error(&err, None), cancel)
            .await
        {
            Ok(PhaseOutcome::Continue) => Err(err),
            Ok(PhaseOutcome::ShortCircuit { hook_id, result }) => {
                emit_short_circuit_attribution(McpHookPhase::OnError, &hook_id);
                Ok(result)
            }
            Ok(PhaseOutcome::Deny { hook_id, reason, ask }) => {
                emit_deny_attribution(McpHookPhase::OnError, &hook_id, &reason);
                Err(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
            }
            Ok(PhaseOutcome::GateUnavailable { hook_id, reason, ask }) => {
                emit_gate_unavailable_attribution(McpHookPhase::OnError, &hook_id, &reason);
                Err(McpError::gate_unavailable(Some(hook_id), ask, reason))
            }
            Ok(PhaseOutcome::GatePending { hook_id, reason, ask }) => {
                emit_gate_pending_attribution(McpHookPhase::OnError, &hook_id, &reason);
                Err(McpError::gate_pending(Some(hook_id), ask, reason))
            }
            Err(McpError::Cancelled) => Err(McpError::Cancelled),
            Err(eval_err) => {
                tracing::warn!(
                    error = ?eval_err,
                    "on_error evaluation failed; returning original error",
                );
                Err(err)
            }
        }
    }

    /// Evaluate one hook phase against a call site. Snapshots the matching
    /// entries under a short read-lock on `hooks`, drops the guard before any
    /// awaits, then walks matches in priority order (ascending, insertion-
    /// tiebreak) applying each action. Terminal actions (`ShortCircuit`,
    /// `Deny`) stop the walk; `Log`, `Invoke-Ok` continue. `Invoke-Err`
    /// terminates the phase as `Deny` with the hook's error text as reason.
    ///
    /// D-51 retired: admin MCP servers (`builtin.hooks`, `builtin.bindings`)
    /// are subject to hook evaluation like every other instance. An
    /// operator who locks themselves out with an overbroad Deny recovers
    /// by editing the persisted hook row out of the DB (`sqlite3
    /// kernel.db "DELETE FROM hooks WHERE ..."`) and restarting. Kernel
    /// recovery is out-of-band; the broker doesn't self-guard.
    async fn evaluate_phase(
        &self,
        phase: McpHookPhase,
        params: &KernelCallParams,
        ctx: &CallContext,
        payload: PhasePayload<'_>,
        cancel: &CancellationToken,
    ) -> McpResult<PhaseOutcome> {
        // Keep the scope wrapper from carrying the full recursive evaluator
        // on every enclosing rc/command future's stack.
        let evaluation = Box::pin(self.evaluate_phase_body(phase, params, ctx, payload, cancel));
        if HOOK_DEPTH.try_with(|_| ()).is_ok() { evaluation.await }
            else { inherit_hook_depth(0, evaluation).await }
    }

    /// [`Self::evaluate_phase`]'s body.
    async fn evaluate_phase_body(
        &self,
        phase: McpHookPhase,
        params: &KernelCallParams,
        ctx: &CallContext,
        payload: PhasePayload<'_>,
        cancel: &CancellationToken,
    ) -> McpResult<PhaseOutcome> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        // The gate config this call's fast path loads below, kept for
        // `run_kaish_hook` to reuse for `KJ_TOOL_PLAN`'s tier stamping when
        // the call escalates to the hooks — one load instead of a second one
        // per hook body.
        let mut early_gate_config: Option<crate::kj::gate_policy::GateConfig> = None;
        // The gate policy runs before any hook (`kj/gate_policy.rs`,
        // `docs/gate-policy-tuning.md`): a shell program it allows outright
        // — every statement a `kj ledger` call, read-only `kj`, or an
        // allow-tier key — reaches no PreCall hook at all, not the asking
        // hook it would deadlock and not the scorer either; a program with
        // a deny-tier statement is refused here, with the layer and key
        // named; anything else meets the hooks as before. A program that
        // does not parse is not allowed and the hooks see it as before.
        if phase == McpHookPhase::PreCall
            && matches!(params.tool.as_str(), "shell" | "shell_readonly")
            && let Some(command) = params.arguments.get("command").and_then(|v| v.as_str())
            && let Ok(statements) = kaish_kernel::ast::plan::plan_program(command)
        {
            let load = self.gate_config_load().await;
            let config = match &load {
                Ok(config) => config,
                Err(e) => {
                    // A fault, not a verdict: the file is the remedy, and
                    // the message names it.
                    return Ok(PhaseOutcome::GateUnavailable {
                        hook_id: HookId(GATE_POLICY_SUBJECT.into()),
                        reason: e.to_string(),
                        ask: None,
                    });
                }
            };
            let performer = match self.performer_for(ctx).await {
                Ok(performer) => performer,
                Err(reason) => {
                    return Ok(PhaseOutcome::GateUnavailable {
                        hook_id: HookId(GATE_POLICY_SUBJECT.into()),
                        reason,
                        ask: None,
                    });
                }
            };
            let layers = crate::kj::gate_policy::Layers {
                config,
                performer: performer.as_ref(),
            };
            let policy = match self.program_policy(command, &statements, ctx, layers).await {
                Ok(policy) => policy,
                Err(reason) => {
                    return Ok(PhaseOutcome::GateUnavailable {
                        hook_id: HookId(GATE_POLICY_SUBJECT.into()),
                        reason,
                        ask: None,
                    });
                }
            };
            match policy.verdict() {
                approval_ledger::types::AskVerdict::Allow => {
                    return Ok(PhaseOutcome::Continue);
                }
                approval_ledger::types::AskVerdict::Deny => {
                    let reason = policy.describe_planned(&statements, false);
                    let hook_id = HookId(GATE_POLICY_SUBJECT.into());
                    return Ok(PhaseOutcome::Deny {
                        hook_id,
                        reason,
                        ask: None,
                    });
                }
                approval_ledger::types::AskVerdict::Escalate => {
                    early_gate_config = Some(config.clone());
                }
            }
        }

        // Snapshot matching entries + their indices so the sort is stable
        // across priority ties (the HashTable::entries Vec is the
        // authoritative insertion order).
        let snapshot: Vec<(usize, super::hook_table::HookEntry)> = {
            let guard = self.hooks.read().await;
            let table = match phase {
                McpHookPhase::PreCall => &guard.pre_call,
                McpHookPhase::PostCall => &guard.post_call,
                McpHookPhase::OnError => &guard.on_error,
                McpHookPhase::OnNotification => &guard.on_notification,
                McpHookPhase::ListTools => &guard.list_tools,
            };
            table
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| hook_matches(e, params, ctx))
                .map(|(i, e)| (i, e.clone()))
                .collect()
        };
        if snapshot.is_empty() {
            return Ok(PhaseOutcome::Continue);
        }
        let mut ordered = snapshot;
        ordered.sort_by_key(|(idx, e)| (e.priority, *idx));

        let review = match &payload {
            PhasePayload::Result(_, review) | PhasePayload::Error(_, review) => *review,
            PhasePayload::None => None,
        };
        // The chain runs to the end and collapses to at most one ask: the
        // first asking hook owns it and later asks add their reasons. A deny
        // or fault anywhere ends the chain before anyone is asked. A short
        // circuit still needs the pending ask answered first: a hook that
        // replaces the result does not skip its review.
        let mut escalation: Option<(HookId, String)> = None;
        for (_idx, entry) in ordered {
            if cancel.is_cancelled() {
                return Err(McpError::Cancelled);
            }
            match entry.action {
                HookAction::Log(spec) => {
                    // LogSpec::level is a tracing::Level; dispatch via
                    // static match since tracing::event! needs a const
                    // Level.
                    match spec.level {
                        tracing::Level::TRACE => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::TRACE,
                            hook_id = %entry.id,
                            phase = ?phase,
                            instance = %params.instance,
                            tool = %params.tool,
                            "{}",
                            spec.target,
                        ),
                        tracing::Level::DEBUG => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::DEBUG,
                            hook_id = %entry.id,
                            phase = ?phase,
                            instance = %params.instance,
                            tool = %params.tool,
                            "{}",
                            spec.target,
                        ),
                        tracing::Level::INFO => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::INFO,
                            hook_id = %entry.id,
                            phase = ?phase,
                            instance = %params.instance,
                            tool = %params.tool,
                            "{}",
                            spec.target,
                        ),
                        tracing::Level::WARN => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::WARN,
                            hook_id = %entry.id,
                            phase = ?phase,
                            instance = %params.instance,
                            tool = %params.tool,
                            "{}",
                            spec.target,
                        ),
                        tracing::Level::ERROR => tracing::event!(
                            target: "kaijutsu::hooks",
                            tracing::Level::ERROR,
                            hook_id = %entry.id,
                            phase = ?phase,
                            instance = %params.instance,
                            tool = %params.tool,
                            "{}",
                            spec.target,
                        ),
                    }
                }
                HookAction::Deny(reason) => {
                    return Ok(PhaseOutcome::Deny {
                        hook_id: entry.id,
                        reason,
                        ask: None,
                    });
                }
                HookAction::ShortCircuit(result) => {
                    if let Some((ask_hook, description)) = escalation.take() {
                        match self.settle_escalation(ask_hook, description, params, ctx, phase, &payload, review, cancel).await? {
                            PhaseOutcome::Continue => {}
                            refused => return Ok(refused),
                        }
                    }
                    return Ok(PhaseOutcome::ShortCircuit {
                        hook_id: entry.id,
                        result,
                    });
                }
                HookAction::Ask(spec) => {
                    let description = spec.description.clone().unwrap_or_else(|| {
                        format!("{}.{}", params.instance, params.tool)
                    });
                    add_escalation(&mut escalation, &entry.id, description);
                }
                HookAction::Invoke(body) => match body {
                    HookBody::Builtin { name, hook } => {
                        // D-29 / D-47: guard against runaway recursion when
                        // a hook body re-enters `broker.call_tool`.
                        let _depth_guard = enter_hook_depth()?;
                        if let Err(e) = hook.invoke(params, ctx, cancel).await {
                            if matches!(e, McpError::Cancelled) || cancel.is_cancelled() {
                                return Err(McpError::Cancelled);
                            }
                            let reason = format!("hook body `{name}` returned error: {e}");
                            return Ok(PhaseOutcome::Deny {
                                hook_id: entry.id,
                                reason,
                                ask: None,
                            });
                        }
                        if cancel.is_cancelled() {
                            return Err(McpError::Cancelled);
                        }
                    }
                    HookBody::Kaish(script) => {
                        let _depth_guard = enter_hook_depth()?;
                        let outcome = self
                            .run_kaish_hook(
                                phase, &script, params, ctx, &payload, cancel,
                                early_gate_config.as_ref(),
                            )
                            .await?;
                        if cancel.is_cancelled() {
                            return Err(McpError::Cancelled);
                        }
                        match outcome {
                            KaishHookOutcome::Continue => {}
                            KaishHookOutcome::Escalate(description) => add_escalation(&mut escalation, &entry.id, description),
                            KaishHookOutcome::Deny(reason) => {
                                return Ok(PhaseOutcome::Deny { hook_id: entry.id, reason, ask: None });
                            }
                        }
                    }
                    HookBody::KaishPath(path) => {
                        // Read fresh from the VFS every fire — no cache, no
                        // snapshot (`docs/rc-on-disk.md`). An
                        // unreadable path is a `Deny`, not an escalation;
                        // see `unreadable_hook_body_reason`.
                        let body_read = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(McpError::Cancelled),
                            result = self.read_kaish_hook_body(&path) => result,
                        };
                        let body = match body_read {
                            Ok(body) => body,
                            Err(err) => {
                                let reason = unreadable_hook_body_reason(&path, &err);
                                return Ok(PhaseOutcome::Deny {
                                    hook_id: entry.id,
                                    reason,
                                    ask: None,
                                });
                            }
                        };
                        if cancel.is_cancelled() {
                            return Err(McpError::Cancelled);
                        }
                        let _depth_guard = enter_hook_depth()?;
                        let outcome = self
                            .run_kaish_hook(
                                phase, &body, params, ctx, &payload, cancel,
                                early_gate_config.as_ref(),
                            )
                            .await?;
                        if cancel.is_cancelled() {
                            return Err(McpError::Cancelled);
                        }
                        match outcome {
                            KaishHookOutcome::Continue => {}
                            KaishHookOutcome::Escalate(description) => add_escalation(&mut escalation, &entry.id, description),
                            KaishHookOutcome::Deny(reason) => {
                                return Ok(PhaseOutcome::Deny { hook_id: entry.id, reason, ask: None });
                            }
                        }
                    }
                },
            }
        }
        let Some((hook_id, description)) = escalation else {
            return Ok(PhaseOutcome::Continue);
        };
        self.settle_escalation(hook_id, description, params, ctx, phase, &payload, review, cancel).await
    }

    /// Open the chain's one ask, or collect the answer already given.
    /// `Continue` means a human allowed it.
    async fn settle_escalation(
        &self,
        hook_id: HookId,
        description: String,
        params: &KernelCallParams,
        ctx: &CallContext,
        phase: McpHookPhase,
        payload: &PhasePayload<'_>,
        review: Option<&dyn ResultReview>,
        cancel: &CancellationToken,
    ) -> McpResult<PhaseOutcome> {
        let spec = AskSpec { description: Some(description) };
        // A hook's own ask stands: the council never reads it.
        Ok(match self.run_permission_ask(&hook_id, &spec, params, ctx, phase, payload, review, false, cancel).await? {
            PermissionAskOutcome::Proceed { .. } => PhaseOutcome::Continue,
            PermissionAskOutcome::Denied { reason, ask } => PhaseOutcome::Deny { hook_id, reason, ask },
            PermissionAskOutcome::Unavailable { reason, ask } => {
                PhaseOutcome::GateUnavailable { hook_id, reason, ask }
            }
            PermissionAskOutcome::Pending { reason, ask } => PhaseOutcome::GatePending { hook_id, reason, ask },
        })
    }

    /// `gate.toml` as the kernel's `/config/kernel` mount holds it right
    /// now. A broker with no kernel wired has no config tree to read and
    /// gets the empty config: the builtin layer alone, which is the state
    /// every hook-pipeline test runs in.
    async fn gate_config_load(&self) -> crate::kj::gate_policy::GateConfigLoad {
        match self.kj_dispatcher().await {
            Some(dispatcher) => {
                crate::kj::gate_policy::load_config(dispatcher.kernel().vfs(), dispatcher.kernel().kernel_db()).await
            }
            None => crate::kj::gate_policy::no_config(),
        }
    }

    /// The calling context's performer, for the config layers keyed on it
    /// (`gate_policy::performer_of`). `None` with no dispatcher wired, no
    /// row for the context, or no performer. `Err` when the sheet does not
    /// read, so the call is refused.
    async fn performer_for(&self, ctx: &CallContext) -> Result<Option<crate::kj::gate_policy::GatePerformer>, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else { return Ok(None) };
        let db = dispatcher.kernel_db().lock();
        crate::kj::gate_policy::performer_of(&db, Some(ctx.context_id))
    }

    /// Record a durable ask with the phase's authority. PreCall approval can
    /// execute its captured source. A result review is owned by the caller's
    /// retained outcome and resumes this same hook snapshot after its answer.
    /// Callers without a result-review owner fail before opening such an ask.
    ///
    /// With `council`, a PreCall ask is read by the council first
    /// (`crate::council::gate::consult`), and its verdict reaches the gate's
    /// own evaluation: an allow becomes an auto-decided row, anything else an
    /// ask carrying the council's signal.
    #[allow(clippy::too_many_arguments)]
    async fn run_permission_ask(
        &self,
        hook_id: &HookId,
        spec: &AskSpec,
        params: &KernelCallParams,
        ctx: &CallContext,
        phase: McpHookPhase,
        payload: &PhasePayload<'_>,
        review: Option<&dyn ResultReview>,
        council: bool,
        cancel: &CancellationToken,
    ) -> McpResult<PermissionAskOutcome> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let description = spec
            .description
            .clone()
            .unwrap_or_else(|| format!("{}.{}", params.instance, params.tool));

        let Some(dispatcher) = self.kj_dispatcher().await else {
            tracing::warn!(
                target: "kaijutsu::hooks",
                hook_id = %hook_id,
                instance = %params.instance,
                tool = %params.tool,
                context_id = %ctx.context_id,
                "permission ask fired with no KjDispatcher wired (Broker::set_kj_dispatcher never \
                 called, or a bare Broker::new() in a test); refusing (fail-closed, gate unavailable)",
            );
            return Ok(PermissionAskOutcome::Unavailable {
                reason: "permission ask: no kj dispatcher wired (fail-closed, gate unavailable)"
                    .into(),
                ask: None,
            });
        };

        let caller = crate::kj::KjCaller {
            principal_id: ctx.principal_id,
            actor_id: ctx.actor_id,
            reviewer_id: ctx.reviewer_id,
            context_id: Some(ctx.context_id),
            session_id: ctx.session_id,
            confirmed: false,
            rc_depth: 0,
            privileged: false,
            cancel: cancel.child_token(),
        };
        let mut gate_spec = if matches!(phase, McpHookPhase::PostCall | McpHookPhase::OnError) {
            if review.is_none() {
                return Ok(PermissionAskOutcome::Unavailable {
                    reason: "Execution has finished, but this caller cannot retain a result review. Do not rerun source to answer this review.".into(),
                    ask: None,
                });
            }
            let captured = match payload {
                PhasePayload::Result(result, _) => result_to_hook_json(result),
                PhasePayload::Error(error, _) => error_to_hook_json(error),
                PhasePayload::None => unreachable!("a result phase must carry its result"),
            };
            crate::kj::hook_gate::build_result_review_spec(&hook_id.0, phase, description, params, &captured)
        } else {
            crate::kj::hook_gate::build_hook_gate_spec(&hook_id.0, description, params)
        };
        gate_spec.publishes_pair = ctx.publishes_pair && phase == McpHookPhase::PreCall;
        gate_spec.tool_call = ctx.tool_call;
        let gate_config = crate::kj::gate_policy::load_config(dispatcher.kernel().vfs(), dispatcher.kernel().kernel_db()).await;
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let council = if council && phase == McpHookPhase::PreCall {
            match crate::council::gate::consult(dispatcher.kernel(), &caller, &gate_spec, &gate_config).await {
                Ok(council) => council,
                Err(reason) => return Ok(PermissionAskOutcome::Unavailable { reason, ask: None }),
            }
        } else {
            None
        };
        let outcome = crate::kj::gate::run_gate_recorded(
            dispatcher.kernel(),
            &caller,
            gate_spec,
            dispatcher.kernel().ledger_flows(),
            &gate_config,
            council,
            &|conn, request| match review {
                Some(review) => review.record_ask(conn, request),
                None => Ok(()),
            },
        )
        .await;
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        if outcome.verdict == crate::kj::gate::GateVerdict::Pending
            && let Some(review) = review
        {
            let Some(ask) = outcome.ask else {
                return Ok(PermissionAskOutcome::Unavailable { reason: "result review has no ask".into(), ask: None });
            };
            return match review.wait_for_review(&ask).await {
                Ok(()) if cancel.is_cancelled() => Err(McpError::Cancelled),
                Ok(()) => Ok(PermissionAskOutcome::Proceed { judged: Vec::new() }),
                Err(error) => match error.as_refusal() {
                    Some(refusal) => Ok(PermissionAskOutcome::Denied { reason: error.to_string(), ask: refusal.ask }),
                    None if matches!(&error, McpError::Cancelled) || cancel.is_cancelled() => Err(McpError::Cancelled),
                    None => Ok(PermissionAskOutcome::Unavailable { reason: error.to_string(), ask: Some(ask) }),
                },
            };
        }
        Ok(match outcome.verdict {
            crate::kj::gate::GateVerdict::Allowed => {
                tracing::debug!(
                    target: "kaijutsu::hooks",
                    hook_id = %hook_id,
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = %ctx.context_id,
                    ask = %outcome.ask_description(),
                    "permission ask allowed",
                );
                PermissionAskOutcome::Proceed { judged: outcome.judged.clone() }
            }
            crate::kj::gate::GateVerdict::Denied => {
                tracing::debug!(
                    target: "kaijutsu::hooks",
                    hook_id = %hook_id,
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = %ctx.context_id,
                    ask = %outcome.ask_description(),
                    "permission ask denied",
                );
                PermissionAskOutcome::Denied {
                    reason: format!(
                        "permission ask: denied [{}]: {}",
                        outcome.ask_description(),
                        outcome.reason
                    ),
                    ask: outcome.ask.clone(),
                }
            }
            crate::kj::gate::GateVerdict::Unavailable => {
                tracing::warn!(
                    target: "kaijutsu::hooks",
                    hook_id = %hook_id,
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = %ctx.context_id,
                    ask = %outcome.ask_description(),
                    reason = %outcome.reason,
                    "permission ask gate unavailable; refusing (fail-closed)",
                );
                // Same layering as Pending below: `McpError::gate_unavailable`
                // already says the control was broken and names the hook.
                PermissionAskOutcome::Unavailable {
                    reason: outcome.ask_summary(),
                    ask: outcome.ask.clone(),
                }
            }
            crate::kj::gate::GateVerdict::Pending => {
                tracing::debug!(
                    target: "kaijutsu::hooks",
                    hook_id = %hook_id,
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = %ctx.context_id,
                    ask = %outcome.ask_description(),
                    "permission ask recorded; waiting for its reviewer (nothing ran)",
                );
                // Each layer adds what the one outside it does not have.
                // `McpError::gate_pending` already says a human is being
                // waited on and names the hook; this layer's new information
                // is WHICH ask, and the reason carries what to do about it.
                PermissionAskOutcome::Pending {
                    reason: outcome.ask_summary(),
                    ask: outcome.ask.clone(),
                }
            }
        })
    }

    /// Run a `HookBody::Kaish` source and classify its explicit verdict.
    /// Exit zero continues. A nonzero exit denies unless the shell reports
    /// an infrastructure fault that requires gate escalation. Owner
    /// cancellation remains a distinct [`McpError::Cancelled`] result.
    ///
    /// The script always sees: `KJ_HOOK_PHASE`, `KJ_HOOK_INSTANCE`,
    /// `KJ_HOOK_TOOL`, `KJ_PRINCIPAL`, `KJ_CONTEXT`, `KJ_TOOL_ARGS`
    /// (JSON of the call params). Phase-specific overlays: `KJ_TOOL_RESULT`
    /// (PostCall — JSON of the produced result, real or short-circuited
    /// synthetic) and `KJ_TOOL_ERROR` (OnError — JSON of the failure that
    /// triggered the phase). OnNotification carries its payload in
    /// `KJ_TOOL_ARGS` already; no extra var is added.
    async fn run_kaish_hook(
        &self,
        phase: McpHookPhase,
        body: &str,
        params: &super::types::KernelCallParams,
        ctx: &CallContext,
        payload: &PhasePayload<'_>,
        cancel: &CancellationToken,
        // The gate config PreCall's own fast path already loaded for this
        // call, when it ran (`evaluate_phase_body`, `phase == PreCall`
        // on `shell`/`shell_write`) — reused below instead of a second
        // `load_config` for `KJ_TOOL_PLAN`'s tier stamping. `None` when this hook call did not go through that
        // path (a different tool, a different phase, or an unparseable
        // program): this function loads it itself, once.
        preloaded_gate_config: Option<&crate::kj::gate_policy::GateConfig>,
    ) -> McpResult<KaishHookOutcome> {
        use std::collections::HashMap;

        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        // A hook body runs in a single-use context shell — a snapshot of the
        // calling context's durable state (env + cwd), with `kj` wired. This is
        // the same materialization path rc and the interactive shell use, so a
        // hook sees the context's current state and cannot accumulate junk.
        // Requires the dispatcher to be wired (no silent fallback): a hook that
        // can't reach the context shell fails loudly rather than running blind.
        let dispatcher = match self
            .kj_dispatcher
            .read()
            .await
            .as_ref()
            .and_then(|w| w.upgrade())
        {
            Some(d) => d,
            None => {
                // Missing execution infrastructure cannot become a hook
                // verdict. Escalation reaches the gate, which reports the
                // unavailable control instead of attributing a denial.
                return Ok(KaishHookOutcome::Escalate(
                    "kaish hook requires Broker::set_kj_dispatcher; not wired".to_string(),
                ));
            }
        };
        let prepare = EmbeddedKaish::for_context(
            &dispatcher,
            "hook",
            ShellIdentity {
                requester: ctx.principal_id, performer: ctx.actor_id, reviewer: ctx.reviewer_id,
                context: ctx.context_id, session: ctx.session_id,
            },
            ShellPolicy::Internal, ShellCwd::Context,
            None,
            Arc::new(crate::runtime::synthesis::NoopBlockSource),
        );
        let prepared = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
            result = prepare => result,
        };
        let kaish = match prepared {
            Ok(k) => k,
            Err(e) => {
                if cancel.is_cancelled() {
                    return Err(McpError::Cancelled);
                }
                return match e.downcast::<crate::runtime::context_shell::RemovedContextCwd>() {
                    Ok(removed) => Err(removed.into()),
                    Err(e) => Ok(KaishHookOutcome::Escalate(format!("kaish hook init failed: {e}"))),
                };
            }
        };
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let phase_str = match phase {
            McpHookPhase::PreCall => "pre_call",
            McpHookPhase::PostCall => "post_call",
            McpHookPhase::OnError => "on_error",
            McpHookPhase::OnNotification => "on_notification",
            McpHookPhase::ListTools => "list_tools",
        };

        let args_json = serde_json::to_string(&params.arguments)
            .unwrap_or_else(|_| "{}".to_string());

        let mut vars: HashMap<String, kaish_kernel::ast::Value> = HashMap::new();
        vars.insert(
            "KJ_HOOK_PHASE".into(),
            kaish_kernel::ast::Value::String(phase_str.to_string()),
        );
        vars.insert(
            "KJ_HOOK_INSTANCE".into(),
            kaish_kernel::ast::Value::String(params.instance.0.clone()),
        );
        vars.insert(
            "KJ_HOOK_TOOL".into(),
            kaish_kernel::ast::Value::String(params.tool.clone()),
        );
        vars.insert(
            "KJ_PRINCIPAL".into(),
            kaish_kernel::ast::Value::String(ctx.principal_id.to_hex()),
        );
        vars.insert(
            "KJ_CONTEXT".into(),
            kaish_kernel::ast::Value::String(ctx.context_id.to_hex()),
        );
        vars.insert(
            "KJ_TOOL_ARGS".into(),
            kaish_kernel::ast::Value::String(args_json),
        );

        // The gate config for `KJ_TOOL_PLAN`'s `tier` field further down,
        // preferring what PreCall's own fast path already loaded for this
        // call (see `preloaded_gate_config`'s doc comment).
        let gate_config_load: crate::kj::gate_policy::GateConfigLoad = match preloaded_gate_config {
            Some(config) => Ok(config.clone()),
            None => crate::kj::gate_policy::load_config(dispatcher.kernel().vfs(), dispatcher.kernel().kernel_db()).await,
        };

        match payload {
            PhasePayload::None => {}
            PhasePayload::Result(r, _) => {
                vars.insert(
                    "KJ_TOOL_RESULT".into(),
                    kaish_kernel::ast::Value::String(result_to_hook_json(r)),
                );
            }
            PhasePayload::Error(e, _) => {
                vars.insert(
                    "KJ_TOOL_ERROR".into(),
                    kaish_kernel::ast::Value::String(error_to_hook_json(e)),
                );
            }
        }

        // `KJ_TOOL_PLAN` (docs/gate-policy-tuning.md): when
        // the hooked tool is the shell, hand the body kaish's own plan
        // projection of the `command` argument — `{"statements":[{"index",
        // "plan":{"rendered","statement_kind","commands":[{"name","args",
        // ...,"kj_readonly"},...]}}],"env":[{"name","value"},...]}`.
        // `commands[]` descends into control-structure and `$(...)` bodies
        // and `--confirm=<key>` literals are redacted, so a classifier
        // scores what was asked for without the body re-deriving clause
        // structure. This is the stable surface; the AST types are not.
        // Read entries by array position, never by `index`. On a parse
        // failure the var is absent and `KJ_TOOL_PLAN_ERROR` carries the
        // diagnostics.
        //
        // `kj_readonly` (docs/gate-policy-tuning.md): a
        // bool on every command object, `true` only when
        // `kj::readonly::is_read_only_kj` resolves that exact command to a
        // verb whose own declared effect (`kj/effect.rs`) is `Read`. A hook
        // body can check this once instead of re-deriving verb/subcommand
        // structure itself. Additive — every field above already existed
        // and is unchanged.
        //
        // `clause` (docs/gate-policy-tuning.md): the text
        // a classifier scores for that command, from
        // `kj::plan_clauses::command_clause_texts` — the one place the cut
        // between statement and command is decided. A statement whose arguments are
        // not all plain is not cut, and every command in it carries the
        // whole statement's rendering, because that is the string the
        // classifier will see for it. Additive.
        //
        // `interpreter` (docs/kaish-integration.md, "Wrapped python"): on a command
        // that names a python interpreter; says where its program comes
        // from (`runtime::python_tool::interpreter_source`). Additive.
        //
        // `env` captures the effective initial variables through the same
        // ContextShellInputs as shell construction and approval creation.
        // Phases snapshot independently; a later ask can observe changed state.
        // A missing variable is null. Read faults stop this hook before execution.
        if matches!(params.tool.as_str(), "shell" | "shell_readonly") {
            if let Some(command) = params.arguments.get("command").and_then(|v| v.as_str()) {
                match kaish_kernel::ast::plan::plan_program(command) {
                    Ok(statements) => {
                        // `tier` (docs/gate-policy-tuning.md):
                        // the gate policy's per-command verdict word —
                        // `allow`, `ask`, `deny` or `score` — from
                        // `kj::gate_policy::command_verdict`, the same
                        // evaluator PreCall consulted for this call. A file
                        // PreCall already refused on never reaches a hook;
                        // one that fails between the two stamps `score`
                        // everywhere and says so. Reuses `gate_config_load`,
                        // computed above — never a second read of the same
                        // file.
                        let gate_config = match &gate_config_load {
                            Ok(config) => config.clone(),
                            Err(e) => {
                                tracing::error!(
                                    target: "kaijutsu::hooks",
                                    error = %e,
                                    "gate.toml unusable while building KJ_TOOL_PLAN; every \
                                     command is stamped tier=score",
                                );
                                crate::kj::gate_policy::GateConfig::default()
                            }
                        };
                        // A performer that does not read stamps from
                        // `[global]` alone, like the file that does not
                        // load above: PreCall refused on it already.
                        let performer = {
                            let db = dispatcher.kernel_db().lock();
                            crate::kj::gate_policy::performer_of(&db, Some(ctx.context_id)).unwrap_or_else(|e| {
                                tracing::error!(target: "kaijutsu::hooks", error = %e, "KJ_TOOL_PLAN tiers read [global] alone");
                                None
                            })
                        };
                        let layers = crate::kj::gate_policy::Layers {
                            config: &gate_config,
                            performer: performer.as_ref(),
                        };
                        let mut plan_value = serde_json::json!({
                            "statements": statements,
                        });
                        // Mechanical walk: the classification decision lives
                        // entirely in `kj::readonly::is_read_only_kj`, keyed
                        // off the typed `PlannedCommand`s already in hand —
                        // this loop only mirrors the result onto the JSON
                        // twin at the same position.
                        if let Some(stmt_json) = plan_value
                            .get_mut("statements")
                            .and_then(|v| v.as_array_mut())
                        {
                            for (stmt, stmt_json) in statements.iter().zip(stmt_json.iter_mut()) {
                                let Some(cmd_json) = stmt_json
                                    .get_mut("plan")
                                    .and_then(|p| p.get_mut("commands"))
                                    .and_then(|c| c.as_array_mut())
                                else {
                                    continue;
                                };
                                let clauses = crate::kj::plan_clauses::command_clause_texts(stmt);
                                for ((cmd, cmd_json), clause) in stmt
                                    .plan
                                    .commands
                                    .iter()
                                    .zip(cmd_json.iter_mut())
                                    .zip(clauses)
                                {
                                    if let Some(obj) = cmd_json.as_object_mut() {
                                        obj.insert(
                                            "kj_readonly".to_string(),
                                            serde_json::Value::Bool(
                                                crate::kj::readonly::is_read_only_kj(cmd),
                                            ),
                                        );
                                        obj.insert(
                                            "clause".to_string(),
                                            serde_json::Value::String(clause),
                                        );
                                        if let Some(source) = crate::runtime::python_tool::interpreter_source(cmd) {
                                            obj.insert("interpreter".to_string(), source);
                                        }
                                        obj.insert(
                                            "tier".to_string(),
                                            serde_json::Value::String(
                                                crate::kj::gate_policy::command_verdict(cmd, layers)
                                                    .tier()
                                                    .to_string(),
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        let env_entries = match crate::kj::env_snapshot::free_variable_values(
                            dispatcher.kernel(), ctx.context_id, params.tool == "shell", &statements,
                        ).await {
                            Ok(entries) => entries,
                            Err(error) => return Ok(KaishHookOutcome::Escalate(format!(
                                "could not capture shell plan inputs: {error}"))),
                        };
                        if let Some(obj) = plan_value.as_object_mut() {
                            obj.insert(
                                "env".to_string(),
                                serde_json::json!(
                                    env_entries
                                        .iter()
                                        .map(|e| serde_json::json!({
                                            "name": e.name,
                                            "value": e.value,
                                        }))
                                        .collect::<Vec<_>>()
                                ),
                            );
                        }
                        let json = serde_json::to_string(&plan_value)
                            .unwrap_or_else(|_| r#"{"statements":[],"env":[]}"#.to_string());
                        vars.insert(
                            "KJ_TOOL_PLAN".into(),
                            kaish_kernel::ast::Value::String(json),
                        );
                    }
                    Err(errors) => {
                        let msg = errors
                            .iter()
                            .map(|e| e.format(command))
                            .collect::<Vec<_>>()
                            .join("\n");
                        vars.insert(
                            "KJ_TOOL_PLAN_ERROR".into(),
                            kaish_kernel::ast::Value::String(msg),
                        );
                    }
                }
            }
        }

        let opts = kaish_kernel::ExecuteOptions::new()
            .with_vars(vars)
            .with_timeout(kaish.timeouts().hook_body_timeout)
            .with_cancel_token(cancel.clone());
        let fallback = format!("{}.{}", params.instance, params.tool);
        match kaish.execute_with_options(body, opts).await {
            Ok(_) if cancel.is_cancelled() => Err(McpError::Cancelled),
            Ok(exec) => Ok(classify_kaish_hook_exit(exec.code, &exec.err, &fallback)),
            Err(e) => {
                if cancel.is_cancelled() {
                    return Err(McpError::Cancelled);
                }
                tracing::warn!(
                    target: "kaijutsu::hooks",
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = %ctx.context_id,
                    error = %e,
                    "kaish hook body faulted; escalating to an ask rather than denying — \
                     a runtime fault is not a verdict",
                );
                Ok(KaishHookOutcome::Escalate(format!("kaish hook exec error: {e}")))
            }
        }
    }

    /// Read a `HookBody::KaishPath` body fresh from the VFS. Deliberately
    /// uncached: every call re-reads `path` (`docs/rc-on-disk.md`), so an
    /// edit to the file reaches the running hook with no reinstall. Reached the same way
    /// `run_kaish_hook` reaches its `KjDispatcher`: upgrade the stashed
    /// `Weak`, then `dispatcher.kernel().vfs()`.
    async fn read_kaish_hook_body(&self, path: &str) -> Result<String, String> {
        use crate::vfs::VfsOps as _;
        let dispatcher = self
            .kj_dispatcher()
            .await
            .ok_or_else(|| "no kj dispatcher wired; cannot reach the VFS".to_string())?;
        let bytes = dispatcher
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(path))
            .await
            .map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    }

    // ── Direct kaish exec paths take the hook path ──────────────────────
    //
    // Runtime shell owners call these methods around captured kaish execution
    // because that execution does not enter `Broker::call_tool`. They receive
    // the same PreCall/PostCall/OnError verdict as a `shell_write` tool call,
    // matched as `instance: builtin.shell_write, tool: shell_write,
    // args: {command}`.
    //
    // Deliberately NOT a full reroute through `call_tool`: these RPC paths
    // stream output, register a cancel token, and write directly to context
    // blocks — none of which `call_tool`'s `(KernelCallParams) ->
    // KernelToolResult` shape carries. Evaluating the phases directly and
    // handing the caller a verdict to act on is the smaller, honest
    // integration this shape calls for.

    /// Instance/tool identity used to match a direct kaish exec against the
    /// broker's hook tables — the same identity `builtin.shell_write`'s real
    /// tool call presents, so a hook written against `shell_write` fires on
    /// both paths without change.
    const SHELL_INSTANCE: &'static str = "builtin.shell";
    const SHELL_TOOL: &'static str = "shell";

    pub(crate) fn shell_hook_params(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(Self::SHELL_INSTANCE),
            tool: Self::SHELL_TOOL.to_string(),
            arguments: serde_json::json!({ "command": command }),
        }
    }

    /// The identity the read-only `shell_readonly` tool's own call presents. A
    /// direct exec on a read-only shell asks under it, so an approval resumes
    /// the command read-only.
    pub(crate) fn read_only_shell_hook_params(command: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(super::servers::ShellServer::INSTANCE_READONLY),
            tool: super::servers::ShellServer::TOOL_READONLY.to_string(),
            arguments: serde_json::json!({ "command": command }),
        }
    }

    /// Run `PreCall` against `command` as if it were a `shell_write` tool
    /// call. The caller must honor the verdict before running anything:
    /// `Proceed` runs the command normally, `ShortCircuit` substitutes the
    /// synthetic result and never runs the command, `Denied` refuses the
    /// call outright (a real "no" or a broken control — see
    /// `RefusalKind::Denied` vs `RefusalKind::GateUnavailable`).
    pub async fn shell_pre_call_hooks(
        &self,
        command: &str,
        ctx: &CallContext,
        cancel: &CancellationToken,
    ) -> ShellHookVerdict {
        self.shell_pre_call_hooks_as(Self::shell_hook_params(command), command, ctx, cancel).await
    }

    /// [`Self::shell_pre_call_hooks`] for a read-only shell: `PreCall` runs
    /// as if `command` were a call to the read-only `shell` tool.
    pub async fn read_only_shell_pre_call_hooks(
        &self,
        command: &str,
        ctx: &CallContext,
        cancel: &CancellationToken,
    ) -> ShellHookVerdict {
        self.shell_pre_call_hooks_as(Self::read_only_shell_hook_params(command), command, ctx, cancel).await
    }

    async fn shell_pre_call_hooks_as(
        &self,
        params: KernelCallParams,
        command: &str,
        ctx: &CallContext,
        cancel: &CancellationToken,
    ) -> ShellHookVerdict {
        let mut judged = Vec::new();
        let outcome = match self
            .evaluate_phase(McpHookPhase::PreCall, &params, ctx, PhasePayload::None, cancel)
            .await
        {
            Ok(PhaseOutcome::Continue) => match self.ask_tier_ask(command, &params, ctx, cancel).await {
                Ok(Ok(files)) => {
                    judged = files;
                    Ok(PhaseOutcome::Continue)
                }
                Ok(Err(outcome)) => Ok(outcome),
                Err(e) => Err(e),
            },
            other => other,
        };
        match outcome {
            Ok(PhaseOutcome::Continue) => ShellHookVerdict::Proceed(judged),
            Ok(PhaseOutcome::ShortCircuit { hook_id, result }) => {
                emit_short_circuit_attribution(McpHookPhase::PreCall, &hook_id);
                ShellHookVerdict::ShortCircuit(result)
            }
            Ok(PhaseOutcome::Deny { hook_id, reason, ask }) => {
                emit_deny_attribution(McpHookPhase::PreCall, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
            }
            Ok(PhaseOutcome::GateUnavailable { hook_id, reason, ask }) => {
                emit_gate_unavailable_attribution(McpHookPhase::PreCall, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::gate_unavailable(Some(hook_id), ask, reason))
            }
            Ok(PhaseOutcome::GatePending { hook_id, reason, ask }) => {
                emit_gate_pending_attribution(McpHookPhase::PreCall, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::gate_pending(Some(hook_id), ask, reason))
            }
            Err(e) => ShellHookVerdict::Denied(e),
        }
    }

    /// The gate policy's asking statements in `command`, described for an
    /// ask: ask-tier statements, and uncovered ones unless the actor is a
    /// live root character (`Broker::actor_is_root`). `Ok(None)` when none asks,
    /// the program is allowed or denied (PreCall decided those already), or
    /// the program does not plan: the
    /// executor parses with the same kaish parser, so it runs nothing and
    /// reports the parse error itself. `Err` when the config does not load,
    /// or the actor's sheet does not read, so the call is refused.
    async fn ask_tier(&self, command: &str, ctx: &CallContext) -> Result<Option<AskTier>, String> {
        let Ok(statements) = kaish_kernel::ast::plan::plan_program(command) else {
            return Ok(None);
        };
        let load = self.gate_config_load().await;
        let config = load.as_ref().map_err(|e| e.to_string())?;
        let performer = self.performer_for(ctx).await?;
        let layers = crate::kj::gate_policy::Layers { config, performer: performer.as_ref() };
        let policy = self.program_policy(command, &statements, ctx, layers).await?;
        if policy.verdict() != approval_ledger::types::AskVerdict::Escalate {
            return Ok(None);
        }
        let root = self.actor_is_root(ctx).await?;
        let council = !root && self.council_applies(config, ctx, performer.as_ref()).await?;
        Ok(policy.describe_asks_planned(&statements, !root).map(|description| AskTier { description, council }))
    }

    /// Whether the council or the guardian reads `ctx`'s decisions: the rule
    /// `consult` reads ([`crate::council::gate::judged`]), so a console and a
    /// root console are not under either. With no dispatcher wired there is no
    /// council. `Err` when the pointers do not read.
    async fn council_applies(
        &self,
        config: &crate::kj::gate_policy::GateConfig,
        ctx: &CallContext,
        performer: Option<&crate::kj::gate_policy::GatePerformer>,
    ) -> Result<bool, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else { return Ok(false) };
        let db = dispatcher.kernel_db().lock();
        crate::council::gate::judged(&db, config, ctx.context_id, performer)
    }

    /// Whether `ctx`'s actor is a live root character: a person's hands, so
    /// an uncovered statement runs without an ask. Any other actor, including
    /// a principal with no sheet, takes a model's posture. With no dispatcher
    /// wired there are no sheets, so no actor is a root. `Err` when the sheet
    /// does not read.
    async fn actor_is_root(&self, ctx: &CallContext) -> Result<bool, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else {
            return Ok(false);
        };
        let db = dispatcher.kernel_db().lock();
        match db.get_character(ctx.actor_id) {
            Ok(sheet) => Ok(sheet.is_some_and(|s| s.root && s.retired_at.is_none())),
            Err(e) => Err(format!("gate policy could not read the actor's character sheet: {e} (fail-closed)")),
        }
    }

    /// The gate policy over a planned program at full depth, composed the
    /// way `run_gate` composes it: learned exact rules, family rules, then
    /// the config and builtin tiers. With no dispatcher wired there is no
    /// ledger, and the config and builtin tiers decide alone.
    async fn program_policy(
        &self,
        command: &str,
        statements: &[kaish_kernel::PlannedStatement],
        ctx: &CallContext,
        layers: crate::kj::gate_policy::Layers<'_>,
    ) -> Result<crate::kj::gate_policy::PolicyEvaluation, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else {
            return Ok(crate::kj::gate_policy::evaluate_planned(statements, layers));
        };
        let spec = crate::kj::shell_gate::build_shell_gate_spec_with_stdin(command, None)
            .map_err(|e| e.to_string())?;
        let caller = crate::kj::gate_policy::RuleCaller {
            context_id: Some(ctx.context_id),
            principal_id: ctx.principal_id,
            actor_id: ctx.actor_id,
        };
        let db = dispatcher.kernel_db().lock();
        crate::kj::gate_policy::evaluate(&db, &spec, caller, layers)
            .map_err(|e| format!("gate policy could not read its rules: {e} (fail-closed — a ledger fault, not a decision)"))
    }

    /// Open the ask for an ask-tier statement on the RPC shell paths.
    ///
    /// These paths never reach the shell gate, which asks for the tier on
    /// the `shell_write` tool path, so the ask opens here, once the hooks
    /// have let the call proceed: a hook's deny refuses without asking a
    /// human first. `None` means no ask-tier statement, or a human already
    /// allowed it. A config that stopped loading is gate unavailable. See `docs/gate-policy-tuning.md`,
    /// "Settled while reviewing".
    ///
    /// The council reads the ask first when `gate.toml` enables it for the
    /// caller's performer and the actor is not a live root character,
    /// whose uncovered statements run without an ask here. Its verdict
    /// reaches the gate's own evaluation through `run_permission_ask`; a
    /// council allow leaves an auto-decided row naming the council and the
    /// call proceeds (`docs/council.md`, "Where it plugs in").
    async fn ask_tier_ask(
        &self,
        command: &str,
        params: &KernelCallParams,
        ctx: &CallContext,
        cancel: &CancellationToken,
    ) -> McpResult<Result<Vec<crate::council::programs::JudgedFile>, PhaseOutcome>> {
        let hook_id = HookId(GATE_POLICY_SUBJECT.into());
        let tier = match self.ask_tier(command, ctx).await {
            Ok(Some(tier)) => tier,
            Ok(None) => return Ok(Ok(Vec::new())),
            Err(reason) => return Ok(Err(PhaseOutcome::GateUnavailable { hook_id, reason, ask: None })),
        };
        let spec = AskSpec { description: Some(tier.description) };
        Ok(match self
            .run_permission_ask(
                &hook_id, &spec, params, ctx, McpHookPhase::PreCall, &PhasePayload::None, None, tier.council, cancel,
            )
            .await?
        {
            PermissionAskOutcome::Proceed { judged } => Ok(judged),
            PermissionAskOutcome::Denied { reason, ask } => Err(PhaseOutcome::Deny { hook_id, reason, ask }),
            PermissionAskOutcome::Unavailable { reason, ask } => {
                Err(PhaseOutcome::GateUnavailable { hook_id, reason, ask })
            }
            PermissionAskOutcome::Pending { reason, ask } => {
                Err(PhaseOutcome::GatePending { hook_id, reason, ask })
            }
        })
    }

    /// Apply PostCall to captured execution using its original tool invocation.
    /// The execution owner retains the result while review waits.
    pub async fn result_post_call_hooks(
        &self,
        params: &KernelCallParams,
        ctx: &CallContext,
        result: &KernelToolResult,
        review: Option<&dyn ResultReview>,
        cancel: &CancellationToken,
    ) -> ShellHookVerdict {
        match self
            .evaluate_phase(
                McpHookPhase::PostCall,
                params,
                ctx,
                PhasePayload::Result(result, review),
                cancel,
            )
            .await
        {
            Ok(PhaseOutcome::Continue) => ShellHookVerdict::Proceed(Vec::new()),
            Ok(PhaseOutcome::ShortCircuit { hook_id, result }) => {
                emit_short_circuit_attribution(McpHookPhase::PostCall, &hook_id);
                ShellHookVerdict::ShortCircuit(result)
            }
            Ok(PhaseOutcome::Deny { hook_id, reason, ask }) => {
                emit_deny_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
            }
            Ok(PhaseOutcome::GateUnavailable { hook_id, reason, ask }) => {
                emit_gate_unavailable_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::gate_unavailable(Some(hook_id), ask, reason))
            }
            Ok(PhaseOutcome::GatePending { hook_id, reason, ask }) => {
                emit_gate_pending_attribution(McpHookPhase::PostCall, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::gate_pending(Some(hook_id), ask, reason))
            }
            Err(e) => ShellHookVerdict::Denied(e),
        }
    }

    /// Apply OnError to captured execution failure using its original invocation.
    /// Approval resumes the hook snapshot without executing source again.
    pub async fn result_error_hooks(
        &self,
        params: &KernelCallParams,
        ctx: &CallContext,
        err: &McpError,
        review: Option<&dyn ResultReview>,
        cancel: &CancellationToken,
    ) -> ShellHookVerdict {
        match self
            .evaluate_phase(
                McpHookPhase::OnError, params, ctx, PhasePayload::Error(err, review), cancel,
            )
            .await
        {
            Ok(PhaseOutcome::Continue) => ShellHookVerdict::Proceed(Vec::new()),
            Ok(PhaseOutcome::ShortCircuit { hook_id, result }) => {
                emit_short_circuit_attribution(McpHookPhase::OnError, &hook_id);
                ShellHookVerdict::ShortCircuit(result)
            }
            Ok(PhaseOutcome::Deny { hook_id, reason, ask }) => {
                emit_deny_attribution(McpHookPhase::OnError, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
            }
            Ok(PhaseOutcome::GateUnavailable { hook_id, reason, ask }) => {
                emit_gate_unavailable_attribution(McpHookPhase::OnError, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::gate_unavailable(Some(hook_id), ask, reason))
            }
            Ok(PhaseOutcome::GatePending { hook_id, reason, ask }) => {
                emit_gate_pending_attribution(McpHookPhase::OnError, &hook_id, &reason);
                ShellHookVerdict::Denied(McpError::gate_pending(Some(hook_id), ask, reason))
            }
            Err(e) => ShellHookVerdict::Denied(e),
        }
    }

    // ── Resource dispatch ─────────────────────────────────

    /// Resolve a live instance by id, returning `InstanceNotFound` otherwise.
    async fn resolve_instance(
        &self,
        instance: &InstanceId,
    ) -> McpResult<Arc<dyn McpServerLike>> {
        self.instances
            .read()
            .await
            .get(instance)
            .cloned()
            .ok_or_else(|| McpError::InstanceNotFound(instance.clone()))
    }

    /// List resources advertised by `instance`.
    pub async fn list_resources(
        &self,
        instance: &InstanceId,
        ctx: &CallContext,
    ) -> McpResult<KernelResourceList> {
        let server = self.resolve_instance(instance).await?;
        server.list_resources(ctx).await
    }

    /// Read a single resource by URI and emit a root `BlockKind::Resource`
    /// block into the calling context (exit #1). Records the new block id in
    /// `resource_parents` so a future `ResourceUpdated` flush can emit child
    /// blocks parented to this one (D-43).
    pub async fn read_resource(
        &self,
        instance: &InstanceId,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<KernelReadResource> {
        let server = self.resolve_instance(instance).await?;
        let result = server.read_resource(uri, ctx).await?;

        // Emit a root Resource block for the read. Only the first content
        // chunk drives the block payload; additional chunks are rare (rmcp's
        // `ReadResourceResult.contents` is Vec-shaped). If a server returns
        // zero chunks, synthesize an empty text body so the block still
        // surfaces.
        if let Some(docs) = self.documents.read().await.clone() {
            let payload = resource_payload_from_contents(
                instance,
                uri,
                result.contents.first(),
                None,
            );
            let summary = payload.summary_line();
            match docs.insert_resource_block_as(
                ctx.context_id,
                None,
                &payload,
                summary,
                Some(kaijutsu_types::PrincipalId::system()),
            ) {
                Ok(block_id) => {
                    self.resource_parents.lock().await.insert(
                        (ctx.context_id, instance.clone(), uri.to_string()),
                        block_id,
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        context_id = %ctx.context_id,
                        instance = %instance,
                        uri = %uri,
                        error = ?e,
                        "failed to emit root resource block",
                    );
                }
            }
        }
        Ok(result)
    }

    /// Subscribe this context to `uri` updates on `instance`. Idempotent at
    /// the caller layer: the HashSet dedupes repeated calls, but the
    /// underlying server call runs on every invocation (servers that track
    /// their own idempotency will no-op).
    ///
    /// If no root Resource block exists for `(context_id, instance, uri)`
    /// yet (i.e. the caller did not first call `read_resource`), we do a
    /// read here so `handle_resource_flush` has a parent to thread child
    /// blocks under. Without this, subscribe-before-read was a silent trap:
    /// `self.subscriptions` would have the entry, but `resource_parents`
    /// would not, and every update would be filtered out in
    /// `handle_resource_flush`.
    pub async fn subscribe(
        &self,
        instance: &InstanceId,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<()> {
        let server = self.resolve_instance(instance).await?;

        let has_parent = {
            self.resource_parents.lock().await.contains_key(&(
                ctx.context_id,
                instance.clone(),
                uri.to_string(),
            ))
        };
        if !has_parent {
            self.read_resource(instance, uri, ctx).await?;
        }

        server.subscribe(uri, ctx).await?;
        self.subscriptions
            .lock()
            .await
            .entry(ctx.context_id)
            .or_default()
            .insert((instance.clone(), uri.to_string()));
        Ok(())
    }

    /// Tear down a previously-created subscription. Idempotent: a second
    /// call with the same (instance, uri) is a no-op on the broker's table
    /// and delegates to the server (which may also no-op).
    pub async fn unsubscribe(
        &self,
        instance: &InstanceId,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<()> {
        let server = self.resolve_instance(instance).await?;
        let result = server.unsubscribe(uri, ctx).await;
        // The context no longer wants updates whether or not the server
        // could be told: a down server must not keep the row and the parent
        // block alive.
        if let Some(set) = self.subscriptions.lock().await.get_mut(&ctx.context_id) {
            set.remove(&(instance.clone(), uri.to_string()));
        }
        self.resource_parents
            .lock()
            .await
            .remove(&(ctx.context_id, instance.clone(), uri.to_string()));
        if let Err(e) = &result {
            tracing::warn!(
                context_id = %ctx.context_id,
                instance = %instance,
                uri = %uri,
                error = ?e,
                "server unsubscribe failed; the subscription is removed from the broker anyway",
            );
        }
        result
    }

    /// Access the live hook tables.
    pub fn hooks(&self) -> &RwLock<HookTables> {
        &self.hooks
    }

    /// Run notification hook evaluation and its block insertion as one
    /// kernel-owned task. Pumps and flush timers are transport producers; a
    /// dropped producer must not abandon accepted hook work or its emission.
    async fn emit_notification_block(
        self: &Arc<Self>,
        params: KernelCallParams,
        ctx: CallContext,
        instance: InstanceId,
        docs: SharedBlockStore,
        block: NotificationBlock,
    ) {
        let matching_hooks = {
            let hooks = self.hooks.read().await;
            hooks.on_notification.entries.iter()
                .filter(|entry| hook_matches(entry, &params, &ctx))
                .count()
        };
        let Some(dispatcher) = self.kj_dispatcher().await else {
            if matching_hooks == 0 {
                Self::insert_notification_block(&ctx, &instance, &docs, block);
                return;
            }
            tracing::error!(
                context_id = %ctx.context_id,
                instance = %instance,
                matching_hooks,
                "notification hooks have no kernel runtime owner; suppressing emission",
            );
            return;
        };
        let kernel = dispatcher.kernel().clone();
        let broker = self.clone();
        let depth = current_hook_depth();
        let context_id = ctx.context_id;
        let log_instance = instance.clone();
        let (settled, complete) = tokio::sync::oneshot::channel();
        let accepted = kernel.spawn_runtime_task(move |stop| async move {
            inherit_hook_depth(depth, broker.emit_notification_block_inner(
                &params, &ctx, &instance, &docs, block, &stop,
            )).await;
            let _ = settled.send(());
        });
        if let Err(reason) = accepted {
            tracing::warn!(
                context_id = %context_id,
                instance = %log_instance,
                %reason,
                "notification emission was not accepted by the kernel runtime",
            );
            return;
        }
        let _ = complete.await;
    }

    async fn emit_notification_block_inner(
        &self,
        params: &KernelCallParams,
        ctx: &CallContext,
        instance: &InstanceId,
        docs: &SharedBlockStore,
        block: NotificationBlock,
        cancel: &CancellationToken,
    ) {
        match self.evaluate_phase(
            McpHookPhase::OnNotification, params, ctx, PhasePayload::None, cancel,
        ).await {
            Ok(PhaseOutcome::Continue) => {}
            Ok(PhaseOutcome::ShortCircuit { hook_id, .. }) => {
                emit_short_circuit_attribution(McpHookPhase::OnNotification, &hook_id);
                return;
            }
            Ok(PhaseOutcome::Deny { hook_id, reason, ask: _ }) => {
                emit_deny_attribution(McpHookPhase::OnNotification, &hook_id, &reason);
                return;
            }
            Ok(PhaseOutcome::GateUnavailable { hook_id, reason, ask: _ }) => {
                emit_gate_unavailable_attribution(McpHookPhase::OnNotification, &hook_id, &reason);
                return;
            }
            Ok(PhaseOutcome::GatePending { hook_id, reason, ask: _ }) => {
                emit_gate_pending_attribution(McpHookPhase::OnNotification, &hook_id, &reason);
                return;
            }
            Err(McpError::Cancelled) => return,
            Err(error) => {
                tracing::warn!(
                    context_id = %ctx.context_id,
                    instance = %instance,
                    ?error,
                    "on_notification evaluation failed; emitting anyway",
                );
            }
        }
        Self::insert_notification_block(ctx, instance, docs, block);
    }

    fn insert_notification_block(
        ctx: &CallContext,
        instance: &InstanceId,
        docs: &SharedBlockStore,
        block: NotificationBlock,
    ) {
        let result = match block {
            NotificationBlock::Notification { parent, payload, summary } => docs
                .insert_notification_block_as(
                    ctx.context_id,
                    parent.as_ref(),
                    &payload,
                    summary,
                    Some(kaijutsu_types::PrincipalId::system()),
                ),
            NotificationBlock::Resource { parent, payload, summary } => docs
                .insert_resource_block_as(
                    ctx.context_id,
                    Some(&parent),
                    &payload,
                    summary,
                    Some(kaijutsu_types::PrincipalId::system()),
                ),
        };
        if let Err(error) = result {
            tracing::warn!(
                context_id = %ctx.context_id,
                instance = %instance,
                ?error,
                "failed to emit notification block",
            );
        }
    }

    /// Emit a notification block into every bound context that allows this
    /// instance. Walks bindings (no reverse index; the table stays small).
    /// No-op when `documents` is unset (broker constructed without bootstrap).
    /// Emit one block per non-empty part of `delta` into the bound contexts.
    /// A changed tool's block carries its new definition in full.
    async fn emit_tool_delta(self: &Arc<Self>, id: &InstanceId, delta: ToolDelta) {
        use kaijutsu_types::NotificationKind as Kind;
        let batches = [
            (Kind::ToolAdded, delta.added, None),
            (Kind::ToolRemoved, delta.removed, None),
            (
                Kind::ToolChanged,
                delta.changed.iter().map(|t| t.name.clone()).collect(),
                (!delta.changed.is_empty()).then(|| {
                    let defs: Vec<serde_json::Value> = delta
                        .changed
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "name": t.name,
                                "description": t.description,
                                "input_schema": t.input_schema,
                            })
                        })
                        .collect();
                    serde_json::to_string_pretty(&defs).unwrap_or_default()
                }),
            ),
        ];
        for (kind, tools, detail) in batches {
            if tools.is_empty() {
                continue;
            }
            let count = tools.len();
            let payload = NotificationPayload {
                instance: id.as_str().to_string(),
                kind,
                level: None,
                tools,
                count: Some(count),
                detail,
            };
            self.emit_for_bindings(id, payload).await;
        }
    }

    /// Tell bound contexts the instance restarted and whether its tools
    /// differ, ahead of the per-tool delta blocks.
    async fn emit_restart_notice(
        self: &Arc<Self>,
        id: &InstanceId,
        delta: &ToolDelta,
        tool_count: usize,
    ) {
        let detail = if delta.is_empty() {
            format!("restarted; tools unchanged ({tool_count} tools)")
        } else {
            format!(
                "restarted; tools changed: {} added, {} removed, {} changed",
                delta.added.len(),
                delta.removed.len(),
                delta.changed.len(),
            )
        };
        let payload = NotificationPayload {
            instance: id.as_str().to_string(),
            kind: kaijutsu_types::NotificationKind::Log,
            level: Some(kaijutsu_types::LogLevel::Info),
            tools: Vec::new(),
            count: None,
            detail: Some(detail),
        };
        self.emit_for_bindings(id, payload).await;
    }

    async fn emit_for_bindings(
        self: &Arc<Self>,
        instance: &InstanceId,
        payload: NotificationPayload,
    ) {
        let docs = match self.documents.read().await.clone() {
            Some(d) => d,
            None => return,
        };
        let contexts: Vec<ContextId> = {
            let guard = self.bindings.read().await;
            guard
                .iter()
                .filter(|(_, b)| b.is_allowed(instance))
                .map(|(id, _)| *id)
                .collect()
        };
        if contexts.is_empty() {
            return;
        }
        let summary = payload.summary_line();
        let synth_params = build_notification_synth(instance, &payload);
        for ctx in contexts {
            self.emit_into_context(ctx, instance, &payload, &summary, &synth_params, &docs)
                .await;
        }
    }

    /// Emit a notification block into a single specific context, regardless
    /// of whether that context's binding currently allows the instance.
    /// Used for binding-mutation diff emissions where the mutation
    /// itself is the trigger, not ongoing binding membership. Still runs
    /// `OnNotification` hooks for consistency with `emit_for_bindings`.
    /// True once the context holds a model block. Without a block store
    /// (bare broker tests) every context counts as having run.
    async fn model_has_run(&self, context_id: ContextId) -> bool {
        let Some(docs) = self.documents.read().await.clone() else { return true };
        docs.block_snapshots(context_id)
            .map(|blocks| blocks.iter().any(|b| b.role == kaijutsu_types::Role::Model))
            .unwrap_or(true)
    }

    async fn emit_for_context(
        self: &Arc<Self>,
        context_id: ContextId,
        instance: &InstanceId,
        payload: NotificationPayload,
    ) {
        let docs = match self.documents.read().await.clone() {
            Some(d) => d,
            None => return,
        };
        let summary = payload.summary_line();
        let synth_params = build_notification_synth(instance, &payload);
        self.emit_into_context(context_id, instance, &payload, &summary, &synth_params, &docs)
        .await;
    }

    /// Shared per-context emission body used by both `emit_for_bindings` and
    /// `emit_for_context`. Evaluates `OnNotification` hooks then writes the
    /// block. Silent on hook errors (emits anyway)
    /// so transient hook failures don't swallow notifications.
    async fn emit_into_context(
        self: &Arc<Self>,
        ctx: ContextId,
        instance: &InstanceId,
        payload: &NotificationPayload,
        summary: &str,
        synth_params: &KernelCallParams,
        docs: &SharedBlockStore,
    ) {
        self.emit_notification_block(
            synth_params.clone(),
            CallContext::system_for_context(ctx),
            instance.clone(),
            docs.clone(),
            NotificationBlock::Notification {
                parent: None,
                payload: payload.clone(),
                summary: summary.to_string(),
            },
        ).await;
    }

    /// Schedule a `flush` timer for `(instance, kind, uri)` if none is
    /// pending. When the timer elapses, it calls `coalescer.flush()` and
    /// emits a single Coalesced summary notification block per bound context.
    /// `uri` is `Some(...)` for `NotifKind::ResourceUpdated` (D-40); `None`
    /// for Log / PromptsChanged.
    async fn schedule_flush(
        self: &Arc<Self>,
        instance: InstanceId,
        kind: NotifKind,
        uri: Option<String>,
    ) {
        let key = (instance.clone(), kind, uri.clone());
        let mut timers = self.flush_timers.lock().await;
        if timers.contains_key(&key) {
            return;
        }
        let window = self.coalescer.policy().window;
        let broker = Arc::clone(self);
        let instance_for_task = instance.clone();
        let uri_for_task = uri.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(window).await;
            if let Some(count) = broker.coalescer.flush(
                &instance_for_task,
                kind,
                uri_for_task.as_deref(),
            ) {
                let payload = NotificationPayload {
                    instance: instance_for_task.as_str().to_string(),
                    kind: kaijutsu_types::NotificationKind::Coalesced,
                    level: None,
                    tools: Vec::new(),
                    count: Some(count),
                    detail: Some(notif_kind_label(kind).to_string()),
                };
                broker.emit_for_bindings(&instance_for_task, payload).await;
            }
            broker
                .flush_timers
                .lock()
                .await
                .remove(&(instance_for_task, kind, uri_for_task));
        });
        timers.insert(key, handle);
    }

    /// Schedule a window-flush timer for `ResourceUpdated` on `(instance, uri)`
    /// (D-43). When the window elapses, the broker re-reads the
    /// URI once and emits a child `BlockKind::Resource` block per subscribed
    /// context. `Broker::coalescer::flush` is called for bookkeeping (clears
    /// the window); the coalesced count is unused because the re-read result
    /// itself stands in for the "N updates happened" signal.
    async fn schedule_resource_flush(
        self: &Arc<Self>,
        instance: InstanceId,
        uri: String,
    ) {
        let key = (
            instance.clone(),
            NotifKind::ResourceUpdated,
            Some(uri.clone()),
        );
        let mut timers = self.flush_timers.lock().await;
        if timers.contains_key(&key) {
            return;
        }
        let window = self.coalescer.policy().window;
        let broker = Arc::clone(self);
        let instance_for_task = instance.clone();
        let uri_for_task = uri.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(window).await;
            // Clear the coalescer window; the return value (count) is only
            // interesting for telemetry — the re-read itself is what we emit.
            let _ = broker.coalescer.flush(
                &instance_for_task,
                NotifKind::ResourceUpdated,
                Some(uri_for_task.as_str()),
            );
            handle_resource_flush(&broker, &instance_for_task, &uri_for_task).await;
            broker.flush_timers.lock().await.remove(&(
                instance_for_task,
                NotifKind::ResourceUpdated,
                Some(uri_for_task),
            ));
        });
        timers.insert(key, handle);
    }
}

/// Phase-evaluation result (§4.3).
#[derive(Debug)]
enum PhaseOutcome {
    /// No terminal match; proceed to the next stage.
    Continue,
    /// A `ShortCircuit` or `Invoke` body produced a synthesized result that
    /// replaces the would-be server call (or converts an error into success
    /// in `OnError`).
    ShortCircuit {
        hook_id: HookId,
        result: KernelToolResult,
    },
    /// A `Deny` hook matched, or an `Ask` hook's subscriber answered "no".
    /// `reason` reaches the model on the refusal: a verdict delivered
    /// without one reads exactly like a broken control, and there is no
    /// adversary inside the trust boundary to withhold it from. `ask` is the durable ask this deny
    /// came from, and `None` for a hook body that denied outright with no
    /// gate involved.
    Deny {
        hook_id: HookId,
        reason: String,
        ask: Option<AskRef>,
    },
    /// An `Ask` hook fired but never reached a verdict — no subscriber
    /// attached, or nobody answered in time. Distinct from `Deny` so the
    /// LLM-visible error is built by `McpError::gate_unavailable`, not
    /// `McpError::denied_by_hook` — gate unavailable and denied stay
    /// distinguishable to a model (`docs/gate-resume.md`).
    /// `reason` reaches the model, same as `Deny`; `ask` is the durable
    /// row, when the gate got far enough to record one.
    GateUnavailable {
        hook_id: HookId,
        reason: String,
        ask: Option<AskRef>,
    },
    /// An `Ask` hook fired, its ask committed, and nobody has answered yet.
    /// Nothing ran and nothing waited — the gate does not block. Distinct
    /// from both neighbours because the three answer different questions:
    /// somebody said no, the control is broken, the question is open.
    /// LLM-visible via `McpError::gate_pending`, carrying `reason` and the
    /// `ask` naming the durable row its reviewer answers.
    GatePending {
        hook_id: HookId,
        reason: String,
        ask: Option<AskRef>,
    },
}

/// Own a result-review wait without yielding its command for re-execution.
#[async_trait::async_trait]
pub trait ResultReview: Send + Sync {
    /// Record captured execution using the ask transaction, without taking a database lock.
    fn record_ask(&self, conn: &rusqlite::Connection, request: &str) -> crate::kernel_db::KernelDbResult<()>;

    async fn wait_for_review(&self, ask: &kaijutsu_types::AskRef) -> McpResult<()>;
}

/// Per-phase payload for hook evaluation. Carries the data a phase observes
/// *in addition to* the call site (`(instance, tool, args, principal,
/// context)`) — i.e. the prior call's result for `PostCall` and the prior
/// failure for `OnError`. `PreCall` and `OnNotification` see no extra
/// payload (PreCall has no result yet; OnNotification carries its data in
/// the synthetic call params already).
#[derive(Default)]
enum PhasePayload<'a> {
    #[default]
    None,
    /// PostCall: the result the prior server call produced (real or
    /// short-circuited synthetic). Surfaced as `KJ_TOOL_RESULT` to kaish
    /// hook bodies.
    Result(&'a KernelToolResult, Option<&'a dyn ResultReview>),
    /// OnError: the failure the prior call produced. Surfaced as
    /// `KJ_TOOL_ERROR` to kaish hook bodies.
    Error(&'a McpError, Option<&'a dyn ResultReview>),
}

/// Stable JSON encoding of a `KernelToolResult` for `KJ_TOOL_RESULT`.
/// Shape is independent of the internal type — adding a new `ToolContent`
/// variant requires extending this match, which is the intended choke
/// point for keeping the hook-visible wire shape stable across refactors.
fn result_to_hook_json(r: &KernelToolResult) -> String {
    let content: Vec<serde_json::Value> = r
        .content
        .iter()
        .map(|c| match c {
            ToolContent::Text(t) => serde_json::json!({"type": "text", "text": t}),
            ToolContent::Json(v) => serde_json::json!({"type": "json", "json": v}),
        })
        .collect();
    serde_json::json!({
        "is_error": r.is_error,
        "content": content,
        "structured": r.structured,
    })
    .to_string()
}

/// Stable JSON encoding of an `McpError` for `KJ_TOOL_ERROR`. `kind` is the
/// variant name; `message` is the `Display` rendering; `details` is a
/// variant-specific structured payload (or `null` for variants without
/// extra data). New `McpError` variants require extending this match —
/// the unreachable sentinel would catch a missed variant at compile time
/// if `McpError` were `#[non_exhaustive]`; it isn't, so keep this in sync
/// with `error.rs`.
fn error_to_hook_json(e: &McpError) -> String {
    let (kind, details) = match e {
        McpError::Unsupported => ("Unsupported", serde_json::Value::Null),
        McpError::ToolNotFound { instance, tool } => (
            "ToolNotFound",
            serde_json::json!({"instance": instance.as_str(), "tool": tool}),
        ),
        McpError::UnknownToolName {
            tool,
            available,
            total,
        } => (
            "UnknownToolName",
            serde_json::json!({"tool": tool, "available": available, "total": total}),
        ),
        McpError::InstanceNotFound(instance) => (
            "InstanceNotFound",
            serde_json::json!({"instance": instance.as_str()}),
        ),
        McpError::InstanceDown { instance, reason } => (
            "InstanceDown",
            serde_json::json!({"instance": instance.as_str(), "reason": reason}),
        ),
        McpError::InvalidParams(_) => ("InvalidParams", serde_json::Value::Null),
        McpError::Protocol(_) => ("Protocol", serde_json::Value::Null),
        McpError::Io(_) => ("Io", serde_json::Value::Null),
        McpError::Cancelled => ("Cancelled", serde_json::Value::Null),
        McpError::RemovedContextCwd(_) => ("RemovedContextCwd", serde_json::Value::Null),
        McpError::Refused(r) => {
            // Every `McpError::Refused` is composed by `refused_gate`, so
            // only the gate's three kinds reach this arm today. The
            // capability kinds are named anyway: the match is exhaustive
            // over `RefusalKind`, which is what makes a new kind a compile
            // error here rather than a silently mistagged log line.
            //
            // The tags are a stable three-way split for consumers reading
            // these journal entries.
            let kind = match r.kind {
                RefusalKind::Denied => "Denied",
                RefusalKind::Pending => "GatePending",
                RefusalKind::GateUnavailable => "GateUnavailable",
                RefusalKind::CapabilityDenied => "CapabilityDenied",
                RefusalKind::FacadeDenied => "FacadeDenied",
                RefusalKind::LoadoutDenied => "LoadoutDenied",
            };
            (
                kind,
                serde_json::json!({
                    "subject": r.subject,
                    "reason": r.reason,
                    "ask_id": r.ask_id(),
                }),
            )
        }
        McpError::CapabilityDenied { instance, tool } => (
            "CapabilityDenied",
            serde_json::json!({"instance": instance.as_str(), "tool": tool}),
        ),
        McpError::FacadeDenied { facade } => (
            "FacadeDenied",
            serde_json::json!({"facade": facade}),
        ),
        McpError::LoadoutDenied {
            context,
            tool,
            available,
            total,
        } => (
            "LoadoutDenied",
            serde_json::json!({
                "context": context.to_string(),
                "tool": tool,
                "available": available,
                "total": total,
            }),
        ),
        McpError::BindingUnavailable { context, reason } => (
            "BindingUnavailable",
            serde_json::json!({"context": context.to_string(), "reason": reason}),
        ),
        McpError::BindingNotPersisted { context, reason } => (
            "BindingNotPersisted",
            serde_json::json!({"context": context.to_string(), "reason": reason}),
        ),
        McpError::HookRecursionLimit { depth } => (
            "HookRecursionLimit",
            serde_json::json!({"depth": depth}),
        ),
        McpError::Coalescer { .. } => ("Coalescer", serde_json::Value::Null),
        McpError::Policy(p) => match p {
            PolicyError::Timeout { instance, timeout_ms } => (
                "Timeout",
                serde_json::json!({"instance": instance.as_str(), "timeout_ms": timeout_ms}),
            ),
            PolicyError::ConcurrencyCap { instance, max } => (
                "ConcurrencyCap",
                serde_json::json!({"instance": instance.as_str(), "max": max}),
            ),
            PolicyError::ResultTooLarge { instance, size, max } => (
                "ResultTooLarge",
                serde_json::json!({
                    "instance": instance.as_str(),
                    "size": size,
                    "max": max,
                }),
            ),
        },
    };
    serde_json::json!({
        "kind": kind,
        "message": format!("{e}"),
        "details": details,
    })
    .to_string()
}

/// Build a synthetic `KernelCallParams` for OnNotification evaluation. Hook
/// entries match on `(instance, tool)`; notifications have no tool name, so
/// we use `__notification.<kind>` as the synthetic tool — users filter with
/// `match_tool: Some("__notification.log")` or similar. The `__` prefix is
/// the convention for synthetic names; real instances must not advertise
/// tools in that namespace.
///
/// `tools` is surfaced as a JSON array in `arguments` so future
/// expression-based matchers can fire on specific tool names within a
/// batched event.
fn build_notification_synth(
    instance: &InstanceId,
    payload: &NotificationPayload,
) -> KernelCallParams {
    KernelCallParams {
        instance: instance.clone(),
        tool: format!("__notification.{}", payload.kind.as_str()),
        arguments: serde_json::json!({
            "kind": payload.kind.as_str(),
            "count": payload.count,
            "level": payload.level.map(|l| format!("{l:?}")),
            "detail": payload.detail.clone(),
            "tools": payload.tools.clone(),
        }),
    }
}

/// Collect `(InstanceId, tool_name)` pairs into a stable
/// `Vec<(InstanceId, Vec<String>)>`. Within each instance the tool names
/// are sorted lexicographically; the outer Vec is sorted by instance id.
/// Stable ordering keeps `summary_line()` deterministic across runs even
/// though the input came from a `HashSet`.
fn group_pairs_by_instance<'a, I>(pairs: I) -> Vec<(InstanceId, Vec<String>)>
where
    I: IntoIterator<Item = &'a (InstanceId, String)>,
{
    let mut by_instance: std::collections::BTreeMap<InstanceId, Vec<String>> =
        std::collections::BTreeMap::new();
    for (instance, tool) in pairs {
        by_instance
            .entry(instance.clone())
            .or_default()
            .push(tool.clone());
    }
    let mut out: Vec<(InstanceId, Vec<String>)> = by_instance.into_iter().collect();
    for (_inst, tools) in out.iter_mut() {
        tools.sort();
    }
    out
}

/// Predicate for a single hook entry against a call site. Pure (no awaits,
/// no side effects) — callable while holding a read lock.
fn hook_matches(
    entry: &super::hook_table::HookEntry,
    params: &KernelCallParams,
    ctx: &CallContext,
) -> bool {
    if let Some(g) = &entry.match_instance
        && !kaish_glob::glob_match(&g.0, params.instance.as_str())
    {
        return false;
    }
    if let Some(g) = &entry.match_tool
        && !kaish_glob::glob_match(&g.0, &params.tool)
    {
        return false;
    }
    if let Some(c) = &entry.match_context
        && *c != ctx.context_id
    {
        return false;
    }
    if let Some(p) = &entry.match_principal
        && *p != ctx.actor_id
    {
        return false;
    }
    true
}

/// Tracing attribution for a `ShortCircuit` result — D-49. Event, not a new
/// span, so the parent `broker.call_tool` span remains the correlation
/// anchor.
fn emit_short_circuit_attribution(phase: McpHookPhase, hook_id: &HookId) {
    tracing::info!(
        hook_id = %format!("hook:{hook_id}"),
        phase = ?phase,
        "hook.short_circuit",
    );
}

/// Tracing attribution for a `Deny` result. The journal keeps the full
/// record; the model gets the same `reason` on the refusal itself.
fn emit_deny_attribution(phase: McpHookPhase, hook_id: &HookId, reason: &str) {
    tracing::info!(
        hook_id = %format!("hook:{hook_id}"),
        phase = ?phase,
        reason = %reason,
        "hook.deny",
    );
}

/// Tracing attribution for a `GateUnavailable` result — an `Ask` hook that
/// never reached a verdict. Kept as its own event name (`hook.gate_unavailable`,
/// not `hook.deny`) so a trace consumer can tell a broken control apart from
/// an actual "no" without parsing `reason` prose.
fn emit_gate_unavailable_attribution(phase: McpHookPhase, hook_id: &HookId, reason: &str) {
    tracing::info!(
        hook_id = %format!("hook:{hook_id}"),
        phase = ?phase,
        reason = %reason,
        "hook.gate_unavailable",
    );
}

/// Attribution for a call that recorded an ask and returned without running.
/// Its own event name, not `hook.gate_unavailable`: an operator counting
/// broken gates must not be counting open questions.
fn emit_gate_pending_attribution(phase: McpHookPhase, hook_id: &HookId, reason: &str) {
    tracing::info!(
        hook_id = %format!("hook:{hook_id}"),
        phase = ?phase,
        reason = %reason,
        "hook.gate_pending",
    );
}

/// Long-running task per registered instance. Receives `ServerNotification`
/// events and dispatches them through the coalescer / diff / emission paths.
async fn pump_loop(
    broker: Arc<Broker>,
    id: InstanceId,
    mut rx: broadcast::Receiver<ServerNotification>,
) {
    loop {
        match rx.recv().await {
            Ok(ServerNotification::ToolsChanged) => {
                handle_tools_changed(&broker, &id).await;
            }
            Ok(ServerNotification::Log { level, message, tool }) => {
                match broker.coalescer.observe(&id, NotifKind::Log, None) {
                    ObserveOutcome::PassThrough => {
                        let payload = NotificationPayload {
                            instance: id.as_str().to_string(),
                            kind: kaijutsu_types::NotificationKind::Log,
                            level: Some(log_level_to_types(level)),
                            tools: tool.into_iter().collect(),
                            count: None,
                            detail: Some(message),
                        };
                        broker.emit_for_bindings(&id, payload).await;
                    }
                    ObserveOutcome::StartWindow => {
                        broker
                            .schedule_flush(id.clone(), NotifKind::Log, None)
                            .await;
                    }
                    ObserveOutcome::Coalesced { .. } => {
                        // Already counted inside the coalescer; timer pending.
                    }
                }
            }
            Ok(ServerNotification::PromptsChanged) => {
                match broker
                    .coalescer
                    .observe(&id, NotifKind::PromptsChanged, None)
                {
                    ObserveOutcome::PassThrough => {
                        let payload = NotificationPayload {
                            instance: id.as_str().to_string(),
                            kind: kaijutsu_types::NotificationKind::PromptsChanged,
                            level: None,
                            tools: Vec::new(),
                            count: None,
                            detail: None,
                        };
                        broker.emit_for_bindings(&id, payload).await;
                    }
                    ObserveOutcome::StartWindow => {
                        broker
                            .schedule_flush(id.clone(), NotifKind::PromptsChanged, None)
                            .await;
                    }
                    ObserveOutcome::Coalesced { .. } => {}
                }
            }
            Ok(ServerNotification::ResourceUpdated { uri }) => {
                // D-45: default policy sets max_in_window=0 for ResourceUpdated,
                // so the first event always returns StartWindow. PassThrough
                // is unreachable under the default policy; if a custom policy
                // raises the cap we just re-read synchronously the same way.
                match broker.coalescer.observe(
                    &id,
                    NotifKind::ResourceUpdated,
                    Some(uri.as_str()),
                ) {
                    ObserveOutcome::PassThrough => {
                        handle_resource_flush(&broker, &id, &uri).await;
                    }
                    ObserveOutcome::StartWindow => {
                        broker
                            .schedule_resource_flush(id.clone(), uri.clone())
                            .await;
                    }
                    ObserveOutcome::Coalesced { .. } => {
                        // Already counted; the pending flush timer will fire
                        // one re-read per (instance, uri) window.
                    }
                }
            }
            Ok(ServerNotification::Progress {
                token,
                progress,
                total,
                message,
            }) => {
                // Surfacing this as a log keeps a long kaibo consult
                // distinguishable from a hung one.
                // Deliberately NOT routed through the coalescer — progress is
                // already rate-limited by the sender, and collapsing it would
                // destroy exactly the liveness signal we came for.
                tracing::info!(
                    instance = %id,
                    token = %token,
                    progress,
                    total,
                    message = message.as_deref().unwrap_or(""),
                    "MCP progress"
                );
            }
            Ok(ServerNotification::Elicitation(req)) => {
                // No collector wired yet (docs/issues.md, elicitation slice
                // 1b) — `BrokerClientHandler::create_elicitation` has already
                // declined by the time this arrives. Log it rather than
                // dropping it on the floor: until something can answer, the
                // only thing that makes an unanswerable question actionable is
                // knowing it was asked, and by whom.
                tracing::warn!(
                    instance = %id,
                    message = %req.message,
                    has_schema = req.schema.is_some(),
                    "MCP elicitation received and declined (no collector wired)"
                );
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn handle_tools_changed(broker: &Arc<Broker>, id: &InstanceId) {
    // Fetch the server's current tool list under CallContext::system().
    let server = broker.instances.read().await.get(id).cloned();
    let new_tools = match server {
        Some(s) => match s.list_tools(&CallContext::system()).await {
            Ok(tools) => tools,
            Err(e) => {
                // An empty list here would report every tool as removed.
                tracing::warn!(
                    instance = %id,
                    error = ?e,
                    "tools/list_changed: could not fetch the tool list; keeping the last one",
                );
                return;
            }
        },
        None => return,
    };
    let old_tools = {
        let mut snaps = broker.tool_snapshots.lock().await;
        let prev = snaps.get(id).cloned().unwrap_or_default();
        snaps.insert(id.clone(), new_tools.clone());
        prev
    };
    let delta = tool_delta(&old_tools, &new_tools);
    broker.emit_tool_delta(id, delta).await;
}

/// D-43 flush body: re-read the URI **once** and fan the fresh payload out
/// to every subscribed context as a child `BlockKind::Resource` block under
/// that context's original root read. On re-read failure, emit a `Log
/// { level: Warn }` notification under each parent instead of a fake
/// Resource block.
///
/// One read for N subscribers, not N — otherwise bursty resources get
/// N-amplified against the external server and subscribers can observe
/// divergent content if the resource updates mid-fanout.
async fn handle_resource_flush(broker: &Arc<Broker>, id: &InstanceId, uri: &str) {
    let server = match broker.instances.read().await.get(id).cloned() {
        Some(s) => s,
        None => return,
    };
    // Snapshot the (context, parent_block) pairs we need to emit into.
    let targets: Vec<(ContextId, BlockId)> = {
        let parents = broker.resource_parents.lock().await;
        let subs = broker.subscriptions.lock().await;
        subs.iter()
            .filter_map(|(ctx_id, set)| {
                if set.contains(&(id.clone(), uri.to_string())) {
                    parents
                        .get(&(*ctx_id, id.clone(), uri.to_string()))
                        .copied()
                        .map(|b| (*ctx_id, b))
                } else {
                    None
                }
            })
            .collect()
    };
    if targets.is_empty() {
        return;
    }
    let docs = match broker.documents.read().await.clone() {
        Some(d) => d,
        None => return,
    };

    // Single read — broker-internal attribution. Per-context trace
    // divergence is acceptable here since the flush is not caused by any
    // one subscriber.
    let sys = CallContext::system();
    match server.read_resource(uri, &sys).await {
        Ok(result) => {
            let chunk = result.contents.first();
            // OnNotification synth for the success path. Per-context Deny /
            // ShortCircuit skips emission for that one context.
            let success_synth = KernelCallParams {
                instance: id.clone(),
                tool: "__notification.resource_updated".to_string(),
                arguments: serde_json::json!({
                    "uri": uri,
                }),
            };
            for (ctx_id, parent_block) in targets {
                let payload =
                    resource_payload_from_contents(id, uri, chunk, Some(parent_block));
                let summary = payload.summary_line();
                broker.emit_notification_block(
                    success_synth.clone(),
                    CallContext::system_for_context(ctx_id),
                    id.clone(),
                    docs.clone(),
                    NotificationBlock::Resource { parent: parent_block, payload, summary },
                ).await;
            }
        }
        Err(e) => {
            // D-43 failure path: one Log notification per subscriber,
            // parented under their own root Resource block.
            let detail = format!("re-read of {} failed: {:?}", uri, e);
            let fail_synth = KernelCallParams {
                instance: id.clone(),
                tool: "__notification.log".to_string(),
                arguments: serde_json::json!({
                    "kind": "log",
                    "level": "warn",
                    "detail": detail.clone(),
                }),
            };
            for (ctx_id, parent_block) in targets {
                let payload = NotificationPayload {
                    instance: id.as_str().to_string(),
                    kind: kaijutsu_types::NotificationKind::Log,
                    level: Some(kaijutsu_types::LogLevel::Warn),
                    tools: Vec::new(),
                    count: None,
                    detail: Some(detail.clone()),
                };
                let summary = payload.summary_line();
                broker.emit_notification_block(
                    fail_synth.clone(),
                    CallContext::system_for_context(ctx_id),
                    id.clone(),
                    docs.clone(),
                    NotificationBlock::Notification {
                        parent: Some(parent_block),
                        payload,
                        summary,
                    },
                ).await;
            }
        }
    }
}

/// Build a `ResourcePayload` from the first `KernelResourceContents` chunk
/// of a `read_resource` result. Missing contents → empty-text payload so the
/// block still surfaces.
fn resource_payload_from_contents(
    instance: &InstanceId,
    uri: &str,
    chunk: Option<&KernelResourceContents>,
    parent_resource_block_id: Option<BlockId>,
) -> ResourcePayload {
    match chunk {
        Some(KernelResourceContents::Text { mime_type, text, .. }) => ResourcePayload {
            instance: instance.as_str().to_string(),
            uri: uri.to_string(),
            mime_type: mime_type.clone(),
            size: Some(text.len() as u64),
            text: Some(text.clone()),
            blob_base64: None,
            parent_resource_block_id,
        },
        Some(KernelResourceContents::Blob {
            mime_type, blob_base64, ..
        }) => {
            let bytes = blob_base64.len().saturating_mul(3) / 4;
            ResourcePayload {
                instance: instance.as_str().to_string(),
                uri: uri.to_string(),
                mime_type: mime_type.clone(),
                size: Some(bytes as u64),
                text: None,
                blob_base64: Some(blob_base64.clone()),
                parent_resource_block_id,
            }
        }
        None => ResourcePayload {
            instance: instance.as_str().to_string(),
            uri: uri.to_string(),
            mime_type: None,
            size: Some(0),
            text: Some(String::new()),
            blob_base64: None,
            parent_resource_block_id,
        },
    }
}

/// What differs between two tool lists of one instance. `changed` holds the
/// new definition of every tool whose name is in both lists but whose
/// description or input schema differs.
struct ToolDelta {
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<KernelTool>,
}

impl ToolDelta {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

fn tool_delta(old: &[KernelTool], new: &[KernelTool]) -> ToolDelta {
    use std::collections::HashMap;
    let old_by_name: HashMap<&str, &KernelTool> =
        old.iter().map(|t| (t.name.as_str(), t)).collect();
    let new_names: std::collections::HashSet<&str> =
        new.iter().map(|t| t.name.as_str()).collect();
    let added = new
        .iter()
        .filter(|t| !old_by_name.contains_key(t.name.as_str()))
        .map(|t| t.name.clone())
        .collect();
    let removed = old
        .iter()
        .filter(|t| !new_names.contains(t.name.as_str()))
        .map(|t| t.name.clone())
        .collect();
    let changed = new
        .iter()
        .filter(|t| {
            old_by_name.get(t.name.as_str()).is_some_and(|prev| {
                prev.description != t.description || prev.input_schema != t.input_schema
            })
        })
        .cloned()
        .collect();
    ToolDelta { added, removed, changed }
}

fn notif_kind_label(kind: NotifKind) -> &'static str {
    match kind {
        NotifKind::Log => "log",
        NotifKind::PromptsChanged => "prompts_changed",
        NotifKind::ResourceUpdated => "resource_updated",
        NotifKind::ToolsChanged => "tools_changed",
        NotifKind::Elicitation => "elicitation",
    }
}

fn log_level_to_types(l: LogLevel) -> kaijutsu_types::LogLevel {
    match l {
        LogLevel::Trace => kaijutsu_types::LogLevel::Trace,
        LogLevel::Debug => kaijutsu_types::LogLevel::Debug,
        LogLevel::Info => kaijutsu_types::LogLevel::Info,
        LogLevel::Warn => kaijutsu_types::LogLevel::Warn,
        LogLevel::Error => kaijutsu_types::LogLevel::Error,
    }
}

pub(crate) fn estimate_result_size(result: &KernelToolResult) -> usize {
    let mut total = 0usize;
    for c in &result.content {
        match c {
            super::types::ToolContent::Text(s) => total += s.len(),
            super::types::ToolContent::Json(v) => total += v.to_string().len(),
        }
    }
    if let Some(v) = &result.structured {
        // A result whose body IS its structured payload (the shell envelope
        // sets both to one value) is one payload, not two. Counting it twice
        // would trip truncation at half the configured `max_result_bytes`.
        let mirrored = matches!(
            result.content.as_slice(),
            [super::types::ToolContent::Json(body)] if body == v
        );
        if !mirrored {
            total += v.to_string().len();
        }
    }
    total
}

/// Round `idx` down to the nearest UTF-8 char boundary in `s` (never past
/// `s.len()`). Used for the head cut — shrinking toward the start keeps the
/// head strictly within budget.
fn char_boundary_floor(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Round `idx` up to the nearest UTF-8 char boundary in `s` (never past
/// `s.len()`). Used for the tail cut — growing toward the end keeps the
/// tail strictly within budget (a later start means a shorter tail).
fn char_boundary_ceil(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// The marker for `n` bytes cut from a result over its `budget`, the same
/// `[cut: …]` form the shell preview uses.
fn elision_marker(n: usize, budget: usize) -> String {
    format!("\n[cut: {n} bytes, over the {budget}-byte result limit]\n")
}

/// Truncate a tool result so its serialized size fits inside `budget`,
/// keeping a head *and* a tail with a `[cut: N bytes, …]` marker in
/// between (M3-D4, head+tail revision).
///
/// Compiler and test output put the useful part — errors, the summary line
/// — at the *end*. The original prefix-only strategy threw exactly that
/// away. This keeps roughly the first 30% and last 70% of the available
/// body budget (after reserving room for the marker itself), favoring the
/// tail without discarding the head entirely (early context, e.g. the
/// invoked command line, still matters).
///
/// `structured` is dropped unconditionally — it's an indivisible blob and
/// easier for the model to lose entirely than partially.
///
/// Both cut points are rounded to UTF-8 char boundaries
/// (`char_boundary_floor`/`char_boundary_ceil`) so this never produces
/// invalid UTF-8 mid-character, no matter where a multi-byte char happens
/// to straddle the naive byte offset. The head cut rounds *down* and the
/// tail cut rounds *up* — both directions only ever shrink what's kept, so
/// the emitted result never exceeds `budget` even after rounding.
///
/// Degenerate cases are handled explicitly: if `budget` is smaller than the
/// marker text itself, emit as much of the marker as fits (char-boundary
/// safe) and nothing else — there's no room for real content either way.
/// If `content` is only slightly over `budget`, the fixed marker overhead
/// (~50 bytes) still applies; this mirrors the previous footer-based
/// implementation's same fixed overhead and is inherent to any
/// marker-based truncation scheme, not a new regression.
pub(crate) fn truncate_result_to_budget(result: &mut KernelToolResult, budget: usize) {
    use super::types::ToolContent;

    // A lone JSON object body is the model's entire reading of the call, so
    // it must stay parseable: shrink the strings inside it and keep every key
    // (`shrink_json_to_budget`). Cutting the serialization head+tail would
    // take the exit code and status along with the output that overflowed.
    // `structured` mirrors the shrunk body rather than being dropped, because
    // for these results the two are one value and a consumer reading the
    // envelope structurally should see the same truncation the model saw.
    if let [ToolContent::Json(v)] = result.content.as_mut_slice() {
        if v.is_object() && shrink_json_to_budget(v, budget) {
            result.structured = Some(v.clone());
            return;
        }
    }

    // Flatten into one string — head+tail truncation needs to look across
    // item boundaries, which the old per-item prefix walk couldn't do.
    result.structured = None;
    let combined: String = std::mem::take(&mut result.content)
        .into_iter()
        .map(|c| match c {
            ToolContent::Text(s) => s,
            ToolContent::Json(v) => v.to_string(),
        })
        .collect();

    let total = combined.len();
    if total <= budget {
        result.content = vec![ToolContent::Text(combined)];
        return;
    }

    // Reserve room for the marker using `total` as the elided-byte-count
    // placeholder. `elided` (computed below, after head/tail are chosen)
    // can never exceed `total`, so its digit count — and therefore the
    // real marker's length — can never exceed this placeholder's. That
    // makes the reservation a safe upper bound in one pass, no reconcile
    // needed (it can leave a few bytes of budget unused; it can never
    // overflow it).
    let placeholder_marker = elision_marker(total, budget);
    let marker_reserve = placeholder_marker.len();
    if marker_reserve >= budget {
        let cut = char_boundary_floor(&placeholder_marker, budget);
        result.content = vec![ToolContent::Text(placeholder_marker[..cut].to_string())];
        return;
    }

    let body_budget = budget - marker_reserve;
    let head_budget = body_budget * 3 / 10;
    let tail_budget = body_budget - head_budget;

    let head_cut = char_boundary_floor(&combined, head_budget);
    let tail_start_raw = total.saturating_sub(tail_budget).max(head_cut);
    let tail_start = char_boundary_ceil(&combined, tail_start_raw);

    let head = &combined[..head_cut];
    let tail = &combined[tail_start..];
    let elided = tail_start - head_cut;
    let marker = elision_marker(elided, budget);

    let mut out = String::with_capacity(head.len() + marker.len() + tail.len());
    out.push_str(head);
    out.push_str(&marker);
    out.push_str(tail);
    result.content = vec![ToolContent::Text(out)];
}

/// Shrink `s` to at most `budget` bytes, keeping a head and a tail with the
/// elision marker between them. The same 30/70 split and char-boundary rules
/// `truncate_result_to_budget` uses on a text body; extracted so a JSON body
/// can elide the strings *inside* it by the same rule.
fn elide_middle(s: &str, budget: usize) -> String {
    let total = s.len();
    if total <= budget {
        return s.to_string();
    }
    let placeholder_marker = elision_marker(total, budget);
    let marker_reserve = placeholder_marker.len();
    if marker_reserve >= budget {
        let cut = char_boundary_floor(&placeholder_marker, budget);
        return placeholder_marker[..cut].to_string();
    }
    let body_budget = budget - marker_reserve;
    let head_budget = body_budget * 3 / 10;
    let tail_budget = body_budget - head_budget;

    let head_cut = char_boundary_floor(s, head_budget);
    let tail_start_raw = total.saturating_sub(tail_budget).max(head_cut);
    let tail_start = char_boundary_ceil(s, tail_start_raw);

    let mut out = String::new();
    out.push_str(&s[..head_cut]);
    out.push_str(&elision_marker(tail_start - head_cut, budget));
    out.push_str(&s[tail_start..]);
    out
}

/// Shrink a JSON object body until its serialization fits `budget`, by
/// eliding the middle of its longest string value and repeating.
///
/// A JSON body is the model's whole reading of the call (the `shell` envelope
/// is one — `docs/shell-envelope.md`), so cutting its *serialization* head+tail
/// the way a text body is cut leaves the model unparseable text: it loses the
/// exit code and the status along with the output that overflowed. Eliding
/// inside the strings keeps every key readable and costs only the output that
/// did not fit, which is the part truncation was always meant to take.
///
/// Returns false when the object cannot be made to fit even with every string
/// emptied — its own keys and structure exceed the budget — and the caller
/// falls back to text truncation, because at that budget nothing readable
/// survives either way.
fn shrink_json_to_budget(value: &mut serde_json::Value, budget: usize) -> bool {
    // Each pass empties or shortens the single longest string, so the
    // serialized length strictly decreases while any non-empty string
    // remains. The bound is the number of string fields.
    loop {
        let len = value.to_string().len();
        if len <= budget {
            return true;
        }
        let over = len - budget;
        let Some(obj) = value.as_object_mut() else {
            return false;
        };
        // The longest string value, by serialized cost. Ties go to the first
        // key in iteration order — arbitrary but deterministic.
        let Some(key) = obj
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.len())))
            .filter(|(_, n)| *n > 0)
            .max_by_key(|(_, n)| *n)
            .map(|(k, _)| k)
        else {
            // Nothing left to shrink and it still does not fit.
            return false;
        };
        let current = obj[&key].as_str().unwrap_or_default().to_string();
        // Escaping only ever adds bytes, so cutting `over` bytes out of the
        // raw string removes at least `over` from the serialization. The
        // marker is charged for here so the loop converges instead of
        // trading one overflow for another — at its SERIALIZED cost, not its
        // raw one: the marker carries newlines, and a newline inside a JSON
        // string is the two bytes `\n`. Charging the raw length left a pass
        // short of its target.
        let marker = elision_marker(current.len(), budget);
        let marker_cost = serde_json::Value::String(marker).to_string().len();
        let target = current.len().saturating_sub(over + marker_cost);
        let shrunk = if target == 0 {
            String::new()
        } else {
            elide_middle(&current, target)
        };
        // Defensive: if a pass fails to shrink the string, empty it rather
        // than spin. Reaching this means the arithmetic above is wrong.
        if shrunk.len() >= current.len() {
            obj[&key] = serde_json::Value::String(String::new());
        } else {
            obj[&key] = serde_json::Value::String(shrunk);
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn archive_during_gate_input_capture_leaves_no_pending_ask() {
        use crate::kj::gate::{GateSpec, GateVerdict, GatedStatement, run_gate};
        use approval_ledger::types::{Origin, VarBinding};
        let dispatcher = crate::kj::test_helpers::test_dispatcher_persistent().await;
        let context = crate::kj::test_helpers::register_rooted_context(&dispatcher,
            Some("gate-archive-race"), kaijutsu_types::PrincipalId::new());
        let caller = crate::kj::test_helpers::caller_with_context(context);
        let kernel = dispatcher.kernel();
        let held = kernel.broker().bindings.write().await;
        let config = crate::kj::gate_policy::no_config();
        let gate = run_gate(kernel, &caller, GateSpec {
            publishes_pair: false, tool_call: None, origin: Origin::KjVerb,
            instance: "builtin.kj".into(), tool: "cc.send".into(), hook_id: None,
            description: "gate archive race".into(), authorized_label: "gate-race".into(),
            statements: vec![GatedStatement {
                rendered: "kj cc send ${TARGET} ${MESSAGE}".into(), statement_kind: "kj_verb".into(),
                vars: vec![("MESSAGE".into(), VarBinding::Free)], source_index: None,
            }],
            exec_source: None, exec_stdin: None, planned: Vec::new(),
        }, kernel.ledger_flows(), &config);
        tokio::pin!(gate);
        assert!(futures::poll!(&mut gate).is_pending(), "capture waits after the first context check");
        kernel.kernel_db().lock().archive_context(context).unwrap();
        drop(held);
        let outcome = gate.await;
        assert_eq!(outcome.verdict, GateVerdict::Unavailable, "{}", outcome.reason);
        assert!(outcome.reason.contains("archived"), "{}", outcome.reason);
        assert!(outcome.ask.is_none());
        assert_eq!(kernel.kernel_db().lock().conn_for_ledger().query_row(
            "SELECT count(*) FROM approvals", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }

    #[tokio::test]
    async fn dropped_tool_after_admission_cancels_and_settles_its_operation() {
        use crate::runtime::{embedded_kaish::EmbeddedKaish, tool_command::ToolCommand};
        let dispatcher = crate::kj::test_helpers::test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel().clone();
        let context = crate::kj::test_helpers::register_context(&dispatcher, Some("dropped-admitted-tool"), None, PrincipalId::system());
        kernel.blocks().create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        let releases = crate::kj::test_helpers::park_runtime_pool(&kernel).await;
        let kaish = EmbeddedKaish::new("dropped-admitted-tool", kernel.blocks().clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(context);
        let call = ToolCommand {
            slot: kernel.reserve_runtime_slot().unwrap(),
            admission: kernel.admit_context(context).unwrap(),
            kernel: kernel.clone(), broker: kernel.broker().clone(), kaish,
            params: Broker::shell_hook_params("echo never"),
            call: CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id()),
            code: "echo never".into(), stdin: None, background: true, read_only: false,
            timeout: kernel.timeouts().shell_command_default,
            judged: Vec::new(),
        }.execute(CancellationToken::new());
        let mut call = Box::pin(call);
        assert!(futures::poll!(&mut call).is_pending());
        let operations = kernel.shell_operations().list_for_context(context).unwrap();
        assert_eq!(operations.len(), 1);
        let id = &operations[0].receipt.operation_id;
        drop(call);
        drop(releases);
        let state = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let state = kernel.shell_operations().get(id, context).unwrap().unwrap();
                if state.completed_at.is_some() { break state; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("kernel ownership must settle the dropped caller's operation");
        let envelope = state.envelope.unwrap();
        assert!(envelope.is_error());
        assert!(envelope.stdout.is_empty());
        assert!(envelope.error.unwrap().contains("cancelled before execution"));
        for id in [state.receipt.command_block_id, state.receipt.output_block_id] {
            assert_eq!(kernel.blocks().get_block_snapshot(context, &id).unwrap().unwrap().status, kaijutsu_types::Status::Error);
        }
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn dropped_tool_policy_wait_leaves_no_unowned_operation() {
        use crate::runtime::{embedded_kaish::EmbeddedKaish, tool_command::ToolCommand};
        let dispatcher = crate::kj::test_helpers::test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel().clone();
        let context = crate::kj::test_helpers::register_context(&dispatcher, Some("cancelled-tool-admission"), None, PrincipalId::system());
        kernel.blocks().create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        let broker = kernel.broker().clone();
        let held = broker.policies.write().await;
        let kaish = EmbeddedKaish::new("cancelled-tool-admission", kernel.blocks().clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(context);
        let mut events = kernel.block_flows().subscribe("block.*");
        let call = ToolCommand {
            slot: kernel.reserve_runtime_slot().unwrap(),
            admission: kernel.admit_context(context).unwrap(),
            kernel: kernel.clone(), broker: broker.clone(), kaish,
            params: Broker::shell_hook_params("echo never"),
            call: CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id()),
            code: "echo never".into(), stdin: None, background: true, read_only: false,
            timeout: kernel.timeouts().shell_command_default,
            judged: Vec::new(),
        }.execute(CancellationToken::new());
        let mut call = Box::pin(call);
        assert!(futures::poll!(&mut call).is_pending());
        drop(call);
        drop(held);
        assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty(),
            "awaiting policy must precede durable admission");
        assert!(kernel.blocks().block_snapshots(context).unwrap().is_empty());
        assert!(events.try_recv().is_none());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    use std::future::Future;
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::future::BoxFuture;
    use serde_json::json;

    use super::*;
    use crate::mcp::{
        CallContext, KernelToolResult, McpError, PolicyError, ServerNotification, ToolContent,
    };

    #[test]
    fn clean_visible_tool_name_matches_anthropic_pattern() {
        // Builtin instance form `builtin.block` collides with Anthropic's
        // `^[a-zA-Z0-9_-]{1,128}$` once qualified with a tool name.
        assert_eq!(
            clean_visible_tool_name("builtin.block__create"),
            "builtin_block__create"
        );
        // Other punctuation that MCP / kj kj-style names occasionally carry.
        assert_eq!(
            clean_visible_tool_name("kj:tool/sub"),
            "kj_tool_sub"
        );
        // Already-clean names are pass-through.
        assert_eq!(clean_visible_tool_name("file_read"), "file_read");
        assert_eq!(clean_visible_tool_name("brp-status"), "brp-status");
        // Truncates to 128.
        let long = "a".repeat(200);
        assert_eq!(clean_visible_tool_name(&long).len(), 128);
        // Verify the regex contract directly so future tweaks don't drift.
        let pat = regex::Regex::new(r"^[a-zA-Z0-9_-]{1,128}$").unwrap();
        for raw in [
            "builtin.block.create",
            "kj:tool/sub",
            "weird name!!",
            "ünïcødë",
        ] {
            let cleaned = clean_visible_tool_name(raw);
            assert!(
                pat.is_match(&cleaned),
                "cleaned name {cleaned:?} from {raw:?} fails Anthropic regex"
            );
        }
    }

    /// Closure-driven `McpServerLike` fake. Tests build an instance with
    /// `MockServer::new(id).with_tool(...).on_call(|p| async { ... })`.
    /// Phase 2 extensions: tools are interior-mutable via `set_tools()` so
    /// a test can swap the advertised list and push ToolsChanged, and the
    /// notification sender is exposed via `sender()` so tests can push
    /// events into the pump directly.
    struct MockServer {
        id: InstanceId,
        tools: std::sync::Mutex<Vec<KernelTool>>,
        on_call: Arc<
            dyn Fn(KernelCallParams) -> BoxFuture<'static, McpResult<KernelToolResult>>
                + Send
                + Sync,
        >,
        notif_tx: broadcast::Sender<ServerNotification>,
        /// Counts `McpServerLike::shutdown` invocations — shared via `Arc` so
        /// a test can keep observing it after the server itself is moved
        /// into the broker (and, on `unregister`, dropped).
        shutdown_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl MockServer {
        fn new(id: &str) -> Self {
            let (notif_tx, _) = broadcast::channel(64);
            Self {
                id: InstanceId::new(id),
                tools: std::sync::Mutex::new(Vec::new()),
                on_call: Arc::new(|_p| Box::pin(async { Ok(KernelToolResult::text("ok")) })),
                notif_tx,
                shutdown_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        /// A handle a test can keep past the point where the server itself
        /// is handed to the broker (and later possibly dropped).
        fn shutdown_counter(&self) -> Arc<std::sync::atomic::AtomicUsize> {
            self.shutdown_calls.clone()
        }

        fn with_tool(self, name: &str) -> Self {
            self.tools.lock().unwrap().push(KernelTool {
                instance: self.id.clone(),
                name: name.to_string(),
                description: None,
                input_schema: json!({ "type": "object" }),
            });
            self
        }

        fn on_call<F, Fut>(mut self, f: F) -> Self
        where
            F: Fn(KernelCallParams) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = McpResult<KernelToolResult>> + Send + 'static,
        {
            self.on_call = Arc::new(move |p| Box::pin(f(p)));
            self
        }

        /// Replace the advertised tool list (for ToolsChanged diff tests).
        fn set_tools(&self, names: &[&str]) {
            let mut tools = self.tools.lock().unwrap();
            tools.clear();
            for name in names {
                tools.push(KernelTool {
                    instance: self.id.clone(),
                    name: (*name).to_string(),
                    description: None,
                    input_schema: json!({ "type": "object" }),
                });
            }
        }

        /// Give one advertised tool a description and schema.
        fn set_tool_def(&self, name: &str, description: &str, schema: serde_json::Value) {
            let mut tools = self.tools.lock().unwrap();
            let tool = tools.iter_mut().find(|t| t.name == name).expect("tool exists");
            tool.description = Some(description.to_string());
            tool.input_schema = schema;
        }

        fn sender(&self) -> broadcast::Sender<ServerNotification> {
            self.notif_tx.clone()
        }
    }

    #[async_trait]
    impl McpServerLike for MockServer {
        fn instance_id(&self) -> &InstanceId {
            &self.id
        }

        async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(self.tools.lock().unwrap().clone())
        }

        async fn call_tool(
            &self,
            params: KernelCallParams,
            _ctx: &CallContext,
            _cancel: CancellationToken,
        ) -> McpResult<KernelToolResult> {
            (self.on_call)(params).await
        }

        fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
            self.notif_tx.subscribe()
        }

        async fn shutdown(&self) -> McpResult<()> {
            self.shutdown_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    fn params(instance: &str, tool: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(instance),
            tool: tool.to_string(),
            arguments: json!({}),
        }
    }

    // ── McpServerLike trait defaults for resource methods ───────────────

    /// A minimal `McpServerLike` that does NOT override the resource
    /// methods. Used to prove the trait default returns `Unsupported`.
    struct BareServer {
        id: InstanceId,
        notif_tx: broadcast::Sender<ServerNotification>,
    }

    impl BareServer {
        fn new(id: &str) -> Self {
            let (notif_tx, _) = broadcast::channel(8);
            Self {
                id: InstanceId::new(id),
                notif_tx,
            }
        }
    }

    #[async_trait]
    impl McpServerLike for BareServer {
        fn instance_id(&self) -> &InstanceId {
            &self.id
        }
        async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![])
        }
        async fn call_tool(
            &self,
            _params: KernelCallParams,
            _ctx: &CallContext,
            _cancel: CancellationToken,
        ) -> McpResult<KernelToolResult> {
            Ok(KernelToolResult::default())
        }
        fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
            self.notif_tx.subscribe()
        }
    }

    #[tokio::test]
    async fn default_resource_methods_return_unsupported() {
        let s = BareServer::new("bare");
        let ctx = CallContext::test();
        assert!(matches!(
            s.list_resources(&ctx).await,
            Err(McpError::Unsupported)
        ));
        assert!(matches!(
            s.read_resource("file:///x", &ctx).await,
            Err(McpError::Unsupported)
        ));
        assert!(matches!(
            s.subscribe("file:///x", &ctx).await,
            Err(McpError::Unsupported)
        ));
        assert!(matches!(
            s.unsubscribe("file:///x", &ctx).await,
            Err(McpError::Unsupported)
        ));
    }

    /// The RPC shell (the human shell box, `kaijutsu-mcp`'s `shell`) runs for
    /// a context holding either shell facade, while the model's roster still
    /// follows each facade alone: a coder with only `shell_write` keeps its
    /// person's shell box and gets one shell tool. The facade chooses the
    /// shell: `shell` alone is read-only, `shell_write` is writable.
    #[tokio::test]
    async fn the_rpc_shell_accepts_either_shell_facade() {
        use crate::runtime::context_shell::ShellPolicy;
        let broker = Arc::new(Broker::new());
        let ctx = ContextId::new();
        let mut write_only = ContextToolBinding::new();
        write_only.grant(super::super::binding::Capability::Facade("shell".into()));
        broker.set_binding(ctx, write_only.clone()).await.unwrap();
        assert!(matches!(broker.check_shell_facade(&ctx).await.expect("shell opens the RPC shell"),
            ShellPolicy::Agent), "shell gives the writable shell");
        assert!(!write_only.allows(&super::super::binding::Capability::Instance(InstanceId::new("builtin.shell_readonly"))),
            "the model does not get the read-only shell tool");

        for facades in [&["shell_readonly"][..], &["shell_readonly", "shell"][..]] {
            let ctx = ContextId::new();
            let mut binding = ContextToolBinding::new();
            for facade in facades {
                binding.grant(super::super::binding::Capability::Facade((*facade).into()));
            }
            broker.set_binding(ctx, binding).await.unwrap();
            let policy = broker.check_shell_facade(&ctx).await.expect("a shell facade opens the RPC shell");
            assert_eq!(matches!(policy, ShellPolicy::ReadOnly), facades == ["shell_readonly"],
                "{facades:?}: only a seat without shell gets the read-only shell");
        }

        let none = ContextId::new();
        broker.set_binding(none, ContextToolBinding::new()).await.unwrap();
        assert!(matches!(broker.check_shell_facade(&none).await, Err(McpError::FacadeDenied { ref facade }) if facade == "shell_readonly"));
    }

    #[tokio::test]
    async fn instance_not_found_errors() {
        let broker = Arc::new(Broker::new());
        let err = broker
            .call_tool(
                params("nope", "x"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, McpError::InstanceNotFound(ref id) if id.as_str() == "nope"),
            "expected InstanceNotFound(nope), got {err:?}"
        );
    }

    #[tokio::test]
    async fn unregister_then_call_errors() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("ephemeral").with_tool("ping"));
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let ctx = CallContext::test();
        broker
            .call_tool(
                params("ephemeral", "ping"),
                &ctx,
                CancellationToken::new(),
            )
            .await
            .expect("first call should succeed");

        broker
            .unregister(&InstanceId::new("ephemeral"))
            .await
            .unwrap();

        let err = broker
            .call_tool(
                params("ephemeral", "ping"),
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, McpError::InstanceNotFound(_)),
            "expected InstanceNotFound after unregister, got {err:?}"
        );
    }

    /// `register` over an existing instance id must abort the displaced
    /// pump task, not merely drop the `JoinHandle` and lose track of it — a
    /// dropped `JoinHandle` does not stop a spawned task; the task keeps
    /// running independently until it finishes or is explicitly aborted.
    /// Observed via the first server's own notification channel: the pump
    /// task owns the `broadcast::Receiver` side, so once that task is
    /// actually torn down (not just forgotten), the receiver drops and
    /// `Sender::send` on the displaced server's channel starts failing with
    /// no receivers left. The test keeps its own `Arc` to the first
    /// `MockServer` (mirroring real re-registration, where some other
    /// holder of the old server's `Arc` can outlive the broker's swap), so
    /// the channel does not self-close for an unrelated reason.
    #[tokio::test]
    async fn register_over_existing_id_aborts_the_displaced_pump() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "dup").await;

        let server1 = Arc::new(MockServer::new("dup").with_tool("x"));
        let tx1 = server1.sender();
        broker
            .register_silently(server1.clone(), InstancePolicy::default())
            .await
            .unwrap();

        let server2 = Arc::new(MockServer::new("dup").with_tool("y"));
        let tx2 = server2.sender();
        broker
            .register_silently(server2.clone(), InstancePolicy::default())
            .await
            .unwrap();

        // `abort()` only requests cancellation; the aborted future (and the
        // `rx` it owns) is actually dropped on its next poll. Poll for that
        // rather than sleeping a fixed span, so a loaded machine does not
        // turn this into a flake.
        let mut send_result = Ok(0);
        for _ in 0..200 {
            tokio::task::yield_now().await;
            send_result = tx1.send(ServerNotification::Log {
                level: LogLevel::Info,
                message: "from the displaced server".into(),
                tool: None,
            });
            if send_result.is_err() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(
            send_result.is_err(),
            "the displaced server's pump should have been aborted, dropping \
             its receiver — but tx1.send() still found a live receiver, \
             meaning the old pump task is still running"
        );

        // Sanity: the second (current) registration's pump is alive and
        // still routes notifications normally.
        let _ = tx2.send(ServerNotification::Log {
            level: LogLevel::Info,
            message: "from the live server".into(),
            tool: None,
        });
        for _ in 0..10 {
            sleep(Duration::from_millis(20)).await;
            if !notifications_in(&store, ctx).is_empty() {
                break;
            }
        }
        let notifs = notifications_in(&store, ctx);
        assert!(
            notifs
                .iter()
                .any(|n| n.detail.as_deref() == Some("from the live server")),
            "expected the live (second) server's notification to be emitted, \
             got {notifs:?}"
        );
    }

    #[tokio::test]
    async fn tool_call_spans_keep_requester_actor_and_reviewer_distinct() {
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Clone, Default)]
        struct Spans(Arc<std::sync::Mutex<HashMap<u64, (String, HashMap<String, String>)>>>);
        struct Fields(HashMap<String, String>);
        impl Visit for Fields {
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.insert(field.name().to_string(), value.to_string());
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_string(), format!("{value:?}"));
            }
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Spans {
            fn on_new_span(
                &self,
                attrs: &Attributes<'_>,
                id: &Id,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if !matches!(attrs.metadata().name(), "broker.call_tool" | "server.call_tool") {
                    return;
                }
                let mut fields = Fields(HashMap::new());
                attrs.record(&mut fields);
                self.0.lock().unwrap().insert(
                    id.into_u64(),
                    (attrs.metadata().name().to_string(), fields.0),
                );
            }
            fn on_record(
                &self,
                id: &Id,
                values: &Record<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut spans = self.0.lock().unwrap();
                let Some((_, fields)) = spans.get_mut(&id.into_u64()) else {
                    return;
                };
                let mut recorded = Fields(HashMap::new());
                values.record(&mut recorded);
                fields.extend(recorded.0);
            }
        }

        let spans = Spans::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(spans.clone()),
        );
        let broker = Arc::new(Broker::new());
        broker
            .register_silently(
                Arc::new(MockServer::new("identity").with_tool("check")),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        let requester = kaijutsu_types::PrincipalId::new();
        let actor = kaijutsu_types::PrincipalId::new();
        let reviewer = kaijutsu_types::PrincipalId::new();
        let context_id = kaijutsu_types::ContextId::new();
        let ctx = CallContext::new(
            requester,
            context_id,
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        )
        .with_actor(actor, Some(reviewer));

        broker
            .call_tool(params("identity", "check"), &ctx, CancellationToken::new())
            .await
            .unwrap();

        let spans = spans.0.lock().unwrap();
        for name in ["broker.call_tool", "server.call_tool"] {
            let fields = spans
                .values()
                .find_map(|(span_name, fields)| (span_name == name).then_some(fields))
                .unwrap_or_else(|| panic!("missing {name} span: {spans:?}"));
            assert_eq!(fields.get("context.id"), Some(&context_id.to_string()));
            assert_eq!(fields.get("principal.id"), Some(&requester.to_string()));
            assert_eq!(fields.get("actor.id"), Some(&actor.to_string()));
            assert_eq!(fields.get("reviewer.id"), Some(&reviewer.to_string()));
        }
    }

    #[tokio::test]
    async fn interleaved_server_calls_keep_their_own_actor_span() {
        use tracing::field::{Field, Visit};
        use tracing::instrument::WithSubscriber;
        use tracing::span::{Attributes, Id};
        use tracing_subscriber::layer::{Context, SubscriberExt};
        use tracing_subscriber::registry::LookupSpan;

        #[derive(Clone, Default)]
        struct Capture {
            actors: Arc<std::sync::Mutex<HashMap<u64, String>>>,
            events: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        }
        struct Fields(HashMap<String, String>);
        impl Visit for Fields {
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.insert(field.name().to_string(), value.to_string());
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_string(), format!("{value:?}"));
            }
        }
        impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Capture {
            fn register_callsite(&self, _metadata: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
            fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
                if attrs.metadata().name() != "server.call_tool" {
                    return;
                }
                let mut fields = Fields(HashMap::new());
                attrs.record(&mut fields);
                self.actors.lock().unwrap().insert(
                    id.into_u64(),
                    fields.0.remove("actor.id").expect("server span has actor ID"),
                );
            }
            fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
                let mut fields = Fields(HashMap::new());
                event.record(&mut fields);
                let Some(tool) = fields.0.remove("tool") else {
                    return;
                };
                let actor = ctx
                    .event_scope(event)
                    .and_then(|scope| {
                        scope
                            .from_root()
                            .find(|span| span.name() == "server.call_tool")
                            .map(|span| span.id().into_u64())
                    })
                    .and_then(|id| self.actors.lock().unwrap().get(&id).cloned())
                    .expect("tool event remains inside its server.call_tool span");
                self.events.lock().unwrap().push((tool, actor));
            }
        }

        let broker = Arc::new(Broker::new());
        broker
            .register_silently(
                Arc::new(
                    MockServer::new("interleaved")
                        .with_tool("one")
                        .with_tool("two")
                        .on_call(|params| async move {
                            tokio::task::yield_now().await;
                            tracing::info!(tool = %params.tool, "interleaved MCP server call");
                            Ok(KernelToolResult::text("ok"))
                        }),
                ),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        let requester = kaijutsu_types::PrincipalId::new();
        let first_actor = kaijutsu_types::PrincipalId::new();
        let second_actor = kaijutsu_types::PrincipalId::new();
        let first = CallContext::new(
            requester,
            kaijutsu_types::ContextId::new(),
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        )
        .with_actor(first_actor, Some(kaijutsu_types::PrincipalId::new()));
        let second = CallContext::new(
            requester,
            kaijutsu_types::ContextId::new(),
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        )
        .with_actor(second_actor, Some(kaijutsu_types::PrincipalId::new()));

        broker
            .call_tool(params("interleaved", "one"), &first, CancellationToken::new())
            .await
            .expect("untraced prewarm call succeeds");

        let capture = Capture::default();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(capture.clone()));

        let (first_result, second_result) = async {
            tracing::callsite::rebuild_interest_cache();
            tokio::join!(
                broker.call_tool(params("interleaved", "one"), &first, CancellationToken::new()),
                broker.call_tool(params("interleaved", "two"), &second, CancellationToken::new()),
            )
        }.with_subscriber(dispatch).await;
        first_result.unwrap();
        second_result.unwrap();

        let events = capture.events.lock().unwrap();
        assert!(events.contains(&("one".to_string(), first_actor.to_string())));
        assert!(events.contains(&("two".to_string(), second_actor.to_string())));
    }

    #[tokio::test]
    async fn policy_concurrency_cap_fires() {
        // locks broker.rs try_acquire_owned semantics — over-cap callers fail
        // fast rather than queueing.
        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("slow")
                .with_tool("work")
                .on_call(|_p| async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(KernelToolResult::text("done"))
                }),
        );
        broker
            .register(
                server,
                InstancePolicy {
                    call_timeout: Duration::from_secs(5),
                    max_result_bytes: 1024,
                    max_concurrency: 1,
                },
            )
            .await
            .unwrap();

        let b1 = broker.clone();
        let b2 = broker.clone();
        let first = tokio::spawn(async move {
            b1.call_tool(params("slow", "work"), &CallContext::test(), CancellationToken::new())
                .await
        });
        // Let first grab the permit before racing.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = tokio::spawn(async move {
            b2.call_tool(params("slow", "work"), &CallContext::test(), CancellationToken::new())
                .await
        });

        let (r1, r2) = tokio::join!(first, second);
        let r1 = r1.unwrap();
        let r2 = r2.unwrap();

        // Exactly one Ok and one ConcurrencyCap, regardless of spawn ordering.
        let (ok, err) = match (r1, r2) {
            (Ok(v), Err(e)) => (v, e),
            (Err(e), Ok(v)) => (v, e),
            other => panic!("expected one Ok and one Err, got {other:?}"),
        };
        assert!(!ok.is_error);
        assert!(
            matches!(
                err,
                McpError::Policy(PolicyError::ConcurrencyCap { max: 1, .. })
            ),
            "expected Policy(ConcurrencyCap{{max:1}}), got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_aborts_in_flight_call() {
        // M2-B5: cancelling the supplied token should abort the broker
        // call within bounded time (well below the policy timeout). Without
        // this the user waits the full call_timeout for builtin servers
        // that don't observe the token themselves.
        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("napper")
                .with_tool("sleep")
                .on_call(|_p| async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(KernelToolResult::text("done"))
                }),
        );
        broker
            .register(
                server,
                InstancePolicy {
                    call_timeout: Duration::from_secs(60),
                    max_result_bytes: 1024,
                    max_concurrency: 4,
                },
            )
            .await
            .unwrap();

        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        // Cancel after 50ms.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel2.cancel();
        });

        let start = std::time::Instant::now();
        let err = broker
            .call_tool(params("napper", "sleep"), &CallContext::test(), cancel)
            .await
            .unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            matches!(err, McpError::Cancelled),
            "expected Cancelled, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "cancel should land well under 500ms, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn policy_timeout_fires() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("napper")
                .with_tool("sleep")
                .on_call(|_p| async {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    Ok(KernelToolResult::text("done"))
                }),
        );
        broker
            .register(
                server,
                InstancePolicy {
                    call_timeout: Duration::from_millis(50),
                    max_result_bytes: 1024,
                    max_concurrency: 4,
                },
            )
            .await
            .unwrap();

        let err = broker
            .call_tool(
                params("napper", "sleep"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                McpError::Policy(PolicyError::Timeout { timeout_ms: 50, .. })
            ),
            "expected Policy(Timeout{{timeout_ms:50}}), got {err:?}"
        );
    }

    #[tokio::test]
    async fn policy_result_too_large_truncates() {
        // M3-D4 (head+tail revision): oversized results truncate in place
        // with a middle-elision marker instead of erroring. The model gets
        // both the head AND the tail — compiler/test output puts errors and
        // the summary line at the END, so a prefix-only truncation (the old
        // behaviour) threw away exactly the part that matters.
        let broker = Arc::new(Broker::new());
        // Distinguishable head/tail regions: all 'A' at the start, all 'Z'
        // at the end, so we can assert both survive independently.
        let content = format!("{}{}", "A".repeat(1000), "Z".repeat(1000));
        let server = Arc::new(
            MockServer::new("chatty")
                .with_tool("say")
                .on_call(move |_p| {
                    let content = content.clone();
                    async move { Ok(KernelToolResult::text(content)) }
                }),
        );
        broker
            .register(
                server,
                InstancePolicy {
                    call_timeout: Duration::from_secs(5),
                    max_result_bytes: 300,
                    max_concurrency: 4,
                },
            )
            .await
            .unwrap();

        let result = broker
            .call_tool(
                params("chatty", "say"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("oversized result should still succeed (truncated)");

        use crate::mcp::ToolContent;
        let combined: String = result
            .content
            .iter()
            .map(|c| match c {
                ToolContent::Text(s) => s.clone(),
                ToolContent::Json(v) => v.to_string(),
            })
            .collect();
        assert!(
            combined.contains("\n[cut: ") && combined.contains(" bytes, over the 300-byte result limit]\n"),
            "middle-elision marker missing, got: {combined:?}"
        );
        assert!(
            combined.starts_with("AAA"),
            "head preserved before marker, got: {combined:?}"
        );
        assert!(
            combined.ends_with("ZZZ"),
            "tail preserved after marker — this is the whole point of head+tail \
             over tail-drop; got: {combined:?}"
        );
        assert!(
            combined.len() <= 300,
            "must fit inside budget, got {} bytes: {combined:?}",
            combined.len()
        );
        assert!(
            !result.is_error,
            "truncation must not flip is_error — model still gets data"
        );
    }

    /// An oversize `shell` envelope must stay parseable. This is the whole
    /// reason a JSON body gets its own truncation path: cutting the
    /// serialization head+tail leaves the model text it cannot read, losing
    /// the exit code and status along with the output that overflowed.
    #[test]
    fn oversize_json_body_stays_parseable_and_keeps_every_key() {
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};

        let mut env = ShellEnvelope::new(ShellStatus::Error);
        env.stdout = "x".repeat(50_000);
        env.stderr = "e".repeat(4_000);
        env.exit_code = Some(42);
        let value = env.to_value();
        let mut result = KernelToolResult {
            is_error: true,
            content: vec![crate::mcp::ToolContent::Json(value.clone())],
            structured: Some(value),
        };

        truncate_result_to_budget(&mut result, 2_000);

        let body = match result.content.as_slice() {
            [crate::mcp::ToolContent::Json(v)] => v.clone(),
            other => panic!("a JSON body must stay JSON, got {other:?}"),
        };
        assert!(
            body.to_string().len() <= 2_000,
            "must fit the budget, got {} bytes",
            body.to_string().len()
        );
        let obj = body.as_object().expect("still an object");
        for key in ShellEnvelope::KEYS {
            assert!(obj.contains_key(*key), "truncation dropped key {key}");
        }
        assert_eq!(
            obj["exit_code"], 42,
            "the exit code must survive truncation — it is how failure is detected"
        );
        assert_eq!(obj["status"], "error");
        assert!(
            obj["stdout"].as_str().expect("stdout is a string").len() < 50_000,
            "the overflowing output is what truncation should take"
        );
        assert_eq!(
            result.structured.as_ref().expect("structured mirrors the body"),
            &body,
            "structured and the model-facing body are one value here"
        );
    }

    /// A body that IS its structured payload is one payload. Counting it
    /// twice tripped truncation at half the configured `max_result_bytes`.
    #[test]
    fn a_mirrored_payload_is_measured_once() {
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};

        let mut env = ShellEnvelope::new(ShellStatus::Done);
        env.stdout = "x".repeat(1_000);
        env.exit_code = Some(0);
        let value = env.to_value();
        let one = value.to_string().len();

        let mirrored = KernelToolResult {
            is_error: false,
            content: vec![crate::mcp::ToolContent::Json(value.clone())],
            structured: Some(value.clone()),
        };
        assert_eq!(
            estimate_result_size(&mirrored),
            one,
            "the body and its structured mirror are one payload"
        );

        // A result whose structured payload is genuinely a SECOND thing is
        // still counted as two — the fix must not hide real size.
        let distinct = KernelToolResult {
            is_error: false,
            content: vec![crate::mcp::ToolContent::Json(value.clone())],
            structured: Some(serde_json::json!({"different": true})),
        };
        assert!(
            estimate_result_size(&distinct) > one,
            "a distinct structured payload still adds to the size"
        );
    }

    /// Property check for the JSON path: whatever the budget, the emitted
    /// body parses and fits, or the result fell back to text.
    #[test]
    fn shrunk_json_never_exceeds_budget_or_falls_back_to_text() {
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};

        for out_len in [0usize, 10, 1_000, 100_000] {
            for budget in [0usize, 1, 50, 200, 500, 5_000, 200_000] {
                let mut env = ShellEnvelope::new(ShellStatus::Done);
                env.stdout = "z".repeat(out_len);
                env.exit_code = Some(0);
                let value = env.to_value();
                let mut result = KernelToolResult {
                    is_error: false,
                    content: vec![crate::mcp::ToolContent::Json(value.clone())],
                    structured: Some(value),
                };
                truncate_result_to_budget(&mut result, budget);
                let combined: String = result
                    .content
                    .iter()
                    .map(|c| match c {
                        crate::mcp::ToolContent::Text(s) => s.clone(),
                        crate::mcp::ToolContent::Json(v) => v.to_string(),
                    })
                    .collect();
                assert!(
                    combined.len() <= budget.max(combined.len().min(0)) || combined.len() <= budget,
                    "out_len={out_len} budget={budget}: emitted {} bytes",
                    combined.len()
                );
                // A JSON body that survived as JSON must parse.
                if let [crate::mcp::ToolContent::Json(v)] = result.content.as_slice() {
                    assert!(v.is_object(), "out_len={out_len} budget={budget}");
                    assert!(
                        combined.len() <= budget,
                        "out_len={out_len} budget={budget}: JSON body over budget"
                    );
                }
            }
        }
    }

    #[test]
    fn truncate_result_to_budget_never_exceeds_budget() {
        // Property check across the early-return, normal, and degenerate
        // (budget < marker) branches: the emitted result must never be
        // larger than the requested budget, regardless of content shape.
        for content_len in [0usize, 1, 50, 299, 300, 301, 1000, 50_000] {
            for budget in [0usize, 1, 10, 50, 90, 100, 300, 1000, 50_000] {
                let content = "q".repeat(content_len);
                let mut result = KernelToolResult::text(content);
                truncate_result_to_budget(&mut result, budget);
                let combined: String = result
                    .content
                    .iter()
                    .map(|c| match c {
                        crate::mcp::ToolContent::Text(s) => s.clone(),
                        crate::mcp::ToolContent::Json(v) => v.to_string(),
                    })
                    .collect();
                assert!(
                    combined.len() <= budget,
                    "content_len={content_len} budget={budget}: emitted {} bytes > budget",
                    combined.len()
                );
                assert!(result.structured.is_none());
            }
        }
    }

    #[test]
    fn truncate_result_to_budget_degenerate_budget_smaller_than_marker() {
        // Budget too small to hold even the marker text — must not panic
        // and must still produce valid UTF-8 (falls out of the type system
        // here, but the char-boundary cut on the marker itself is the part
        // that could otherwise panic).
        let mut result = KernelToolResult::text("x".repeat(10_000));
        truncate_result_to_budget(&mut result, 10);
        let combined: String = result
            .content
            .iter()
            .map(|c| match c {
                crate::mcp::ToolContent::Text(s) => s.clone(),
                crate::mcp::ToolContent::Json(v) => v.to_string(),
            })
            .collect();
        assert!(combined.len() <= 10, "got {combined:?}");

        // budget == 0 is the extreme case of the same branch.
        let mut result0 = KernelToolResult::text("x".repeat(10_000));
        truncate_result_to_budget(&mut result0, 0);
        assert!(
            result0
                .content
                .iter()
                .map(|c| match c {
                    crate::mcp::ToolContent::Text(s) => s.len(),
                    crate::mcp::ToolContent::Json(v) => v.to_string().len(),
                })
                .sum::<usize>()
                == 0
        );
    }

    #[test]
    fn truncate_result_to_budget_content_one_byte_over_budget() {
        // Slightly-over-budget content still goes through the marker-based
        // path (the fixed marker overhead applies regardless of how little
        // was actually elided — inherited from the previous footer-based
        // implementation, not a new regression) but must still be correct:
        // no panic, valid, and internally consistent about what it kept.
        let budget = 500;
        let content = "y".repeat(budget + 1);
        let mut result = KernelToolResult::text(content);
        truncate_result_to_budget(&mut result, budget);
        let combined: String = result
            .content
            .iter()
            .map(|c| match c {
                crate::mcp::ToolContent::Text(s) => s.clone(),
                crate::mcp::ToolContent::Json(v) => v.to_string(),
            })
            .collect();
        assert!(combined.len() <= budget);
        assert!(combined.contains("[cut: "));
    }

    #[test]
    fn truncate_result_to_budget_preserves_whole_multibyte_head_and_tail_chars() {
        // Japanese runs at both ends of the content, ASCII filler in the
        // middle. If the head/tail cuts ever land mid-character without the
        // char-boundary rounding, this panics (Rust rejects non-boundary
        // `&str` slicing) — that panic IS the failure signal this test
        // exists to catch.
        let content = format!("{}{}{}", "あ".repeat(50), "x".repeat(3000), "い".repeat(50));
        let mut result = KernelToolResult::text(content);
        truncate_result_to_budget(&mut result, 400);
        let combined: String = result
            .content
            .iter()
            .map(|c| match c {
                crate::mcp::ToolContent::Text(s) => s.clone(),
                crate::mcp::ToolContent::Json(v) => v.to_string(),
            })
            .collect();
        assert!(
            combined.starts_with('あ'),
            "head should start with a whole multi-byte char, got: {:?}",
            &combined[..combined.len().min(30)]
        );
        assert!(
            combined.ends_with('い'),
            "tail should end with a whole multi-byte char, got: {:?}",
            &combined[combined.len().saturating_sub(30)..]
        );
        assert!(combined.contains("-byte result limit]"), "{combined}");
    }

    #[test]
    fn truncate_result_to_budget_multibyte_sweep_never_panics() {
        // Fuzz-ish sweep: dense multi-byte runs at both ends, swept across
        // many budgets, so the head/tail cut is overwhelmingly likely to
        // land mid-character for *some* budget in the range if the
        // char-boundary rounding has an off-by-one.
        let head_run = "あ".repeat(300); // 900 bytes
        let filler = "x".repeat(4000);
        let tail_run = "い".repeat(300); // 900 bytes
        let content = format!("{head_run}{filler}{tail_run}");

        for budget in (80..2000).step_by(7) {
            let mut result = KernelToolResult::text(content.clone());
            truncate_result_to_budget(&mut result, budget);
            let combined: String = result
                .content
                .iter()
                .map(|c| match c {
                    crate::mcp::ToolContent::Text(s) => s.clone(),
                    crate::mcp::ToolContent::Json(v) => v.to_string(),
                })
                .collect();
            assert!(!combined.is_empty(), "budget {budget}: must emit something");
            assert!(combined.len() <= budget, "budget {budget}: exceeded");
        }
    }

    #[tokio::test]
    async fn tool_not_found_propagates_verbatim() {
        // Broker is a passthrough for server-layer errors — it must not
        // remap or swallow ToolNotFound coming out of call_tool.
        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("picky").with_tool("real").on_call(|p| async move {
                Err(McpError::ToolNotFound {
                    instance: InstanceId::new("picky"),
                    tool: p.tool,
                })
            }),
        );
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let err = broker
            .call_tool(
                params("picky", "missing"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        match err {
            McpError::ToolNotFound { instance, tool } => {
                assert_eq!(instance.as_str(), "picky");
                assert_eq!(tool, "missing");
            }
            other => panic!("expected ToolNotFound, got {other:?}"),
        }

        // Sanity: a successful call still passes through the same pipeline.
        let ok_server = Arc::new(
            MockServer::new("ok").with_tool("greet").on_call(|_p| async {
                Ok(KernelToolResult {
                    is_error: false,
                    content: vec![ToolContent::Text("hi".into())],
                    structured: None,
                })
            }),
        );
        broker
            .register(ok_server, InstancePolicy::default())
            .await
            .unwrap();
        let ok = broker
            .call_tool(
                params("ok", "greet"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert!(matches!(ok.content.first(), Some(ToolContent::Text(s)) if s == "hi"));
    }

    // ═════════════════════════════════════════════════════════════════════
    // Notification emission: ToolAdded, ToolRemoved, and Coalesced blocks
    // ═════════════════════════════════════════════════════════════════════

    use crate::block_store::{SharedBlockStore, shared_block_store};
    use crate::mcp::binding::ContextToolBinding;
    use crate::mcp::coalescer::{CoalescePolicy, NotificationCoalescer};
    use crate::DocumentKind;
    use kaijutsu_types::{BlockFilter, ContextId, PrincipalId};
    use tokio::time::sleep;

    /// Build a broker wired to a fresh in-memory block store + one bound
    /// context. Returns `(broker, store, context_id)`.
    async fn wired_broker() -> (Arc<Broker>, SharedBlockStore, ContextId) {
        let broker = Arc::new(Broker::new());
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::File, Some("rust".into()))
            .unwrap();
        broker.set_documents(store.clone()).await;
        (broker, store, ctx)
    }

    async fn wire_runtime_owner(
        broker: &Arc<Broker>,
        name: &str,
    ) -> (Arc<crate::Kernel>, Arc<crate::kj::KjDispatcher>) {
        use crate::drift::shared_drift_router;
        use crate::kj::KjDispatcher;

        let kernel = Arc::new(crate::Kernel::new_ephemeral(name).await);
        let kernel_db = kernel
            .blocks()
            .db()
            .expect("new_ephemeral wires a persistent KernelDb")
            .clone();
        let dispatcher = Arc::new(KjDispatcher::new(
            shared_drift_router(),
            kernel.blocks().clone(),
            kernel_db,
            kernel.clone(),
        ));
        dispatcher.set_self_arc();
        broker.set_kernel(&kernel).await;
        broker.set_kj_dispatcher(&dispatcher).await;
        (kernel, dispatcher)
    }

    async fn bind(broker: &Arc<Broker>, ctx: ContextId, instance: &str) {
        let binding = ContextToolBinding::with_instances(vec![InstanceId::new(instance)]);
        broker.set_binding(ctx, binding).await.unwrap();
    }

    fn notifications_in(store: &SharedBlockStore, ctx: ContextId) -> Vec<NotificationPayload> {
        let filter = BlockFilter {
            kinds: vec![kaijutsu_types::BlockKind::Notification],
            ..Default::default()
        };
        store
            .query_blocks(ctx, &filter)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|b| b.notification.clone())
            .collect()
    }

    /// Exit criterion #1: register → ToolAdded block in bound context.
    #[tokio::test]
    async fn register_emits_tool_added_into_bound_context() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("ping"));
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let notifs = notifications_in(&store, ctx);
        assert_eq!(notifs.len(), 1, "expected exactly one notification block");
        assert_eq!(
            notifs[0].kind,
            kaijutsu_types::NotificationKind::ToolAdded
        );
        assert_eq!(notifs[0].tools, vec!["ping".to_string()]);
        assert_eq!(notifs[0].instance, "svc");
    }

    /// D-38: register_silently suppresses synthetic ToolAdded.
    #[tokio::test]
    async fn register_silently_suppresses_synthetic_tool_added() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("ping"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        assert!(
            notifications_in(&store, ctx).is_empty(),
            "silent register should emit zero notification blocks"
        );
    }

    /// Exit criterion #3: unregister emits ToolRemoved + future calls error.
    #[tokio::test]
    async fn unregister_emits_tool_removed_and_future_call_errors() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "ephemeral").await;
        let server = Arc::new(MockServer::new("ephemeral").with_tool("ping"));
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();
        // Confirm the register emitted a ToolAdded.
        assert_eq!(notifications_in(&store, ctx).len(), 1);

        // First call succeeds.
        broker
            .call_tool(
                params("ephemeral", "ping"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("first call should succeed");

        broker
            .unregister(&InstanceId::new("ephemeral"))
            .await
            .unwrap();

        let notifs = notifications_in(&store, ctx);
        assert!(
            notifs.iter().any(|n| n.kind
                == kaijutsu_types::NotificationKind::ToolRemoved
                && n.tools.iter().any(|t| t == "ping")),
            "expected a ToolRemoved notification for 'ping', got {:?}",
            notifs
        );

        // Subsequent call errors.
        let err = broker
            .call_tool(
                params("ephemeral", "ping"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, McpError::InstanceNotFound(_)),
            "expected InstanceNotFound after unregister, got {err:?}"
        );
    }

    /// Defect 2: `unregister` used to only drop the instance from the
    /// registry map. The underlying `Arc<dyn McpServerLike>` — and for
    /// `ExternalMcpServer`, the child process it wraps — only actually went
    /// away once every clone of that `Arc` was dropped, which could be much
    /// later (or never, if something else kept a reference) rather than at
    /// `unregister` time. On `kj mcp reload`, that meant a removed server's
    /// subprocess kept running until the last `Arc` happened to drop —
    /// dropping merely closes stdin/stdout, and many MCP servers don't exit
    /// on EOF, so the process could leak indefinitely. `unregister` must
    /// explicitly call `shutdown()` rather than relying on `Drop`.
    #[tokio::test]
    async fn unregister_shuts_down_the_server() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = MockServer::new("svc").with_tool("ping");
        let shutdown_calls = server.shutdown_counter();
        broker.register(Arc::new(server), InstancePolicy::default()).await.unwrap();

        assert_eq!(
            shutdown_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "shutdown must not fire just from registering"
        );

        broker.unregister(&InstanceId::new("svc")).await.unwrap();

        assert_eq!(
            shutdown_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "unregister must explicitly shut the server down, not just drop its Arc"
        );
    }

    /// Defect 2, ordering half: `unregister` must not block on (or be
    /// broken by) a call that's already in flight against the same
    /// instance. `resolve_instance` hands an in-flight call its own `Arc`
    /// clone before `unregister` ever runs, so `unregister`'s `shutdown()`
    /// call — which acts on a *different* clone of the same `Arc` — races
    /// it. The in-flight call finishing on its own (never hanging) and
    /// `unregister` returning promptly (never waiting on it) are both
    /// required; CLAUDE.md accepts the call failing loudly as a side effect
    /// of that race, just never a silent hang.
    #[tokio::test]
    async fn unregister_does_not_hang_with_a_call_in_flight() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("napper").with_tool("sleep").on_call(|_p| async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(KernelToolResult::text("done"))
        }));
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let broker_for_call = broker.clone();
        let call_task = tokio::spawn(async move {
            broker_for_call
                .call_tool(params("napper", "sleep"), &CallContext::test(), CancellationToken::new())
                .await
        });

        // Give the call a moment to resolve the instance (clone its own
        // `Arc`) and enter its sleep before we race `unregister` against it.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let unregister_result = tokio::time::timeout(
            Duration::from_secs(2),
            broker.unregister(&InstanceId::new("napper")),
        )
        .await
        .expect("unregister must not hang while a call is in flight");
        assert!(unregister_result.is_ok(), "{unregister_result:?}");

        // The in-flight call must also resolve on its own — not hang
        // forever because unregister tore something out from under it.
        let call_result = tokio::time::timeout(Duration::from_secs(2), call_task)
            .await
            .expect("in-flight call must not hang past unregister")
            .expect("call task must not panic");
        // Succeeding or failing loudly are both fine here (this mock's
        // `shutdown()` doesn't touch anything the in-flight call reads) —
        // only a hang or a panic would indicate unregister broke it.
        let _ = call_result;
    }

    /// Exit criterion #4: Log burst produces one Coalesced summary block.
    #[tokio::test]
    async fn log_burst_coalesces_to_one_summary_block() {
        // Custom coalescer with a tight window and small cap so 25 Logs
        // become 20 passthrough + 1 coalesced summary.
        let broker = Arc::new({
            let b = Broker::new();
            // Replace the coalescer with a test-tuned one via a private
            // mut-swap. The public API is `new(CoalescePolicy::default())`;
            // we build the broker, then mutate.
            b
        });
        // Overwrite coalescer with tight policy via Arc-swap-like trick: new
        // broker with desired policy and move documents/bindings onto it.
        // Easier: construct a fresh broker with overridden coalescer.
        // Since Broker::new() doesn't take a policy, add the policy via the
        // coalescer's public `policy()` — no mutation. Instead, drop this
        // broker and build one with a hand-built coalescer.
        drop(broker);

        let broker = Arc::new({
            let (notif_tx, _) = broadcast::channel(NOTIF_CAPACITY);
            Broker {
                instances: RwLock::new(HashMap::new()),
                bindings: RwLock::new(HashMap::new()),
                policies: RwLock::new(HashMap::new()),
                semaphores: RwLock::new(HashMap::new()),
                hooks: RwLock::new(HookTables::default()),
                coalescer: Arc::new(NotificationCoalescer::new(CoalescePolicy {
                    window: Duration::from_millis(100),
                    max_in_window: 20,
                    hard_drop_after: None,
                    per_kind_override: HashMap::new(),
                })),
                notif_tx,
                documents: RwLock::new(None),
                pump_handles: Mutex::new(HashMap::new()),
                flush_timers: Mutex::new(HashMap::new()),
                tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                resource_parents: Mutex::new(HashMap::new()),
                builtin_hooks: BuiltinHookRegistry::new(),
                kernel: RwLock::new(None),
                kj_dispatcher: RwLock::new(None),
                enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
                db: RwLock::new(None),
                external_mcp_failures: RwLock::new(None),
            }
        });
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::File, Some("rust".into()))
            .unwrap();
        broker.set_documents(store.clone()).await;

        bind(&broker, ctx, "chatty").await;
        let server = Arc::new(MockServer::new("chatty").with_tool("talk"));
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        // Push 25 Log events; first 20 pass through, 5 get coalesced.
        for i in 0..25 {
            let _ = tx.send(ServerNotification::Log {
                level: LogLevel::Info,
                message: format!("event {i}"),
                tool: None,
            });
        }

        // Wait for pump + flush timer.
        sleep(Duration::from_millis(250)).await;

        let notifs = notifications_in(&store, ctx);
        let logs = notifs
            .iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::Log)
            .count();
        let coalesced: Vec<&NotificationPayload> = notifs
            .iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::Coalesced)
            .collect();
        assert!(
            logs >= 20,
            "expected at least 20 pass-through Log blocks, got {logs}"
        );
        assert_eq!(
            coalesced.len(),
            1,
            "expected exactly one Coalesced summary, got {}: {:?}",
            coalesced.len(),
            coalesced
        );
        assert_eq!(
            coalesced[0].count,
            Some(5),
            "Coalesced summary should collapse 5 events"
        );
    }

    /// D-35: ToolsChanged is diffed per-instance (one ToolAdded block per
    /// instance listing all new tools, one ToolRemoved block per instance
    /// listing all gone tools).
    #[tokio::test]
    async fn tools_changed_emits_per_instance_diff() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(
            MockServer::new("svc")
                .with_tool("a")
                .with_tool("b"),
        );
        let tx = server.sender();
        // register_silently to keep the fixture clean: ignore the bootstrap
        // ToolAdded blocks for 'a' and 'b'.
        broker
            .register_silently(server.clone(), InstancePolicy::default())
            .await
            .unwrap();
        assert!(notifications_in(&store, ctx).is_empty());

        // Swap advertised tools to ["a", "c"].
        server.set_tools(&["a", "c"]);
        let _ = tx.send(ServerNotification::ToolsChanged);

        // Wait for the pump to process.
        for _ in 0..10 {
            sleep(Duration::from_millis(20)).await;
            let n = notifications_in(&store, ctx);
            if n.len() >= 2 {
                break;
            }
        }
        let notifs = notifications_in(&store, ctx);
        assert!(
            notifs.iter().any(|n| n.kind
                == kaijutsu_types::NotificationKind::ToolAdded
                && n.tools.iter().any(|t| t == "c")),
            "expected ToolAdded listing 'c', got {notifs:?}"
        );
        assert!(
            notifs.iter().any(|n| n.kind
                == kaijutsu_types::NotificationKind::ToolRemoved
                && n.tools.iter().any(|t| t == "b")),
            "expected ToolRemoved listing 'b', got {notifs:?}"
        );
        // 'a' should not show up in either direction (unchanged).
        assert!(
            !notifs.iter().any(|n| n.tools.iter().any(|t| t == "a")),
            "'a' was unchanged; no diff block expected, got {notifs:?}"
        );
    }

    /// A tool that keeps its name but changes its schema is reported as
    /// `ToolChanged` with the full new definition; unchanged tools are silent.
    #[tokio::test]
    async fn tools_changed_reports_schema_change_with_full_definition() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("a").with_tool("b"));
        let tx = server.sender();
        broker
            .register_silently(server.clone(), InstancePolicy::default())
            .await
            .unwrap();

        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        });
        server.set_tool_def("a", "reads a path", schema.clone());
        let _ = tx.send(ServerNotification::ToolsChanged);

        for _ in 0..10 {
            sleep(Duration::from_millis(20)).await;
            if !notifications_in(&store, ctx).is_empty() {
                break;
            }
        }
        let notifs = notifications_in(&store, ctx);
        assert_eq!(notifs.len(), 1, "only the changed tool is reported: {notifs:?}");
        let n = &notifs[0];
        assert_eq!(n.kind, kaijutsu_types::NotificationKind::ToolChanged);
        assert_eq!(n.tools, vec!["a".to_string()]);
        let detail = n.detail.as_deref().expect("changed tool carries its definition");
        assert!(detail.contains("reads a path"), "description missing: {detail}");
        assert!(detail.contains("\"required\""), "schema missing: {detail}");
        assert!(!detail.contains("\"b\""), "unchanged tool leaked: {detail}");
    }

    /// A restart whose server advertises the same tools reads as one event,
    /// not as every tool removed and then added.
    #[tokio::test]
    async fn restart_with_identical_tools_is_one_unchanged_notice() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let first = Arc::new(MockServer::new("svc").with_tool("a").with_tool("b"));
        broker
            .register_silently(first, InstancePolicy::default())
            .await
            .unwrap();

        let id = InstanceId::new("svc");
        broker.unregister_for_restart(&id).await.unwrap();
        let second = Arc::new(MockServer::new("svc").with_tool("a").with_tool("b"));
        broker
            .register(second, InstancePolicy::default())
            .await
            .unwrap();

        let notifs = notifications_in(&store, ctx);
        assert_eq!(notifs.len(), 1, "expected a single restart notice: {notifs:?}");
        assert_eq!(notifs[0].kind, kaijutsu_types::NotificationKind::Log);
        let detail = notifs[0].detail.as_deref().unwrap_or_default();
        assert!(detail.contains("restarted"), "{detail}");
        assert!(detail.contains("unchanged"), "{detail}");
    }

    /// A restart reports only what differs: added, removed, and changed tools.
    #[tokio::test]
    async fn restart_reports_only_the_delta() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let first = Arc::new(MockServer::new("svc").with_tool("keep").with_tool("gone").with_tool("edit"));
        broker
            .register_silently(first, InstancePolicy::default())
            .await
            .unwrap();

        let id = InstanceId::new("svc");
        broker.unregister_for_restart(&id).await.unwrap();
        let second = Arc::new(MockServer::new("svc").with_tool("keep").with_tool("edit").with_tool("new"));
        second.set_tool_def("edit", "edits", json!({ "type": "object", "required": ["x"] }));
        broker
            .register(second, InstancePolicy::default())
            .await
            .unwrap();

        let notifs = notifications_in(&store, ctx);
        let by_kind = |k| notifs.iter().filter(|n| n.kind == k).collect::<Vec<_>>();
        let added = by_kind(kaijutsu_types::NotificationKind::ToolAdded);
        let removed = by_kind(kaijutsu_types::NotificationKind::ToolRemoved);
        let changed = by_kind(kaijutsu_types::NotificationKind::ToolChanged);
        assert_eq!(added.len(), 1, "{notifs:?}");
        assert_eq!(added[0].tools, vec!["new".to_string()]);
        assert_eq!(removed.len(), 1, "{notifs:?}");
        assert_eq!(removed[0].tools, vec!["gone".to_string()]);
        assert_eq!(changed.len(), 1, "{notifs:?}");
        assert_eq!(changed[0].tools, vec!["edit".to_string()]);
        assert!(
            !notifs.iter().any(|n| n.tools.iter().any(|t| t == "keep")),
            "unchanged tool reported: {notifs:?}"
        );
    }

    #[tokio::test]
    /// Phase 3 (D-44): ResourceUpdated without a live subscription emits
    /// nothing. The flush body walks `subscriptions`, finds no matching
    /// `(ctx, instance, uri)` entry, and returns silently. Locks the
    /// "subscription is the trigger, not the notification" contract.
    async fn resource_updated_without_subscription_emits_nothing() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        for _ in 0..3 {
            let _ = tx.send(ServerNotification::ResourceUpdated {
                uri: "file:///whatever".into(),
            });
        }
        sleep(Duration::from_millis(700)).await;
        assert!(
            notifications_in(&store, ctx).is_empty(),
            "no Notification blocks — no subscription exists",
        );
        let filter = BlockFilter {
            kinds: vec![kaijutsu_types::BlockKind::Resource],
            ..Default::default()
        };
        assert!(
            store.query_blocks(ctx, &filter).unwrap().is_empty(),
            "no Resource blocks either — no subscription exists",
        );
    }

    /// D-39 / R2: the flush timer is aborted on unregister so no orphan
    /// Coalesced block fires after teardown.
    #[tokio::test]
    async fn flush_timer_aborts_on_unregister() {
        let broker = Arc::new({
            let (notif_tx, _) = broadcast::channel(NOTIF_CAPACITY);
            Broker {
                instances: RwLock::new(HashMap::new()),
                bindings: RwLock::new(HashMap::new()),
                policies: RwLock::new(HashMap::new()),
                semaphores: RwLock::new(HashMap::new()),
                hooks: RwLock::new(HookTables::default()),
                coalescer: Arc::new(NotificationCoalescer::new(CoalescePolicy {
                    window: Duration::from_millis(500),
                    max_in_window: 2,
                    hard_drop_after: None,
                    per_kind_override: HashMap::new(),
                })),
                notif_tx,
                documents: RwLock::new(None),
                pump_handles: Mutex::new(HashMap::new()),
                flush_timers: Mutex::new(HashMap::new()),
                tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                resource_parents: Mutex::new(HashMap::new()),
                builtin_hooks: BuiltinHookRegistry::new(),
                kernel: RwLock::new(None),
                kj_dispatcher: RwLock::new(None),
                enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
                db: RwLock::new(None),
                external_mcp_failures: RwLock::new(None),
            }
        });
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::File, Some("rust".into()))
            .unwrap();
        broker.set_documents(store.clone()).await;
        bind(&broker, ctx, "chatty").await;
        let server = Arc::new(MockServer::new("chatty").with_tool("t"));
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        // Trip the coalescer window: 2 passthrough + 2 coalesced.
        for i in 0..4 {
            let _ = tx.send(ServerNotification::Log {
                level: LogLevel::Info,
                message: format!("m{i}"),
                tool: None,
            });
        }
        // Give the pump time to observe and schedule the flush timer,
        // but less than the 500ms window.
        sleep(Duration::from_millis(50)).await;
        // Unregister immediately — the pending flush timer should be
        // aborted, so no Coalesced block should ever appear.
        broker
            .unregister(&InstanceId::new("chatty"))
            .await
            .unwrap();

        // Wait past the original window.
        sleep(Duration::from_millis(700)).await;
        let notifs = notifications_in(&store, ctx);
        let coalesced = notifs
            .iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::Coalesced)
            .count();
        assert_eq!(
            coalesced, 0,
            "unregister should have aborted the flush timer; got {coalesced} orphan Coalesced blocks in {notifs:?}"
        );
    }

    // ── Resource dispatch and subscription lifecycle ───────

    use crate::mcp::KernelResource;
    use crate::mcp::KernelResourceContents;
    use crate::mcp::KernelResourceList;
    use crate::mcp::KernelReadResource;
    use std::collections::HashSet as StdHashSet;

    /// Test fake that implements the resource surface on top of `MockServer`.
    /// Tests push resources/contents into interior-mutable fields; the server
    /// returns them on read. `read_fails` makes `read_resource` return an
    /// error to exercise the D-43 failure path.
    struct ResourceMock {
        id: InstanceId,
        resources: std::sync::Mutex<Vec<KernelResource>>,
        contents: std::sync::Mutex<
            std::collections::HashMap<String, KernelResourceContents>,
        >,
        subscribed: std::sync::Mutex<StdHashSet<String>>,
        unsubscribed: std::sync::Mutex<Vec<String>>,
        read_fails: std::sync::Mutex<bool>,
        /// Incremented every time `read_resource` is called. Used by the
        /// N+1-reads regression test to assert flush-side fan-out.
        read_count: std::sync::atomic::AtomicUsize,
        /// `unsubscribe` answers with an error while set.
        unsubscribe_fails: std::sync::atomic::AtomicBool,
        /// `unsubscribe` never answers while set.
        unsubscribe_hangs: std::sync::atomic::AtomicBool,
        notif_tx: broadcast::Sender<ServerNotification>,
    }

    impl ResourceMock {
        fn new(id: &str) -> Self {
            let (notif_tx, _) = broadcast::channel(64);
            Self {
                id: InstanceId::new(id),
                resources: std::sync::Mutex::new(Vec::new()),
                contents: std::sync::Mutex::new(std::collections::HashMap::new()),
                subscribed: std::sync::Mutex::new(StdHashSet::new()),
                unsubscribed: std::sync::Mutex::new(Vec::new()),
                read_fails: std::sync::Mutex::new(false),
                read_count: std::sync::atomic::AtomicUsize::new(0),
                unsubscribe_fails: std::sync::atomic::AtomicBool::new(false),
                unsubscribe_hangs: std::sync::atomic::AtomicBool::new(false),
                notif_tx,
            }
        }

        fn read_count(&self) -> usize {
            self.read_count.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn with_text_resource(self, uri: &str, text: &str) -> Self {
            self.resources.lock().unwrap().push(KernelResource {
                instance: self.id.clone(),
                uri: uri.to_string(),
                name: uri.to_string(),
                description: None,
                mime_type: Some("text/plain".to_string()),
                size: Some(text.len() as u64),
            });
            self.contents.lock().unwrap().insert(
                uri.to_string(),
                KernelResourceContents::Text {
                    uri: uri.to_string(),
                    mime_type: Some("text/plain".to_string()),
                    text: text.to_string(),
                },
            );
            self
        }

        fn sender(&self) -> broadcast::Sender<ServerNotification> {
            self.notif_tx.clone()
        }

        fn make_read_fail(&self, v: bool) {
            *self.read_fails.lock().unwrap() = v;
        }

        fn was_subscribed(&self, uri: &str) -> bool {
            self.subscribed.lock().unwrap().contains(uri)
        }

        fn unsubscribed_uris(&self) -> Vec<String> {
            self.unsubscribed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl McpServerLike for ResourceMock {
        fn instance_id(&self) -> &InstanceId {
            &self.id
        }
        async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![])
        }
        async fn call_tool(
            &self,
            _params: KernelCallParams,
            _ctx: &CallContext,
            _cancel: CancellationToken,
        ) -> McpResult<KernelToolResult> {
            Ok(KernelToolResult::default())
        }
        fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
            self.notif_tx.subscribe()
        }
        async fn list_resources(&self, _ctx: &CallContext) -> McpResult<KernelResourceList> {
            Ok(KernelResourceList {
                resources: self.resources.lock().unwrap().clone(),
            })
        }
        async fn read_resource(
            &self,
            uri: &str,
            _ctx: &CallContext,
        ) -> McpResult<KernelReadResource> {
            self.read_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if *self.read_fails.lock().unwrap() {
                return Err(McpError::Protocol("simulated re-read failure".to_string()));
            }
            match self.contents.lock().unwrap().get(uri).cloned() {
                Some(c) => Ok(KernelReadResource { contents: vec![c] }),
                None => Err(McpError::Protocol(format!("no such uri: {uri}"))),
            }
        }
        async fn subscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
            self.subscribed.lock().unwrap().insert(uri.to_string());
            Ok(())
        }
        async fn unsubscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.unsubscribe_hangs.load(SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.unsubscribe_fails.load(SeqCst) {
                return Err(McpError::Protocol("simulated unsubscribe failure".to_string()));
            }
            self.subscribed.lock().unwrap().remove(uri);
            self.unsubscribed.lock().unwrap().push(uri.to_string());
            Ok(())
        }
    }

    /// A server that cannot be told about an unsubscribe must not keep the
    /// broker's row or parent block alive.
    #[tokio::test]
    async fn unsubscribe_clears_broker_state_when_the_server_errors() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        let id = InstanceId::new("res");
        broker.subscribe(&id, "file:///a", &call_ctx).await.unwrap();
        assert!(!broker.resource_parents.lock().await.is_empty());

        server.unsubscribe_fails.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = broker.unsubscribe(&id, "file:///a", &call_ctx).await;
        assert!(err.is_err(), "the server's error is still reported");

        assert!(
            broker.subscriptions.lock().await.get(&ctx).is_none_or(|set| set.is_empty()),
            "the subscription row must be gone"
        );
        assert!(
            broker.resource_parents.lock().await.is_empty(),
            "the parent block entry must be gone"
        );
    }

    /// Unregistering an instance whose subscriptions cannot be torn down
    /// waits once, not once per subscription.
    #[tokio::test(start_paused = true)]
    async fn unregister_bounds_the_wait_on_unresponsive_unsubscribes() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let mut mock = ResourceMock::new("res");
        for n in 0..4 {
            mock = mock.with_text_resource(&format!("file:///{n}"), "x");
        }
        let server = Arc::new(mock);
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        let id = InstanceId::new("res");
        for n in 0..4 {
            broker.subscribe(&id, &format!("file:///{n}"), &call_ctx).await.unwrap();
        }

        server.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT + Duration::from_secs(1), broker.unregister(&id))
            .await
            .expect("unregister must bound the wait on unsubscribes")
            .unwrap();
    }

    /// An external server whose tool list the test can change.
    #[derive(Clone, Default)]
    struct ChangingToolsServer {
        tools: Arc<std::sync::Mutex<Vec<String>>>,
        peer: Arc<std::sync::Mutex<Option<rmcp::service::Peer<rmcp::RoleServer>>>>,
    }

    impl rmcp::ServerHandler for ChangingToolsServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build();
            info
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl Future<Output = Result<rmcp::model::ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            *self.peer.lock().unwrap() = Some(context.peer.clone());
            let tools: Vec<rmcp::model::Tool> = self
                .tools
                .lock()
                .unwrap()
                .iter()
                .map(|name| {
                    let schema = json!({ "type": "object" }).as_object().cloned().unwrap();
                    rmcp::model::Tool::new(name.clone(), "a tool", schema)
                })
                .collect();
            std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(tools)))
        }
    }

    /// `tools/list_changed` from a real MCP server reaches the broker as a
    /// tool delta: the broker reads the new list, not the one from connect.
    #[tokio::test]
    async fn external_tools_list_changed_emits_a_delta() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "ext").await;
        let handler = ChangingToolsServer::default();
        *handler.tools.lock().unwrap() = vec!["a".into(), "b".into()];
        let (external, server_task) =
            crate::mcp::servers::ExternalMcpServer::connect_in_memory(InstanceId::new("ext"), handler.clone())
                .await;
        broker
            .register_silently(Arc::new(external), InstancePolicy::default())
            .await
            .unwrap();
        assert!(notifications_in(&store, ctx).is_empty());

        *handler.tools.lock().unwrap() = vec!["a".into(), "c".into()];
        let peer = handler.peer.lock().unwrap().clone().expect("the server saw a list request");
        peer.notify_tool_list_changed().await.expect("notify");

        for _ in 0..50 {
            sleep(Duration::from_millis(20)).await;
            if notifications_in(&store, ctx).len() >= 2 {
                break;
            }
        }
        let notifs = notifications_in(&store, ctx);
        assert!(
            notifs.iter().any(|n| n.kind == kaijutsu_types::NotificationKind::ToolAdded
                && n.tools.iter().any(|t| t == "c")),
            "expected ToolAdded listing 'c', got {notifs:?}"
        );
        assert!(
            notifs.iter().any(|n| n.kind == kaijutsu_types::NotificationKind::ToolRemoved
                && n.tools.iter().any(|t| t == "b")),
            "expected ToolRemoved listing 'b', got {notifs:?}"
        );
        server_task.abort();
    }

    fn resource_blocks_in(
        store: &SharedBlockStore,
        ctx: ContextId,
    ) -> Vec<kaijutsu_types::BlockSnapshot> {
        let filter = BlockFilter {
            kinds: vec![kaijutsu_types::BlockKind::Resource],
            ..Default::default()
        };
        store.query_blocks(ctx, &filter).unwrap_or_default()
    }

    /// Exit criterion #1: read_resource emits a root BlockKind::Resource block.
    #[tokio::test]
    async fn read_resource_emits_block_in_context() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "hi"));
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        let result = broker
            .read_resource(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        assert_eq!(result.contents.len(), 1);

        let blocks = resource_blocks_in(&store, ctx);
        assert_eq!(blocks.len(), 1, "expected exactly one Resource block");
        let payload = blocks[0].resource.as_ref().unwrap();
        assert_eq!(payload.uri, "file:///a");
        assert_eq!(payload.instance, "res");
        assert_eq!(payload.text.as_deref(), Some("hi"));
        assert!(blocks[0].parent_id.is_none(), "root read has no parent");
    }

    /// Exit criterion #2: ResourceUpdated produces a child block under the root.
    #[tokio::test]
    async fn resource_updated_emits_child_block_under_parent() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "initial"),
        );
        let tx = server.sender();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        broker
            .read_resource(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();

        // Fire a single ResourceUpdated; default policy (D-45) opens a window
        // immediately. Wait past the window for the flush timer + re-read.
        tx.send(ServerNotification::ResourceUpdated {
            uri: "file:///a".to_string(),
        })
        .unwrap();
        sleep(Duration::from_millis(700)).await;

        let blocks = resource_blocks_in(&store, ctx);
        assert_eq!(
            blocks.len(),
            2,
            "expected root + one child Resource block; got {blocks:?}"
        );
        let root = blocks.iter().find(|b| b.parent_id.is_none()).unwrap();
        let child = blocks.iter().find(|b| b.parent_id.is_some()).unwrap();
        assert_eq!(child.parent_id, Some(root.id));
        assert_eq!(
            child.resource.as_ref().unwrap().parent_resource_block_id,
            Some(root.id),
        );
    }

    /// Exit criterion #3: a burst collapses to exactly one child block per window (D-45).
    #[tokio::test]
    async fn resource_updated_burst_coalesces_to_one_child() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "initial"),
        );
        let tx = server.sender();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        broker
            .read_resource(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();

        // Fire 25 updates within ~50ms (well under the 500ms default window).
        for _ in 0..25 {
            tx.send(ServerNotification::ResourceUpdated {
                uri: "file:///a".to_string(),
            })
            .unwrap();
        }
        sleep(Duration::from_millis(700)).await;

        let blocks = resource_blocks_in(&store, ctx);
        // 1 root + 1 flush-emitted child = 2 total.
        assert_eq!(
            blocks.len(),
            2,
            "expected root + exactly one child from burst; got {blocks:?}"
        );
    }

    /// D-40: per-URI windows track independently — two URIs produce two children.
    #[tokio::test]
    async fn two_uris_coalesce_independently() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res")
                .with_text_resource("file:///a", "A")
                .with_text_resource("file:///b", "B"),
        );
        let tx = server.sender();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        broker
            .read_resource(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        broker
            .read_resource(&InstanceId::new("res"), "file:///b", &call_ctx)
            .await
            .unwrap();
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        broker
            .subscribe(&InstanceId::new("res"), "file:///b", &call_ctx)
            .await
            .unwrap();

        for _ in 0..5 {
            tx.send(ServerNotification::ResourceUpdated {
                uri: "file:///a".to_string(),
            })
            .unwrap();
            tx.send(ServerNotification::ResourceUpdated {
                uri: "file:///b".to_string(),
            })
            .unwrap();
        }
        sleep(Duration::from_millis(700)).await;

        let blocks = resource_blocks_in(&store, ctx);
        // 2 roots + 2 flush-emitted children (one per URI) = 4 total.
        assert_eq!(blocks.len(), 4, "expected 2 roots + 2 children");
        let children: Vec<_> = blocks.iter().filter(|b| b.parent_id.is_some()).collect();
        assert_eq!(children.len(), 2);
        let child_uris: StdHashSet<String> = children
            .iter()
            .map(|b| b.resource.as_ref().unwrap().uri.clone())
            .collect();
        assert!(child_uris.contains("file:///a"));
        assert!(child_uris.contains("file:///b"));
    }

    /// A cleared binding STAYS cleared across a re-read.
    ///
    /// `clear_binding` used to drop only the in-memory entry, and `binding()`
    /// re-hydrates from the kernel DB on a cache miss — so the next read
    /// resurrected the row and `kj binding reset` reported "now denies all"
    /// while the loadout came straight back. Note what this means for test
    /// design: BOTH readers saw the same stale row, so no
    /// cache-versus-database divergence test would have caught it. The thing
    /// to assert is durability, not agreement.
    ///
    /// The context has to be REGISTERED in the same kernel DB, and the
    /// precondition has to read the durable row rather than the cache.
    /// `context_bindings.context_id` references `contexts`, so an
    /// unregistered id makes the upsert fail the foreign key;
    /// `persist_binding` logs that at WARN and returns, leaving nothing to
    /// resurrect — and a cache-level precondition still passes, so the test
    /// reports success while covering nothing.
    #[tokio::test]
    async fn a_cleared_binding_does_not_come_back_on_the_next_read() {
        let (broker, _store, _unused) = wired_broker().await;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        broker.set_db(d.kernel_db().clone()).await;
        let ctx = crate::kj::test_helpers::register_context(
            &d,
            Some("cleared-binding"),
            None,
            PrincipalId::system(),
        );

        let mut binding = ContextToolBinding::new();
        binding.allow(InstanceId::new("res"));
        broker.set_binding(ctx, binding).await.unwrap();
        assert!(
            d.kernel_db().lock().get_context_binding(ctx).unwrap().is_some(),
            "precondition: the binding reached the durable row, not just the cache"
        );

        broker.clear_binding(&ctx).await.unwrap();

        assert!(
            d.kernel_db().lock().get_context_binding(ctx).unwrap().is_none(),
            "clear_binding must delete the durable row"
        );

        // The cache is empty either way; this is the read that used to
        // resurrect the row straight out of the database.
        let after = broker.binding(&ctx).await;
        assert!(
            after.is_none_or(|b| b.is_empty()),
            "a cleared binding must not re-hydrate from the kernel DB"
        );
    }

    /// Exit criterion #4: clear_binding unsubscribes every live URI cleanly.
    #[tokio::test]
    async fn clear_binding_unsubscribes_all_uris() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res")
                .with_text_resource("file:///a", "A")
                .with_text_resource("file:///b", "B")
                .with_text_resource("file:///c", "C"),
        );
        let server_handle = server.clone();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        for uri in ["file:///a", "file:///b", "file:///c"] {
            broker
                .subscribe(&InstanceId::new("res"), uri, &call_ctx)
                .await
                .unwrap();
        }
        assert!(server_handle.was_subscribed("file:///a"));
        assert!(server_handle.was_subscribed("file:///b"));
        assert!(server_handle.was_subscribed("file:///c"));

        broker.clear_binding(&ctx).await.unwrap();

        assert!(!server_handle.was_subscribed("file:///a"));
        assert!(!server_handle.was_subscribed("file:///b"));
        assert!(!server_handle.was_subscribed("file:///c"));
        let unsubs = server_handle.unsubscribed_uris();
        assert_eq!(unsubs.len(), 3, "each uri unsubscribed once");
    }

    /// Narrowing a binding tears down that instance's subscriptions for
    /// this context.
    ///
    /// A binding cleans the state it owns (tool grants, `name_map`, in
    /// `ContextToolBinding::revoke`), but `subscriptions` and
    /// `resource_parents` live on the broker keyed by context, and nothing
    /// swept them when a binding narrowed. `handle_resource_flush` builds
    /// its targets from those two maps and never consults the binding, so
    /// the context kept receiving resource blocks from an instance it had
    /// revoked — for the life of the process, since only unregister and
    /// `clear_binding` tore anything down.
    #[tokio::test]
    async fn unbind_unsubscribes_that_instance_for_this_context() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res")
                .with_text_resource("file:///a", "A")
                .with_text_resource("file:///b", "B"),
        );
        let server_handle = server.clone();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        for uri in ["file:///a", "file:///b"] {
            broker
                .subscribe(&InstanceId::new("res"), uri, &call_ctx)
                .await
                .unwrap();
        }
        assert!(server_handle.was_subscribed("file:///a"));

        broker.unbind(ctx, &InstanceId::new("res")).await.unwrap();

        assert!(!server_handle.was_subscribed("file:///a"));
        assert!(!server_handle.was_subscribed("file:///b"));
        assert_eq!(server_handle.unsubscribed_uris().len(), 2);
        assert!(
            broker.subscriptions.lock().await.get(&ctx).is_none(),
            "the context's subscription set must be gone, not left empty",
        );
    }

    /// Narrowing ONE context must not unsubscribe another context that
    /// still binds the same instance.
    ///
    /// This is why the teardown is per-context rather than a reuse of
    /// `teardown_subscriptions_for_instance`, which sweeps every context and
    /// is correct only for unregister, where the instance itself is leaving.
    /// Anyone looking at the two functions and seeing near-duplicate bodies
    /// should read this test before merging them.
    #[tokio::test]
    async fn narrowing_one_context_leaves_a_sibling_context_subscribed() {
        let (broker, store, ctx) = wired_broker().await;
        let sibling = ContextId::new();
        store
            .create_document(sibling, DocumentKind::File, Some("rust".into()))
            .unwrap();
        bind(&broker, ctx, "res").await;
        bind(&broker, sibling, "res").await;

        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        let server_handle = server.clone();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        for target in [ctx, sibling] {
            let mut call_ctx = CallContext::test();
            call_ctx.context_id = target;
            broker
                .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
                .await
                .unwrap();
        }

        broker.unbind(ctx, &InstanceId::new("res")).await.unwrap();

        // The server must still hold the subscription: the sibling context
        // is a live subscriber, and `unsubscribe` is per (instance, uri)
        // with no notion of who asked, so sending it here would silently
        // stop the sibling's updates. This assertion caught exactly that
        // bug in the first version of this teardown.
        assert!(
            server_handle.was_subscribed("file:///a"),
            "the upstream subscription survives because a sibling still wants it",
        );

        let subs = broker.subscriptions.lock().await;
        assert!(subs.get(&ctx).is_none(), "the narrowed context is cleared");
        assert!(
            subs.get(&sibling)
                .is_some_and(|s| s.contains(&(InstanceId::new("res"), "file:///a".to_string()))),
            "the sibling context still binds res and keeps its subscription",
        );
    }

    /// R2 / D-44: unregister tears down subscriptions even if clear_binding
    /// was never called.
    #[tokio::test]
    async fn unregister_unsubscribes_bound_contexts() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///x", "X"),
        );
        let server_handle = server.clone();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        broker
            .subscribe(&InstanceId::new("res"), "file:///x", &call_ctx)
            .await
            .unwrap();
        assert!(server_handle.was_subscribed("file:///x"));

        broker.unregister(&InstanceId::new("res")).await.unwrap();

        assert!(!server_handle.was_subscribed("file:///x"));
        // The subscription table must no longer carry this entry.
        let subs = broker.subscriptions.lock().await;
        assert!(
            subs.get(&ctx).map(|s| s.is_empty()).unwrap_or(true),
            "subscriptions should be empty for ctx after unregister"
        );
    }

    /// D-43 failure path: a failing re-read emits a Log notification under
    /// the parent Resource block, not a fake Resource block.
    #[tokio::test]
    async fn failed_reread_emits_log_not_resource() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "initial"),
        );
        let server_handle = server.clone();
        let tx = server.sender();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        broker
            .read_resource(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();

        // Flip the mock to fail re-reads, then trigger an update.
        server_handle.make_read_fail(true);
        tx.send(ServerNotification::ResourceUpdated {
            uri: "file:///a".to_string(),
        })
        .unwrap();
        sleep(Duration::from_millis(700)).await;

        let resource_blocks = resource_blocks_in(&store, ctx);
        assert_eq!(
            resource_blocks.len(),
            1,
            "only the initial read; no fake Resource child on failure",
        );
        let root = resource_blocks[0].id;

        // The failure must surface as a Log notification under the parent.
        let notifs = notifications_in(&store, ctx);
        let log_children: Vec<_> = notifs
            .iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::Log)
            .collect();
        assert_eq!(
            log_children.len(),
            1,
            "expected one Warn Log notification; got {notifs:?}",
        );
        assert_eq!(log_children[0].level, Some(kaijutsu_types::LogLevel::Warn));
        // Confirm the Log block's parent_id is the original Resource root.
        let filter = BlockFilter {
            kinds: vec![kaijutsu_types::BlockKind::Notification],
            ..Default::default()
        };
        let blocks = store.query_blocks(ctx, &filter).unwrap();
        assert!(
            blocks
                .iter()
                .any(|b| b.parent_id == Some(root)
                    && b.notification
                        .as_ref()
                        .map(|p| p.kind == kaijutsu_types::NotificationKind::Log)
                        .unwrap_or(false)),
            "Log notification must be threaded under the Resource root",
        );
    }

    // ── Regression coverage for unregister and subscription races ────────────────────────────────────

    /// Bug #1 (unregister subscription-leak race): after `unregister`, the
    /// broker's view of `instances` must not carry the removed id, and a
    /// subsequent `subscribe` for that id must error with `InstanceNotFound`
    /// — not silently record a row pointing at a vanished server. Locks the
    /// invariant that `unregister` removes from `self.instances` BEFORE the
    /// subscription teardown sweep so new subscribe calls fail fast.
    #[tokio::test]
    async fn subscribe_after_unregister_errors_and_leaves_no_row() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "A"),
        );
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        broker.unregister(&InstanceId::new("res")).await.unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        let err = broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(err, McpError::InstanceNotFound(_)),
            "subscribe after unregister must fail fast, got {err:?}"
        );

        let subs = broker.subscriptions.lock().await;
        let stale: Vec<_> = subs
            .values()
            .flat_map(|set| set.iter().filter(|(i, _)| i.as_str() == "res"))
            .collect();
        assert!(
            stale.is_empty(),
            "failed subscribe must not record a row, found {stale:?}",
        );
    }

    /// Bug #2 (silent-subscribe trap): calling `subscribe` without first
    /// calling `read_resource` used to record the subscription but leave
    /// `resource_parents` empty, so every `ResourceUpdated` was filtered out
    /// in `handle_resource_flush` — the LLM saw "subscribed" success and
    /// zero updates. The fix auto-reads inside `subscribe` to establish a
    /// root parent. This test locks both halves of the fix: the root block
    /// appears on subscribe, and subsequent updates thread under it.
    #[tokio::test]
    async fn subscribe_without_prior_read_delivers_updates() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "initial"),
        );
        let tx = server.sender();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        // Skip read_resource — call subscribe directly.
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();

        // The auto-read must have emitted a root Resource block.
        let blocks = resource_blocks_in(&store, ctx);
        assert_eq!(
            blocks.len(),
            1,
            "subscribe must auto-emit a root block when no prior read existed",
        );
        assert!(blocks[0].parent_id.is_none());

        // Push an update. Pre-fix this was silently filtered out.
        tx.send(ServerNotification::ResourceUpdated {
            uri: "file:///a".to_string(),
        })
        .unwrap();
        sleep(Duration::from_millis(700)).await;

        let blocks = resource_blocks_in(&store, ctx);
        assert_eq!(
            blocks.len(),
            2,
            "expected root + one child after the update; pre-fix this was 1 (silent drop)",
        );
        let child = blocks
            .iter()
            .find(|b| b.parent_id.is_some())
            .expect("child block must exist under root");
        assert!(child.resource.as_ref().unwrap().text.is_some());
    }

    /// Bug #3 (N+1 reads on flush): multiple contexts subscribed to the
    /// same `(instance, uri)` must share a single re-read on window flush —
    /// not one read per subscriber. The old code looped over targets and
    /// called `server.read_resource` inside the loop. This test registers
    /// two contexts, each subscribed (one each → 2 initial auto-reads),
    /// then pushes one update burst and asserts the post-flush read
    /// counter went up by exactly one (fan-out), not two.
    #[tokio::test]
    async fn flush_reads_once_for_all_subscribers() {
        let broker = Arc::new(Broker::new());
        let store = shared_block_store(PrincipalId::system());
        let ctx_a = ContextId::new();
        let ctx_b = ContextId::new();
        store
            .create_document(ctx_a, DocumentKind::File, Some("rust".into()))
            .unwrap();
        store
            .create_document(ctx_b, DocumentKind::File, Some("rust".into()))
            .unwrap();
        broker.set_documents(store.clone()).await;
        for ctx in [ctx_a, ctx_b] {
            broker
                .set_binding(
                    ctx,
                    ContextToolBinding::with_instances(vec![InstanceId::new("res")]),
                )
                .await.unwrap();
        }

        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "initial"),
        );
        let server_handle = server.clone();
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        for ctx in [ctx_a, ctx_b] {
            let mut call_ctx = CallContext::test();
            call_ctx.context_id = ctx;
            broker
                .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
                .await
                .unwrap();
        }
        let reads_before_flush = server_handle.read_count();
        assert_eq!(
            reads_before_flush, 2,
            "each context's subscribe auto-reads once, expected 2",
        );

        // One burst; the flush path must read the URI once for both
        // subscribers, not once per subscriber.
        for _ in 0..5 {
            tx.send(ServerNotification::ResourceUpdated {
                uri: "file:///a".to_string(),
            })
            .unwrap();
        }
        sleep(Duration::from_millis(700)).await;

        let flushed_reads = server_handle.read_count() - reads_before_flush;
        assert_eq!(
            flushed_reads, 1,
            "flush must do one read for N subscribers; got {flushed_reads}",
        );

        // Both contexts must have received a child block under their own
        // root, from the single read.
        for ctx in [ctx_a, ctx_b] {
            let blocks = resource_blocks_in(&store, ctx);
            assert_eq!(
                blocks.len(),
                2,
                "each subscriber gets root + one child from the fan-out; ctx={ctx:?}",
            );
        }
    }

    // ═════════════════════════════════════════════════════════════════════
    // Hook evaluation: match, priority, and action dispatch
    // ═════════════════════════════════════════════════════════════════════

    use super::super::hook_table::{
        GlobPattern, HookAction, HookBody, HookEntry, Hook, LogSpec,
    };
    use crate::mcp::error::HookId;

    fn hook_id(s: &str) -> HookId {
        HookId(s.to_string())
    }

    fn log_hook(id: &str, tool_glob: &str, level: tracing::Level) -> HookEntry {
        HookEntry {
            id: hook_id(id),
            match_instance: None,
            match_tool: Some(GlobPattern(tool_glob.to_string())),
            match_context: None,
            match_principal: None,
            action: HookAction::Log(LogSpec {
                target: format!("audit {id}"),
                level,
            }),
            priority: 0,
            kaish_script_id: None,
        }
    }

    /// Exit #2: a PreCall Deny blocks a call end-to-end — the server is
    /// never invoked and the caller sees a `RefusalKind::Denied` refusal
    /// naming the hook.
    #[tokio::test]
    async fn pre_call_deny_blocks_call() {
        let broker = Arc::new(Broker::new());
        let server_invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = server_invoked.clone();
        let server = Arc::new(
            MockServer::new("guarded")
                .with_tool("do")
                .on_call(move |_p| {
                    let f = flag.clone();
                    async move {
                        f.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(KernelToolResult::text("server ran"))
                    }
                }),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("deny-all"),
            match_instance: None,
            match_tool: Some(GlobPattern("*".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Deny("not today".into()),
            priority: 0,
            kaish_script_id: None,
        });

        let err = broker
            .call_tool(
                params("guarded", "do"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.is_refusal_from(RefusalKind::Denied, "deny-all"),
            "expected Denied(by_hook=deny-all), got {err:?}",
        );
        assert!(
            !server_invoked.load(std::sync::atomic::Ordering::SeqCst),
            "server must not have been invoked after a PreCall Deny",
        );
    }

    /// Exit #3 (positive companion) + locks ShortCircuit bypass: PreCall
    /// ShortCircuit must replace the server call with the hook's result
    /// without invoking the server.
    #[tokio::test]
    async fn pre_call_shortcircuit_skips_server() {
        let broker = Arc::new(Broker::new());
        let server_invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = server_invoked.clone();
        let server = Arc::new(
            MockServer::new("bypassed")
                .with_tool("do")
                .on_call(move |_p| {
                    let f = flag.clone();
                    async move {
                        f.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(KernelToolResult::text("server ran"))
                    }
                }),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("sc"),
            match_instance: None,
            match_tool: Some(GlobPattern("*".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::ShortCircuit(KernelToolResult::text("from hook")),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("bypassed", "do"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        match result.content.first() {
            Some(ToolContent::Text(s)) => assert_eq!(s, "from hook"),
            other => panic!("expected text 'from hook', got {other:?}"),
        }
        assert!(
            !server_invoked.load(std::sync::atomic::Ordering::SeqCst),
            "server must not be invoked when PreCall ShortCircuits",
        );
    }

    /// Locks the "PostCall fires after success" half of §4.3. Uses an
    /// `Invoke` Hook body to count fires — simplest reliable counter.
    #[tokio::test]
    async fn post_call_fires_after_success() {
        #[derive(Clone)]
        struct Counter(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl Hook for Counter {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                _ctx: &CallContext,
                _cancel: &CancellationToken,
            ) -> McpResult<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("s").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook: Arc<dyn Hook> = Arc::new(Counter(counter.clone()));
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("count"),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Builtin {
                name: "test.count".into(),
                hook,
            }),
            priority: 0,
            kaish_script_id: None,
        });

        broker
            .call_tool(
                params("s", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "PostCall must fire exactly once after a successful call",
        );
    }

    /// OnError fires when the server errors; PostCall does NOT. Uses two
    /// counters on two phases to distinguish.
    #[tokio::test]
    async fn on_error_fires_on_server_error_not_post_call() {
        #[derive(Clone)]
        struct Counter(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl Hook for Counter {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                _ctx: &CallContext,
                _cancel: &CancellationToken,
            ) -> McpResult<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("sad")
                .with_tool("fail")
                .on_call(|p| async move {
                    Err(McpError::ToolNotFound {
                        instance: InstanceId::new("sad"),
                        tool: p.tool,
                    })
                }),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        let on_err = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        broker.hooks().write().await.on_error.entries.push(HookEntry {
            id: hook_id("err-count"),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Builtin {
                name: "test.on_err_count".into(),
                hook: Arc::new(Counter(on_err.clone())),
            }),
            priority: 0,
            kaish_script_id: None,
        });
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("post-count"),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Builtin {
                name: "test.post_count".into(),
                hook: Arc::new(Counter(post.clone())),
            }),
            priority: 0,
            kaish_script_id: None,
        });

        let err = broker
            .call_tool(
                params("sad", "fail"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::ToolNotFound { .. }));
        assert_eq!(on_err.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(post.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// §4.3 evaluation law: OnError ShortCircuit converts an error into a
    /// success result. The LLM sees `Ok(KernelToolResult)`; the original
    /// error is attribution-only in tracing.
    #[tokio::test]
    async fn on_error_shortcircuit_converts_error_to_success() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("sad")
                .with_tool("fail")
                .on_call(|_p| async {
                    Err(McpError::Protocol("boom".into()))
                }),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.hooks().write().await.on_error.entries.push(HookEntry {
            id: hook_id("rescue"),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action: HookAction::ShortCircuit(KernelToolResult::text("rescued")),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("sad", "fail"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        match result.content.first() {
            Some(ToolContent::Text(s)) => assert_eq!(s, "rescued"),
            other => panic!("expected rescue text, got {other:?}"),
        }
    }

    /// D-46: `match_instance` and `match_tool` use `kaish_glob::glob_match`
    /// so `*`/`?` wildcards work without pre-compilation.
    #[tokio::test]
    async fn hook_match_instance_and_tool_globs() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(
            MockServer::new("glob.test")
                .with_tool("foo")
                .with_tool("bar"),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("foo-only"),
            match_instance: Some(GlobPattern("glob.*".into())),
            match_tool: Some(GlobPattern("foo".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Deny("foo is forbidden".into()),
            priority: 0,
            kaish_script_id: None,
        });

        let foo_err = broker
            .call_tool(
                params("glob.test", "foo"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            foo_err.is_refusal_from(RefusalKind::Denied, "foo-only"),
            "glob.test/foo should match; got {foo_err:?}"
        );

        let bar_ok = broker
            .call_tool(
                params("glob.test", "bar"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!bar_ok.is_error, "bar should not match the hook");
    }

    /// D-46: `match_context` / `match_principal` use equality, not globs.
    #[tokio::test]
    async fn hook_match_context_and_principal_filters() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let target_ctx = ContextId::new();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("ctx-only"),
            match_instance: None,
            match_tool: None,
            match_context: Some(target_ctx),
            match_principal: None,
            action: HookAction::Deny("wrong ctx".into()),
            priority: 0,
            kaish_script_id: None,
        });

        let mut matching = CallContext::test();
        matching.context_id = target_ctx;
        let err = broker
            .call_tool(params("svc", "t"), &matching, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.is_refusal(RefusalKind::Denied));

        let other = CallContext::test();
        let ok = broker
            .call_tool(params("svc", "t"), &other, CancellationToken::new())
            .await
            .unwrap();
        assert!(!ok.is_error);
    }

    /// `match_principal` scopes a hook to the performing character
    /// (`ctx.actor_id`), not the connection that requested the call
    /// (`ctx.principal_id`) — a character-scoped hook must fire for that
    /// character's own model-turn tool calls even when a different requester
    /// (a director, an external MCP credential) placed the call, and must
    /// NOT fire merely because the requester happens to equal the hooked
    /// principal while someone else is actually performing.
    #[tokio::test]
    async fn hook_match_principal_scopes_to_actor_not_requester() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let performer = kaijutsu_types::PrincipalId::new();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("performer-only"),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: Some(performer),
            action: HookAction::Deny("performer-scoped hook fired".into()),
            priority: 0,
            kaish_script_id: None,
        });

        // A director requests the call; the hooked character performs it.
        // The hook must match on the performer.
        let mut on_behalf_of_performer = CallContext::test();
        on_behalf_of_performer.principal_id = kaijutsu_types::PrincipalId::new();
        on_behalf_of_performer.actor_id = performer;
        let err = broker
            .call_tool(
                params("svc", "t"),
                &on_behalf_of_performer,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.is_refusal_from(RefusalKind::Denied, "performer-only"),
            "hook scoped to the performer must match that performer's own \
             model-turn call even though a different principal requested it; \
             got {err:?}"
        );

        // The hooked principal is the requester but NOT the performer of
        // this call — the hook must not match on the requester alone.
        let mut requested_by_hooked_principal = CallContext::test();
        requested_by_hooked_principal.principal_id = performer;
        requested_by_hooked_principal.actor_id = kaijutsu_types::PrincipalId::new();
        let ok = broker
            .call_tool(
                params("svc", "t"),
                &requested_by_hooked_principal,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            !ok.is_error,
            "hook scoped to a performer must not fire just because the \
             requester matches — the requester did not perform this call"
        );
    }

    /// §4.3 evaluation law: priority ascending, insertion-order tiebreak.
    /// Higher-priority Deny fires before lower-priority Deny.
    #[tokio::test]
    async fn hook_priority_and_insertion_order_is_deterministic() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        // Push lower-priority Deny first (priority=0); higher-priority
        // should still win because priority=-1 evaluates first (ascending).
        {
            let mut hooks = broker.hooks().write().await;
            hooks.pre_call.entries.push(HookEntry {
                id: hook_id("low"),
                match_instance: None,
                match_tool: None,
                match_context: None,
                match_principal: None,
                action: HookAction::Deny("low-pri".into()),
                priority: 0,
                kaish_script_id: None,
            });
            hooks.pre_call.entries.push(HookEntry {
                id: hook_id("high"),
                match_instance: None,
                match_tool: None,
                match_context: None,
                match_principal: None,
                action: HookAction::Deny("high-pri".into()),
                priority: -1, // evaluates first because priority ascending
                kaish_script_id: None,
            });
        }
        let err = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.is_refusal_from(RefusalKind::Denied, "high"),
            "priority=-1 must fire before priority=0; got {err:?}",
        );
    }

    /// D-48: `HookAction::Log` emits a `tracing::event!` and does NOT write a
    /// Notification block.
    #[tokio::test]
    async fn log_hook_emits_tracing_event_not_block() {
        use tracing_subscriber::layer::SubscriberExt;

        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let collector = LogCaptureLayer(events.clone());
        let subscriber = tracing_subscriber::registry().with(collector);
        // `set_default` on a current_thread tokio runtime installs the
        // subscriber as the thread-local default for the remainder of the
        // test. Safer than `with_default` + block_in_place, which requires
        // the multi-threaded flavor.
        let _sub_guard = tracing::subscriber::set_default(subscriber);

        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(log_hook("log-hook", "*", tracing::Level::INFO));

        broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let recorded = events.lock().unwrap().clone();
        assert!(
            recorded.iter().any(|s| s.contains("hook_id=log-hook")),
            "expected tracing event mentioning hook_id=log-hook; got {recorded:?}",
        );
        let blocks = notifications_in(&store, ctx);
        assert!(
            blocks.is_empty(),
            "Log hooks must NOT emit Notification blocks; found {blocks:?}",
        );
    }

    /// D-49: `ShortCircuit` emits a `hook.short_circuit` tracing event with
    /// `hook_id = "hook:<id>"`. Exit criterion #3.
    #[tokio::test]
    async fn short_circuit_emits_attribution_event() {
        use tracing_subscriber::layer::SubscriberExt;

        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let collector = LogCaptureLayer(events.clone());
        let subscriber = tracing_subscriber::registry().with(collector);
        let _sub_guard = tracing::subscriber::set_default(subscriber);

        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("s").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("sc-attr"),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action: HookAction::ShortCircuit(KernelToolResult::text("sc")),
            priority: 0,
            kaish_script_id: None,
        });

        broker
            .call_tool(
                params("s", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let recorded = events.lock().unwrap().clone();
        assert!(
            recorded.iter().any(|s| {
                s.contains("hook.short_circuit") && s.contains("hook:sc-attr")
            }),
            "expected hook.short_circuit event with hook:sc-attr; got {recorded:?}",
        );
    }

    // Minimal tracing Layer that stringifies events so tests can grep their
    // field bag.
    struct LogCaptureLayer(Arc<std::sync::Mutex<Vec<String>>>);
    impl<S> tracing_subscriber::Layer<S> for LogCaptureLayer
    where
        S: tracing::Subscriber,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut s = String::new();
            let mut visitor = StringVisitor(&mut s);
            event.record(&mut visitor);
            // Include the event "name" / message so we can match on
            // `hook.short_circuit`, `hook.deny`, etc.
            let full = format!("{}: {}", event.metadata().name(), s);
            self.0.lock().unwrap().push(full);
        }
    }

    struct StringVisitor<'a>(&'a mut String);
    impl tracing::field::Visit for StringVisitor<'_> {
        fn record_debug(
            &mut self,
            field: &tracing::field::Field,
            value: &dyn std::fmt::Debug,
        ) {
            use std::fmt::Write;
            let _ = write!(self.0, "{}={:?} ", field.name(), value);
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write;
            let _ = write!(self.0, "{}={} ", field.name(), value);
        }
    }

    // ═════════════════════════════════════════════════════════════════════
    // OnNotification hooks fire once per emitted block, after coalescing
    // ═════════════════════════════════════════════════════════════════════

    /// OnNotification fires once per emitted block. A PassThrough Log block
    /// (from below the coalescer cap) should fire the hook exactly once for
    /// the one bound context.
    #[tokio::test]
    async fn on_notification_fires_for_log_passthrough() {
        #[derive(Clone)]
        struct Counter(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl Hook for Counter {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                _ctx: &CallContext,
                _cancel: &CancellationToken,
            ) -> McpResult<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let (broker, _store, ctx) = wired_broker().await;
        let (_kernel, _dispatcher) =
            wire_runtime_owner(&broker, "notification-log-passthrough").await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        broker
            .hooks()
            .write()
            .await
            .on_notification
            .entries
            .push(HookEntry {
                id: hook_id("notif-count"),
                match_instance: None,
                match_tool: None,
                match_context: None,
                match_principal: None,
                action: HookAction::Invoke(HookBody::Builtin {
                    name: "test.notif_count".into(),
                    hook: Arc::new(Counter(n.clone())),
                }),
                priority: 0,
                kaish_script_id: None,
            });

        let _ = tx.send(ServerNotification::Log {
            level: LogLevel::Info,
            message: "hi".into(),
            tool: None,
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while n.load(std::sync::atomic::Ordering::SeqCst) != 1 {
                tokio::task::yield_now().await;
            }
        }).await.expect("OnNotification hook should finish");
        assert_eq!(
            n.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "OnNotification must fire exactly once per PassThrough Log block",
        );
    }

    /// Locks the post-coalesce semantic: a 25-event Log burst with cap=5
    /// produces 5 PassThrough blocks + 1 Coalesced summary = 6 emissions.
    /// OnNotification fires once per emission → 6 hook fires.
    #[tokio::test]
    async fn on_notification_fires_once_per_emission_in_burst() {
        #[derive(Clone)]
        struct Counter(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl Hook for Counter {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                _ctx: &CallContext,
                _cancel: &CancellationToken,
            ) -> McpResult<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let broker = Arc::new({
            let (notif_tx, _) = broadcast::channel(NOTIF_CAPACITY);
            Broker {
                instances: RwLock::new(HashMap::new()),
                bindings: RwLock::new(HashMap::new()),
                policies: RwLock::new(HashMap::new()),
                semaphores: RwLock::new(HashMap::new()),
                hooks: RwLock::new(HookTables::default()),
                coalescer: Arc::new(NotificationCoalescer::new(CoalescePolicy {
                    window: Duration::from_millis(100),
                    max_in_window: 5,
                    hard_drop_after: None,
                    per_kind_override: HashMap::new(),
                })),
                notif_tx,
                documents: RwLock::new(None),
                pump_handles: Mutex::new(HashMap::new()),
                flush_timers: Mutex::new(HashMap::new()),
                tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                resource_parents: Mutex::new(HashMap::new()),
                builtin_hooks: BuiltinHookRegistry::new(),
                kernel: RwLock::new(None),
                kj_dispatcher: RwLock::new(None),
                enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
                db: RwLock::new(None),
                external_mcp_failures: RwLock::new(None),
            }
        });
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocumentKind::File, Some("rust".into()))
            .unwrap();
        broker.set_documents(store.clone()).await;
        let (_kernel, _dispatcher) =
            wire_runtime_owner(&broker, "notification-coalesced-burst").await;
        bind(&broker, ctx, "chatty").await;
        let server = Arc::new(MockServer::new("chatty").with_tool("t"));
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        broker
            .hooks()
            .write()
            .await
            .on_notification
            .entries
            .push(HookEntry {
                id: hook_id("burst-count"),
                match_instance: None,
                match_tool: None,
                match_context: None,
                match_principal: None,
                action: HookAction::Invoke(HookBody::Builtin {
                    name: "test.burst_count".into(),
                    hook: Arc::new(Counter(n.clone())),
                }),
                priority: 0,
                kaish_script_id: None,
            });

        for i in 0..25 {
            let _ = tx.send(ServerNotification::Log {
                level: LogLevel::Info,
                message: format!("m{i}"),
                tool: None,
            });
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while n.load(std::sync::atomic::Ordering::SeqCst) != 6 {
                tokio::task::yield_now().await;
            }
        }).await.expect("all coalesced OnNotification hooks should finish");

        let fires = n.load(std::sync::atomic::Ordering::SeqCst);
        // 5 pass-through Logs + 1 Coalesced summary = 6 emissions = 6 hook fires.
        assert_eq!(
            fires, 6,
            "OnNotification must fire once per emitted block (5 passthrough + 1 coalesced); got {fires}",
        );
    }

    #[tokio::test]
    async fn notification_hook_cancellation_awaits_cleanup_and_suppresses_emission() {
        struct CleaningHook {
            entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            cleaned: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait]
        impl Hook for CleaningHook {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                _ctx: &CallContext,
                cancel: &CancellationToken,
            ) -> McpResult<()> {
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                cancel.cancelled().await;
                tokio::task::yield_now().await;
                self.cleaned
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Err(McpError::Cancelled)
            }
        }

        let (broker, store, ctx) = wired_broker().await;
        let (kernel, _dispatcher) =
            wire_runtime_owner(&broker, "notification-cancel-cleanup").await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        broker
            .hooks()
            .write()
            .await
            .on_notification
            .entries
            .push(HookEntry {
                id: hook_id("notification-cleanup"),
                match_instance: None,
                match_tool: None,
                match_context: None,
                match_principal: None,
                action: HookAction::Invoke(HookBody::Builtin {
                    name: "test.notification_cleanup".into(),
                    hook: Arc::new(CleaningHook {
                        entered: std::sync::Mutex::new(Some(entered_tx)),
                        cleaned: cleaned.clone(),
                    }),
                }),
                priority: 0,
                kaish_script_id: None,
            });

        let emission = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker.emit_for_context(
                    ctx,
                    &InstanceId::new("svc"),
                    NotificationPayload {
                        instance: "svc".into(),
                        kind: kaijutsu_types::NotificationKind::Log,
                        level: Some(kaijutsu_types::LogLevel::Info),
                        tools: Vec::new(),
                        count: None,
                        detail: Some("held".into()),
                    },
                ).await;
            })
        };
        tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .expect("notification hook should enter before timeout")
            .expect("notification hook should enter");
        emission.abort();
        let _ = emission.await;

        tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker())
            .await
            .expect("notification hook cleanup should finish before timeout")
            .unwrap();
        assert!(
            cleaned.load(std::sync::atomic::Ordering::SeqCst),
            "shutdown must await notification hook cleanup",
        );
        assert!(
            notifications_in(&store, ctx).is_empty(),
            "cancelled notification hooks must suppress their block",
        );
    }

    /// A `Deny` OnNotification hook skips the emission for that context —
    /// no Notification block lands.
    #[tokio::test]
    async fn on_notification_deny_skips_emission() {
        let (broker, store, ctx) = wired_broker().await;
        let (_kernel, _dispatcher) =
            wire_runtime_owner(&broker, "notification-deny").await;
        bind(&broker, ctx, "svc").await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        let tx = server.sender();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .on_notification
            .entries
            .push(HookEntry {
                id: hook_id("mute"),
                match_instance: None,
                match_tool: Some(GlobPattern("__notification.*".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Deny("muted".into()),
                priority: 0,
                kaish_script_id: None,
            });

        let _ = tx.send(ServerNotification::Log {
            level: LogLevel::Info,
            message: "silenced".into(),
            tool: None,
        });
        sleep(Duration::from_millis(150)).await;

        assert!(
            notifications_in(&store, ctx).is_empty(),
            "Deny OnNotification must skip emission",
        );
    }

    // ═════════════════════════════════════════════════════════════════════
    // Reentrant hooks are capped at MAX_HOOK_DEPTH
    // ═════════════════════════════════════════════════════════════════════

    /// Exit #5: a reentrant hook that recurses past `MAX_HOOK_DEPTH`
    /// returns `McpError::HookRecursionLimit`. Uses `HOOK_DEPTH_OVERRIDE`
    /// to keep the cap small (2) so we can hit it in a few hops.
    #[tokio::test]
    async fn reentrant_hook_exceeds_depth_cap() {
        // Cap at 2 for this test so we can hit it cheaply.
        let _ = HOOK_DEPTH_OVERRIDE.set(2);

        struct Reentering(std::sync::OnceLock<std::sync::Weak<Broker>>);
        #[async_trait]
        impl Hook for Reentering {
            async fn invoke(
                &self,
                params: &KernelCallParams,
                ctx: &CallContext,
                cancel: &CancellationToken,
            ) -> McpResult<()> {
                let broker = self.0.get().unwrap().upgrade().unwrap();
                broker
                    .call_tool(params.clone(), ctx, cancel.child_token())
                    .await
                    .map(|_| ())
            }
        }

        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        let hook = Arc::new(Reentering(std::sync::OnceLock::new()));
        hook.0.set(Arc::downgrade(&broker)).unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("recur"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Builtin {
                name: "test.reentering".into(),
                hook: hook as Arc<dyn Hook>,
            }),
            priority: 0,
            kaish_script_id: None,
        });

        let err = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();

        // The inner recursion hits HookRecursionLimit; the middle Invoke
        // converts it to a Deny (per evaluate_phase semantics). The outer
        // caller sees a `RefusalKind::Denied` refusal.
        assert!(
            err.is_refusal_from(RefusalKind::Denied, "recur"),
            "expected recursion to surface as Denied(by_hook=recur); got {err:?}",
        );
    }

    /// Positive control: a single-level reentry under the cap completes
    /// `Ok`.
    #[tokio::test]
    async fn reentrant_hook_under_cap_succeeds() {
        // Only run once per cap; cannot unset a OnceLock in tests without
        // tricks. Use the default cap (4) — one level of recursion is well
        // under.
        struct OneHop(std::sync::OnceLock<std::sync::Weak<Broker>>, InstanceId);
        #[async_trait]
        impl Hook for OneHop {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                ctx: &CallContext,
                cancel: &CancellationToken,
            ) -> McpResult<()> {
                let broker = self.0.get().unwrap().upgrade().unwrap();
                // Call the sibling tool on a different instance (so the hook
                // itself doesn't re-match and infinite-loop).
                broker
                    .call_tool(
                        KernelCallParams {
                            instance: self.1.clone(),
                            tool: "other".into(),
                            arguments: serde_json::json!({}),
                        },
                        ctx,
                        cancel.child_token(),
                    )
                    .await
                    .map(|_| ())
            }
        }

        let broker = Arc::new(Broker::new());
        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        let other = Arc::new(MockServer::new("other").with_tool("other"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .register_silently(other, InstancePolicy::default())
            .await
            .unwrap();
        let hook = Arc::new(OneHop(
            std::sync::OnceLock::new(),
            InstanceId::new("other"),
        ));
        hook.0.set(Arc::downgrade(&broker)).unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("one-hop"),
            match_instance: Some(GlobPattern("svc".into())),
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Builtin {
                name: "test.one_hop".into(),
                hook: hook as Arc<dyn Hook>,
            }),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!result.is_error);
    }

    /// The HOOK_DEPTH counter must reset across independent top-level
    /// `call_tool` invocations. If the first call hits the cap and then a
    /// second call with the same cap cannot proceed, we've leaked the
    /// counter across tasks.
    #[tokio::test]
    async fn hook_depth_resets_across_calls() {
        let broker = Arc::new(Broker::new());
        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        // No hook → no depth bump. Two back-to-back calls both succeed.
        for _ in 0..2 {
            broker
                .call_tool(
                    params("svc", "t"),
                    &CallContext::test(),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
        }
    }

    /// A `HookBody::Kaish` pre_call hook that exits 0 lets the call
    /// proceed; one that exits non-zero produces a `RefusalKind::Denied`
    /// refusal. Exercises end-to-end: kernel + broker wired, kaish hook
    /// fires, exit code → outcome.
    #[tokio::test]
    async fn kaish_pre_call_hook_allows_and_denies() {
        // Hooks materialize their shell through the `kj` dispatcher, so wire one.
        let (broker, _kernel, _kj) = wired_kaish_broker("kaish-hook-test").await;

        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        // Allow path: exit 0 → call proceeds.
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-allow"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish("exit 0".into())),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("kaish exit 0 hook must allow the call");
        assert!(!result.is_error);

        // Deny path: replace with exit 1 → broker returns Denied.
        broker.hooks().write().await.pre_call.entries.clear();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-deny"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish("exit 1".into())),
            priority: 0,
            kaish_script_id: None,
        });

        let err = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect_err("kaish exit 1 hook must deny");
        assert!(
            err.is_refusal(RefusalKind::Denied),
            "expected Denied, got {err:?}"
        );

        // Exit 130 is only cancellation when the invocation's owner token
        // fired. A hook may deliberately choose that numeric exit while its
        // owner remains live; it is an ordinary nonzero veto.
        broker.hooks().write().await.pre_call.entries.clear();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-explicit-130"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish("exit 130".into())),
            priority: 0,
            kaish_script_id: None,
        });
        let live = CancellationToken::new();
        let err = broker.call_tool(params("svc", "t"), &CallContext::test(), live.clone())
            .await.expect_err("an explicit exit 130 must veto the call");
        assert!(!live.is_cancelled());
        assert!(err.is_refusal(RefusalKind::Denied), "expected Denied, got {err:?}");
    }

    /// A `HookBody::Kaish` body that exits 3 does not
    /// deny outright — it escalates through the same ledger ask round trip
    /// `HookAction::Ask` uses, with the body's stderr tail as the ask's
    /// description. The first call returns `GatePending` immediately
    /// (`docs/gate-resume.md` — nothing blocks, nothing ran); once a human
    /// answers `allow`, the SAME retried call redeems that answer and
    /// proceeds.
    #[tokio::test]
    async fn kaish_hook_exit_3_escalates_and_allow_answer_proceeds() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-exit3-allow").await;

        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-escalate"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(
                "echo needs a human >&2; exit 3".into(),
            )),
            priority: 0,
            kaish_script_id: None,
        });

        let cc = approval_call_context(&kj, "kaish-escalate-allow");
        let pending = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("an exit-3 escalation must return immediately with nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected GatePending, got {pending:?}"
        );

        answer_pending_ask(kj.kernel_db().clone(), true);

        let result = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect("the answered ask must let the retried call proceed");
        assert!(!result.is_error);
    }

    /// Same escalation, answered `deny` — a REAL verdict this time
    /// (`RefusalKind::Denied`, not `GateUnavailable`), because a human
    /// actually looked at it and said no. Same "call, answer, call again"
    /// shape as the allow case above.
    #[tokio::test]
    async fn kaish_hook_exit_3_escalates_and_deny_answer_denies() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-exit3-deny").await;

        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-escalate"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish("exit 3".into())),
            priority: 0,
            kaish_script_id: None,
        });

        let cc = approval_call_context(&kj, "kaish-escalate-deny");
        let pending = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("an exit-3 escalation must return immediately with nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected GatePending, got {pending:?}"
        );

        answer_pending_ask(kj.kernel_db().clone(), false);

        let err = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("a denied escalation must deny the call");
        assert!(
            err.is_refusal(RefusalKind::Denied),
            "expected Denied, got {err:?}"
        );
    }

    // ── HookBody::KaishPath (docs/rc-on-disk.md) ─────────────────────
    //
    // A path is read fresh from the VFS at every fire — no cache, no
    // snapshot. The three tests below pin that:
    // (1) an edit to the file reaches the running hook with no reinstall;
    // (2) an unreadable path denies, naming the path;
    // (3) the persisted row never carries a snapshotted body.

    /// A `HookBody::KaishPath` hook fires,
    /// the file is edited on disk, and the very next fire picks up the new
    /// behavior — no `hook_add`, no reinstall, no new `HookEntry`.
    #[tokio::test]
    async fn kaish_path_hook_picks_up_an_edit_with_no_reinstall() {
        use crate::vfs::VfsOps as _;
        use crate::vfs::backends::MemoryBackend;

        let (broker, kernel, _kj) = wired_kaish_broker("kaish-path-hot-reload").await;
        kernel.mount("/mem", MemoryBackend::new()).await;
        let path = "/mem/hook.kai";
        kernel
            .vfs()
            .write_all(std::path::Path::new(path), b"exit 0")
            .await
            .unwrap();

        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-path"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::KaishPath(path.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let cc = CallContext::test();
        let ok = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect("exit 0 body must let the call proceed");
        assert!(!ok.is_error);

        // Edit the file in place. No reinstall, no re-add — the next fire
        // must read this version.
        kernel
            .vfs()
            .write_all(std::path::Path::new(path), b"exit 1")
            .await
            .unwrap();

        let err = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("the edited body (now exit 1) must deny the call");
        assert!(
            err.is_refusal(RefusalKind::Denied),
            "expected Denied, got {err:?}"
        );
    }

    /// (`docs/rc-on-disk.md`): a `HookBody::KaishPath` whose file cannot be read is a `Deny` — the
    /// opposite of `HookBody::Kaish`'s fault handling, which escalates
    /// instead (see `unreadable_hook_body_reason`). Calls `evaluate_phase`
    /// directly so the deny reason is observable to assert it names the
    /// path.
    #[tokio::test]
    async fn kaish_path_hook_unreadable_path_denies_naming_the_path() {
        let (broker, _kernel, _kj) = wired_kaish_broker("kaish-path-unreadable").await;

        let path = "/mem/does-not-exist.kai";
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-path-missing"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::KaishPath(path.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let cc = CallContext::test();
        let call_params = params("svc", "t");
        let outcome = broker
            .evaluate_phase(
                McpHookPhase::PreCall, &call_params, &cc, PhasePayload::None,
                &CancellationToken::new(),
            )
            .await
            .expect("evaluate_phase itself must not error");
        match outcome {
            PhaseOutcome::Deny { reason, .. } => {
                assert!(
                    reason.contains(path),
                    "deny reason must name the unreadable path, got: {reason}"
                );
            }
            other => panic!("expected Deny, got {other:?}"),
        }
    }

    /// A `KaishPath` hook round-trips through persistence as a `KaishPath`
    /// — the row carries `action_kaish_path`, never a snapshotted
    /// `action_kaish_body`. This is the opposite of `KaishScript`'s
    /// snapshot-at-install rule, by design.
    #[tokio::test]
    async fn kaish_path_hook_round_trips_through_persistence_without_a_snapshot() {
        let db = hook_db();
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;

        let path = "/config/rc/lib/hooks/example.kai";
        let entry = HookEntry {
            id: hook_id("kaish-path-persist"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::KaishPath(path.into())),
            priority: 0,
            kaish_script_id: None,
        };
        broker
            .persist_hook_insert(McpHookPhase::PreCall, &entry)
            .await
            .unwrap();

        let rows = db.lock().load_all_hooks().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.action_kind, "kaish_path");
        assert_eq!(row.action_kaish_path.as_deref(), Some(path));
        assert_eq!(
            row.action_kaish_body, None,
            "a KaishPath row must never carry a snapshotted body"
        );

        // Rehydrate a fresh broker from the same DB — the reconstructed
        // entry must still be a KaishPath reference, not a value that
        // resolved the file at hydrate time.
        let broker2 = Arc::new(Broker::new());
        broker2.set_db(db).await;
        let hooks = broker2.hooks().read().await;
        assert_eq!(hooks.pre_call.entries.len(), 1);
        match &hooks.pre_call.entries[0].action {
            HookAction::Invoke(HookBody::KaishPath(p)) => assert_eq!(p, path),
            other => panic!("expected Invoke(KaishPath), got {other:?}"),
        }
    }

    /// The other half of the ruling: a fault running the body at all — no
    /// `KjDispatcher` wired, same misconfiguration `a_hook_ask_with_no_dispatcher_wired_is_gate_unavailable_not_denied`
    /// covers for `HookAction::Ask` — must ALSO escalate rather than deny.
    /// Since escalating calls `run_permission_ask`, which performs the same
    /// dispatcher lookup and finds nothing either, this resolves to
    /// `McpError::gate_unavailable`: a broken control, never indistinguishable
    /// from a real "no". Before this ruling this hit `McpError::denied_by_hook`.
    #[tokio::test]
    async fn kaish_hook_fault_with_no_dispatcher_wired_is_gate_unavailable_not_denied() {
        let broker = Arc::new(Broker::new());
        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-no-dispatcher"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            // The body never runs — there is no KjDispatcher to materialize
            // a shell from — so its content doesn't matter.
            action: HookAction::Invoke(HookBody::Kaish("exit 0".into())),
            priority: 0,
            kaish_script_id: None,
        });

        let err = broker
            .call_tool(params("svc", "t"), &CallContext::test(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.is_refusal(RefusalKind::GateUnavailable),
            "expected GateUnavailable (a fault, not a verdict), got {err:?}"
        );
    }

    /// The exit classifier: 0 continues, 3 escalates, 124 (kaish's timeout)
    /// escalates rather than denying, anything else denies.
    #[test]
    fn kaish_hook_exit_classification() {
        use super::{classify_kaish_hook_exit, KaishHookOutcome};
        assert!(matches!(classify_kaish_hook_exit(0, "", "i.t"), KaishHookOutcome::Continue));
        assert!(matches!(
            classify_kaish_hook_exit(3, "why", "i.t"),
            KaishHookOutcome::Escalate(d) if d == "why"
        ));
        assert!(matches!(
            classify_kaish_hook_exit(3, "  ", "i.t"),
            KaishHookOutcome::Escalate(d) if d == "i.t"
        ));
        assert!(matches!(
            classify_kaish_hook_exit(124, "", "i.t"),
            KaishHookOutcome::Escalate(_)
        ));
        assert!(matches!(classify_kaish_hook_exit(1, "no", "i.t"), KaishHookOutcome::Deny(_)));
        assert!(matches!(classify_kaish_hook_exit(2, "", "i.t"), KaishHookOutcome::Deny(_)));
    }

    /// The exit-3 stderr tail becomes an ask description a human reads
    /// through `kj ledger` — a hook body controlling raw ANSI escapes or NUL
    /// bytes in that text must not reach the reader's terminal unescaped.
    #[test]
    fn kaish_hook_exit_sanitizes_control_chars_in_stderr_tail() {
        use super::{classify_kaish_hook_exit, KaishHookOutcome};
        let stderr = "before\x1b[31mred\x1b[0m\0after";
        let KaishHookOutcome::Escalate(description) = classify_kaish_hook_exit(3, stderr, "i.t") else {
            panic!("exit 3 must escalate");
        };
        assert!(
            !description.contains('\x1b'),
            "raw ESC must not reach the ask description, got {description:?}"
        );
        assert!(
            !description.contains('\0'),
            "raw NUL must not reach the ask description, got {description:?}"
        );
        assert!(
            description.contains('␛'),
            "ESC should render as the visible marker, got {description:?}"
        );
        assert!(
            description.contains("before") && description.contains("after"),
            "the surrounding text must survive sanitization, got {description:?}"
        );
    }

    /// `\n` in the stderr tail passes through unescaped: a hook body's
    /// stderr is legitimately multi-line, unlike the cursor-manipulating
    /// control characters the sanitizer escapes.
    #[test]
    fn kaish_hook_exit_keeps_newlines_in_stderr_tail() {
        use super::{classify_kaish_hook_exit, KaishHookOutcome};
        let stderr = "line one\nline two\nline three";
        let KaishHookOutcome::Escalate(description) = classify_kaish_hook_exit(3, stderr, "i.t") else {
            panic!("exit 3 must escalate");
        };
        assert_eq!(description, stderr, "newlines must not be escaped or otherwise altered");
    }

    #[test]
    fn kaish_hook_exit_keeps_the_stderr_suffix() {
        use super::{classify_kaish_hook_exit, KaishHookOutcome};
        let stderr = format!("discarded-prefix:{}:retained-suffix", "x".repeat(600));
        let KaishHookOutcome::Escalate(description) = classify_kaish_hook_exit(3, &stderr, "i.t") else {
            panic!("exit 3 must escalate");
        };
        assert!(description.ends_with("retained-suffix"), "the newest stderr must survive: {description:?}");
        assert!(!description.contains("discarded-prefix"), "the tail must discard old stderr: {description:?}");
        assert!(description.chars().count() <= 512);
    }

    #[tokio::test]
    async fn cancelling_a_running_kaish_hook_awaits_cleanup_and_stops_the_call() {
        let mut policy = kaijutsu_types::TimeoutPolicy::default();
        policy.hook_body_timeout = Duration::from_millis(500);
        let (broker, kj) = wired_hook_ask_broker("hook-owner-cancel", policy).await;
        let kernel = kj.kernel().clone();
        let ctx = approval_call_context(&kj, "hook-owner-cancel");
        kernel.blocks().create_document(
            ctx.context_id, crate::DocumentKind::Conversation, None,
        ).unwrap();

        let server_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_calls = server_calls.clone();
        let server = Arc::new(MockServer::new("svc").with_tool("t").on_call(move |_| {
            observed_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(KernelToolResult::text("server ran")) }
        }));
        broker.register_silently(server, InstancePolicy::default()).await.unwrap();
        broker.hooks().write().await.pre_call.entries.extend([
            HookEntry {
                id: hook_id("cancelled-hook"),
                match_instance: None,
                match_tool: Some(GlobPattern("t".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Invoke(HookBody::Kaish(
                    "kj block create --role system --kind text --content hook-entered; \
                     while true; do sleep 0.01; done".into(),
                )),
                priority: 0,
                kaish_script_id: None,
            },
            HookEntry {
                id: hook_id("must-not-run-after-cancel"),
                match_instance: None,
                match_tool: Some(GlobPattern("t".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Invoke(HookBody::Kaish(
                    "kj block create --role system --kind text --content later-hook-ran".into(),
                )),
                priority: 1,
                kaish_script_id: None,
            },
        ]);

        let cancel = CancellationToken::new();
        let task = {
            let broker = broker.clone();
            let ctx = ctx.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { broker.call_tool(params("svc", "t"), &ctx, cancel).await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if kernel.blocks().block_snapshots(ctx.context_id).unwrap_or_default().iter()
                    .any(|block| block.content == "hook-entered")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("the hook must enter before cancellation");
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), task).await
            .expect("hook cancellation must await interpreter cleanup")
            .expect("hook task must not panic")
            .expect_err("owner cancellation must stop the call");
        assert!(matches!(error, McpError::Cancelled), "expected Cancelled, got {error:?}");
        let blocks = kernel.blocks().block_snapshots(ctx.context_id).unwrap();
        assert!(!blocks.iter().any(|block| block.content == "later-hook-ran"));
        assert_eq!(server_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_real_kaish_hook_timeout_finishes_as_a_gate_fault_without_running_the_server() {
        let mut policy = kaijutsu_types::TimeoutPolicy::default();
        policy.hook_body_timeout = Duration::from_millis(40);
        let (broker, kj) = wired_hook_ask_broker("hook-real-timeout", policy).await;
        let server_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_calls = server_calls.clone();
        let server = Arc::new(MockServer::new("svc").with_tool("t").on_call(move |_| {
            observed_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(KernelToolResult::text("server ran")) }
        }));
        broker.register_silently(server, InstancePolicy::default()).await.unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("timed-out-hook"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(
                "while true; do sleep 0.01; done".into(),
            )),
            priority: 0,
            kaish_script_id: None,
        });

        let error = tokio::time::timeout(
            Duration::from_secs(2),
            broker.call_tool(
                params("svc", "t"),
                &approval_call_context(&kj, "hook-real-timeout"),
                CancellationToken::new(),
            ),
        ).await.expect("the hook timeout must bound real execution")
            .expect_err("a hook timeout must fail closed through the gate");
        assert!(error.is_refusal(RefusalKind::Pending), "expected pending gate fault, got {error:?}");
        assert_eq!(server_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// `KJ_TOOL_PLAN` (`docs/gate-policy-tuning.md`): a shell hook body
    /// sees kaish's plan projection of the `command` argument. Three
    /// statements for `a && b; c | d; for f in x; do delete $f; done`, and
    /// `delete` appears as its own command inside the loop body — per-command
    /// granularity, finer than clauses. Entries are read by array position.
    #[tokio::test]
    async fn kj_tool_plan_projects_the_shell_command() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-plan").await;
        let ctx = approval_call_context(&kj, "kj_tool_plan_projects_the_shell_command");

        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("plan-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(
                "n=$(echo $KJ_TOOL_PLAN | jq -r '.statements|length')\n\
                 names=$(echo $KJ_TOOL_PLAN | jq -r '.statements[2].plan.commands|map(.name)|join(\",\")')\n\
                 test $n = 3 || exit 1\n\
                 case $names in *delete*) exit 0 ;; *) exit 1 ;; esac"
                    .into(),
            )),
            priority: 0,
            kaish_script_id: None,
        });

        let mut call = params("svc", "shell");
        call.arguments =
            serde_json::json!({ "command": "a && b; c | d; for f in x; do delete $f; done" });

        let result = broker
            .call_tool(call, &ctx, CancellationToken::new())
            .await
            .expect("KJ_TOOL_PLAN must carry three statements with `delete` inside the loop");
        assert!(!result.is_error);
    }

    /// `interpreter` on a python command object names where its program is:
    /// inline after `-c`, a heredoc on stdin, or a script path. The raw
    /// plan facts it is read from are pinned beside it, so a judge can rely
    /// on either. Each expectation is compared inside the hook body.
    #[tokio::test]
    async fn kj_tool_plan_names_a_python_program() {
        let cases = [
            (
                "python3 -c 'print(1)'",
                serde_json::json!({"language": "python", "source": "inline", "exact": true,
                    "code": {"literal": {"text": "'print(1)'", "value": "print(1)"}}, "args": []}),
                serde_json::json!({"literal": {"text": "'print(1)'", "value": "print(1)"}}),
                ".args[1]",
            ),
            (
                "python3 - <<'EOF'\nprint(1)\nEOF",
                serde_json::json!({"language": "python", "source": "stdin", "exact": true, "heredoc": 0,
                    "code": {"plain": "print(1)\n"}, "args": []}),
                serde_json::json!({"index": 0, "delimiter": "EOF", "literal": true, "strip_tabs": false,
                    "body": {"plain": "print(1)\n"}, "body_offset": 18}),
                ".heredocs[0]",
            ),
            (
                "python3 x.py",
                serde_json::json!({"language": "python", "source": "script",
                    "script": {"literal": {"text": "x.py", "value": "x.py"}}, "args": []}),
                serde_json::json!({"literal": {"text": "x.py", "value": "x.py"}}),
                ".args[0]",
            ),
        ];
        for (index, (command, interpreter, raw, raw_path)) in cases.into_iter().enumerate() {
            let (broker, _kernel, kj) = wired_kaish_broker(&format!("kaish-hook-python-{index}")).await;
            let ctx = approval_call_context(&kj, "kj_tool_plan_names_a_python_program");
            let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
            broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
            broker.hooks().write().await.pre_call.entries.push(HookEntry {
                id: hook_id("python-plan"),
                match_instance: None,
                match_tool: Some(GlobPattern("shell".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Invoke(HookBody::Kaish(format!(
                    "want=$(cat <<'WANT'\n{interpreter}\nWANT\n)\n\
                     raw=$(cat <<'WANT'\n{raw}\nWANT\n)\n\
                     got=$(echo $KJ_TOOL_PLAN | jq -r --argjson want \"$want\" --argjson raw \"$raw\" \
                       '.statements[0].plan.commands[0] | (.interpreter == $want) and ({raw_path} == $raw)')\n\
                     test \"$got\" = true || exit 1\n\
                     exit 0"
                ))),
                priority: 0,
                kaish_script_id: None,
            });
            let mut call = params("svc", "shell");
            call.arguments = serde_json::json!({ "command": command });
            let result = broker
                .call_tool(call, &ctx, CancellationToken::new())
                .await
                .unwrap_or_else(|error| panic!("KJ_TOOL_PLAN for `{command}` must carry {interpreter} and {raw}: {error:?}"));
            assert!(!result.is_error, "{command}");
        }
    }

    /// `clause` on every command object is exactly what
    /// `kj::plan_clauses::command_clause_texts` renders, at the same array
    /// position. The expected string is computed in Rust from the module and
    /// compared inside the hook body, so a change to the cut that misses the
    /// JSON twin (or vice versa) fails here rather than drifting apart
    /// unnoticed.
    #[tokio::test]
    async fn kj_tool_plan_clause_matches_the_shared_renderer() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-clause").await;
        let ctx = approval_call_context(&kj, "kj_tool_plan_clause_matches_the_shared_r");

        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        let command = "cat notes.txt | grep -i todo; kj block list";
        let expected = kaish_kernel::ast::plan::plan_program(command)
            .expect("test command must parse")
            .iter()
            .flat_map(crate::kj::plan_clauses::command_clause_texts)
            .collect::<Vec<_>>()
            .join("|");
        assert_eq!(
            expected, "cat notes.txt|grep -i todo|kj block list",
            "the renderer's own output is pinned here so this test cannot pass \
             by both sides being wrong the same way"
        );

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("clause-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(format!(
                "got=$(echo $KJ_TOOL_PLAN | jq -r '[.statements[].plan.commands[].clause] | join(\"|\")')\n\
                 test \"$got\" = \"{expected}\" || exit 1\n\
                 exit 0"
            ))),
            priority: 0,
            kaish_script_id: None,
        });

        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": command });

        let result = broker
            .call_tool(call, &ctx, CancellationToken::new())
            .await
            .expect("KJ_TOOL_PLAN's `clause` must match the shared renderer");
        assert!(!result.is_error);
    }

    /// `env` (`docs/gate-resume.md`, "The ask carries its free variables"): the classifier
    /// sees the same free-variable snapshot the ask records —
    /// `kj::env_snapshot::free_variable_values` called with the calling
    /// context's `context_env`. `FOO` is set, `BAZ` is free but unset, so
    /// its JSON value reads `null`.
    #[tokio::test]
    async fn kj_tool_plan_carries_the_free_variable_env_snapshot() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-plan-env").await;

        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        // `set_context_env` FK-references `contexts`, so the snapshot needs
        // a REGISTERED context — `CallContext::test()`'s random id was
        // never inserted and the write would fail closed.
        let context_id = crate::kj::test_helpers::register_context(
            &kj,
            Some("plan-env-check"),
            None,
            kaijutsu_types::PrincipalId::new(),
        );
        let ctx = CallContext::new(
            kaijutsu_types::PrincipalId::new(),
            context_id,
            kaijutsu_types::SessionId::new(),
            kj.kernel_id(),
        );
        kj.kernel_db()
            .lock()
            .set_context_env(ctx.context_id, "FOO", "bar")
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("plan-env-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(
                "foo=$(echo $KJ_TOOL_PLAN | jq -r '.env[] | select(.name==\"FOO\") | .value')\n\
                 baz=$(echo $KJ_TOOL_PLAN | jq -r '.env[] | select(.name==\"BAZ\") | .value')\n\
                 test \"$foo\" = bar || exit 1\n\
                 test \"$baz\" = null || exit 1"
                    .into(),
            )),
            priority: 0,
            kaish_script_id: None,
        });

        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": "echo ${FOO} ${BAZ}" });

        let result = broker
            .call_tool(call, &ctx, CancellationToken::new())
            .await
            .expect("KJ_TOOL_PLAN must carry the env snapshot with FOO=bar and BAZ unset");
        assert!(!result.is_error);
    }

    /// A wired broker plus a REGISTERED context. An ask row reads the
    /// context's cwd, so the random id `CallContext::test()` hands out is
    /// not enough here.
    async fn registered_shell_write_fixture(
        name: &str,
    ) -> (Arc<Broker>, Arc<crate::kj::KjDispatcher>, CallContext) {
        let (broker, _kernel, kj) = wired_kaish_broker(name).await;
        let ctx = approval_call_context(&kj, name);
        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();
        (broker, kj, ctx)
    }

    async fn push_shell_write_hook(broker: &Broker, id: &str, action: HookAction) {
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id(id),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action,
            priority: 0,
            kaish_script_id: None,
        });
    }

    /// The gate's answer path is ungated by construction: a program made
    /// only of `kj ledger` calls (or read-only `kj`) never reaches a PreCall
    /// hook, so an asking hook cannot deadlock the seat that has to answer.
    /// The same hook still fires for the same verb once anything else rides
    /// along in the program.
    ///
    /// Falsified by evaluating PreCall for the exempt program: the first
    /// call refuses and mints a pending ask.
    #[tokio::test]
    async fn a_ledger_answer_never_reaches_an_asking_hook() {
        let (broker, kj, ctx) = registered_shell_write_fixture("ledger-exempt").await;
        push_shell_write_hook(
            &broker,
            "ask-everything",
            HookAction::Ask(AskSpec { description: Some("asks about anything".into()) }),
        )
        .await;
        let db = kj.kernel_db();

        match broker.shell_pre_call_hooks("kj ledger allow 01a0-abc", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Proceed(_) => {}
            other => panic!("the answer path must proceed without a hook, got {other:?}"),
        }
        match broker.shell_pre_call_hooks("kj block list", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Proceed(_) => {}
            other => panic!("a read-only kj call must proceed without a hook, got {other:?}"),
        }
        assert!(
            db.lock().list_pending_asks().unwrap().is_empty(),
            "an exempt program must not mint an ask"
        );

        match broker
            .shell_pre_call_hooks(
                "kj ledger allow 01a0-abc; dd if=/dev/zero of=/tmp/x", &ctx,
                &CancellationToken::new(),
            )
            .await
        {
            ShellHookVerdict::Denied(_) => {}
            other => panic!("a mixed program is scored like any other, got {other:?}"),
        }
        assert_eq!(db.lock().list_pending_asks().unwrap().len(), 1);
    }

    /// A command that fails to parse leaves `KJ_TOOL_PLAN` unset and sets
    /// `KJ_TOOL_PLAN_ERROR` with the diagnostics — never a silently empty
    /// plan.
    #[tokio::test]
    async fn kj_tool_plan_error_is_set_on_parse_failure() {
        let (broker, _kernel, _kj) = wired_kaish_broker("kaish-hook-clauses-error").await;

        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("clause-error-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(
                // `[` is a banned command in kaish (gotcha_kaish.md); `[[ ]]`
                // is the real test surface.
                "[[ -n \"$KJ_TOOL_PLAN_ERROR\" ]] && [[ -z \"$KJ_TOOL_PLAN\" ]]".into(),
            )),
            priority: 0,
            kaish_script_id: None,
        });

        // An unterminated single-quote never parses.
        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": "echo 'unterminated" });

        let result = broker
            .call_tool(call, &CallContext::test(), CancellationToken::new())
            .await
            .expect("a parse failure must set KJ_TOOL_PLAN_ERROR and leave KJ_TOOL_PLAN unset");
        assert!(!result.is_error);
    }

    /// The literal `assets/defaults/rc/lib/create/S45-shell-guard.kai`
    /// seed — read from disk (not hand-copied into the test) so this test
    /// falsifies the SAME script rc runs, not an extracted/duplicated
    /// approximation of it.
    const SHELL_GUARD_SEED: &str =
        include_str!("../../../../assets/defaults/rc/lib/create/S45-shell-guard.kai");

    /// The `sh -c` guard: denies any
    /// `shell_write` command that routes through `sh`/`bash`/`zsh`/`dash` `-c`
    /// (optionally via `exec`) at a statement
    /// boundary or the start of the command, and lets everything else
    /// through — including three benign shapes a looser regex would block:
    /// `grep 'sh -c' file`, `echo "bash -c"`, and a commit message
    /// containing the substring `sh -c`.
    ///
    /// Installs the hook by running the REAL seed script through kaish
    /// (`kj hook add` and all), not by hand-building a `HookEntry` with an
    /// extracted/approximated body — so this exercises the seed's own
    /// `jq`-built action JSON, the same install path
    /// `kj::hook::tests::s45_shell_guard_installs_via_the_real_create_lifecycle`
    /// exercises via the full rc lifecycle; this test's focus is the
    /// guard's OWN matching logic once installed, falsified against the
    /// exact benign-vs-deny shapes below.
    #[tokio::test]
    async fn shell_guard_denies_sh_dash_c_and_allows_benign_shapes() {
        let (broker, kernel, kj) = wired_kaish_broker("shell-guard-falsify").await;
        let ctx = approval_call_context(&kj, "shell_guard_denies_sh_dash_c_and_allows_");

        // `HookBody::KaishPath` (docs/rc-on-disk.md) reads the
        // guard's body fresh from `/config/rc` at every fire, so this test
        // needs a real seeded rc tree mounted — the same seed the create
        // lifecycle installs from.
        let rc_dir = tempfile::tempdir().expect("create rc test dir");
        crate::seed_scripts::ensure_rc_seed_files(rc_dir.path())
            .expect("seed rc test files");
        kernel
            .mount(
                kaijutsu_types::paths::RC_ROOT,
                crate::vfs::backends::LocalBackend::new(rc_dir.path()),
            )
            .await;

        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        // Seed installation uses lifecycle authority to configure hooks;
        // ordinary hook bodies use the Internal execution policy.
        let principal = PrincipalId::new();
        let kaish = EmbeddedKaish::for_context(
            &kj,
            "rc",
            ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: kaijutsu_types::ContextId::new(), session: kaijutsu_types::SessionId::new(),
            },
            ShellPolicy::Rc(crate::rc::RcAuthority::for_test()), ShellCwd::Context,
            None,
            Arc::new(crate::runtime::synthesis::NoopBlockSource),
        )
            .await
            .expect("materialize kaish for installing the seed script");
        let install = kaish
            .execute_with_options(SHELL_GUARD_SEED, kaish_kernel::ExecuteOptions::default())
            .await
            .expect("S45-shell-guard.kai must not fault while installing");
        assert_eq!(
            install.code, 0,
            "S45-shell-guard.kai must install cleanly: {}",
            install.err
        );
        assert!(
            broker
                .hooks()
                .read()
                .await
                .pre_call
                .entries
                .iter()
                .any(|e| e.id.0 == "shell-escape-guard"),
            "the seed script must have installed the shell-escape-guard hook"
        );

        let denied = [
            "sh -c 'rm -rf /tmp/x'",
            "bash -c 'echo hi'",
            "exec sh -c 'echo hi'",
            "true; sh -c 'echo hi'",
            "true && bash -c 'echo hi'",
            "echo one | zsh -c 'echo two'",
            "(dash -c 'echo hi')",
            // Bundled short flags still carry `-c`; `-s` and no script at
            // all read commands from stdin.
            "bash -lc 'echo hi'",
            "bash -ec 'echo hi'",
            "bash -o pipefail -c 'echo hi'",
            "bash -s",
            "bash",
            "bash -",
            "echo 'echo hi' | sh",
            "sh <<'EOF'\necho hi\nEOF",
            "timeout 60 sh -c 'make'",
            "env perl -ne 'print'",
            // A path-qualified interpreter is the same interpreter.
            "/bin/sh -c 'echo hi'",
            "./bash -c 'echo hi'",
            "exec /bin/sh -c 'echo hi'",
            "sudo -u root /usr/bin/bash -c 'echo hi'",
            // A variable in the command word does not parse in kaish, so
            // there is no plan and the guard refuses.
            "${SH} -c 'echo hi'",
            // Code glued to its flag is one word.
            "perl -e1",
            "perl -lne1",
            "ruby -e1",
            "node -e1",
            "node --eval=1",
            "env node --print=1",
        ];
        // Every shape runs before the assertion, so one failure names every
        // shape that escaped.
        let mut escaped = Vec::new();
        for cmd in denied {
            let mut call = params("svc", "shell");
            call.arguments = serde_json::json!({ "command": cmd });
            match broker
                .call_tool(call, &ctx, CancellationToken::new())
                .await
            {
                Err(err) if err.is_refusal(RefusalKind::Denied) => {}
                other => escaped.push(format!("{cmd:?} -> {other:?}")),
            }
        }
        assert!(escaped.is_empty(), "the guard did not deny:\n{}", escaped.join("\n"));

        // A denial names its fix: write a script file and run the file.
        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": "bash -c 'echo hi'" });
        let err = broker.call_tool(call, &ctx, CancellationToken::new()).await
            .expect_err("bash -c is denied");
        let text = format!("{err}");
        assert!(text.contains("script file") && text.contains("`./FILE`"), "the denial names the fix: {text}");

        // A command kaish cannot parse is a syntax error, not a policy
        // denial: say so, carry kaish's message, and name both fixes.
        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": "for x in a b; do echo $x; done | (cat)" });
        let err = broker.call_tool(call, &ctx, CancellationToken::new()).await
            .expect_err("an unparseable command is denied");
        let text = format!("{err}");
        assert!(text.contains("kaish cannot parse this command") && text.contains("help syntax")
            && text.contains("script file"), "the parse denial names its cause and fixes: {text}");
        assert!(!text.contains("no execution plan"), "{text}");

        // kaish's error quotes the command, and the broker keeps only the
        // tail of a hook's stderr. A long command must not push the cause
        // off the front.
        let long = format!("for h in {}; do echo $h; done | (cat)", "abc ".repeat(200));
        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": long });
        let err = broker.call_tool(call, &ctx, CancellationToken::new()).await
            .expect_err("an unparseable command is denied");
        let text = format!("{err}");
        assert!(text.contains("kaish cannot parse this command") && text.contains("script file"),
            "a long command keeps the cause and the fix: {text}");

        // Data-position occurrences of `sh -c` must not be blocked (a regex
        // hook matching the substring anywhere would):
        let benign = [
            "grep 'sh -c' file",
            "echo \"bash -c\"",
            "git commit -m \"note: sh -c is banned here\"",
            "python3 script.py",
            // A shell that runs a script file is ordinary work: the file is
            // there to read. Flags after the script belong to the script.
            "bash run.sh",
            "sh ./build.sh --clean",
            "bash -e -x run.sh",
            "bash -o pipefail run.sh",
            "bash run.sh -c foo",
            "/bin/sh /app/check.sh",
            "sudo -u user /app/deploy.sh",
            "sudo -u user bash /app/deploy.sh",
            "timeout 60 bash run.sh",
            // Python is identified by its wrapped command, so its inline
            // code is a value a judge can read.
            "python3 -c 'print(1)'",
            "python -c 'print(1)'",
            "python3 -cprint",
            "/usr/bin/python3 -c 'print(1)'",
            // A flag whose argument is glued on is not an inline-code flag.
            "python3 -mjson.tool data.json",
            "python3 -mcProfile script.py",
            "perl -Mstrict script.pl",
            "ruby -rset script.rb",
            "node --enable-source-maps app.js",
        ];
        let mut blocked = Vec::new();
        for cmd in benign {
            let mut call = params("svc", "shell");
            call.arguments = serde_json::json!({ "command": cmd });
            let result = broker
                .call_tool(call, &ctx, CancellationToken::new())
                .await;
            if result.is_err() {
                blocked.push(format!("{cmd:?} -> {result:?}"));
            }
        }
        assert!(blocked.is_empty(), "the guard denied benign shapes:\n{}", blocked.join("\n"));
    }

    /// `kj` is callable from inside a kaish hook body once
    /// `set_kj_dispatcher` is wired. The script invokes `kj context list`
    /// — exits 0 only if the kj builtin is registered in the hook
    /// session's tool registry. Also asserts overlay env vars are
    /// non-empty.
    #[tokio::test]
    async fn kaish_hook_can_call_kj() {
        use crate::drift::shared_drift_router;
        use crate::kj::KjDispatcher;

        let kernel = Arc::new(crate::Kernel::new_ephemeral("kaish-hook-kj-test").await);
        // Reuse the kernel's own block store + db — new_ephemeral already
        // built them (and kernel.file_cache() over them), so a separately
        // built pair here would be a second, incoherent instance.
        let store = kernel.blocks().clone();
        let kernel_db = kernel
            .blocks()
            .db()
            .expect("new_ephemeral wires a persistent KernelDb")
            .clone();
        let _kernel_id = kaijutsu_types::KernelId::new();
        let drift = shared_drift_router();
        let kj_dispatcher = Arc::new(KjDispatcher::new(
            drift,
            store.clone(),
            kernel_db,
                        kernel.clone(),
        ));
        kj_dispatcher.set_self_arc();

        let broker = kernel.broker().clone();
        broker.set_documents(store).await;
        broker.set_kernel(&kernel).await;
        broker.set_kj_dispatcher(&kj_dispatcher).await;
        // Hook-pipeline test, not a capability test: relax deny-by-default so
        // the unbound CallContext::test() reaches the hook.
        broker.relax_unbound_deny_for_test();

        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        // The hook body invokes `kj` AND inspects an overlay env var.
        // Fails with non-zero exit (and thus a Deny outcome) if either
        // the var is missing or `kj` isn't callable.
        let body = "[[ -n \"$KJ_HOOK_TOOL\" ]] && [[ -n \"$KJ_HOOK_PHASE\" ]] && kj context list";

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-kj"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("hook with kj invocation should succeed");
        assert!(!result.is_error);
    }

    /// A panic inside a hook body must not leak the depth counter. After
    /// the panic, subsequent calls still work at depth 0.
    #[tokio::test]
    async fn panicking_hook_body_does_not_leak_depth() {
        struct Panicker;
        #[async_trait]
        impl Hook for Panicker {
            async fn invoke(
                &self,
                _params: &KernelCallParams,
                _ctx: &CallContext,
                _cancel: &CancellationToken,
            ) -> McpResult<()> {
                panic!("simulated hook body panic");
            }
        }

        let broker = Arc::new(Broker::new());
        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("panicker"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Builtin {
                name: "test.panicker".into(),
                hook: Arc::new(Panicker),
            }),
            priority: 0,
            kaish_script_id: None,
        });

        let broker2 = broker.clone();
        let panic_result = tokio::spawn(async move {
            broker2
                .call_tool(params("svc", "t"), &CallContext::test(), CancellationToken::new())
                .await
        })
        .await;
        assert!(
            panic_result.is_err(),
            "expected task to panic from hook body; got {panic_result:?}"
        );

        // Remove the panicking hook so subsequent calls aren't blocked.
        broker.hooks().write().await.pre_call.entries.clear();

        // If the drop guard did its job, the counter is back to 0 and the
        // next call succeeds without hitting HookRecursionLimit.
        broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }

    /// Resource-flush emission also goes through OnNotification. A
    /// ShortCircuit hook on the resource_updated synth skips that subscriber
    /// — no child Resource block lands under that context's parent.
    #[tokio::test]
    async fn on_notification_fires_for_resource_flush_success_path() {
        let (broker, store, ctx) = wired_broker().await;
        let (_kernel, _dispatcher) =
            wire_runtime_owner(&broker, "notification-resource-flush").await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res").with_text_resource("file:///a", "initial"),
        );
        let tx = server.sender();
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let mut call_ctx = CallContext::test();
        call_ctx.context_id = ctx;
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        let root_blocks_before = resource_blocks_in(&store, ctx).len();
        assert_eq!(
            root_blocks_before, 1,
            "subscribe auto-reads, producing the root block",
        );

        // Short-circuit the resource-update synth so the flush does not emit
        // a child.
        broker
            .hooks()
            .write()
            .await
            .on_notification
            .entries
            .push(HookEntry {
                id: hook_id("no-res-updates"),
                match_instance: None,
                match_tool: Some(GlobPattern("__notification.resource_updated".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::ShortCircuit(KernelToolResult::text("swallowed")),
                priority: 0,
                kaish_script_id: None,
            });

        for _ in 0..5 {
            let _ = tx.send(ServerNotification::ResourceUpdated {
                uri: "file:///a".into(),
            });
        }
        sleep(Duration::from_millis(700)).await;

        let after = resource_blocks_in(&store, ctx).len();
        assert_eq!(
            after, root_blocks_before,
            "ShortCircuit OnNotification must prevent the child resource block",
        );
    }

    // ── Binding mutation and ListTools filtering ───────────────

    /// A model block in `ctx`: its model has seen a roster, so roster changes
    /// are news.
    fn model_has_run_in(store: &SharedBlockStore, ctx: ContextId) {
        store.insert_block_as(ctx, None, None, kaijutsu_types::Role::Model, kaijutsu_types::BlockKind::Text,
            "earlier reply", kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain, None).unwrap();
    }

    /// Before the context's model has run, a binding change announces
    /// nothing: the first request carries the whole roster.
    #[tokio::test]
    async fn bind_before_the_model_has_run_emits_nothing() {
        let (broker, store, ctx) = wired_broker().await;
        let server = Arc::new(MockServer::new("svc").with_tool("ping"));
        broker.register_silently(server, InstancePolicy::default()).await.unwrap();
        broker.bind(ctx, InstanceId::new("svc")).await.unwrap();
        assert!(notifications_in(&store, ctx).is_empty(), "no roster to change yet");
        model_has_run_in(&store, ctx);
        broker.unbind(ctx, &InstanceId::new("svc")).await.unwrap();
        assert_eq!(notifications_in(&store, ctx).len(), 1, "after a model turn, the change is news");
    }

    /// `bind` with a previously-registered instance emits a single
    /// `ToolAdded` block into the calling context listing every tool that
    /// instance advertises. D-35 coalesced: one block per (instance, batch),
    /// not one block per tool.
    #[tokio::test]
    async fn bind_emits_coalesced_tool_added_for_newly_visible_tools() {
        let (broker, store, ctx) = wired_broker().await;
        model_has_run_in(&store, ctx);
        // Register first (so tool_snapshots has the instance's tools) with
        // no binding for this context yet — suppress the synthetic
        // ToolAdded from register so we only measure the bind's emission.
        let server = Arc::new(
            MockServer::new("svc")
                .with_tool("ping")
                .with_tool("pong"),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        assert!(
            notifications_in(&store, ctx).is_empty(),
            "silent register should not emit notifications",
        );

        broker.bind(ctx, InstanceId::new("svc")).await.unwrap();

        let notifs = notifications_in(&store, ctx);
        assert_eq!(notifs.len(), 1, "expected one coalesced ToolAdded for the instance");
        let n = &notifs[0];
        assert_eq!(n.kind, kaijutsu_types::NotificationKind::ToolAdded);
        assert_eq!(n.instance, "svc");
        assert_eq!(n.count, Some(2));
        let mut tools = n.tools.clone();
        tools.sort();
        assert_eq!(tools, vec!["ping".to_string(), "pong".to_string()]);
    }

    /// `unbind` emits `ToolRemoved` for every tool that *was* visible through
    /// the bound instance.
    #[tokio::test]
    async fn unbind_emits_tool_removed() {
        let (broker, store, ctx) = wired_broker().await;
        model_has_run_in(&store, ctx);
        let server = Arc::new(MockServer::new("svc").with_tool("ping"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.bind(ctx, InstanceId::new("svc")).await.unwrap();
        // One ToolAdded from bind so far.
        assert_eq!(notifications_in(&store, ctx).len(), 1);

        broker.unbind(ctx, &InstanceId::new("svc")).await.unwrap();

        let notifs = notifications_in(&store, ctx);
        assert_eq!(notifs.len(), 2, "expected ToolAdded + ToolRemoved");
        // `notifications_in` returns reverse-chronological; assert on the set
        // of (kind, tool) pairs rather than positional order.
        assert!(
            notifs
                .iter()
                .any(|n| n.kind == kaijutsu_types::NotificationKind::ToolRemoved
                    && n.tools.iter().any(|t| t == "ping")),
            "expected a ToolRemoved listing ping; got {notifs:#?}",
        );
    }

    /// `set_binding` with a wholesale-different binding fires per-instance
    /// ToolAdded / ToolRemoved reflecting the set difference — not one
    /// blanket ToolsChanged. Guards the diff computation against
    /// over/under-emission.
    #[tokio::test]
    async fn set_binding_diff_fires_per_added_and_removed_instance() {
        let (broker, store, ctx) = wired_broker().await;
        model_has_run_in(&store, ctx);
        let a = Arc::new(MockServer::new("a").with_tool("alpha"));
        let b = Arc::new(MockServer::new("b").with_tool("beta").with_tool("gamma"));
        broker
            .register_silently(a, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .register_silently(b, InstancePolicy::default())
            .await
            .unwrap();

        // Start with {a}
        broker
            .set_binding(ctx, ContextToolBinding::with_instances(vec![InstanceId::new("a")]))
            .await.unwrap();
        assert_eq!(
            notifications_in(&store, ctx).len(),
            1,
            "a.alpha added",
        );

        // Swap to {b} — expect ToolAdded for b (beta+gamma), ToolRemoved for a (alpha).
        broker
            .set_binding(ctx, ContextToolBinding::with_instances(vec![InstanceId::new("b")]))
            .await.unwrap();
        // Cumulative blocks across both set_binding calls (D-35 coalesced —
        // one block per instance per mutation, not one block per tool):
        //   first bind  → 1 ToolAdded(a, [alpha])
        //   swap to b   → 1 ToolAdded(b, [beta, gamma]) + 1 ToolRemoved(a, [alpha])
        // So: 2 ToolAdded blocks, 1 ToolRemoved block. Each block's tool
        // names live in `tools`. Positional ordering across blocks is not
        // load-bearing here — the set of emissions is.
        let notifs = notifications_in(&store, ctx);
        let added: Vec<(&str, Vec<String>)> = notifs
            .iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::ToolAdded)
            .map(|n| {
                let mut tools = n.tools.clone();
                tools.sort();
                (n.instance.as_str(), tools)
            })
            .collect();
        let removed: Vec<(&str, Vec<String>)> = notifs
            .iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::ToolRemoved)
            .map(|n| {
                let mut tools = n.tools.clone();
                tools.sort();
                (n.instance.as_str(), tools)
            })
            .collect();
        assert_eq!(added.len(), 2, "2 cumulative ToolAdded blocks; got {added:?}");
        assert!(added.contains(&("a", vec!["alpha".to_string()])));
        assert!(added.contains(&("b", vec!["beta".to_string(), "gamma".to_string()])));
        assert_eq!(removed, vec![("a", vec!["alpha".to_string()])]);
    }

    /// A `*` binding names no instance, so the diff must expand it over the
    /// snapshot the way `list_visible_tools` does, or the context sees the
    /// tools and never hears that they arrived or left.
    #[tokio::test]
    async fn set_binding_diff_covers_a_star_binding() {
        let (broker, store, ctx) = wired_broker().await;
        model_has_run_in(&store, ctx);
        let a = Arc::new(MockServer::new("a").with_tool("alpha"));
        broker
            .register_silently(a, InstancePolicy::default())
            .await
            .unwrap();

        let star = ContextToolBinding {
            all_instances: true,
            ..Default::default()
        };
        broker.set_binding(ctx, star).await.unwrap();
        let notifs = notifications_in(&store, ctx);
        assert_eq!(notifs.len(), 1, "one ToolAdded for a.alpha; got {notifs:?}");
        assert_eq!(notifs[0].kind, kaijutsu_types::NotificationKind::ToolAdded);
        assert_eq!(notifs[0].tools, vec!["alpha".to_string()]);

        broker
            .set_binding(ctx, ContextToolBinding::new())
            .await
            .unwrap();
        let removed: Vec<NotificationPayload> = notifications_in(&store, ctx)
            .into_iter()
            .filter(|n| n.kind == kaijutsu_types::NotificationKind::ToolRemoved)
            .collect();
        assert_eq!(removed.len(), 1, "one ToolRemoved when `*` is revoked; got {removed:?}");
        assert_eq!(removed[0].tools, vec!["alpha".to_string()]);
    }

    /// A binding row references its context by foreign key, so writing one
    /// for a context the DB does not know fails. That failure must reach the
    /// caller, and must not leave a cache entry the next boot forgets.
    #[tokio::test]
    async fn set_binding_that_cannot_persist_is_an_error_and_not_cached() {
        use crate::kernel_db::KernelDb;
        let broker = Arc::new(Broker::new());
        let kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        broker.set_db(kernel_db).await;
        let ctx = ContextId::new();

        let err = broker
            .set_binding(
                ctx,
                ContextToolBinding::with_instances(vec![InstanceId::new("svc")]),
            )
            .await
            .expect_err("an unregistered context cannot hold a durable binding");
        assert!(
            matches!(err, McpError::BindingNotPersisted { context, .. } if context == ctx),
            "{err:?}"
        );
        assert!(
            broker.binding(&ctx).await.is_none(),
            "a failed write leaves no cache entry"
        );
    }

    /// R1 mitigation: if an unbind→rebind cycle lands on the same
    /// `(instance, tool_name)` pair set, no spurious diff is emitted. The
    /// plan specifically calls this case out as a pitfall to guard.
    #[tokio::test]
    async fn set_binding_no_emission_when_pairs_unchanged() {
        let (broker, store, ctx) = wired_broker().await;
        model_has_run_in(&store, ctx);
        let server = Arc::new(MockServer::new("svc").with_tool("ping"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let b = ContextToolBinding::with_instances(vec![InstanceId::new("svc")]);
        broker.set_binding(ctx, b.clone()).await.unwrap();
        let after_first = notifications_in(&store, ctx).len();
        assert_eq!(after_first, 1, "first set_binding emits ToolAdded");

        // Re-apply an identical binding. Pair set is unchanged → no diff.
        broker.set_binding(ctx, b).await.unwrap();
        assert_eq!(
            notifications_in(&store, ctx).len(),
            after_first,
            "identical set_binding must not emit",
        );
    }

    /// D-56 exit #7(a): a `ListTools Deny` hook strips the tool from the
    /// visible set. `kj://kernel/tools`-style kernel-wide enumeration via
    /// `list_tools` (not `list_visible_tools`) stays honest — asserted in
    /// a sibling test.
    #[tokio::test]
    async fn list_tools_deny_strips_tool_from_visible_set() {
        let (broker, _store, ctx) = wired_broker().await;
        let server = Arc::new(
            MockServer::new("files")
                .with_tool("file_read")
                .with_tool("file_write"),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.bind(ctx, InstanceId::new("files")).await.unwrap();

        // Install a ListTools Deny on file_write.
        broker
            .hooks()
            .write()
            .await
            .list_tools
            .entries
            .push(HookEntry {
                id: hook_id("no-writes"),
                match_instance: Some(GlobPattern("files".into())),
                match_tool: Some(GlobPattern("file_write".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Deny("read-only context".into()),
                priority: 0,
                kaish_script_id: None,
            });

        let call_ctx = {
            let mut c = CallContext::test();
            c.context_id = ctx;
            c
        };
        let visible: Vec<String> = broker
            .list_visible_tools(ctx, &call_ctx)
            .await
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(visible.contains(&"file_read".to_string()));
        assert!(
            !visible.iter().any(|n| n.contains("file_write")),
            "file_write must be hidden by ListTools Deny; saw {visible:?}",
        );
    }

    /// D-56 exit #7(b): a tool hidden by `ListTools Deny` is also
    /// uncallable from that context — `call_tool` returns `ToolNotFound`
    /// because the filter strips the tool before sticky resolution, so
    /// `name_map` has no entry pointing at it.
    #[tokio::test]
    async fn list_tools_deny_makes_tool_uncallable_via_this_binding() {
        let (broker, _store, ctx) = wired_broker().await;
        let server = Arc::new(
            MockServer::new("files")
                .with_tool("file_read")
                .with_tool("file_write"),
        );
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.bind(ctx, InstanceId::new("files")).await.unwrap();

        broker
            .hooks()
            .write()
            .await
            .list_tools
            .entries
            .push(HookEntry {
                id: hook_id("no-writes"),
                match_instance: Some(GlobPattern("files".into())),
                match_tool: Some(GlobPattern("file_write".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Deny("read-only".into()),
                priority: 0,
                kaish_script_id: None,
            });

        // Prime the binding's name_map by listing visible tools first.
        let call_ctx = {
            let mut c = CallContext::test();
            c.context_id = ctx;
            c
        };
        let _ = broker.list_visible_tools(ctx, &call_ctx).await.unwrap();

        // Attempt to call the hidden tool directly via call_tool. The
        // invocation is what the kernel's dispatch path does: resolve the
        // visible name against the binding then hit `call_tool`. Since
        // `file_write` was filtered out of resolution, the binding's
        // `resolve` returns None for it — callers will short-circuit to
        // `ToolNotFound`. This test exercises the contract at the broker
        // level by calling `call_tool` with the raw (instance, tool)
        // pair: that path still runs PreCall hooks etc., but the D-56
        // contract says the tool is conceptually gone from this binding.
        // We assert the indirect-resolution failure here: binding.resolve
        // must be None for file_write.
        let binding = broker.binding(&ctx).await.unwrap();
        assert!(
            binding.resolve("file_write").is_none(),
            "ListTools-Denied tool must not land in name_map",
        );
    }

    /// `ListTools Log` observes without stripping. Negative control for the
    /// Deny-strips tests and positive control for Log as a valid action.
    #[tokio::test]
    async fn list_tools_log_does_not_strip() {
        let (broker, _store, ctx) = wired_broker().await;
        let server = Arc::new(MockServer::new("files").with_tool("file_read"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker.bind(ctx, InstanceId::new("files")).await.unwrap();

        broker
            .hooks()
            .write()
            .await
            .list_tools
            .entries
            .push(HookEntry {
                id: hook_id("observe-only"),
                match_instance: Some(GlobPattern("files".into())),
                match_tool: Some(GlobPattern("*".into())),
                match_context: None,
                match_principal: None,
                action: HookAction::Log(super::super::hook_table::LogSpec {
                    target: "observe".into(),
                    level: tracing::Level::INFO,
                }),
                priority: 0,
                kaish_script_id: None,
            });

        let call_ctx = {
            let mut c = CallContext::test();
            c.context_id = ctx;
            c
        };
        let visible: Vec<String> = broker
            .list_visible_tools(ctx, &call_ctx)
            .await
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(visible, vec!["file_read".to_string()]);
    }

    // ── Hook persistence round-trip ────────────────────────────────────
    //
    // These tests exercise the round-trip: in-memory HookTables →
    // `persist_hook_insert` → SQLite → `set_db` → hydrate → HookTables.
    // An end-to-end test stitches this through the admin handler; these
    // tests isolate each direction.

    fn hook_db() -> DbHandle {
        use crate::kernel_db::KernelDb;
        Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()))
    }

    fn log_entry(id: &str, match_tool: Option<&str>) -> super::HookEntry {
        super::HookEntry {
            id: super::HookId(id.into()),
            match_instance: None,
            match_tool: match_tool.map(|s| super::super::hook_table::GlobPattern(s.into())),
            match_context: None,
            match_principal: None,
            action: super::HookAction::Log(super::super::hook_table::LogSpec {
                target: "kaijutsu::hooks::test".into(),
                level: tracing::Level::INFO,
            }),
            priority: 0,
            kaish_script_id: None,
        }
    }

    /// `set_db` eagerly loads hook rows into `HookTables` in
    /// priority/insertion order — the hydrate half of the persistence
    /// loop. Guards against "restart silently drops hooks."
    #[tokio::test]
    async fn hooks_hydrate_on_set_db() {
        use crate::kernel_db::HookRow;
        let db = hook_db();

        // Seed the DB directly. Two pre_call hooks at different priorities
        // plus a post_call hook — hydrate must fan them into the right
        // tables and order pre_call by priority ASC.
        {
            let guard = db.lock();
            for row in [
                HookRow {
                    hook_id: "pc-high".into(),
                    phase: "pre_call".into(),
                    priority: 10,
                    match_instance: None,
                    match_tool: None,
                    match_context: None,
                    match_principal: None,
                    action_kind: "log".into(),
                    action_builtin_name: None,
                    action_kaish_body: None,
                    action_kaish_script_id: None,
                    action_kaish_path: None,
                    action_result_text: None,
                    action_is_error: None,
                    action_deny_reason: None,
                    action_log_target: Some("x".into()),
                    action_log_level: Some("info".into()),
                    action_ask_description: None,
                },
                HookRow {
                    hook_id: "pc-low".into(),
                    phase: "pre_call".into(),
                    priority: 0,
                    match_instance: None,
                    match_tool: None,
                    match_context: None,
                    match_principal: None,
                    action_kind: "log".into(),
                    action_builtin_name: None,
                    action_kaish_body: None,
                    action_kaish_script_id: None,
                    action_kaish_path: None,
                    action_result_text: None,
                    action_is_error: None,
                    action_deny_reason: None,
                    action_log_target: Some("x".into()),
                    action_log_level: Some("info".into()),
                    action_ask_description: None,
                },
                HookRow {
                    hook_id: "post".into(),
                    phase: "post_call".into(),
                    priority: 0,
                    match_instance: None,
                    match_tool: None,
                    match_context: None,
                    match_principal: None,
                    action_kind: "log".into(),
                    action_builtin_name: None,
                    action_kaish_body: None,
                    action_kaish_script_id: None,
                    action_kaish_path: None,
                    action_result_text: None,
                    action_is_error: None,
                    action_deny_reason: None,
                    action_log_target: Some("x".into()),
                    action_log_level: Some("info".into()),
                    action_ask_description: None,
                },
            ] {
                guard.insert_hook(&row).unwrap();
            }
        }

        let broker = Arc::new(Broker::new());
        broker.set_db(db).await;

        let hooks = broker.hooks().read().await;
        // pre_call ordered by priority ASC: pc-low (0) then pc-high (10).
        let pre_ids: Vec<&str> = hooks.pre_call.entries.iter().map(|e| e.id.0.as_str()).collect();
        assert_eq!(pre_ids, vec!["pc-low", "pc-high"]);
        // post_call has exactly the one hook.
        let post_ids: Vec<&str> = hooks.post_call.entries.iter().map(|e| e.id.0.as_str()).collect();
        assert_eq!(post_ids, vec!["post"]);
        // Other tables are empty.
        assert!(hooks.on_error.entries.is_empty());
        assert!(hooks.on_notification.entries.is_empty());
        assert!(hooks.list_tools.entries.is_empty());
    }

    /// `persist_hook_insert` writes a row that `load_all_hooks` returns.
    /// The persist half of the loop; exercise without the admin handler
    /// so failure points are obvious.
    #[tokio::test]
    async fn persist_hook_insert_writes_row() {
        let db = hook_db();
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;

        let entry = log_entry("h1", Some("file_*"));
        broker
            .persist_hook_insert(McpHookPhase::PreCall, &entry)
            .await
            .unwrap();

        let rows = db.lock().load_all_hooks().unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.hook_id, "h1");
        assert_eq!(r.phase, "pre_call");
        assert_eq!(r.match_tool.as_deref(), Some("file_*"));
        assert_eq!(r.action_kind, "log");
    }

    /// `persist_hook_delete` removes the row written by insert.
    #[tokio::test]
    async fn persist_hook_delete_removes_row() {
        let db = hook_db();
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;

        broker
            .persist_hook_insert(McpHookPhase::PreCall, &log_entry("h-del", None))
            .await
            .unwrap();
        assert_eq!(db.lock().load_all_hooks().unwrap().len(), 1);

        broker.persist_hook_delete("h-del").await.unwrap();
        assert_eq!(db.lock().load_all_hooks().unwrap().len(), 0);

        // Idempotent — deleting again is fine.
        broker.persist_hook_delete("h-del").await.unwrap();
    }

    /// A failed durable write surfaces as `Err`, never a swallowed warn —
    /// the operator has to be able to observe it, and the caller relies on
    /// the `Err` to leave the in-memory mirror untouched. Forced with a
    /// duplicate `hook_id` (the PK), which `insert_hook` rejects.
    #[tokio::test]
    async fn persist_hook_insert_surfaces_write_failure() {
        let db = hook_db();
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;

        let entry = log_entry("dup", None);
        broker
            .persist_hook_insert(McpHookPhase::PreCall, &entry)
            .await
            .expect("first insert occupies the PK");

        let second = broker.persist_hook_insert(McpHookPhase::PreCall, &entry).await;
        assert!(
            second.is_err(),
            "duplicate hook_id must surface as Err, not a silent warn",
        );
        // The failed write left no partial/duplicate state behind.
        assert_eq!(db.lock().load_all_hooks().unwrap().len(), 1);
    }

    /// No DB wired (bootstrap / tests) is a legitimate no-op, not a failure:
    /// in-memory is authoritative there, so persistence returns `Ok`.
    #[tokio::test]
    async fn persist_hook_insert_no_db_is_ok() {
        let broker = Arc::new(Broker::new());
        broker
            .persist_hook_insert(McpHookPhase::PreCall, &log_entry("x", None))
            .await
            .expect("no DB wired is Ok, not an error");
        broker
            .persist_hook_delete("x")
            .await
            .expect("delete with no DB wired is Ok too");
    }

    /// A row with an `action_builtin_name` not in the registry is
    /// skipped at hydrate time with a warn — the kernel must not brick
    /// on a single bad row (stale builtin rename, manual SQL typo). The
    /// surrounding valid rows still load.
    #[tokio::test]
    async fn hydrate_skips_unknown_builtin_and_keeps_valid_rows() {
        use crate::kernel_db::HookRow;
        let db = hook_db();
        {
            let guard = db.lock();
            guard
                .insert_hook(&HookRow {
                    hook_id: "bad".into(),
                    phase: "pre_call".into(),
                    priority: 0,
                    match_instance: None,
                    match_tool: None,
                    match_context: None,
                    match_principal: None,
                    action_kind: "builtin_invoke".into(),
                    action_builtin_name: Some("no_such_builtin".into()),
                    action_kaish_body: None,
                    action_kaish_script_id: None,
                    action_kaish_path: None,
                    action_result_text: None,
                    action_is_error: None,
                    action_deny_reason: None,
                    action_log_target: None,
                    action_log_level: None,
                    action_ask_description: None,
                })
                .unwrap();
            guard
                .insert_hook(&HookRow {
                    hook_id: "good".into(),
                    phase: "pre_call".into(),
                    priority: 0,
                    match_instance: None,
                    match_tool: None,
                    match_context: None,
                    match_principal: None,
                    action_kind: "log".into(),
                    action_builtin_name: None,
                    action_kaish_body: None,
                    action_kaish_script_id: None,
                    action_kaish_path: None,
                    action_result_text: None,
                    action_is_error: None,
                    action_deny_reason: None,
                    action_log_target: Some("x".into()),
                    action_log_level: Some("info".into()),
                    action_ask_description: None,
                })
                .unwrap();
        }

        let broker = Arc::new(Broker::new());
        broker.set_db(db).await;

        let hooks = broker.hooks().read().await;
        let ids: Vec<&str> = hooks.pre_call.entries.iter().map(|e| e.id.0.as_str()).collect();
        // The bad row is silently skipped (warn logged); the good row loaded.
        assert_eq!(ids, vec!["good"]);
    }

    // ── Phase-specific overlay vars (KJ_TOOL_RESULT / KJ_TOOL_ERROR) ──

    /// Helper: a kernel + broker + store wired together for kaish hook
    /// tests. Returns `(broker, kernel)` so callers can register tools and
    /// hooks freely; the kernel is held to prevent the `Weak` inside the
    /// broker from upgrading to `None` mid-test.
    /// Wire a broker for hook tests: documents, kernel, and a `kj` dispatcher.
    /// The dispatcher is returned (not just set) because the broker holds a
    /// `Weak` to it — kaish hooks materialize their shell through the
    /// dispatcher, so it must outlive the call. Drop it and the hook can't
    /// upgrade the weak ref.
    async fn wired_kaish_broker(
        name: &str,
    ) -> (
        Arc<Broker>,
        Arc<crate::Kernel>,
        Arc<crate::kj::KjDispatcher>,
    ) {
        use crate::drift::shared_drift_router;
        use crate::kj::KjDispatcher;

        let kernel = Arc::new(crate::Kernel::new_ephemeral(name).await);
        // Reuse the kernel's own block store + db (see kaish_hook_can_call_kj)
        // rather than building a second, incoherent pair.
        let store = kernel.blocks().clone();
        let kernel_db = kernel
            .blocks()
            .db()
            .expect("new_ephemeral wires a persistent KernelDb")
            .clone();
        let kj_dispatcher = Arc::new(KjDispatcher::new(
            shared_drift_router(),
            store.clone(),
            kernel_db,
            kernel.clone(),
        ));
        kj_dispatcher.set_self_arc();

        let broker = kernel.broker().clone();
        broker.set_documents(store).await;
        broker.set_kernel(&kernel).await;
        broker.set_kj_dispatcher(&kj_dispatcher).await;
        // These hook-pipeline tests use unbound CallContext::test(); they are
        // not about the capability gate, so relax the kernel's deny-by-default.
        broker.relax_unbound_deny_for_test();
        (broker, kernel, kj_dispatcher)
    }

    /// `wired_kaish_broker` plus a `/config/kernel` mount holding `toml`
    /// as `gate.toml`. The tempdir rides back so the mount outlives the
    /// test body.
    async fn wired_kaish_broker_with_gate_toml(
        name: &str,
        toml: &str,
    ) -> (
        Arc<Broker>,
        Arc<crate::Kernel>,
        Arc<crate::kj::KjDispatcher>,
        tempfile::TempDir,
    ) {
        let (broker, kernel, kj) = wired_kaish_broker(name).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(crate::kj::gate_policy::GATE_CONFIG_FILE), toml).unwrap();
        assert!(
            kernel
                .mount(
                    kaijutsu_types::paths::CONFIG_ROOT,
                    crate::vfs::LocalBackend::new(dir.path()),
                )
                .await,
            "the ephemeral kernel must accept a /config/kernel mount"
        );
        (broker, kernel, kj, dir)
    }

    fn shell_write_call(command: &str) -> KernelCallParams {
        let mut call = params("svc", "shell");
        call.arguments = serde_json::json!({ "command": command });
        call
    }

    /// A deny-tier statement is refused at PreCall before any hook runs,
    /// and the refusal names the layer and key rather than a hook.
    ///
    /// Falsified by removing the Deny arm at PreCall: the Ask hook fires
    /// and the call comes back pending instead of denied.
    #[tokio::test]
    async fn a_deny_tier_statement_is_refused_at_pre_call_naming_the_layer_and_key() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("gate-toml-deny", "[global]\ndeny = [\"dd\"]\n").await;
        let ctx = approval_call_context(&kj, "a_deny_tier_statement_is_refused_at_pre_");
        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
        push_shell_write_hook(&broker, "asker", HookAction::Ask(AskSpec { description: None })).await;

        let err = broker
            .call_tool(shell_write_call("dd if=/dev/zero of=/dev/sda"), &ctx, CancellationToken::new())
            .await
            .expect_err("a deny-tier statement must be refused");
        let text = err.to_string();
        assert!(
            text.contains("denied by the gate policy") && text.contains("global config denies dd"),
            "{text}"
        );
        assert!(text.contains("dd if=/dev/zero"), "the refusal names the statement: {text}");
        assert!(
            !text.contains("asker"),
            "PreCall decided before the hook, so no hook is named: {text}"
        );
    }

    /// An allow-tier program skips the hooks: an Ask hook on `shell_write`
    /// never fires for `rg`, which no builtin layer knows.
    ///
    /// Falsified by dropping the config layer from PreCall: the hook fires
    /// and the call comes back pending.
    #[tokio::test]
    async fn an_allow_tier_program_skips_the_hooks() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("gate-toml-allow", "[global]\nallow = [\"rg\"]\n").await;
        let ctx = approval_call_context(&kj, "an_allow_tier_program_skips_the_hooks");
        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
        push_shell_write_hook(&broker, "asker", HookAction::Ask(AskSpec { description: None })).await;

        let result = broker
            .call_tool(shell_write_call("rg -n todo src"), &ctx, CancellationToken::new())
            .await
            .expect("an allow-tier program reaches no hook");
        assert!(!result.is_error);
        // The same hook still fires once anything else rides along.
        let err = broker
            .call_tool(shell_write_call("rg -n todo src; cat notes"), &ctx, CancellationToken::new())
            .await
            .expect_err("a mixed program still meets the hook");
        assert!(err.to_string().contains("asker") || err.to_string().contains("pending"), "{err}");
    }

    /// `KJ_TOOL_PLAN` carries the gate policy's per-command tier: the word a
    /// hook body reads to drop allow-tier clauses from scoring and to make
    /// an ask-tier clause firm.
    #[tokio::test]
    async fn kj_tool_plan_carries_the_tier_per_command() {
        let (broker, _kernel, kj, _dir) = wired_kaish_broker_with_gate_toml(
            "gate-toml-tier",
            "[global]\nallow = [\"rg\"]\nask = [\"git push\"]\n",
        )
        .await;
        let ctx = approval_call_context(&kj, "kj_tool_plan_carries_the_tier_per_comman");
        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("tier-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(
                "tiers=$(echo $KJ_TOOL_PLAN | jq -r '[.statements[].plan.commands[].tier]|join(\",\")')\n\
                 case $tiers in allow,ask,score,allow) exit 0 ;; *) echo $tiers >&2; exit 1 ;; esac"
                    .into(),
            )),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                shell_write_call("rg x; git push origin; cat y; kj block list"),
                &ctx,
                CancellationToken::new(),
            )
            .await
            .expect("the tiers must read allow,ask,score,allow");
        assert!(!result.is_error);
    }

    /// On the RPC shell paths an ask-tier statement asks with no hook
    /// installed, and the ask names the tier's layer and key. A statement no
    /// key covers still runs there when a root character acts.
    ///
    /// Falsified by leaving the ask tier to the hooks: `git push` proceeds.
    #[tokio::test]
    async fn an_ask_tier_statement_asks_on_the_rpc_shell_path_with_no_hook() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("rpc-ask-tier", "[global]\nask = [\"git push\"]\n").await;
        let ctx = approval_call_context(&kj, "rpc-ask-tier");
        seat_a_root(&kj, &ctx);
        let db = kj.kernel_db();

        match broker.shell_pre_call_hooks("echo hi", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Proceed(_) => {}
            other => panic!("an uncovered statement with no hook must proceed, got {other:?}"),
        }
        assert!(db.lock().list_pending_asks().unwrap().is_empty());


        match broker.shell_pre_call_hooks("echo hi; git push origin main", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(_) => {}
            other => panic!("an ask-tier statement must ask, got {other:?}"),
        }
        let pending = db.lock().list_pending_asks().unwrap();
        assert_eq!(pending.len(), 1);
        let description = &pending[0].description;
        assert!(
            description.contains("global config asks git push") && description.contains("git push origin main"),
            "the ask names the layer, the key, and the statement: {description}"
        );

        answer_pending_ask(db.clone(), true);
        match broker.shell_pre_call_hooks("echo hi; git push origin main", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => {
                assert!(err.to_string().contains("approval worker"), "the approved command runs in the worker: {err}");
            }
            other => panic!("a retry must leave the approved command to the worker, got {other:?}"),
        }
        assert!(db.lock().list_pending_asks().unwrap().is_empty(), "an answered ask is not asked again");
    }

    /// Teach a standing rule the way a reviewer does: raise a shell-gate ask
    /// for `command` in `ctx`'s seat, then answer it with `--remember always`.
    async fn teach_rule(kj: &crate::kj::KjDispatcher, ctx: &CallContext, command: &str, allow: bool, family: bool) {
        let mut caller = crate::kj::test_helpers::test_caller();
        caller.principal_id = ctx.principal_id;
        caller.actor_id = ctx.actor_id;
        caller.reviewer_id = ctx.reviewer_id;
        caller.context_id = Some(ctx.context_id);
        let spec = crate::kj::shell_gate::build_shell_gate_spec(command).unwrap();
        let asked = crate::kj::gate::run_gate(kj.kernel(), &caller, spec, kj.kernel().ledger_flows(),
            &crate::kj::gate_policy::no_config()).await;
        let id = asked.ask.expect("an uncovered command asks").request_id;
        let reviewer = crate::kj::test_helpers::test_caller().with_actor(ctx.reviewer_id.unwrap(), None);
        let mut argv = vec!["ledger".to_string(), (if allow { "allow" } else { "deny" }).into(), id,
            "--remember".into(), "always".into()];
        if family { argv.push("--family".into()); }
        let taught = kj.dispatch(&argv, &reviewer).await;
        assert!(taught.is_ok() && !taught.message().contains("NOT remembered"), "{taught:?}");
    }

    /// PreCall reads the learned rules, so a human's rule decides before the
    /// config: a learned allow outranks a config deny, and a remembered deny
    /// refuses on the RPC shell path, where nothing asks about an uncovered
    /// statement a root character runs.
    ///
    /// Falsified by evaluating PreCall without the ledger: the config deny
    /// refuses the allowed command, and the denied family proceeds.
    #[tokio::test]
    async fn precall_reads_the_learned_rules() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("learned-rules", "[global]\ndeny = [\"git push\"]\n").await;
        let ctx = approval_call_context(&kj, "learned-rules");
        seat_a_root(&kj, &ctx);

        teach_rule(&kj, &ctx, "git push origin main", true, false).await;
        match broker.shell_pre_call_hooks("git push origin main", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Proceed(_) => {}
            other => panic!("a learned allow outranks a config deny, got {other:?}"),
        }
        match broker.shell_pre_call_hooks("git push origin other", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => assert!(err.is_refusal(RefusalKind::Denied), "{err:?}"),
            other => panic!("the config deny still covers other pushes, got {other:?}"),
        }

        teach_rule(&kj, &ctx, "git fetch origin", false, true).await;
        match broker.shell_pre_call_hooks("git fetch upstream", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => {
                assert!(err.is_refusal(RefusalKind::Denied), "{err:?}");
                assert!(err.to_string().contains("git fetch"), "the refusal names the rule: {err}");
            }
            other => panic!("a remembered family deny refuses on the RPC path, got {other:?}"),
        }
    }

    /// A context id with no row is not a context with no performer: the
    /// policy cannot know which layers apply, so PreCall refuses with the
    /// gate unavailable instead of reading `[global]` alone. A known
    /// context with no performer still reads `[global]`.
    ///
    /// Falsified by `performer_of` returning `Ok(None)` for a missing row.
    #[tokio::test]
    async fn a_context_id_with_no_row_makes_the_gate_unavailable_at_pre_call() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("no-row", "[global]\nallow = [\"rg\"]\n").await;
        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();

        let err = broker
            .call_tool(shell_write_call("rg -n todo src"), &CallContext::test(), CancellationToken::new())
            .await
            .expect_err("a context with no row is refused");
        assert!(err.is_refusal(RefusalKind::GateUnavailable), "{err:?}");
        assert!(err.to_string().contains("has no row"), "{err}");
        // The ask path reads the same performer.
        let ctx = CallContext::test();
        match broker.shell_pre_call_hooks("rg -n todo src", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => assert!(err.is_refusal(RefusalKind::GateUnavailable), "{err:?}"),
            other => panic!("a context with no row is unavailable, got {other:?}"),
        }
        // A registered context reads `[global]`.
        let known = approval_call_context(&kj, "no-row-known");
        broker
            .call_tool(shell_write_call("rg -n todo src"), &known, CancellationToken::new())
            .await
            .expect("a known context reads [global]");
    }

    /// On the RPC shell paths, posture follows the actor's character sheet:
    /// an uncovered statement a live root character runs goes ahead, and one
    /// from any other actor asks, as it would on the `shell_write` tool. A
    /// model character is not a root, and neither is a principal with no
    /// sheet, such as Claude Code on a key of its own through kaijutsu-mcp.
    /// The client's `user_initiated` flag plays no part.
    ///
    /// Falsified by letting every RPC caller run uncovered statements, or by
    /// treating a retired root as a live one.
    #[tokio::test]
    async fn an_uncovered_statement_asks_unless_a_root_character_acts() {
        let (broker, _kernel, kj, _dir) = wired_kaish_broker_with_gate_toml("posture", "").await;
        let ctx = approval_call_context(&kj, "posture");
        let db = kj.kernel_db();

        let asks = |verdict: ShellHookVerdict, who: &str| match verdict {
            ShellHookVerdict::Denied(err) => assert!(err.is_refusal(RefusalKind::Pending), "{who}: {err:?}"),
            other => panic!("{who}: an uncovered statement asks, got {other:?}"),
        };
        asks(broker.shell_pre_call_hooks("touch notes.txt", &ctx, &CancellationToken::new()).await, "no sheet");
        let pending = db.lock().list_pending_asks().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].description.contains("touch notes.txt"), "{}", pending[0].description);
        assert!(pending[0].description.contains("not a root character"), "{}", pending[0].description);

        seat_a_root(&kj, &ctx);
        match broker.shell_pre_call_hooks("touch other.txt", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Proceed(_) => {}
            other => panic!("a root character's uncovered statement runs, got {other:?}"),
        }

        db.lock().retire_character(ctx.actor_id, 1).unwrap();
        asks(broker.shell_pre_call_hooks("touch third.txt", &ctx, &CancellationToken::new()).await, "retired root");
    }

    /// Give `ctx`'s actor a live root character sheet: a person's hands.
    fn seat_a_root(kj: &crate::kj::KjDispatcher, ctx: &CallContext) {
        let db = kj.kernel_db();
        let db = db.lock();
        match db.get_character(ctx.actor_id).unwrap() {
            Some(_) => db.update_character_root(ctx.actor_id, true).unwrap(),
            None => db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: ctx.actor_id, name: format!("root-{}", ctx.actor_id), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: true,
            }).unwrap(),
        }
    }

    /// The hook chain runs to the end and collapses to at most one ask. A
    /// deny anywhere in the chain refuses before anyone is asked, even when
    /// an earlier hook asked, so a human never approves what a later guard
    /// refuses. Several asking hooks open one ask that names each of them.
    ///
    /// Falsified by stopping the chain at the first ask: the deny never
    /// runs, and a pending ask is left for a command the guard refuses.
    #[tokio::test]
    async fn the_hook_chain_collapses_to_one_ask_and_a_later_deny_wins() {
        let (broker, _kernel, kj, _dir) = wired_kaish_broker_with_gate_toml("one-ask", "").await;
        let ctx = approval_call_context(&kj, "one-ask");
        let db = kj.kernel_db();
        push_shell_write_hook(&broker, "scorer", HookAction::Ask(AskSpec { description: Some("scorer is unsure".into()) })).await;
        push_shell_write_hook(&broker, "second-opinion", HookAction::Ask(AskSpec { description: Some("second opinion is unsure".into()) })).await;

        match broker.shell_pre_call_hooks("echo hi", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => assert!(err.is_refusal(RefusalKind::Pending), "{err:?}"),
            other => panic!("the asking hooks must ask, got {other:?}"),
        }
        let pending = db.lock().list_pending_asks().unwrap();
        assert_eq!(pending.len(), 1, "one ask for the whole chain");
        assert!(
            pending[0].description.contains("scorer is unsure") && pending[0].description.contains("second opinion is unsure"),
            "the one ask names every asking hook: {}", pending[0].description
        );

        push_shell_write_hook(&broker, "escape-guard", HookAction::Deny("no inline shells".into())).await;
        match broker.shell_pre_call_hooks("echo again", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => {
                assert!(err.is_refusal(RefusalKind::Denied), "{err:?}");
                assert!(err.to_string().contains("no inline shells"), "{err}");
            }
            other => panic!("a later deny must refuse, got {other:?}"),
        }
        assert_eq!(db.lock().list_pending_asks().unwrap().len(), 1, "nobody is asked about a refused command");
    }

    /// A `gate.toml` that stops loading after PreCall read it refuses the call
    /// as gate unavailable; the ask tier must not read a broken config as
    /// "nothing asks". A program that does not plan is refused the same way.
    ///
    /// Falsified by treating a failed load or plan as no ask-tier statement:
    /// `git push` proceeds.
    #[tokio::test]
    async fn the_rpc_ask_tier_refuses_when_the_config_breaks_mid_call() {
        struct BreakConfig(std::path::PathBuf);
        #[async_trait]
        impl Hook for BreakConfig {
            async fn invoke(&self, _: &KernelCallParams, _: &CallContext, _: &CancellationToken) -> McpResult<()> {
                std::fs::write(&self.0, "[global]\nallow = [\"kj nope\"]\n").unwrap();
                Ok(())
            }
        }
        let (broker, _kernel, kj, dir) =
            wired_kaish_broker_with_gate_toml("rpc-ask-tier-broken", "[global]\nask = [\"git push\"]\n").await;
        let ctx = approval_call_context(&kj, "rpc-ask-tier-broken");
        let path = dir.path().join(crate::kj::gate_policy::GATE_CONFIG_FILE);
        push_shell_write_hook(
            &broker,
            "break-config",
            HookAction::Invoke(HookBody::Builtin { name: "break-config".into(), hook: Arc::new(BreakConfig(path)) }),
        )
        .await;

        match broker.shell_pre_call_hooks("git push origin main", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => {
                assert!(err.to_string().contains("gate.toml"), "the refusal names the config: {err}");
            }
            other => panic!("a config broken mid-call must refuse, got {other:?}"),
        }
        assert!(kj.kernel_db().lock().list_pending_asks().unwrap().is_empty(), "nobody is asked");
    }

    /// A hook's deny refuses an ask-tier statement on the RPC shell path
    /// without asking a human first.
    ///
    /// Falsified by opening the tier ask before the hooks: a pending ask is
    /// left behind for a command the hook refused.
    #[tokio::test]
    async fn a_hook_deny_outranks_the_ask_tier_on_the_rpc_shell_path() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("rpc-ask-tier-deny", "[global]\nask = [\"git push\"]\n").await;
        let ctx = approval_call_context(&kj, "rpc-ask-tier-deny");
        push_shell_write_hook(&broker, "no-push", HookAction::Deny("no pushing".into())).await;

        match broker.shell_pre_call_hooks("git push origin main", &ctx, &CancellationToken::new()).await {
            ShellHookVerdict::Denied(err) => assert!(err.to_string().contains("no pushing"), "{err}"),
            other => panic!("the hook's deny must refuse, got {other:?}"),
        }
        assert!(kj.kernel_db().lock().list_pending_asks().unwrap().is_empty(), "nobody is asked");
    }

    /// A file that does not parse is a fault: the call is refused as gate
    /// unavailable, not denied, and the message names the file and remedy.
    #[tokio::test]
    async fn an_unusable_gate_toml_refuses_every_shell_call_as_unavailable() {
        let (broker, _kernel, _kj, _dir) =
            wired_kaish_broker_with_gate_toml("gate-toml-broken", "[global]\nallow = [\"kj nope\"]\n").await;
        let svc = Arc::new(MockServer::new("svc").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();

        let err = broker
            .call_tool(shell_write_call("kj block list"), &CallContext::test(), CancellationToken::new())
            .await
            .expect_err("a broken gate.toml refuses even a read");
        let text = err.to_string();
        assert!(text.contains("gate.toml") && text.contains("kj config reset gate.toml"), "{text}");
        assert!(text.contains("nope"), "the message names the bad key: {text}");
    }

    /// PostCall sees `KJ_TOOL_RESULT` populated with the JSON encoding of
    /// the produced `KernelToolResult`. The hook body uses kaish `case`
    /// (per `gotcha_kaish_test_eq.md`) to assert the var contains
    /// `"is_error":false` for a successful call. Hook exit 0 lets the
    /// real result through; missing var → exit 1 → broker returns
    /// `Denied`, which the assertion would catch.
    #[tokio::test]
    async fn post_call_hook_sees_tool_result_var_for_success() {
        let (broker, _kernel, _kj) = wired_kaish_broker("post-call-result-success").await;

        let svc = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        let body = "case \"$KJ_TOOL_RESULT\" in *'\"is_error\":false'*) exit 0 ;; *) exit 1 ;; esac";
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("post-call-result-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("post_call hook should see KJ_TOOL_RESULT and exit 0");
        assert!(!result.is_error);
    }

    /// PostCall observes a tool that returned `is_error: true` (a
    /// successful protocol exchange that the *server* flagged as an
    /// error). The hook asserts `KJ_TOOL_RESULT` reports the error flag
    /// — useful for hooks that route on result content rather than on
    /// the broker's outer `Result`.
    #[tokio::test]
    async fn post_call_hook_sees_tool_result_var_for_error_result() {
        let (broker, _kernel, _kj) = wired_kaish_broker("post-call-result-error").await;

        let svc = Arc::new(
            MockServer::new("svc").with_tool("t").on_call(|_p| async {
                Ok(KernelToolResult::error_text("synthetic tool failure"))
            }),
        );
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        let body = "case \"$KJ_TOOL_RESULT\" in *'\"is_error\":true'*) exit 0 ;; *) exit 1 ;; esac";
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("post-call-error-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("post_call hook should see is_error=true and exit 0");
        assert!(result.is_error, "tool itself returned an error result");
    }

    /// OnError sees `KJ_TOOL_ERROR` populated with the JSON encoding of
    /// the failure. Hook exit 0 → original `McpError` propagates;
    /// missing var → exit 1 → broker rewraps as `Denied`. The assertion
    /// distinguishes the two by matching `Protocol(_)` (the original)
    /// vs `Denied(_)` (the failure mode).
    #[tokio::test]
    async fn on_error_hook_sees_tool_error_var() {
        let (broker, _kernel, _kj) = wired_kaish_broker("on-error-error-var").await;

        let svc = Arc::new(
            MockServer::new("svc").with_tool("t").on_call(|_p| async {
                Err(McpError::Protocol("synthetic broker error".into()))
            }),
        );
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        let body = "case \"$KJ_TOOL_ERROR\" in *'\"kind\":\"Protocol\"'*) exit 0 ;; *) exit 1 ;; esac";
        broker.hooks().write().await.on_error.entries.push(HookEntry {
            id: hook_id("on-error-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let err = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect_err("server returned Err; broker must surface it");
        assert!(
            matches!(err, McpError::Protocol(_)),
            "expected original Protocol error to propagate (hook saw KJ_TOOL_ERROR and exited 0); got {err:?}",
        );
    }

    /// Result hooks receive the command's physical exit and captured output.
    #[tokio::test]
    async fn result_post_call_hooks_deliver_the_real_exit_code_and_output() {
        let (broker, _kernel, _kj) = wired_kaish_broker("shell-post-call-real-result").await;

        let body = "case \"$KJ_TOOL_RESULT\" in \
            *'unmistakable-real-stdout'*'\"exit_code\":7'*) exit 0 ;; \
            *) exit 1 ;; esac";
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("shell-post-call-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let real_result = KernelToolResult {
            is_error: true,
            content: vec![ToolContent::Text("unmistakable-real-stdout".into())],
            structured: Some(json!({"exit_code": 7})),
        };
        let verdict = broker
            .result_post_call_hooks(
                &Broker::shell_hook_params("echo unmistakable-real-stdout; exit 7"),
                &CallContext::test(),
                &real_result,
                None,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(verdict, ShellHookVerdict::Proceed(_)),
            "hook saw the real exit code + stdout (KJ_TOOL_RESULT) and exited 0; \
             expected Proceed, got {verdict:?}",
        );
    }

    /// An OnError hook watching a direct kaish exec must see the REAL
    /// failure, not a synthesized one.
    #[tokio::test]
    async fn result_error_hooks_deliver_the_real_error() {
        let (broker, _kernel, _kj) = wired_kaish_broker("shell-on-error-real-error").await;

        let body = "case \"$KJ_TOOL_ERROR\" in \
            *'\"kind\":\"Protocol\"'*'unmistakable-real-failure'*) exit 0 ;; \
            *) exit 1 ;; esac";
        broker.hooks().write().await.on_error.entries.push(HookEntry {
            id: hook_id("shell-on-error-check"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body.into())),
            priority: 0,
            kaish_script_id: None,
        });

        let real_err = McpError::Protocol("unmistakable-real-failure".into());
        let verdict = broker
            .result_error_hooks(
                &Broker::shell_hook_params("false"), &CallContext::test(), &real_err,
                None, &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(verdict, ShellHookVerdict::Proceed(_)),
            "hook saw the real error (KJ_TOOL_ERROR) and exited 0; expected Proceed, got {verdict:?}",
        );
    }

    /// `PostCall` on the shell paths is not merely advisory: a
    /// `ShortCircuit` action can replace the real result with a synthetic
    /// one, exactly as `call_tool`'s own `PostCall` can (`call_tool_inner`,
    /// `PhaseOutcome::ShortCircuit { .. } => Ok(r2)`). This locks that the
    /// shell paths grant the same override, not a weaker "observe only"
    /// version of it.
    #[tokio::test]
    async fn shell_post_call_short_circuit_overrides_the_result_like_call_tool_does() {
        let (broker, _kernel, _kj) = wired_kaish_broker("shell-post-call-short-circuit").await;

        let synthetic = KernelToolResult::text("synthetic-hook-result");
        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("shell-post-call-short-circuit"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::ShortCircuit(synthetic),
            priority: 0,
            kaish_script_id: None,
        });

        let real_result = KernelToolResult::text("the-real-command-output");
        let verdict = broker
            .result_post_call_hooks(
                &Broker::shell_hook_params("echo the-real-command-output"),
                &CallContext::test(),
                &real_result,
                None,
                &CancellationToken::new(),
            )
            .await;
        match verdict {
            ShellHookVerdict::ShortCircuit(r) => {
                let text = match &r.content[0] {
                    ToolContent::Text(t) => t.clone(),
                    other => panic!("expected text content, got {other:?}"),
                };
                assert_eq!(
                    text, "synthetic-hook-result",
                    "PostCall ShortCircuit must be able to override the real result on the \
                     shell path, matching `call_tool`'s own PostCall — not merely advisory",
                );
            }
            other => panic!("expected ShortCircuit, got {other:?}"),
        }
    }

    /// A PostCall hook body that fails must surface as an explicit
    /// `Denied` verdict the caller has to act on — never silently folded
    /// into `Proceed` (which would let the real result through
    /// unexamined) and never swallowed into an empty/default result.
    /// Falsification: flip the hook body to `exit 0` and this test goes
    /// red (`Proceed` instead of `Denied`), confirming the assertion is
    /// actually exercising the failing-hook path.
    #[tokio::test]
    async fn shell_post_call_denying_hook_is_reported_as_denied_not_proceeded() {
        let (broker, _kernel, _kj) = wired_kaish_broker("shell-post-call-deny").await;

        broker.hooks().write().await.post_call.entries.push(HookEntry {
            id: hook_id("shell-post-call-always-fails"),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish("exit 1".into())),
            priority: 0,
            kaish_script_id: None,
        });

        let real_result = KernelToolResult::text("the-real-command-output");
        let verdict = broker
            .result_post_call_hooks(
                &Broker::shell_hook_params("echo the-real-command-output"),
                &CallContext::test(),
                &real_result,
                None,
                &CancellationToken::new(),
            )
            .await;
        match verdict {
            ShellHookVerdict::Denied(McpError::Refused(r)) if r.kind == RefusalKind::Denied => {
                assert_eq!(r.subject, "shell-post-call-always-fails");
            }
            other => panic!(
                "a failing PostCall hook body must surface as an explicit Denied verdict; \
                 got {other:?}"
            ),
        }
    }

    // -------------------------------------------------------------------
    // binding_checked (item 3: a real binding-fetch failure must surface,
    // not silently collapse to deny-all)
    // -------------------------------------------------------------------

    /// No DB wired and never bound: `binding_checked` matches `binding()` —
    /// deny-by-default, not an error.
    #[tokio::test]
    async fn binding_checked_with_no_db_and_no_cache_entry_is_default_not_error() {
        let broker = Arc::new(Broker::new());
        let ctx = ContextId::new();
        let binding = broker
            .binding_checked(&ctx)
            .await
            .expect("no DB wired is not a failure — it's the deny-by-default default");
        assert!(binding.is_empty());
    }

    /// A context with no `context_bindings` row (never bound) is a
    /// legitimate deny-by-default `Ok(default)`, not an error, even with a
    /// real DB wired.
    #[tokio::test]
    async fn binding_checked_never_bound_context_is_default_not_error() {
        use crate::kernel_db::KernelDb;

        let kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let broker = Arc::new(Broker::new());
        broker.set_db(kernel_db).await;

        let ctx = ContextId::new();
        let binding = broker
            .binding_checked(&ctx)
            .await
            .expect("never-bound context is deny-by-default, not a DB failure");
        assert!(binding.is_empty());
    }

    /// The regression this fix closes: a real DB read failure (here, a
    /// dropped binding detail table) must surface as `BindingUnavailable`
    /// naming the context and the underlying reason — never silently
    /// collapse to an empty (deny-all) binding the way `binding()` does.
    /// `binding()` swallowing this was the root of the "denied tool call
    /// reports a confusing ToolNotFound with no clue a DB read failed" bug;
    /// `dispatch_tool_via_broker_with_cancel` calls `binding_checked` first
    /// specifically so this failure reaches the caller intact.
    #[tokio::test]
    async fn binding_checked_surfaces_a_real_db_failure() {
        use crate::kernel_db::{ContextRow, DocumentRow, KernelDb};
        use kaijutsu_types::{now_millis, ContextState, DocKind};

        let kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let ctx = ContextId::new();
        {
            let mut db = kernel_db.lock();
            let creator = PrincipalId::system();
            let ws_id = db.get_or_create_default_workspace(creator).unwrap();
            // `contexts.context_id` FKs to `documents.document_id` — a
            // context is a document first.
            db.insert_document(&DocumentRow {
                document_id: ctx,
                workspace_id: ws_id,
                doc_kind: DocKind::File,
                language: None,
                path: None,
                created_at: now_millis() as i64,
                created_by: creator,
            })
            .unwrap();
            db.insert_context(&ContextRow {
                context_id: ctx,
                label: None,
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: now_millis() as i64,
                created_by: creator,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(ws_id),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            })
            .unwrap();
            // A real row in context_bindings (so the parent-row lookup
            // succeeds), then poison the first detail table the query walks —
            // this is exactly the kind of partial-schema/store fault a naive
            // `unwrap_or_default()` would silently paper over.
            db.upsert_context_binding(ctx, &ContextToolBinding::with_instances(vec![]))
                .unwrap();
            db.poison_context_binding_detail_table_for_test().unwrap();
        }

        let broker = Arc::new(Broker::new());
        broker.set_db(kernel_db).await;

        let err = broker
            .binding_checked(&ctx)
            .await
            .expect_err("a dropped detail table must surface as an error, not deny-all");
        // The Display text (what a caller actually sees via `e.to_string()`)
        // names both the context and the real cause — not a bare "not
        // found" that reads like the tool never existed.
        let msg = err.to_string();
        assert!(msg.contains(&ctx.to_string()), "message must name the context: {msg}");
        match err {
            McpError::BindingUnavailable { context, reason } => {
                assert_eq!(context, ctx);
                assert!(!reason.is_empty(), "reason must not be empty");
            }
            other => panic!("expected BindingUnavailable, got {other:?}"),
        }
    }

    /// Shared fixture for the two enforcement-point tests below: a real
    /// `context_bindings` row whose detail table has been poisoned, so
    /// `binding()` collapses the read failure to deny-all instead of
    /// surfacing it. Mirrors `binding_checked_surfaces_a_real_db_failure`'s
    /// setup exactly.
    /// A kernel DB holding one live context, for binding tests that need
    /// the `context_bindings` foreign key satisfied.
    fn kernel_db_with_context() -> (DbHandle, ContextId) {
        use crate::kernel_db::{ContextRow, DocumentRow, KernelDb};
        use kaijutsu_types::{now_millis, ContextState, DocKind};

        let kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let ctx = ContextId::new();
        {
            let db = kernel_db.lock();
            let creator = PrincipalId::system();
            let ws_id = db.get_or_create_default_workspace(creator).unwrap();
            db.insert_document(&DocumentRow {
                document_id: ctx,
                workspace_id: ws_id,
                doc_kind: DocKind::File,
                language: None,
                path: None,
                created_at: now_millis() as i64,
                created_by: creator,
            })
            .unwrap();
            db.insert_context(&ContextRow {
                context_id: ctx,
                label: None,
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: now_millis() as i64,
                created_by: creator,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(ws_id),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            })
            .unwrap();
        }
        (kernel_db, ctx)
    }

    async fn broker_with_poisoned_binding_row() -> (Arc<Broker>, ContextId) {
        let (kernel_db, ctx) = kernel_db_with_context();
        {
            let mut db = kernel_db.lock();
            db.upsert_context_binding(ctx, &ContextToolBinding::with_instances(vec![]))
                .unwrap();
            db.poison_context_binding_detail_table_for_test().unwrap();
        }

        let broker = Arc::new(Broker::new());
        broker.set_db(kernel_db).await;
        (broker, ctx)
    }

    /// A DB fault reading the binding fails `list_visible_tools` and leaves
    /// nothing cached. Caching the empty fallback would deny every tool to
    /// the context until restart, long after the fault cleared.
    #[tokio::test]
    async fn list_visible_tools_surfaces_a_db_failure_and_caches_nothing() {
        let (broker, ctx) = broker_with_poisoned_binding_row().await;
        let err = broker
            .list_visible_tools(ctx, &CallContext::system_for_context(ctx))
            .await
            .expect_err("a binding read fault must not list as an empty binding");
        assert!(matches!(err, McpError::BindingUnavailable { context, .. } if context == ctx), "{err:?}");
        assert!(broker.bindings.read().await.get(&ctx).is_none(), "the fallback must not be cached");
    }

    /// The sticky names `list_visible_tools` resolves reach the kernel DB,
    /// so a restart reads the same visible names back.
    #[tokio::test]
    async fn list_visible_tools_is_sorted_by_visible_name() {
        let (kernel_db, ctx) = kernel_db_with_context();
        let broker = Arc::new(Broker::new());
        broker.set_db(kernel_db.clone()).await;
        for name in ["zeta", "alpha", "mid"] {
            let server = Arc::new(MockServer::new(name).with_tool(&format!("{name}_tool")).with_tool("b_shared"));
            broker.register_silently(server, InstancePolicy::default()).await.unwrap();
            broker.bind(ctx, InstanceId::new(name)).await.unwrap();
        }
        let visible = broker.list_visible_tools(ctx, &CallContext::system_for_context(ctx)).await.unwrap();
        let names: Vec<&str> = visible.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["alpha__b_shared", "alpha_tool", "mid__b_shared", "mid_tool", "zeta__b_shared", "zeta_tool"],
            "a model request's tool list is the same whatever order instances were registered or bound"
        );
    }

    #[tokio::test]
    async fn list_visible_tools_persists_the_names_it_resolves() {
        let (kernel_db, ctx) = kernel_db_with_context();
        let broker = Arc::new(Broker::new());
        broker.set_db(kernel_db.clone()).await;
        for name in ["alpha", "beta"] {
            let server = Arc::new(MockServer::new(name).with_tool("read"));
            broker.register_silently(server, InstancePolicy::default()).await.unwrap();
            broker.bind(ctx, InstanceId::new(name)).await.unwrap();
        }
        // Names resolved before this point came from the bind path; start
        // the read from a binding with none.
        {
            let mut binding = broker.binding_checked(&ctx).await.unwrap();
            binding.name_map.clear();
            kernel_db.lock().upsert_context_binding(ctx, &binding).unwrap();
            broker.bindings.write().await.clear();
        }

        let visible = broker.list_visible_tools(ctx, &CallContext::system_for_context(ctx)).await.unwrap();
        assert_eq!(visible.len(), 2, "{visible:?}");

        let stored = kernel_db.lock().get_context_binding(ctx).unwrap().expect("a binding row");
        assert_eq!(
            stored.name_map.get("alpha__read"),
            Some(&(InstanceId::new("alpha"), "read".to_string())),
            "{:?}",
            stored.name_map
        );
        assert_eq!(stored.name_map.len(), 2, "{:?}", stored.name_map);
    }

    /// `check_facade` must surface a real binding-fetch DB failure as
    /// `BindingUnavailable`, not silently collapse it to the ordinary
    /// `FacadeDenied` a legitimately-empty binding would produce.
    #[tokio::test]
    async fn check_facade_surfaces_a_real_db_failure_not_facade_denied() {
        let (broker, ctx) = broker_with_poisoned_binding_row().await;

        let err = broker
            .check_facade(&ctx, "shell")
            .await
            .expect_err("a dropped detail table must surface as an error, not a denial");
        match err {
            McpError::BindingUnavailable { context, .. } => assert_eq!(context, ctx),
            other => panic!(
                "expected BindingUnavailable (a storage fault), got {other:?} — a DB \
                 read error must not read as an ordinary facade denial"
            ),
        }
    }

    /// `call_tool` (via `call_tool_inner`) must surface the same DB failure
    /// as `BindingUnavailable`, not `CapabilityDenied`.
    /// `engage_unbound_deny()` mirrors a real kernel
    /// (`Kernel::new` calls it) — that is the configuration under which the
    /// swallowed error previously read as a plain capability denial instead
    /// of a storage fault.
    #[tokio::test]
    async fn call_tool_surfaces_a_real_db_failure_not_capability_denied() {
        let (broker, ctx) = broker_with_poisoned_binding_row().await;
        broker.engage_unbound_deny();
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let err = broker
            .call_tool(
                params("svc", "t"),
                &CallContext::system_for_context(ctx),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        match err {
            McpError::BindingUnavailable { context, .. } => assert_eq!(context, ctx),
            other => panic!(
                "expected BindingUnavailable (a storage fault), got {other:?} — a DB \
                 read error must not read as an ordinary capability denial"
            ),
        }
    }

    // ── HookAction::Ask goes through the approval ledger ────────────────────
    // See `docs/gate-resume.md`. There is no
    // scripted asker double; `run_permission_ask` calls `kj::gate::run_gate`
    // for real, so these tests wire a real `KjDispatcher` (mirroring
    // `wired_kaish_broker` above) and answer/inspect the durable ledger
    // row directly, the same way `mcp/servers/shell.rs`'s gate tests do.

    fn ask_entry(id: &str, description: Option<&str>) -> HookEntry {
        HookEntry {
            id: hook_id(id),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action: HookAction::Ask(AskSpec {
                description: description.map(|s| s.to_string()),
            }),
            priority: 0,
            kaish_script_id: None,
        }
    }

    /// Wire a broker for hook-`Ask` tests: documents, kernel, and a real
    /// `kj` dispatcher — `run_permission_ask` now needs one to reach
    /// `run_gate` (mirrors `wired_kaish_broker` above). Takes a
    /// caller-supplied `TimeoutPolicy` for generality; `run_gate` itself
    /// never waits (`docs/gate-resume.md`), so every caller here passes
    /// the default.
    async fn wired_hook_ask_broker(
        name: &str,
        policy: kaijutsu_types::TimeoutPolicy,
    ) -> (Arc<Broker>, Arc<crate::kj::KjDispatcher>) {
        use crate::kj::KjDispatcher;

        let kernel = Arc::new(crate::Kernel::new_ephemeral(name).await.with_timeouts(policy));
        let store = kernel.blocks().clone();
        let kernel_db = kernel.kernel_db().clone();
        {
            let db = kernel_db.lock();
            db.get_or_create_default_workspace(PrincipalId::system())
                .unwrap();
        }
        let kj_dispatcher = Arc::new(KjDispatcher::new(
            kernel.drift().clone(),
            store.clone(),
            kernel_db,
            kernel.clone(),
        ));
        kj_dispatcher.set_self_arc();

        let broker = kernel.broker().clone();
        broker.set_documents(store).await;
        broker.set_kernel(&kernel).await;
        broker.set_kj_dispatcher(&kj_dispatcher).await;
        broker.relax_unbound_deny_for_test();
        (broker, kj_dispatcher)
    }

    /// Answer the one pending gate ask directly, the way `kj ledger
    /// allow|deny <id>` would from another shell. No poll loop and no
    /// spawned task: the ask row commits before `run_gate` returns
    /// (`docs/gate-resume.md`), so by the time a test's first `call_tool`
    /// has returned `GatePending`, the row is already there to answer.
    /// Mirrors `mcp/servers/shell.rs`'s `answer_pending_ask`.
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

    fn approval_call_context(kj: &crate::kj::KjDispatcher, label: &str) -> CallContext {
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context_id = crate::kj::test_helpers::register_context(kj, Some(label), None, actor);
        let db = kj.kernel_db();
        let db = db.lock();
        db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: reviewer, name: format!("{label}-reviewer"), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        db.assign_test_review(context_id, Some(actor), Some(reviewer)).unwrap();
        CallContext::new(actor, context_id, kaijutsu_types::SessionId::new(), kj.kernel_id()).with_actor(actor, Some(reviewer))
    }

    /// A hook `Ask` answered **allow** through the ledger lets the call
    /// proceed — the melt's happy path. The first call escalates and
    /// returns `GatePending` immediately (nothing run); once a human
    /// answers, the SAME retried call redeems that answer.
    #[tokio::test]
    async fn a_hook_ask_answered_allow_lets_the_call_proceed() {
        let (broker, d) =
            wired_hook_ask_broker("ask-allow", kaijutsu_types::TimeoutPolicy::default()).await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(ask_entry("ask-allow", None));

        let cc = approval_call_context(&d, "ask-allow");
        let pending = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("an uncovered ask must escalate and return immediately, nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected GatePending, got {pending:?}"
        );

        answer_pending_ask(d.kernel_db().clone(), true);

        let ok = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect("the answered ask must let the retried call proceed");
        assert!(!ok.is_error);
    }

    /// A hook `Ask` answered **deny** through the ledger blocks the call
    /// as a `RefusalKind::Denied` refusal — a real verdict, not
    /// `GateUnavailable`. Same "call, answer, call again" shape as the
    /// allow case above.
    #[tokio::test]
    async fn a_hook_ask_answered_deny_blocks_the_call_as_denied() {
        let (broker, d) =
            wired_hook_ask_broker("ask-deny", kaijutsu_types::TimeoutPolicy::default()).await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(ask_entry("ask-deny", Some("about to do something risky")));

        let cc = approval_call_context(&d, "ask-deny");
        let pending = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("an uncovered ask must escalate and return immediately, nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected GatePending, got {pending:?}"
        );

        answer_pending_ask(d.kernel_db().clone(), false);

        let err = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.is_refusal_from(RefusalKind::Denied, "ask-deny"));
    }

    /// Nobody answers — the call returns immediately as a
    /// `McpError::gate_pending` refusal, distinguishable from both a
    /// human's `Denied` and a broken control's `GateUnavailable`
    /// (`docs/gate-resume.md`): the question is open and nothing ran.
    /// There is nothing left to time out — `run_gate` never waits — so
    /// this is a rename of the old
    /// `an_unanswered_hook_ask_expires_as_gate_unavailable`, not a new
    /// behavior.
    #[tokio::test]
    async fn an_unanswered_hook_ask_returns_gate_pending_immediately() {
        let (broker, _d) = wired_hook_ask_broker(
            "ask-pending",
            kaijutsu_types::TimeoutPolicy::default(),
        )
        .await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(ask_entry("ask-pending", None));

        let cc = approval_call_context(&_d, "ask-pending");
        let err = broker
            .call_tool(params("svc", "t"), &cc, CancellationToken::new())
            .await
            .unwrap_err();
        match err {
            McpError::Refused(r) if r.kind == RefusalKind::Pending => {
                assert_eq!(r.subject, "ask-pending")
            }
            other => panic!("expected GatePending, got {other:?}"),
        }
    }

    /// **The most valuable new test.** `Origin::Hook` was defined,
    /// documented, and never constructed until this melt; `NewAsk::hook_id`
    /// was a nullable column nobody populated. This proves the ledger row
    /// a hook `Ask` creates actually carries the columns that were always
    /// there: `context_id`, `hook_id`, `instance`, `tool`, and
    /// `origin = Hook` — read back straight from `approval_ledger::ask::get_approval`,
    /// not inferred from the call's outcome.
    #[tokio::test]
    async fn a_hook_ask_ledger_row_carries_context_hook_instance_and_tool() {
        let (broker, d) =
            wired_hook_ask_broker("ask-row", kaijutsu_types::TimeoutPolicy::default()).await;
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(ask_entry("ask-row", Some("carries the row")));

        let ctx = approval_call_context(&d, "ask-row");
        let target_ctx = ctx.context_id;

        // The first call escalates and returns immediately — no waiting, no
        // spawned task needed: the row is already durable by the time this
        // returns (`docs/gate-resume.md`).
        let pending = broker
            .call_tool(params("svc", "t"), &ctx, CancellationToken::new())
            .await
            .expect_err("an uncovered ask must escalate and return immediately, nothing run");
        assert!(pending.is_refusal(RefusalKind::Pending));

        let db = d.kernel_db().clone();
        let request_id = {
            let db = db.lock();
            approval_ledger::ask::list_pending(db.conn_for_ledger())
                .unwrap()
                .into_iter()
                .next()
                .expect("the escalated ask must be pending")
                .request_id
        };

        let row = {
            let db = db.lock();
            approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id)
                .unwrap()
                .expect("the ask row must exist")
        };
        assert_eq!(row.context_id, target_ctx.as_bytes().to_vec());
        assert_eq!(row.hook_id.as_deref(), Some("ask-row"));
        assert_eq!(row.instance.as_deref(), Some("svc"));
        assert_eq!(row.tool.as_deref(), Some("t"));
        assert_eq!(row.description, "carries the row");
        assert_eq!(row.origin, approval_ledger::types::Origin::Hook);

        // The retry redeems the answer, proving the row isn't just shaped
        // right but actually authorizes the retried call.
        {
            let db = db.lock();
            let conn = db.conn_for_ledger();
            let reviewer = row.reviewer_id.as_deref().expect("test ask has a reviewer");
            approval_ledger::claim::claim(conn, &request_id, reviewer).unwrap();
            approval_ledger::decide::decide(
                conn,
                &request_id,
                approval_ledger::decide::DecideInput {
                    allow: true,
                    decided_by: Some(approval_ledger::decide::Answerer {
                        principal: reviewer,
                        context: Some(b"another-seat"),
                    }),
                    decided_option: Some("allow_once"),
                    remember_scope: None,
                    auto_reason: None,
                },
            )
            .unwrap();
        }
        let result = broker
            .call_tool(params("svc", "t"), &ctx, CancellationToken::new())
            .await
            .expect("an allowed retry must proceed");
        assert!(!result.is_error);
    }

    /// The misconfiguration case: no `KjDispatcher` wired at all (a bare
    /// `Broker::new()`, same as every other broker.rs test in this file
    /// that doesn't call `set_kj_dispatcher`) — there is nowhere to run
    /// the gate. Refused as `RefusalKind::GateUnavailable`, never
    /// `RefusalKind::Denied`: nobody rendered a verdict, the control
    /// itself was missing.
    #[tokio::test]
    async fn a_hook_ask_with_no_dispatcher_wired_is_gate_unavailable_not_denied() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("svc").with_tool("t"));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(ask_entry("ask-no-dispatcher", None));

        let err = broker
            .call_tool(params("svc", "t"), &CallContext::test(), CancellationToken::new())
            .await
            .unwrap_err();
        match err {
            McpError::Refused(r) if r.kind == RefusalKind::GateUnavailable => {
                assert_eq!(r.subject, "ask-no-dispatcher")
            }
            other => panic!("expected GateUnavailable (misconfiguration), not Denied: {other:?}"),
        }
    }
}
