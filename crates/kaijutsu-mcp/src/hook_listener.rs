//! Unix socket listener for hook events.
//!
//! The MCP process opens a Unix socket as a secondary listener. Adapter
//! scripts (or `kaijutsu-mcp hook`) connect, send one JSON line, receive
//! one JSON response, and disconnect.
//!
//! The listener mirrors a session into its kaijutsu context. From hook
//! payloads it takes the user's prompts and the model's replies, nothing
//! else. An Antigravity session is mirrored whole from its log instead
//! (`log_mirror`), and its hooks only say to read it. On each event it:
//! 1. Refuses an event that names another session
//! 2. Binds the session (or subagent) to its context on first use, then
//!    authors blocks: into the local store, or through the kernel over RPC
//! 3. Checks for pending drift and injects it into the response

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, Status};
use kaijutsu_types::timeout::tiers;
use kaijutsu_kernel::SharedBlockStore;

use kaijutsu_client::AuthorBlock;

use crate::RemoteState;
use crate::log_mirror::{LogMirror, Sink, Target, cursor_of};
use kaijutsu_client::Mirrored;
use crate::mirror_queue::MirrorQueue;
use crate::session_log::AgyLog;
use crate::hook_types::{HookEvent, HookResponse, PingResponse};
use crate::session_binding::{BindError, Subagent};

/// Connect timeout for stale-socket sweep at startup.
const SWEEP_CONNECT_TIMEOUT: Duration = tiers::PROBE;

/// How long [`HookListener::bind_socket`] waits for a `Live`/`Unknown` socket path to clear.
const BIND_RETRY_WINDOW: Duration = Duration::from_secs(10);

/// Poll interval while `bind_socket` waits out a `Live`/`Unknown` path.
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// The subagent id every helper (a subagent event with no `agent_type`, such
/// as Claude Code's recaps and prompt suggestions) shares: one child context
/// per session holds all their replies.
const MISC_SUBAGENT: &str = "misc";

/// How long a `session.end` hook waits for its log's last read, inside the
/// hook's own budget.
const SESSION_END_READ_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long process exit waits for queued mirror writes and archives.
const MIRROR_DRAIN_TIMEOUT: Duration = tiers::HANDSHAKE;

/// What the listener has recorded of a typed subagent. Its context is
/// archived once both the reply and the prompt are in, in either order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentMirror {
    Open { prompt: bool, reply: bool },
    /// The context whose archive is queued.
    Closed(ContextId),
}

/// A subagent event with no agent type comes from a host helper, not from
/// a subagent the model started.
fn is_helper(event: &HookEvent) -> bool {
    event.agent_type.as_deref().is_none_or(|kind| kind.trim().is_empty())
}

/// Maximum size of a block's content created from hook events.
const DEFAULT_MAX_BLOCK_SIZE: usize = 4096;

/// Longest hook request line the socket accepts.
const MAX_HOOK_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Events the listener handles; anything else is answered with an error.
const KNOWN_HOOK_EVENTS: &[&str] = &[
    "ping",
    "session.start",
    "session.end",
    "prompt.submit",
    "tool.before",
    "tool.after",
    "tool.error",
    "agent.stop",
    "agent.compact",
    "file.edit",
    "subagent.start",
    "subagent.stop",
];

/// Timeout for `kj context archive` at process shutdown so a wedged kernel cannot hang exit.
const ARCHIVE_ON_SHUTDOWN_TIMEOUT: Duration = tiers::REQUEST;

/// Run hook work under `budget`, returning a permissive response with a
/// warning in `context` on overrun so the user's action is not blocked.
async fn with_hook_budget<F>(budget: Duration, event_name: &str, work: F) -> HookResponse
where
    F: std::future::Future<Output = HookResponse>,
{
    match tokio::time::timeout(budget, work).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(
                event = %event_name,
                ?budget,
                "hook path exceeded its budget — returning permissive response; \
                 this event's block may be missing or land late"
            );
            HookResponse::allow_with_context(format!(
                "kaijutsu: hook work exceeded {budget:?} and was cut short — this \
                 event may not have been recorded. The kernel is slow or \
                 mid-resync; your action was not blocked."
            ))
        }
    }
}

/// Hook listener — receives events over a Unix socket and writes kernel blocks.
pub struct HookListener {
    /// Local-mode block store (`None` in remote mode, which authors over RPC).
    local_store: Option<SharedBlockStore>,
    /// Fixed context ID for local mode.
    local_context_id: Option<ContextId>,
    /// Remote state: binds sessions and authors through the kernel (None in
    /// local mode).
    remote: Option<RemoteState>,
    /// Max content size per block.
    max_block_size: usize,
    /// The session this listener serves (from startup env or first hook event).
    session_id: Arc<Mutex<Option<String>>>,
    /// Shared hosting-agent name — bootstrapped from hook event `source` when
    /// startup detection could not identify the MCP host.
    agent_name: Arc<Mutex<Option<String>>>,
    /// The session whose `session.end` was recorded
    /// ([`should_record_session_end`]), not yet confirmed by process exit.
    /// Cleared by ANY later hook event (proof the session kept going) or
    /// consumed by [`Self::archive_if_session_ended`] at real shutdown. See
    /// that method's doc comment for why `session.end` alone must not
    /// archive.
    session_end_recorded: Mutex<Option<String>>,
    /// Resource subscription hub used to suppress hook drift injection when an
    /// active MCP `subscriptions/listen` stream already covers drift for the
    /// context.
    subscriptions: crate::subscriptions::SubscriptionHub,
    /// Typed subagents by `(session id, agent id)`, to close each one's
    /// context when its mirror is complete.
    subagents: Mutex<HashMap<(String, String), SubagentMirror>>,
    /// Blocks and archives on their way, off the hook path.
    queue: MirrorQueue,
    /// Cursors of the session logs being mirrored.
    logs: LogMirror,
}

/// Whether `incoming`, carried by a hook event named `event`, replaces the
/// current session id.
///
/// Only this host's hook events reach this listener (see
/// [`hook_client_socket_path`]), so an event-carried id is this host's. With
/// no id yet, the first one names the session. After that only
/// `session.start` renames it: `/clear` starts a new session id in the same
/// host process. The same id again is never an adoption, and an empty id
/// names no session.
pub fn should_adopt_session_id(current: Option<&str>, event: &str, incoming: &str) -> bool {
    if incoming.trim().is_empty() {
        return false;
    }
    match current {
        None => true,
        Some(cur) if cur == incoming => false,
        Some(_) => event == "session.start",
    }
}

/// Whether a `session.end` event should record this listener's joined
/// context as ended, pending confirmation by [`HookListener::
/// archive_if_session_ended`] that the process is really exiting.
/// `session.end` alone never archives (see that method's doc comment).
///
/// Requires the event's `session_id` to equal the stored one.
pub fn should_record_session_end(stored: Option<&str>, event_session_id: Option<&str>) -> bool {
    stored.is_some() && stored == event_session_id
}

/// Whether an event names a session other than the one this listener
/// serves. Such an event is refused before it writes anything. A listener
/// that has no session id yet, or an event that carries none (or an empty
/// one), is not a mismatch.
pub fn is_foreign_session(stored: Option<&str>, event_session_id: Option<&str>) -> bool {
    matches!((stored, event_session_id), (Some(s), Some(e)) if !e.trim().is_empty() && s != e)
}

