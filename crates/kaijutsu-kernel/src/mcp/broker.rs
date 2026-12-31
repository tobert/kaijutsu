//! `Broker` — tool-call pipeline, notification routing, hook evaluation, and
//! per-context tool bindings / resource subscriptions.

use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
use crate::runtime::embedded_kaish::EmbeddedKaish;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use std::collections::{BTreeSet, HashSet};

use kaijutsu_types::{AskRef, BlockId, ContextId, NotificationPayload, RefusalKind, ResourcePayload};
use tokio::sync::{Mutex, RwLock, Semaphore, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::binding::{Capability, ContextToolBinding, ResolvedName};
use super::coalescer::{NotificationCoalescer, ObserveOutcome};
use super::context::CallContext;
use super::error::{GATE_POLICY_SUBJECT, HookId, McpError, McpResult, PolicyError};
use super::hook_table::{AskSpec, HookAction, HookBody, McpHookPhase, HookTables};
use super::hooks_builtin::BuiltinHookRegistry;
use super::policy::InstancePolicy;
use super::server_like::{McpServerLike, ServerNotification};
use super::types::{
    InstanceId, KernelCallParams, KernelNotification, KernelReadResource, KernelResourceContents,
    KernelResourceList, KernelTool, KernelToolResult, LogLevel, NotifKind, ToolContent,
};
use crate::block_store::{DbHandle, SharedBlockStore};

/// Why a write that would hold `cap` is refused while `revoked` stands.
fn revoked_reason(cap: &Capability, revoked: &Capability) -> String {
    format!(
        "'{}' was revoked from this context (revocation '{}'); only a person's `kj binding allow` lifts a revocation",
        crate::kj::binding::cap_label(cap),
        crate::kj::binding::cap_label(revoked),
    )
}

/// Refuse a write that would add `cap` to `context_id`'s binding when the
/// character's ceiling does not allow it or a revocation covers it.
fn refuse_addition(
    db: &crate::kernel_db::KernelDb,
    context_id: ContextId,
    checks: &ContextToolBinding,
    cap: &Capability,
) -> McpResult<()> {
    if !checks.ceiling_allows(cap) {
        let origin = db.authority_origin(context_id).ok().flatten().unwrap_or_default();
        return Err(McpError::BindingNotPersisted {
            context: context_id,
            reason: format!(
                "'{}' is above what the character's authority file allows ({origin}); grants come from that file",
                crate::kj::binding::cap_label(cap)
            ),
        });
    }
    if let Some(revoked) = checks.revoked.iter().find(|r| r.covers_in(cap, Some(context_id))) {
        return Err(McpError::BindingNotPersisted { context: context_id, reason: revoked_reason(cap, revoked) });
    }
    Ok(())
}

/// Coerce a visible tool name to Anthropic's `[a-zA-Z0-9_-]{1,128}` alphabet
/// so `name_map` stays canonical across providers.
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

/// Bound on one teardown's `unsubscribe` calls (unregister, unbind, binding reset).
const SUBSCRIPTION_TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Holds one `(instance, uri)` subscription lock, pruning its map entry once idle.
///
/// Lock order: URI lock, then `subscriptions`, then `instances` (read), then `bindings`
/// (read, and write through `cache_binding` when a subscribe's row-insert check reads the
/// binding afresh; its db lock is a short synchronous guard, never held across an await).
/// Nothing takes the URI lock while holding any of the others, nothing holds `bindings`
/// while awaiting `subscriptions` or a URI lock, and `resource_parents` is never held
/// across a URI lock or an upstream call.
type UriLockMap = std::sync::Mutex<HashMap<(InstanceId, String), Arc<tokio::sync::Mutex<()>>>>;

struct UriLock<'a> {
    map: &'a UriLockMap,
    key: (InstanceId, String),
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for UriLock<'_> {
    fn drop(&mut self) {
        // Cloning from the map happens under this mutex, so a count of one (the map's,
        // once our guard and clone are gone) means no holder and no waiter.
        let mut map = self.map.lock().unwrap();
        self.guard = None;
        self.lock = None;
        if map.get(&self.key).is_some_and(|l| Arc::strong_count(l) == 1) {
            map.remove(&self.key);
        }
    }
}

/// Armed while `subscribe` holds a URI lock: dropped without `disarm` (the future was
/// cancelled), it stops a stream nobody holds a row for.
struct SubscribeCompensation {
    broker: Arc<Broker>,
    instance: InstanceId,
    uri: String,
    server: Arc<dyn McpServerLike>,
    ctx_id: ContextId,
    armed: bool,
}

impl Drop for SubscribeCompensation {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                instance = %self.instance,
                uri = %self.uri,
                "cancelled subscribe with no runtime to compensate; its stream may have no watcher",
            );
            return;
        };
        let broker = self.broker.clone();
        let (instance, uri, server, ctx_id) =
            (self.instance.clone(), self.uri.clone(), self.server.clone(), self.ctx_id);
        runtime.spawn(async move {
            let work = async {
                let _lock = broker.lock_uri(&instance, &uri).await;
                broker.rollback_subscribe(&server, &instance, &uri, ctx_id).await;
            };
            if tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT, work).await.is_err() {
                tracing::warn!(
                    instance = %instance, uri = %uri,
                    "compensating a cancelled subscribe did not finish in time; abandoning it",
                );
            }
        });
    }
}

/// Max `HookAction::Invoke` depth per Tokio task. A drop guard restores the
/// count on unwind. Further recursion returns `McpError::HookRecursionLimit`.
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

/// `uri` is `Some(...)` for `NotifKind::ResourceUpdated`; `None` for Log / PromptsChanged.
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

/// What the authority layer says about a context using an instance (see
/// `Broker::resource_standing`).
struct ResourceStanding {
    /// A stored binding or an authority ceiling exists for the context.
    bound: bool,
    /// The stored binding lists the instance. Not part of the authority layer's answer;
    /// a subscribe that began listed is refused if a narrowing removes it before its
    /// row lands, as the narrowing's sweep would have removed the row.
    listed: bool,
    denial: Option<String>,
}

/// The check a notification block is re-run through at the moment it is written,
/// after any hooks have had their await.
#[derive(Clone, Copy)]
enum DeliveryGate {
    /// Written regardless of the binding (a bind or unbind diff for that context).
    Never,
    /// The full effective binding (notification fan-out).
    Effective,
    /// The authority layer only (resource updates to subscribers).
    Resources,
}

/// A context's stored binding as the cache holds it, with the database's
/// [`KernelDb::binding_generation`] it was read or written at. It is served
/// only while that still equals the database's.
struct CachedBinding {
    generation: u64,
    binding: ContextToolBinding,
}

/// How often a binding read-modify-write is retried when another write lands
/// between its read and its write.
pub(crate) const BINDING_WRITE_ATTEMPTS: usize = 8;

pub(crate) fn binding_kept_changing(context: ContextId) -> McpError {
    McpError::BindingNotPersisted {
        context,
        reason: "other writes kept landing first; nothing was written. Try again".into(),
    }
}

pub struct Broker {
    instances: RwLock<HashMap<InstanceId, Arc<dyn McpServerLike>>>,
    bindings: RwLock<HashMap<ContextId, CachedBinding>>,
    policies: RwLock<HashMap<InstanceId, InstancePolicy>>,
    semaphores: RwLock<HashMap<InstanceId, Arc<Semaphore>>>,
    /// Held while `instances`, `policies` and `semaphores` change together, so
    /// a register and an unregister of one id cannot leave part of an entry.
    registration: Mutex<()>,
    hooks: RwLock<HookTables>,
    coalescer: Arc<NotificationCoalescer>,
    notif_tx: broadcast::Sender<KernelNotification>,
    /// Block store for `BlockKind::Notification` blocks (`None` = no-op in tests).
    documents: RwLock<Option<SharedBlockStore>>,
    /// Per-instance notification pump task; aborted on `unregister`.
    pump_handles: Mutex<HashMap<InstanceId, JoinHandle<()>>>,
    /// Per-(instance, kind, uri) flush timers for coalesced summaries.
    flush_timers: Mutex<HashMap<FlushKey, JoinHandle<()>>>,
    /// Notification blocks being evaluated or written.
    #[cfg(test)]
    emitting: Arc<std::sync::atomic::AtomicUsize>,
    /// Last-seen tool list per instance, used to diff `ToolsChanged`.
    tool_snapshots: Mutex<HashMap<InstanceId, Vec<KernelTool>>>,
    /// Tool lists parked by `unregister_for_restart` so re-registration diffs against them.
    parked_snapshots: Mutex<HashMap<InstanceId, Vec<KernelTool>>>,
    /// Live resource subscriptions per context, unsubscribed on `clear_binding` / `unregister`.
    subscriptions: Mutex<HashMap<ContextId, HashSet<(InstanceId, String)>>>,
    /// One lock per `(instance, uri)` orders "does anyone else watch?" before the upstream
    /// call; entries disappear when idle (see `UriLock`).
    uri_locks: UriLockMap,
    /// Parent block id for each subscribed resource, used to thread `ResourceUpdated` re-reads.
    resource_parents: Mutex<HashMap<(ContextId, InstanceId, String), BlockId>>,
    /// Builtin hook registry looked up by name (wire omits `Arc<dyn Hook>`).
    builtin_hooks: BuiltinHookRegistry,
    /// Fails the next binding read once, as a transient database error would.
    #[cfg(test)]
    fail_next_binding_read: std::sync::atomic::AtomicBool,
    /// Runs once before the next binding write: the point where another writer
    /// can land after the binding was read.
    #[cfg(test)]
    before_binding_write: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Kernel DB handle for persisting bindings and hooks (`None` = in-memory only).
    db: RwLock<Option<DbHandle>>,
    /// Weak handle to owning kernel (`Weak` breaks `Kernel -> Broker -> Kernel` cycle).
    kernel: RwLock<Option<Weak<crate::Kernel>>>,
    /// Weak handle to `KjDispatcher` so kaish hook bodies can register the `kj` tool.
    kj_dispatcher: RwLock<Option<Weak<crate::kj::KjDispatcher>>>,
    /// Deny-by-default for unbound contexts at `call_tool` (engaged by `Kernel::new`).
    enforce_unbound_deny: std::sync::atomic::AtomicBool,
    /// `(server name, error)` from the most recent external-MCP reconcile pass;
    /// `None` before the first reconcile. Queryable via `kj mcp list`.
    external_mcp_failures: RwLock<Option<Vec<(String, String)>>>,
    /// The servers `mcp.toml` configured at the last reconcile that parsed
    /// it; empty before the first.
    external_mcp_catalog: RwLock<super::ServerCatalog>,
    /// Runs between `list_visible_tools` reading a binding and writing its
    /// sticky names, so a test can land a write in that window.
    #[cfg(test)]
    pub(crate) sticky_write_hook: std::sync::Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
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

/// Outcome of [`Broker::run_permission_ask`], distinguishing a verdict from a broken control.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PermissionAskOutcome {
    /// Durable ask recorded, waiting for an answer; nothing ran.
    Pending { reason: String, ask: Option<AskRef> },
    /// Gate resolved `Allowed`; the run is held to `check`.
    Proceed { check: crate::council::programs::RunCheck },
    /// Gate resolved `Denied`.
    Denied { reason: String, ask: Option<AskRef> },
    /// Gate resolved `Unavailable` or no `KjDispatcher` was wired.
    Unavailable { reason: String, ask: Option<AskRef> },
}

/// Decision from one `HookBody::Kaish` run (exit 0 continues; 3/124/fault escalate; other nonzero denies).
enum KaishHookOutcome {
    Continue,
    Deny(String),
    Escalate(String),
}

/// kaish's per-call timeout exits 124 (`TimeoutPolicy`) rather than returning `Err`.
const KAISH_TIMEOUT_EXIT: i64 = 124;

/// Escape control chars in hook stderr before showing to a human (`\n` passes through; ESC → `␛`).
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

/// Map exit code: 0 continues, 3/124 escalate (sanitized stderr tail), others deny.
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

/// Unreadable `HookBody::KaishPath` bodies deny (`HookBody::Kaish` runtime faults escalate instead).
fn unreadable_hook_body_reason(path: &str, err: &str) -> String {
    format!("kaish hook body at {path:?} could not be read: {err}")
}

/// Add a hook's ask to the chain's one ask: the first asking hook owns it,
/// and each later one adds its reason.
fn add_escalation(escalation: &mut Option<(HookId, String)>, hook_id: &HookId, description: String) {
    match escalation {
        None => *escalation = Some((hook_id.clone(), description)),
        Some((_, merged)) => merged.push_str(&format!("\nalso asked by hook `{hook_id}`: {description}")),
    }
}

/// Command hook verdict applied before publishing any terminal outcome.
#[derive(Debug)]
pub enum ShellHookVerdict {
    /// Proceed, holding the run to what was judged.
    Proceed(crate::council::programs::RunCheck),
    /// Hook produced a synthetic result in lieu of running the command.
    ShortCircuit(KernelToolResult),
    /// Refusal (`Denied` or `GateUnavailable`).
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
            registration: Mutex::new(()),
            hooks: RwLock::new(HookTables::default()),
            coalescer: Arc::new(NotificationCoalescer::default()),
            notif_tx,
            documents: RwLock::new(None),
            pump_handles: Mutex::new(HashMap::new()),
            flush_timers: Mutex::new(HashMap::new()),
            #[cfg(test)]
            emitting: Default::default(),
            tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
            subscriptions: Mutex::new(HashMap::new()),
            uri_locks: std::sync::Mutex::new(HashMap::new()),
            resource_parents: Mutex::new(HashMap::new()),
            builtin_hooks: BuiltinHookRegistry::new(),
            #[cfg(test)]
            fail_next_binding_read: Default::default(),
            #[cfg(test)]
            before_binding_write: Default::default(),
            db: RwLock::new(None),
            kernel: RwLock::new(None),
            kj_dispatcher: RwLock::new(None),
            enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
            external_mcp_failures: RwLock::new(None),
            external_mcp_catalog: RwLock::new(Default::default()),
            #[cfg(test)]
            sticky_write_hook: std::sync::Mutex::new(None),
        }
    }

    /// Engage deny-by-default for unbound contexts at `call_tool`. Idempotent.
    pub fn engage_unbound_deny(&self) {
        self.enforce_unbound_deny
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn relax_unbound_deny_for_test(&self) {
        self.enforce_unbound_deny
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Wire `Weak<Kernel>` for `HookBody::Kaish` evaluation.
    pub async fn set_kernel(&self, kernel: &Arc<crate::Kernel>) {
        *self.kernel.write().await = Some(Arc::downgrade(kernel));
    }

    /// Wire `Weak<KjDispatcher>` so kaish hook bodies can register `kj`.
    pub async fn set_kj_dispatcher(&self, dispatcher: &Arc<crate::kj::KjDispatcher>) {
        *self.kj_dispatcher.write().await = Some(Arc::downgrade(dispatcher));
    }

    /// Synchronous best-effort counterpart for `KjDispatcher::set_self_arc`.
    pub(crate) fn set_kj_dispatcher_if_unlocked(&self, dispatcher: &Arc<crate::kj::KjDispatcher>) {
        match self.kj_dispatcher.try_write() {
            Ok(mut guard) => *guard = Some(Arc::downgrade(dispatcher)),
            Err(_) => {
                tracing::warn!(
                    "set_kj_dispatcher_if_unlocked: broker kj_dispatcher lock contended; skipped"
                );
            }
        }
    }

    /// Detach the database, as a bare broker has none.
    #[cfg(test)]
    pub(crate) async fn detach_db_for_test(&self) {
        *self.db.write().await = None;
    }

    /// Whether a database is attached. Without one `cached_binding` returns a
    /// stored binding with no ceiling, so a caller whose safety is the
    /// ceiling (a console assist) must check this first.
    pub async fn has_db(&self) -> bool {
        self.db.read().await.is_some()
    }

    /// [`crate::kj::KjDispatcher::hold_tool_for_person`] for a builtin tool.
    /// With no dispatcher there is no one to ask, so the change is refused to
    /// everyone but the kernel itself.
    pub(crate) async fn hold_for_person(
        &self, tool: &str, argv: Vec<String>, ctx: &CallContext, cancel: CancellationToken,
    ) -> Option<String> {
        match self.kj_dispatcher().await {
            Some(dispatcher) => Box::pin(dispatcher.hold_tool_for_person(tool, argv, &ctx.inv, cancel)).await,
            None if ctx.inv.actor_id == kaijutsu_types::PrincipalId::system() => None,
            None => Some(format!("{tool}: no kj dispatcher is wired, so a person cannot be asked; nothing changed")),
        }
    }

    /// Every running external server by its `mcp.toml` name, with what it was
    /// started from when the server records it.
    pub(crate) async fn external_configs(
        &self,
    ) -> HashMap<String, Option<crate::mcp::servers::external::McpServerConfig>> {
        self.instances.read().await.iter()
            .filter_map(|(id, server)| {
                let name = id.as_str().strip_prefix("external.")?;
                Some((name.to_string(), server.started_from().cloned()))
            })
            .collect()
    }

    /// Upgrade the stashed `Weak<KjDispatcher>` (`None` in bare-broker tests or after drop).
    pub async fn kj_dispatcher(&self) -> Option<Arc<crate::kj::KjDispatcher>> {
        self.kj_dispatcher
            .read()
            .await
            .as_ref()
            .and_then(|w| w.upgrade())
    }

    /// Wire the kernel DB handle and eagerly hydrate persisted hooks.
    pub async fn set_db(self: &Arc<Self>, db: DbHandle) {
        *self.db.write().await = Some(db.clone());
        self.hydrate_hooks_from_db(&db).await;
    }

    /// Load persisted hook rows into `HookTables`; bad rows warn and skip individually.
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
        // `HookBody::Kaish` carries its install-time snapshot; `KaishPath` reads fresh per fire.
        let mut hooks = self.hooks.write().await;
        // Clear first so `set_db` is idempotent.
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

    /// Delete a hook from DB before mutating in-memory `HookTables` (idempotent; no-op without DB).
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

    /// Named builtin hook registry used by the admin surface.
    pub fn builtin_hooks(&self) -> &BuiltinHookRegistry {
        &self.builtin_hooks
    }

    pub fn notifications(&self) -> broadcast::Receiver<KernelNotification> {
        self.notif_tx.subscribe()
    }

    /// Wire the block store for `BlockKind::Notification` emission before registering servers.
    pub async fn set_documents(self: &Arc<Self>, docs: SharedBlockStore) {
        *self.documents.write().await = Some(docs);
    }

    /// Register a server instance (replaces existing same id) and emit `ToolAdded` blocks.
    pub async fn register(
        self: &Arc<Self>,
        server: Arc<dyn McpServerLike>,
        policy: InstancePolicy,
    ) -> McpResult<()> {
        self.register_inner(server, policy, /* emit_tool_added = */ true)
            .await
    }

    /// Like `register`, without synthetic `ToolAdded` blocks (used for builtins at bootstrap).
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

        // The limits first: an instance a call can find has them.
        let entry = self.registration.lock().await;
        self.policies.write().await.insert(id.clone(), policy);
        self.semaphores
            .write()
            .await
            .insert(id.clone(), Arc::new(Semaphore::new(permits)));
        self.instances.write().await.insert(id.clone(), server.clone());
        drop(entry);

        // Snapshot the initial tool list for future diffs. A list that cannot be
        // fetched is unknown, not empty: announce nothing, and keep what a
        // restarting instance last listed for the next diff.
        let listed = server.list_tools(&CallContext::system()).await;
        // Restarting instances emit only their tool delta; fresh ones emit one coalesced ToolAdded block.
        let parked = self.parked_snapshots.lock().await.remove(&id);
        match listed {
            Err(e) => {
                tracing::warn!(instance = %id, error = ?e, "could not fetch the tool list at registration");
                if let Some(before) = parked {
                    self.tool_snapshots.lock().await.insert(id.clone(), before);
                }
            }
            Ok(initial_tools) => {
                self.tool_snapshots
                    .lock()
                    .await
                    .insert(id.clone(), initial_tools.clone());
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
            }
        }

        // Abort any displaced pump so re-registering the same id stops polling the old stream.
        let rx = server.notifications();
        let broker = Arc::clone(self);
        let id_for_pump = id.clone();
        let handle = tokio::spawn(async move {
            pump_loop(broker, id_for_pump, rx).await;
        });
        if let Some(displaced) = self.pump_handles.lock().await.insert(id.clone(), handle) {
            displaced.abort();
        }

        // Publish ToolsChanged so `kj://kernel/tools` subscribers observe the change.
        let _ = self
            .notif_tx
            .send(KernelNotification::ToolsChanged { instance: id });
        Ok(())
    }

    /// Release every context's rows for `instance` and stop their upstream streams, bounded
    /// by `window`. Tolerates errors: the server may already be down.
    async fn teardown_subscriptions_for_instance(
        self: &Arc<Self>,
        instance: &InstanceId,
        server: Option<&Arc<dyn McpServerLike>>,
        window: std::time::Duration,
    ) {
        let items: Vec<(ContextId, InstanceId, String)> = self
            .subscriptions
            .lock()
            .await
            .iter()
            .flat_map(|(ctx, set)| {
                set.iter()
                    .filter(|(i, _)| i == instance)
                    .map(|(_, uri)| (*ctx, instance.clone(), uri.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        self.release_bounded(items, server, "unregister", window).await;
        self.resource_parents
            .lock()
            .await
            .retain(|(_, i, _), _| i != instance);
    }

    pub async fn unregister(self: &Arc<Self>, id: &InstanceId) -> McpResult<()> {
        self.unregister_inner(id, /* park_snapshot = */ false).await
    }

    /// Like `unregister`, parking the tool list so the next `register` emits only the delta.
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
        // Abort pending flush timers for this instance.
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

        let mut removed_tools = self.tool_snapshots.lock().await.remove(id).unwrap_or_default();
        if park_snapshot {
            self.parked_snapshots
                .lock()
                .await
                .insert(id.clone(), std::mem::take(&mut removed_tools));
        }

        // Remove from `instances` before tearing down subscriptions so concurrent `subscribe()` fails fast.
        let entry = self.registration.lock().await;
        let server_arc = self.instances.write().await.remove(id);
        self.policies.write().await.remove(id);
        self.semaphores.write().await.remove(id);
        drop(entry);
        // A subscribe that outlives this removal fails its row insert and rolls itself back.
        self.teardown_subscriptions_for_instance(id, server_arc.as_ref(), SUBSCRIPTION_TEARDOWN_TIMEOUT)
            .await;

        // Shut down the server directly (external subprocesses may not exit on transport EOF alone).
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
        let _ = self
            .notif_tx
            .send(KernelNotification::ToolsChanged { instance: id.clone() });
        // Stickies stay in bindings; calls to removed tools fail at call time.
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

    pub async fn policy_of(&self, instance: &InstanceId) -> Option<InstancePolicy> {
        self.policies.read().await.get(instance).cloned()
    }

    /// Update `call_timeout` and `max_result_bytes` (`max_concurrency` is fixed at registration).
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

    /// Record per-server failures from the most recent external-MCP reconcile pass.
    pub async fn set_external_mcp_failures(&self, failures: Vec<(String, String)>) {
        *self.external_mcp_failures.write().await = Some(failures);
    }

    /// Failures from the most recent external-MCP reconcile pass (`None` if none has run yet).
    pub async fn external_mcp_failures(&self) -> Option<Vec<(String, String)>> {
        self.external_mcp_failures.read().await.clone()
    }

    pub(crate) async fn set_external_mcp_catalog(&self, catalog: super::ServerCatalog) {
        *self.external_mcp_catalog.write().await = catalog;
    }

    pub(crate) async fn external_mcp_catalog(&self) -> super::ServerCatalog {
        self.external_mcp_catalog.read().await.clone()
    }

    /// Snapshot registered instances so callers can call `list_tools` without holding the lock.
    pub async fn instances_snapshot(&self) -> HashMap<InstanceId, Arc<dyn McpServerLike>> {
        self.instances.read().await.clone()
    }

    /// Replace a context's binding, persisting to DB and emitting per-tool diff notifications.
    pub async fn set_binding(
        self: &Arc<Self>,
        context_id: ContextId,
        binding: ContextToolBinding,
    ) -> McpResult<()> {
        self.set_binding_inner(context_id, binding, None, None).await.map(drop)
    }

    /// [`Self::set_binding`] that also replaces the context's grant basis, in
    /// the same transaction as the binding.
    pub async fn set_binding_with_basis(
        self: &Arc<Self>,
        context_id: ContextId,
        binding: ContextToolBinding,
        basis: &ContextToolBinding,
    ) -> McpResult<()> {
        self.set_binding_inner(context_id, binding, Some(basis), None).await.map(drop)
    }

    /// The stored binding with its checks attached, and the generation it was
    /// read at, for a caller that will write a changed copy back with
    /// [`Self::set_binding_if_unchanged`].
    pub(crate) async fn binding_for_update(&self, context_id: &ContextId) -> McpResult<(ContextToolBinding, u64)> {
        #[cfg(test)]
        self.injected_read_failure(context_id)?;
        let Some(db) = self.db.read().await.clone() else {
            let cached = self.bindings.read().await.get(context_id).map(|c| c.binding.clone());
            return Ok((cached.unwrap_or_default(), 0));
        };
        let read = db
            .lock()
            .binding_read(*context_id)
            .map_err(|e| McpError::BindingUnavailable { context: *context_id, reason: e.to_string() })?;
        Ok((read.binding.unwrap_or_default(), read.generation))
    }

    /// [`Self::set_binding`], only if the binding is still at `read_at`.
    /// `false` means another write landed and nothing was written: read again,
    /// repeat the checks, and retry.
    pub(crate) async fn set_binding_if_unchanged(
        self: &Arc<Self>,
        context_id: ContextId,
        binding: ContextToolBinding,
        read_at: u64,
    ) -> McpResult<bool> {
        self.set_binding_inner(context_id, binding, None, Some(read_at)).await
    }

    async fn set_binding_inner(
        self: &Arc<Self>,
        context_id: ContextId,
        binding: ContextToolBinding,
        basis: Option<&ContextToolBinding>,
        expected: Option<u64>,
    ) -> McpResult<bool> {
        #[cfg(test)]
        {
            let write = self.before_binding_write.lock().unwrap().take();
            if let Some(write) = write {
                write();
            }
        }

        let old = self
            .bindings
            .read()
            .await
            .get(&context_id)
            .map(|cached| cached.binding.clone())
            .unwrap_or_default();

        let old_pairs = self.binding_visible_tool_pairs(&old).await;
        let new_pairs = self.binding_visible_tool_pairs(&binding).await;

        // Sweep broker-owned state for instances this context can no longer reach.
        let kept = binding.candidate_instances();
        let departed: Vec<InstanceId> = old
            .candidate_instances()
            .into_iter()
            .filter(|i| !kept.contains(i))
            .collect();

        // Persist first so `Ok` guarantees durability across restarts.
        let Some(generation) = self.persist_binding_at(context_id, &binding, basis, expected).await? else {
            return Ok(false);
        };

        self.cache_binding(context_id, generation, Self::stored_only(binding.clone())).await;

        self.emit_binding_diff(context_id, &old_pairs, &new_pairs)
            .await;

        // Tear down subscriptions after updating the binding map.
        self.teardown_subscriptions_for_context(context_id, &departed).await;
        Ok(true)
    }

    /// Drop one context's resource subscriptions to `departed` instances, unsubscribing
    /// upstream only where no sibling watches; all of them share one window.
    async fn teardown_subscriptions_for_context(
        self: &Arc<Self>,
        context_id: ContextId,
        departed: &[InstanceId],
    ) {
        if departed.is_empty() {
            return;
        }
        let items: Vec<(ContextId, InstanceId, String)> = self
            .subscriptions
            .lock()
            .await
            .get(&context_id)
            .map(|set| {
                set.iter()
                    .filter(|(i, _)| departed.contains(i))
                    .map(|(i, uri)| (context_id, i.clone(), uri.clone()))
                    .collect()
            })
            .unwrap_or_default();
        self.release_bounded(items, None, "binding narrowing", SUBSCRIPTION_TEARDOWN_TIMEOUT)
            .await;
        self.resource_parents
            .lock()
            .await
            .retain(|(c, i, _), _| !(*c == context_id && departed.contains(i)));
    }

    /// Take the lock for `(instance, uri)`; hold it across the watcher check and the upstream call.
    async fn lock_uri(&self, instance: &InstanceId, uri: &str) -> UriLock<'_> {
        let key = (instance.clone(), uri.to_string());
        let lock = self.uri_locks.lock().unwrap().entry(key.clone()).or_default().clone();
        // Built before the await so a cancelled wait still prunes.
        let mut held = UriLock { map: &self.uri_locks, key, lock: Some(lock.clone()), guard: None };
        held.guard = Some(lock.lock_owned().await);
        held
    }

    /// Under `(instance, uri)`'s lock: drop `ctx_id`'s row and parent block, and call the
    /// server's `unsubscribe` only if no context still watches. `None` means no upstream call.
    /// `server` is looked up when not given; a vanished instance has nothing to stop.
    async fn release_subscription(
        &self,
        context: ContextId,
        call: &CallContext,
        instance: &InstanceId,
        uri: &str,
        server: Option<&Arc<dyn McpServerLike>>,
    ) -> Option<McpResult<()>> {
        let _lock = self.lock_uri(instance, uri).await;
        let want = (instance.clone(), uri.to_string());
        let watched = {
            let mut subs = self.subscriptions.lock().await;
            if let Some(set) = subs.get_mut(&context) {
                set.remove(&want);
                if set.is_empty() {
                    subs.remove(&context);
                }
            }
            subs.values().any(|set| set.contains(&want))
        };
        self.resource_parents
            .lock()
            .await
            .remove(&(context, instance.clone(), uri.to_string()));
        if watched {
            return None;
        }
        let server = match server {
            Some(s) => s.clone(),
            None => self.instances.read().await.get(instance).cloned()?,
        };
        // Bounded on its own: the row and parent are already gone, and the URI lock must free.
        Some(
            match tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT, server.unsubscribe(uri, call)).await {
                Ok(result) => result,
                Err(_) => Err(McpError::Protocol(format!(
                    "unsubscribe {uri} on {instance} did not answer within {SUBSCRIPTION_TEARDOWN_TIMEOUT:?}"
                ))),
            },
        )
    }

    /// `release_subscription` for every `(context, instance, uri)` at once, best-effort. Each
    /// runs as its own task, so work still queued or in flight when `window` (lock waits
    /// included) ends completes in the background; each bounds its own server call. Rows only
    /// ever change under their URI lock.
    async fn release_bounded(
        self: &Arc<Self>,
        items: Vec<(ContextId, InstanceId, String)>,
        server: Option<&Arc<dyn McpServerLike>>,
        during: &str,
        window: std::time::Duration,
    ) {
        let tasks: Vec<_> = items
            .into_iter()
            .map(|(ctx_id, instance, uri)| {
                let (broker, server, during) = (self.clone(), server.cloned(), during.to_string());
                tokio::spawn(async move {
                    let sys = CallContext::system_for_context(ctx_id);
                    if let Some(Err(e)) =
                        broker.release_subscription(ctx_id, &sys, &instance, &uri, server.as_ref()).await
                    {
                        tracing::debug!(
                            context_id = %ctx_id,
                            instance = %instance,
                            uri = %uri,
                            error = ?e,
                            "unsubscribe during {during} failed (best-effort)",
                        );
                    }
                })
            })
            .collect();
        if tokio::time::timeout(window, futures::future::join_all(tasks)).await.is_err() {
            tracing::warn!(
                "unsubscribing during {during} did not finish within \
                 {window:?}; the rest completes in the background",
            );
        }
    }

    /// Whether [`Self::bind`] would be refused for `instance` now, by the
    /// context's ceiling or a standing revocation. Writes nothing, so a caller
    /// can ask before it starts what the grant is for.
    pub async fn check_bind(&self, context_id: ContextId, instance: &InstanceId) -> McpResult<()> {
        let Some(db) = self.db.read().await.clone() else { return Ok(()) };
        let guard = db.lock();
        let read = guard
            .binding_read(context_id)
            .map_err(|e| McpError::BindingUnavailable { context: context_id, reason: e.to_string() })?;
        refuse_addition(&guard, context_id, &read.checks, &Capability::Instance(instance.clone()))
    }

    /// Add an instance to a context's binding (idempotent).
    pub async fn bind(self: &Arc<Self>, context_id: ContextId, instance: InstanceId) -> McpResult<()> {
        for _ in 0..BINDING_WRITE_ATTEMPTS {
            let (mut binding, read_at) = self.binding_for_update(&context_id).await?;
            // The write check only sees entries new to the stored rows. A revoked
            // instance whose row is still stored (a `context-servers` revocation
            // keeps its rows) must not report success while every tool is denied.
            let cap = Capability::Instance(instance.clone());
            if let Some(revoked) = binding.revoked.iter().find(|r| r.covers_in(&cap, binding.effective_scope())) {
                return Err(McpError::BindingNotPersisted { context: context_id, reason: revoked_reason(&cap, revoked) });
            }
            binding.allow(instance.clone());
            if self.set_binding_if_unchanged(context_id, binding, read_at).await? {
                return Ok(());
            }
        }
        Err(binding_kept_changing(context_id))
    }

    /// Remove an instance from a context's binding (idempotent) and evict its `name_map` entries.
    pub async fn unbind(self: &Arc<Self>, context_id: ContextId, instance: &InstanceId) -> McpResult<()> {
        self.remove_instance_grant(context_id, instance, true).await
    }

    /// [`Self::unbind`] for a grant the kernel itself retires (a context MCP
    /// server whose last session ended). It records no revocation on a
    /// converted context: nobody took the entry away, so the next attach is
    /// not refused for it.
    pub async fn release_grant(self: &Arc<Self>, context_id: ContextId, instance: &InstanceId) -> McpResult<()> {
        self.remove_instance_grant(context_id, instance, false).await
    }

    async fn remove_instance_grant(
        self: &Arc<Self>,
        context_id: ContextId,
        instance: &InstanceId,
        record_revocation: bool,
    ) -> McpResult<()> {
        for _ in 0..BINDING_WRITE_ATTEMPTS {
            let (mut binding, read_at) = self.binding_for_update(&context_id).await?;
            let cap = Capability::Instance(instance.clone());
            let held = binding.allows(&cap);
            binding.revoke(instance);
            // A converted context keeps what was taken from it, as `kj binding
            // revoke` does; a revoke that changes nothing effective is not recorded.
            let mut undo = None;
            if record_revocation && held && !binding.allows(&cap) {
                if let Some(db) = self.db.read().await.clone() {
                    let guard = db.lock();
                    let recorded = guard.context_has_authority(context_id).and_then(|governed| {
                        if governed { guard.record_binding_revocation(context_id, instance.as_str()).map(Some) } else { Ok(None) }
                    });
                    undo = recorded.map_err(|e| McpError::BindingNotPersisted { context: context_id, reason: e.to_string() })?;
                }
            }
            let result = self.set_binding_if_unchanged(context_id, binding, read_at).await;
            if matches!(result, Ok(true)) {
                return Ok(());
            }
            // Nothing was written, so take the recorded revocation back.
            if let Some(undo) = &undo
                && let Some(db) = self.db.read().await.clone()
                && let Err(undo_error) = db.lock().undo_binding_revocation(context_id, undo)
            {
                tracing::error!(context_id = %context_id, instance = %instance, error = %undo_error,
                    "an unwritten unbind left its revocation recorded");
                let cause = result.err().unwrap_or_else(|| binding_kept_changing(context_id));
                return Err(McpError::BindingNotPersisted {
                    context: context_id,
                    reason: format!("{cause}. The revocation is still recorded because it could not be removed: {undo_error}"),
                });
            }
            result?;
        }
        Err(binding_kept_changing(context_id))
    }

    /// Expand a binding into `(instance, tool_name)` pairs using `tool_snapshots`.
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
    /// — not one block per tool (coalesced). Tool names within a batch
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

    /// Walk `list_tools` hook entries and strip any `KernelTool`
    /// whose `(instance, name)` matches a `Deny` entry. `Log` fires a
    /// `tracing::event!` and keeps the tool. `BuiltinInvoke` /
    /// `ShortCircuit` / `Kaish` are rejected by `kj hook add`
    /// (`validate_action_for_phase`); a stored row that carries one anyway is
    /// skipped here rather than panicking.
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
                    // Never reached in normal operation (registration rejects these
                    // at add time). Defensive no-op if somehow present.
                    HookAction::ShortCircuit(_) | HookAction::Invoke(_) | HookAction::Ask(_) => {}
                }
            }
            true
        });
    }

    /// Persist a binding to the kernel DB (no-op without DB) and return the
    /// context's binding generation after the write. With `expected`, this is a
    /// compare-and-set: the write happens only when the context's binding generation is still that
    /// value, else nothing is written and the result is `None`. A caller that
    /// derived `binding` from a read at `expected` cannot then undo a write or
    /// reset that landed after the read.
    async fn persist_binding_at(
        &self,
        context_id: ContextId,
        binding: &ContextToolBinding,
        basis: Option<&ContextToolBinding>,
        expected: Option<u64>,
    ) -> McpResult<Option<u64>> {
        let db = match self.db.read().await.clone() {
            Some(h) => h,
            None => return Ok(Some(0)),
        };
        let mut guard = db.lock();
        // A converted context's stored grants may not gain an entry its
        // ceiling does not allow or a stored revocation covers, whichever
        // path asks (`kj binding`, `bind`, the bindings tool, a
        // context-scoped server attach). Narrowing and unchanged entries
        // pass. The ceiling, the revocations and the old rows come from one
        // read.
        let read = guard
            .binding_read(context_id)
            .map_err(|e| McpError::BindingNotPersisted { context: context_id, reason: e.to_string() })?;
        if expected.is_some_and(|g| g != read.generation) {
            return Ok(None);
        }
        let old = read.binding.as_ref().map(|b| b.capabilities()).unwrap_or_default();
        for cap in binding.capabilities().into_iter().filter(|c| !old.contains(c)) {
            refuse_addition(&guard, context_id, &read.checks, &cap)?;
        }
        match basis {
            Some(basis) => guard.upsert_context_binding_and_basis(context_id, binding, basis),
            None => guard.upsert_context_binding(context_id, binding),
        }
            .map_err(|e| McpError::BindingNotPersisted {
                context: context_id,
                reason: e.to_string(),
            })?;
        Ok(Some(guard.binding_generation(context_id)))
    }

    /// Drop a context's binding and best-effort unsubscribe on each server when no sibling watches.
    pub async fn clear_binding(self: &Arc<Self>, context_id: &ContextId) -> McpResult<()> {
        // Durable row first: a failed delete leaves the binding and its subscriptions live.
        self.forget_persisted_binding(context_id).await?;
        // Before the sweep: a subscribe bound at its start whose row lands later rolls back.
        self.bindings.write().await.remove(context_id);
        let items: Vec<(ContextId, InstanceId, String)> = self
            .subscriptions
            .lock()
            .await
            .get(context_id)
            .map(|set| {
                set.iter()
                    .map(|(i, uri)| (*context_id, i.clone(), uri.clone()))
                    .collect()
            })
            .unwrap_or_default();
        self.release_bounded(items, None, "clear_binding", SUBSCRIPTION_TEARDOWN_TIMEOUT)
            .await;
        // Drop any parent-block entries for this context.
        self.resource_parents
            .lock()
            .await
            .retain(|(ctx, _, _), _| ctx != context_id);
        Ok(())
    }

    /// Delete the durable binding row before dropping the cache (`binding()` re-hydrates on miss).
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

    #[cfg(test)]
    fn injected_read_failure(&self, context_id: &ContextId) -> McpResult<()> {
        if self.fail_next_binding_read.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(McpError::BindingUnavailable { context: *context_id, reason: "injected read failure".into() });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn before_next_binding_write(&self, write: impl FnOnce() + Send + 'static) {
        *self.before_binding_write.lock().unwrap() = Some(Box::new(write));
    }

    #[cfg(test)]
    pub(crate) fn fail_next_binding_read_for_test(&self) {
        self.fail_next_binding_read.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Forget every cached binding, so the next read comes from the database.
    #[cfg(test)]
    pub(crate) async fn forget_cached_bindings_for_test(&self) {
        self.bindings.write().await.clear();
    }

    /// Hold the subscription table, parking any subscribe between its seed and its row.
    #[cfg(test)]
    pub(crate) async fn lock_subscriptions_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<ContextId, HashSet<(InstanceId, String)>>> {
        self.subscriptions.lock().await
    }

    #[cfg(test)]
    pub(crate) async fn bindings_cached(&self, context_id: &ContextId) -> bool {
        self.bindings.read().await.contains_key(context_id)
    }

    #[cfg(test)]
    pub(crate) async fn bindings_cached_has_ceiling(&self, context_id: &ContextId) -> bool {
        self.bindings.read().await.get(context_id).is_some_and(|b| b.binding.ceiling.is_some())
    }

    /// The binding as the cache holds it: stored fields only.
    fn stored_only(mut binding: ContextToolBinding) -> ContextToolBinding {
        binding.ceiling = None;
        binding.revoked.clear();
        binding.scope = None;
        binding
    }

    /// Cache `binding` (stored fields only) as read or written at
    /// `generation`, unless the cache already holds something newer.
    async fn cache_binding(&self, context_id: ContextId, generation: u64, binding: ContextToolBinding) {
        let mut cache = self.bindings.write().await;
        if cache.get(&context_id).is_none_or(|held| held.generation <= generation) {
            cache.insert(context_id, CachedBinding { generation, binding });
        }
    }

    /// The cached binding (and the generation it is held at) with the
    /// character's checks attached as of now, or
    /// `None` when there is no entry or the database has committed a write
    /// or prune since the entry was taken (the entry is then dropped). The
    /// checks and the generation are read in one hold of the database, so a
    /// prune the check itself makes is seen.
    async fn cached_binding(&self, context_id: &ContextId) -> McpResult<Option<(ContextToolBinding, u64)>> {
        let Some((held_generation, stored)) =
            self.bindings.read().await.get(context_id).map(|c| (c.generation, c.binding.clone()))
        else {
            return Ok(None);
        };
        let Some(db) = self.db.read().await.clone() else { return Ok(Some((stored, held_generation))) };
        let (attached, generation) = {
            let guard = db.lock();
            let attached = guard
                .attach_ceiling(*context_id, stored)
                .map_err(|e| McpError::BindingUnavailable { context: *context_id, reason: e.to_string() })?;
            (attached, guard.binding_generation(*context_id))
        };
        if generation == held_generation {
            return Ok(Some((attached, held_generation)));
        }
        let mut cache = self.bindings.write().await;
        if cache.get(context_id).is_some_and(|held| held.generation == held_generation) {
            cache.remove(context_id);
        }
        Ok(None)
    }

    /// Read the binding from the database and cache its stored fields.
    async fn load_binding(&self, context_id: &ContextId) -> McpResult<Option<(ContextToolBinding, u64)>> {
        let Some(db) = self.db.read().await.clone() else { return Ok(None) };
        let read = db
            .lock()
            .binding_read(*context_id)
            .map_err(|e| McpError::BindingUnavailable { context: *context_id, reason: e.to_string() })?;
        let Some(loaded) = read.binding else { return Ok(None) };
        self.cache_binding(*context_id, read.generation, Self::stored_only(loaded.clone())).await;
        Ok(Some((loaded, read.generation)))
    }

    /// Read a context's binding, hydrating from DB on cache miss (`None` if unbound or no DB).
    pub async fn binding(&self, context_id: &ContextId) -> Option<ContextToolBinding> {
        match self.binding_with_generation(context_id).await {
            Ok(found) => found.map(|(binding, _)| binding),
            Err(e) => {
                tracing::warn!(
                    context_id = %context_id,
                    error = ?e,
                    "failed to load context binding; treating as absent",
                );
                None
            }
        }
    }

    /// [`Self::binding`] for a caller that reports what it finds: `None` is a
    /// context with no binding, and a failed read is an error.
    pub(crate) async fn binding_if_any(&self, context_id: &ContextId) -> McpResult<Option<ContextToolBinding>> {
        Ok(self.binding_with_generation(context_id).await?.map(|(binding, _)| binding))
    }

    /// Like [`Self::binding`], surfacing DB read errors instead of treating them as unbound.
    pub async fn binding_checked(&self, context_id: &ContextId) -> McpResult<ContextToolBinding> {
        Ok(self.binding_with_generation(context_id).await?.map(|(binding, _)| binding).unwrap_or_default())
    }

    /// The binding with its checks attached and the generation it is current
    /// at. Never older than a committed prune or binding write.
    async fn binding_with_generation(&self, context_id: &ContextId) -> McpResult<Option<(ContextToolBinding, u64)>> {
        #[cfg(test)]
        self.injected_read_failure(context_id)?;
        if let Some(found) = self.cached_binding(context_id).await? {
            return Ok(Some(found));
        }
        self.load_binding(context_id).await
    }

    /// Whether `context` may still be sent a notification that came from `instance`:
    /// the full effective permission (stored, ceiling and revocations, through the
    /// generation-checked cached read), not the stored rows alone. A context with no
    /// binding gets nothing (fan-out only reaches bound contexts); a failed read of
    /// the binding is logged and refuses, since the answer is unknown.
    async fn may_deliver(&self, context: &ContextId, instance: &InstanceId) -> bool {
        if super::binding::is_context_scoped(instance)
            && !Capability::ContextServers.covers_in(&Capability::Instance(instance.clone()), Some(*context))
        {
            return false;
        }
        match self.binding_with_generation(context).await {
            Ok(Some((binding, _))) => binding.is_allowed(instance),
            Ok(None) => false,
            Err(e) => {
                tracing::error!(
                    context_id = %context,
                    instance = %instance,
                    error = ?e,
                    "could not read the binding to authorize a delivery; not delivering",
                );
                false
            }
        }
    }

    /// Capability gate for non-broker RPC facades (`shell`, `edit_input`, `submit_input`).
    pub async fn check_facade(&self, context_id: &ContextId, facade: &str) -> McpResult<()> {
        // Warm cache and surface any DB read error before falling back to `binding()`.
        self.binding_checked(context_id).await?;
        let binding = self.binding(context_id).await.unwrap_or_default();
        if !binding.allows(&super::binding::Capability::Facade(facade.to_string())) {
            return Err(McpError::FacadeDenied {
                facade: facade.to_string(),
            });
        }
        Ok(())
    }

    /// Gate and policy for the RPC shell (`facade:shell` → `Agent`, `facade:shell_readonly` → `ReadOnly`).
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

    /// Project discovery describes the performer's tools, not the requester
    /// who happens to list them. Keep the kernel command route available when
    /// the grant or the export goes away. Calls recheck both at enqueue.
    async fn project_tools(&self, context: ContextId) -> McpResult<Option<u8>> {
        let Some(dispatcher) = self.kj_dispatcher().await else {
            let Some(db) = self.db.read().await.clone() else { return Ok(None) };
            return db.lock().has_project(context).map(|placed| placed.then_some(0))
                .map_err(|e| McpError::BindingUnavailable { context, reason: e.to_string() });
        };
        let access = dispatcher.kernel_db().lock().project_orientation(context);
        let project = match access {
            Ok(None) => return Ok(None),
            Ok(Some(project)) => project,
            Err(_) => return Ok(Some(0)),
        };
        let Some(pin) = project.pinned_export else { return Ok(Some(0)) };
        if pin.online(dispatcher.kernel().execution()).is_none() {
            return Ok(Some(0));
        }
        Ok(Some(project.operations))
    }

    /// Compute visible tools for `context_id` sorted by visible name, persisting any new sticky names.
    pub async fn list_visible_tools(
        &self,
        context_id: ContextId,
        ctx: &CallContext,
    ) -> McpResult<Vec<(String, KernelTool)>> {
        let binding = self.binding_checked(&context_id).await?;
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

        let mut all: Vec<KernelTool> = Vec::new();
        let execution_binding = self.execution_binding(context_id).await?;
        let project = self.project_tools(context_id).await?;
        let bound = execution_binding.is_some() || project.is_some();
        let bound_profile = if let (Some(binding), Some(dispatcher)) =
            (&execution_binding, self.kj_dispatcher().await)
        {
            dispatcher
                .kernel()
                .execution()
                .info_for_binding(binding)
                .map(|i| i.profile)
        } else {
            None
        };
        for server in servers {
            let instance = server.instance_id().as_str();
            if bound && !Self::offered_remotely(instance) {
                continue;
            }
            let mut tools = server.list_tools(ctx).await?;
            if bound && instance == "builtin.file" {
                let is_exec = bound_profile == Some(kaijutsu_types::kaishd::Profile::Exec);
                tools.retain(|t| {
                    let operations = project.unwrap_or(7);
                    (t.name == "read" && operations & 1 == 1)
                        || (is_exec && operations & 3 == 3 && matches!(t.name.as_str(), "edit" | "write"))
                });
            }
            if bound && matches!(instance, "builtin.shell" | "builtin.shell_readonly") {
                let is_ro_provider = bound_profile != Some(kaijutsu_types::kaishd::Profile::Exec)
                    || instance == "builtin.shell_readonly";
                let kernel_only = project.is_some_and(|operations| {
                    operations & 1 == 0 || (!is_ro_provider && (operations != 7 || !binding.allows(&Capability::Exec)))
                });
                let desc = if kernel_only {
                    "Run standalone `kj` commands in the kernel only. This tool cannot run workspace programs \
                     or use a local shell. Redirects, heredocs and `--out` are refused. Check `kj context info .` \
                     for the project's access and provider status."
                } else if is_ro_provider {
                    "Run a kaish program on the bound read-only remote workspace (kaibo-style: \
                     in-process kaish builtins such as pwd, cat, grep, find, glob, jq, cd and \
                     read-only `git`, with NO system commands and NO writes). Standalone `kj` \
                     commands run in the kernel (redirects, heredocs, and `--out` are refused); \
                     mixed `kj` + workspace programs are refused — split them into separate calls. \
                     Local `/v/cas` paths do not exist on the remote provider."
                } else {
                    "Run a kaish program on the bound remote workspace. Standalone `kj` commands \
                     run in the kernel (redirects, heredocs, and `--out` are refused); mixed \
                     `kj` + workspace programs are refused — split them into separate calls. \
                     Local `/v/cas` paths do not exist on the remote provider."
                };
                for tool in &mut tools {
                    tool.description = Some(desc.into());
                }
            }
            all.extend(
                tools
                    .into_iter()
                    .filter(|kt| binding.allows_tool(&kt.instance, &kt.name)),
            );
        }

        // Filter before sticky resolution so denied tools stay out of `name_map`.
        self.apply_list_tools_filter(ctx, &mut all).await;

        // Unqualified when unique, else `instance__tool`, cleaned to Anthropic's `[a-zA-Z0-9_-]{1,128}`.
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

        // Merge stickily into a binding read afresh: a prune or write that
        // landed while the servers were listing must not be undone by the
        // copy read before it.
        let (mut binding, read_at) = self.binding_with_generation(&context_id).await?.unwrap_or_default();
        all.retain(|kt| binding.allows_tool(&kt.instance, &kt.name));
        resolutions.retain(|((instance, tool), _)| binding.allows_tool(instance, tool));
        let names_before = binding.name_map.len();
        binding.apply_resolutions(resolutions);
        if binding.name_map.len() != names_before {
            #[cfg(test)]
            if let Some(hook) = self.sticky_write_hook.lock().unwrap().as_ref() {
                hook();
            }
            // Only if nothing else wrote the binding since the read: a reset
            // or prune that landed meanwhile must not be written back. The
            // names are resolved again by the next listing.
            match self.persist_binding_at(context_id, &binding, None, Some(read_at)).await? {
                Some(generation) => self.cache_binding(context_id, generation, Self::stored_only(binding.clone())).await,
                None => tracing::debug!(context = %context_id.short(), "binding changed during a tool listing; sticky names not written"),
            }
        }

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
        // Sorted by visible name to preserve provider prompt prefix caches across restarts.
        out.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(out)
    }

    /// The instances `context_id` is bound to and may call, by id: the
    /// `<loadable-tools>` line. Empty when the context cannot run `shell`,
    /// which is how a model searches them.
    ///
    /// Read from the binding, not from which servers are up, so a server
    /// arriving or leaving does not change it. `*` covers the registered
    /// instances that are not external, and the `external` server names
    /// given.
    pub(crate) async fn loadable_instances(
        &self,
        context_id: ContextId,
        external: impl IntoIterator<Item = String>,
    ) -> McpResult<BTreeSet<String>> {
        let binding = self.binding_checked(&context_id).await?;
        let shell = InstanceId::new(crate::mcp::servers::ShellServer::INSTANCE);
        if !binding.allows_tool(&shell, "shell") {
            return Ok(BTreeSet::new());
        }
        let mut candidates: BTreeSet<InstanceId> = binding.candidate_instances().into_iter().collect();
        if binding.all_instances {
            candidates.extend(self.instances.read().await.keys()
                .filter(|id| !id.as_str().starts_with("external."))
                .cloned());
            candidates.extend(external.into_iter().map(|name| InstanceId::new(format!("external.{name}"))));
        }
        let project = self.project_tools(context_id).await?;
        let remote = project.is_some() || self.execution_binding(context_id).await?.is_some();
        Ok(candidates.into_iter()
            .filter(|id| !remote || Self::offered_remotely(id.as_str()))
            .filter(|id| id.as_str() != "builtin.file" || project.is_none_or(|operations| {
                (operations & 1 == 1 && binding.allows_tool(id, "read"))
                    || (operations & 3 == 3 && ["edit", "write"].iter().any(|tool| binding.allows_tool(id, tool)))
            }))
            // A grant of single tools names their instance.
            .filter(|id| binding.is_allowed(id)
                || binding.allowed_tools.iter().any(|(i, tool)| i == id && binding.allows_tool(i, tool)))
            .map(|id| id.as_str().to_string())
            .collect())
    }

    /// The instances a context bound to a remote workspace is offered.
    fn offered_remotely(instance: &str) -> bool {
        matches!(instance, "builtin.shell" | "builtin.shell_readonly" | "builtin.file")
            || Self::bound_control(instance)
    }

    fn bound_control(instance: &str) -> bool {
        matches!(instance, "builtin.turn" | "builtin.notes" | "builtin.tasks" | "builtin.kernel_info"
            | "builtin.tool_search" | "builtin.shell_operations")
    }

    async fn execution_binding(&self, context: ContextId) -> McpResult<Option<crate::execution::Binding>> {
        Ok(self.execution_placement(context).await?.0)
    }

    async fn execution_placement(&self, context: ContextId) -> McpResult<(Option<crate::execution::Binding>, bool)> {
        let db = match self.kj_dispatcher().await {
            Some(dispatcher) => dispatcher.kernel_db().clone(),
            None => match self.db.read().await.clone() {
                Some(db) => db,
                None => return Ok((None, false)),
            },
        };
        let unread = |e: crate::kernel_db::KernelDbError| McpError::BindingUnavailable { context, reason: e.to_string() };
        let db = db.lock();
        Ok((db.execution_binding(context).map_err(unread)?, db.has_project(context).map_err(unread)?))
    }

    async fn remote_file_route(
        &self, ctx: &CallContext, tool: &str,
    ) -> McpResult<Option<super::servers::file::RemoteFileRoute>> {
        use super::servers::file::remote_file_route;
        if let Some(dispatcher) = self.kj_dispatcher().await {
            return remote_file_route(&dispatcher.kernel_db().lock(), Some(dispatcher.kernel().execution()), ctx, tool);
        }
        let db = self.db.read().await.clone();
        match db {
            Some(db) => remote_file_route(&db.lock(), None, ctx, tool),
            None => Ok(None),
        }
    }

    /// Run a tool call through capability check, `PreCall`, server execution, and `PostCall`/`OnError`.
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
            context.id = ctx.inv.context_id.map(tracing::field::display),
            principal.id = %ctx.inv.principal_id,
            actor.id = %ctx.inv.actor_id,
            reviewer.id = tracing::field::Empty,
        )
    )]
    async fn call_tool_inner(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let context = ctx.require_context()?;
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if let Some(reviewer) = ctx.inv.reviewer_id {
            tracing::Span::current().record("reviewer.id", tracing::field::display(reviewer));
        }
        let server = {
            let guard = self.instances.read().await;
            guard
                .get(&params.instance)
                .cloned()
                .ok_or_else(|| McpError::InstanceNotFound(params.instance.clone()))?
        };

        // `builtin.console` exists only for a console assist, whose binding is
        // safe because the database clamps it (`attach_ceiling`). Without a
        // database the stored binding comes back unclamped, so refuse.
        if params.instance.as_str() == crate::runtime::console_assist::ASSIST_INSTANCE && !self.has_db().await {
            return Err(McpError::BindingUnavailable {
                context,
                reason: "the broker has no database, so the console assist's binding cannot be clamped".into(),
            });
        }

        // Warm cache + surface DB faults before enforcing the context's binding.
        self.binding_checked(&context).await?;
        let allowed = match self.binding(&context).await {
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
            .ok_or_else(|| McpError::InstanceNotFound(params.instance.clone()))?;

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

        // Resolve placement before hooks can open an ask or inspect a local path.
        let mut dispatch_ctx = ctx.clone();
        dispatch_ctx.reviewed_shell_binding = None;
        dispatch_ctx.reviewed_commit = Default::default();
        let is_file = params.instance.as_str() == super::servers::FileToolsServer::INSTANCE;
        let file_route = if is_file { self.remote_file_route(ctx, &params.tool).await? } else { None };
        let (execution_binding, project) = if is_file {
            (file_route.as_ref().map(|route| route.binding.clone()), false)
        } else {
            self.execution_placement(context).await?
        };
        if execution_binding.is_some() || project {
            match (params.instance.as_str(), params.tool.as_str()) {
                (instance, _) if Self::bound_control(instance) => {}
                ("builtin.file", "read") => {
                    let effective = self.binding_checked(&context).await?;
                    if !effective.allows_tool(&params.instance, &params.tool) {
                        return Err(McpError::CapabilityDenied {
                            instance: params.instance,
                            tool: params.tool,
                        });
                    }
                }
                ("builtin.file", "edit" | "write") => {
                    let effective = self.binding_checked(&context).await?;
                    if !effective.allows_tool(&params.instance, &params.tool) {
                        return Err(McpError::CapabilityDenied {
                            instance: params.instance,
                            tool: params.tool,
                        });
                    }
                    let is_exec = match self.kj_dispatcher().await {
                        Some(d) => execution_binding.as_ref().and_then(|binding| d.kernel().execution().info_for_binding(binding))
                            .is_some_and(|i| i.profile == kaijutsu_types::kaishd::Profile::Exec),
                        None => false,
                    };
                    if !is_exec {
                        return Err(McpError::Protocol(
                            "remote file edits require an online `exec` execution provider".into(),
                        ));
                    }
                }
                ("builtin.shell", "shell") | ("builtin.shell_readonly", "shell_readonly") => {
                    let effective = self.binding_checked(&context).await?;
                    if !effective.allows_tool(&params.instance, &params.tool) {
                        return Err(McpError::CapabilityDenied {
                            instance: params.instance,
                            tool: params.tool,
                        });
                    }
                    // Reject invalid arguments and workspace budgets before hooks can ask.
                    let parsed = super::servers::shell::validate_shell_params(&params)?;
                    let target = crate::execution::classify_bound_program(&parsed.command);
                    if project && let crate::execution::ProgramTarget::Refused(reason) = &target {
                        return Ok(super::servers::shell::rejected(reason));
                    }
                    if matches!(target, crate::execution::ProgramTarget::Workspace) {
                        let dispatcher = self.kj_dispatcher().await
                            .ok_or_else(|| McpError::Protocol("cannot validate the remote shell without a kj dispatcher".into()))?;
                        if project {
                            crate::runtime::remote_run::authorize_project_shell(
                                &dispatcher.kernel_db().lock(), dispatcher.kernel().execution(), context,
                                ctx.inv.actor_id, params.tool == "shell_readonly",
                            ).map_err(McpError::Protocol)?;
                        }
                        // Only `Profile::Exec` writable workspace calls spend `Capability::Exec`.
                        if params.tool == "shell"
                            && execution_binding.as_ref().and_then(|b| dispatcher.kernel().execution().info_for_binding(b))
                                .is_some_and(|info| info.profile == kaijutsu_types::kaishd::Profile::Exec)
                            && !effective.allows(&Capability::Exec)
                        {
                            return Err(McpError::CapabilityDenied {
                                instance: params.instance,
                                tool: params.tool,
                            });
                        }
                        if let Err(reason) = parsed.remote_request_mode(dispatcher.kernel().timeouts()) {
                            return Ok(super::servers::shell::rejected(&reason));
                        }
                        if params.tool == "shell" {
                            dispatch_ctx.reviewed_shell_binding = execution_binding.clone();
                        }
                    }
                }
                _ => {
                    return Err(McpError::Protocol(
                        "tool unsupported for a bound execution context".into(),
                    ));
                }
            }
        }

        // Uniform pre-dispatch tool-call check (`docs/rings.md`, "Universal tool-call guardians").
        // Kernel shells (`builtin.shell:shell`, `builtin.shell_readonly:shell_readonly`)
        // already flow through the AST shell gate in `evaluate_phase_body`.
        // `PreCall` hooks execute BEFORE synchronous guardian review or opening an
        // ask so a hook-denied call never sends arguments to a guardian or ledger.
        let mut advisory_tool_check: Option<crate::council::tool_action::ToolCallSubmission> = None;
        let mut pending_sync_action: Option<(crate::council::tool_action::JudgedAction, bool)> = None;
        if super::servers::shell::KernelShell::named(params.instance.as_str(), &params.tool).is_none() {
            let dispatcher_opt = self.kj_dispatcher().await;
            if let Some(dispatcher) = dispatcher_opt.as_ref() {
                let load = self.gate_config_load().await;
                let config = match &load {
                    Ok(config) => config,
                    Err(e) => {
                        return Err(McpError::refused_gate(
                            RefusalKind::GateUnavailable,
                            GATE_POLICY_SUBJECT,
                            None,
                            &e.to_string(),
                        ));
                    }
                };
                let performer = match self.performer_for(ctx).await {
                    Ok(performer) => performer,
                    Err(reason) => {
                        return Err(McpError::refused_gate(
                            RefusalKind::GateUnavailable,
                            GATE_POLICY_SUBJECT,
                            None,
                            &reason,
                        ));
                    }
                };
                let policy_override = config.tool_tier(
                    performer.as_ref(),
                    params.instance.as_str(),
                    &params.tool,
                );
                let uncovered_allow = config.allows_uncovered(performer.as_ref());
                let canonical_args = serde_json::to_string(
                    &crate::council::tool_action::canonicalize_json(params.arguments.clone()),
                )
                .unwrap_or_else(|_| params.arguments.to_string());
                let preview = if crate::council::tool_action::is_builtin_file_mutation(
                    params.instance.as_str(),
                    &params.tool,
                ) {
                    if let Some(route) = &file_route {
                        dispatch_ctx.reviewed_rel_cwd = Some(route.rel_cwd.clone());
                        Some(crate::council::tool_action::build_remote_file_edit_preview(
                            &route.rel_cwd,
                            &params.tool,
                            &params.arguments,
                        ))
                    } else {
                        let cwd_str = ctx.cwd.as_deref().map(|p| p.to_string_lossy().into_owned());
                        let p = crate::council::tool_action::build_file_edit_preview(
                            dispatcher.kernel(),
                            context,
                            cwd_str.as_deref(),
                            &params.tool,
                            &params.arguments,
                        )
                        .await;
                        dispatch_ctx.reviewed_local_path = Some(p.resolved_path.clone());
                        Some(p)
                    }
                } else {
                    None
                };
                let destination = preview
                    .as_ref()
                    .map(|p| p.resolved_path.clone())
                    .or_else(|| {
                        if crate::council::tool_action::is_external_instance(params.instance.as_str()) {
                            Some(crate::council::tool_action::canonical_external_destination(
                                params.instance.as_str(),
                                &params.tool,
                            ))
                        } else if crate::council::tool_action::is_cross_context_instance(params.instance.as_str()) {
                            Some(format!("{}:{}", params.instance, params.tool))
                        } else {
                            None
                        }
                    });
                let annotations = server.tool_annotations(&params.tool);
                let decision = crate::council::tool_action::classify_tool_call(
                    crate::council::tool_action::ToolCallInput {
                        instance: params.instance.as_str().to_string(),
                        tool: params.tool.clone(),
                        canonical_args: canonical_args.clone(),
                        destination,
                        annotations,
                        source: crate::council::tool_action::ToolCallSource::Broker,
                        preview,
                        sidecar_read_only: false,
                    },
                    policy_override,
                    uncovered_allow,
                );
                let check_learned_deny = || {
                    let caller = crate::kj::KjCaller {
                        cancel: cancel.child_token(),
                        ..crate::kj::KjCaller::new(ctx.inv.clone())
                    };
                    let db = dispatcher.kernel_db().lock();
                    crate::council::tool_action::learned_tool_deny(
                        &db,
                        &caller,
                        params.instance.as_str(),
                        &params.tool,
                        &canonical_args,
                    )
                };
                match decision {
                    crate::council::tool_action::PreDispatchDecision::AllowStatic => {
                        match check_learned_deny() {
                            Ok(Some(reason)) => {
                                return Err(McpError::submission_denied(
                                    GATE_POLICY_SUBJECT,
                                    None,
                                    reason,
                                ));
                            }
                            Err(reason) => {
                                return Err(McpError::refused_gate(
                                    RefusalKind::GateUnavailable,
                                    GATE_POLICY_SUBJECT,
                                    None,
                                    &reason,
                                ));
                            }
                            Ok(None) => {}
                        }
                    }
                    crate::council::tool_action::PreDispatchDecision::AllowAdvisory(sub) => {
                        match check_learned_deny() {
                            Ok(Some(reason)) => {
                                return Err(McpError::submission_denied(
                                    GATE_POLICY_SUBJECT,
                                    None,
                                    reason,
                                ));
                            }
                            Err(reason) => {
                                return Err(McpError::refused_gate(
                                    RefusalKind::GateUnavailable,
                                    GATE_POLICY_SUBJECT,
                                    None,
                                    &reason,
                                ));
                            }
                            Ok(None) => {
                                advisory_tool_check = Some(sub);
                            }
                        }
                    }
                    crate::council::tool_action::PreDispatchDecision::Deny { reason } => {
                        return Err(McpError::submission_denied(GATE_POLICY_SUBJECT, None, reason));
                    }
                    crate::council::tool_action::PreDispatchDecision::ConsultSync(action) => {
                        // Explicit `gate.toml` `ask` stays firm: no guardian, no standing allow.
                        let force_human = policy_override
                            == Some(crate::kj::gate_policy::ConfigTierOverride::Ask);
                        pending_sync_action = Some((action, force_human));
                    }
                }
            } else if self
                .enforce_unbound_deny
                .load(std::sync::atomic::Ordering::Relaxed)
                && !crate::council::tool_action::is_static_safe_builtin(
                    params.instance.as_str(),
                    &params.tool,
                )
            {
                return Err(McpError::refused_gate(
                    RefusalKind::GateUnavailable,
                    GATE_POLICY_SUBJECT,
                    None,
                    "pre-dispatch gate unavailable: no kj dispatcher wired (fail-closed)",
                ));
            }
        }

        // PreCall — may short-circuit the call entirely, or deny it outright.
        // Runs before synchronous guardian review so hard hook denials never
        // send arguments to a guardian or open a durable ask.
        let ctx = &dispatch_ctx;
        let pre_call = self
            .evaluate_phase(McpHookPhase::PreCall, &params, ctx, PhasePayload::None, &cancel)
            .await?;
        // PostCall still runs on a short circuit: it
        // observes that a (synthetic) result was produced, and can itself
        // replace or refuse it.
        if let Some(result) = pre_call.settle(McpHookPhase::PreCall)? {
            return self.post_call(&params, ctx, result, &cancel).await;
        }

        if let Some((action, force_human)) = pending_sync_action {
            let hook_id = HookId(GATE_POLICY_SUBJECT.into());
            let ask_spec = AskSpec {
                description: Some(format!("{}.{}", params.instance, params.tool)),
            };
            match self
                .run_permission_ask(
                    &hook_id,
                    &ask_spec,
                    &params,
                    ctx,
                    McpHookPhase::PreCall,
                    &PhasePayload::None,
                    None,
                    !force_human,
                    force_human,
                    Some(&action),
                    &cancel,
                )
                .await?
            {
                PermissionAskOutcome::Proceed { .. } => {}
                PermissionAskOutcome::Denied { reason, ask } => {
                    return Err(McpError::submission_denied(&hook_id.0, ask, reason));
                }
                PermissionAskOutcome::Unavailable { reason, ask } => {
                    return Err(McpError::refused_gate(
                        RefusalKind::GateUnavailable,
                        &hook_id.0,
                        ask,
                        &reason,
                    ));
                }
                PermissionAskOutcome::Pending { reason, ask } => {
                    return Err(McpError::refused_gate(
                        RefusalKind::Pending,
                        &hook_id.0,
                        ask,
                        &reason,
                    ));
                }
            }
        }

        if crate::council::tool_action::is_builtin_file_mutation(params.instance.as_str(), &params.tool) {
            let current = self.remote_file_route(&dispatch_ctx, &params.tool).await?;
            let same_placement = match (&file_route, &current) {
                (Some(reviewed), Some(current)) => reviewed.same_placement(current),
                (None, None) => true,
                _ => false,
            };
            if !same_placement {
                return Err(McpError::Protocol("the reviewed file execution placement changed; nothing was run".into()));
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
            context.id = ctx.inv.context_id.map(tracing::field::display),
            principal.id = %ctx.inv.principal_id,
            actor.id = %ctx.inv.actor_id,
            reviewer.id = tracing::field::Empty,
        );
        if let Some(reviewer) = ctx.inv.reviewer_id {
            span.record("reviewer.id", tracing::field::display(reviewer));
        }
        let execution_owns_hooks = server.result_hook_owner() == super::server_like::ResultHookOwner::Execution;
        let call_fut = server.call_tool(params, &dispatch_ctx, cancel_for_call).instrument(span);

        // Race against both the per-instance timeout and external cancellation.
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
                // Truncate oversized results (head + tail) to cap memory.
                let mut result = result;
                let size = estimate_result_size(&result);
                if size > policy.max_result_bytes {
                    truncate_result_to_budget(&mut result, policy.max_result_bytes);
                }
                if let Some(sub) = advisory_tool_check.take()
                    && !result.is_error
                    && let Some(dispatcher) = self.kj_dispatcher().await
                {
                    let caller = crate::kj::KjCaller {
                        cancel: cancel.child_token(),
                        ..crate::kj::KjCaller::new(ctx.inv.clone())
                    };
                    crate::council::tool_action::spawn_advisory_tool_check(
                        dispatcher.kernel().clone(),
                        caller,
                        sub,
                    );
                }
                if execution_owns_hooks { return Ok(result); }
                self.post_call(&call_params_for_hooks, ctx, result, &cancel).await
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

    /// Run `PostCall` on `result`; a hook may replace or refuse it.
    async fn post_call(
        &self,
        params: &KernelCallParams,
        ctx: &CallContext,
        result: KernelToolResult,
        cancel: &CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let outcome = self
            .evaluate_phase(McpHookPhase::PostCall, params, ctx, PhasePayload::Result(&result, None), cancel)
            .await?;
        Ok(outcome.settle(McpHookPhase::PostCall)?.unwrap_or(result))
    }

    /// Run `OnError`; `ShortCircuit` converts to `Ok`, `Deny`/`GateUnavailable`/`GatePending` override `err`.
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
            Ok(outcome) => match outcome.settle(McpHookPhase::OnError)? {
                Some(result) => Ok(result),
                None => Err(err),
            },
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

    /// Evaluate one hook phase in priority order; snapshots matches and drops the `hooks` lock before awaiting.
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
        // Reused by `run_kaish_hook` for `KJ_TOOL_PLAN` tier stamping to avoid reloading.
        let mut early_gate_config: Option<crate::kj::gate_policy::GateConfig> = None;
        // Gate policy. It refuses any server's `shell` or `shell_readonly`. An
        // allow verdict skips the PreCall hooks only on the kernel's own
        // shells: the policy reads kaish, and another server's tool of the
        // same name may run something else.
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
            // An allow skips hooks, not staged-content checks. A deny must
            // not even ask the provider to read the index.
            if policy.verdict() != approval_ledger::types::AskVerdict::Deny
                && ctx.reviewed_shell_binding.is_some()
                && params.instance.as_str() == "builtin.shell" && params.tool == "shell"
            {
                let dispatcher = self.kj_dispatcher().await
                    .ok_or_else(|| McpError::Protocol("commit inspection requires the kernel dispatcher".into()))?;
                let parsed = super::servers::shell::validate_shell_params(params)?;
                match Box::pin(crate::runtime::commit_guard::inspect(dispatcher.kernel(), ctx, &parsed, &statements, cancel)).await {
                    Ok(Some(review)) => ctx.reviewed_commit.set(review)
                        .map_err(|_| McpError::Protocol("this call already has a commit review; nothing ran".into()))?,
                    Ok(None) => {}
                    Err(reason) => return Ok(PhaseOutcome::Deny {
                        hook_id: HookId("commit-guard".into()), reason, ask: None,
                    }),
                }
            }
            match policy.verdict() {
                approval_ledger::types::AskVerdict::Allow => {
                    if super::servers::shell::KernelShell::named(params.instance.as_str(), &params.tool).is_some() {
                        return Ok(PhaseOutcome::Continue);
                    }
                    early_gate_config = Some(config.clone());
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
                    if let Some(context) = ctx.inv.context_id
                        && let Some(binding) = self.execution_binding(context).await?
                    {
                        let target = crate::execution::classify_planned(&statements);
                        if matches!(target, crate::execution::ProgramTarget::Refused(_)) {
                            // Let ShellServer return a structured ShellStatus::Rejected hint.
                            return Ok(PhaseOutcome::Continue);
                        }
                        if matches!(target, crate::execution::ProgramTarget::Workspace) {
                            let is_ro_provider = match self.kj_dispatcher().await {
                                Some(d) => d
                                    .kernel()
                                    .execution()
                                    .info_for_binding(&binding)
                                    .map(|i| i.profile == kaijutsu_types::kaishd::Profile::ReadOnly)
                                    .unwrap_or(true),
                                None => true,
                            };
                            // Kaibo-style read-only remote inspection: honor explicit `deny`
                            // and `ask` keys, but admit uncovered read-only builtins without
                            // requiring `[global].allow` expansion in `gate.toml`.
                            // Read-only inspection never waits on an answer:
                            // what a rule asks about is refused there.
                            if params.tool == "shell_readonly" || is_ro_provider {
                                if policy.has_no_explicit_ask_or_deny() {
                                    return Ok(PhaseOutcome::Continue);
                                }
                                return Ok(PhaseOutcome::Deny {
                                    hook_id: HookId(GATE_POLICY_SUBJECT.into()),
                                    ask: None,
                                    reason: "a read-only provider runs only what no rule asks about; nothing was run".into(),
                                });
                            }
                        }
                        // The bound shell gates it before it sends anything.
                    }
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
        if let Some((_, entry)) = snapshot.iter().find(|(_, entry)| matches!(&entry.action,
            HookAction::Ask(_) | HookAction::Invoke(HookBody::Kaish(_) | HookBody::KaishPath(_))))
            && phase != McpHookPhase::PreCall
            && let Some(context) = ctx.inv.context_id
            && (ctx.reviewed_shell_binding.is_some() || self.execution_binding(context).await?.is_some()) {
            // A result review holds captured output, which only a kernel
            // shell's command keeps.
            return Ok(PhaseOutcome::Deny { hook_id: entry.id.clone(), ask: None,
                reason: "result hooks that ask or run a script are unavailable for bound execution".into() });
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
                    // `tracing::event!` needs a const level.
                    macro_rules! log_hook {
                        ($level:ident) => {
                            tracing::event!(
                                target: "kaijutsu::hooks",
                                tracing::Level::$level,
                                hook_id = %entry.id,
                                phase = ?phase,
                                instance = %params.instance,
                                tool = %params.tool,
                                "{}",
                                spec.target,
                            )
                        };
                    }
                    match spec.level {
                        tracing::Level::TRACE => log_hook!(TRACE),
                        tracing::Level::DEBUG => log_hook!(DEBUG),
                        tracing::Level::INFO => log_hook!(INFO),
                        tracing::Level::WARN => log_hook!(WARN),
                        tracing::Level::ERROR => log_hook!(ERROR),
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
                HookAction::Invoke(body) => {
                    let script = match body {
                        HookBody::Builtin { name, hook } => {
                            // Guard against recursive re-entry via `broker.call_tool`.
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
                            continue;
                        }
                        HookBody::Kaish(script) => script,
                        HookBody::KaishPath(path) => {
                            // Read fresh per fire (uncached); unreadable path denies.
                            let body_read = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => return Err(McpError::Cancelled),
                                result = self.read_kaish_hook_body(&path) => result,
                            };
                            let script = match body_read {
                                Ok(script) => script,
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
                            script
                        }
                    };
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
            }
        }
        let Some((hook_id, description)) = escalation else {
            return Ok(PhaseOutcome::Continue);
        };
        self.settle_escalation(hook_id, description, params, ctx, phase, &payload, review, cancel).await
    }

    /// Open the chain's ask or collect an existing answer (`Continue` = allowed).
    #[allow(clippy::too_many_arguments)]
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
        // Hook asks bypass the council.
        Ok(match self.run_permission_ask(&hook_id, &spec, params, ctx, phase, payload, review, false, false, None, cancel).await? {
            PermissionAskOutcome::Proceed { .. } => PhaseOutcome::Continue,
            PermissionAskOutcome::Denied { reason, ask } => PhaseOutcome::Deny { hook_id, reason, ask },
            PermissionAskOutcome::Unavailable { reason, ask } => {
                PhaseOutcome::GateUnavailable { hook_id, reason, ask }
            }
            PermissionAskOutcome::Pending { reason, ask } => PhaseOutcome::GatePending { hook_id, reason, ask },
        })
    }

    /// Load `gate.toml` from `/config/kernel` (defaults to empty builtin-only config when no kernel is wired).
    async fn gate_config_load(&self) -> crate::kj::gate_policy::GateConfigLoad {
        match self.kj_dispatcher().await {
            Some(dispatcher) => {
                crate::kj::gate_policy::load_config(dispatcher.kernel().vfs(), dispatcher.kernel().kernel_db()).await
            }
            None => crate::kj::gate_policy::no_config(),
        }
    }

    /// Calling context's performer for per-performer `gate.toml` layers.
    async fn performer_for(&self, ctx: &CallContext) -> Result<Option<crate::kj::gate_policy::GatePerformer>, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else { return Ok(None) };
        let db = dispatcher.kernel_db().lock();
        crate::kj::gate_policy::performer_of(&db, ctx.inv.context_id)
    }

    /// Record a durable ask; PostCall/OnError requires a `ResultReview` owner to retain and resume.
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
        force_human: bool,
        judged_action: Option<&crate::council::tool_action::JudgedAction>,
        cancel: &CancellationToken,
    ) -> McpResult<PermissionAskOutcome> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        // The approval worker runs an allowed shell command from the ask alone,
        // so the shell never checks this call. Check it here.
        let shell = if phase == McpHookPhase::PreCall {
            super::servers::shell::check_before_ask(params)?
        } else {
            None
        };
        let metadata_wake = shell.as_ref().is_some_and(|parsed| parsed.wake_on_completion);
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
                context_id = ctx.inv.context_id.map(tracing::field::display),
                "permission ask fired with no KjDispatcher wired (Broker::set_kj_dispatcher never \
                 called, or a bare Broker::new() in a test); refusing (fail-closed, gate unavailable)",
            );
            return Ok(PermissionAskOutcome::Unavailable {
                reason: "permission ask: no kj dispatcher wired (fail-closed, gate unavailable)"
                    .into(),
                ask: None,
            });
        };

        let remote_mode = if let Some(parsed) = shell.as_ref()
            && let Some(context) = ctx.inv.context_id
            && matches!(crate::execution::classify_bound_program(&parsed.command), crate::execution::ProgramTarget::Workspace)
        {
            let current = self.execution_binding(context).await?;
            if ctx.reviewed_shell_binding.is_some() && ctx.reviewed_shell_binding != current {
                return Ok(PermissionAskOutcome::Unavailable {
                    reason: "the workspace binding changed; no ask was opened and nothing ran".into(), ask: None,
                });
            }
            current.map(|_| parsed.remote_request_mode(dispatcher.kernel().timeouts())
                .and_then(|mode| mode.with_review(ctx.reviewed_commit.get().copied())))
                .transpose().map_err(|reason| McpError::InvalidParams(serde::de::Error::custom(reason)))?
        } else {
            None
        };
        let caller = crate::kj::KjCaller {
            cancel: cancel.child_token(),
            ..crate::kj::KjCaller::new(
                ctx.inv.clone(),
            )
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
        if remote_mode.and_then(|mode| mode.review()).is_some() {
            // Hook labels can be trimmed. The proof binds the exact source
            // sent to the provider, including leading or trailing whitespace.
            let (Some(source), Some(parsed)) = (&mut gate_spec.exec_source, &shell) else {
                return Ok(PermissionAskOutcome::Unavailable {
                    reason: "the reviewed commit has no executable source; nothing ran".into(), ask: None,
                });
            };
            source.clone_from(&parsed.command);
        }
        gate_spec.publishes_pair = ctx.publishes_pair && phase == McpHookPhase::PreCall;
        // Only a published receipt keeps the wake mode. Without one the worker
        // would send the ordinary notice, which carries source and output.
        if metadata_wake && !gate_spec.publishes_pair {
            return Ok(PermissionAskOutcome::Unavailable {
                reason: "This command needs approval, and this caller has no receipt to keep wake_on_completion: true. \
                         No ask was opened and nothing was run. To ask for approval, send the call without \
                         wake_on_completion; its notice will include the command's output.".into(),
                ask: None,
            });
        }
        gate_spec.tool_call = ctx.inv.tool_call;
        let gate_config = crate::kj::gate_policy::load_config(dispatcher.kernel().vfs(), dispatcher.kernel().kernel_db()).await;
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let council = if council && phase == McpHookPhase::PreCall {
            match crate::council::gate::consult_action(
                dispatcher.kernel(),
                &caller,
                &gate_spec,
                judged_action,
                &gate_config,
            )
            .await
            {
                Ok(council) => council,
                Err(reason) => return Ok(PermissionAskOutcome::Unavailable { reason, ask: None }),
            }
        } else {
            None
        };
        let outcome = crate::kj::gate::run_gate_recorded_with_remote_mode(
            dispatcher.kernel(),
            &caller,
            gate_spec,
            dispatcher.kernel().ledger_flows(),
            &gate_config,
            council,
            force_human,
            remote_mode,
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
                Ok(()) => Ok(PermissionAskOutcome::Proceed { check: Default::default() }),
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
                    context_id = ctx.inv.context_id.map(tracing::field::display),
                    ask = %outcome.ask_description(),
                    "permission ask allowed",
                );
                PermissionAskOutcome::Proceed { check: outcome.check.clone() }
            }
            crate::kj::gate::GateVerdict::Denied => {
                tracing::debug!(
                    target: "kaijutsu::hooks",
                    hook_id = %hook_id,
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = ctx.inv.context_id.map(tracing::field::display),
                    ask = %outcome.ask_description(),
                    "permission ask denied",
                );
                let reason = if outcome.ask.is_some() {
                    format!("permission ask: denied [{}]: {}", outcome.ask_description(), outcome.reason)
                } else {
                    outcome.reason
                };
                PermissionAskOutcome::Denied { reason, ask: outcome.ask }
            }
            crate::kj::gate::GateVerdict::Unavailable => {
                tracing::warn!(
                    target: "kaijutsu::hooks",
                    hook_id = %hook_id,
                    instance = %params.instance,
                    tool = %params.tool,
                    context_id = ctx.inv.context_id.map(tracing::field::display),
                    ask = %outcome.ask_description(),
                    reason = %outcome.reason,
                    "permission ask gate unavailable; refusing (fail-closed)",
                );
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
                    context_id = ctx.inv.context_id.map(tracing::field::display),
                    ask = %outcome.ask_description(),
                    "permission ask recorded; waiting for its reviewer (nothing ran)",
                );
                PermissionAskOutcome::Pending {
                    reason: outcome.ask_summary(),
                    ask: outcome.ask.clone(),
                }
            }
        })
    }

    /// Run a `HookBody::Kaish` script in a single-use context shell.
    /// Exposes `KJ_HOOK_PHASE`, `KJ_HOOK_INSTANCE`, `KJ_HOOK_TOOL`, `KJ_PRINCIPAL`,
    /// `KJ_CONTEXT`, `KJ_TOOL_ARGS`, plus `KJ_TOOL_RESULT` (PostCall), `KJ_TOOL_ERROR`
    /// (OnError), and `KJ_TOOL_PLAN`/`KJ_TOOL_PLAN_ERROR` (shell tools).
    #[allow(clippy::too_many_arguments)]
    async fn run_kaish_hook(
        &self,
        phase: McpHookPhase,
        body: &str,
        params: &super::types::KernelCallParams,
        ctx: &CallContext,
        payload: &PhasePayload<'_>,
        cancel: &CancellationToken,
        preloaded_gate_config: Option<&crate::kj::gate_policy::GateConfig>,
    ) -> McpResult<KaishHookOutcome> {
        let context = ctx.require_context()?;
        use std::collections::HashMap;

        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let dispatcher = match self
            .kj_dispatcher
            .read()
            .await
            .as_ref()
            .and_then(|w| w.upgrade())
        {
            Some(d) => d,
            None => {
                // Missing infrastructure escalates rather than attributing a denial.
                return Ok(KaishHookOutcome::Escalate(
                    "kaish hook requires Broker::set_kj_dispatcher; not wired".to_string(),
                ));
            }
        };
        let prepare = EmbeddedKaish::for_context(
            &dispatcher,
            "hook",
            ShellIdentity {
                requester: ctx.inv.principal_id, performer: ctx.inv.actor_id, reviewer: ctx.inv.reviewer_id,
                context: context, session: ctx.inv.session_id,
            },
            ShellPolicy::Hook, ShellCwd::Context,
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

        // The hook body runs inside the call it guards: its own `kj` and tool
        // calls carry that call's turn and rc depth.
        let mut vars: HashMap<String, kaish_kernel::ast::Value> = ctx.inv.shell_vars();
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
            kaish_kernel::ast::Value::String(ctx.inv.principal_id.to_hex()),
        );
        vars.insert(
            "KJ_CONTEXT".into(),
            kaish_kernel::ast::Value::String(context.to_hex()),
        );
        vars.insert(
            "KJ_TOOL_ARGS".into(),
            kaish_kernel::ast::Value::String(args_json),
        );

        // Reuse PreCall's gate config load when available.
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

        let inspected = phase == McpHookPhase::PreCall && params.instance.as_str() == "builtin.shell"
            && params.tool == "shell" && ctx.reviewed_shell_binding.is_some() && ctx.reviewed_commit.get().is_some();
        vars.insert("KJ_COMMIT_INSPECTED".into(), kaish_kernel::ast::Value::String(if inspected { "yes" } else { "no" }.into()));
        vars.insert("KJ_COMMIT_PLAN".into(), kaish_kernel::ast::Value::String("unknown".into()));

        // Populate `KJ_TOOL_PLAN` (or `KJ_TOOL_PLAN_ERROR` on parse failure) for shell calls.
        // Commands are annotated with `kj_readonly`, `clause`, `interpreter`, and `tier`.
        if matches!(params.tool.as_str(), "shell" | "shell_readonly")
            && let Some(command) = params.arguments.get("command").and_then(|v| v.as_str())
        {
            match kaish_kernel::ast::plan::plan_program(command) {
                    Ok(statements) => {
                        let class = crate::execution::commit::hook_class(&statements);
                        vars.insert("KJ_COMMIT_PLAN".into(), kaish_kernel::ast::Value::String(class.into()));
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
                        let performer = {
                            let db = dispatcher.kernel_db().lock();
                            crate::kj::gate_policy::performer_of(&db, ctx.inv.context_id).unwrap_or_else(|e| {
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
                            dispatcher.kernel(), context, params.tool == "shell", &statements,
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
                    context_id = ctx.inv.context_id.map(tracing::field::display),
                    error = %e,
                    "kaish hook body faulted; escalating to an ask rather than denying — \
                     a runtime fault is not a verdict",
                );
                Ok(KaishHookOutcome::Escalate(format!("kaish hook exec error: {e}")))
            }
        }
    }

    /// Read a `HookBody::KaishPath` body fresh from the VFS. Deliberately
    /// uncached: every call re-reads `path`, so an
    /// edit to the file reaches the running hook with no reinstall. Reached the same way
    /// `run_kaish_hook` reaches its `KjDispatcher`: upgrade the stashed
    /// `Weak`, then `dispatcher.kernel().vfs()`.
    pub(crate) async fn read_kaish_hook_body(&self, path: &str) -> Result<String, String> {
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
    // the same PreCall/PostCall/OnError verdict as a `shell` tool call,
    // matched as `instance: builtin.shell, tool: shell, args: {command}`.
    //
    // Deliberately NOT a full reroute through `call_tool`: these RPC paths
    // stream output, register a cancel token, and write directly to context
    // blocks — none of which `call_tool`'s `(KernelCallParams) ->
    // KernelToolResult` shape carries. Evaluating the phases directly and
    // handing the caller a verdict to act on is the smaller, honest
    // integration this shape calls for.

    /// Instance/tool identity used to match a direct kaish exec against the
    /// broker's hook tables — the identity `builtin.shell`'s real tool call
    /// presents, so a hook written against `shell` fires on both paths.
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

    /// Run `PreCall` against `command` as if it were a `shell` tool call. The caller must honor the verdict before running anything:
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
        // These callers run source in a kernel shell. A bound context's
        // program belongs on its provider, so only what needs no gate passes.
        match self.bound_program_needs_gate(command, &params, ctx).await {
            Ok(false) => {}
            Ok(true) => {
                return ShellHookVerdict::Denied(McpError::submission_denied(&params.tool, None,
                    "this context's programs run on a remote execution provider, which only a model's own shell \
                     call reaches; nothing was run".into()));
            }
            Err(error) => return ShellHookVerdict::Denied(error),
        }
        let mut check = crate::council::programs::RunCheck::default();
        let outcome = match self
            .evaluate_phase(McpHookPhase::PreCall, &params, ctx, PhasePayload::None, cancel)
            .await
        {
            // These callers run source for a session, not for a model's turn,
            // so there is no turn for a yield to end.
            Ok(PhaseOutcome::Continue) if crate::kj::yield_intent::in_source(command) => {
                return ShellHookVerdict::Denied(McpError::submission_denied(&params.tool, None,
                    "kj yield ends a model's own turn, so only that turn's shell call can use it; nothing was run".into()));
            }
            Ok(PhaseOutcome::Continue) => match self.ask_tier_ask(command, &params, ctx, cancel).await {
                Ok(Ok(held)) => {
                    check = held;
                    Ok(PhaseOutcome::Continue)
                }
                Ok(Err(outcome)) => Ok(outcome),
                Err(e) => Err(e),
            },
            other => other,
        };
        ShellHookVerdict::from_phase(McpHookPhase::PreCall, outcome, check)
    }

    /// Asking statements in `command` under gate policy (`Ok(None)` when allowed/denied/unparseable).
    async fn ask_tier(&self, command: &str, ctx: &CallContext) -> Result<Option<AskTier>, String> {
        let Ok(statements) = kaish_kernel::ast::plan::plan_program(command) else {
            return Ok(None);
        };
        let load = self.gate_config_load().await;
        let config = load.as_ref().map_err(|e| e.to_string())?;
        let performer = self.performer_for(ctx).await?;
        let layers = crate::kj::gate_policy::Layers { config, performer: performer.as_ref() };
        let mut policy = self.program_policy(command, &statements, ctx, layers).await?;
        let root = self.actor_is_root(ctx).await?;
        if let (false, Some(dispatcher), Some(context)) = (root, self.kj_dispatcher().await, ctx.inv.context_id) {
            let scripted = crate::council::evidence::statements_running_scripts(dispatcher.kernel(), context, &statements).await;
            policy.uncover_scripts(|i| statements.get(i).is_some_and(|s| scripted.contains(&s.index)));
        }
        if policy.verdict() != approval_ledger::types::AskVerdict::Escalate {
            return Ok(None);
        }
        let council = !root && self.council_applies(config, ctx, performer.as_ref()).await?;
        Ok(policy.describe_asks_planned(&statements, !root).map(|description| AskTier { description, council }))
    }

    /// Whether the council or guardian judges `ctx`'s decisions (`false` for consoles or without a dispatcher).
    async fn council_applies(
        &self,
        config: &crate::kj::gate_policy::GateConfig,
        ctx: &CallContext,
        performer: Option<&crate::kj::gate_policy::GatePerformer>,
    ) -> Result<bool, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else { return Ok(false) };
        let context = ctx.require_context().map_err(|e| e.to_string())?;
        let db = dispatcher.kernel_db().lock();
        crate::council::gate::judged(&db, config, context, performer)
    }

    /// Whether `ctx`'s actor is a live root character (uncovered statements run without an ask).
    async fn actor_is_root(&self, ctx: &CallContext) -> Result<bool, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else {
            return Ok(false);
        };
        let db = dispatcher.kernel_db().lock();
        match db.get_character(ctx.inv.actor_id) {
            Ok(sheet) => Ok(sheet.is_some_and(|s| s.root && s.retired_at.is_none())),
            Err(e) => Err(format!("gate policy could not read the actor's character sheet: {e} (fail-closed)")),
        }
    }

    /// Whether `command` is a bound context's workspace program that the gate
    /// would have to decide.
    async fn bound_program_needs_gate(&self, command: &str, params: &KernelCallParams, ctx: &CallContext) -> McpResult<bool> {
        let Some(context) = ctx.inv.context_id else { return Ok(false) };
        let Some(binding) = self.execution_binding(context).await? else { return Ok(false) };
        if !matches!(crate::execution::classify_bound_program(command), crate::execution::ProgramTarget::Workspace) {
            return Ok(false);
        }
        let Ok(statements) = kaish_kernel::ast::plan::plan_program(command) else { return Ok(false) };
        let load = self.gate_config_load().await;
        let config = load.as_ref().map_err(|e| McpError::Protocol(e.to_string()))?;
        let performer = self.performer_for(ctx).await.map_err(McpError::Protocol)?;
        let layers = crate::kj::gate_policy::Layers { config, performer: performer.as_ref() };
        let policy = self.program_policy(command, &statements, ctx, layers).await.map_err(McpError::Protocol)?;
        let read_only = params.tool == "shell_readonly"
            || match self.kj_dispatcher().await {
                Some(d) => d.kernel().execution().info_for_binding(&binding)
                    .is_none_or(|i| i.profile == kaijutsu_types::kaishd::Profile::ReadOnly),
                None => true,
            };
        Ok(policy.verdict() == approval_ledger::types::AskVerdict::Escalate
            && !(read_only && policy.has_no_explicit_ask_or_deny()))
    }

    /// Evaluate gate policy at full depth (learned rules + config + builtins).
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
            context_id: ctx.inv.context_id,
            principal_id: ctx.inv.principal_id,
            actor_id: ctx.inv.actor_id,
        };
        let db = dispatcher.kernel_db().lock();
        crate::kj::gate_policy::evaluate(&db, &spec, caller, layers)
            .map_err(|e| format!("gate policy could not read its rules: {e} (fail-closed — a ledger fault, not a decision)"))
    }

    /// The check for a submission the static rules allowed, which nobody
    /// read.
    async fn unread_check(&self, ctx: &CallContext) -> Result<crate::council::programs::RunCheck, String> {
        let Some(dispatcher) = self.kj_dispatcher().await else { return Ok(Default::default()) };
        let load = self.gate_config_load().await;
        let config = load.as_ref().map_err(|e| e.to_string())?;
        let performer = self.performer_for(ctx).await?;
        let layers = crate::kj::gate_policy::Layers { config, performer: performer.as_ref() };
        let scripts = crate::kj::gate::scripts_unread(&dispatcher.kernel_db().lock(), ctx.inv.actor_id, layers)?;
        Ok(crate::council::programs::RunCheck { scripts, ..Default::default() })
    }

    /// Open the gate-policy ask for RPC shell paths after PreCall hooks pass.
    /// Consults the council first when enabled for `ctx`'s performer and non-root actor.
    async fn ask_tier_ask(
        &self,
        command: &str,
        params: &KernelCallParams,
        ctx: &CallContext,
        cancel: &CancellationToken,
    ) -> McpResult<Result<crate::council::programs::RunCheck, PhaseOutcome>> {
        let hook_id = HookId(GATE_POLICY_SUBJECT.into());
        let tier = match self.ask_tier(command, ctx).await {
            Ok(Some(tier)) => tier,
            Ok(None) => {
                return Ok(match self.unread_check(ctx).await {
                    Ok(check) => Ok(check),
                    Err(reason) => Err(PhaseOutcome::GateUnavailable { hook_id, reason, ask: None }),
                });
            }
            Err(reason) => return Ok(Err(PhaseOutcome::GateUnavailable { hook_id, reason, ask: None })),
        };
        let spec = AskSpec { description: Some(tier.description) };
        Ok(match self
            .run_permission_ask(
                &hook_id, &spec, params, ctx, McpHookPhase::PreCall, &PhasePayload::None, None, tier.council, false, None, cancel,
            )
            .await?
        {
            PermissionAskOutcome::Proceed { check } => Ok(check),
            PermissionAskOutcome::Denied { reason, ask } => {
                tracing::info!(hook_id = %format!("hook:{hook_id}"), phase = ?McpHookPhase::PreCall, reason = %reason, "hook.deny");
                return Err(McpError::submission_denied(&hook_id.0, ask, reason));
            }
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
        let outcome = self
            .evaluate_phase(McpHookPhase::PostCall, params, ctx, PhasePayload::Result(result, review), cancel)
            .await;
        ShellHookVerdict::from_phase(McpHookPhase::PostCall, outcome, Default::default())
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
        let outcome = self
            .evaluate_phase(McpHookPhase::OnError, params, ctx, PhasePayload::Error(err, review), cancel)
            .await;
        ShellHookVerdict::from_phase(McpHookPhase::OnError, outcome, Default::default())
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

    /// The authority layer's answer for `instance` on `binding`, which must have its
    /// checks attached: `Some(reason)` when a standing revocation covers the instance or
    /// the context's authority ceiling does not permit it. Stored grants are not
    /// consulted: a context that merely does not list an instance keeps access to its
    /// resources.
    fn authority_denial(binding: &ContextToolBinding, instance: &InstanceId) -> Option<String> {
        let cap = Capability::Instance(instance.clone());
        if let Some(revoked) = binding.revoked.iter().find(|r| r.covers_in(&cap, binding.effective_scope())) {
            return Some(format!(
                "it was revoked from this context (revocation '{}'); only a person's `kj binding allow` lifts a revocation",
                crate::kj::binding::cap_label(revoked),
            ));
        }
        (!binding.ceiling_allows(&cap))
            .then(|| "it is above what this character's authority file allows (its ceiling)".to_string())
    }

    /// What the authority layer says about `context` using `instance`, and whether the
    /// context is bound at all.
    ///
    /// Three states, kept apart: a *denial* (a revocation covers the instance, or the
    /// ceiling does not permit it); a binding that merely does not list the instance
    /// (not a denial here); and a context that is *genuinely unbound*: no stored binding
    /// and no authority ceiling. A converted context whose binding row is empty or absent
    /// is not unbound, since its ceiling still applies. A failed read is an error, not
    /// any of these.
    async fn resource_standing(&self, context: &ContextId, instance: &InstanceId) -> McpResult<ResourceStanding> {
        // Cross-context `context.<hex>.*` MCP resource reads are always refused,
        // even if a context has no stored binding or no authority ceiling.
        if super::binding::is_context_scoped(instance)
            && !Capability::ContextServers.covers_in(&Capability::Instance(instance.clone()), Some(*context))
        {
            return Ok(ResourceStanding {
                bound: true,
                listed: false,
                denial: Some(format!("cross-context scoped instance '{instance}' is not permitted for context {}", context.short())),
            });
        }
        // The binding with its checks attached, or (no stored row) the checks alone: one
        // read of the database either way.
        let (checked, listed) = match self.cached_binding(context).await? {
            Some((binding, _)) => {
                let listed = binding.is_allowed(instance);
                (Some(binding), listed)
            }
            None => {
                let Some(db) = self.db.read().await.clone() else {
                    return Ok(ResourceStanding { bound: false, listed: false, denial: None });
                };
                let read = db
                    .lock()
                    .binding_read(*context)
                    .map_err(|e| McpError::BindingUnavailable { context: *context, reason: e.to_string() })?;
                match read.binding {
                    Some(binding) => {
                        self.cache_binding(*context, read.generation, Self::stored_only(binding.clone())).await;
                        let listed = binding.is_allowed(instance);
                        (Some(binding), listed)
                    }
                    None => ((read.checks.ceiling.is_some()).then_some(read.checks), false),
                }
            }
        };
        let Some(checked) = checked else {
            // No stored binding and no authority ceiling: fail closed instead of
            // falling through to the retired unconverted open-resource path.
            return Ok(ResourceStanding {
                bound: false,
                listed: false,
                denial: Some(format!("context {} has no loadout or authority ceiling", context.short())),
            });
        };
        let mut denial = Self::authority_denial(&checked, instance);
        if let Some(why) = denial.as_mut() {
            // Name the character, placement and file, as the `kj` path does.
            let origin = match self.db.read().await.clone() {
                Some(db) => db.lock().authority_origin(*context).ok().flatten(),
                None => None,
            };
            if let Some(origin) = origin {
                why.push_str(&format!(" (character authority: {origin})"));
            }
        }
        Ok(ResourceStanding { bound: true, listed, denial })
    }

    /// Refuse a resource request for `instance` from a context the authority layer
    /// denies it (see [`Self::resource_standing`]). Returns whether the context is
    /// bound and lists it; a failed read of the binding refuses.
    async fn require_instance_access(&self, context: ContextId, instance: &InstanceId) -> McpResult<ResourceStanding> {
        let standing = self.resource_standing(&context, instance).await?;
        match standing.denial {
            Some(why) => Err(McpError::Protocol(format!("instance {instance} is not available to context {context}: {why}"))),
            None => Ok(standing),
        }
    }

    /// Whether resource content may still go to `context` (the authority layer does not
    /// deny it). A failed read refuses and logs. Unlike [`Self::may_deliver`] this does
    /// not ask whether the stored grants list the instance: a context that could
    /// subscribe keeps receiving until the authority layer denies it.
    async fn resource_access_open(&self, context: &ContextId, instance: &InstanceId) -> bool {
        match self.resource_standing(context, instance).await {
            Ok(standing) => standing.denial.is_none(),
            Err(e) => {
                tracing::error!(
                    context_id = %context,
                    instance = %instance,
                    error = ?e,
                    "could not read the binding to authorize a resource delivery; not delivering",
                );
                false
            }
        }
    }

    /// Whether a subscription for a context may be kept or recorded now, else why not.
    /// A subscribe that began bound is refused if the binding has since been cleared.
    async fn subscription_open(&self, context: &ContextId, instance: &InstanceId, start: &ResourceStanding) -> Result<(), String> {
        match self.resource_standing(context, instance).await {
            Ok(now) => {
                if let Some(why) = now.denial {
                    return Err(why);
                }
                if start.bound && !now.bound {
                    return Err("its binding was cleared".to_string());
                }
                if start.listed && !now.listed {
                    return Err("its binding was narrowed to no longer list it".to_string());
                }
                Ok(())
            }
            Err(e) => {
                tracing::error!(
                    context_id = %context,
                    instance = %instance,
                    error = ?e,
                    "could not read the binding to authorize a subscription; refusing",
                );
                Err("its binding could not be read".to_string())
            }
        }
    }

    /// Re-run the check a delivery was admitted by, at the moment it is written.
    async fn delivery_open(&self, gate: DeliveryGate, context: Option<ContextId>, instance: &InstanceId) -> bool {
        match (gate, context) {
            (DeliveryGate::Never, _) => true,
            (_, None) => true,
            (DeliveryGate::Effective, Some(c)) => self.may_deliver(&c, instance).await,
            (DeliveryGate::Resources, Some(c)) => self.resource_access_open(&c, instance).await,
        }
    }

    /// List resources advertised by `instance`.
    pub async fn list_resources(
        &self,
        instance: &InstanceId,
        ctx: &CallContext,
    ) -> McpResult<KernelResourceList> {
        let context = ctx.require_context()?;
        self.require_instance_access(context, instance).await?;
        let server = self.resolve_instance(instance).await?;
        let list = server.list_resources(ctx).await?;
        // A revocation during the upstream call returns nothing.
        self.require_instance_access(context, instance).await?;
        Ok(list)
    }

    /// Read a resource by URI and emit a root `BlockKind::Resource` block, recording its parent id.
    pub async fn read_resource(
        &self,
        instance: &InstanceId,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<KernelReadResource> {
        let context = ctx.require_context()?;
        self.require_instance_access(context, instance).await?;
        let server = self.resolve_instance(instance).await?;
        let result = server.read_resource(uri, ctx).await?;
        // The store is taken first so the recheck is the last await before the write: a
        // revocation that landed during the upstream read refuses it, and nothing is
        // returned or written for a context the authority layer now denies.
        let docs = self.documents.read().await.clone();
        self.require_instance_access(context, instance).await?;

        // First content chunk drives the block payload (synthesizes empty text if none).
        if let Some(docs) = docs {
            let payload = resource_payload_from_contents(
                instance,
                uri,
                result.contents.first(),
                None,
            );
            let summary = payload.summary_line();
            match docs.insert_resource_block_as(
                context,
                None,
                &payload,
                summary,
                Some(kaijutsu_types::PrincipalId::system()),
            ) {
                Ok(block_id) => {
                    self.resource_parents.lock().await.insert(
                        (context, instance.clone(), uri.to_string()),
                        block_id,
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        context_id = ctx.inv.context_id.map(tracing::field::display),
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

    /// Subscribe this context to `uri` updates on `instance`, seeding a root resource block if missing.
    pub async fn subscribe(
        self: &Arc<Self>,
        instance: &InstanceId,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<()> {
        let context = ctx.require_context()?;
        let server = self.resolve_instance(instance).await?;
        let _lock = self.lock_uri(instance, uri).await;
        // A cancelled subscribe may have started the stream; the guard checks for a watcher.
        let mut compensation = SubscribeCompensation {
            broker: self.clone(),
            instance: instance.clone(),
            uri: uri.to_string(),
            server: server.clone(),
            ctx_id: context,
            armed: true,
        };
        let result = self.subscribe_locked(&server, instance, uri, context, ctx).await;
        compensation.armed = false;
        result
    }

    /// The body of `subscribe`, run under the URI lock.
    async fn subscribe_locked(
        &self,
        server: &Arc<dyn McpServerLike>,
        instance: &InstanceId,
        uri: &str,
        context: ContextId,
        ctx: &CallContext,
    ) -> McpResult<()> {
        let key = (context, instance.clone(), uri.to_string());
        // Loads and caches the binding, so the insert check below reads a warm cache.
        // A context the authority layer denies never subscribes, and a failed read
        // refuses. Only a context with no binding and no ceiling is not gated below.
        let start = self.require_instance_access(context, instance).await?;

        // Subscribe first: a refused subscribe must leave no block or parent row.
        server.subscribe(uri, ctx).await?;

        let has_parent = self.resource_parents.lock().await.contains_key(&key);
        let seeded = if has_parent {
            Ok(())
        } else {
            // `read_resource` logs a failed block insert and answers Ok; updates need the parent.
            match self.read_resource(instance, uri, ctx).await {
                Ok(_) if self.documents.read().await.is_some()
                    && !self.resource_parents.lock().await.contains_key(&key) =>
                {
                    Err(McpError::Protocol(format!(
                        "subscribe {uri}: the root resource block could not be written"
                    )))
                }
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            }
        };
        if let Err(e) = seeded {
            self.rollback_subscribe(server, instance, uri, context).await;
            return Err(e);
        }

        // The instance check and the row share the `subscriptions` lock, and `unregister`
        // removes the instance before it collects rows: a row never outlives its instance.
        let (live, allowed) = {
            let mut subs = self.subscriptions.lock().await;
            let live = self
                .instances
                .read()
                .await
                .get(instance)
                .is_some_and(|s| Arc::ptr_eq(s, server));
            // `clear_binding` and `set_binding` install the new binding before they sweep
            // rows, so a row that lands after the sweep's snapshot sees the revocation here.
            // A subscribe that began listing the instance is also refused once a narrowing
            // drops it (`listed` reads the instance grants; the sweep keys on
            // `candidate_instances`, which also counts tool-only grants, so a tool-only
            // narrowing does not refuse here). An unbound target is not gated.
            // The authority layer, read afresh: a revocation that keeps the stored rows
            // (`context-servers`, a facade, `*`, a ceiling cut) must refuse too.
            let verdict = if live { self.subscription_open(&context, instance, &start).await } else { Ok(()) };
            let allowed = live && verdict.is_ok();
            if live && allowed {
                subs.entry(context)
                    .or_default()
                    .insert((instance.clone(), uri.to_string()));
            }
            (live, verdict)
        };
        if !live || allowed.is_err() {
            self.rollback_subscribe(server, instance, uri, context).await;
            return Err(if live {
                McpError::Protocol(format!(
                    "subscribe {uri}: instance {instance} is no longer available to context {context}: {}",
                    allowed.err().unwrap_or_default(),
                ))
            } else {
                McpError::InstanceNotFound(instance.clone())
            });
        }
        Ok(())
    }

    /// Undo a failed subscribe under the URI lock: drop its parent block entry (unless an
    /// earlier subscribe of this context owns the row) and stop the stream if nobody watches.
    async fn rollback_subscribe(
        &self,
        server: &Arc<dyn McpServerLike>,
        instance: &InstanceId,
        uri: &str,
        context: ContextId,
    ) {
        let want = (instance.clone(), uri.to_string());
        let (own_row, any_row) = {
            let subs = self.subscriptions.lock().await;
            (
                subs.get(&context).is_some_and(|set| set.contains(&want)),
                subs.values().any(|set| set.contains(&want)),
            )
        };
        if !own_row {
            self.resource_parents
                .lock()
                .await
                .remove(&(context, instance.clone(), uri.to_string()));
        }
        if any_row {
            return;
        }
        let sys = CallContext::system_for_context(context);
        match tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT, server.unsubscribe(uri, &sys)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::debug!(
                instance = %instance, uri = %uri, error = ?e,
                "unsubscribe during subscribe rollback failed (best-effort)",
            ),
            Err(_) => tracing::warn!(
                instance = %instance, uri = %uri,
                "unsubscribe during subscribe rollback did not finish in time; abandoning it",
            ),
        }
    }

    /// Tear down this context's subscription (idempotent); the upstream stream
    /// stops only when no other context watches the URI.
    pub async fn unsubscribe(
        &self,
        instance: &InstanceId,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<()> {
        let context = ctx.require_context()?;
        let server = self.resolve_instance(instance).await?;
        // The row goes whether or not the server can be told: a down server must not
        // keep the row and the parent block alive.
        let result = self
            .release_subscription(context, ctx, instance, uri, Some(&server))
            .await
            .unwrap_or(Ok(()));
        if let Err(e) = &result {
            tracing::warn!(
                context_id = ctx.inv.context_id.map(tracing::field::display),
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

    /// Return once every queued notification has been written or dropped.
    /// Hooks and writes run on the kernel's runtime thread, so a paused clock
    /// moves while they run; this waits for them as well as for the clock.
    #[cfg(test)]
    pub(crate) async fn settle_notifications(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut idle = 0;
        // Idle twice in a row: the pump may hold a queued event between two
        // emissions.
        while idle < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            let busy = self.emitting.load(std::sync::atomic::Ordering::SeqCst) > 0
                || !self.flush_timers.lock().await.is_empty();
            idle = if busy { 0 } else { idle + 1 };
            assert!(std::time::Instant::now() < deadline, "notification delivery never went idle");
            std::thread::yield_now();
        }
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
        gate: DeliveryGate,
    ) {
        #[cfg(test)]
        let _emitting = Emitting::enter(&self.emitting);
        let matching_hooks = {
            let hooks = self.hooks.read().await;
            hooks.on_notification.entries.iter()
                .filter(|entry| hook_matches(entry, &params, &ctx))
                .count()
        };
        let Some(dispatcher) = self.kj_dispatcher().await else {
            if matching_hooks == 0 {
                if self.delivery_open(gate, ctx.inv.context_id, &instance).await {
                    Self::insert_notification_block(&ctx, &instance, &docs, block);
                }
                return;
            }
            tracing::error!(
                context_id = ctx.inv.context_id.map(tracing::field::display),
                instance = %instance,
                matching_hooks,
                "notification hooks have no kernel runtime owner; suppressing emission",
            );
            return;
        };
        let kernel = dispatcher.kernel().clone();
        let broker = self.clone();
        let depth = current_hook_depth();
        let context_id = ctx.inv.context_id;
        let log_instance = instance.clone();
        let (settled, complete) = tokio::sync::oneshot::channel();
        let accepted = kernel.spawn_runtime_task(move |stop| async move {
            inherit_hook_depth(depth, broker.emit_notification_block_inner(
                &params, &ctx, &instance, &docs, block, gate, &stop,
            )).await;
            let _ = settled.send(());
        });
        if let Err(reason) = accepted {
            tracing::warn!(
                context_id = context_id.map(tracing::field::display),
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
        gate: DeliveryGate,
        cancel: &CancellationToken,
    ) {
        match self.evaluate_phase(
            McpHookPhase::OnNotification, params, ctx, PhasePayload::None, cancel,
        ).await {
            // A replaced result and a refusal both drop the notification.
            Ok(outcome) => {
                if !matches!(outcome.settle(McpHookPhase::OnNotification), Ok(None)) {
                    return;
                }
            }
            Err(McpError::Cancelled) => return,
            Err(error) => {
                tracing::warn!(
                    context_id = ctx.inv.context_id.map(tracing::field::display),
                    instance = %instance,
                    ?error,
                    "on_notification evaluation failed; emitting anyway",
                );
            }
        }
        // The hooks above awaited; the binding is read again right before the write.
        if !self.delivery_open(gate, ctx.inv.context_id, instance).await {
            return;
        }
        Self::insert_notification_block(ctx, instance, docs, block);
    }

    fn insert_notification_block(
        ctx: &CallContext,
        instance: &InstanceId,
        docs: &SharedBlockStore,
        block: NotificationBlock,
    ) {
        let Some(context) = ctx.inv.context_id else {
            tracing::error!(%instance, "a notification block was made for no context; dropped");
            return;
        };
        let result = match block {
            NotificationBlock::Notification { parent, payload, summary } => docs
                .insert_notification_block_as(
                    context,
                    parent.as_ref(),
                    &payload,
                    summary,
                    Some(kaijutsu_types::PrincipalId::system()),
                ),
            NotificationBlock::Resource { parent, payload, summary } => docs
                .insert_resource_block_as(
                    context,
                    Some(&parent),
                    &payload,
                    summary,
                    Some(kaijutsu_types::PrincipalId::system()),
                ),
        };
        if let Err(error) = result {
            tracing::warn!(
                context_id = ctx.inv.context_id.map(tracing::field::display),
                instance = %instance,
                ?error,
                "failed to emit notification block",
            );
        }
    }

    /// Emit one block per non-empty part of `delta` into bound contexts.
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
        // Candidates from the stored rows (a superset of the effective
        // permission); the lock is released before each effective check.
        let candidates: Vec<ContextId> = {
            let guard = self.bindings.read().await;
            guard
                .iter()
                .filter(|(_, b)| b.binding.is_allowed(instance))
                .map(|(id, _)| *id)
                .collect()
        };
        let mut contexts = Vec::with_capacity(candidates.len());
        for ctx in candidates {
            if self.may_deliver(&ctx, instance).await {
                contexts.push(ctx);
            }
        }
        if contexts.is_empty() {
            return;
        }
        let summary = payload.summary_line();
        let synth_params = build_notification_synth(instance, &payload);
        for ctx in contexts {
            self.emit_into_context(ctx, instance, &payload, &summary, &synth_params, &docs, DeliveryGate::Effective)
                .await;
        }
    }

    /// True once the context holds a model block (`true` without a block store).
    async fn model_has_run(&self, context_id: ContextId) -> bool {
        let Some(docs) = self.documents.read().await.clone() else { return true };
        docs.block_snapshots(context_id)
            .map(|blocks| blocks.iter().any(|b| b.role == kaijutsu_types::Role::Model))
            .unwrap_or(true)
    }

    /// Emit a notification block into one specific context regardless of binding membership.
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
        self.emit_into_context(context_id, instance, &payload, &summary, &synth_params, &docs, DeliveryGate::Never)
        .await;
    }

    /// Evaluate `OnNotification` hooks and emit the block (emits anyway on hook error).
    async fn emit_into_context(
        self: &Arc<Self>,
        ctx: ContextId,
        instance: &InstanceId,
        payload: &NotificationPayload,
        summary: &str,
        synth_params: &KernelCallParams,
        docs: &SharedBlockStore,
        gate: DeliveryGate,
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
            gate,
        ).await;
    }

    /// Schedule a coalesced-notification flush timer for `(instance, kind, uri)`.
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
            loop {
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
                if broker.retire_flush_timer(&instance_for_task, kind, uri_for_task.as_deref()).await {
                    return;
                }
            }
        });
        timers.insert(key, handle);
    }

    /// Schedule a coalesced `ResourceUpdated` re-read timer for `(instance, uri)`.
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
            loop {
                tokio::time::sleep(window).await;
                let _ = broker.coalescer.flush(
                    &instance_for_task,
                    NotifKind::ResourceUpdated,
                    Some(uri_for_task.as_str()),
                );
                handle_resource_flush(&broker, &instance_for_task, &uri_for_task).await;
                if broker.retire_flush_timer(&instance_for_task, NotifKind::ResourceUpdated, Some(&uri_for_task)).await {
                    return;
                }
            }
        });
        timers.insert(key, handle);
    }

    /// Remove a flush task's registration, unless events were folded while it
    /// was emitting; then the task goes round again. Holds the timer lock over
    /// both steps, so a producer either finds the task still running or
    /// schedules its own.
    async fn retire_flush_timer(&self, instance: &InstanceId, kind: NotifKind, uri: Option<&str>) -> bool {
        let mut timers = self.flush_timers.lock().await;
        if self.coalescer.has_pending(instance, kind, uri) {
            return false;
        }
        timers.remove(&(instance.clone(), kind, uri.map(str::to_string)));
        true
    }
}

/// Counts one emission in flight until dropped.
#[cfg(test)]
struct Emitting(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl Emitting {
    fn enter(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count.clone())
    }
}

#[cfg(test)]
impl Drop for Emitting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Debug)]
enum PhaseOutcome {
    Continue,
    ShortCircuit {
        hook_id: HookId,
        result: KernelToolResult,
    },
    Deny {
        hook_id: HookId,
        reason: String,
        ask: Option<AskRef>,
    },
    /// `Ask` hook could not reach a verdict (no reviewer / gate fault).
    GateUnavailable {
        hook_id: HookId,
        reason: String,
        ask: Option<AskRef>,
    },
    /// `Ask` hook recorded a durable ask and returned immediately without blocking.
    GatePending {
        hook_id: HookId,
        reason: String,
        ask: Option<AskRef>,
    },
}

impl PhaseOutcome {
    /// What the end of a `phase` means to the call it guards: `Ok(None)` lets
    /// it go on, `Ok(Some)` replaces its result, and `Err` refuses it. Every
    /// end but `Continue` is logged with the hook it is attributed to.
    fn settle(self, phase: McpHookPhase) -> McpResult<Option<KernelToolResult>> {
        match self {
            PhaseOutcome::Continue => Ok(None),
            PhaseOutcome::ShortCircuit { hook_id, result } => {
                tracing::info!(hook_id = %format!("hook:{hook_id}"), phase = ?phase, "hook.short_circuit");
                Ok(Some(result))
            }
            PhaseOutcome::Deny { hook_id, reason, ask } => {
                tracing::info!(hook_id = %format!("hook:{hook_id}"), phase = ?phase, reason = %reason, "hook.deny");
                Err(McpError::refused_gate(RefusalKind::Denied, &hook_id.0, ask, &reason))
            }
            PhaseOutcome::GateUnavailable { hook_id, reason, ask } => {
                tracing::info!(hook_id = %format!("hook:{hook_id}"), phase = ?phase, reason = %reason, "hook.gate_unavailable");
                Err(McpError::gate_unavailable(Some(hook_id), ask, reason))
            }
            PhaseOutcome::GatePending { hook_id, reason, ask } => {
                tracing::info!(hook_id = %format!("hook:{hook_id}"), phase = ?phase, reason = %reason, "hook.gate_pending");
                Err(McpError::gate_pending(Some(hook_id), ask, reason))
            }
        }
    }
}

impl ShellHookVerdict {
    /// The verdict for a caller that runs source itself. `judged` goes with
    /// `Proceed`.
    fn from_phase(
        phase: McpHookPhase,
        outcome: McpResult<PhaseOutcome>,
        check: crate::council::programs::RunCheck,
    ) -> Self {
        match outcome.and_then(|outcome| outcome.settle(phase)) {
            Ok(None) => ShellHookVerdict::Proceed(check),
            Ok(Some(result)) => ShellHookVerdict::ShortCircuit(result),
            Err(error) => ShellHookVerdict::Denied(error),
        }
    }
}

/// Own a result-review wait without yielding its command for re-execution.
#[async_trait::async_trait]
pub trait ResultReview: Send + Sync {
    /// Record captured execution using the ask transaction, without taking a database lock.
    fn record_ask(&self, conn: &rusqlite::Connection, request: &str) -> crate::kernel_db::KernelDbResult<()>;

    async fn wait_for_review(&self, ask: &kaijutsu_types::AskRef) -> McpResult<()>;
}

/// Per-phase payload (`PostCall` result or `OnError` failure).
#[derive(Default)]
enum PhasePayload<'a> {
    #[default]
    None,
    Result(&'a KernelToolResult, Option<&'a dyn ResultReview>),
    Error(&'a McpError, Option<&'a dyn ResultReview>),
}

/// Hook-visible JSON encoding of a `KernelToolResult` (`KJ_TOOL_RESULT`).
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

/// Hook-visible JSON encoding of an `McpError` (`KJ_TOOL_ERROR`). Keep in sync with `error.rs`.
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
            // Exhaustive over `RefusalKind` so new variants fail to compile here.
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
        McpError::Policy(p) => match p {
            PolicyError::Timeout { instance, timeout_ms } => (
                "Timeout",
                serde_json::json!({"instance": instance.as_str(), "timeout_ms": timeout_ms}),
            ),
            PolicyError::ConcurrencyCap { instance, max } => (
                "ConcurrencyCap",
                serde_json::json!({"instance": instance.as_str(), "max": max}),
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

/// Synthetic `KernelCallParams` (`__notification.<kind>`) for `OnNotification` matching.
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

/// Group `(InstanceId, tool_name)` pairs sorted by instance and tool name.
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

/// Pure predicate matching a hook entry against a call site (safe under read lock).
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
        && Some(*c) != ctx.inv.context_id
    {
        return false;
    }
    if let Some(p) = &entry.match_principal
        && *p != ctx.inv.actor_id
    {
        return false;
    }
    true
}

/// Per-instance notification pump dispatching into coalescer, tool diffs, and emission.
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
                // Default policy sets `max_in_window = 0`, so first event returns `StartWindow`.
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
                // Not coalesced: sender-rate-limited liveness signal.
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
                // `BrokerClientHandler::create_elicitation` already declined (no collector wired yet).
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

/// Re-read a resource URI once and fan out child `BlockKind::Resource` blocks (or warn `Log` blocks on failure).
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
    // Deliver only where the authority layer still allows the instance (a revocation
    // or ceiling cut leaves the stored rows). A context with no binding keeps its
    // subscription; a denied one is skipped and, if the person lifts the revocation,
    // receives the next update without subscribing again. Each delivery is checked
    // again at the write (`DeliveryGate::Resources`), after the upstream read and hooks.
    let mut allowed = Vec::with_capacity(targets.len());
    for target in targets {
        if broker.resource_access_open(&target.0, id).await {
            allowed.push(target);
        }
    }
    let targets = allowed;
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
                    DeliveryGate::Resources,
                ).await;
            }
        }
        Err(e) => {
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
                    DeliveryGate::Resources,
                ).await;
            }
        }
    }
}