impl HookListener {
    /// The host agent's name: the shared name, else the event's `source`.
    fn agent_name_for(&self, event: &HookEvent) -> String {
        self.agent_name
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| event.source.clone())
    }

    /// The session an event belongs to. An event with no session id and none
    /// stored cannot be bound, and says so.
    fn session_for(&self, event: &HookEvent) -> Result<String, BindError> {
        event
            .session_id
            .clone()
            .filter(|sid| !sid.trim().is_empty())
            .or_else(|| self.session_id.lock().ok().and_then(|g| g.clone()))
            .ok_or_else(|| BindError {
                message: format!("{} event carries no session id and none is known", event.event),
                ask_id: None,
            })
    }

    /// The context mirroring the event's session, bound on first use.
    /// Local mode has one fixed context.
    async fn bind_session(&self, event: &HookEvent) -> Result<ContextId, BindError> {
        if let Some(id) = self.local_context_id {
            return Ok(id);
        }
        let remote = self.remote.as_ref().expect("a listener is local or remote");
        let session_id = self.session_for(event)?;
        let recheck = event.event == "prompt.submit";
        let bound = remote.ensure_bound(&self.agent_name_for(event), &session_id, None, recheck).await?;
        Ok(bound.context_id)
    }

    /// The context mirroring a subagent of the event's session, bound on
    /// first use. Local mode has no children and writes to its one context.
    async fn bind_subagent(
        &self,
        event: &HookEvent,
        id: &str,
        kind: Option<&str>,
    ) -> Result<(ContextId, String), BindError> {
        if let Some(local) = self.local_context_id {
            return Ok((local, id.to_string()));
        }
        let remote = self.remote.as_ref().expect("a listener is local or remote");
        let session_id = self.session_for(event)?;
        let bound = remote
            .ensure_bound(&self.agent_name_for(event), &session_id, Some(Subagent { id, kind }), false)
            .await?;
        Ok((bound.context_id, bound.label))
    }

    /// The top-level context already bound for the stored session, without
    /// binding one.
    async fn current_context(&self) -> Option<ContextId> {
        if let Some(id) = self.local_context_id {
            return Some(id);
        }
        let remote = self.remote.as_ref()?;
        let session_id = self.session_id.lock().ok().and_then(|g| g.clone())?;
        let agent = self.agent_name.lock().ok().and_then(|g| g.clone())?;
        remote.bound(&agent, &session_id).await.map(|bound| bound.context_id)
    }

    /// The context whose drift this event may take. An event from the main
    /// agent takes the session's context. One from a subagent (Claude Code
    /// fires the parent's hooks for its tool calls) takes only that
    /// subagent's already-bound child, and nothing when none is bound.
    async fn drift_target(&self, event: &HookEvent) -> Option<ContextId> {
        let Some(principal) = event.principal_id.as_deref().filter(|p| !p.trim().is_empty()) else {
            return self.current_context().await;
        };
        // A helper (no agent type) shares the session's `misc` child.
        let id = if is_helper(event) { MISC_SUBAGENT } else { principal };
        let remote = self.remote.as_ref()?;
        let session_id = self.session_for(event).ok()?;
        remote
            .bound_subagent(&self.agent_name_for(event), &session_id, id)
            .await
            .map(|bound| bound.context_id)
    }

    /// Create a listener backed by a local-only store.
    pub fn local(store: SharedBlockStore, context_id: ContextId) -> Self {
        Self {
            local_store: Some(store),
            local_context_id: Some(context_id),
            remote: None,
            max_block_size: DEFAULT_MAX_BLOCK_SIZE,
            session_id: Arc::new(Mutex::new(None)),
            agent_name: Arc::new(Mutex::new(None)),
            session_end_recorded: Mutex::new(None),
            subscriptions: crate::subscriptions::SubscriptionHub::new(),
            subagents: Mutex::new(HashMap::new()),
            queue: MirrorQueue::default(),
            logs: LogMirror::default(),
        }
    }

    /// Attach a shared [`crate::subscriptions::SubscriptionHub`] to this listener.
    pub fn with_subscriptions(
        mut self,
        subscriptions: crate::subscriptions::SubscriptionHub,
    ) -> Self {
        self.subscriptions = subscriptions;
        self
    }

    /// Create a listener backed by a remote connection, sharing session and
    /// host-agent identity with the MCP tool surface.
    pub fn remote(
        remote: RemoteState,
        session_id: Arc<Mutex<Option<String>>>,
        agent_name: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let subscriptions = remote.subscriptions.clone();
        Self {
            local_store: None,
            local_context_id: None,
            remote: Some(remote),
            max_block_size: DEFAULT_MAX_BLOCK_SIZE,
            session_id,
            agent_name,
            session_end_recorded: Mutex::new(None),
            subscriptions,
            subagents: Mutex::new(HashMap::new()),
            queue: MirrorQueue::default(),
            logs: LogMirror::default(),
        }
    }

    /// Bind and start listening on a Unix socket, then serve forever.
    /// Convenience wrapper over [`Self::bind_socket`] + [`Self::serve`] for
    /// callers that don't need to observe bind success separately from serve
    /// (tests, and any future caller that doesn't need ownership tracking —
    /// see `main.rs`'s `run_serve`, which calls the two steps separately so
    /// it only unlinks the socket on exit if THIS process actually bound
    /// it).
    pub async fn start(self: Arc<Self>, socket_path: PathBuf) -> anyhow::Result<()> {
        let listener = Self::bind_socket(&socket_path).await?;
        self.serve(listener).await
    }

    /// Bind the hook Unix socket, refusing to steal a path a live listener
    /// still owns.
    ///
    /// Successive MCP processes under one Claude Code PPID compute the same
    /// path (`default_socket_path`) and each used to unlink-then-rebind it
    /// unconditionally. If the OLD process was still alive when a NEW one
    /// bound the path, the new bind silently replaced the socket special
    /// file out from under it: the old listener kept running and accepting
    /// on its already-open fd, but nothing could reach it by that path any
    /// more (observed live: "Hook socket listening" logged three times for
    /// one path). A socket special file left behind by an UNCLEAN exit is
    /// the one case safe to reclaim — `ECONNREFUSED` on connect proves
    /// nothing is listening.
    ///
    /// A `Live`/`Unknown` verdict is not necessarily a competing listener —
    /// the path is stable across reconnects, so a predecessor still
    /// finishing its own shutdown reads the same way for a moment. Rather
    /// than refuse on the first probe, wait out [`BIND_RETRY_WINDOW`]
    /// (polling every [`BIND_RETRY_INTERVAL`]) for the path to go `Stale`
    /// or disappear. Only a path still `Live`/`Unknown` at the end of that
    /// window is treated as a genuine competing listener: the caller
    /// decides whether to run without a hook socket rather than corrupt
    /// another listener's.
    pub async fn bind_socket(socket_path: &Path) -> anyhow::Result<UnixListener> {
        Self::bind_socket_with_retry(socket_path, BIND_RETRY_INTERVAL, BIND_RETRY_WINDOW).await
    }

    /// [`Self::bind_socket`] with the poll interval and wait window as
    /// parameters instead of the fixed [`BIND_RETRY_INTERVAL`] /
    /// [`BIND_RETRY_WINDOW`]. `bind_socket` is the constant-parameter
    /// production entry point; this split exists so a test can exercise the
    /// same refuse-at-deadline path in real wall-clock time without waiting
    /// out the production 10-second window.
    async fn bind_socket_with_retry(
        socket_path: &Path,
        interval: Duration,
        window: Duration,
    ) -> anyhow::Result<UnixListener> {
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        if socket_path.exists() {
            // Each call already carries its own Stale-confirmation
            // (`confirm_stale`): a raw `Stale` from `probe_socket_or_gone`
            // is re-checked once before this closure ever returns it, so
            // the polling loop below sees only confirmed verdicts.
            let probe = || confirm_stale(|| probe_socket_or_gone(socket_path), interval);

            let mut verdict = probe().await;
            if matches!(verdict, ExistingSocket::Live | ExistingSocket::Unknown) {
                tracing::info!(
                    path = %socket_path.display(),
                    window_ms = window.as_millis(),
                    "hook socket path still appears owned by another listener; waiting for \
                     it to clear before binding"
                );
                verdict = wait_for_socket_to_clear(probe, interval, window).await;
            }

            match verdict {
                ExistingSocket::Stale => {
                    // The path may already be gone (the "disappeared
                    // mid-wait" case above) — that is success, not a
                    // failure to report.
                    if let Err(e) = tokio::fs::remove_file(socket_path).await {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            return Err(e.into());
                        }
                    }
                }
                ExistingSocket::Live | ExistingSocket::Unknown => {
                    anyhow::bail!(
                        "refusing to bind hook socket {}: another listener appears to still \
                         own it (or its liveness could not be confirmed) — stealing the path \
                         would leave that listener unreachable while it keeps running",
                        socket_path.display()
                    );
                }
            }
        }

        let listener = UnixListener::bind(socket_path)?;
        tracing::info!(path = %socket_path.display(), "Hook socket listening");
        Ok(listener)
    }

    /// Serve hook connections on an already-bound socket. Runs until the
    /// socket is closed or the task is cancelled. Spawns a tokio task per
    /// connection.
    pub async fn serve(self: Arc<Self>, listener: UnixListener) -> anyhow::Result<()> {
        loop {
            match listener.accept().await {
                Ok((stream, _addr)) => {
                    let this = Arc::clone(&self);
                    tokio::spawn(async move {
                        if let Err(e) = this.handle_connection(stream).await {
                            tracing::debug!("Hook connection error: {e}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("Hook accept error: {e}");
                }
            }
        }
    }

    /// Build a [`PingResponse`] describing this listener's current status.
    pub async fn handle_ping(&self) -> PingResponse {
        let pending = self.pending_drift_count().await;
        let session_id = self.session_id.lock().ok().and_then(|g| g.clone());
        let context = self.current_context().await;
        PingResponse {
            status: "ok".to_string(),
            pid: std::process::id(),
            cwd: std::env::current_dir()
                .ok()
                .map(|p| p.display().to_string()),
            context_name: context.map(|id| id.short()),
            document_id: context.map(|id| id.to_hex()),
            session_id,
            pending_drifts: pending,
        }
    }

    /// Process one parsed [`HookEvent`] with session checks and the hook
    /// path budget.
    pub async fn handle_event(&self, event: HookEvent) -> HookResponse {
        // Capture session_id from hook events: the first id fills a void,
        // and `session.start` renames (`/clear` starts a new session id in
        // the same host process). See `should_adopt_session_id`.
        if let Some(ref event_session_id) = event.session_id
            && let Ok(mut guard) = self.session_id.lock()
            && should_adopt_session_id(guard.as_deref(), &event.event, event_session_id)
        {
            tracing::info!(
                session_id = %event_session_id,
                replaced = ?guard.as_deref(),
                "Captured session ID from hook event"
            );
            *guard = Some(event_session_id.clone());
        }

        // Refuse an event that names another session, before it writes
        // anything. Routing delivers only this host's events, so this fires
        // only on a routing bug; say so loudly.
        let stored = self.session_id.lock().ok().and_then(|g| g.clone());
        if is_foreign_session(stored.as_deref(), event.session_id.as_deref()) {
            tracing::warn!(
                event = %event.event,
                stored_session_id = ?stored,
                event_session_id = ?event.session_id,
                "refused a hook event from another session"
            );
            return HookResponse::allow();
        }

        // Hook source is authoritative when startup agent detection was not
        // available. SessionStart may also replace stale startup metadata.
        if !event.source.is_empty()
            && let Ok(mut guard) = self.agent_name.lock()
            && (guard.is_none() || event.event == "session.start")
        {
            *guard = Some(event.source.clone());
        }

        with_hook_budget(tiers::HOOK_PATH, &event.event, self.process_event(&event)).await
    }

    /// Handle a single connection: read one JSON line, process, respond, close.
    async fn handle_connection(&self, stream: tokio::net::UnixStream) -> anyhow::Result<()> {
        let (reader, mut writer) = stream.into_split();
        let mut buf_reader = BufReader::new(reader);
        let mut line = String::new();

        // Read at most one byte past the cap so an oversize line is detected
        // without buffering it.
        let read = (&mut buf_reader)
            .take(MAX_HOOK_LINE_BYTES as u64 + 1)
            .read_line(&mut line)
            .await?;
        if read > MAX_HOOK_LINE_BYTES {
            let err = serde_json::json!({
                "error": format!("hook request exceeds {MAX_HOOK_LINE_BYTES} bytes")
            });
            writer.write_all(err.to_string().as_bytes()).await?;
            writer.write_all(b"\n").await?;
            return Ok(());
        }
        let line = line.trim();

        if line.is_empty() {
            return Ok(());
        }

        let event: HookEvent = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(e) => {
                let err = serde_json::json!({"error": format!("Invalid JSON: {e}")});
                writer.write_all(err.to_string().as_bytes()).await?;
                writer.write_all(b"\n").await?;
                return Ok(());
            }
        };

        // Handle ping — return status without creating blocks
        if event.event == "ping" {
            let ping = self.handle_ping().await;
            let json = serde_json::to_string(&ping).unwrap_or_default();
            writer.write_all(json.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            return Ok(());
        }

        if !KNOWN_HOOK_EVENTS.contains(&event.event.as_str()) {
            let err = serde_json::json!({
                "error": format!("unknown hook event: {}", event.event)
            });
            writer.write_all(err.to_string().as_bytes()).await?;
            writer.write_all(b"\n").await?;
            return Ok(());
        }

        let response = self.handle_event(event).await;

        let json = serde_json::to_string(&response).unwrap_or_default();
        writer.write_all(json.as_bytes()).await?;
        writer.write_all(b"\n").await?;

        Ok(())
    }

    /// Process a hook event: bind the session, author its blocks, check drift.
    ///
    /// Remote authoring is direct RPC (`authorBlock`) awaited before this
    /// returns. The first failure of the event (a bind or an author) is
    /// reported but never blocks the user's action: the reply is still
    /// ALLOW, with an error note folded into `context` alongside any drift.
    async fn process_event(&self, event: &HookEvent) -> HookResponse {
        // Any event other than `session.end` proves this session is still
        // alive: clear a previously recorded pending archive rather than let
        // a later real shutdown archive a context that kept working in
        // between (`should_record_session_end`, `archive_if_session_ended`).
        if event.event != "session.end"
            && std::mem::take(
                &mut *self
                    .session_end_recorded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
            .is_some()
        {
            tracing::info!(
                event = %event.event,
                "hook event arrived after a reported session end — the \
                 session is still alive; clearing the pending archive"
            );
        }

        let mut author_error: Option<String> = None;
        let mut note = |error: String| {
            author_error.get_or_insert(error);
        };

        // Antigravity's payloads repeat the last prompt on every wake-up and
        // carry no reply; its log has both.
        let from_log = event.source == "antigravity";

        match event.event.as_str() {
            "session.start" => {
                let model_info = event.model.as_deref().unwrap_or("unknown");
                let sid = event.session_id.as_deref().unwrap_or("unknown");
                let content = format!(
                    "Session started: {}, model: {}, session: {}",
                    event.source, model_info, sid
                );
                if let Err(e) = self.write_top(event, Role::System, &content).await {
                    note(e);
                }
            }

            "session.end" => {
                // Before the context can be archived: rows no hook announced.
                if from_log && self.has_binding(event).await {
                    match self.mirror_log(event).await {
                        Ok(Some(context)) => {
                            if !self.queue.settle(context, SESSION_END_READ_TIMEOUT).await {
                                note("the session log was not read to its end before the session closed".to_string());
                            }
                        }
                        Ok(None) => {}
                        Err(e) => note(e),
                    }
                }
                if let Err(e) = self.session_ended(event).await {
                    note(e);
                }
            }

            "prompt.submit" | "agent.stop" if from_log => {}

            "prompt.submit" => {
                if let Some(ref prompt) = event.prompt {
                    let truncated = truncate(prompt, self.max_block_size);
                    if let Err(e) = self.write_top(event, Role::User, &truncated).await {
                        note(e);
                    }
                }
            }

            "agent.stop" => match event.response.as_deref().filter(|r| !r.trim().is_empty()) {
                Some(text) => {
                    let truncated = truncate(text, self.max_block_size);
                    if let Err(e) = self.write_top(event, Role::Model, &truncated).await {
                        note(e);
                    }
                }
                None => tracing::warn!(
                    session_id = ?event.session_id,
                    "Stop carried no last_assistant_message; nothing to mirror"
                ),
            },

            "agent.compact" => {
                let content = match event.trigger.as_deref() {
                    Some(trigger) => format!("Context compaction ({trigger})"),
                    None => "Context compaction".to_string(),
                };
                if let Err(e) = self.write_top(event, Role::System, &content).await {
                    note(e);
                }
            }

            "subagent.start" => match event.principal_id.as_deref() {
                Some(id) => {
                    let kind = event.agent_type.as_deref();
                    if let Err(e) = self.subagent_started(event, id, kind).await {
                        note(e);
                    }
                }
                None => note("subagent.start carries no agent id".to_string()),
            },

            "subagent.stop" => match event.principal_id.as_deref() {
                Some(id) => {
                    if let Err(e) = self.subagent_stopped(event, id).await {
                        note(e);
                    }
                }
                None => note("subagent.stop carries no agent id".to_string()),
            },

            // The prompt a subagent was given arrives with the tool call that
            // started it, once the subagent has finished.
            "tool.after" => {
                if let Err(e) = self.subagent_at_work(event).await {
                    note(e);
                }
                if let Err(e) = self.subagent_prompt(event).await {
                    note(e);
                }
            }

            // Tool calls are not mirrored. `tool.before` still carries pending
            // drift back in the reply below.
            "tool.before" | "tool.error" | "file.edit" => {
                if let Err(e) = self.subagent_at_work(event).await {
                    note(e);
                }
            }

            _ => {}
        }

        if from_log && event.event != "session.end" && let Err(e) = self.mirror_log(event).await {
            note(e);
        }

        // A hook whose reply the host drops still mirrors the event. Leave both
        // local and staged drift for an eligible hook. A source no adapter
        // names takes drift on every event, as before adapters existed.
        let carries = crate::hook_adapter::HookSource::from_event_source(&event.source)
            .is_none_or(|source| source.carries_context(&event.event));
        let response = if carries { self.maybe_inject_drift(event).await } else { HookResponse::allow() };
        // Failures of queued reads wait for a reply the host will show.
        if carries {
            let context = self.current_context().await;
            for late in context.map(|context| self.logs.take_notes(context)).unwrap_or_default() {
                note(late);
            }
        }
        match author_error {
            Some(err) => {
                let note = format!("[kaijutsu-mcp mirror error] {err}");
                let context = match response.context {
                    Some(existing) => format!("{existing}\n\n{note}"),
                    None => note,
                };
                HookResponse::allow_with_context(context)
            }
            None => response,
        }
    }

    /// A bind failure as the reply's note, with the ask that holds it.
    fn bind_failure(error: BindError) -> String {
        tracing::error!(ask_id = ?error.ask_id, "could not bind the session to a context: {error}");
        match error.ask_id {
            Some(ask) => format!("{} (ask {ask})", error.message),
            None => error.message,
        }
    }

    /// Queue a read of the event's session log into the session's context.
    async fn mirror_log(&self, event: &HookEvent) -> Result<Option<ContextId>, String> {
        if let Some(agent) = event.principal_id.as_deref() {
            tracing::warn!(agent, "a subagent's session log is not mirrored");
            return Ok(None);
        }
        let Some(path) = event.transcript_path.as_deref() else {
            return Err("the hook payload names no session log; nothing was mirrored".to_string());
        };
        if let Err(e) = tokio::fs::metadata(path).await {
            return Err(format!("could not read the session log {path}: {e}"));
        }
        let context = self.bind_session(event).await.map_err(Self::bind_failure)?;
        let (sink, mirrored) = match (&self.remote, &self.local_store) {
            (Some(remote), _) => {
                let session = self.session_for(event).map_err(Self::bind_failure)?;
                let bound = remote.bound(&self.agent_name_for(event), &session).await;
                let mirrored = cursor_of(bound.map_or(Mirrored::Unsupported, |bound| bound.mirrored))?;
                (Sink::Remote(remote.actor.clone()), mirrored)
            }
            (None, Some(store)) => (Sink::Local(store.clone()), None),
            (None, None) => return Ok(None),
        };
        let target = Target { context, author: self.author_principal(), path: PathBuf::from(path), mirrored };
        self.logs.remember(&sink, &target);
        self.queue.push(context, self.logs.clone().catch_up(AgyLog, sink, target));
        Ok(Some(context))
    }

    /// Whether the event's session has a context, without making one.
    async fn has_binding(&self, event: &HookEvent) -> bool {
        let Some(remote) = &self.remote else { return true };
        let Ok(session) = self.session_for(event) else { return false };
        let agent = self.agent_name_for(event);
        remote.bound(&agent, &session).await.is_some()
            || matches!(remote.kernel_session(&agent, &session).await, Ok(Some(Some(_))))
    }

    /// Author `content` into the event's session context, binding it first.
    async fn write_top(&self, event: &HookEvent, role: Role, content: &str) -> Result<(), String> {
        let ctx = self.bind_session(event).await.map_err(Self::bind_failure)?;
        self.insert_text_block(ctx, role, content).await
    }

    /// `subagent.start`: bind the child and name it in the parent. A helper
    /// binds the session's shared `misc` child and leaves no note.
    async fn subagent_started(&self, event: &HookEvent, id: &str, kind: Option<&str>) -> Result<(), String> {
        if is_helper(event) {
            self.bind_subagent(event, MISC_SUBAGENT, Some(MISC_SUBAGENT)).await.map_err(Self::bind_failure)?;
            return Ok(());
        }
        self.reopen_subagent(event, id, false).await?;
        let (_, label) = self.bind_subagent(event, id, kind).await.map_err(Self::bind_failure)?;
        let content = format!("Subagent started: {label} ({})", kind.unwrap_or("subagent"));
        self.write_top(event, Role::System, &content).await
    }

    /// A tool event from inside a typed subagent: a closed one was resumed,
    /// and is bound again.
    async fn subagent_at_work(&self, event: &HookEvent) -> Result<(), String> {
        let Some(id) = event.principal_id.as_deref().filter(|_| !is_helper(event)) else { return Ok(()) };
        if self.reopen_subagent(event, id, false).await? {
            self.bind_subagent(event, id, event.agent_type.as_deref()).await.map_err(Self::bind_failure)?;
        }
        Ok(())
    }

    /// `subagent.stop`: the subagent's last reply, in its own context (a
    /// helper's in the shared `misc` child). A stop with no final message
    /// still ends a typed subagent, noted in its context.
    async fn subagent_stopped(&self, event: &HookEvent, id: &str) -> Result<(), String> {
        let reply = event.response.as_deref().filter(|r| !r.trim().is_empty());
        if is_helper(event) {
            let Some(text) = reply else {
                tracing::warn!(subagent = id, "a helper's SubagentStop carried no last_assistant_message; nothing to mirror");
                return Ok(());
            };
            let text = truncate(text, self.max_block_size);
            let (ctx, _) = self
                .bind_subagent(event, MISC_SUBAGENT, Some(MISC_SUBAGENT))
                .await
                .map_err(Self::bind_failure)?;
            return self.insert_text_block(ctx, Role::Model, &text).await;
        }
        if self.subagent_closed(event, id) {
            return Ok(());
        }
        let (ctx, _) = self
            .bind_subagent(event, id, event.agent_type.as_deref())
            .await
            .map_err(Self::bind_failure)?;
        match reply {
            Some(text) => self.mirror_subagent_block(ctx, Role::Model, &truncate(text, self.max_block_size)).await?,
            None => self.mirror_subagent_block(ctx, Role::System, "Subagent ended with no final message.").await?,
        }
        self.subagent_recorded(event, id, ctx, false).await
    }

    /// Whether a typed subagent's context is already closed; a second stop
    /// for it is dropped rather than attaching a fresh context.
    fn subagent_closed(&self, event: &HookEvent, id: &str) -> bool {
        let closed = self.closed_context(event, id).is_some();
        if closed {
            tracing::info!(subagent = id, event = %event.event, "event for a subagent whose context is closed; not mirrored");
        }
        closed
    }

    fn closed_context(&self, event: &HookEvent, id: &str) -> Option<(String, ContextId)> {
        let session = self.session_for(event).ok()?;
        match self.subagents.lock().ok()?.get(&(session.clone(), id.to_string())) {
            Some(SubagentMirror::Closed(ctx)) => Some((session, *ctx)),
            _ => None,
        }
    }

    /// A start, prompt or tool event for a closed subagent means the host
    /// resumed it. Its queued archive is cancelled and it mirrors into the
    /// same context; an archived one is replaced by a new child, which the
    /// next attach makes. The bridge does not `kj context promote` the old
    /// one: the gate holds that for a person. `replied` says the resumed run
    /// already ended. `true` when the mirror was closed.
    async fn reopen_subagent(&self, event: &HookEvent, id: &str, replied: bool) -> Result<bool, String> {
        let Some((session, ctx)) = self.closed_context(event, id) else { return Ok(false) };
        let Some(remote) = self.remote.as_ref() else { return Ok(false) };
        if self.queue.cancel_archive(ctx).await {
            tracing::info!(subagent = id, context = %ctx.short(), "a finished subagent was resumed; its context stays open");
        } else {
            tracing::info!(
                subagent = id,
                context = %ctx.short(),
                "a finished subagent was resumed after its context was archived; mirroring into a new child, \
                 since `kj context promote` of the old one is held for a person"
            );
        }
        // Nothing is prompted again on a resume, so the prompt counts as in.
        let open = SubagentMirror::Open { prompt: true, reply: replied };
        self.subagents.lock().map_err(|_| "subagent state lock poisoned".to_string())?.insert((session.clone(), id.to_string()), open);
        remote.forget_subagent(&self.agent_name_for(event), &session, id).await;
        Ok(true)
    }

    /// Author a block in a typed subagent's context. Remote mode queues it,
    /// before the context's archive, and awaits nothing, so the hook's budget
    /// cannot lose it. A write that fails is logged, not noted in the reply.
    async fn mirror_subagent_block(&self, ctx: ContextId, role: Role, content: &str) -> Result<(), String> {
        let Some(remote) = &self.remote else {
            return self.insert_text_block(ctx, role, content).await;
        };
        let block = AuthorBlock::text(ctx, self.author_principal(), role, content);
        self.queue.write(remote.actor.clone(), block);
        Ok(())
    }

    /// Note a typed subagent's prompt (`prompt`) or reply (`!prompt`) as
    /// recorded, and queue its context's archive once both are in, behind
    /// their writes. The hook waits for neither.
    async fn subagent_recorded(&self, event: &HookEvent, id: &str, ctx: ContextId, prompt: bool) -> Result<(), String> {
        let Some(remote) = self.remote.as_ref() else { return Ok(()) };
        let session = self.session_for(event).map_err(|e| e.message)?;
        let complete = {
            let mut map = self.subagents.lock().map_err(|_| "subagent state lock poisoned".to_string())?;
            let entry = map
                .entry((session.clone(), id.to_string()))
                .or_insert(SubagentMirror::Open { prompt: false, reply: false });
            if let SubagentMirror::Open { prompt: p, reply: r } = entry {
                if prompt { *p = true } else { *r = true }
                if *p && *r {
                    *entry = SubagentMirror::Closed(ctx);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !complete {
            return Ok(());
        }
        // Queued with no await since the mirror closed: the hook's budget can
        // end this future at any await, and a closed mirror is not queued again.
        self.queue.archive(remote.actor.clone(), ctx);
        remote.forget_subagent(&self.agent_name_for(event), &session, id).await;
        Ok(())
    }

    /// Wait for queued mirror writes and archives, bounded, before the
    /// process exits; the rest are logged and lost. The kernel keeps each log
    /// cursor, so a later hook recovers what a log holds. A later
    /// `/clear` or ended session archives a context left live.
    pub async fn finish_mirrors(&self) {
        for (sink, target) in self.logs.known() {
            self.queue.push(target.context, self.logs.clone().catch_up(AgyLog, sink, target));
        }
        self.queue.drain(MIRROR_DRAIN_TIMEOUT).await;
    }

    /// `tool.after` for the subagent-launching tool (`Agent`, once called
    /// `Task`): its `prompt` input becomes the child's first User block. Any
    /// other tool, or a response naming no agent, writes nothing.
    async fn subagent_prompt(&self, event: &HookEvent) -> Result<(), String> {
        let Some(tool) = event.tool.as_ref().filter(|tool| matches!(tool.name.as_str(), "Agent" | "Task")) else {
            return Ok(());
        };
        let Some(prompt) = tool.input.get("prompt").and_then(|p| p.as_str()) else {
            return Ok(());
        };
        let agent_id = tool
            .output
            .as_deref()
            .and_then(|output| serde_json::from_str::<serde_json::Value>(output).ok())
            .and_then(|response| {
                response
                    .get("agentId")
                    .or_else(|| response.get("agent_id"))
                    .and_then(|id| id.as_str().map(str::to_owned))
            });
        let Some(agent_id) = agent_id else {
            tracing::debug!("{} tool response names no agent id; its prompt is not mirrored", tool.name);
            return Ok(());
        };
        // A prompt after the close belongs to a resume. A launch that ran in
        // the foreground has ended by the time it is reported.
        let ended = tool
            .output
            .as_deref()
            .and_then(|output| serde_json::from_str::<serde_json::Value>(output).ok())
            .is_some_and(|response| response.get("status").and_then(|s| s.as_str()) == Some("completed"));
        self.reopen_subagent(event, &agent_id, ended).await?;
        let kind = tool.input.get("subagent_type").and_then(|k| k.as_str());
        let (ctx, _) = self.bind_subagent(event, &agent_id, kind).await.map_err(Self::bind_failure)?;
        self.mirror_subagent_block(ctx, Role::User, &truncate(prompt, self.max_block_size)).await?;
        self.subagent_recorded(event, &agent_id, ctx, true).await
    }

    /// `session.end`, by the id the event carries. `/clear` ends the session
    /// for good: the context is archived now and its binding dropped, so the
    /// next session id binds a new one. Any other reason records the end and
    /// leaves the archive to the process actually exiting
    /// ([`Self::archive_if_session_ended`]), since the host can deliver
    /// `SessionEnd` and keep running. A session that was never bound has
    /// nothing to note or archive.
    async fn session_ended(&self, event: &HookEvent) -> Result<(), String> {
        let stored = self.session_id.lock().ok().and_then(|g| g.clone());
        if !should_record_session_end(stored.as_deref(), event.session_id.as_deref()) {
            // Loud, not silent: a `session.end` this listener cannot attribute
            // to its own session must never archive anything.
            tracing::warn!(
                stored_session_id = ?stored,
                event_session_id = ?event.session_id,
                "session.end did not match this listener's session — ignoring it"
            );
            return Ok(());
        }
        let session_id = event.session_id.clone().expect("a recorded end carries its session id");
        let content = match event.reason.as_deref() {
            Some(reason) => format!("Session ended: {reason}"),
            None => "Session ended".to_string(),
        };
        let is_clear = event.reason.as_deref() == Some("clear");

        let Some(remote) = &self.remote else {
            // Local mode: one fixed context, written whatever the reason.
            return self.write_top(event, Role::System, &content).await;
        };
        let agent = self.agent_name_for(event);
        // An empty cache is not an unbound session: a reconnect clears it.
        let top = match remote.bound(&agent, &session_id).await {
            Some(bound) => Some(bound),
            None => match remote.kernel_session(&agent, &session_id).await? {
                Some(top) => top,
                None => {
                    tracing::info!(session_id, "session.end for a session that was never bound; nothing to mirror");
                    return Ok(());
                }
            },
        };
        let wrote = match &top {
            Some(bound) => self.insert_text_block(bound.context_id, Role::System, &content).await,
            None => Ok(()),
        };

        if is_clear {
            remote
                .archive_session(&agent, &session_id, ARCHIVE_ON_SHUTDOWN_TIMEOUT)
                .await
                .map_err(|e| format!("could not archive the cleared session: {e}"))?;
        } else {
            *self.session_end_recorded.lock().unwrap_or_else(|e| e.into_inner()) = Some(session_id);
            tracing::info!(
                context = ?top.map(|bound| bound.context_id.short()),
                "recorded session.end — archiving deferred until the process \
                 actually exits (archive_if_session_ended)"
            );
        }
        wrote
    }

    // -- Block insertion --
    //
    // Remote mode authors over RPC (`authorBlock`); the kernel is the writer.
    // A failure is loud (`tracing::error!`, folded into the hook reply's
    // `context`) but never fails the hook call itself: recording an event
    // must not block the user's action. Local mode writes the in-process
    // `SharedBlockStore` directly.

    /// The principal hook-authored blocks belong to: the **agent session**,
    /// derived deterministically from the host's session id, so a block says
    /// which agent caused it and one session keeps one author across
    /// reconnects.
    ///
    /// Safe to call at authoring time because `handle_event` captures the
    /// session id from the event before dispatching. The fallback is
    /// `system()` and warns: an event carrying no session id before any
    /// event has carried one loses attribution.
    fn author_principal(&self) -> PrincipalId {
        match self.session_id.lock().ok().and_then(|g| g.clone()) {
            Some(sid) => PrincipalId::for_agent_session(&sid),
            None => {
                tracing::warn!(
                    "hook authoring before any session id was seen — attributing to \
                     system(); this block will not name the agent that caused it"
                );
                PrincipalId::system()
            }
        }
    }

    async fn insert_text_block(&self, ctx_id: ContextId, role: Role, content: &str) -> Result<(), String> {
        if let Some(store) = &self.local_store {
            if let Err(e) = store.insert_block_as(
                ctx_id,
                None, // parent
                None, // after (append)
                role,
                BlockKind::Text,
                content,
                Status::Done,
                ContentType::Plain,
                Some(self.author_principal()),
            ) {
                tracing::warn!("Hook insert_block error: {e}");
            }
            return Ok(());
        }
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        match remote
            .actor
            .author_block(AuthorBlock::text(
                ctx_id,
                self.author_principal(),
                role,
                content,
            ))
            .await
        {
            Ok(_id) => Ok(()),
            Err(e) => {
                tracing::error!("Hook insert_text_block: authorBlock failed: {e}");
                Err(format!("failed to author text block: {e}"))
            }
        }
    }

    /// Archive the context of the session whose `session.end` was recorded
    /// ([`should_record_session_end`]) and not cleared by a later hook event
    /// (see the top of [`Self::process_event`]). The archive is `kj context
    /// archive <id> --confirm`, run from the context it was created from, so
    /// its archive rc lifecycle runs.
    ///
    /// Call exactly once, from the stdio server's own shutdown path (the
    /// hosting process's stdin/stdout actually closing) — never from the
    /// `session.end` hook event itself. The event alone is not proof the
    /// session ended: Claude Code can deliver `SessionEnd` while its process
    /// keeps running, and archiving on that event trapped the still-running
    /// session on a dead context. Stdio closing is the one signal that is
    /// never a false positive.
    ///
    /// Bounded by [`ARCHIVE_ON_SHUTDOWN_TIMEOUT`] so a wedged kernel
    /// connection cannot hang process exit; a failure or timeout is logged
    /// loudly rather than swallowed.
    pub async fn archive_if_session_ended(&self) {
        let recorded = std::mem::take(
            &mut *self
                .session_end_recorded
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let Some(session_id) = recorded else { return };
        let Some(ref remote) = self.remote else { return };
        let Some(agent) = self.agent_name.lock().ok().and_then(|g| g.clone()) else { return };
        match remote.archive_session(&agent, &session_id, ARCHIVE_ON_SHUTDOWN_TIMEOUT).await {
            Ok(Some(bound)) => tracing::info!(
                context = %bound.context_id.short(),
                "archived context: the session actually ended (stdio closed)"
            ),
            Ok(None) => {}
            // Loud, not swallowed (logged per context in `archive_session`):
            // a label left live keeps competing for drift resolution.
            Err(e) => tracing::warn!("failed to archive an ended session at shutdown: {e}"),
        }
    }

    // -- Drift injection --

    async fn pending_drift_count(&self) -> u32 {
        let Some(ref remote) = self.remote else {
            return 0;
        };
        let Some(ctx_id) = self.current_context().await else {
            return 0;
        };
        match remote.actor.drift_queue().await {
            Ok(queue) => queue.iter().filter(|d| d.target_ctx == ctx_id).count() as u32,
            Err(_) => 0,
        }
    }

    async fn maybe_inject_drift(&self, event: &HookEvent) -> HookResponse {
        let Some(ctx_id) = self.drift_target(event).await else {
            return HookResponse::allow();
        };

        if self.subscriptions.has_drift_subscriber(ctx_id) {
            tracing::debug!(
                context = %ctx_id.short(),
                "Skipping hook drift injection; active MCP subscription covers drift"
            );
            return HookResponse::allow();
        }

        // Drift blocks written into the context (a plain `kj drift push`),
        // collected from its block events.
        let mut lines: Vec<String> = self
            .subscriptions
            .drain_local_drifts(ctx_id)
            .iter()
            .map(|d| {
                let src = ContextId::parse(&d.source_ctx)
                    .map(|id| id.short())
                    .unwrap_or_else(|_| d.source_ctx.clone());
                format!("[Drift from {src}]: {}", d.content)
            })
            .collect();

        // Staged drifts (`kj drift push --stage`) still in the queue. Each is
        // cancelled once taken, rather than a global flush that would deliver
        // other contexts' drifts without notifying them.
        if let Some(ref remote) = self.remote {
            match remote.actor.drift_queue().await {
                Ok(queue) => {
                    for drift in queue.iter().filter(|d| d.target_ctx == ctx_id) {
                        lines.push(format!("[Drift from {}]: {}", drift.source_ctx.short(), drift.content));
                        if let Err(e) = remote.actor.drift_cancel(drift.id).await {
                            tracing::warn!(drift_id = drift.id, "Failed to cancel consumed drift: {e}");
                        }
                    }
                }
                Err(e) => tracing::warn!("could not read the staged drift queue: {e}"),
            }
        }

        if lines.is_empty() {
            return HookResponse::allow();
        }
        tracing::info!(count = lines.len(), "Injected drift context via hook response");
        let context = lines.join("\n\n");
        HookResponse::allow_with_context(context)
    }
}

/// Truncate a string to `max_len` bytes at a char boundary.
fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        let mut end = max_len;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        let mut result = s[..end].to_string();
        result.push_str("\n... (truncated)");
        result
    }
}

/// The hook socket for the host process `host_pid`:
/// `{runtime_dir}/kaijutsu/hook-{host_pid}.sock`.
fn hook_socket_in(runtime_dir: &Path, host_pid: u32) -> PathBuf {
    runtime_dir.join("kaijutsu").join(format!("hook-{host_pid}.sock"))
}

/// The socket this MCP server listens on, named for its parent: the host
/// process (Claude Code, Codex) that spawned it.
///
/// Returns `None` if no user runtime directory exists — we don't fall back
/// to `/tmp` to avoid socket permission issues on shared systems.
pub fn default_socket_path() -> Option<PathBuf> {
    Some(hook_socket_in(&hook_runtime_dir()?, std::os::unix::process::parent_id()))
}

/// The one socket a hook client may deliver to: the listener of the MCP
/// server that its own host process spawned. An explicit `--socket` wins,
/// then the host pid in `CLAUDE_PID`, then the client's parent pid. A host
/// spawns its hooks directly, so the parent pid names the same process.
///
/// There is no other candidate. An event whose own listener is absent is
/// dropped, never handed to another session's listener, which would adopt
/// its session id and could archive its own context on that session's end.
///
/// `None` (drop the event) if `CLAUDE_PID` is not a pid or no runtime
/// directory exists.
pub fn hook_client_socket_path(explicit: Option<PathBuf>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    let host_pid = host_pid_for_hook(
        std::env::var("CLAUDE_PID").ok().as_deref(),
        std::os::unix::process::parent_id(),
    )?;
    Some(hook_socket_in(&hook_runtime_dir()?, host_pid))
}

/// The host process a hook client belongs to: `CLAUDE_PID` when the host
/// sets it, otherwise the client's parent. A `CLAUDE_PID` that is not a pid
/// is `None`, not a guess.
fn host_pid_for_hook(claude_pid: Option<&str>, ppid: u32) -> Option<u32> {
    let Some(value) = claude_pid else {
        return Some(ppid);
    };
    match value.trim().parse() {
        Ok(pid) => Some(pid),
        Err(_) => {
            tracing::warn!(claude_pid = %value, "CLAUDE_PID is not a pid; dropping the hook event");
            None
        }
    }
}

/// List `hook-*.sock` entries directly under `dir` (non-recursive), for
/// `sweep_stale_sockets`. Returns empty if `dir` doesn't exist.
fn list_hook_sockets_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension().map(|e| e == "sock").unwrap_or(false)
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("hook-"))
                    .unwrap_or(false)
        })
        .collect()
}

/// Runtime directory for hook transport. Command-hook hosts sometimes pass a
/// minimal environment, so on Linux recover the conventional user runtime
/// directory without requiring a shell wrapper to export XDG_RUNTIME_DIR.
pub(crate) fn hook_runtime_dir() -> Option<PathBuf> {
    if let Some(path) = dirs::runtime_dir() { return Some(path); }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata("/proc/self").ok()?.uid();
        let candidate = PathBuf::from(format!("/run/user/{uid}"));
        if candidate.is_dir() { return Some(candidate); }
    }
    None
}

/// Scan `dir` for `hook-*.sock` files other than `keep` and unlink any that
/// refuse connections (`ECONNREFUSED` — the listener process is gone but the
/// socket special file outlives it; nothing cleans these up on an unclean
/// exit). A refusal is confirmed once (see [`confirm_stale`]) before it
/// drives an unlink. Never touches a socket that accepts a connection, and
/// never touches `keep` (the path we're about to bind ourselves). Returns
/// the number removed.
pub async fn sweep_stale_sockets(dir: &Path, keep: &Path) -> usize {
    let mut removed = 0;
    for path in list_hook_sockets_in(dir) {
        if path == keep {
            continue;
        }
        let verdict = confirm_stale(|| probe_socket_or_gone(&path), BIND_RETRY_INTERVAL).await;
        if let ExistingSocket::Stale = verdict {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::debug!(
                    path = %path.display(),
                    "Failed to unlink stale hook socket: {e}"
                ),
            }
        }
        // Live or Unknown (accepted, some other error, or timed out) —
        // leave it alone rather than guess.
    }
    removed
}

/// The bind-time liveness verdict for an existing socket special file.
enum ExistingSocket {
    /// Nothing answered — `ECONNREFUSED` proves the listener process is
    /// gone and the file is an unclean exit's leftover. Safe to unlink.
    Stale,
    /// A connection was accepted — a listener is still actually there.
    Live,
    /// Neither confirmed: some other I/O error, or the probe timed out.
    /// Treated the same as `Live` — refusing to touch it is the safe
    /// failure; silently reclaiming it is not.
    Unknown,
}

/// Probe whether something is listening at `path` by connecting to it.
/// Shared by [`sweep_stale_sockets`] (removes only `Stale`) and
/// [`HookListener::bind_socket`] (refuses to bind over anything but
/// `Stale`).
async fn probe_existing_socket(path: &Path) -> ExistingSocket {
    match tokio::time::timeout(SWEEP_CONNECT_TIMEOUT, tokio::net::UnixStream::connect(path)).await
    {
        Ok(Ok(_stream)) => ExistingSocket::Live,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => ExistingSocket::Stale,
        _ => ExistingSocket::Unknown,
    }
}

/// [`probe_existing_socket`], treating an already-vanished special file as
/// `Stale` (nothing left to steal) rather than the conservative `Unknown`
/// a connect against a missing path produces (`NotFound`, not
/// `ConnectionRefused`) — a predecessor's clean shutdown can remove the
/// path mid-check.
async fn probe_socket_or_gone(path: &Path) -> ExistingSocket {
    if !path.exists() { ExistingSocket::Stale } else { probe_existing_socket(path).await }
}