/// Build a `ResourcePayload` from the first `KernelResourceContents` chunk.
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
        // Don't double-count when `content` mirrors `structured` (shell envelope).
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

/// Round `idx` down to a UTF-8 char boundary in `s` (`<= s.len()`).
fn char_boundary_floor(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Round `idx` up to a UTF-8 char boundary in `s` (`<= s.len()`).
fn char_boundary_ceil(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn elision_marker(n: usize, budget: usize) -> String {
    format!("\n[cut: {n} bytes, over the {budget}-byte result limit]\n")
}

/// Truncate a tool result to `budget` bytes, keeping 30% head / 70% tail on
/// UTF-8 boundaries with a `[cut: ...]` marker. JSON object bodies shrink their
/// longest string values in place to stay parseable; flat text drops `structured`.
pub(crate) fn truncate_result_to_budget(result: &mut KernelToolResult, budget: usize) {
    use super::types::ToolContent;

    // Keep lone JSON object bodies parseable by shrinking inner strings in place.
    if let [ToolContent::Json(v)] = result.content.as_mut_slice()
        && v.is_object()
        && shrink_json_to_budget(v, budget)
    {
        result.structured = Some(v.clone());
        return;
    }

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

    // Reserve marker length using `total` as an upper bound for `elided` digit count.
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

/// Elide the middle of `s` to fit `budget` bytes (30/70 split, char-boundary safe).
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

/// Shrink a JSON object by eliding its longest string fields until serialized length fits `budget`.
/// Returns `false` if even emptying all strings exceeds `budget`.
fn shrink_json_to_budget(value: &mut serde_json::Value, budget: usize) -> bool {
    loop {
        let len = value.to_string().len();
        if len <= budget {
            return true;
        }
        let over = len - budget;
        let Some(obj) = value.as_object_mut() else {
            return false;
        };
        let Some(key) = obj
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.len())))
            .filter(|(_, n)| *n > 0)
            .max_by_key(|(_, n)| *n)
            .map(|(k, _)| k)
        else {
            return false;
        };
        let current = obj[&key].as_str().unwrap_or_default().to_string();
        // Charge the serialized marker cost (JSON escaping turns `\n` into two bytes).
        let marker = elision_marker(current.len(), budget);
        let marker_cost = serde_json::Value::String(marker).to_string().len();
        let target = current.len().saturating_sub(over + marker_cost);
        let shrunk = if target == 0 {
            String::new()
        } else {
            elide_middle(&current, target)
        };
        if shrunk.len() >= current.len() {
            obj[&key] = serde_json::Value::String(String::new());
        } else {
            obj[&key] = serde_json::Value::String(shrunk);
        }
    }
}