/// A single `Stale` verdict is provisional, never final grounds to unlink:
/// on BSD-derived systems (macOS included) `connect()` to a live
/// `AF_UNIX` listener whose accept backlog is momentarily full also
/// returns `ECONNREFUSED` — the same error a genuinely dead listener
/// produces (Linux returns `EAGAIN` for a full backlog instead, already
/// classified `Unknown`, never `Stale`). Trust a `Stale` verdict only
/// after a second, confirming call: wait one `interval`, then probe
/// again. `Stale` stands only if that second call agrees; any other
/// verdict overrides the first, since unlinking on an unconfirmed `Stale`
/// is the exact socket theft this mechanism exists to prevent. Shared by
/// [`HookListener::bind_socket`] and [`sweep_stale_sockets`] so the rule
/// lives once.
async fn confirm_stale<F, Fut>(mut probe: F, interval: Duration) -> ExistingSocket
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ExistingSocket>,
{
    let first = probe().await;
    if !matches!(first, ExistingSocket::Stale) {
        return first;
    }
    tokio::time::sleep(interval).await;
    probe().await
}

/// Poll `probe` every `interval` until it stops reporting `Live`/`Unknown`
/// or `window` elapses, whichever comes first. Returns the last verdict —
/// `Stale` (or an `Unknown` that never resolved) once seen, otherwise the
/// verdict standing when the window runs out.
///
/// Takes the probe as a closure so [`HookListener::bind_socket`]'s retry
/// policy is exercisable without a real socket or a real 10-second wait: a
/// test injects a probe that flips from `Live` to `Stale` after a fixed
/// number of calls, plus a millisecond-scale `interval`/`window`.
async fn wait_for_socket_to_clear<F, Fut>(
    mut probe: F,
    interval: Duration,
    window: Duration,
) -> ExistingSocket
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ExistingSocket>,
{
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let verdict = probe().await;
        if !matches!(verdict, ExistingSocket::Live | ExistingSocket::Unknown) {
            return verdict;
        }
        if tokio::time::Instant::now() >= deadline {
            return verdict;
        }
        tokio::time::sleep(interval).await;
    }
}

/// Connect to a hook socket, send an event, and return the response.
///
/// This is the client side — used by `kaijutsu-mcp hook` subcommand.
/// Fail-open: returns `Ok(None)` if the socket doesn't exist.
pub async fn send_hook_event(
    socket_path: &Path,
    event_json: &str,
) -> anyhow::Result<Option<String>> {
    if !socket_path.exists() {
        return Ok(None);
    }

    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let (reader, mut writer) = stream.into_split();

    // Send event as a single JSON line
    writer.write_all(event_json.as_bytes()).await?;
    if !event_json.ends_with('\n') {
        writer.write_all(b"\n").await?;
    }
    writer.shutdown().await?;

    // Read response
    let mut buf_reader = BufReader::new(reader);
    let mut response = String::new();
    buf_reader.read_line(&mut response).await?;

    Ok(Some(response))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use kaijutsu_types::DocKind;

    use super::*;

    // -- session id policy --

    #[test]
    fn the_first_event_carried_id_names_the_session() {
        assert!(should_adopt_session_id(None, "tool.before", "83768815-this"));
    }

    /// Once the session has an id, only `session.start` renames it.
    #[test]
    fn a_named_session_is_renamed_only_by_session_start() {
        assert!(!should_adopt_session_id(Some("83768815-this"), "tool.before", "other-session"));
        assert!(should_adopt_session_id(Some("83768815-this"), "session.start", "4e1d0c2a-next"));
    }

    /// An empty id names no session: adopting it would make every real id
    /// that follows look foreign.
    #[test]
    fn an_empty_session_id_names_nothing() {
        assert!(!should_adopt_session_id(None, "session.start", ""));
        assert!(!should_adopt_session_id(Some("83768815-this"), "session.start", " "));
        assert!(!is_foreign_session(Some("83768815-this"), Some("")));
    }

    #[test]
    fn the_same_session_id_is_not_adopted_again() {
        assert!(!should_adopt_session_id(Some("83768815-this"), "session.start", "83768815-this"));
        assert!(!should_adopt_session_id(Some("83768815-this"), "tool.before", "83768815-this"));
    }

    /// A host-supplied id is as good as an event-carried one: its own
    /// `session.end` records.
    #[test]
    fn a_matching_session_end_records() {
        assert!(should_record_session_end(Some("83768815-this"), Some("83768815-this")));
    }

    #[test]
    fn another_sessions_end_does_not_record() {
        assert!(!should_record_session_end(Some("83768815-this"), Some("other-session")));
    }

    #[test]
    fn a_session_end_without_ids_does_not_record() {
        assert!(!should_record_session_end(None, Some("some-session")));
        assert!(!should_record_session_end(Some("83768815-this"), None));
        assert!(!should_record_session_end(None, None));
    }

    #[test]
    fn only_two_different_ids_make_an_event_foreign() {
        assert!(is_foreign_session(Some("83768815-this"), Some("other-session")));
        assert!(!is_foreign_session(Some("83768815-this"), Some("83768815-this")));
        assert!(!is_foreign_session(None, Some("other-session")));
        assert!(!is_foreign_session(Some("83768815-this"), None));
    }

    /// Serve `listener` on a fresh socket under a temp dir and wait until
    /// the socket file exists.
    async fn serve_on_temp_socket(listener: HookListener, tag: &str) -> PathBuf {
        let socket_path = unique_temp_dir(tag).join("hook-test.sock");
        let listener = Arc::new(listener);
        let bg_path = socket_path.clone();
        tokio::spawn(async move {
            let _ = listener.start(bg_path).await;
        });
        for _ in 0..100 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(socket_path.exists(), "hook socket never bound");
        socket_path
    }

    fn prompt_json(session_id: &str) -> String {
        serde_json::json!({
            "event": "prompt.submit",
            "source": "claude-code",
            "session_id": session_id,
            "prompt": "ls",
        })
        .to_string()
    }

    /// An event that names another session writes nothing into this
    /// listener's context.
    #[tokio::test]
    async fn an_event_from_another_session_writes_nothing() {
        let (listener, store, ctx_id) = local_listener_with_context();
        *listener.session_id.lock().unwrap() = Some("70b2c659-this".to_string());
        let socket_path = serve_on_temp_socket(listener, "foreign-event").await;

        send_hook_event(&socket_path, &prompt_json("baefd2dd-other")).await.unwrap();
        let prompts = |store: &SharedBlockStore| {
            store
                .block_snapshots(ctx_id)
                .unwrap()
                .iter()
                .filter(|b| b.role == Role::User)
                .count()
        };
        assert_eq!(prompts(&store), 0, "another session's event must not be recorded");

        send_hook_event(&socket_path, &prompt_json("70b2c659-this")).await.unwrap();
        assert_eq!(prompts(&store), 1, "this session's own event is recorded");
    }

    /// The session id the host handed this process is a fact, and ping
    /// reports it before any hook event arrives.
    #[tokio::test]
    async fn ping_reports_the_host_session_id() {
        let (listener, _store, _ctx_id) = local_listener_with_context();
        *listener.session_id.lock().unwrap() = Some("70b2c659-this".to_string());
        let socket_path = serve_on_temp_socket(listener, "ping-host-id").await;

        let response = send_hook_event(
            &socket_path,
            r#"{"event":"ping","source":"kaijutsu-mcp-hook"}"#,
        )
        .await
        .unwrap()
        .expect("ping must get a response");
        let ping: PingResponse = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(ping.session_id.as_deref(), Some("70b2c659-this"));
    }

    /// `/clear` gives the same host process a new session id, announced by
    /// `session.start`. Only this host's events reach this socket, so the
    /// listener follows the rename.
    #[tokio::test]
    async fn session_start_renames_the_session() {
        let (listener, _store, _ctx_id) = local_listener_with_context();
        *listener.session_id.lock().unwrap() = Some("70b2c659-before".to_string());
        let listener = Arc::new(listener);
        let socket_path = unique_temp_dir("session-start-rename").join("hook-test.sock");
        let bg_listener = Arc::clone(&listener);
        let bg_path = socket_path.clone();
        tokio::spawn(async move {
            let _ = bg_listener.start(bg_path).await;
        });
        for _ in 0..100 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        send_hook_event(
            &socket_path,
            r#"{"event":"session.start","source":"claude-code","session_id":"4e1d0c2a-after"}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            listener.session_id.lock().unwrap().as_deref(),
            Some("4e1d0c2a-after")
        );
    }

    use crate::hook_types::ToolInfo;

    /// Budget overrun returns a permissive response with a visible warning.
    #[tokio::test]
    async fn hook_budget_degrades_to_a_permissive_response_and_explains() {
        let never = std::future::pending::<HookResponse>();
        let response =
            with_hook_budget(Duration::from_millis(10), "tool.after", never).await;

        assert_eq!(
            response.block, "allow",
            "an overrun must never block the user's action"
        );
        let context = response
            .context
            .expect("an overrun must be visible, not silent");
        assert!(
            context.contains("may not have been recorded"),
            "the note must warn that the event may be missing, got: {context}"
        );
    }

    /// Non-vacuity guard for the test above: work that finishes inside the
    /// budget passes its own response through untouched, so the assertion
    /// there is pinning the overrun branch rather than the wrapper always
    /// returning the same thing.
    #[tokio::test]
    async fn hook_budget_passes_fast_work_through_unchanged() {
        let quick = async { HookResponse::allow_with_context("drift note") };
        let response = with_hook_budget(Duration::from_secs(5), "tool.after", quick).await;

        assert_eq!(response.block, "allow");
        assert_eq!(
            response.context.as_deref(),
            Some("drift note"),
            "a response produced inside the budget must not be replaced"
        );
    }

    /// A fresh, empty temp directory for this test, never reused across
    /// tests or runs.
    fn unique_temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kaijutsu-mcp-test-{tag}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn empty_hook_event(event: &str) -> HookEvent {
        HookEvent {
            event: event.to_string(),
            source: "claude-code".to_string(),
            session_id: None,
            timestamp: None,
            cwd: None,
            model: None,
            transcript_path: None,
            tool: None,
            file: None,
            prompt: None,
            response: None,
            reason: None,
            principal_id: None,
            agent_type: None,
            trigger: None,
        }
    }

    /// Serve one connection of `listener` over a socket pair and return what
    /// it answers after `request` bytes arrive and the write side closes.
    async fn exchange(listener: HookListener, request: Vec<u8>) -> String {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let serving = tokio::spawn(async move { listener.handle_connection(server).await });
        let (reader, mut writer) = client.into_split();
        // The server may close before reading everything; ignore the broken pipe.
        let _ = writer.write_all(&request).await;
        let _ = writer.shutdown().await;
        let mut reply = String::new();
        BufReader::new(reader).read_line(&mut reply).await.unwrap();
        let _ = serving.await;
        reply
    }

    /// A hook line past `MAX_HOOK_LINE_BYTES` is refused with an error reply,
    /// not buffered without bound.
    ///
    /// Falsified by an unbounded `read_line`: the oversize line parses as
    /// JSON garbage and the reply is not the size error.
    #[tokio::test]
    async fn an_oversize_hook_line_is_refused_with_an_error() {
        let (listener, _store, _ctx) = local_listener_with_context();
        let mut request = vec![b'x'; MAX_HOOK_LINE_BYTES + 1024];
        request.push(b'\n');
        let reply = exchange(listener, request).await;
        let value: serde_json::Value = serde_json::from_str(reply.trim()).unwrap();
        let error = value["error"].as_str().unwrap_or_default();
        assert!(error.contains("exceeds"), "reply: {reply}");
    }

    /// An event no handler knows answers with an error, not `allow`.
    ///
    /// Falsified by routing the unknown event through `handle_event`, which
    /// answers `{"block":"allow"}`.
    #[tokio::test]
    async fn an_unknown_hook_event_answers_with_an_error() {
        let (listener, _store, _ctx) = local_listener_with_context();
        let event = empty_hook_event("bogus.event");
        let line = format!("{}\n", serde_json::to_string(&event).unwrap());
        let reply = exchange(listener, line.into_bytes()).await;
        let value: serde_json::Value = serde_json::from_str(reply.trim()).unwrap();
        let error = value["error"].as_str().unwrap_or_default();
        assert!(error.contains("bogus.event"), "reply: {reply}");
    }

    /// Every event the adapters emit is one the listener handles.
    #[test]
    fn every_adapter_event_is_a_known_hook_event() {
        for event in [
            "session.start", "session.end", "prompt.submit", "tool.before", "tool.after",
            "tool.error", "agent.stop", "agent.compact", "file.edit", "subagent.start",
            "subagent.stop", "ping",
        ] {
            assert!(KNOWN_HOOK_EVENTS.contains(&event), "{event}");
        }
    }

    fn local_listener_with_context() -> (HookListener, SharedBlockStore, ContextId) {
        let store = kaijutsu_kernel::shared_block_store(PrincipalId::new());
        let ctx_id = ContextId::new();
        store.create_document(ctx_id, DocKind::Conversation, None).unwrap();
        let listener = HookListener::local(store.clone(), ctx_id);
        (listener, store, ctx_id)
    }

    // -- tool calls are not mirrored --

    #[tokio::test]
    async fn tool_events_write_nothing() {
        let (listener, store, ctx_id) = local_listener_with_context();
        for name in ["tool.before", "tool.after", "tool.error", "file.edit"] {
            let mut event = empty_hook_event(name);
            event.tool = Some(ToolInfo {
                name: "Bash".to_string(),
                input: serde_json::json!({"command": "ls"}),
                output: Some("total 0".to_string()),
                error: Some("exit 1".to_string()),
                duration_ms: Some(12),
            });
            listener.process_event(&event).await;
        }
        assert!(
            store.block_snapshots(ctx_id).unwrap().is_empty(),
            "a tool event must write no block"
        );
    }

    // -- item 9: agent.compact --

    #[tokio::test]
    async fn agent_compact_inserts_system_block_with_trigger() {
        let (listener, store, ctx_id) = local_listener_with_context();
        let mut event = empty_hook_event("agent.compact");
        event.trigger = Some("auto".to_string());

        listener.process_event(&event).await;

        let snapshots = store.block_snapshots(ctx_id).unwrap();
        let block = snapshots
            .iter()
            .find(|b| b.role == Role::System && b.content.contains("compaction"))
            .expect("compaction block inserted");
        assert_eq!(block.content, "Context compaction (auto)");
    }

    #[tokio::test]
    async fn agent_compact_without_trigger_omits_parens() {
        let (listener, store, ctx_id) = local_listener_with_context();
        let event = empty_hook_event("agent.compact");

        listener.process_event(&event).await;

        let snapshots = store.block_snapshots(ctx_id).unwrap();
        let block = snapshots
            .iter()
            .find(|b| b.role == Role::System && b.content.contains("compaction"))
            .expect("compaction block inserted");
        assert_eq!(block.content, "Context compaction");
    }

    // -- agent.stop mirrors the reply the hook carries, never a transcript --

    #[tokio::test]
    async fn agent_stop_writes_the_reply_as_a_model_block() {
        let (listener, store, ctx_id) = local_listener_with_context();
        let mut event = empty_hook_event("agent.stop");
        event.response = Some("direct response".to_string());

        listener.process_event(&event).await;

        let snapshots = store.block_snapshots(ctx_id).unwrap();
        let block = snapshots.iter().find(|b| b.role == Role::Model).expect("model block inserted");
        assert_eq!(block.content, "direct response");
    }

    /// A Stop with no reply writes nothing even when a transcript is named:
    /// the transcript is not a source.
    #[tokio::test]
    async fn agent_stop_without_a_reply_writes_nothing_and_ignores_the_transcript() {
        let dir = unique_temp_dir("transcript");
        let transcript_path = dir.join("transcript.jsonl");
        tokio::fs::write(
            &transcript_path,
            concat!(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello back"}]}}"#, "\n"),
        )
        .await
        .unwrap();
        let (listener, store, ctx_id) = local_listener_with_context();
        let mut event = empty_hook_event("agent.stop");
        event.transcript_path = Some(transcript_path.display().to_string());

        listener.process_event(&event).await;

        assert!(store.block_snapshots(ctx_id).unwrap().is_empty());
    }

    // -- hook client routing: its own host's listener or nothing --

    #[test]
    fn claude_pid_names_the_host() {
        assert_eq!(host_pid_for_hook(Some("564812"), 1), Some(564812));
    }

    #[test]
    fn the_parent_pid_names_the_host_without_claude_pid() {
        assert_eq!(host_pid_for_hook(None, 564812), Some(564812));
    }

    #[test]
    fn a_claude_pid_that_is_not_a_pid_drops_the_event() {
        assert_eq!(host_pid_for_hook(Some("not-a-pid"), 564812), None);
    }

    #[test]
    fn a_host_socket_lives_under_the_runtime_dir() {
        assert_eq!(
            hook_socket_in(Path::new("/run/user/1000"), 564812),
            PathBuf::from("/run/user/1000/kaijutsu/hook-564812.sock")
        );
    }

    /// A session's own listener is not bound yet while another host's
    /// listener is live. The event is dropped and the other listener hears
    /// nothing.
    #[tokio::test]
    async fn an_event_never_reaches_another_hosts_listener() {
        let runtime_dir = unique_temp_dir("route-own-only");
        let other = hook_socket_in(&runtime_dir, 111);
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        let heard = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let other_listener = UnixListener::bind(&other).unwrap();
        let heard_bg = Arc::clone(&heard);
        tokio::spawn(async move {
            while let Ok((_stream, _)) = other_listener.accept().await {
                heard_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let own = hook_socket_in(&runtime_dir, host_pid_for_hook(Some("222"), 333).unwrap());
        let delivered = send_hook_event(&own, &prompt_json("83768815-this")).await.unwrap();
        assert!(delivered.is_none(), "no listener of our own: the event is dropped");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(heard.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // -- item 3: stale socket sweep --

    #[tokio::test]
    async fn sweep_removes_stale_but_keeps_live_and_excluded() {
        let dir = unique_temp_dir("sweep");
        let stale = dir.join("hook-stale.sock");
        let live = dir.join("hook-live.sock");
        let keep = dir.join("hook-keep.sock");

        // A "stale" socket: bind, then drop without unlinking. The special
        // file outlives the listener — an unclean exit leaves exactly this
        // behind — and a subsequent connect() gets ECONNREFUSED.
        {
            let _listener = UnixListener::bind(&stale).unwrap();
        }
        assert!(stale.exists(), "socket file must outlive the dropped listener");

        // A live socket — keep the listener alive across the sweep.
        let _live_listener = UnixListener::bind(&live).unwrap();

        // Also stale-looking, but excluded by path — must never be touched.
        {
            let _listener = UnixListener::bind(&keep).unwrap();
        }

        let removed = sweep_stale_sockets(&dir, &keep).await;

        assert_eq!(removed, 1);
        assert!(!stale.exists(), "stale socket must be unlinked");
        assert!(live.exists(), "live socket must survive the sweep");
        assert!(keep.exists(), "keep path must never be touched, even if stale");
    }

    #[tokio::test]
    async fn sweep_on_missing_dir_is_a_noop() {
        let dir = unique_temp_dir("sweep-missing").join("does-not-exist");
        let removed = sweep_stale_sockets(&dir, Path::new("/nonexistent/keep.sock")).await;
        assert_eq!(removed, 0);
    }

    // -- item 3: bind_socket must not steal a live listener's path --

    #[tokio::test]
    async fn bind_socket_succeeds_on_a_fresh_path() {
        let dir = unique_temp_dir("bind-fresh");
        let path = dir.join("hook-fresh.sock");
        let listener = HookListener::bind_socket(&path).await.expect("fresh bind must succeed");
        assert!(path.exists());
        drop(listener);
    }

    #[tokio::test]
    async fn bind_socket_reclaims_a_stale_socket_file() {
        let dir = unique_temp_dir("bind-stale");
        let path = dir.join("hook-stale.sock");
        {
            // Bind and drop without unlinking — the special file outlives
            // the dropped listener, exactly like an unclean exit.
            let _listener = UnixListener::bind(&path).unwrap();
        }
        assert!(path.exists());

        let listener = HookListener::bind_socket(&path)
            .await
            .expect("a stale socket file must be reclaimed, not refused");
        assert!(path.exists());
        drop(listener);
    }

    /// The defect this closes: two successive processes computing the same
    /// PPID-derived path used to unlink-then-rebind unconditionally, so a
    /// still-alive predecessor's socket special file was silently replaced
    /// out from under it — the predecessor kept running but nothing could
    /// reach it by that path any more. `bind_socket` must refuse instead.
    #[tokio::test]
    async fn bind_socket_refuses_to_steal_a_live_listeners_path() {
        let dir = unique_temp_dir("bind-live");
        let path = dir.join("hook-live.sock");
        let live_listener = UnixListener::bind(&path).unwrap();

        // Real bind_socket() would wait out the full production
        // BIND_RETRY_WINDOW (10s) before giving up — same code path,
        // exercised here with a millisecond-scale window so the test stays
        // fast.
        let result = HookListener::bind_socket_with_retry(
            &path,
            Duration::from_millis(5),
            Duration::from_millis(30),
        )
        .await;
        assert!(
            result.is_err(),
            "binding over a live listener's path must fail loudly, not silently rebind"
        );

        // The original listener must still be reachable at the same path —
        // proof nothing stole it.
        let connect = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::net::UnixStream::connect(&path),
        )
        .await;
        assert!(
            connect.is_ok() && connect.unwrap().is_ok(),
            "the original live listener must still be reachable after the refused bind"
        );
        drop(live_listener);
    }

    /// The defect this closes: the hook socket path is per hosting-process
    /// PID and stable across `kaijutsu-mcp` reconnects, so a predecessor
    /// still finishing its own shutdown reads as `Live`/`Unknown` for a
    /// moment. `bind_socket` used to refuse permanently on that first
    /// probe; it must instead wait for the path to clear and bind as soon
    /// as it does, within `BIND_RETRY_WINDOW`.
    #[tokio::test]
    async fn bind_socket_binds_once_a_live_predecessor_exits_within_the_window() {
        let dir = unique_temp_dir("bind-retry-clears");
        let path = dir.join("hook-retry-clears.sock");
        let live_listener = UnixListener::bind(&path).unwrap();

        let path_for_task = path.clone();
        let unlink_after_a_beat = tokio::spawn(async move {
            // Simulate the predecessor's shutdown completing shortly after
            // the successor starts probing.
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(live_listener);
            tokio::fs::remove_file(&path_for_task).await.unwrap();
        });

        let listener = HookListener::bind_socket_with_retry(
            &path,
            Duration::from_millis(5),
            Duration::from_millis(500),
        )
        .await
        .expect("a predecessor that clears within the window must be waited out, not refused");
        assert!(path.exists());

        unlink_after_a_beat.await.unwrap();
        drop(listener);
    }

    // -- wait_for_socket_to_clear: the pure retry loop bind_socket delegates to --

    #[tokio::test]
    async fn wait_for_socket_to_clear_binds_once_probe_goes_stale_within_window() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if n < 2 { ExistingSocket::Live } else { ExistingSocket::Stale }
            }
        };

        let verdict =
            wait_for_socket_to_clear(probe, Duration::from_millis(5), Duration::from_millis(500))
                .await;

        assert!(
            matches!(verdict, ExistingSocket::Stale),
            "must resolve Stale once the probe reports it within the window"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "must stop polling as soon as the path clears, not keep going to the deadline"
        );
    }

    #[tokio::test]
    async fn wait_for_socket_to_clear_refuses_when_live_for_the_whole_window() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { ExistingSocket::Live }
        };

        let verdict =
            wait_for_socket_to_clear(probe, Duration::from_millis(5), Duration::from_millis(30))
                .await;

        assert!(
            matches!(verdict, ExistingSocket::Live),
            "a path Live for the whole window must come back Live, not silently resolve"
        );
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) > 1,
            "must have actually polled more than once across the window"
        );
    }

    #[tokio::test]
    async fn wait_for_socket_to_clear_returns_immediately_when_already_stale() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { ExistingSocket::Stale }
        };

        let start = tokio::time::Instant::now();
        let verdict = wait_for_socket_to_clear(
            probe,
            Duration::from_millis(5),
            Duration::from_secs(10),
        )
        .await;
        let elapsed = start.elapsed();

        assert!(matches!(verdict, ExistingSocket::Stale));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "must probe exactly once");
        assert!(
            elapsed < Duration::from_millis(200),
            "an already-stale path must bind at once, not wait out any part of a 10s window \
             (elapsed: {elapsed:?})"
        );
    }

    // -- confirm_stale: a raw Stale verdict is provisional, not final --

    #[tokio::test]
    async fn confirm_stale_does_not_confirm_when_the_second_probe_says_live() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { if n == 0 { ExistingSocket::Stale } else { ExistingSocket::Live } }
        };

        let verdict = confirm_stale(probe, Duration::from_millis(5)).await;

        assert!(
            matches!(verdict, ExistingSocket::Live),
            "a momentarily-refused live listener (a full accept backlog reads ECONNREFUSED \
             on BSD-derived systems, same as a dead listener) must not be confirmed stale"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "must re-probe exactly once before trusting a Stale verdict"
        );
    }

    #[tokio::test]
    async fn confirm_stale_confirms_when_the_second_probe_agrees() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { ExistingSocket::Stale }
        };

        let verdict = confirm_stale(probe, Duration::from_millis(5)).await;

        assert!(
            matches!(verdict, ExistingSocket::Stale),
            "two agreeing Stale probes must confirm the verdict"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "must probe exactly twice: once, then once more to confirm"
        );
    }

    #[tokio::test]
    async fn confirm_stale_does_not_wait_when_the_first_probe_is_not_stale() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { ExistingSocket::Live }
        };

        let start = tokio::time::Instant::now();
        let verdict = confirm_stale(probe, Duration::from_secs(10)).await;
        let elapsed = start.elapsed();

        assert!(matches!(verdict, ExistingSocket::Live));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "must probe exactly once");
        assert!(
            elapsed < Duration::from_millis(200),
            "a non-Stale first verdict must return at once, never wait out the confirmation \
             interval (elapsed: {elapsed:?})"
        );
    }

    #[tokio::test]
    async fn probe_socket_or_gone_treats_a_missing_path_as_stale() {
        let dir = unique_temp_dir("probe-gone");
        let path = dir.join("hook-never-existed.sock");
        assert!(!path.exists());

        let verdict = probe_socket_or_gone(&path).await;

        assert!(
            matches!(verdict, ExistingSocket::Stale),
            "a path that was never bound (or already vanished) has nothing left to steal"
        );
    }

    #[tokio::test]
    async fn antigravity_keeps_drift_until_the_next_eligible_hook() {
        use crate::hook_adapter::HookSource;
        let source = HookSource::Antigravity;
        let (listener, _store, ctx) = local_listener_with_context();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("transcript_full.jsonl");
        std::fs::write(&log, "").unwrap();
        listener.subscriptions.push_local_drift(ctx, crate::subscriptions::DriftRecord {
            id: 1,
            source_ctx: ContextId::new().to_hex(),
            target_ctx: ctx.to_hex(),
            content: "check the score".into(),
            source_model: "test-model".into(),
            drift_kind: "push".into(),
            created_at: 100,
        });
        let event = |name: &str| source.adapt(serde_json::json!({
            "conversationId": "session-a", "hookEventName": name, "transcriptPath": log
        })).unwrap();
        for (name, normalized) in [
            ("PreToolUse", "tool.before"),
            ("PostToolUse", "tool.after"),
            ("PostInvocation", "agent.stop"),
            ("Stop", "agent.stop"),
            ("PostToolUseFailure", "tool.error"),
            ("SessionEnd", "session.end"),
        ] {
            let hook = event(name);
            assert_eq!(hook.event, normalized);
            let reply = listener.handle_event(hook).await;
            assert_eq!(reply.context, None, "{name} must not consume drift");
            assert_eq!(source.response(name, &reply), None);
        }
        let guard = listener.subscriptions.register_subscriber(vec![crate::subscriptions::SubscriptionUri::Drift(ctx)]);
        assert_eq!(listener.handle_event(event("PreInvocation")).await.context, None);
        drop(guard);

        // PreInvocation receives drift as injectSteps.
        let first = source.adapt(serde_json::json!({
            "conversationId": "session-a",
            "hookEventName": "PreInvocation",
            "transcriptPath": log
        })).unwrap();
        let reply = listener.handle_event(first).await;
        let output = source.response("PreInvocation", &reply).expect("PreInvocation receives the drift");
        let json: serde_json::Value = serde_json::from_str(&output).unwrap();
        let injected = json["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(injected.contains("check the score"), "unexpected injectSteps payload: {output}");

        // A later PreInvocation still delivers newly arrived drift.
        listener.subscriptions.push_local_drift(ctx, crate::subscriptions::DriftRecord {
            id: 2,
            source_ctx: ContextId::new().to_hex(),
            target_ctx: ctx.to_hex(),
            content: "mid-turn update".into(),
            source_model: "test-model".into(),
            drift_kind: "push".into(),
            created_at: 101,
        });
        let second = source.adapt(serde_json::json!({
            "conversationId": "session-a",
            "hookEventName": "PreInvocation",
            "transcriptPath": log
        })).unwrap();
        let reply2 = listener.handle_event(second).await;
        let output2 = source.response("PreInvocation", &reply2).expect("follow-up PreInvocation receives drift");
        let json2: serde_json::Value = serde_json::from_str(&output2).unwrap();
        assert!(
            json2["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("mid-turn update")
        );

        let again = listener.handle_event(event("PreInvocation")).await;
        assert_eq!(source.response("PreInvocation", &again), None);
    }

    #[tokio::test]
    async fn an_unreadable_session_log_is_reported_and_nothing_is_mirrored() {
        use crate::hook_adapter::HookSource;
        let (listener, store, ctx) = local_listener_with_context();
        let event = HookSource::Antigravity
            .adapt(serde_json::json!({"conversationId": "s", "hookEventName": "PreInvocation",
                "lastUserInput": "hello", "transcriptPath": "/nonexistent/transcript_full.jsonl"}))
            .unwrap();
        let reply = listener.handle_event(event).await;
        let note = reply.context.expect("the failure is in the reply");
        assert!(note.contains("could not read the session log"), "{note}");
        assert!(store.block_snapshots(ctx).unwrap().is_empty(), "a prompt without its position could repeat");
    }

    #[tokio::test]
    async fn a_locally_mirrored_tool_call_is_done() {
        use crate::hook_adapter::HookSource;
        let (listener, store, ctx) = local_listener_with_context();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("transcript_full.jsonl");
        std::fs::write(&log, "{\"step_index\":0,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[{\"name\":\"ls\",\"args\":{}}]}\n").unwrap();
        let event = HookSource::Antigravity
            .adapt(serde_json::json!({"conversationId": "s", "hookEventName": "Stop", "transcriptPath": log}))
            .unwrap();
        listener.handle_event(event).await;
        listener.finish_mirrors().await;
        let call = store.block_snapshots(ctx).unwrap().into_iter().find(|b| b.kind == BlockKind::ToolCall).expect("the call");
        assert_eq!(call.status, Status::Done);
    }

    #[tokio::test]
    async fn claude_and_codex_keep_drift_past_turn_end_hooks() {
        use crate::hook_adapter::HookSource;
        for source in [HookSource::Claude, HookSource::Codex] {
            let (listener, _store, ctx) = local_listener_with_context();
            listener.subscriptions.push_local_drift(ctx, crate::subscriptions::DriftRecord {
                id: 1,
                source_ctx: ContextId::new().to_hex(),
                target_ctx: ctx.to_hex(),
                content: "check the score".into(),
                source_model: "test-model".into(),
                drift_kind: "push".into(),
                created_at: 100,
            });
            let event = |name: &str| source.adapt(serde_json::json!({
                "session_id": "session-a", "hook_event_name": name,
                "agent_id": "helper-1", "last_assistant_message": "finished",
            })).unwrap();
            // The host prints nothing for these, so a drift taken here is lost.
            for name in ["Stop", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd"] {
                let reply = listener.handle_event(event(name)).await;
                assert!(
                    !reply.context.as_deref().unwrap_or_default().contains("check the score"),
                    "{source:?} {name} must not consume drift it cannot deliver"
                );
                assert_eq!(source.response(name, &reply), None, "{source:?} {name}");
            }
            // A prompt is the main agent's: no principal.
            let prompt = || source.adapt(serde_json::json!({
                "session_id": "session-a", "hook_event_name": "UserPromptSubmit", "prompt": "next",
            })).unwrap();
            let reply = listener.handle_event(prompt()).await;
            let output = source.response("UserPromptSubmit", &reply)
                .expect("the next eligible hook receives the drift");
            assert!(output.contains("check the score"), "{source:?}: {output}");
            let again = listener.handle_event(prompt()).await;
            assert!(!again.context.as_deref().unwrap_or_default().contains("check the score"), "{source:?}");
        }

        // A source no adapter names still takes drift on any event.
        let (listener, _store, ctx) = local_listener_with_context();
        listener.subscriptions.push_local_drift(ctx, crate::subscriptions::DriftRecord {
            id: 2,
            source_ctx: ContextId::new().to_hex(),
            target_ctx: ctx.to_hex(),
            content: "raw producer".into(),
            source_model: "test-model".into(),
            drift_kind: "push".into(),
            created_at: 100,
        });
        let mut raw = empty_hook_event("agent.stop");
        raw.source = "raw-producer".to_string();
        let reply = listener.handle_event(raw).await;
        assert!(reply.context.as_deref().unwrap_or_default().contains("raw producer"), "{reply:?}");
    }

    /// Claude's `agent_id` and Codex's `agent_id`/`subagent_id` name a
    /// principal; its drift is not the main context's to give away.
    #[tokio::test]
    async fn an_event_naming_a_principal_leaves_the_main_contexts_drift_queued() {
        use crate::hook_adapter::HookSource;
        let payloads = [
            (HookSource::Claude, serde_json::json!({"agent_id": "a-1", "agent_type": "Explore"})),
            (HookSource::Codex, serde_json::json!({"agent_id": "a-1", "agent_type": "Explore"})),
            (HookSource::Codex, serde_json::json!({"subagent_id": "a-1", "subagent_type": "Explore"})),
        ];
        for (source, extra) in payloads {
            let (listener, _store, ctx) = local_listener_with_context();
            listener.subscriptions.push_local_drift(ctx, crate::subscriptions::DriftRecord {
                id: 1,
                source_ctx: ContextId::new().to_hex(),
                target_ctx: ctx.to_hex(),
                content: "main only".into(),
                source_model: "test-model".into(),
                drift_kind: "push".into(),
                created_at: 100,
            });
            let mut native = serde_json::json!({
                "session_id": "session-a", "hook_event_name": "PostToolUse",
                "tool_name": "Bash", "tool_input": {"command": "ls"},
            });
            native.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let from_subagent = listener.handle_event(source.adapt(native).unwrap()).await;
            assert_eq!(from_subagent.context, None, "{source:?}: a principal takes no main-context drift");

            let main = source.adapt(serde_json::json!({
                "session_id": "session-a", "hook_event_name": "PostToolUse",
                "tool_name": "Bash", "tool_input": {"command": "ls"},
            })).unwrap();
            let delivered = listener.handle_event(main.clone()).await;
            assert!(delivered.context.as_deref().unwrap_or_default().contains("main only"), "{source:?}: {delivered:?}");
            assert_eq!(listener.handle_event(main).await.context, None, "{source:?}: once");
        }
    }

    #[tokio::test]
    async fn maybe_inject_drift_suppresses_when_drift_subscriber_active() {
        let (listener, _store, ctx_id) = local_listener_with_context();
        let hub = crate::subscriptions::SubscriptionHub::new();
        let listener = listener.with_subscriptions(hub.clone());

        let src_ctx = ContextId::new();
        hub.push_local_drift(
            ctx_id,
            crate::subscriptions::DriftRecord {
                id: 1,
                source_ctx: src_ctx.to_hex(),
                target_ctx: ctx_id.to_hex(),
                content: "important drift".to_string(),
                source_model: "test-model".to_string(),
                drift_kind: "push".to_string(),
                created_at: 100,
            },
        );

        // Active drift subscriber suppresses hook injection and leaves the drift queued.
        let guard = hub.register_subscriber(vec![
            crate::subscriptions::SubscriptionUri::Drift(ctx_id),
        ]);
        let suppressed = listener.maybe_inject_drift(&empty_hook_event("tool.before")).await;
        assert_eq!(
            suppressed.context, None,
            "hook drift injection must be suppressed while a drift subscriber is active"
        );

        // Dropping the subscriber restores hook fallback delivery.
        drop(guard);
        // Claude can return context on tool.error, unlike Antigravity.
        let injected = listener.handle_event(empty_hook_event("tool.error")).await;
        let ctx_text = injected
            .context
            .expect("drift should be injected once no subscriber is active");
        assert!(
            ctx_text.contains("important drift"),
            "expected drift content in hook context, got: {ctx_text}"
        );
    }
}