#[cfg(test)]
mod tests {
    include!("broker/guarded_commit_tests.rs");
    include!("broker/guarded_operator_tests.rs");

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
            exec_source: Some("echo hi".into()), exec_stdin: None, planned: Vec::new(),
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
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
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
            check: Default::default(),
            shell_deadline: None,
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
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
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
            check: Default::default(),
            shell_deadline: None,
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
    /// Tools are interior-mutable via `set_tools()` so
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
        /// `list_tools` errors, as a server that is up but not answering does.
        fail_list: bool,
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
                fail_list: false,
            }
        }

        fn failing_list(mut self) -> Self {
            self.fail_list = true;
            self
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
            if self.fail_list {
                return Err(McpError::Protocol("tools/list failed".into()));
            }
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

    /// The RPC shell (the human shell box, `kaijutsu-mcp`'s `shell`) runs for
    /// a context holding either shell facade, while the model's roster still
    /// follows each facade alone: a coder with only `facade:shell` keeps its
    /// person's shell box and gets one shell tool. The facade chooses the
    /// shell: `shell_readonly` alone is read-only, `shell` is writable.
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
        // Cancelling the supplied token should abort the broker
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
        // Oversized results truncate in place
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
    use crate::DocKind;
    use kaijutsu_types::{BlockFilter, ContextId, PrincipalId};
    use tokio::time::sleep;

    /// Build a broker wired to a fresh in-memory block store + one bound
    /// context. Returns `(broker, store, context_id)`.
    async fn wired_broker() -> (Arc<Broker>, SharedBlockStore, ContextId) {
        let broker = Arc::new(Broker::new());
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocKind::File, Some("rust".into()))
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

    /// Register → ToolAdded block in bound context.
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

    /// Register_silently suppresses synthetic ToolAdded.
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

    /// Unregister emits ToolRemoved + future calls error.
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

    /// `unregister` explicitly calls `shutdown()` rather than relying on `Arc` drop.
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

    /// `unregister` must return promptly without waiting on an in-flight call.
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

    /// Log burst produces one Coalesced summary block.
    #[tokio::test(start_paused = true)]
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
                registration: Mutex::new(()),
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
                emitting: Default::default(),
                tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                uri_locks: std::sync::Mutex::new(HashMap::new()),
                resource_parents: Mutex::new(HashMap::new()),
                builtin_hooks: BuiltinHookRegistry::new(),
                fail_next_binding_read: Default::default(),
                before_binding_write: Default::default(),
                kernel: RwLock::new(None),
                kj_dispatcher: RwLock::new(None),
                enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
                db: RwLock::new(None),
                external_mcp_failures: RwLock::new(None),
                external_mcp_catalog: RwLock::new(Default::default()),
                sticky_write_hook: std::sync::Mutex::new(None),
            }
        });
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocKind::File, Some("rust".into()))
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

    /// ToolsChanged is diffed per-instance (one ToolAdded block per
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

    /// A restarted server whose tool list cannot be fetched has not dropped its
    /// tools: nothing is announced, and the next list is compared with the last
    /// one that was read.
    #[tokio::test]
    async fn a_restart_that_cannot_list_tools_announces_no_removal() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "svc").await;
        let first = Arc::new(MockServer::new("svc").with_tool("a").with_tool("b"));
        broker.register_silently(first, InstancePolicy::default()).await.unwrap();

        let id = InstanceId::new("svc");
        broker.unregister_for_restart(&id).await.unwrap();
        let second = Arc::new(MockServer::new("svc").failing_list());
        broker.register(second, InstancePolicy::default()).await.unwrap();

        let notifs = notifications_in(&store, ctx);
        assert!(notifs.is_empty(), "nothing is known to have changed: {notifs:?}");
        let kept: Vec<String> = broker.tool_snapshots.lock().await[&id].iter().map(|t| t.name.clone()).collect();
        assert_eq!(kept, ["a", "b"]);
    }

    /// `bind` and `unbind` write the whole binding back. A write that lands
    /// between their read and their write is kept.
    #[tokio::test]
    async fn bind_and_unbind_keep_a_concurrent_write() {
        for bind_it in [true, false] {
            let (broker, _kernel, kj) = wired_kaish_broker("raced-binding").await;
            broker.set_db(kj.kernel_db().clone()).await;
            let ctx = approval_call_context(&kj, "raced-binding").inv.context_id.unwrap();
            let binding = ContextToolBinding::with_instances(vec![InstanceId::new("kept"), InstanceId::new("target")]);
            broker.set_binding(ctx, binding.clone()).await.unwrap();

            let db = kj.kernel_db().clone();
            broker.before_next_binding_write(move || {
                let mut other = binding;
                other.allow(InstanceId::new("other"));
                db.lock().upsert_context_binding(ctx, &other).unwrap();
            });
            if bind_it {
                broker.bind(ctx, InstanceId::new("new")).await.unwrap();
            } else {
                broker.unbind(ctx, &InstanceId::new("target")).await.unwrap();
            }

            let stored = kj.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap();
            let names: Vec<&str> = stored.allowed_instances.iter().map(|i| i.as_str()).collect();
            let expected: &[&str] = if bind_it { &["kept", "target", "other", "new"] } else { &["kept", "other"] };
            assert_eq!(names, expected, "bind: {bind_it}");
        }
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

    #[tokio::test(start_paused = true)]
    /// ResourceUpdated without a live subscription emits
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

    /// The flush timer is aborted on unregister so no orphan
    /// Coalesced block fires after teardown.
    #[tokio::test(start_paused = true)]
    async fn flush_timer_aborts_on_unregister() {
        let broker = Arc::new({
            let (notif_tx, _) = broadcast::channel(NOTIF_CAPACITY);
            Broker {
                instances: RwLock::new(HashMap::new()),
                bindings: RwLock::new(HashMap::new()),
                policies: RwLock::new(HashMap::new()),
                semaphores: RwLock::new(HashMap::new()),
                registration: Mutex::new(()),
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
                emitting: Default::default(),
                tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                uri_locks: std::sync::Mutex::new(HashMap::new()),
                resource_parents: Mutex::new(HashMap::new()),
                builtin_hooks: BuiltinHookRegistry::new(),
                fail_next_binding_read: Default::default(),
                before_binding_write: Default::default(),
                kernel: RwLock::new(None),
                kj_dispatcher: RwLock::new(None),
                enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
                db: RwLock::new(None),
                external_mcp_failures: RwLock::new(None),
                external_mcp_catalog: RwLock::new(Default::default()),
                sticky_write_hook: std::sync::Mutex::new(None),
            }
        });
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocKind::File, Some("rust".into()))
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
    /// error to exercise the failure path.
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
        /// `subscribe` answers with an error while set.
        subscribe_refuses: std::sync::atomic::AtomicBool,
        /// `read_resource` waits on this before answering, when set.
        read_gate: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
        /// `unsubscribe` answers with an error while set.
        unsubscribe_fails: std::sync::atomic::AtomicBool,
        /// `unsubscribe` never answers while set.
        unsubscribe_hangs: std::sync::atomic::AtomicBool,
        /// Every `unsubscribe` call, counted before it hangs or fails.
        unsubscribe_attempts: std::sync::atomic::AtomicUsize,
        /// The next `subscribe` waits on this, then fails if the flag says so (one-shot).
        subscribe_gate: std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, bool)>>,
        /// Every `subscribe` call, counted on entry.
        subscribe_calls: std::sync::atomic::AtomicUsize,
        /// The next `unsubscribe` waits on this after it is counted (one-shot).
        unsubscribe_gate: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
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
                subscribe_refuses: std::sync::atomic::AtomicBool::new(false),
                read_gate: std::sync::Mutex::new(None),
                unsubscribe_fails: std::sync::atomic::AtomicBool::new(false),
                unsubscribe_hangs: std::sync::atomic::AtomicBool::new(false),
                unsubscribe_attempts: std::sync::atomic::AtomicUsize::new(0),
                subscribe_gate: std::sync::Mutex::new(None),
                subscribe_calls: std::sync::atomic::AtomicUsize::new(0),
                unsubscribe_gate: std::sync::Mutex::new(None),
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
            let gate = self.read_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if *self.read_fails.lock().unwrap() {
                return Err(McpError::Protocol("simulated re-read failure".to_string()));
            }
            match self.contents.lock().unwrap().get(uri).cloned() {
                Some(c) => Ok(KernelReadResource { contents: vec![c] }),
                None => Err(McpError::Protocol(format!("no such uri: {uri}"))),
            }
        }
        async fn subscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
            self.subscribe_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let gate = self.subscribe_gate.lock().unwrap().take();
            if let Some((gate, fails)) = gate {
                gate.notified().await;
                if fails {
                    return Err(McpError::Protocol("simulated gated refusal".to_string()));
                }
            }
            if self.subscribe_refuses.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(McpError::Protocol("simulated subscribe refusal".to_string()));
            }
            self.subscribed.lock().unwrap().insert(uri.to_string());
            Ok(())
        }
        async fn unsubscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
            use std::sync::atomic::Ordering::SeqCst;
            self.unsubscribe_attempts.fetch_add(1, SeqCst);
            let gate = self.unsubscribe_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.notified().await;
            }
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
        call_ctx.inv.context_id = Some(ctx);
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// A `subscribe` that outlives `unregister`'s removal fails and rolls itself back, and
    /// `unregister` stays inside one window while an unsubscribe hangs.
    #[tokio::test(start_paused = true)]
    async fn unregister_bounds_to_one_window_and_a_racing_subscribe_rolls_itself_back() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res")
                .with_text_resource("file:///a", "A")
                .with_text_resource("file:///b", "B"),
        );
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);
        let id = InstanceId::new("res");
        broker.subscribe(&id, "file:///a", &call_ctx).await.unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.read_gate.lock().unwrap() = Some(gate.clone());
        let racing = {
            let (broker, id, call_ctx) = (broker.clone(), id.clone(), call_ctx.clone());
            tokio::spawn(async move { broker.subscribe(&id, "file:///b", &call_ctx).await })
        };
        while server.read_count() < 2 {
            tokio::task::yield_now().await;
        }
        server.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);

        let start = tokio::time::Instant::now();
        let unregister = {
            let (broker, id) = (broker.clone(), id.clone());
            tokio::spawn(async move { broker.unregister(&id).await })
        };
        sleep(Duration::from_secs(1)).await;
        gate.notify_one();
        assert!(racing.await.unwrap().is_err(), "the instance was gone before the row");
        unregister.await.unwrap().unwrap();

        assert_eq!(
            server.unsubscribe_attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the sweep reached a; the racing subscribe undid its own stream",
        );
        assert!(broker.subscriptions.lock().await.is_empty());
        assert!(
            start.elapsed() < SUBSCRIPTION_TEARDOWN_TIMEOUT + SUBSCRIPTION_TEARDOWN_TIMEOUT / 2 + Duration::from_secs(1),
            "took {:?}",
            start.elapsed(),
        );
    }

    /// Idle URIs leave nothing in the lock map, even when a waiter is cancelled.
    #[tokio::test]
    async fn the_uri_lock_map_does_not_keep_idle_entries() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(
            ResourceMock::new("res")
                .with_text_resource("file:///a", "A")
                .with_text_resource("file:///b", "B"),
        );
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        for uri in ["file:///a", "file:///b"] {
            broker.subscribe(&id, uri, &call_for(ctx)).await.unwrap();
        }
        broker.unsubscribe(&id, "file:///a", &call_for(ctx)).await.unwrap();
        broker.clear_binding(&ctx).await.unwrap();
        assert!(broker.uri_locks.lock().unwrap().is_empty());

        let held = broker.lock_uri(&id, "file:///a").await;
        let waiter = {
            let (broker, id) = (broker.clone(), id.clone());
            tokio::spawn(async move { drop(broker.lock_uri(&id, "file:///a").await) })
        };
        settle().await;
        waiter.abort();
        let _ = waiter.await;
        drop(held);
        assert!(broker.uri_locks.lock().unwrap().is_empty(), "a cancelled waiter must not pin the entry");
    }

    /// Unbinding a context whose servers never answer `unsubscribe` waits once.
    #[tokio::test(start_paused = true)]
    async fn clear_binding_bounds_the_wait_on_unresponsive_unsubscribes() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let mut mock = ResourceMock::new("res");
        for n in 0..4 {
            mock = mock.with_text_resource(&format!("file:///{n}"), "x");
        }
        let server = Arc::new(mock);
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);
        let id = InstanceId::new("res");
        for n in 0..4 {
            broker.subscribe(&id, &format!("file:///{n}"), &call_ctx).await.unwrap();
        }

        server.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT + Duration::from_secs(1), broker.clear_binding(&ctx))
            .await
            .expect("clear_binding must bound the wait on unsubscribes")
            .unwrap();
        assert_eq!(server.unsubscribe_attempts.load(std::sync::atomic::Ordering::SeqCst), 4, "every uri is unsubscribed");
    }

    /// Narrowing a binding away from a server that never answers `unsubscribe` waits once.
    #[tokio::test(start_paused = true)]
    async fn unbind_bounds_the_wait_on_unresponsive_unsubscribes() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let mut mock = ResourceMock::new("res");
        for n in 0..4 {
            mock = mock.with_text_resource(&format!("file:///{n}"), "x");
        }
        let server = Arc::new(mock);
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);
        let id = InstanceId::new("res");
        for n in 0..4 {
            broker.subscribe(&id, &format!("file:///{n}"), &call_ctx).await.unwrap();
        }

        server.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(SUBSCRIPTION_TEARDOWN_TIMEOUT + Duration::from_secs(1), broker.unbind(ctx, &id))
            .await
            .expect("unbind must bound the wait on unsubscribes")
            .unwrap();
        assert_eq!(server.unsubscribe_attempts.load(std::sync::atomic::Ordering::SeqCst), 4, "every uri is unsubscribed");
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

    /// Read_resource emits a root BlockKind::Resource block.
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// ResourceUpdated produces a child block under the root.
    #[tokio::test(start_paused = true)]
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
        call_ctx.inv.context_id = Some(ctx);
        broker
            .read_resource(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .unwrap();

        // Fire a single ResourceUpdated; default policy opens a window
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

    /// A burst collapses to exactly one child block per window.
    #[tokio::test(start_paused = true)]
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// Per-URI windows track independently — two URIs produce two children.
    #[tokio::test(start_paused = true)]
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// `clear_binding` deletes the durable row so `binding()` does not re-hydrate it.
    /// Note: the context must be registered in `kernel_db` to satisfy the FK.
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

    /// Clear_binding unsubscribes every live URI cleanly.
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// A server that refuses the subscribe leaves no root block or parent row.
    #[tokio::test]
    async fn a_refused_subscribe_leaves_nothing_behind() {
        let (broker, store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        server.subscribe_refuses.store(true, std::sync::atomic::Ordering::SeqCst);
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);

        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .expect_err("the server refused");

        assert!(resource_blocks_in(&store, ctx).is_empty(), "no root block");
        assert!(broker.resource_parents.lock().await.is_empty(), "no parent row");
        assert!(broker.subscriptions.lock().await.is_empty(), "no subscription row");
    }

    /// A subscribe whose first read fails does not leave the server streaming for nobody.
    #[tokio::test]
    async fn a_subscribe_whose_read_fails_is_rolled_back_upstream() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        server.make_read_fail(true);
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);

        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .expect_err("the read failed");

        assert!(!server.was_subscribed("file:///a"), "the upstream subscription is undone");
        assert!(broker.subscriptions.lock().await.is_empty());
    }

    /// A subscribe still reading its first block counts as a watcher: another
    /// context's unsubscribe must not stop the shared stream under it.
    #[tokio::test]
    async fn an_in_flight_subscribe_keeps_the_stream_alive() {
        let (broker, store, ctx_a) = wired_broker().await;
        let ctx_c = ContextId::new();
        store.create_document(ctx_c, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx_a, "res").await;
        bind(&broker, ctx_c, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        let mut call_a = CallContext::test();
        call_a.inv.context_id = Some(ctx_a);
        let mut call_c = CallContext::test();
        call_c.inv.context_id = Some(ctx_c);
        broker.subscribe(&id, "file:///a", &call_a).await.unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.read_gate.lock().unwrap() = Some(gate.clone());
        let racing = {
            let (broker, id, call_c) = (broker.clone(), id.clone(), call_c.clone());
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call_c).await })
        };
        while server.read_count() < 2 {
            tokio::task::yield_now().await;
        }

        // The URI lock queues a's unsubscribe behind c's subscribe.
        let unsub = {
            let (broker, id, call_a) = (broker.clone(), id.clone(), call_a.clone());
            tokio::spawn(async move { broker.unsubscribe(&id, "file:///a", &call_a).await })
        };
        settle().await;
        assert!(!unsub.is_finished(), "a waits for c's subscribe");
        assert!(server.was_subscribed("file:///a"));

        gate.notify_one();
        racing.await.unwrap().unwrap();
        unsub.await.unwrap().unwrap();
        assert!(server.was_subscribed("file:///a"), "c's subscribe completed with a live stream");
    }

    /// A subscribe cancelled mid-read stops counting as a watcher: the last
    /// real watcher's unsubscribe still stops the stream.
    #[tokio::test]
    async fn a_cancelled_subscribe_does_not_keep_the_stream_alive() {
        let (broker, store, ctx_a) = wired_broker().await;
        let ctx_c = ContextId::new();
        store.create_document(ctx_c, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx_a, "res").await;
        bind(&broker, ctx_c, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        let mut call_a = CallContext::test();
        call_a.inv.context_id = Some(ctx_a);
        let mut call_c = CallContext::test();
        call_c.inv.context_id = Some(ctx_c);
        broker.subscribe(&id, "file:///a", &call_a).await.unwrap();

        *server.read_gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        let racing = {
            let (broker, id, call_c) = (broker.clone(), id.clone(), call_c.clone());
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call_c).await })
        };
        while server.read_count() < 2 {
            tokio::task::yield_now().await;
        }
        racing.abort();
        let _ = racing.await;

        broker.unsubscribe(&id, "file:///a", &call_a).await.unwrap();
        assert!(!server.was_subscribed("file:///a"), "no watcher is left, so the stream stops");
    }

    /// Let spawned tasks run to their next await without a clock.
    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    fn call_for(ctx: ContextId) -> CallContext {
        let mut c = CallContext::test();
        c.inv.context_id = Some(ctx);
        c
    }

    /// A rollback that deferred to a sibling's subscribe must not strand the stream when
    /// that subscribe then fails.
    #[tokio::test]
    async fn a_rollback_beside_a_failing_sibling_still_stops_the_stream() {
        let (broker, store, ctx_a) = wired_broker().await;
        let ctx_b = ContextId::new();
        store.create_document(ctx_b, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx_a, "res").await;
        bind(&broker, ctx_b, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.subscribe_gate.lock().unwrap() = Some((gate.clone(), true));
        let b = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx_b));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.subscribe_calls.load(std::sync::atomic::Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
        server.make_read_fail(true);
        let a = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx_a));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        settle().await;
        gate.notify_one();
        b.await.unwrap().expect_err("b's subscribe was refused");
        a.await.unwrap().expect_err("a's read failed");

        assert!(!server.was_subscribed("file:///a"), "nobody watches; the stream must stop");
        assert!(broker.subscriptions.lock().await.is_empty());
    }

    /// `clear_binding` must not stop a stream a concurrent subscribe from another context joined.
    #[tokio::test]
    async fn clear_binding_leaves_a_stream_an_in_flight_subscribe_joined() {
        let (broker, store, ctx_a) = wired_broker().await;
        let ctx_c = ContextId::new();
        store.create_document(ctx_c, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx_a, "res").await;
        bind(&broker, ctx_c, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        broker.subscribe(&id, "file:///a", &call_for(ctx_a)).await.unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.read_gate.lock().unwrap() = Some(gate.clone());
        let c = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx_c));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.read_count() < 2 {
            tokio::task::yield_now().await;
        }
        let clear = {
            let (broker, ctx_a) = (broker.clone(), ctx_a);
            tokio::spawn(async move { broker.clear_binding(&ctx_a).await })
        };
        settle().await;
        gate.notify_one();
        c.await.unwrap().unwrap();
        clear.await.unwrap().unwrap();

        assert!(server.was_subscribed("file:///a"), "c ended subscribed, so the stream is live");
        assert!(broker.subscriptions.lock().await.get(&ctx_c).is_some());
    }

    /// An unsubscribe whose check passed must not stop a stream a subscribe joins before
    /// the upstream call lands.
    #[tokio::test]
    async fn an_unsubscribe_does_not_stop_a_stream_a_subscribe_joins() {
        let (broker, store, ctx_a) = wired_broker().await;
        let ctx_c = ContextId::new();
        store.create_document(ctx_c, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx_a, "res").await;
        bind(&broker, ctx_c, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        broker.subscribe(&id, "file:///a", &call_for(ctx_a)).await.unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.unsubscribe_gate.lock().unwrap() = Some(gate.clone());
        let a = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx_a));
            tokio::spawn(async move { broker.unsubscribe(&id, "file:///a", &call).await })
        };
        while server.unsubscribe_attempts.load(std::sync::atomic::Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
        let c = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx_c));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        settle().await;
        gate.notify_one();
        a.await.unwrap().unwrap();
        c.await.unwrap().unwrap();

        assert!(server.was_subscribed("file:///a"), "c's subscribe came last; its stream is live");
    }

    /// A subscribe that lands after `unregister` removed the instance leaves no row behind,
    /// and the id is usable again once re-registered.
    #[tokio::test]
    async fn a_subscribe_racing_unregister_leaves_no_row() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.read_gate.lock().unwrap() = Some(gate.clone());
        let racing = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.read_count() < 1 {
            tokio::task::yield_now().await;
        }
        broker.unregister(&id).await.unwrap();
        gate.notify_one();
        let raced = racing.await.unwrap();

        assert!(raced.is_err(), "the instance was gone before the row; got {raced:?}");
        assert!(
            broker.subscriptions.lock().await.values().all(|set| set.is_empty()),
            "no row for the removed instance",
        );

        let again = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(again.clone(), InstancePolicy::default()).await.unwrap();
        broker.subscribe(&id, "file:///a", &call_for(ctx)).await.unwrap();
        assert!(again.was_subscribed("file:///a"));
        broker.unsubscribe(&id, "file:///a", &call_for(ctx)).await.unwrap();
        assert!(!again.was_subscribed("file:///a"), "no phantom watcher keeps the stream");
    }

    /// Dropping several hung instances from a binding costs one window, not one each.
    #[tokio::test(start_paused = true)]
    async fn set_binding_bounds_all_departed_instances_to_one_window() {
        let (broker, _store, ctx) = wired_broker().await;
        let names = ["r1", "r2", "r3"];
        let binding = ContextToolBinding::with_instances(names.iter().map(|n| InstanceId::new(*n)).collect());
        broker.set_binding(ctx, binding).await.unwrap();
        let mut servers = Vec::new();
        for n in names {
            let s = Arc::new(ResourceMock::new(n).with_text_resource("file:///a", "A"));
            broker.register(s.clone(), InstancePolicy::default()).await.unwrap();
            broker.subscribe(&InstanceId::new(n), "file:///a", &call_for(ctx)).await.unwrap();
            s.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);
            servers.push(s);
        }

        let start = tokio::time::Instant::now();
        broker.set_binding(ctx, ContextToolBinding::new()).await.unwrap();

        assert!(
            start.elapsed() < SUBSCRIPTION_TEARDOWN_TIMEOUT + Duration::from_secs(1),
            "three hung instances share one window; took {:?}",
            start.elapsed(),
        );
        for s in &servers {
            assert_eq!(s.unsubscribe_attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    /// A subscribe dropped between the upstream call and its row leaves no stream behind.
    #[tokio::test]
    async fn a_cancelled_subscribe_stops_the_stream_it_started() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");

        *server.read_gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        let racing = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.read_count() < 1 {
            tokio::task::yield_now().await;
        }
        assert!(server.was_subscribed("file:///a"));
        racing.abort();
        let _ = racing.await;
        settle().await;

        assert!(!server.was_subscribed("file:///a"), "no watcher exists, so the stream stops");
    }

    /// A subscribe whose root block cannot be written has no parent for updates to
    /// thread under; it fails and stops the stream rather than recording a dead row.
    #[tokio::test]
    async fn a_subscribe_whose_block_insert_fails_is_rolled_back() {
        let (broker, _store, _ctx) = wired_broker().await;
        let orphan = ContextId::new(); // no document: the block insert errors
        bind(&broker, orphan, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(orphan);

        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .expect_err("no parent block exists");

        assert!(!server.was_subscribed("file:///a"), "the upstream subscription is undone");
        assert!(broker.subscriptions.lock().await.is_empty(), "no subscription row");
    }

    /// One context's unsubscribe must not stop a sibling's stream for the same URI.
    #[tokio::test]
    async fn unsubscribe_keeps_the_upstream_stream_while_a_sibling_watches() {
        let (broker, store, ctx_a) = wired_broker().await;
        let ctx_b = ContextId::new();
        store.create_document(ctx_b, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx_a, "res").await;
        bind(&broker, ctx_b, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        let mut call_a = CallContext::test();
        call_a.inv.context_id = Some(ctx_a);
        let mut call_b = CallContext::test();
        call_b.inv.context_id = Some(ctx_b);
        broker.subscribe(&id, "file:///a", &call_a).await.unwrap();
        broker.subscribe(&id, "file:///a", &call_b).await.unwrap();

        broker.unsubscribe(&id, "file:///a", &call_a).await.unwrap();
        assert!(server.was_subscribed("file:///a"), "context b still watches");
        assert!(server.unsubscribed_uris().is_empty());

        broker.unsubscribe(&id, "file:///a", &call_b).await.unwrap();
        assert!(!server.was_subscribed("file:///a"), "the last watcher stops the stream");
    }

    /// A failed durable delete leaves the binding and its subscriptions live.
    #[tokio::test]
    async fn a_failed_binding_delete_leaves_subscriptions_live() {
        let (broker, _store, _unused) = wired_broker().await;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        broker.set_db(d.kernel_db().clone()).await;
        let ctx = crate::kj::test_helpers::register_context(
            &d,
            Some("poisoned-binding"),
            None,
            PrincipalId::system(),
        );
        let store = broker.documents.read().await.clone().unwrap();
        store.create_document(ctx, DocKind::File, Some("rust".into())).unwrap();
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);
        broker.subscribe(&id, "file:///a", &call_ctx).await.unwrap();

        d.kernel_db().lock().fail_context_binding_deletes_for_test().unwrap();
        let err = broker.clear_binding(&ctx).await.expect_err("the durable delete fails");
        assert!(matches!(err, McpError::BindingNotPersisted { .. }), "{err:?}");

        assert!(server.was_subscribed("file:///a"), "no upstream unsubscribe");
        assert!(broker.subscriptions.lock().await.contains_key(&ctx));
        assert!(!broker.resource_parents.lock().await.is_empty());
        assert!(broker.bindings.read().await.contains_key(&ctx), "cached binding stays");
    }

    /// The insert check refuses only a revocation during the subscribe: a context may
    /// subscribe to an instance it is not bound to, as before (whether it should is a
    /// capability question of its own).
    #[tokio::test]
    async fn a_subscribe_to_an_unbound_instance_is_not_refused_as_revoked() {
        let (broker, _store, ctx) = wired_broker().await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut call_ctx = CallContext::test();
        call_ctx.inv.context_id = Some(ctx);
        broker
            .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
            .await
            .expect("no binding changed during the subscribe");
        assert!(server.was_subscribed("file:///a"));
    }

    /// A subscribe whose row would land after `clear_binding` swept must fail and leave nothing.
    #[tokio::test]
    async fn a_subscribe_in_flight_during_clear_binding_leaves_nothing_behind() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.read_gate.lock().unwrap() = Some(gate.clone());
        let racing = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.read_count() < 1 {
            tokio::task::yield_now().await;
        }
        broker.clear_binding(&ctx).await.unwrap();
        gate.notify_one();
        let raced = racing.await.unwrap();

        assert!(raced.is_err(), "the binding was revoked before the row; got {raced:?}");
        assert!(broker.subscriptions.lock().await.is_empty(), "no row for the revoked context");
        assert!(broker.resource_parents.lock().await.is_empty(), "no parent for the revoked context");
        assert!(!server.was_subscribed("file:///a"), "nobody watches; the stream must stop");
    }

    /// Same, for a `set_binding` that narrows the instance away.
    #[tokio::test]
    async fn a_subscribe_in_flight_during_a_narrowing_leaves_nothing_behind() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");

        let gate = Arc::new(tokio::sync::Notify::new());
        *server.read_gate.lock().unwrap() = Some(gate.clone());
        let racing = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.read_count() < 1 {
            tokio::task::yield_now().await;
        }
        broker.set_binding(ctx, ContextToolBinding::new()).await.unwrap();
        gate.notify_one();
        let raced = racing.await.unwrap();

        assert!(raced.is_err(), "the binding was narrowed before the row; got {raced:?}");
        assert!(broker.subscriptions.lock().await.is_empty(), "no row for the narrowed context");
        assert!(broker.resource_parents.lock().await.is_empty(), "no parent for the narrowed context");
        assert!(!server.was_subscribed("file:///a"), "nobody watches; the stream must stop");
    }

    /// A subscribe cancelled after its read succeeded leaves no parent entry behind.
    #[tokio::test]
    async fn a_cancelled_subscribe_after_its_read_leaves_no_parent() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");

        // Holding `subscriptions` parks the subscribe between its read and its row.
        let held = broker.subscriptions.lock().await;
        let racing = {
            let (broker, id, call) = (broker.clone(), id.clone(), call_for(ctx));
            tokio::spawn(async move { broker.subscribe(&id, "file:///a", &call).await })
        };
        while server.read_count() < 1 {
            tokio::task::yield_now().await;
        }
        settle().await;
        assert!(!broker.resource_parents.lock().await.is_empty(), "the read seeded a parent");
        racing.abort();
        let _ = racing.await;
        drop(held);
        settle().await;

        assert!(!server.was_subscribed("file:///a"), "the stream stops");
        assert!(broker.resource_parents.lock().await.is_empty(), "the compensation drops the parent");
    }

    /// An abandoned teardown must not remove a row a later subscribe re-created.
    #[tokio::test(start_paused = true)]
    async fn an_abandoned_release_leaves_a_row_a_later_subscribe_made() {
        let (broker, _store, ctx) = wired_broker().await;
        let (fine_id, hung_id) = (InstanceId::new("fine"), InstanceId::new("hung"));
        broker
            .set_binding(ctx, ContextToolBinding::with_instances(vec![fine_id.clone(), hung_id.clone()]))
            .await
            .unwrap();
        let fine = Arc::new(ResourceMock::new("fine").with_text_resource("file:///a", "A"));
        let hung = Arc::new(ResourceMock::new("hung").with_text_resource("file:///b", "B"));
        broker.register(fine.clone(), InstancePolicy::default()).await.unwrap();
        broker.register(hung.clone(), InstancePolicy::default()).await.unwrap();
        broker.subscribe(&fine_id, "file:///a", &call_for(ctx)).await.unwrap();
        broker.subscribe(&hung_id, "file:///b", &call_for(ctx)).await.unwrap();
        hung.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);

        let items = vec![
            (ctx, fine_id.clone(), "file:///a".to_string()),
            (ctx, hung_id.clone(), "file:///b".to_string()),
        ];
        let window = Duration::from_secs(2);
        let release = {
            let broker = broker.clone();
            tokio::spawn(async move { broker.release_bounded(items, None, "test", window).await })
        };
        settle().await;
        assert!(!fine.was_subscribed("file:///a"), "the first release finished");
        broker.subscribe(&fine_id, "file:///a", &call_for(ctx)).await.unwrap();
        release.await.unwrap();

        assert!(fine.was_subscribed("file:///a"), "the re-subscribed stream is live");
        assert!(
            broker.subscriptions.lock().await.get(&ctx).is_some_and(|s| s.contains(&(fine_id, "file:///a".to_string()))),
            "the re-created row survives the abandonment",
        );
    }

    /// A hung `unsubscribe` is bounded on its own: the caller gets an error, the row is gone.
    #[tokio::test(start_paused = true)]
    async fn a_hung_unsubscribe_call_times_out_and_still_drops_the_row() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        broker.subscribe(&id, "file:///a", &call_for(ctx)).await.unwrap();
        server.unsubscribe_hangs.store(true, std::sync::atomic::Ordering::SeqCst);

        let res = tokio::time::timeout(
            SUBSCRIPTION_TEARDOWN_TIMEOUT + Duration::from_secs(1),
            broker.unsubscribe(&id, "file:///a", &call_for(ctx)),
        )
        .await
        .expect("the server call must be bounded on its own");

        assert!(res.is_err(), "the timeout is reported");
        assert!(broker.subscriptions.lock().await.is_empty());
        assert!(broker.resource_parents.lock().await.is_empty());
        assert!(broker.uri_locks.lock().unwrap().is_empty());
    }

    /// A short window returns on time; the background release finishes after it.
    #[tokio::test(start_paused = true)]
    async fn a_release_past_its_window_finishes_in_the_background() {
        let (broker, _store, ctx) = wired_broker().await;
        bind(&broker, ctx, "res").await;
        let server = Arc::new(ResourceMock::new("res").with_text_resource("file:///a", "A"));
        broker.register(server.clone(), InstancePolicy::default()).await.unwrap();
        let id = InstanceId::new("res");
        broker.subscribe(&id, "file:///a", &call_for(ctx)).await.unwrap();

        // The lock is busy, so the release queues behind it past the window.
        let held = broker.lock_uri(&id, "file:///a").await;
        let start = tokio::time::Instant::now();
        broker
            .release_bounded(
                vec![(ctx, id.clone(), "file:///a".to_string())],
                None,
                "test",
                Duration::from_secs(1),
            )
            .await;
        assert!(start.elapsed() < Duration::from_secs(2), "returned within the window");
        assert!(broker.subscriptions.lock().await.contains_key(&ctx), "the row waits for the lock");

        drop(held);
        settle().await;
        assert!(broker.subscriptions.lock().await.is_empty(), "the background release dropped the row");
        assert!(broker.resource_parents.lock().await.is_empty());
        assert!(!server.was_subscribed("file:///a"));
    }

    /// `unbind` sweeps `subscriptions` and `resource_parents` for this context.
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// Narrowing one context must leave sibling contexts' upstream subscriptions intact.
    #[tokio::test]
    async fn narrowing_one_context_leaves_a_sibling_context_subscribed() {
        let (broker, store, ctx) = wired_broker().await;
        let sibling = ContextId::new();
        store
            .create_document(sibling, DocKind::File, Some("rust".into()))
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
            call_ctx.inv.context_id = Some(target);
            broker
                .subscribe(&InstanceId::new("res"), "file:///a", &call_ctx)
                .await
                .unwrap();
        }

        broker.unbind(ctx, &InstanceId::new("res")).await.unwrap();

        // `unsubscribe` is per (instance, uri), so sibling keeps it alive upstream.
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

    /// Unregister tears down subscriptions even if clear_binding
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// A failing re-read emits a Log notification under
    /// the parent Resource block, not a fake Resource block.
    #[tokio::test(start_paused = true)]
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
        call_ctx.inv.context_id = Some(ctx);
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// Calling `subscribe` without prior `read_resource` auto-reads to seed the parent block.
    #[tokio::test(start_paused = true)]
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
        call_ctx.inv.context_id = Some(ctx);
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

    /// Multiple subscribed contexts share one re-read on flush.
    #[tokio::test(start_paused = true)]
    async fn flush_reads_once_for_all_subscribers() {
        let broker = Arc::new(Broker::new());
        let store = shared_block_store(PrincipalId::system());
        let ctx_a = ContextId::new();
        let ctx_b = ContextId::new();
        store
            .create_document(ctx_a, DocKind::File, Some("rust".into()))
            .unwrap();
        store
            .create_document(ctx_b, DocKind::File, Some("rust".into()))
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
            call_ctx.inv.context_id = Some(ctx);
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

    /// Locks the "PostCall fires after success" half of the evaluation law. Uses an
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

    /// Evaluation law: OnError ShortCircuit converts an error into a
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

    /// `match_instance` and `match_tool` use `kaish_glob::glob_match`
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

    /// `match_context` / `match_principal` use equality, not globs.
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
        matching.inv.context_id = Some(target_ctx);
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
        on_behalf_of_performer.inv.principal_id = kaijutsu_types::PrincipalId::new();
        on_behalf_of_performer.inv.actor_id = performer;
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
        requested_by_hooked_principal.inv.principal_id = performer;
        requested_by_hooked_principal.inv.actor_id = kaijutsu_types::PrincipalId::new();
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

    /// Evaluation law: priority ascending, insertion-order tiebreak.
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

    /// `HookAction::Log` emits a `tracing::event!` and does NOT write a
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

    /// `ShortCircuit` emits a `hook.short_circuit` tracing event with
    /// `hook_id = "hook:<id>"`.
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

    /// Each way a phase can end, with the refusal it becomes and the line it
    /// logs.
    #[tokio::test]
    async fn each_phase_outcome_settles_to_one_result_and_attribution() {
        use tracing_subscriber::layer::SubscriberExt;

        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let subscriber = tracing_subscriber::registry().with(LogCaptureLayer(events.clone()));
        let _sub_guard = tracing::subscriber::set_default(subscriber);
        let phase = McpHookPhase::PostCall;
        let ask = || Some(crate::kj::gate::ask_ref(
            "01a03e66-fa87-7680-a578-305f15202d4e".to_string(),
            approval_ledger::types::ApprovalStatus::Pending,
        ));

        assert!(PhaseOutcome::Continue.settle(phase).unwrap().is_none());
        assert!(events.lock().unwrap().is_empty(), "Continue is not attributed");

        let replaced = PhaseOutcome::ShortCircuit { hook_id: hook_id("h"), result: KernelToolResult::text("x") }
            .settle(phase)
            .unwrap();
        assert!(replaced.is_some());

        for (outcome, kind, event) in [
            (PhaseOutcome::Deny { hook_id: hook_id("h"), reason: "why".into(), ask: ask() },
                RefusalKind::Denied, "hook.deny"),
            (PhaseOutcome::GateUnavailable { hook_id: hook_id("h"), reason: "why".into(), ask: ask() },
                RefusalKind::GateUnavailable, "hook.gate_unavailable"),
            (PhaseOutcome::GatePending { hook_id: hook_id("h"), reason: "why".into(), ask: ask() },
                RefusalKind::Pending, "hook.gate_pending"),
        ] {
            events.lock().unwrap().clear();
            let error = outcome.settle(phase).unwrap_err();
            assert!(error.is_refusal_from(kind, "h"), "{event}: {error:?}");
            let refusal = error.as_refusal().unwrap();
            assert_eq!(refusal.ask, ask(), "{event}");
            assert!(refusal.reason.ends_with(": why"), "{event}: {}", refusal.reason);
            let recorded = events.lock().unwrap().join("\n");
            assert!(
                recorded.contains(event) && recorded.contains("hook:h") && recorded.contains("PostCall"),
                "{event}: {recorded}",
            );
        }
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    /// An instance with no policy is one being unregistered. The call is
    /// refused: there are no limits to run it under.
    #[tokio::test]
    async fn a_call_with_no_policy_for_its_instance_is_refused() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("s").with_tool("t"));
        broker.register_silently(server, InstancePolicy::default()).await.unwrap();
        broker.policies.write().await.remove(&InstanceId::new("s"));
        let outcome = broker.call_tool(params("s", "t"), &CallContext::test(), CancellationToken::new()).await;
        assert!(matches!(outcome, Err(McpError::InstanceNotFound(_))), "{outcome:?}");
    }

    /// An unregister that lands in the middle of a registration of the same id
    /// takes all of it or none: no instance is left without its limits.
    #[tokio::test]
    async fn an_unregister_overlapping_a_register_leaves_no_instance_without_a_policy() {
        let broker = Arc::new(Broker::new());
        let id = InstanceId::new("s");
        let register = |broker: Arc<Broker>| async move {
            let server = Arc::new(MockServer::new("s").with_tool("t"));
            broker.register_silently(server, InstancePolicy::default()).await
        };
        register(broker.clone()).await.unwrap();
        broker.policies.write().await.remove(&id);

        // Hold the registration between its policy and its instance.
        let held = broker.semaphores.read().await;
        let registering = tokio::spawn(register(broker.clone()));
        while broker.policy_of(&id).await.is_none() {
            tokio::task::yield_now().await;
        }
        let unregistering = tokio::spawn({
            let (broker, id) = (broker.clone(), id.clone());
            async move { broker.unregister(&id).await }
        });
        // On this single-threaded runtime one yield runs it until it blocks.
        tokio::task::yield_now().await;
        drop(held);
        registering.await.unwrap().unwrap();
        unregistering.await.unwrap().unwrap();

        assert_eq!(
            broker.list_instances().await.contains(&id),
            broker.policy_of(&id).await.is_some(),
            "an instance and its policy stand or fall together",
        );
        register(broker.clone()).await.unwrap();
        broker.call_tool(params("s", "t"), &CallContext::test(), CancellationToken::new()).await.unwrap();
    }

    /// A `PreCall` short circuit is still a result `PostCall` can refuse.
    #[tokio::test]
    async fn post_call_can_refuse_a_pre_call_short_circuit() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(MockServer::new("s").with_tool("t"));
        broker.register_silently(server, InstancePolicy::default()).await.unwrap();
        let entry = |id: &str, action| HookEntry {
            id: hook_id(id),
            match_instance: None,
            match_tool: None,
            match_context: None,
            match_principal: None,
            action,
            priority: 0,
            kaish_script_id: None,
        };
        {
            let mut hooks = broker.hooks().write().await;
            hooks.pre_call.entries.push(entry("replace", HookAction::ShortCircuit(KernelToolResult::text("sc"))));
            hooks.post_call.entries.push(entry("refuse", HookAction::Deny("no".into())));
        }
        let error = broker
            .call_tool(params("s", "t"), &CallContext::test(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.is_refusal_from(RefusalKind::Denied, "refuse"), "{error:?}");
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
                registration: Mutex::new(()),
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
                emitting: Default::default(),
                tool_snapshots: Mutex::new(HashMap::new()),
            parked_snapshots: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                uri_locks: std::sync::Mutex::new(HashMap::new()),
                resource_parents: Mutex::new(HashMap::new()),
                builtin_hooks: BuiltinHookRegistry::new(),
                fail_next_binding_read: Default::default(),
                before_binding_write: Default::default(),
                kernel: RwLock::new(None),
                kj_dispatcher: RwLock::new(None),
                enforce_unbound_deny: std::sync::atomic::AtomicBool::new(false),
                db: RwLock::new(None),
                external_mcp_failures: RwLock::new(None),
                external_mcp_catalog: RwLock::new(Default::default()),
                sticky_write_hook: std::sync::Mutex::new(None),
            }
        });
        let store = shared_block_store(PrincipalId::system());
        let ctx = ContextId::new();
        store
            .create_document(ctx, DocKind::File, Some("rust".into()))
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
    #[tokio::test(start_paused = true)]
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
        broker.settle_notifications().await;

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
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-test").await;
        let ctx = approval_call_context(&kj, "kaish-hook-test");

        let svc = Arc::new(MockServer::new("builtin.test_svc").with_tool("t"));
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
                params("builtin.test_svc", "t"),
                &ctx,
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
                params("builtin.test_svc", "t"),
                &ctx,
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
        let err = broker.call_tool(params("builtin.test_svc", "t"), &ctx, live.clone())
            .await.expect_err("an explicit exit 130 must veto the call");
        assert!(!live.is_cancelled());
        assert!(err.is_refusal(RefusalKind::Denied), "expected Denied, got {err:?}");
    }

    /// Exit 3 escalates through the ledger ask (`GatePending`), and allow lets retry proceed.
    #[tokio::test]
    async fn kaish_hook_exit_3_escalates_and_allow_answer_proceeds() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-exit3-allow").await;

        let svc = Arc::new(MockServer::new("builtin.test_svc").with_tool("t"));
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
            .call_tool(params("builtin.test_svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("an exit-3 escalation must return immediately with nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected GatePending, got {pending:?}"
        );

        answer_pending_ask(kj.kernel_db().clone(), true);

        let result = broker
            .call_tool(params("builtin.test_svc", "t"), &cc, CancellationToken::new())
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

    // ── HookBody::KaishPath (uncached per-fire VFS reads) ──────────

    #[tokio::test]
    async fn kaish_path_hook_picks_up_an_edit_with_no_reinstall() {
        use crate::vfs::VfsOps as _;
        use crate::vfs::backends::MemoryBackend;

        let (broker, kernel, kj) = wired_kaish_broker("kaish-path-hot-reload").await;
        kernel.mount("/mem", MemoryBackend::new()).await;
        let path = "/mem/hook.kai";
        kernel
            .vfs()
            .write_all(std::path::Path::new(path), b"exit 0")
            .await
            .unwrap();

        let svc = Arc::new(MockServer::new("builtin.test_svc").with_tool("t"));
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

        let cc = approval_call_context(&kj, "kaish-path-hot-reload");
        let ok = broker
            .call_tool(params("builtin.test_svc", "t"), &cc, CancellationToken::new())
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
            .call_tool(params("builtin.test_svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("the edited body (now exit 1) must deny the call");
        assert!(
            err.is_refusal(RefusalKind::Denied),
            "expected Denied, got {err:?}"
        );
    }

    /// Unreadable `HookBody::KaishPath` denies (unlike `HookBody::Kaish`, which escalates).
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

    /// `KaishPath` persists as `action_kaish_path` without snapshotting `action_kaish_body`.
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
        db.lock()
            .upsert_hook(&crate::mcp::hook_persist::entry_to_row(McpHookPhase::PreCall, &entry))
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

    /// Missing `KjDispatcher` resolves to `GateUnavailable`, not `Denied`.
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
            ctx.inv.context_id.unwrap(), crate::DocKind::Conversation, None,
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
                if kernel.blocks().block_snapshots(ctx.inv.context_id.unwrap()).unwrap_or_default().iter()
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
        let blocks = kernel.blocks().block_snapshots(ctx.inv.context_id.unwrap()).unwrap();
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

    #[tokio::test]
    async fn kj_tool_plan_projects_the_shell_command() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-plan").await;
        let ctx = approval_call_context(&kj, "kj_tool_plan_projects_the_shell_command");

        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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

        let mut call = params("builtin.test_shell", "shell");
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
            let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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
            let mut call = params("builtin.test_shell", "shell");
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

        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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

        let mut call = params("builtin.test_shell", "shell");
        call.arguments = serde_json::json!({ "command": command });

        let result = broker
            .call_tool(call, &ctx, CancellationToken::new())
            .await
            .expect("KJ_TOOL_PLAN's `clause` must match the shared renderer");
        assert!(!result.is_error);
    }

    /// `env`: the classifier
    /// sees the same free-variable snapshot the ask records —
    /// `kj::env_snapshot::free_variable_values` called with the calling
    /// context's `context_env`. `FOO` is set, `BAZ` is free but unset, so
    /// its JSON value reads `null`.
    #[tokio::test]
    async fn kj_tool_plan_carries_the_free_variable_env_snapshot() {
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-plan-env").await;

        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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
            .set_context_env(ctx.inv.context_id.unwrap(), "FOO", "bar")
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

        let mut call = params("builtin.test_shell", "shell");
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
        let (broker, _kernel, kj) = wired_kaish_broker("kaish-hook-clauses-error").await;
        let ctx = approval_call_context(&kj, "kaish-hook-clauses-error");

        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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
        let mut call = params("builtin.test_shell", "shell");
        call.arguments = serde_json::json!({ "command": "echo 'unterminated" });

        let result = broker
            .call_tool(call, &ctx, CancellationToken::new())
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
    /// `shell` command that routes through `sh`/`bash`/`zsh`/`dash` `-c`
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

        // `HookBody::KaishPath` reads the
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

        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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
            let mut call = params("builtin.test_shell", "shell");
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
        let mut call = params("builtin.test_shell", "shell");
        call.arguments = serde_json::json!({ "command": "bash -c 'echo hi'" });
        let err = broker.call_tool(call, &ctx, CancellationToken::new()).await
            .expect_err("bash -c is denied");
        let text = format!("{err}");
        assert!(text.contains("script file") && text.contains("`./<file>`"), "the denial names the fix: {text}");

        // A command kaish cannot parse is a syntax error, not a policy
        // denial: say so, carry kaish's message, and name the check.
        let mut call = params("builtin.test_shell", "shell");
        call.arguments = serde_json::json!({ "command": "for x in a b; do echo $x; done | (cat)" });
        let err = broker.call_tool(call, &ctx, CancellationToken::new()).await
            .expect_err("an unparseable command is denied");
        let text = format!("{err}");
        assert!(text.contains("kaish cannot parse this command") && text.contains("help syntax")
            && text.contains("shell_check"), "the parse denial names its cause and fixes: {text}");
        assert!(!text.contains("no execution plan"), "{text}");

        // kaish's error quotes the command, and the broker keeps only the
        // tail of a hook's stderr. A long command must not push the cause
        // off the front.
        let long = format!("for h in {}; do echo $h; done | (cat)", "abc ".repeat(200));
        let mut call = params("builtin.test_shell", "shell");
        call.arguments = serde_json::json!({ "command": long });
        let err = broker.call_tool(call, &ctx, CancellationToken::new()).await
            .expect_err("an unparseable command is denied");
        let text = format!("{err}");
        assert!(text.contains("kaish cannot parse this command") && text.contains("shell_check"),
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
            let mut call = params("builtin.test_shell", "shell");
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

    const COMMIT_GUARD_SEED: &str =
        include_str!("../../../../assets/defaults/rc/lib/create/S46-commit-guard.kai");

    /// S46 must refuse uninspected commits without looking up a repository
    /// or invoking host Git, even if a caller supplies a stale review.
    #[tokio::test]
    async fn commit_guard_refuses_unbound_commits_without_host_git() {
        let (broker, kernel, kj) = wired_kaish_broker("commit-guard-falsify").await;
        let ctx = approval_call_context(&kj, "commit_guard_falsify");
        let ctx_id = ctx.inv.context_id.unwrap();

        let mut binding = ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::AllInstances);
        binding.grant(crate::mcp::Capability::Exec);
        broker.set_binding(ctx_id, binding).await.unwrap();

        let rc_dir = tempfile::tempdir().expect("create rc test dir");
        crate::seed_scripts::ensure_rc_seed_files(rc_dir.path()).expect("seed rc test files");
        kernel
            .mount(
                kaijutsu_types::paths::RC_ROOT,
                crate::vfs::backends::LocalBackend::new(rc_dir.path()),
            )
            .await;
        let kernel_cfg = tempfile::tempdir().expect("create kernel config dir");
        kernel
            .mount(
                kaijutsu_types::paths::CONFIG_ROOT,
                crate::vfs::backends::LocalBackend::new(kernel_cfg.path()),
            )
            .await;

        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();

        let principal = PrincipalId::new();
        let rc_kaish = EmbeddedKaish::for_context(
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
        .expect("materialize rc kaish");
        let install = rc_kaish
            .execute_with_options(COMMIT_GUARD_SEED, kaish_kernel::ExecuteOptions::default())
            .await
            .expect("S46-commit-guard.kai must not fault");
        assert_eq!(install.code, 0, "S46-commit-guard.kai install failed: {}", install.err);
        assert!(
            broker.hooks().read().await.pre_call.entries.iter().any(|e| e.id.0 == "commit-guard"),
            "S46-commit-guard.kai must register commit-guard"
        );

        ctx.reviewed_commit.set(crate::runtime::commit_guard::Review {
            boot_id: [1; 16],
            fingerprint: kaijutsu_types::kaishd::CommitFingerprint { version: 1, digest: [2; 32] },
            inputs: [3; 32], policy: [4; 32],
        }).unwrap();
        let run = |cmd: &str| {
            let broker = broker.clone();
            let ctx = ctx.clone();
            let mut call = params("builtin.test_shell", "shell");
            call.arguments = serde_json::json!({ "command": cmd, "KJ_COMMIT_INSPECTED": "yes", "KJ_COMMIT_PLAN": "other" });
            async move { broker.call_tool(call, &ctx, CancellationToken::new()).await }
        };

        // 1. Non-commit commands fast-path cleanly.
        for ok in ["echo hi", "git status", "git log -n 1"] {
            assert!(run(ok).await.is_ok(), "non-commit should pass: {ok}");
        }

        // 2. --no-verify / -n / bundled -anm are denied immediately from the plan.
        for bad in [
            "git commit --no-verify -m 'skip'",
            "git commit -n -m 'skip'",
            "git commit -anm 'skip'",
        ] {
            let err = run(bad).await.expect_err(&format!("expected deny for {bad}"));
            assert!(err.is_refusal(RefusalKind::Denied) && format!("{err}").contains("--no-verify"), "{bad}: {err}");
        }

        // Tool arguments and shell environment are not evidence. Even a
        // caller copying a prior review cannot authorize an unbound call.
        for source in ["git commit -m 'update'", "git -C 'repo' commit -m 'another update'"] {
            let err = run(source).await.expect_err("uninspectable git commit must fail closed");
            assert!(err.is_refusal(RefusalKind::Denied) && format!("{err}").contains("commit-guard failed to inspect"),
                "expected fail-closed inspect error, got: {err}");
        }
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

        let svc = Arc::new(MockServer::new("builtin.test_svc").with_tool("t"));
        broker
            .register_silently(svc, InstancePolicy::default())
            .await
            .unwrap();

        // The hook body invokes `kj` AND inspects the overlay env vars,
        // including the turn of the call it guards. Fails with non-zero exit
        // (and thus a Deny outcome) if a var is missing or `kj` isn't callable.
        let mut ctx = approval_call_context(&kj_dispatcher, "kaish-hook-kj-test");
        let turn = kaijutsu_types::TurnId::new();
        ctx.inv.turn = Some(turn);
        let body = format!(
            "[[ -n \"$KJ_HOOK_TOOL\" ]] && [[ -n \"$KJ_HOOK_PHASE\" ]] && [[ \"$KJ_TURN\" == \"{turn}\" ]] && kj context list"
        );

        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: hook_id("kaish-kj"),
            match_instance: None,
            match_tool: Some(GlobPattern("t".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Invoke(HookBody::Kaish(body)),
            priority: 0,
            kaish_script_id: None,
        });

        let result = broker
            .call_tool(
                params("builtin.test_svc", "t"),
                &ctx,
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
    #[tokio::test(start_paused = true)]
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
        call_ctx.inv.context_id = Some(ctx);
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
        broker.settle_notifications().await;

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
    /// instance advertises. Coalesced: one block per (instance, batch),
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
        // Cumulative blocks across both set_binding calls (coalesced —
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

    /// A `ListTools Deny` hook strips the tool from the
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
            c.inv.context_id = Some(ctx);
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

    /// A tool hidden by `ListTools Deny` is also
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
            c.inv.context_id = Some(ctx);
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
        // pair: that path still runs PreCall hooks etc., but the list-time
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
            c.inv.context_id = Some(ctx);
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
    // `upsert_hook` → SQLite → `set_db` → hydrate → HookTables. An
    // end-to-end test stitches this through `kj hook add`; these tests
    // isolate each direction.

    fn hook_db() -> DbHandle {
        use crate::kernel_db::KernelDb;
        Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()))
    }

    fn log_entry(id: &str, match_tool: Option<&str>) -> crate::mcp::hook_table::HookEntry {
        crate::mcp::hook_table::HookEntry {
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

    /// `persist_hook_delete` removes the row, and deleting it again is fine.
    #[tokio::test]
    async fn persist_hook_delete_removes_row() {
        let db = hook_db();
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;

        db.lock()
            .upsert_hook(&crate::mcp::hook_persist::entry_to_row(McpHookPhase::PreCall, &log_entry("h-del", None)))
            .unwrap();
        assert_eq!(db.lock().load_all_hooks().unwrap().len(), 1);

        broker.persist_hook_delete("h-del").await.unwrap();
        assert_eq!(db.lock().load_all_hooks().unwrap().len(), 0);
        broker.persist_hook_delete("h-del").await.unwrap();
    }

    /// With no DB wired the in-memory tables are authoritative, so a delete
    /// is `Ok`.
    #[tokio::test]
    async fn persist_hook_delete_without_a_db_is_ok() {
        Arc::new(Broker::new()).persist_hook_delete("x").await.expect("no DB wired is not an error");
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

    /// A call on the kernel's own shell, which the gate policy judges.
    fn kernel_shell_call(command: &str) -> KernelCallParams {
        let mut call = params(Broker::SHELL_INSTANCE, Broker::SHELL_TOOL);
        call.arguments = serde_json::json!({ "command": command });
        call
    }

    /// A mock standing in for the kernel's own shell server.
    fn kernel_shell_mock() -> Arc<MockServer> {
        Arc::new(MockServer::new(Broker::SHELL_INSTANCE).with_tool(Broker::SHELL_TOOL))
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

    /// An allow-tier program skips the hooks: an Ask hook on `shell`
    /// never fires for `rg`, which no builtin layer knows.
    ///
    /// Falsified by dropping the config layer from PreCall: the hook fires
    /// and the call comes back pending.
    #[tokio::test]
    async fn an_allow_tier_program_skips_the_hooks() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("gate-toml-allow", "[global]\nallow = [\"rg\"]\n").await;
        let ctx = approval_call_context(&kj, "an_allow_tier_program_skips_the_hooks");
        let svc = kernel_shell_mock();
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
        push_shell_write_hook(&broker, "asker", HookAction::Ask(AskSpec { description: None })).await;

        let result = broker
            .call_tool(kernel_shell_call("rg -n todo src"), &ctx, CancellationToken::new())
            .await
            .expect("an allow-tier program reaches no hook");
        assert!(!result.is_error);
        // The same hook still fires once anything else rides along.
        let err = broker
            .call_tool(kernel_shell_call("rg -n todo src; cat notes"), &ctx, CancellationToken::new())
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
        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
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

        let mut call = params("builtin.test_shell", "shell");
        call.arguments = serde_json::json!({ "command": "rg x; git push origin; cat y; kj block list" });
        let result = broker
            .call_tool(
                call,
                &ctx,
                CancellationToken::new(),
            )
            .await
            .expect("the tiers must read allow,ask,score,allow");
        assert!(!result.is_error);
    }

    /// A session's own shell has no model turn to end, so a yield is refused
    /// there under any policy, and a hook that asks about one opens no ask.
    #[tokio::test]
    async fn a_yield_on_the_rpc_shell_path_is_refused_without_an_ask() {
        for (name, policy, hook) in [
            ("rpc-yield-ask", "", false),
            ("rpc-yield-hook", "", true),
            ("rpc-yield-allow", "[global]\nuncovered = \"allow\"\n", false),
        ] {
            let (broker, _kernel, kj, _dir) = wired_kaish_broker_with_gate_toml(name, policy).await;
            let ctx = approval_call_context(&kj, name);
            if hook {
                push_shell_write_hook(&broker, "yield-review", HookAction::Ask(AskSpec { description: Some("review".into()) })).await;
            }
            for command in ["kj yield --inert --reason wait", "kj yield --inert --reason wait; echo hi"] {
                match broker.shell_pre_call_hooks(command, &ctx, &CancellationToken::new()).await {
                    ShellHookVerdict::Denied(error) => assert!(error.to_string().contains("kj yield"), "{name}: {error}"),
                    _ => panic!("{name}: `{command}` was not refused"),
                }
            }
            let db = kj.kernel_db().lock();
            assert!(db.list_unresolved_asks().unwrap().is_empty(), "{name}");
            assert!(approval_ledger::ask::list_history(db.conn_for_ledger(), 10).unwrap().is_empty(), "{name}");
        }
    }

    /// Send `command` as a background shell call past a PreCall hook that asks,
    /// quoting it. `wake` is the call's `wake_on_completion`, or `None` to leave
    /// the key out.
    /// Seed a character sheet, `authority.toml`, and context binding for
    /// `ctx`'s performer so tests that call `register_builtin_mcp_servers`
    /// (which attaches `db` to the broker) exercise hooks instead of failing
    /// closed at the capability gate.
    async fn grant_shell_authority_for_test(
        kernel: &Arc<crate::Kernel>,
        broker: &Arc<Broker>,
        ctx: &CallContext,
        label: &str,
    ) -> tempfile::TempDir {
        grant_shell_authority_with_exec_for_test(kernel, broker, ctx, label, false).await
    }

    async fn grant_shell_authority_with_exec_for_test(
        kernel: &Arc<crate::Kernel>,
        broker: &Arc<Broker>,
        ctx: &CallContext,
        label: &str,
        exec: bool,
    ) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let performer = ctx.inv.principal_id;
        let context = ctx.inv.context_id.unwrap();
        let char_name = {
            let mut db = kernel.kernel_db().lock();
            let name = match db.get_character(performer).unwrap() {
                Some(ch) => ch.name,
                None => {
                    let name = format!("{label}-shell");
                    db.insert_character(&crate::kernel_db::CharacterRow {
                        principal_id: performer,
                        name: name.clone(),
                        rc_dir: Some("coder".into()),
                        console_ctx: None,
                        mcp_hub_ctx: None,
                        created_at: 0,
                        retired_at: None,
                        handoff_ctx: None,
                        root_ctx: None,
                        root: false,
                    })
                    .unwrap();
                    name
                }
            };
            db.set_authority(Arc::new(crate::authority::AuthorityService::with_root(dir.path())));
            name
        };
        let char_dir = dir.path().join(&char_name);
        std::fs::create_dir_all(&char_dir).unwrap();
        let exec_grant = if exec { ", \"exec\"" } else { "" };
        std::fs::write(
            char_dir.join(crate::authority::AUTHORITY_FILE),
            format!("version = 1\n[native]\ngrants = [\"builtin.shell\", \"builtin.shell_readonly\", \"svc\"{exec_grant}]\n"),
        )
        .unwrap();
        let mut binding = ContextToolBinding::with_instances(vec![
            InstanceId::new("builtin.shell"),
            InstanceId::new("builtin.shell_readonly"),
            InstanceId::new("svc"),
        ]);
        if exec { binding.grant(Capability::Exec); }
        broker.set_binding(context, binding).await.unwrap();
        dir
    }

    async fn background_call_under_a_hook(
        name: &str, command: &str, wake: Option<bool>, publishes_pair: bool,
    ) -> (Arc<Broker>, Arc<crate::Kernel>, Arc<crate::kj::KjDispatcher>, CallContext, McpResult<KernelToolResult>, tempfile::TempDir) {
        let (broker, kernel, kj) = wired_kaish_broker(name).await;
        kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
            .await.unwrap();
        let mut ctx = approval_call_context(&kj, name);
        let auth_dir = grant_shell_authority_for_test(&kernel, &broker, &ctx, name).await;
        ctx.publishes_pair = publishes_pair;
        match kernel.blocks().create_document(ctx.inv.context_id.unwrap(), DocKind::Conversation, None) {
            Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(e) => panic!("create document for hook test: {e}"),
        }
        push_shell_write_hook(&broker, "background-review", HookAction::Ask(AskSpec { description: Some(format!("Review: {command}")) })).await;
        let mut call = params("builtin.shell", "shell");
        call.arguments = json!({"command": command, "run_in_background": true});
        if let Some(wake) = wake { call.arguments["wake_on_completion"] = wake.into(); }
        let answer = tokio::time::timeout(Duration::from_secs(5), broker.call_tool(call, &ctx, CancellationToken::new()))
            .await.expect("a call that no turn holds must not wait for its reviewer");
        (broker, kernel, kj, ctx, answer, auth_dir)
    }

    async fn respond_to_remote_shell(
        jobs: &mut tokio::sync::mpsc::Receiver<crate::execution::ProviderCommand>,
    ) -> kaijutsu_types::kaishd::RunKaishRequest {
        use kaijutsu_types::kaishd::{RunKaishReply, RunOutcome, Termination};
        let Some(crate::execution::ProviderCommand::RunKaish { request, reply }) =
            tokio::time::timeout(Duration::from_secs(5), jobs.recv()).await.expect("no remote launch")
        else {
            panic!("expected one RunKaish request");
        };
        reply.send(Ok(RunKaishReply::Completed(RunOutcome {
            exit_code: 0,
            termination: Termination::Normal,
            stdout: b"fixture output\n".to_vec(),
            stderr: Vec::new(),
            data_json: None,
            content_type: None,
            cwd: request.cwd.clone(),
            truncated: false,
            duration_us: 10,
            source_head: None,
        }))).unwrap();
        request
    }

    #[derive(Clone, Copy)]
    enum RemoteModeEvidence {
        Intact,
        Missing,
        Malformed,
    }

    async fn assert_approved_remote_request_mode(
        origin: approval_ledger::types::Origin,
        evidence: &[RemoteModeEvidence],
    ) {
        use approval_ledger::types::Origin;
        use kaijutsu_types::kaishd::{Hello, Profile};
        let name = if origin == Origin::Hook { "remote-hook-mode" } else { "remote-shell-mode" };
        let (broker, kernel, kj, _gate_dir) = wired_kaish_broker_with_gate_toml(
            name, "[global]\nallow = [\"pwd\"]\n",
        ).await;
        kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
            .await.unwrap();
        let ctx = approval_call_context(&kj, name);
        let context = ctx.inv.context_id.unwrap();
        let _auth_dir = grant_shell_authority_with_exec_for_test(&kernel, &broker, &ctx, name, true).await;
        match kernel.blocks().create_document(context, DocKind::Conversation, None) {
            Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(e) => panic!("create document for provider test: {e}"),
        }
        let (info, mut jobs) = kernel.execution().register("fixture-key".into(), Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "fixture-key".into(),
            workspace: "project".into(),
            workspace_root: "/work/provider".into(),
            generation: "one".into(),
            boot_id: [1; 16],
            conn_seq: 1,
            profile: Profile::Exec,
            max_concurrent_ops: 4,
            confinement_backend: "fixture".into(),
            label: None,
        }).await.unwrap();
        {
            let db = kernel.kernel_db().lock();
            db.insert_execution_binding(context, &info.binding).unwrap();
            db.set_execution_rel_cwd(context, "checkout").unwrap();
        }
        if origin == Origin::Hook {
            push_shell_write_hook(&broker, "review-shell", HookAction::Ask(AskSpec { description: None })).await;
        }
        kernel.start_approval_delivery().unwrap();

        let cases = [
            ("echo background", true, None, 0),
            ("echo timed", false, Some(1_234u64), 1_234),
            ("echo default", false, None, kernel.timeouts().shell_command_default.as_millis() as u64),
        ];
        let make_call = |program, background, timeout_ms| {
            let mut call = kernel_shell_call(program);
            call.arguments["run_in_background"] = json!(background);
            if let Some(ms) = timeout_ms { call.arguments["timeout_ms"] = json!(ms); }
            call
        };
        let mut observed = Vec::new();
        for ((program, background, timeout_ms, expected_ms), evidence) in
            cases.into_iter().zip(evidence.iter().copied())
        {
            let (direct_result, direct) = tokio::join!(
                broker.call_tool(make_call("pwd", background, timeout_ms), &ctx, CancellationToken::new()),
                respond_to_remote_shell(&mut jobs),
            );
            assert!(!direct_result.unwrap().is_error);
            assert_eq!(direct.program, "pwd");
            assert_eq!((direct.background, direct.timeout_ms), (background, expected_ms), "direct control");

            let pending = broker.call_tool(make_call(program, background, timeout_ms), &ctx, CancellationToken::new()).await;
            assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)), "launched before approval");
            let request_id = {
                let db = kernel.kernel_db().lock();
                let asks = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
                assert_eq!(asks.len(), 1, "expected one pending ask; call returned {pending:?}");
                assert_eq!(asks[0].origin, origin);
                asks[0].request_id.clone()
            };
            assert!(kernel.held_asks().holder(&request_id).is_none(), "exercise pickup without a live holder");
            if !matches!(evidence, RemoteModeEvidence::Intact) {
                let db = kernel.kernel_db().lock();
                let conn = db.conn_for_ledger();
                conn.execute("DELETE FROM approval_env WHERE request_id = ?1 AND name = 'kj.remote:mode'", [&request_id]).unwrap();
                if matches!(evidence, RemoteModeEvidence::Malformed) {
                    conn.execute(
                        "INSERT INTO approval_env (request_id, seq, name, value)
                         SELECT ?1, coalesce(max(seq), 0) + 1, 'kj.remote:mode', '{'
                         FROM approval_env WHERE request_id = ?1",
                        [&request_id],
                    ).unwrap();
                }
            }
            assert_eq!(answer_pending_ask(kernel.kernel_db().clone(), true), request_id);
            crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());

            let settled = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(state) = kernel.shell_operations().get_by_ask(&request_id, context).unwrap()
                        && state.completed_at.is_some()
                    {
                        break state;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            });
            if !matches!(evidence, RemoteModeEvidence::Intact) {
                let state = tokio::select! {
                    launch = jobs.recv() => {
                        assert!(launch.is_some(), "provider disconnected");
                        panic!("approved operation launched without readable remote mode evidence");
                    }
                    state = settled => state.expect("unrunnable approval did not settle"),
                };
                let envelope = state.envelope.expect("not-run envelope");
                assert!(envelope.is_error());
                assert!(envelope.exit_code.is_none());
                let message = format!("{} {}", envelope.stderr, envelope.error.unwrap_or_default());
                assert!(message.contains("Send the command again"), "missing resubmit instruction: {message}");
                assert!(kernel.kernel_db().lock().ask_redeemed(&request_id).unwrap());
                assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
                continue;
            }
            let approved = respond_to_remote_shell(&mut jobs).await;
            assert_eq!(approved.program, program);
            assert_eq!(approved.cwd, direct.cwd);
            assert_eq!(approved.generation, direct.generation);
            assert!(approved.stdin.is_none());
            let state = settled.await.expect("approved operation did not settle");
            assert_eq!(state.receipt.operation_id, approved.op_id);
            let envelope = state.envelope.expect("completion envelope");
            assert_eq!(envelope.exit_code, Some(0));
            assert_eq!(envelope.stdout, "fixture output\n");
            assert!(kernel.kernel_db().lock().ask_redeemed(&request_id).unwrap());
            assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)), "duplicate remote launch");
            observed.push((program, approved.background, approved.timeout_ms));
        }
        let expected: Vec<_> = cases.into_iter().zip(evidence.iter())
            .filter_map(|((program, background, _, ms), evidence)| {
                matches!(evidence, RemoteModeEvidence::Intact).then_some((program, background, ms))
            }).collect();
        kernel.shutdown_runtime_worker().await.unwrap();
        assert_eq!(observed, expected, "approved requests must match the direct request modes");
    }

    #[tokio::test]
    async fn approved_remote_shell_gate_preserves_provider_request_mode() {
        assert_approved_remote_request_mode(approval_ledger::types::Origin::ShellGate, &[RemoteModeEvidence::Intact; 3]).await;
    }

    #[tokio::test]
    async fn approved_remote_precall_hook_preserves_provider_request_mode() {
        assert_approved_remote_request_mode(approval_ledger::types::Origin::Hook, &[RemoteModeEvidence::Intact; 3]).await;
    }

    #[tokio::test]
    async fn approved_remote_shell_without_readable_mode_does_not_launch() {
        assert_approved_remote_request_mode(
            approval_ledger::types::Origin::ShellGate,
            &[RemoteModeEvidence::Missing, RemoteModeEvidence::Malformed],
        ).await;
    }

    async fn respond_to_remote_shell_with(
        jobs: &mut tokio::sync::mpsc::Receiver<crate::execution::ProviderCommand>,
        make_outcome: impl FnOnce(&kaijutsu_types::kaishd::RunKaishRequest) -> kaijutsu_types::kaishd::RunOutcome,
    ) -> kaijutsu_types::kaishd::RunKaishRequest {
        use kaijutsu_types::kaishd::RunKaishReply;
        let Some(crate::execution::ProviderCommand::RunKaish { request, reply }) =
            tokio::time::timeout(Duration::from_secs(5), jobs.recv()).await.expect("no remote launch")
        else {
            panic!("expected one RunKaish request");
        };
        reply.send(Ok(RunKaishReply::Completed(make_outcome(&request)))).unwrap();
        request
    }

    async fn setup_remote_shell_test(
        name: &str,
        gate_toml: &str,
    ) -> (
        Arc<Broker>,
        Arc<crate::Kernel>,
        Arc<crate::kj::KjDispatcher>,
        CallContext,
        ContextId,
        tempfile::TempDir,
        tempfile::TempDir,
        crate::execution::ProviderInfo,
        tokio::sync::mpsc::Receiver<crate::execution::ProviderCommand>,
    ) {
        use kaijutsu_types::kaishd::{Hello, Profile};
        let (broker, kernel, kj, gate_dir) = wired_kaish_broker_with_gate_toml(name, gate_toml).await;
        kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
            .await.unwrap();
        let ctx = approval_call_context(&kj, name);
        let context = ctx.inv.context_id.unwrap();
        let auth_dir = grant_shell_authority_with_exec_for_test(&kernel, &broker, &ctx, name, true).await;
        match kernel.blocks().create_document(context, DocKind::Conversation, None) {
            Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(e) => panic!("create document for provider test: {e}"),
        }
        let (info, jobs) = kernel.execution().register("fixture-key".into(), Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "fixture-key".into(),
            workspace: "project".into(),
            workspace_root: "/work/provider".into(),
            generation: "one".into(),
            boot_id: [1; 16],
            conn_seq: 1,
            profile: Profile::Exec,
            max_concurrent_ops: 4,
            confinement_backend: "fixture".into(),
            label: None,
        }).await.unwrap();
        {
            let db = kernel.kernel_db().lock();
            db.insert_execution_binding(context, &info.binding).unwrap();
            db.set_execution_rel_cwd(context, "checkout").unwrap();
        }
        kernel.start_approval_delivery().unwrap();
        (broker, kernel, kj, ctx, context, gate_dir, auth_dir, info, jobs)
    }

    struct ProjectFileFixture {
        _kj: Arc<crate::kj::KjDispatcher>,
        _gate_dir: tempfile::TempDir,
        _authority_dir: tempfile::TempDir,
        kernel: Arc<crate::Kernel>,
        caller: CallContext,
        context: ContextId,
        grant_id: uuid::Uuid,
        binding: crate::execution::Binding,
        jobs: tokio::sync::mpsc::Receiver<crate::execution::ProviderCommand>,
    }

    impl ProjectFileFixture {
        async fn new(name: &str, operations: u8) -> Self {
            use kaijutsu_types::kaishd::{Hello, Profile};
            let (broker, kernel, kj, gate_dir) = wired_kaish_broker_with_gate_toml(name,
                "[character.project-reviewer]\nask = [\"builtin.file:write\", \"builtin.file:edit\"]\n\
                 [character.project-builder]\nallow = [\"fixture-direct-build\"]\n").await;
            broker.engage_unbound_deny();
            kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
                .await.unwrap();

            let performer = PrincipalId::new();
            let authority_dir = tempfile::tempdir().unwrap();
            let char_dir = authority_dir.path().join(name);
            std::fs::create_dir(&char_dir).unwrap();
            std::fs::write(char_dir.join(crate::authority::AUTHORITY_FILE),
                "version = 1\n[native]\ngrants = [\"builtin.file\", \"builtin.shell\", \"builtin.shell_readonly\", \"exec\"]\n").unwrap();
            {
                let mut db = kernel.kernel_db().lock();
                db.insert_character(&crate::kernel_db::CharacterRow {
                    principal_id: performer, name: name.into(), rc_dir: Some("coder".into()),
                    console_ctx: None, mcp_hub_ctx: None, created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
                db.set_authority(Arc::new(crate::authority::AuthorityService::with_root(authority_dir.path())));
            }
            let root = crate::kj::test_helpers::root_character(&kj);
            let console = crate::kj::test_helpers::register_context(&kj, Some("project-owner"), None, root);
            let context = crate::kj::test_helpers::register_context(&kj, Some(name), Some(console), performer);
            {
                let db = kernel.kernel_db().lock();
                db.assign_test_review(console, Some(root), None).unwrap();
                db.write_context_character(context, performer, Some(console), None).unwrap();
                assert!(db.is_live_person(root).unwrap());
                assert_eq!(db.root_console(root).unwrap(), Some(console));
                assert_eq!(db.supervisor_of(context).unwrap(), Some(console));
                assert_eq!(db.lineage_root(context).expect("fixture worker must reach its root console"), root);
            }
            let mut loadout = ContextToolBinding::with_instances(vec![
                InstanceId::new("builtin.file"), InstanceId::new("builtin.shell"),
                InstanceId::new("builtin.shell_readonly"),
            ]);
            loadout.grant(Capability::Exec);
            broker.set_binding(context, loadout).await.unwrap();
            let effective = broker.binding_checked(&context).await.unwrap();
            for tool in ["read", "write", "edit"] {
                assert!(effective.allows_tool(&InstanceId::new("builtin.file"), tool), "fixture must grant {tool}");
            }
            for tool in ["shell", "shell_readonly"] {
                assert!(effective.allows_tool(&InstanceId::new(format!("builtin.{tool}")), tool),
                    "fixture must grant {tool}");
            }
            assert!(effective.allows(&Capability::Exec));
            assert!(!effective.allows(&Capability::Operator));

            let (info, jobs) = kernel.execution().register("fixture-key".into(), Hello {
                protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
                provider: "fixture-key".into(), workspace: "files".into(),
                workspace_root: "/work/export".into(), generation: "one".into(),
                boot_id: [1; 16], conn_seq: 1, profile: Profile::Exec, max_concurrent_ops: 4,
                confinement_backend: "fixture".into(), label: None,
            }).await.unwrap();
            let grant_id = uuid::Uuid::new_v4();
            {
                let mut db = kernel.kernel_db().lock();
                assert_eq!(db.context_holder(context).unwrap(), Some(performer));
                let project = kaijutsu_types::WorkspaceId::new();
                db.insert_workspace(&crate::kernel_db::WorkspaceRow {
                    workspace_id: project, label: "project-files".into(), description: None,
                    created_at: 0, created_by: root, archived_at: None,
                }).unwrap();
                db.insert_execution_binding(context, &info.binding).unwrap();
                db.set_execution_rel_cwd(context, "checkout").unwrap();
                // Seed a completed admission; project placement is not the route under test.
                let sql = db.conn_for_test_mut();
                sql.execute("INSERT INTO workspace_projects
                    (workspace_id, revision, fingerprint, export, generation, accepted_root, accepted_profile, start_rel_cwd)
                    VALUES (?1, 1, ?2, ?3, ?4, ?5, 'exec', 'checkout')",
                    rusqlite::params![project.as_bytes().as_slice(), info.binding.fingerprint,
                        info.binding.workspace, info.binding.generation, info.workspace_root]).unwrap();
                sql.execute("INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
                    VALUES (?1, ?2, ?3, ?4, ?5)", rusqlite::params![project.as_bytes().as_slice(),
                        root.as_bytes().as_slice(), performer.as_bytes().as_slice(), operations, grant_id.as_bytes().as_slice()]).unwrap();
                sql.execute("INSERT INTO context_project
                    (context_id, workspace_id, admitted_revision, admitted_grant_id, admitted_lineage_root, admitted_by)
                    VALUES (?1, ?2, 1, ?3, ?4, ?4)", rusqlite::params![context.as_bytes().as_slice(),
                        project.as_bytes().as_slice(), grant_id.as_bytes().as_slice(), root.as_bytes().as_slice()]).unwrap();
                let access = db.project_access(context).unwrap().expect("fixture admission must resolve");
                assert_eq!((access.workspace_id, access.grant_id, access.operations), (project, grant_id, operations));
                let pin = access.pinned_export.unwrap();
                assert_eq!(pin.binding(), info.binding);
                assert_eq!(pin.accepted_root, info.workspace_root);
                assert_eq!(pin.accepted_profile, Profile::Exec);
            }
            assert_eq!(kernel.execution().info_for_binding(&info.binding).unwrap().profile, Profile::Exec);
            let caller = CallContext::new(performer, context, kaijutsu_types::SessionId::new(), kernel.id())
                .with_actor(performer, Some(root));
            let gate = broker.gate_config_load().await;
            let gate = gate.as_ref().expect("fixture gate policy must load");
            let gate_performer = broker.performer_for(&caller).await.unwrap().expect("fixture gate performer");
            assert_eq!(gate_performer.name, name);
            let mutation_tier = (name == "project-reviewer").then_some(crate::kj::gate_policy::ConfigTierOverride::Ask);
            for tool in ["write", "edit"] {
                assert_eq!(gate.tool_tier(Some(&gate_performer), "builtin.file", tool), mutation_tier,
                    "fixture must target the reviewer tier for {tool}");
            }
            assert!(gate.tool_tier(Some(&gate_performer), "builtin.file", "read").is_none());
            Self { _kj: kj, _gate_dir: gate_dir, _authority_dir: authority_dir, kernel, caller,
                context, grant_id, binding: info.binding, jobs }
        }

        fn asks(&self) -> i64 {
            self.kernel.kernel_db().lock().conn_for_ledger().query_row(
                "SELECT count(*) FROM approvals WHERE context_id = ?1",
                [self.context.as_bytes().as_slice()], |row| row.get(0),
            ).unwrap()
        }

        async fn call(&mut self, tool: &str, arguments: serde_json::Value) -> (McpResult<KernelToolResult>, usize) {
            use crate::execution::ProviderCommand;
            use kaijutsu_types::kaishd::{FileEditOutcome, FileEditReply, FileReadOutcome, FileReadReply,
                FileWriteOutcome, FileWriteReply};
            let mut params = params("builtin.file", tool);
            params.arguments = arguments;
            let call = self.kernel.broker().call_tool(params, &self.caller, CancellationToken::new());
            tokio::pin!(call);
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut dispatched = 0;
                loop {
                    tokio::select! {
                        biased;
                        job = self.jobs.recv() => {
                            dispatched += 1;
                            let target = |workspace: &str, generation: &str, cwd: &str, path: &str| {
                                assert_eq!((workspace, generation, cwd, path), ("files", "one", "checkout", "sample.txt"));
                            };
                            match job {
                                Some(ProviderCommand::FileRead { request, reply }) => {
                                    assert_eq!(tool, "read");
                                    target(&request.workspace, &request.generation, &request.cwd, &request.path);
                                    reply.send(Ok(FileReadReply::Ok(FileReadOutcome { content: "provider sample\n".into(),
                                        total_lines: 1, shown_from: 1, shown_to: 1, truncated: false, path: request.path }))).unwrap();
                                }
                                Some(ProviderCommand::FileEdit { request, reply }) => {
                                    assert_eq!(tool, "edit");
                                    target(&request.workspace, &request.generation, &request.cwd, &request.path);
                                    reply.send(Ok(FileEditReply::Ok(FileEditOutcome { message: "provider edit".into(),
                                        path: request.path, lines_changed: 1 }))).unwrap();
                                }
                                Some(ProviderCommand::FileWrite { request, reply }) => {
                                    assert_eq!(tool, "write");
                                    target(&request.workspace, &request.generation, &request.cwd, &request.path);
                                    reply.send(Ok(FileWriteReply::Ok(FileWriteOutcome {
                                        bytes_written: request.content.len() as u64, path: request.path }))).unwrap();
                                }
                                _ => panic!("fixture provider received an unexpected command or went offline"),
                            }
                        }
                        result = &mut call => return (result, dispatched),
                    }
                }
            }).await.expect("fixture file call must return or report a pending ask, not hang")
        }

        async fn read_control(&mut self) {
            let (result, dispatched) = self.call("read", json!({"path": "sample.txt"})).await;
            let result = result.expect("active project member can read");
            assert!(!result.is_error, "{result:?}");
            assert!(matches!(result.content.as_slice(), [ToolContent::Text(text)] if text == "provider sample\n"));
            assert_eq!(dispatched, 1);
            assert_eq!(self.asks(), 0);
        }
    }

    async fn project_shell_launch(
        f: &mut ProjectFileFixture, tool: &str, command: &str, background: bool,
    ) -> (kaijutsu_types::kaishd::RunKaishRequest, kaijutsu_types::shell_envelope::ShellEnvelope) {
        use kaijutsu_types::kaishd::{RunOutcome, Termination};
        let mut call = params(if tool == "shell" { "builtin.shell" } else { "builtin.shell_readonly" }, tool);
        call.arguments = json!({"command": command, "run_in_background": background});
        if background {
            call.arguments["wake_on_completion"] = json!(false);
        }
        let (kernel, caller, jobs) = (&f.kernel, &f.caller, &mut f.jobs);
        let (result, request) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(
                async {
                    let result = kernel.broker().call_tool(call, caller, CancellationToken::new())
                        .await.expect("permitted project shell call must reach provider");
                    assert!(!result.is_error, "{result:?}");
                    result
                },
                respond_to_remote_shell_with(jobs, |request| RunOutcome {
                    exit_code: 0, termination: Termination::Normal,
                    stdout: b"fixture shell result\n".to_vec(), stderr: Vec::new(), data_json: None,
                    content_type: None, cwd: request.cwd.clone(), truncated: false,
                    duration_us: 1000, source_head: None,
                }),
            )
        }).await.expect("fixture shell call and provider reply must complete");
        let envelope = serde_json::from_value(result.structured.expect("shell envelope")).unwrap();
        assert_eq!((request.workspace.as_str(), request.generation.as_str(), request.cwd.as_str()),
            ("files", "one", "checkout"));
        assert_eq!(request.program, command);
        assert_eq!(request.background, background);
        (request, envelope)
    }

    #[tokio::test]
    async fn project_reviewer_shell_is_read_only_before_hooks_or_provider_launch() {
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
        let mut f = ProjectFileFixture::new("project-reviewer", 1).await;
        let (request, read) = project_shell_launch(&mut f, "shell_readonly", "cat sample.txt", false).await;
        assert!(request.read_only);
        assert_eq!(read.status, ShellStatus::Done);
        assert_eq!(read.stdout, "fixture shell result\n");
        assert_eq!(f.asks(), 0);
        push_shell_write_hook(f.kernel.broker(), "project-shell-review", HookAction::Ask(AskSpec {
            description: Some("review fixture build".into()),
        })).await;

        let mut observed = Vec::new();
        for background in [false, true] {
            let mut call = kernel_shell_call(if background { "fixture-build async" } else { "fixture-build" });
            call.arguments["run_in_background"] = json!(background);
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    biased;
                    job = f.jobs.recv() => panic!("reviewer shell reached the provider: background={background}, job present={}", job.is_some()),
                    result = f.kernel.broker().call_tool(call, &f.caller, CancellationToken::new()) => result,
                }
            }).await.expect("reviewer shell refusal must not wait on an answer");
            observed.push((background, result));
        }
        assert_eq!(f.asks(), 0, "project denial must precede the shell hook ask: {observed:?}");
        assert!(f.kernel.shell_operations().list_for_context(f.context).unwrap().is_empty());
        assert!(matches!(f.jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        for (background, result) in observed {
            let refused = match result {
                Err(error) => matches!(error, McpError::CapabilityDenied { .. })
                    || (error.to_string().contains("project") && !error.is_refusal(RefusalKind::Pending)),
                Ok(result) => result.structured.and_then(|data| serde_json::from_value::<ShellEnvelope>(data).ok())
                    .is_some_and(|envelope| envelope.status == ShellStatus::Rejected
                        && envelope.error.is_some_and(|message| message.contains("project"))),
            };
            assert!(refused, "expected project shell refusal: background={background}");
        }
    }

    #[tokio::test]
    async fn project_builder_shell_runs_once_in_each_direct_mode() {
        use kaijutsu_types::shell_envelope::ShellStatus;
        let mut f = ProjectFileFixture::new("project-builder", 7).await;
        assert!(f.kernel.blocks().ensure_loaded(f.context).expect("load fixture conversation"));
        let (foreground, done) = project_shell_launch(&mut f, "shell", "fixture-direct-build foreground", false).await;
        assert!(!foreground.read_only);
        assert!(foreground.timeout_ms > 0);
        assert_eq!(done.status, ShellStatus::Done);
        assert_eq!(done.stdout, "fixture shell result\n");
        let (background, running) = project_shell_launch(&mut f, "shell", "fixture-direct-build background", true).await;
        assert!(!background.read_only);
        assert_eq!(background.timeout_ms, 0);
        assert_ne!(background.op_id, foreground.op_id);
        assert_eq!(running.status, ShellStatus::Running);
        assert_eq!(running.operation_id.as_deref(), Some(background.op_id.as_str()));
        let done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(state) = f.kernel.shell_operations().get(&background.op_id, f.context).unwrap()
                    && state.completed_at.is_some()
                {
                    break state.envelope.expect("terminal background envelope");
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("direct background receipt must settle");
        assert_eq!(done.status, ShellStatus::Done);
        assert_eq!(done.stdout, "fixture shell result\n");
        assert!(matches!(f.jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
    }

    fn project_file_mutations() -> [(&'static str, serde_json::Value); 2] {
        [
            ("write", json!({"path": "sample.txt", "content": "fixture"})),
            ("edit", json!({"path": "sample.txt", "old_string": "fixture", "new_string": "updated"})),
        ]
    }

    #[tokio::test]
    async fn project_builder_can_write_and_edit_on_exec_provider() {
        let mut f = ProjectFileFixture::new("project-builder", 7).await;
        f.read_control().await;
        for (tool, args) in project_file_mutations() {
            let (result, dispatched) = f.call(tool, args).await;
            let result = result.expect("builder mutation passes broker");
            assert!(!result.is_error, "{tool}: {result:?}");
            assert_eq!(dispatched, 1, "{tool} must reach provider");
        }
        assert_eq!(f.asks(), 0);
    }

    #[tokio::test]
    async fn project_reviewer_mutations_are_refused_before_asks_or_provider_calls() {
        let mut f = ProjectFileFixture::new("project-reviewer", 1).await;
        f.read_control().await;
        let mut observed = Vec::new();
        for (tool, args) in project_file_mutations() {
            let (result, dispatched) = f.call(tool, args).await;
            observed.push((tool, result, dispatched));
        }
        assert_eq!(f.asks(), 0, "project denial must precede the reviewer’s ask rule: {observed:?}");
        for (tool, result, dispatched) in observed {
            assert_eq!(dispatched, 0, "{tool} reached provider: {result:?}");
            let error = result.expect_err("broker must refuse a reviewer mutation before dispatch");
            assert!(matches!(error, McpError::CapabilityDenied { .. })
                || (error.to_string().contains("project") && !error.is_refusal(RefusalKind::Pending)),
                "expected project denial for {tool}, got {error:?}");
        }
    }

    #[tokio::test]
    async fn revoked_project_read_is_refused_despite_surviving_exec_binding() {
        let mut f = ProjectFileFixture::new("project-reviewer", 1).await;
        f.read_control().await;
        {
            let mut db = f.kernel.kernel_db().lock();
            assert_eq!(db.conn_for_test_mut().execute("DELETE FROM workspace_project_use WHERE grant_id = ?1",
                [f.grant_id.as_bytes().as_slice()]).unwrap(), 1);
            assert!(db.project_access(f.context).is_err(), "fixture revocation must invalidate admission");
            assert_eq!(db.execution_binding(f.context).unwrap().as_ref(), Some(&f.binding));
        }
        assert!(f.kernel.execution().available(&f.binding));
        let (result, dispatched) = f.call("read", json!({"path": "sample.txt"})).await;
        assert_eq!(dispatched, 0, "revoked read reached the still-live provider: {result:?}");
        let error = result.expect_err("broker must refuse the revoked read");
        assert!(error.to_string().contains("project") && !error.is_refusal(RefusalKind::Pending),
            "expected project admission refusal, got {error:?}");
        assert_eq!(f.asks(), 0);
    }

    async fn approve_single_pending_ask(kernel: &Arc<crate::Kernel>) -> String {
        let request_id = {
            let db = kernel.kernel_db().lock();
            let asks = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
            assert_eq!(asks.len(), 1, "expected one pending ask");
            asks[0].request_id.clone()
        };
        assert_eq!(answer_pending_ask(kernel.kernel_db().clone(), true), request_id);
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        request_id
    }

    async fn wait_for_settled_ask(
        kernel: &Arc<crate::Kernel>,
        request_id: &str,
        context: ContextId,
    ) -> crate::shell_operations::ShellOperationState {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(state) = kernel.shell_operations().get_by_ask(request_id, context).unwrap()
                    && state.completed_at.is_some()
                {
                    break state;
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("approved operation did not settle")
    }

    async fn board_only_project() -> ProjectFileFixture {
        let f = ProjectFileFixture::new("project-reviewer", 0).await;
        {
            let db = f.kernel.kernel_db().lock();
            db.conn_for_ledger().execute_batch("DELETE FROM context_execution;
                UPDATE workspace_projects SET revision = 2, export_revision = 2, fingerprint = NULL,
                    export = NULL, generation = NULL, accepted_root = NULL, accepted_profile = NULL, start_rel_cwd = '';
                UPDATE context_project SET admitted_revision = 2;").unwrap();
            assert!(db.project_access(f.context).unwrap().unwrap().pinned_export.is_none());
        }
        f
    }

    #[tokio::test]
    async fn project_discovery_offers_only_permitted_file_operations_and_describes_shell_limits() {
        for f in [ProjectFileFixture::new("project-builder", 7).await,
            ProjectFileFixture::new("project-reviewer", 1).await, board_only_project().await] {
            let project = f.kernel.kernel_db().lock().project_access(f.context).unwrap().unwrap();
            let can_read = project.pinned_export.is_some();
            let can_write = can_read && project.operations == 7;
            let tools = f.kernel.list_bound_tools(f.context, f.caller.inv.actor_id).await.unwrap();
            let offered = |name: &str| tools.iter().any(|(_, tool)| tool.name == name);
            assert_eq!(offered("read"), can_read);
            assert_eq!(offered("edit"), can_write);
            assert_eq!(offered("write"), can_write);
            assert!(offered("shell_readonly"));
            for (_, tool) in &tools {
                if tool.name == "shell" && !can_write || tool.name == "shell_readonly" && !can_read {
                    let desc = tool.description.as_deref().unwrap();
                    assert!(desc.contains("kernel") && desc.contains("only") && !desc.contains("Run a kaish program on"), "{desc}");
                }
            }
            let instances = f.kernel.broker().loadable_instances(f.context, Vec::new()).await.unwrap();
            assert_eq!(instances.contains("builtin.file"), can_read);
            let caller = crate::kj::test_helpers::performer_caller(&f._kj, f.context);
            let edit = f._kj.dispatch(&crate::kj::test_helpers::argv(&["tool", "show", "edit"]), &caller).await;
            assert_eq!(edit.is_ok(), can_write, "{edit:?}");
        }
    }

    #[tokio::test]
    async fn project_without_provider_keeps_installed_hooks_in_the_rc_tree() {
        let f = board_only_project().await;
        let rc = tempfile::tempdir().unwrap();
        let root = kaijutsu_types::paths::RC_ROOT;
        assert!(f.kernel.mount(root, crate::vfs::LocalBackend::new(rc.path())).await);
        {
            let db = f.kernel.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: f.context, cwd: Some(kaijutsu_types::paths::CONFIG_ROOT.into()), updated_at: 0,
            }).unwrap();
            db.set_context_env(f.context, "PROJECT_MARKER", "fixture").unwrap();
        }
        let inv = &f.caller.inv;
        let hook = EmbeddedKaish::for_context(&f._kj, "hook", ShellIdentity {
            requester: inv.principal_id, performer: inv.actor_id, reviewer: inv.reviewer_id,
            context: f.context, session: inv.session_id,
        }, ShellPolicy::Hook, ShellCwd::Context, None, Arc::new(crate::runtime::synthesis::NoopBlockSource)).await.unwrap();
        assert_eq!(hook.cwd().await, std::path::Path::new(root));
        assert!(hook.get_var("PROJECT_MARKER").await.is_none());
    }

    #[tokio::test]
    async fn project_without_provider_keeps_kj_but_never_a_local_shell() {
        let mut f = board_only_project().await;
        let read_only = |command: &str| {
            let mut call = params("builtin.shell_readonly", "shell_readonly");
            call.arguments = json!({"command": command});
            call
        };
        let broker = f.kernel.broker();
        let info = broker.call_tool(read_only("kj context info ."), &f.caller, CancellationToken::new()).await.unwrap();
        assert!(!info.is_error, "a kernel read does not need a project provider: {info:?}");
        let result = broker.call_tool(read_only("pwd"), &f.caller, CancellationToken::new()).await;
        assert!(result.as_ref().is_err_and(|e| e.to_string().contains("project"))
            || result.as_ref().is_ok_and(|r| r.is_error && format!("{r:?}").contains("project")),
            "board-only project reached a local shell: {result:?}");
        assert!(matches!(f.jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        assert_eq!(f.asks(), 0);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ProjectPickup {
        Intact, Revoke, Move, ChangeEnv, LoseExec, LoseEvidence,
    }

    async fn project_approval_pickup(change: ProjectPickup, background: bool) {
        project_pickup_with_origin(change, background, approval_ledger::types::Origin::Hook).await;
    }

    async fn project_pickup_with_origin(change: ProjectPickup, background: bool, origin: approval_ledger::types::Origin) {
        let mut f = ProjectFileFixture::new("project-builder", 7).await;
        let kernel = &f.kernel;
        kernel.blocks().ensure_loaded(f.context).unwrap();
        kernel.kernel_db().lock().set_context_env(f.context, "TARGET", "fixture").unwrap();
        let hook = origin == approval_ledger::types::Origin::Hook;
        if hook {
            f.caller.publishes_pair = true;
            push_shell_write_hook(kernel.broker(), "project-build", HookAction::Ask(AskSpec { description: None })).await;
        }
        kernel.start_approval_delivery().unwrap();
        let source = "fixture-build $TARGET";
        let mut call = kernel_shell_call(source);
        call.arguments["run_in_background"] = json!(background);
        let result = tokio::time::timeout(Duration::from_secs(5),
            kernel.broker().call_tool(call, &f.caller, CancellationToken::new()),
        ).await.expect("the project call must return while awaiting approval");
        let ask = {
            let db = kernel.kernel_db().lock();
            let asks = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
            assert_eq!(asks.len(), 1, "{result:?}");
            assert_eq!(asks[0].origin, origin);
            assert_eq!(asks[0].exec_source.as_deref(), Some(source));
            asks[0].request_id.clone()
        };
        let original = if hook {
            assert!(result.as_ref().is_err_and(|e| e.is_refusal(RefusalKind::Pending)), "{result:?}");
            crate::runtime::tool_command::create_operation(kernel, &f.caller, source, Some(&ask)).unwrap()
        } else {
            let waiting: kaijutsu_types::shell_envelope::ShellEnvelope = serde_json::from_value(
                result.unwrap().structured.expect("shell gate receipt"),
            ).unwrap();
            let state = kernel.shell_operations().get_by_ask(&ask, f.context).unwrap().unwrap();
            assert_eq!(waiting.operation_id.as_deref(), Some(state.receipt.operation_id.as_str()));
            assert!(state.completed_at.is_none());
            state.receipt
        };
        assert!(matches!(f.jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        {
            // Hold the same guard the delivery worker needs. The decision is
            // durable before the change, but pickup cannot race ahead of it.
            let db = kernel.kernel_db().lock();
            assert_eq!(answer_pending_ask_in(&db, true), ask);
            assert_eq!(db.get_approval(&ask).unwrap().unwrap().status, crate::ApprovalStatus::Allowed);
            assert!(!db.ask_redeemed(&ask).unwrap());
            match change {
                ProjectPickup::Intact => {}
                ProjectPickup::Revoke => {
                    assert_eq!(db.conn_for_ledger().execute("DELETE FROM workspace_project_use WHERE grant_id = ?1",
                        [f.grant_id.as_bytes().as_slice()]).unwrap(), 1);
                    assert!(db.project_access(f.context).is_err());
                }
                ProjectPickup::Move => db.set_execution_rel_cwd(f.context, "other").unwrap(),
                ProjectPickup::ChangeEnv => db.set_context_env(f.context, "TARGET", "changed").unwrap(),
                ProjectPickup::LoseExec => {
                    db.add_binding_revocation(f.context, "exec").unwrap();
                    assert!(!db.get_context_binding(f.context).unwrap().unwrap().allows(&Capability::Exec));
                }
                ProjectPickup::LoseEvidence => {
                    db.conn_for_ledger().execute("DELETE FROM approval_env WHERE request_id = ?1 AND name = 'kj.remote:project'",
                        [&ask]).unwrap();
                }
            }
        }
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        if change == ProjectPickup::Intact {
            let request = respond_to_remote_shell(&mut f.jobs).await;
            assert_eq!(request.op_id, original.operation_id);
            assert_eq!(request.program, source);
            assert_eq!(request.cwd, "checkout");
            assert_eq!(request.background, background);
            assert!(!request.read_only);
            assert!(request.env.iter().any(|v| v.name == "TARGET" && v.value == "fixture"));
        }
        let settled = tokio::select! {
            job = f.jobs.recv() => panic!("unexpected launch after {change:?}, provider connected: {}", job.is_some()),
            settled = wait_for_settled_ask(kernel, &ask, f.context) => settled,
        };
        assert_eq!(settled.receipt.operation_id, original.operation_id);
        assert_eq!(settled.receipt.command_block_id, original.command_block_id);
        assert_eq!(settled.receipt.output_block_id, original.output_block_id);
        let envelope = settled.envelope.expect("terminal receipt");
        if change == ProjectPickup::Intact {
            assert_eq!(envelope.exit_code, Some(0));
        } else {
            assert!(envelope.is_error() && envelope.exit_code.is_none(), "{change:?}: {envelope:?}");
        }
        assert!(kernel.kernel_db().lock().ask_redeemed(&ask).unwrap());
        assert_eq!(kernel.kernel_db().lock().get_approval(&ask).unwrap().unwrap().status, crate::ApprovalStatus::Allowed);
        assert_eq!(f.asks(), 1, "settling the original operation must not open a replacement ask");
        if change == ProjectPickup::Revoke && !hook {
            let query = format!("kj wait --operation '{}' --brief --timeout 0", original.operation_id);
            let result = kernel.broker().call_tool(kernel_shell_call(&query), &f.caller, CancellationToken::new()).await.unwrap();
            let report: kaijutsu_types::shell_envelope::ShellEnvelope = serde_json::from_value(result.structured.unwrap()).unwrap();
            assert!(!report.is_error(), "the worker must still be able to inspect its receipt: {report:?}");
            let state = &report.data.unwrap()["state"];
            assert_eq!(state["receipt"]["ask_id"], ask);
            assert!(state["envelope"]["exit_code"].is_null());
            assert!(approval_ledger::ask::list_pending(kernel.kernel_db().lock().conn_for_ledger()).unwrap().is_empty());
        }
        assert!(matches!(f.jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn project_shell_gate_preserves_the_original_build_receipt_on_revocation() {
        for change in [ProjectPickup::Intact, ProjectPickup::Revoke] {
            project_pickup_with_origin(change, true, approval_ledger::types::Origin::ShellGate).await;
        }
    }

    #[tokio::test]
    async fn project_pickup_runs_the_approved_operation_once() {
        for background in [false, true] {
            project_approval_pickup(ProjectPickup::Intact, background).await;
        }
    }

    #[tokio::test]
    async fn project_pickup_settles_revoked_build_without_launch() {
        project_approval_pickup(ProjectPickup::Revoke, true).await;
    }

    #[tokio::test]
    async fn project_pickup_refuses_changed_directory() {
        project_approval_pickup(ProjectPickup::Move, false).await;
    }

    #[tokio::test]
    async fn project_pickup_refuses_changed_named_variable() {
        project_approval_pickup(ProjectPickup::ChangeEnv, true).await;
    }

    #[tokio::test]
    async fn project_pickup_refuses_revoked_exec_capability() {
        project_approval_pickup(ProjectPickup::LoseExec, false).await;
    }

    #[tokio::test]
    async fn project_pickup_requires_recorded_project_admission() {
        project_approval_pickup(ProjectPickup::LoseEvidence, true).await;
    }

    #[tokio::test]
    async fn approved_remote_shell_preserves_reply_metadata_and_timeout_status() {
        use kaijutsu_types::kaishd::{RunOutcome, Termination};
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
        let (broker, kernel, _kj, ctx, context, _gate_dir, _auth_dir, _info, mut jobs) =
            setup_remote_shell_test("remote-reply-parity", "[global]\nallow = [\"pwd\"]\n").await;
        let rich_outcome = |req: &kaijutsu_types::kaishd::RunKaishRequest| RunOutcome {
            exit_code: 124,
            termination: Termination::TimedOut,
            stdout: b"partial\n".to_vec(),
            stderr: b"timed out\n".to_vec(),
            data_json: Some(r#"{"ok":true,"n":42}"#.into()),
            content_type: Some("application/json".into()),
            cwd: req.cwd.clone(),
            truncated: true,
            duration_us: 45_000,
            source_head: None,
        };

        let (direct_res, _direct_req) = tokio::join!(
            broker.call_tool(kernel_shell_call("pwd"), &ctx, CancellationToken::new()),
            respond_to_remote_shell_with(&mut jobs, rich_outcome),
        );
        let direct_env: ShellEnvelope = serde_json::from_value(
            direct_res.unwrap().structured.expect("direct structured envelope"),
        ).unwrap();

        let _pending = broker.call_tool(kernel_shell_call("echo timed-rich"), &ctx, CancellationToken::new()).await;
        let request_id = approve_single_pending_ask(&kernel).await;
        let _approved_req = respond_to_remote_shell_with(&mut jobs, rich_outcome).await;
        let state = wait_for_settled_ask(&kernel, &request_id, context).await;
        let approved_env = state.envelope.expect("approved completion envelope");

        kernel.shutdown_runtime_worker().await.unwrap();

        assert_eq!(direct_env.status, ShellStatus::Timeout);
        assert_eq!(approved_env.status, direct_env.status, "timeout status lost on approved pickup");
        assert_eq!(approved_env.exit_code, direct_env.exit_code);
        assert_eq!(approved_env.stdout, direct_env.stdout);
        assert_eq!(approved_env.stderr, direct_env.stderr);
        assert_eq!(approved_env.data, direct_env.data, "JSON data lost on approved pickup");
        assert_eq!(approved_env.content_type, direct_env.content_type, "content_type lost on approved pickup");
        assert_eq!(approved_env.did_spill, direct_env.did_spill, "truncated/did_spill lost on approved pickup");
        assert_eq!(approved_env.elapsed_ms, direct_env.elapsed_ms, "provider duration lost on approved pickup");
    }

    #[tokio::test]
    async fn approved_remote_shell_updates_cwd_only_for_current_writable_foreground_requests() {
        use kaijutsu_types::kaishd::{RunOutcome, Termination};
        let (broker, kernel, _kj, ctx, context, _gate_dir, _auth_dir, _info, mut jobs) =
            setup_remote_shell_test("remote-cwd-update", "[global]\nallow = [\"pwd\"]\n").await;
        let make_outcome = |cwd: &str| RunOutcome {
            exit_code: 0,
            termination: Termination::Normal,
            stdout: Vec::new(),
            stderr: Vec::new(),
            data_json: None,
            content_type: None,
            cwd: cwd.into(),
            truncated: false,
            duration_us: 5_000,
            source_head: None,
        };

        // 1. Writable foreground request updates cwd when binding and rel_cwd are still current.
        let _pending = broker.call_tool(kernel_shell_call("cd sub && echo moved"), &ctx, CancellationToken::new()).await;
        let req_id = approve_single_pending_ask(&kernel).await;
        let _ = respond_to_remote_shell_with(&mut jobs, |_| make_outcome("checkout/sub")).await;
        let state = wait_for_settled_ask(&kernel, &req_id, context).await;
        assert_eq!(kernel.kernel_db().lock().execution_rel_cwd(context).unwrap().as_deref(), Some("checkout/sub"));
        assert_eq!(state.envelope.unwrap().cwd.as_deref(), Some("/work/provider/checkout/sub"));

        // 2. Background request never updates cwd.
        let mut bg_call = kernel_shell_call("cd bg && echo moved");
        bg_call.arguments["run_in_background"] = json!(true);
        let _pending = broker.call_tool(bg_call, &ctx, CancellationToken::new()).await;
        let req_id = approve_single_pending_ask(&kernel).await;
        let _ = respond_to_remote_shell_with(&mut jobs, |_| make_outcome("checkout/bg")).await;
        let state = wait_for_settled_ask(&kernel, &req_id, context).await;
        assert_eq!(kernel.kernel_db().lock().execution_rel_cwd(context).unwrap().as_deref(), Some("checkout/sub"));
        assert_eq!(state.envelope.unwrap().cwd, None);

        // 3. Stale foreground request (rel_cwd moved before completion) never updates cwd.
        let _pending = broker.call_tool(kernel_shell_call("cd stale && echo moved"), &ctx, CancellationToken::new()).await;
        let req_id = approve_single_pending_ask(&kernel).await;
        let Some(crate::execution::ProviderCommand::RunKaish { request, reply }) =
            tokio::time::timeout(Duration::from_secs(5), jobs.recv()).await.expect("no stale launch")
        else {
            panic!("expected RunKaish request");
        };
        kernel.kernel_db().lock().set_execution_rel_cwd(context, "moved").unwrap();
        reply.send(Ok(kaijutsu_types::kaishd::RunKaishReply::Completed(make_outcome("checkout/stale")))).unwrap();
        assert_eq!(request.cwd, "checkout/sub");
        let state = wait_for_settled_ask(&kernel, &req_id, context).await;
        assert_eq!(kernel.kernel_db().lock().execution_rel_cwd(context).unwrap().as_deref(), Some("moved"));
        assert_eq!(state.envelope.unwrap().cwd, None);

        // 4. Direct read-only request never updates cwd (read-only bound calls bypass PreCall hooks).
        let ro_call = KernelCallParams {
            instance: InstanceId::new("builtin.shell_readonly"),
            tool: "shell_readonly".into(),
            arguments: json!({"command": "cd ro && echo moved"}),
        };
        let (ro_res, _ro_req) = tokio::join!(
            broker.call_tool(ro_call, &ctx, CancellationToken::new()),
            respond_to_remote_shell_with(&mut jobs, |_| make_outcome("moved/ro")),
        );
        let ro_env: kaijutsu_types::shell_envelope::ShellEnvelope = serde_json::from_value(
            ro_res.unwrap().structured.expect("readonly structured envelope"),
        ).unwrap();
        assert_eq!(kernel.kernel_db().lock().execution_rel_cwd(context).unwrap().as_deref(), Some("moved"));
        assert_eq!(ro_env.cwd, None);

        // 5. Approved read-only request never updates cwd either.
        let ro_receipt = kernel.blocks().start_shell_operation(crate::shell_operations::ShellOperationStart {
            notify: false,
            issuing_epoch: None,
            context,
            principal: ctx.inv.principal_id,
            actor: ctx.inv.actor_id,
            source: "cd ro-approved",
            tool: "shell_readonly",
            input: json!({"command": "cd ro-approved"}),
            kind: kaijutsu_types::ToolKind::Shell,
            role: kaijutsu_types::Role::Model,
            excluded: false,
            status: kaijutsu_types::Status::Running,
            ask: None,
        }).unwrap();
        let submission = crate::runtime::remote_run::RemoteSubmission::capture(&kernel.kernel_db().lock(), context)
            .unwrap()
            .unwrap();
        let mode = crate::runtime::remote_run::RemoteRequestMode::Foreground {
            timeout_ms: std::num::NonZeroU64::new(1_000).unwrap(),
        };
        let (ro_approved, _ro_approved_req) = tokio::join!(
            crate::runtime::remote_run::run_approved(
                &kernel, &ro_receipt, &submission, "cd ro-approved", None, true, mode, CancellationToken::new(),
                ctx.inv.actor_id, None,
            ),
            respond_to_remote_shell_with(&mut jobs, |_| make_outcome("moved/ro-approved")),
        );
        let ro_approved_env = ro_approved.unwrap().envelope();
        assert_eq!(kernel.kernel_db().lock().execution_rel_cwd(context).unwrap().as_deref(), Some("moved"));
        assert_eq!(ro_approved_env.cwd, None);

        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Allow the one pending ask, let the approval worker run its command, and
    /// return the ask with the notice the context received.
    ///
    /// The worker starts first: it treats an answer that is already recorded
    /// when it starts as one from an earlier kernel run, and never delivers it.
    async fn allow_and_read_notice(kernel: &Arc<crate::Kernel>, context: ContextId) -> (String, String) {
        use crate::runtime::completion_notice::{self, Source};
        kernel.start_approval_delivery().unwrap();
        let request = answer_pending_ask(kernel.kernel_db().clone(), true);
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        let key = Source::Approval(request.clone());
        let delivered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notice = completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap();
                if let Some(notice) = notice {
                    assert!(notice.suppressed.is_none(), "the notice was suppressed: {:?}", notice.suppressed);
                    if let Some(block) = notice.block { break block; }
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await;
        let operation = kernel.shell_operations().get_by_ask(&request, context).unwrap();
        let Ok(block) = delivered else {
            let db = kernel.kernel_db().lock();
            let notice = match completion_notice::read(&db, &key).unwrap() {
                None => "never reserved".to_string(),
                Some(notice) => format!("reserved but not delivered, message {:?}", notice.message),
            };
            panic!("no notice block for ask {request}: notice {notice}; redeemed {}; pair expected {}, ready {}; \
                context state {:?}; operation {:?}",
                db.ask_redeemed(&request).unwrap(), db.approval_pair_expected(&request).unwrap(),
                db.approval_pair_ready(&request).unwrap(),
                db.get_context(context).unwrap().map(|row| row.context_state),
                operation.map(|operation| (operation.receipt.operation_id, operation.completed_at, operation.envelope)));
        };
        // A notice is also sent when the command could not run, so check that it did.
        let envelope = operation.expect("the allowed ask has no receipt").envelope.expect("the allowed command did not settle");
        assert_eq!(envelope.exit_code, Some(0), "the allowed command did not run cleanly: {envelope:?}");
        let notice = kernel.blocks().get_block_snapshot(context, &block).unwrap().unwrap().content;
        (request, notice)
    }

    /// A caller that publishes no pair has nowhere to record a metadata-only
    /// wake when a PreCall hook asks first. Either no executable ask opens, or
    /// its receipt keeps the wake and the notice omits source and output.
    #[tokio::test]
    async fn an_unowned_background_hook_ask_cannot_lose_a_metadata_only_wake() {
        use crate::runtime::completion_notice::{WakeOnCompletion, wake_on_completion};
        let (_broker, kernel, _kj, ctx, answer, _auth_dir) =
            background_call_under_a_hook("unowned-wake-true", "echo notice-canary", Some(true), false).await;
        let context = ctx.inv.context_id.unwrap();
        let asks = kernel.kernel_db().lock().list_unresolved_asks().unwrap();
        if asks.is_empty() {
            assert!(answer.as_ref().map_or(true, |result| result.is_error), "no ask opened, so the call must be refused: {answer:?}");
            assert!(approval_ledger::ask::list_history(kernel.kernel_db().lock().conn_for_ledger(), 10).unwrap().is_empty());
            assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty(), "a refused call left a receipt");
        } else {
            assert_eq!(asks.len(), 1, "{asks:?}");
            let (request, notice) = allow_and_read_notice(&kernel, context).await;
            assert!(!notice.contains("notice-canary"), "a metadata-only wake copied source or output: {notice}");
            let operation = kernel.shell_operations().get_by_ask(&request, context).unwrap().expect("the ask has no receipt");
            assert_eq!(wake_on_completion(&kernel.kernel_db().lock(), &operation.receipt.operation_id).unwrap(), WakeOnCompletion::True);
            assert!(notice.contains(&operation.receipt.operation_id), "{notice}");
        }
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A command that does not parse cannot run, so its ask stores nothing to
    /// run and leaves no receipt, whatever wake the call names.
    #[tokio::test]
    async fn a_hook_ask_about_an_unparseable_command_stores_nothing_to_run() {
        for (name, wake) in [("unparsed-omitted", None), ("unparsed-false", Some(false)), ("unparsed-true", Some(true))] {
            let (_broker, kernel, _kj, ctx, answer, _auth_dir) =
                background_call_under_a_hook(name, UNPARSEABLE, wake, false).await;
            assert!(answer.as_ref().map_or(true, |result| result.is_error), "{name}: {answer:?}");
            let asks = kernel.kernel_db().lock().list_unresolved_asks().unwrap();
            assert!(asks.iter().all(|ask| ask.exec_source.is_none()), "{name}: {asks:?}");
            assert!(kernel.shell_operations().list_for_context(ctx.inv.context_id.unwrap()).unwrap().is_empty(), "{name}");
        }
    }

    const UNPARSEABLE: &str = "echo notice-canary ${";

    /// A metadata-only wake stays metadata-only when the command does not
    /// parse: either no ask opens, or its answer does not quote the command.
    #[tokio::test]
    async fn an_unparseable_background_hook_ask_keeps_a_metadata_only_wake() {
        assert!(kaish_kernel::plan_program(UNPARSEABLE).is_err());
        let (_broker, kernel, _kj, ctx, answer, _auth_dir) =
            background_call_under_a_hook("unparsed-wake-true", UNPARSEABLE, Some(true), false).await;
        let context = ctx.inv.context_id.unwrap();
        if kernel.kernel_db().lock().list_unresolved_asks().unwrap().is_empty() {
            assert!(answer.as_ref().map_or(true, |result| result.is_error), "no ask opened, so the call must be refused: {answer:?}");
        } else {
            kernel.start_approval_delivery().unwrap();
            answer_pending_ask(kernel.kernel_db().clone(), true);
            crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
            let told = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let blocks = kernel.blocks().block_snapshots(context).unwrap();
                    if !blocks.is_empty() { break blocks; }
                    sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("the answer reached nobody");
            assert!(told.iter().all(|block| !block.content.contains("notice-canary")),
                "a metadata-only wake quoted its command: {:?}", told.iter().map(|block| &block.content).collect::<Vec<_>>());
        }
        assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Another server's `shell` runs on that server. Its approval waits for the
    /// caller's retry, and the kernel's own shell never runs the command.
    #[tokio::test]
    async fn an_approved_external_shell_call_runs_on_its_own_server() {
        let (broker, kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("external-shell", "[global]\nallow = [\"svc:shell\"]\n").await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let svc = MockServer::new("svc").with_tool("shell").on_call(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(KernelToolResult::text("external")) }
        });
        broker.register_silently(Arc::new(svc), InstancePolicy::default()).await.unwrap();
        let ctx = approval_call_context(&kj, "external-shell");
        push_shell_write_hook(&broker, "external-review", HookAction::Ask(AskSpec { description: Some("Review this call".into()) })).await;
        let call = || shell_write_call("echo external");
        let pending = broker.call_tool(call(), &ctx, CancellationToken::new()).await.unwrap_err();
        assert!(pending.is_refusal(RefusalKind::Pending), "{pending:?}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "the server ran before its approval");

        answer_pending_ask(kernel.kernel_db().clone(), true);
        let retried = broker.call_tool(call(), &ctx, CancellationToken::new()).await;
        assert!(retried.as_ref().is_ok_and(|result| !result.is_error), "the approval must authorize the retry: {retried:?}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(kernel.shell_operations().list_for_context(ctx.inv.context_id.unwrap()).unwrap().is_empty());
    }

    /// The gate policy judges kaish, so it covers the kernel's shells alone.
    /// Another server's `shell` runs its own language: a command the policy
    /// would allow still reaches the `PreCall` hooks.
    #[tokio::test]
    async fn an_external_shell_cannot_skip_pre_call_hooks_on_the_gate_policy() {
        let (broker, _kernel, kj, _dir) =
            wired_kaish_broker_with_gate_toml("external-shell-allow-tier", "[global]\nallow = [\"rg\"]\n").await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for tool in ["shell", "shell_readonly"] {
            let seen = calls.clone();
            let instance = format!("svc.{tool}");
            let svc = MockServer::new(&instance).with_tool(tool).on_call(move |_| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(KernelToolResult::text("external")) }
            });
            broker.register_silently(Arc::new(svc), InstancePolicy::default()).await.unwrap();
        }
        let ctx = approval_call_context(&kj, "external-shell-allow-tier");
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId("no-external".into()),
            match_instance: Some(GlobPattern("svc.*".into())),
            match_tool: None,
            match_context: None,
            match_principal: None,
            kaish_script_id: None,
            action: HookAction::Deny("not here".into()),
            priority: 0,
        });

        for tool in ["shell", "shell_readonly"] {
            let mut call = params(&format!("svc.{tool}"), tool);
            call.arguments = json!({"command": "rg needle"});
            let answer = broker.call_tool(call, &ctx, CancellationToken::new()).await;
            assert!(
                answer.as_ref().is_err_and(|error| error.is_refusal_from(RefusalKind::Denied, "no-external")),
                "{tool}: the hook must win, got {answer:?}"
            );
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The gate policy's refusals cover any server's `shell` and
    /// `shell_readonly`: a deny tier, a person's remembered deny, and a
    /// gate.toml that cannot be used.
    #[tokio::test]
    async fn the_gate_policy_refuses_an_external_shell() {
        for (case, toml, command) in [
            ("external-deny-tier", "[global]\ndeny = [\"dd\"]\n", "dd if=/dev/zero"),
            ("external-remembered-deny", "", "git fetch origin"),
            ("external-broken-toml", "[global]\nallow = [\"kj nope\"]\n", "rg needle"),
        ] {
            let (broker, _kernel, kj, _dir) = wired_kaish_broker_with_gate_toml(case, toml).await;
            let ctx = approval_call_context(&kj, case);
            if case == "external-remembered-deny" {
                teach_rule(&kj, &ctx, command, false, false).await;
            }
            for tool in ["shell", "shell_readonly"] {
                let instance = format!("svc.{tool}");
                let svc = Arc::new(MockServer::new(&instance).with_tool(tool));
                broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
                let mut call = params(&instance, tool);
                call.arguments = json!({ "command": command });
                let answer = broker.call_tool(call, &ctx, CancellationToken::new()).await;
                let kind = if case == "external-broken-toml" { RefusalKind::GateUnavailable } else { RefusalKind::Denied };
                assert!(
                    answer.as_ref().is_err_and(|error| error.is_refusal(kind)),
                    "{case} {tool}: {answer:?}"
                );
            }
        }
    }

    /// A hook asks about a call to the kernel's own shells only if the shell
    /// would accept its arguments. Another server's `shell` checks its own.
    #[tokio::test]
    async fn a_hook_ask_checks_builtin_shell_arguments_first() {
        let (broker, kernel, kj) = wired_kaish_broker("hook-ask-arguments").await;
        kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
            .await.unwrap();
        broker.register_silently(Arc::new(MockServer::new("svc").with_tool("shell")), InstancePolicy::default()).await.unwrap();
        let ctx = approval_call_context(&kj, "hook-ask-arguments");
        let _auth_dir = grant_shell_authority_for_test(&kernel, &broker, &ctx, "hook-ask-arguments").await;
        broker.hooks().write().await.pre_call.entries.push(ask_entry("review-all", None));
        let send = async |instance: &str, tool: &str, arguments: serde_json::Value| {
            let mut call = params(instance, tool);
            call.arguments = arguments;
            broker.call_tool(call, &ctx, CancellationToken::new()).await.expect_err("the hook allows nothing by itself")
        };
        let asks = || kernel.kernel_db().lock().list_unresolved_asks().unwrap();
        for (instance, tool) in [("builtin.shell", "shell"), ("builtin.shell_readonly", "shell_readonly")] {
            for arguments in [
                json!({"command": 1}),
                json!({"command": "echo x", "run_in_background": "true"}),
                json!({"command": "echo x", "wake_on_completion": true}),
                json!({"command": "echo x", "unknown": true}),
            ] {
                let error = send(instance, tool, arguments.clone()).await;
                assert!(matches!(error, McpError::InvalidParams(_)), "{tool} {arguments}: {error:?}");
            }
            let error = send(instance, tool, json!({"command": "echo x", "run_in_background": true, "wake_on_completion": true})).await;
            assert!(error.is_refusal(RefusalKind::GateUnavailable), "{tool}: {error:?}");
            assert!(error.to_string().contains("wake_on_completion"), "{tool}: {error}");
            assert!(asks().is_empty(), "{tool}: a refused call opened an ask");
        }
        let error = send("svc", "shell", json!({"command": "echo x", "wake_on_completion": "true"})).await;
        assert!(error.is_refusal(RefusalKind::Pending), "{error:?}");
        assert_eq!(asks().len(), 1);
    }

    /// Without a metadata-only wake, the same call still opens an ask, runs
    /// once allowed, and reports its output.
    #[tokio::test]
    async fn an_unowned_background_hook_ask_keeps_the_output_notice_without_a_wake() {
        for (name, wake) in [("unowned-wake-omitted", None), ("unowned-wake-false", Some(false))] {
            let (_broker, kernel, _kj, ctx, answer, _auth_dir) = background_call_under_a_hook(name, "echo notice-canary", wake, false).await;
            assert_eq!(kernel.kernel_db().lock().list_unresolved_asks().unwrap().len(), 1, "{name}: {answer:?}");
            let (_, notice) = allow_and_read_notice(&kernel, ctx.inv.context_id.unwrap()).await;
            assert!(notice.contains("notice-canary"), "{name}: {notice}");
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    /// A caller that publishes its pair keeps the wake: the ask waits for the
    /// receipt, and the notice names the operation without source or output.
    #[tokio::test]
    async fn an_owned_background_hook_ask_keeps_a_metadata_only_wake() {
        use crate::runtime::{completion_notice::WakeOnCompletion, tool_command::create_operation_with_wake};
        let (_broker, kernel, _kj, ctx, answer, _auth_dir) =
            background_call_under_a_hook("owned-wake-true", "echo notice-canary", Some(true), true).await;
        assert!(answer.as_ref().is_err_and(|error| error.is_refusal(RefusalKind::Pending)), "{answer:?}");
        let request = {
            let db = kernel.kernel_db().lock();
            let asks = db.list_unresolved_asks().unwrap();
            assert_eq!(asks.len(), 1, "{asks:?}");
            assert!(!db.approval_pair_ready(&asks[0].request_id).unwrap(), "the ask must wait for its receipt");
            asks[0].request_id.clone()
        };
        // Publish the receipt as the owning caller does.
        let receipt = create_operation_with_wake(&kernel, &ctx, "echo notice-canary", Some(&request), WakeOnCompletion::True).unwrap();
        assert!(kernel.kernel_db().lock().approval_pair_ready(&request).unwrap(), "the receipt must release the ask");
        let (allowed, notice) = allow_and_read_notice(&kernel, ctx.inv.context_id.unwrap()).await;
        assert_eq!(allowed, request);
        assert!(notice.contains(&request) && notice.contains(&receipt.operation_id), "{notice}");
        assert!(!notice.contains("notice-canary"), "{notice}");
        kernel.shutdown_runtime_worker().await.unwrap();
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
        caller.inv.principal_id = ctx.inv.principal_id;
        caller.inv.actor_id = ctx.inv.actor_id;
        caller.inv.reviewer_id = ctx.inv.reviewer_id;
        caller.inv.context_id = ctx.inv.context_id;
        let spec = crate::kj::shell_gate::build_shell_gate_spec(command).unwrap();
        let asked = crate::kj::gate::run_gate(kj.kernel(), &caller, spec, kj.kernel().ledger_flows(),
            &crate::kj::gate_policy::no_config()).await;
        let id = asked.ask.expect("an uncovered command asks").request_id;
        let reviewer = crate::kj::test_helpers::test_caller().with_actor(ctx.inv.reviewer_id.unwrap(), None);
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
        let svc = Arc::new(MockServer::new("builtin.test_shell").with_tool("shell"));
        broker.register_silently(svc, InstancePolicy::default()).await.unwrap();
        let call = |cmd: &str| {
            let mut p = params("builtin.test_shell", "shell");
            p.arguments = serde_json::json!({ "command": cmd });
            p
        };

        let err = broker
            .call_tool(call("rg -n todo src"), &CallContext::test(), CancellationToken::new())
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
            .call_tool(call("rg -n todo src"), &known, CancellationToken::new())
            .await
            .expect("a known context reads [global]");
    }

    /// On the RPC shell paths, posture follows the actor's character sheet:
    /// an uncovered statement a live root character runs goes ahead, and one
    /// from any other actor asks, as it would on the `shell` tool. A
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

        db.lock().retire_character(ctx.inv.actor_id, 1).unwrap();
        asks(broker.shell_pre_call_hooks("touch third.txt", &ctx, &CancellationToken::new()).await, "retired root");
    }

    /// Give `ctx`'s actor a live root character sheet: a person's hands.
    fn seat_a_root(kj: &crate::kj::KjDispatcher, ctx: &CallContext) {
        let db = kj.kernel_db();
        let db = db.lock();
        match db.get_character(ctx.inv.actor_id).unwrap() {
            Some(_) => db.update_character_root(ctx.inv.actor_id, true).unwrap(),
            None => db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: ctx.inv.actor_id, name: format!("root-{}", ctx.inv.actor_id), created_at: 0,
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
        assert!(text.contains("gate.toml") && text.contains("kj config reset 'gate.toml'"), "{text}");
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
        let (broker, _kernel, kj) = wired_kaish_broker("post-call-result-success").await;
        let ctx = approval_call_context(&kj, "post-call-result-success");

        let svc = Arc::new(MockServer::new("builtin.test_svc").with_tool("t"));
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
                params("builtin.test_svc", "t"),
                &ctx,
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
        let (broker, _kernel, kj) = wired_kaish_broker("post-call-result-error").await;
        let ctx = approval_call_context(&kj, "post-call-result-error");

        let svc = Arc::new(
            MockServer::new("builtin.test_svc").with_tool("t").on_call(|_p| async {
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
                params("builtin.test_svc", "t"),
                &ctx,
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
        let (broker, _kernel, kj) = wired_kaish_broker("on-error-error-var").await;
        let ctx = approval_call_context(&kj, "on-error-error-var");

        let svc = Arc::new(
            MockServer::new("builtin.test_svc").with_tool("t").on_call(|_p| async {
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
                params("builtin.test_svc", "t"),
                &ctx,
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

    // ── binding_checked ────────────────────────────────────────────────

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

    /// A real DB read failure surfaces as `BindingUnavailable` instead of collapsing to deny-all.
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
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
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

    /// Kernel DB holding one live context for binding tests.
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
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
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

    fn answer_pending_ask(
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        allow: bool,
    ) -> String {
        answer_pending_ask_in(&db.lock(), allow)
    }

    fn answer_pending_ask_in(db: &crate::KernelDb, allow: bool) -> String {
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

    #[tokio::test]
    async fn a_hook_ask_answered_allow_lets_the_call_proceed() {
        let (broker, d) =
            wired_hook_ask_broker("ask-allow", kaijutsu_types::TimeoutPolicy::default()).await;
        let server = Arc::new(MockServer::new("builtin.test_svc").with_tool("t"));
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
            .call_tool(params("builtin.test_svc", "t"), &cc, CancellationToken::new())
            .await
            .expect_err("an uncovered ask must escalate and return immediately, nothing run");
        assert!(
            pending.is_refusal(RefusalKind::Pending),
            "expected GatePending, got {pending:?}"
        );

        answer_pending_ask(d.kernel_db().clone(), true);

        let ok = broker
            .call_tool(params("builtin.test_svc", "t"), &cc, CancellationToken::new())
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

    #[tokio::test]
    async fn a_hook_ask_ledger_row_carries_context_hook_instance_and_tool() {
        use crate::vfs::VfsOps as _;
        let (broker, d) =
            wired_hook_ask_broker("ask-row", kaijutsu_types::TimeoutPolicy::default()).await;
        d.kernel()
            .mount(
                kaijutsu_types::paths::CONFIG_ROOT,
                crate::vfs::backends::MemoryBackend::new(),
            )
            .await;
        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new("/config/kernel/gate.toml"),
                b"[global]\nallow = [\"svc:t\"]\n",
            )
            .await
            .unwrap();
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
        let target_ctx = ctx.inv.context_id.unwrap();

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
