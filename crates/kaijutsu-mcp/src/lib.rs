//! MCP server exposing the kaijutsu kernel.
//!
//! Provides tools for document and block manipulation via Model Context Protocol,
//! enabling agents like Claude Code and opencode to collaborate
//! on shared kernel state.
//!
//! ## Backends
//!
//! - **Local**: In-memory ephemeral store for testing
//! - **Remote**: SSH + Cap'n Proto RPC to kaijutsu-server (shared state)
//!
//! ## Module Structure
//!
//! - `models`: Request and response types for MCP tools
//! - `helpers`: Parsing and utility functions
//! - `tree`: DAG visualization as ASCII tree

mod helpers;
pub mod hook_listener;
pub mod hook_adapter;
pub mod hook_types;
mod log_mirror;
#[doc(hidden)]
pub mod mirror_queue;
mod models;
pub mod pane;
pub mod session_binding;
pub mod session_log;
mod skills;
pub mod subscriptions;
mod tree;

use regex::Regex;

/// Wrapper that aborts a tokio task when the last reference is dropped.
#[derive(Clone)]
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{
        router::prompt::PromptRouter, router::tool::ToolRouter, wrapper::Parameters,
    },
    model::{
        CallToolResponse,
        CallToolResult,
        // Resource types
        CancelledNotificationParam,
        ContentBlock,
        // Completion types
        CompleteRequestParams,
        CompleteResult,
        CompletionInfo,
        // Prompt types
        GetPromptResult,
        // SEP-2640 skills extension
        GetSkillRequestParams,
        GetSkillResult,
        ListSkillsResult,
        ListResourceTemplatesResult,
        ListResourcesResult,
        PaginatedRequestParams,
        // Progress notifications (delegated-turn narration on `shell`)
        ProgressNotificationParam,
        ProgressToken,
        PromptMessage,
        ReadResourceRequestParams,
        ReadResourceResponse,
        ReadResourceResult,
        RequestId,
        Resource,
        ResourceContents,
        ResourceTemplate,
        RequestMetaObject,
        Role,
        // Protocol negotiation
        ProtocolVersion,
        // Server types
        ServerCapabilities,
        ServerConfig,
        SubscriptionFilter,
    },
    prompt, prompt_handler, prompt_router,
    schemars::JsonSchema,
    service::{NotificationContext, Peer, RequestContext, SubscriptionContext, SubscriptionSendError},
    tool, tool_handler, tool_router,
};
// Logging is deprecated by SEP-2577 (rmcp 1.8.0+) — kaijutsu still wants to
// advertise `logging/setLevel` support for older/unmigrated peers, so this
// stays wired up rather than being silently dropped; see the matching
// `#[allow(deprecated)]` at each use site below.
#[allow(deprecated)]
use rmcp::model::{LoggingLevel, SetLevelRequestParams};

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

use kaijutsu_client::{
    ActorHandle, CallError, HostKeyPolicy, KeySource, ServerEvent,
    SshConfig, TurnCompletedStopReason, spawn_actor,
};
use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContextId, ConversationDAG, PrincipalId};
use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
use kaijutsu_kernel::{SharedBlockStore, shared_block_store};
use tracing::Instrument as _;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

// Re-export public types
use helpers::*;
pub use models::*;
use subscriptions::{DriftRecord, SubscriptionHub, SubscriptionUri};
use tree::format_dag_tree;

/// This process's peer `instance` — minted once, stable for the process's
/// life, distinct from every other `kaijutsu-mcp` process. The server dedupes
/// FlowBus block-event subscriptions by `(principal, instance)`: a literal
/// constant here would make every MCP process for one principal claim the
/// same slot, so whichever subscribed last silently steals the block-event
/// bridge from the others. Mirrors
/// `app_peer_instance()` in `kaijutsu-app/src/connection/actor_plugin.rs`.
fn mcp_peer_instance() -> &'static str {
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| format!("kaijutsu-mcp-{}", uuid::Uuid::new_v4()))
}

/// Peer nick for an MCP session (`"mcp/<label>"`, per `docs/rings.md`).
fn peer_nick_for_label(label: &str) -> String {
    format!("mcp/{label}")
}

// Prompt Argument Types

/// Arguments for the `analyze_document` prompt.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Parameters for analyzing a context document.")]
pub struct AnalyzeDocumentArgs {
    #[schemars(description = "Context ID to analyze.")]
    pub document_id: String,
    #[schemars(description = "Focus area: 'structure', 'content', 'activity', or 'all' (default).")]
    pub focus: Option<String>,
}

/// Arguments for the `search_context` prompt.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Parameters for searching blocks by regex.")]
pub struct SearchContextArgs {
    #[schemars(description = "Regex pattern to match against block lines.")]
    pub query: String,
    #[schemars(description = "Optional context ID to limit the search.")]
    pub document_id: Option<String>,
}

/// Arguments for the `editing_assistant` prompt.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Parameters for preparing a block edit.")]
pub struct EditingAssistantArgs {
    #[schemars(description = "Block ID to edit.")]
    pub block_id: String,
    #[schemars(description = "Edit goal: 'refine' (default), 'expand', 'summarize', or 'fix'.")]
    pub edit_type: Option<String>,
}

// Backend Abstraction

/// Backend for block operations - either local or remote via RPC.
///
/// The Remote backend syncs state from kaijutsu-server at connection time,
/// then operates on a local cache. Full bidirectional sync is a future enhancement.
#[derive(Clone)]
pub enum Backend {
    /// In-memory local store (ephemeral)
    Local(SharedBlockStore),
    /// Connected to kaijutsu-server - state synced into local store
    Remote(RemoteState),
}

/// Outcome of `execute_and_poll_shell` — passed to per-tool JSON builders.
///
/// `Done` carries the completed ToolResult snapshot. The other variants
/// describe failure modes that don't have a snapshot to read but still
/// have useful diagnostic info (block id, elapsed time).
enum ShellCompletion {
    Done {
        // Boxed: BlockSnapshot dwarfs the other variants' payloads (984 vs
        // 56 bytes), so every ShellCompletion value would otherwise pay for
        // the largest variant (large_enum_variant).
        snapshot: Box<kaijutsu_types::BlockSnapshot>,
        elapsed_ms: u64,
    },
    Timeout {
        cmd_block_id: BlockId,
        timeout_secs: u64,
        elapsed_ms: u64,
    },
    /// Reserved for connection-loss detection. The current authoritative poll
    /// (`execute_and_poll_shell`) degrades a mid-command disconnect to
    /// `Timeout` (it waits on `change` rather than the raw event stream);
    /// this variant + its `to_json` arm are kept for when the poll learns to
    /// surface a closed connection directly.
    #[allow(dead_code)]
    StreamClosed {
        cmd_block_id: BlockId,
        elapsed_ms: u64,
    },
}

impl ShellCompletion {
    /// Wrap the envelope as a tool result.
    ///
    /// `CallToolResult::structured` puts the JSON in **both** places:
    /// `content` as text and `structuredContent` as a real object. Clients
    /// that understand the structured field stop re-parsing a string; clients
    /// that don't still read the text.
    ///
    /// A command that exits nonzero sets `isError`, matching the in-kernel
    /// `shell` tool — one tool name, one error rule. The envelope still says
    /// what happened in `exit_code` and `status`, so a caller that wants the
    /// finer distinction (a program kaish refused vs. one that ran and
    /// failed) reads the field rather than the flag.
    #[cfg(test)]
    fn to_tool_result(&self) -> CallToolResult {
        shell_tool_result(&self.to_envelope(), true)
    }

    /// The envelope as a real `serde_json::Value`.
    ///
    /// The shape is `kaijutsu_types::shell_envelope::ShellEnvelope`, shared
    /// with the in-kernel `shell` tool so the same tool name returns the same
    /// keys whichever path served the call. Fields this path cannot know stay
    /// `null` — `did_spill` and `latch` ride kaish's `ExecResult`, and `cwd`
    /// the kernel's settlement, neither of which reaches a block snapshot.
    /// `warning` is set after this, from the context's stored cwd.
    ///
    /// `cfg(test)`: production reaches the envelope through `to_tool_result`,
    /// which needs the typed value to decide the error flag. The tests read
    /// the JSON a caller sees.
    #[cfg(test)]
    fn to_value(&self) -> serde_json::Value {
        self.to_envelope().to_value()
    }

    /// The shared envelope this completion describes.
    fn to_envelope(&self) -> ShellEnvelope {
        match self {
            Self::Done {
                snapshot,
                elapsed_ms,
            } => {
                // Keep `null` when exit_code hasn't replicated rather than fabricating 0/1.
                let exit_code = snapshot.exit_code.map(i64::from);
                // The exit code decides the status when there is one, so the
                // status and the exit code can never disagree. Without a code
                // the block's own status is the best available answer.
                let status = match exit_code {
                    Some(code) => ShellEnvelope::status_for_exit(code),
                    None => match snapshot.status {
                        kaijutsu_types::Status::Error => ShellStatus::Error,
                        _ => ShellStatus::Done,
                    },
                };
                let mut env = ShellEnvelope::new(status);
                // stdout lives in the block content; stderr is its own field
                // (split at the source — see shell_execute). Empty string
                // when unset.
                env.stdout = snapshot.content.clone();
                env.stderr = snapshot.stderr.clone().unwrap_or_default();
                env.exit_code = exit_code;
                env.block_id = Some(snapshot.id.to_key());
                env.content_type = Some(snapshot.content_type.as_mime().to_string());
                env.ephemeral = Some(snapshot.ephemeral);
                env.elapsed_ms = Some(*elapsed_ms);
                // `to_json()` is OutputData's semantic form — rich_json
                // verbatim when the producer set one (e.g. `kj` structured
                // payloads), else inferred from the node tree. The raw
                // `serde_json::to_value(o)` struct shape (`{headers,root,
                // rich_json}`) is an internal wire representation, not what
                // agents want to consume.
                env.data = snapshot.output.as_ref().map(|o| o.to_json());
                env
            }
            Self::Timeout {
                cmd_block_id,
                timeout_secs,
                elapsed_ms,
            } => {
                let mut env = ShellEnvelope::new(ShellStatus::Timeout);
                env.exit_code = Some(-1);
                env.block_id = Some(cmd_block_id.to_key());
                env.elapsed_ms = Some(*elapsed_ms);
                env.error = Some(format!(
                    "Timeout after {timeout_secs}s waiting for command"
                ));
                env
            }
            Self::StreamClosed {
                cmd_block_id,
                elapsed_ms,
            } => {
                let mut env = ShellEnvelope::new(ShellStatus::StreamClosed);
                env.exit_code = Some(-1);
                env.block_id = Some(cmd_block_id.to_key());
                env.elapsed_ms = Some(*elapsed_ms);
                env.error = Some("Event stream closed before completion".into());
                env
            }
        }
    }
}

/// A `shell` call's tool result: [`shell_text`] as `content`, the model's
/// reading, and for a scripted bridge (`structured`) the whole envelope as
/// `structuredContent`. An agent host gets the text alone, because Claude
/// Code shows the model `structuredContent` whenever it is there. A nonzero
/// exit sets `isError`, matching the in-kernel `shell` tool.
fn shell_tool_result(envelope: &ShellEnvelope, structured: bool) -> CallToolResult {
    let text = vec![ContentBlock::text(shell_text(envelope))];
    if !structured {
        return if envelope.is_error() { CallToolResult::error(text) } else { CallToolResult::success(text) };
    }
    let mut result = if envelope.is_error() {
        CallToolResult::structured_error(envelope.to_value())
    } else {
        CallToolResult::structured(envelope.to_value())
    };
    result.content = text;
    result
}

/// What a model reads from a `shell` call: its stdout (and `[stderr]` and
/// stderr), then one bracketed line for anything the caller must act on: a
/// status other than done, an operation or ask to collect, a warning, an
/// error, truncated output, a changed cwd. As in the in-kernel `shell`
/// (`ShellEnvelope::model_text`), `data` is never shown; `--json` prints it.
fn shell_text(envelope: &ShellEnvelope) -> String {
    let pending = matches!(envelope.status, ShellStatus::Running | ShellStatus::Waiting);
    let mut out = kaijutsu_types::shell_envelope::join_streams(&envelope.stdout, &envelope.stderr);

    let mut notes = Vec::new();
    if envelope.status != ShellStatus::Done {
        notes.push(match envelope.exit_code {
            Some(code) => format!("{}, exit {code}", envelope.status.as_str()),
            None => envelope.status.as_str().to_string(),
        });
    } else if let Some(code) = envelope.exit_code.filter(|code| *code != 0) {
        notes.push(format!("exit {code}"));
    }
    if let Some(ask) = &envelope.ask_id {
        notes.push(format!("waiting on ask {ask}"));
    }
    if pending && let Some(op) = &envelope.operation_id {
        notes.push(format!("collect with `kj wait --operation {op}`"));
    }
    if let Some(error) = &envelope.error {
        notes.push(error.clone());
    }
    if let Some(warning) = &envelope.warning {
        notes.push(format!("warning: {warning}"));
    }
    if envelope.did_spill == Some(true) {
        notes.push("output truncated".to_string());
    }
    if let Some(cwd) = &envelope.cwd {
        notes.push(format!("cwd {cwd}"));
    }
    if !notes.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("[{}]", notes.join("; ")));
    }
    if out.is_empty() {
        out.push_str("(no output)");
    }
    out
}

/// Declared result shape for `shell` (`Tool.outputSchema`) on a scripted
/// bridge. The schema and the envelope are one definition in
/// `kaijutsu-types`, shared with the in-kernel `shell` tool.
fn shell_output_schema() -> std::sync::Arc<rmcp::model::JsonObject> {
    let obj = match ShellEnvelope::output_schema() {
        serde_json::Value::Object(m) => m,
        other => unreachable!("the envelope schema is an object, got {other}"),
    };
    std::sync::Arc::new(obj)
}

/// Remote backend state — persistent actor connection to kaijutsu-server.
///
/// The `ActorHandle` is `Send+Sync` and wraps the `!Send` Cap'n Proto
/// types in a `spawn_local` task with auto-reconnect.
///
/// No context is joined at connect. The first event or tool call that names
/// a session binds it (`RemoteState::ensure_bound`), and the session's own
/// context becomes the joined one.
#[derive(Clone)]
pub struct RemoteState {
    /// Send+Sync actor handle for RPC operations
    pub actor: ActorHandle,
    /// Wake signal: a monotonic generation counter the pulse task bumps
    /// (`send_modify`) on every `ServerEvent` for the joined context. Waiters
    /// (the shell completion poll) `subscribe()` and `await changed()`.
    /// Unlike a bare `Notify`, the watch channel records the version, so a
    /// bump between a waiter's state check and its `changed().await` is not
    /// lost. Purely a hint — every reader treats a bump as "look again", never
    /// as evidence of what changed; see `spawn_pulse_task`.
    pub change: watch::Sender<u64>,
    /// The context this connection acts in: the newest top-level session's.
    pub joined: Arc<tokio::sync::RwLock<Option<JoinedContext>>>,
    /// Sessions bound on this connection; held for a whole bind so two
    /// callers cannot attach the same session twice.
    pub(crate) bindings: Arc<tokio::sync::Mutex<session_binding::SessionBindings>>,
    /// A managed sidecar may only use its existing, verified binding.
    managed_session: Option<session_binding::ManagedSession>,
    /// The context new sessions are attached from, by label or id. `None`
    /// chooses the kernel's only live root (`kaijutsu_client::choose_parent`).
    pub parent: Option<String>,
    /// The character that performs the contexts a bind creates. `None` is
    /// this connection's own character, which must not be a root: a person's
    /// context runs no model.
    pub character: Option<String>,
    /// Coalesced resource subscription hub fed by `spawn_pulse_task`.
    pub subscriptions: SubscriptionHub,
}

/// The context the connection acts in, published by `finish_join`.
#[derive(Clone)]
pub struct JoinedContext {
    /// Context ID we joined
    pub context_id: kaijutsu_types::ContextId,
    /// The kernel's label for it.
    pub label: String,
    /// Abort handle for the pulse task (see `spawn_pulse_task`) — the sole
    /// remaining consumer of the actor's event broadcast in this process.
    _pulse_task: Arc<AbortOnDrop>,
}

impl JoinedContext {
    /// Testing seam: abort the pulse task without touching the connection or
    /// joined state otherwise. `remote.change` then never advances on its own
    /// for this context, reproducing the client-visible symptom of a
    /// server-reaped FlowBus bridge (see `SubscriberHealth`) without needing
    /// to actually starve a real one server-side. Exists for
    /// `tests/e2e_shell.rs` (`shell_survives_dead_event_feed`) and
    /// `tests/cold_reads_e2e.rs` to exercise the poll-floor / direct-RPC
    /// fallback end-to-end; production code never calls this.
    pub fn debug_kill_event_listener(&self) {
        self._pulse_task.0.abort();
    }
}

/// Spawn the pulse task consuming the actor's event broadcast.
///
/// Each received `ServerEvent` is classified into `subscriptions` (for
/// coalesced `subscriptions/listen` delivery and `/events`/`/turns` reads) and
/// bumps `change` so `execute_and_poll_shell` wakes early. A broadcast `Lagged`
/// bumps `change` too. `Closed` exits the loop.
fn spawn_pulse_task(
    actor: ActorHandle,
    change: watch::Sender<u64>,
    subscriptions: SubscriptionHub,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut event_rx = actor.subscribe_events();
        loop {
            match event_rx.recv().await {
                Ok(event) => {
                    subscriptions.record_server_event(&event);
                    change.send_modify(|g| *g = g.wrapping_add(1));
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!("pulse task: lagged by {n} events, bumping anyway");
                    change.send_modify(|g| *g = g.wrapping_add(1));
                }
                Err(broadcast::error::RecvError::Closed) => {
                    tracing::debug!("pulse task: event stream closed, exiting");
                    break;
                }
            }
        }
    })
}

/// Publish `context_id` as the joined context: spawn the pulse task and
/// record it in `remote.joined`. Writing a fresh `JoinedContext` drops the
/// previous one, and its `AbortOnDrop` tears down the old pulse task.
pub(crate) async fn finish_join(remote: &RemoteState, context_id: ContextId, label: String) {
    // Bumps `remote.change` on every server event, so the shell completion
    // poll can wake early instead of relying purely on its floor cadence.
    let pulse_join = spawn_pulse_task(
        remote.actor.clone(),
        remote.change.clone(),
        remote.subscriptions.clone(),
    );
    let pulse_abort = pulse_join.abort_handle();

    // Not fatal if it exits or panics (the shell poll falls back to its own
    // floor cadence), but surface it loudly instead of degrading silently.
    let sup_ctx = context_id;
    tokio::spawn(async move {
        match pulse_join.await {
            Ok(()) => tracing::warn!(
                context_id = %sup_ctx,
                "MCP pulse task exited (event stream closed); shell completion polls \
                 lose their early-wake hint and fall back to floor cadence — reconnect needed",
            ),
            Err(e) if e.is_cancelled() => tracing::debug!(
                context_id = %sup_ctx,
                "MCP pulse task cancelled (session teardown)",
            ),
            Err(e) => tracing::error!(
                context_id = %sup_ctx,
                "MCP pulse task PANICKED: {e}; shell completion polls lose their \
                 early-wake hint — reconnect needed",
            ),
        }
    });

    *remote.joined.write().await = Some(JoinedContext {
        context_id,
        label: label.clone(),
        _pulse_task: Arc::new(AbortOnDrop(pulse_abort)),
    });
    tracing::info!(context_id = %context_id, label = %label, "Joined session context");
}

// KaijutsuMcp Server

/// Shared state for server-side MCP features.
// `LoggingLevel` is deprecated by SEP-2577 — see the import-site comment
// above; kept for now so `logging/setLevel` keeps working.
#[allow(deprecated)]
#[derive(Clone)]
pub struct McpServerState {
    /// Current logging level (default: info)
    pub log_level: Arc<Mutex<LoggingLevel>>,
    /// Process-wide state for progress relays' watch set. Two concurrent
    /// `shell` calls delegating into the same context each hold a
    /// reference; the watch is added on the 0→1 transition and removed on
    /// the 1→0 transition, so neither call's narrowing can kill a watch the
    /// other still relies on. See `ProgressWatchState`.
    pub progress_watch_refs: Arc<Mutex<ProgressWatchState>>,
}

#[allow(deprecated)]
impl Default for McpServerState {
    fn default() -> Self {
        Self {
            log_level: Arc::new(Mutex::new(LoggingLevel::Info)),
            progress_watch_refs: Arc::new(Mutex::new(ProgressWatchState::default())),
        }
    }
}

/// MCP server exposing the kaijutsu kernel.
#[derive(Clone)]
pub struct KaijutsuMcp {
    backend: Backend,
    tool_router: ToolRouter<Self>,
    /// Backing router for the served prompts (analyze_document, search_context,
    /// editing_assistant). Wired into rmcp via `#[prompt_handler]`; the field
    /// itself isn't read directly, hence the allow.
    #[allow(dead_code)]
    prompt_router: PromptRouter<Self>,
    server_state: McpServerState,
    /// Handle to abort the background event listener when all clones are dropped.
    _bg_task: Option<Arc<AbortOnDrop>>,
    /// Agent session ID (e.g., a Codex thread ID or Claude Code session UUID).
    session_id: Arc<Mutex<Option<String>>>,
    /// Hosting agent name. Shared with the hook listener because a lifecycle
    /// event may identify the host when startup detection could not.
    agent_name: Arc<Mutex<Option<String>>>,
    /// Coalesced resource subscription hub shared with pulse and listen tasks.
    subscriptions: SubscriptionHub,
    /// In-flight request cancellation tokens keyed by JSON-RPC `RequestId`.
    inflight: Arc<Mutex<HashMap<RequestId, CancellationToken>>>,
    /// Whether `shell` returns its envelope as `structuredContent`: true for
    /// a scripted bridge, false for an agent host ([`shell_tool_result`]).
    structured_output: bool,
    /// Connected typed client used for curated kernel skills (SEP-2640).
    /// `None` until the outgoing skills bridge is wired; tests inject a
    /// synthetic client through `with_test_skills`.
    skills: Option<Arc<dyn skills::SkillsClient>>,
    /// Optional peer label (`--peer '<label>'`) giving peer-kernel MCP
    /// instances a distinct server identity (`kaijutsu-mcp-peer-<label>`).
    peer_label: Option<String>,
}

/// Removes an in-flight `RequestId` entry when a tool call finishes.
struct InflightGuard {
    inflight: Arc<Mutex<HashMap<RequestId, CancellationToken>>>,
    request_id: RequestId,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.inflight.lock() {
            map.remove(&self.request_id);
        }
    }
}

impl std::fmt::Debug for KaijutsuMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let backend_name = match &self.backend {
            Backend::Local(_) => "Local",
            Backend::Remote(_) => "Remote",
        };
        f.debug_struct("KaijutsuMcp")
            .field("backend", &backend_name)
            .field("tool_router", &self.tool_router)
            .finish()
    }
}

impl KaijutsuMcp {
    /// Create a new MCP server with the given block store.
    pub fn with_store(store: SharedBlockStore) -> Self {
        Self {
            backend: Backend::Local(store),
            tool_router: Self::tool_router(),
            structured_output: true,
            prompt_router: Self::prompt_router(),
            server_state: McpServerState::default(),
            _bg_task: None,
            session_id: Arc::new(Mutex::new(None)),
            agent_name: Arc::new(Mutex::new(None)),
            subscriptions: SubscriptionHub::new(),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            skills: None,
            peer_label: None,
        }
    }

    /// Create a new MCP server with an in-memory store.
    pub fn new() -> Self {
        let principal = PrincipalId::new();
        Self::with_store(shared_block_store(principal))
    }

    /// Tag this MCP server as a peer-kernel bridge with a distinct label.
    pub fn with_peer_label(mut self, label: impl Into<String>) -> Self {
        let trimmed = label.into().trim().to_string();
        self.peer_label = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    /// The configured peer label, if this instance was launched with `--peer`.
    pub fn peer_label(&self) -> Option<&str> {
        self.peer_label.as_deref()
    }

    /// Serve `shell` results as text alone (`false`, for an agent host such
    /// as Claude Code) or with the envelope as `structuredContent` and a
    /// declared output schema (`true`, the default, for a script).
    pub fn with_structured_output(mut self, structured: bool) -> Self {
        self.structured_output = structured;
        if let Some(route) = self.tool_router.map.get_mut("shell") {
            route.attr.output_schema = structured.then(shell_output_schema);
        }
        self
    }

    /// Build an MCP server backed by a kaijutsu-server reached over SSH.
    ///
    /// `key_source` selects how the connection authenticates: the default
    /// `KeySource::Agent` tries every key the SSH agent holds, landing as
    /// whichever principal owns the first one the server accepts.
    /// `KeySource::AgentKey`/`KeySource::File` pin the connection to one
    /// named identity instead. Must be called within a `LocalSet`.
    ///
    /// `insecure` accepts the server's host key without consulting
    /// known_hosts. Leave it false for an ordinary kernel. A throwaway kernel
    /// mints a fresh host key at every boot, and learning those by trust on
    /// first use writes the operator's real `~/.ssh/known_hosts`.
    ///
    /// Touches no network: the actor connects in the background on its first
    /// command and reconnects on its own, so the MCP server answers whether
    /// or not the kernel is up. Does NOT join a context: the first hook event
    /// or tool call binds the session.
    pub fn connect(
        host: &str,
        port: u16,
        session_id: Option<&str>,
        agent_name: Option<&str>,
        key_source: KeySource,
        insecure: bool,
    ) -> Self {
        Self::connect_with_policy(
            host,
            port,
            session_id,
            agent_name,
            key_source,
            HostKeyPolicy::from_insecure(insecure),
        )
    }

    /// Build an MCP server backed by a kaijutsu-server reached over SSH with an
    /// explicit [`HostKeyPolicy`] (pinned fingerprint, custom `known_hosts`,
    /// default TOFU, or `--insecure`).
    pub fn connect_with_policy(
        host: &str,
        port: u16,
        session_id: Option<&str>,
        agent_name: Option<&str>,
        key_source: KeySource,
        host_key_policy: HostKeyPolicy,
    ) -> Self {
        let config = SshConfig {
            host: host.to_string(),
            port,
            username: whoami::username(),
            key_source,
            host_key_policy,
            ..SshConfig::default()
        };
        let mut server = Self::connect_with_config(config, session_id);
        server.agent_name = Arc::new(Mutex::new(agent_name.map(String::from)));
        server
    }

    /// Build a remote-backed server from an explicit [`SshConfig`].
    ///
    /// This is the seam `connect` delegates to. It exists so callers (and the
    /// e2e test harness) can point the full MCP machinery — actor, store,
    /// background sync listener, poll path — at a server reachable only with a
    /// non-default config (e.g. an ephemeral test server using
    /// `KeySource::ephemeral()` + `insecure`). Must be called within a
    /// `LocalSet`. Like `connect`, it spawns the actor without waiting for it
    /// and does NOT join a context.
    pub fn connect_with_config(
        config: SshConfig,
        cc_session_id: Option<&str>,
    ) -> Self {
        tracing::debug!(?config, "Spawning RPC actor");

        // scope_blocks_to_context = true: MCP is single-context; scoping avoids
        // starving the single-threaded RPC LocalSet with foreign-context events.
        let actor = spawn_actor(config, None, mcp_peer_instance().to_string(), true);
        let skills: Arc<dyn skills::SkillsClient> = Arc::new(actor.clone());

        tracing::info!("RPC actor spawned; it connects on first use");

        let subscriptions = SubscriptionHub::new();

        Self {
            backend: Backend::Remote(RemoteState {
                actor,
                // `change` wakes the shell completion poll early on each
                // server event for the joined context (once a bind spawns
                // the pulse task — see `spawn_pulse_task`).
                change: watch::channel(0u64).0,
                joined: Arc::new(tokio::sync::RwLock::new(None)),
                bindings: Arc::default(),
                managed_session: None,
                parent: None,
                character: None,
                subscriptions: subscriptions.clone(),
            }),
            tool_router: Self::tool_router(),
            structured_output: true,
            prompt_router: Self::prompt_router(),
            server_state: McpServerState::default(),
            _bg_task: None,
            session_id: Arc::new(Mutex::new(cc_session_id.map(String::from))),
            agent_name: Arc::new(Mutex::new(
                cc_session_id.map(|_| "claude-code".to_string()),
            )),
            subscriptions,
            inflight: Arc::new(Mutex::new(HashMap::new())),
            skills: Some(skills),
            peer_label: None,
        }
    }

    /// Replace the subscription hub (e.g. with a shorter coalesce window in tests).
    pub fn with_subscription_hub(mut self, hub: SubscriptionHub) -> Self {
        if let Backend::Remote(ref mut remote) = self.backend {
            remote.subscriptions = hub.clone();
        }
        self.subscriptions = hub;
        self
    }

    /// Access the server's coalesced resource subscription hub.
    pub fn subscriptions(&self) -> &SubscriptionHub {
        &self.subscriptions
    }

    /// Track a cancellation token for `request_id` so `notifications/cancelled` cancels it.
    pub fn track_inflight_token(&self, request_id: RequestId, token: CancellationToken) {
        if let Ok(mut map) = self.inflight.lock() {
            map.insert(request_id, token);
        }
    }

    /// Register `token` for `request_id` and return an RAII guard that removes it on drop.
    fn register_inflight(&self, request_id: RequestId, token: CancellationToken) -> InflightGuard {
        self.track_inflight_token(request_id.clone(), token);
        InflightGuard {
            inflight: self.inflight.clone(),
            request_id,
        }
    }

    /// Best-effort interrupt of an unmanaged bridge's joined context when a shell call is canceled.
    async fn best_effort_interrupt_joined(&self) {
        let Some(remote) = self.remote() else { return };
        // A managed binding identifies the context, not the shell request's
        // work. Cancel only the MCP call: this neither recalls submitted work
        // nor authorizes a retry. A context interrupt could stop another turn.
        if remote.managed_session.is_some() {
            return;
        }
        let Some(ctx_id) = remote.joined.read().await.as_ref().map(|j| j.context_id) else { return };
        if let Err(e) = remote.actor.interrupt_context(ctx_id, false).await {
            tracing::debug!(context_id = %ctx_id, "best-effort interrupt on cancel failed: {e}");
        }
    }

    /// Require a remote bridge to use the sidecar's existing binding, rather
    /// than letting it create or replace a session context.
    pub fn with_managed_session(mut self, pin: session_binding::ManagedSession) -> anyhow::Result<Self> {
        let Backend::Remote(ref mut remote) = self.backend else {
            anyhow::bail!("Managed sidecar MCP requires a remote server");
        };
        remote.managed_session = Some(pin);
        Ok(self)
    }

    /// Name the context new sessions are attached from.
    pub fn with_parent(mut self, parent: Option<String>) -> Self {
        if let Backend::Remote(ref mut remote) = self.backend {
            remote.parent = parent;
        }
        self
    }

    /// Name the character that performs the contexts a bind creates. Needed
    /// when this connection's own character is a root.
    pub fn with_character(mut self, character: Option<String>) -> Self {
        if let Backend::Remote(ref mut remote) = self.backend {
            remote.character = character;
        }
        self
    }

    /// Get the backend variant (for hook listener setup, etc.).
    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    /// Get the shared session ID arc (for hook listener to share).
    pub fn session_id_arc(&self) -> &Arc<Mutex<Option<String>>> {
        &self.session_id
    }

    /// Get the shared hosting-agent name for hook-driven identity updates.
    pub fn agent_name_arc(&self) -> &Arc<Mutex<Option<String>>> {
        &self.agent_name
    }

    /// Get the remote state if connected to a server.
    fn remote(&self) -> Option<&RemoteState> {
        match &self.backend {
            Backend::Local(_) => None,
            Backend::Remote(remote) => Some(remote),
        }
    }

    // Cold readers — prompts/resources/completions query the server directly via RPC.

    /// Resident context IDs (local store IDs, or the joined context ID in remote mode).
    async fn context_ids(&self) -> Vec<ContextId> {
        match &self.backend {
            Backend::Local(store) => store.list_ids(),
            Backend::Remote(remote) => remote
                .joined
                .read()
                .await
                .as_ref()
                .map(|j| vec![j.context_id])
                .unwrap_or_default(),
        }
    }

    /// Whether `ctx` is known (`Err` means the check itself failed).
    async fn contains_context(&self, ctx: ContextId) -> Result<bool, String> {
        match &self.backend {
            Backend::Local(store) => Ok(store.get(ctx).is_some()),
            Backend::Remote(remote) => {
                let contexts = remote
                    .actor
                    .list_contexts()
                    .await
                    .map_err(|e| format!("Error listing contexts: {e}"))?;
                Ok(contexts.iter().any(|c| c.id == ctx))
            }
        }
    }

    /// Read one block snapshot (`Ok(None)` = missing; `Err` = RPC failure or missing remote context).
    async fn read_block(
        &self,
        ctx: ContextId,
        id: &BlockId,
    ) -> Result<Option<kaijutsu_types::BlockSnapshot>, String> {
        let block = match &self.backend {
            Backend::Local(store) => Ok(store.get(ctx).and_then(|e| e.doc.get_block_snapshot(id))),
            Backend::Remote(remote) => remote
                .actor
                .get_block(ctx, *id)
                .await
                .map_err(|e| format!("Error reading block {}: {e}", id.to_key())),
        }?;
        Ok(block.filter(|b| b.status != kaijutsu_types::Status::Draft))
    }

    /// Parse a block-id string and read its snapshot in one pass.
    async fn locate_block(
        &self,
        block_id_str: &str,
    ) -> Result<Option<(ContextId, BlockId, kaijutsu_types::BlockSnapshot)>, String> {
        let Some(block_id) = parse_block_id(block_id_str) else {
            return Ok(None);
        };
        let ctx = block_id.context_id;
        let snapshot = self.read_block(ctx, &block_id).await?;
        Ok(snapshot.map(|s| (ctx, block_id, s)))
    }

    /// All blocks in a context in document order.
    async fn context_blocks(
        &self,
        ctx: ContextId,
    ) -> Result<Option<Vec<kaijutsu_types::BlockSnapshot>>, String> {
        let blocks = match &self.backend {
            Backend::Local(store) => Ok(store.get(ctx).map(|e| e.doc.blocks_ordered())),
            Backend::Remote(remote) => remote
                .actor
                .get_all_blocks(ctx)
                .await
                .map(Some)
                .map_err(|e| format!("Error reading blocks for context {ctx}: {e}")),
        }?;
        Ok(blocks.map(|blocks| blocks.into_iter()
            .filter(|b| b.status != kaijutsu_types::Status::Draft).collect()))
    }

    /// Blocks (document order) plus the document's version. Local reads both
    /// off the in-process `BlockStore` directly. Remote pairs the existing
    /// `context_blocks` (`get_all_blocks`) with the projected `get_context_version`
    /// RPC — no storage-engine bytes cross the wire for this call at all, so
    /// there is nothing here to decode. This used to fetch `get_context_sync` and
    /// throw away a `SyncedDocument` built purely to read its block list;
    /// `getContextVersion` exists so a caller that only wants the semantic
    /// facts (blocks, version) never needs the oplog in the first place.
    /// `execute_and_poll_shell` used to decode a second `SyncedDocument` from
    /// `get_context_sync` to re-fetch its terminal block "authoritatively" —
    /// retired once the investigation showed `query_blocks` (what its own
    /// poll already used) reads the identical server-side `entry.doc`, so the
    /// second decode could never see anything the first read hadn't already.
    async fn context_blocks_and_version(
        &self,
        ctx: ContextId,
    ) -> Result<Option<(Vec<kaijutsu_types::BlockSnapshot>, u64)>, String> {
        match &self.backend {
            Backend::Local(store) => {
                Ok(store.get(ctx).map(|e| (e.doc.blocks_ordered().into_iter()
                    .filter(|b| b.status != kaijutsu_types::Status::Draft).collect(), e.doc.version())))
            }
            Backend::Remote(remote) => {
                let Some(blocks) = self.context_blocks(ctx).await? else {
                    // `context_blocks`'s Remote arm never returns `Ok(None)`
                    // (a missing context surfaces as `Err`) — this arm exists
                    // only so this function stays honest about that type
                    // rather than assuming it.
                    return Ok(None);
                };
                let version = remote
                    .actor
                    .get_context_version(ctx)
                    .await
                    .map_err(|e| format!("Error reading version for context {ctx}: {e}"))?;
                Ok(Some((blocks, version)))
            }
        }
    }

    /// The host agent and session id this process serves: the session a hook
    /// event named, else the one in Claude Code's descriptor for this
    /// process's parent. No other source: a transcript names a past session.
    fn session_identity(&self) -> Result<(String, String), String> {
        let agent = self.agent_name.lock().ok().and_then(|g| g.clone());
        if let Some(session_id) = self.session_id.lock().ok().and_then(|g| g.clone()) {
            let agent = agent.ok_or("Error: no host agent is known for this session")?;
            return Ok((agent, session_id));
        }
        let dir = claude_code_peer::default_sessions_dir()
            .ok_or("Error: no session id: HOME is unset, so Claude Code's session registry cannot be read")?;
        let session_id = session_binding::host_session_id(&dir, std::os::unix::process::parent_id())
            .map_err(|e| format!("Error: no session id yet (no hook event has named one): {e}"))?;
        Ok((agent.unwrap_or_else(|| "claude-code".to_string()), session_id))
    }

    /// Bind this process's own session to its context, attaching it on the
    /// first call. The error is the tool's reply.
    pub async fn bind_own_session(&self) -> Result<session_binding::Bound, String> {
        let Some(remote) = self.remote() else {
            return Err("Error: not connected to server".to_string());
        };
        if let Some(pin) = &remote.managed_session {
            return remote.ensure_bound(&pin.agent, &pin.session, None, true).await
                .map_err(|e| e.message);
        }
        let (agent, session_id) = self.session_identity()?;
        remote
            .ensure_bound(&agent, &session_id, None, false)
            .await
            .map_err(|e| format!("Error binding session {session_id}: {e}"))
    }

    /// Bind this process's session for a skills RPC, through the same lazy
    /// bind `shell` uses, so skills discovery and reads work before any tool
    /// call (and after a reconnect) without relaxing the kernel's
    /// joined-context authorization. A missing session identity fails closed
    /// rather than reusing a stale binding or joined context.
    async fn bind_for_skills(&self) -> Result<(), McpError> {
        if self.remote().is_none() {
            return Ok(());
        }
        self.bind_own_session()
            .await
            .map(|_| ())
            .map_err(|error| {
                McpError::internal_error(format!("skills unavailable: {error}"), None)
            })
    }

    /// Get the actor handle for direct RPC operations.
    fn actor(&self) -> Option<&ActorHandle> {
        match &self.backend {
            Backend::Local(_) => None,
            Backend::Remote(remote) => Some(&remote.actor),
        }
    }

    /// Read the command's completed output from the kernel. Wait timeouts
    /// leave the accepted operation running; callers can use its receipt later.
    async fn execute_and_poll_shell(
        &self,
        remote: &RemoteState,
        ctx_id: ContextId,
        cmd_block_id: BlockId,
        command: &str,
        timeout_secs: u64,
        label: &str,
    ) -> ShellCompletion {
        let start = std::time::Instant::now();

        // Read terminal children from the kernel. Filter shell results locally:
        // BlockFilter has no tool_kind field, so a limit could hide our result
        // behind another tool's child.
        let query_terminal = || async {
            let filter = kaijutsu_types::BlockFilter {
                kinds: vec![kaijutsu_types::BlockKind::ToolResult],
                statuses: vec![kaijutsu_types::Status::Done, kaijutsu_types::Status::Error],
                parent_id: Some(cmd_block_id),
                max_depth: 1,
                ..Default::default()
            };
            match remote.actor.query_blocks(ctx_id, filter).await {
                Ok(blocks) => blocks.into_iter().find(|b| b.is_shell()),
                Err(e) => {
                    // Not fatal: a failed poll is a slow poll. The loop's own
                    // timeout is the backstop, and the next tick retries.
                    tracing::warn!("{label}: completion poll failed, will retry: {e}");
                    None
                }
            }
        };

        // Terminal status and complete output commit together. Return the same
        // authoritative snapshot; events only bring the next poll forward.
        // A lost event feed leaves the bounded polling cadence intact.
        const MIN_POLL_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_millis(250);
        const MAX_POLL_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_secs(2);

        // Subscribe before querying so an intervening version change wakes us.
        let mut change_rx = remote.change.subscribe();
        let mut poll_interval = MIN_POLL_INTERVAL;

        let terminal = loop {
            if let Some(snap) = query_terminal().await {
                break snap;
            }
            if start.elapsed().as_secs() > timeout_secs {
                // Still worth resubscribing on the way out: if the server
                // reaped our FlowBus subscription, this restores the *next*
                // call's fast path. It no longer affects correctness here —
                // the poll floor would have found the result regardless — so
                // it is best-effort and its failure is only logged.
                if let Err(e) = remote.actor.resubscribe_blocks().await {
                    tracing::warn!("{label}: resubscribe after timeout failed: {e}");
                }
                return ShellCompletion::Timeout {
                    cmd_block_id,
                    timeout_secs,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                };
            }

            // Wait for a hint, but never longer than the current floor. A
            // bump means "something changed, look now" — it is not evidence
            // that delivery is healthy, and nothing is inferred from its
            // absence beyond "poll again".
            let hinted = matches!(
                tokio::time::timeout(poll_interval, change_rx.changed()).await,
                Ok(Ok(()))
            );
            // Back off only while nothing is arriving, so a long quiet
            // command (a multi-minute build) settles to one cheap query every
            // couple of seconds instead of four a second. Any hint drops
            // straight back to the responsive floor.
            poll_interval = if hinted {
                MIN_POLL_INTERVAL
            } else {
                (poll_interval * 2).min(MAX_POLL_INTERVAL)
            };
        };

        let elapsed_ms = start.elapsed().as_millis() as u64;
        tracing::info!(
            command = %command,
            status = %terminal.status.as_str(),
            exit_code = ?terminal.exit_code,
            output_len = terminal.content.len(),
            elapsed_ms,
            "{label} completed"
        );
        ShellCompletion::Done {
            snapshot: Box::new(terminal),
            elapsed_ms,
        }
    }

    /// The whole of `shell`'s behavior, minus the `#[tool]` machinery that
    /// resolves a progress token from `RequestMetaObject` and requires a
    /// live `Peer` to do it. Split out so integration tests — which cannot
    /// construct a `Peer<RoleServer>` — can call this directly with
    /// `progress: None`, exactly as a caller that never opted into progress
    /// notifications would experience it.
    pub async fn shell_impl(
        &self,
        req: ShellRequest,
        progress: Option<(Peer<RoleServer>, ProgressToken)>,
    ) -> CallToolResult {
        self.shell_impl_with_meta(req, progress, None).await
    }

    /// Like [`Self::shell_impl`], also enforcing incoming peer loop-safety
    /// checks from `_meta` (`io.kaijutsu.v1.kernel_id` / `io.kaijutsu.v1.causal`)
    /// without trusting remote metadata for authorization or budget expansion.
    pub async fn shell_impl_with_meta(
        &self,
        req: ShellRequest,
        progress: Option<(Peer<RoleServer>, ProgressToken)>,
        meta: Option<&RequestMetaObject>,
    ) -> CallToolResult {
        // These three are *pre-execution* failures: the tool never ran. They
        // now carry `isError: true` instead of returning an error string as a
        // successful result, which is what "Error: ..." text used to do — a
        // client had to string-match to notice. A command that runs and exits
        // non-zero is NOT this case and stays a success envelope (see
        // `to_tool_result`).
        let remote = match self.remote() {
            Some(r) => r,
            None => {
                return CallToolResult::error(vec![ContentBlock::text(
                    "Error: shell requires --connect to server",
                )]);
            }
        };
        let actor = &remote.actor;

        // Enforce incoming peer loop-safety checks BEFORE binding/attaching any
        // session so a refused self-call or exhausted hop never creates or joins
        // a context.
        let causal_json = if let Some(meta) = meta {
            let needs_peer_check = self.peer_label.is_some()
                || meta.get("io.kaijutsu.v1.kernel_id").is_some()
                || meta.get("io.kaijutsu.v1.causal").is_some();
            if needs_peer_check && actor.bound_kernel_id().is_none() {
                // Read-only handshake probe: resolves bound_kernel_id without
                // creating or attaching a session context.
                let _ = actor.whoami().await;
            }
            let connected_kernel = actor.bound_kernel_id().map(|id| id.to_hex());
            match check_incoming_peer_meta(
                meta,
                connected_kernel.as_deref(),
                self.peer_label.is_some(),
                kaijutsu_types::now_millis(),
            ) {
                Ok(Some(tightened)) => serde_json::to_string(&tightened.to_peer_claim()).ok(),
                Ok(None) => None,
                Err(refusal) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "Refused ({}): {refusal}",
                        refusal.kind
                    ))]);
                }
            }
        } else {
            None
        };

        let ctx_id = match self.bind_own_session().await {
            Ok(bound) => bound.context_id,
            Err(e) => return CallToolResult::error(vec![ContentBlock::text(e)]),
        };

        // Live progress narration, only when the caller opted in by sending
        // a progressToken (MCP's own opt-in, not a `shell` parameter — the
        // whole point is that a delegated turn's context is discovered from
        // `ServerEvent::TurnStarted`, not named up front). Held for exactly
        // this call: the `AbortOnDrop` guard tears the relay down when
        // `shell` returns, win or lose — and the relay's own
        // `ProgressWatchGuard` releases whatever it widened onto even when
        // torn down mid-delegation, since `AbortOnDrop` drops the task's
        // future at its await point rather than running the loop's own
        // cleanup.
        let _progress_relay = progress.map(|(peer, token)| {
            let handle = tokio::spawn(run_progress_relay(
                remote.clone(),
                ctx_id,
                peer,
                token,
                self.server_state.progress_watch_refs.clone(),
            ));
            AbortOnDrop(handle.abort_handle())
        });

        // Execute command — creates ToolCall + ToolResult blocks in the document.
        // The output block starts as Status::Running and transitions to Done/Error
        // when execution completes.
        let submission = match actor
            .shell_submit_with_causal(&req.command, ctx_id, false, causal_json)
            .await
        {
            Ok(submission) => submission,
            Err(e) => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "Error starting command: {e}"
                ))]);
            }
        };
        let cmd_block_id = submission.command_block_id;
        if req.run_in_background || submission.refusal.is_some() {
            let mut envelope = ShellEnvelope::new(if submission.refusal.is_some() {
                ShellStatus::Waiting
            } else {
                ShellStatus::Running
            });
            envelope.operation_id = Some(submission.operation_id);
            envelope.ask_id = submission.refusal.as_ref().and_then(|r| r.ask_id().map(str::to_owned));
            envelope.data = Some(serde_json::json!({
                "command_block_id": cmd_block_id.to_key(), "context_id": ctx_id,
            }));
            return shell_tool_result(&envelope, self.structured_output);
        }

        tracing::info!(
            command = %req.command,
            cmd_block = %cmd_block_id.to_key(),
            ctx = %ctx_id,
            "Shell command dispatched"
        );

        let timeout_secs = req.timeout_secs.unwrap_or(300).min(600);
        let completion = self.execute_and_poll_shell(
            remote,
            ctx_id,
            cmd_block_id,
            &req.command,
            timeout_secs,
            "Shell command",
        )
        .await;
        let mut envelope = completion.to_envelope();
        envelope.operation_id = Some(submission.operation_id);
        // The block snapshot carries no cwd, so read the context's stored cwd
        // once the command has settled. A failed read leaves `warning` null:
        // this path cannot tell.
        if matches!(completion, ShellCompletion::Done { .. }) {
            match actor.get_context_cwd(ctx_id).await {
                Ok(cwd) => {
                    envelope.warning = cwd.as_deref().and_then(|cwd| {
                        kaijutsu_types::shell_envelope::root_cwd_warning(std::path::Path::new(cwd))
                    });
                }
                Err(e) => tracing::warn!("Shell command: reading the context cwd for the root warning failed: {e}"),
            }
        }
        shell_tool_result(&envelope, self.structured_output)
    }
}

// ============================================================================
// Delegated-turn progress narration
//
// `shell` runs a command that may itself delegate (`kj fork --prompt`,
// `kj drive`, `kj wait`) — the caller then sits inside one MCP call while a
// coder turn runs, possibly in a context this process never joined. When the
// caller opted into MCP progress notifications (sent a `progressToken`), a
// relay task narrates that work as `notifications/progress` for the call's
// duration. The relay is purely decorative: `kj wait`'s durable, cursored
// tail is what `shell` actually returns, and a failure here must never touch
// that result.
// ============================================================================

/// A progress line's byte cap. Keeps one narrated event to roughly a
/// terminal line, and bounds the cost of a very large `tool_input` or
/// `content` value riding a notification.
const PROGRESS_LINE_MAX_BYTES: usize = 200;

/// Truncate `s` at a UTF-8 character boundary at or below `max` bytes.
///
/// Byte-slicing a `String` at an arbitrary index panics when it lands
/// mid-codepoint; flooring to the nearest boundary keeps this safe on
/// non-ASCII text.
fn truncate_at_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let end = s
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|&i| i <= max)
        .last()
        .unwrap_or(0);
    &s[..end]
}

/// `content` cut to `max` bytes with a trailing `...` when it is longer.
fn content_preview(content: &str, max: usize) -> String {
    if content.len() > max {
        format!("{}...", truncate_at_char_boundary(content, max))
    } else {
        content.to_string()
    }
}

/// Render one block as a live progress line, or `None` for a block that
/// should not narrate.
///
/// `BlockKind::narrates_turn` decides which kinds narrate, and `kj wait`'s
/// `TailFilter::Tools` admits the same set from the same predicate — what
/// streams live and what `kj wait` returns describe the same turn.
fn progress_line(context_id: ContextId, snap: &BlockSnapshot) -> Option<String> {
    if !snap.kind.narrates_turn() {
        return None;
    }
    let kind_label = snap.kind.as_str();
    // Exhaustive over the narrating kinds, matching `narrates_turn`'s own
    // match: a kind newly admitted there must choose a rendering here rather
    // than falling into a default that may not suit it.
    let detail = match snap.kind {
        // A ToolCall's `content` streams as plain text while it runs — the
        // name plus its input is the useful summary, not that stream.
        BlockKind::ToolCall => {
            let name = snap.tool_name.as_deref().unwrap_or("tool");
            match snap.tool_input.as_deref() {
                Some(input) if !input.trim().is_empty() => format!("{name} {input}"),
                _ => name.to_string(),
            }
        }
        BlockKind::Text | BlockKind::ToolResult | BlockKind::Error => {
            snap.content.lines().next().unwrap_or("").to_string()
        }
        // Unreachable: `narrates_turn` refused every other kind above.
        BlockKind::Thinking
        | BlockKind::Drift
        | BlockKind::File
        | BlockKind::Notification
        | BlockKind::Resource
        | BlockKind::Trace
        | BlockKind::Task => return None,
    };
    let line = format!("context {} [{kind_label}] {detail}", context_id.short());
    Some(truncate_at_char_boundary(&line, PROGRESS_LINE_MAX_BYTES).to_string())
}

/// Fire one progress notification and forget it. `seq` is the call-scoped
/// monotonic counter the MCP spec wants ("should increase every time
/// progress is made"); the send happens on a detached task so a slow or
/// dead client transport never stalls the relay loop — and, by the same
/// property, never stalls the `shell` call it is narrating.
fn emit_progress(
    peer: &Peer<RoleServer>,
    token: &ProgressToken,
    seq: &AtomicU64,
    message: String,
) {
    let n = seq.fetch_add(1, Ordering::Relaxed);
    let param = ProgressNotificationParam::new(token.clone(), n as f64).with_message(message);
    let peer = peer.clone();
    tokio::spawn(async move {
        let _ = peer.notify_progress(param).await;
    });
}

/// Process-wide state behind the progress relays' watch set: how many
/// relays hold each context, plus the tail of the chain that keeps the
/// `watch_contexts` RPCs arriving in the order the counts changed.
///
/// The order matters because the actor is FIFO and the counts are the only
/// record of who still needs a watch. Relay A releasing the last reference
/// and relay B acquiring the first one otherwise interleave freely, so B's
/// widen can reach the actor before A's narrow and the actor then removes a
/// watch B is relying on. Every transition reserves its place in the chain
/// under the same lock that changes the count, and waits for its
/// predecessor before sending.
#[derive(Default)]
pub struct ProgressWatchState {
    counts: std::collections::HashMap<ContextId, usize>,
    /// Fires once the most recently reserved transition has sent its RPC.
    /// `None` before the first transition.
    tail: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// One transition's place in the watch-RPC chain: wait for `prev`, send the
/// RPC, then signal `done` to release the next transition.
struct WatchSlot {
    prev: Option<tokio::sync::oneshot::Receiver<()>>,
    done: tokio::sync::oneshot::Sender<()>,
}

/// Reserve this transition's place in the chain. Call while holding the
/// state lock, so that chain order and count order cannot disagree.
fn reserve_watch_slot(state: &mut ProgressWatchState) -> WatchSlot {
    let (done, rx) = tokio::sync::oneshot::channel();
    WatchSlot {
        prev: state.tail.replace(rx),
        done,
    }
}

/// Send one watch-set change in chain order, then release the next
/// transition. A predecessor whose task died without signalling drops its
/// sender, and the `Err` that produces means "nobody will signal" — go
/// rather than stall the chain.
async fn send_watch_change<A: WatchContextsRpc>(
    actor: A,
    slot: WatchSlot,
    add: Vec<ContextId>,
    remove: Vec<ContextId>,
) {
    if let Some(prev) = slot.prev {
        let _ = prev.await;
    }
    if let Err(e) = actor.watch_contexts(add.clone(), remove.clone()).await {
        tracing::debug!("progress relay: watch_contexts add={add:?} remove={remove:?} failed: {e}");
    }
    let _ = slot.done.send(());
}

/// Increments the reference count for `ctx`. Returns `true` exactly on the
/// 0→1 transition — the caller must issue the widening `watch_contexts`
/// RPC. Any other transition returns `false`: somebody else already holds
/// the watch.
fn progress_watch_acquire(state: &mut ProgressWatchState, ctx: ContextId) -> bool {
    let count = state.counts.entry(ctx).or_insert(0);
    *count += 1;
    *count == 1
}

/// Decrements the reference count for `ctx`. Returns `true` exactly on the
/// 1→0 transition — the caller must issue the narrowing `watch_contexts`
/// RPC. Any other transition returns `false`: another holder still relies
/// on the watch. Releasing a context with no recorded holder is a no-op
/// (returns `false`) rather than underflowing — defensive against a bug
/// elsewhere double-releasing, not a path this module's own callers should
/// ever take.
fn progress_watch_release(state: &mut ProgressWatchState, ctx: ContextId) -> bool {
    match state.counts.get_mut(&ctx) {
        Some(count) if *count > 1 => {
            *count -= 1;
            false
        }
        Some(_) => {
            state.counts.remove(&ctx);
            true
        }
        None => false,
    }
}

/// The slice of `ActorHandle` that `ProgressWatchGuard` needs. Abstracted
/// out so the guard's refcounting — including its `Drop` cleanup — is
/// unit-testable against a recording double instead of a live actor
/// connection. `ActorHandle` is the only production implementor.
trait WatchContextsRpc: Clone + Send + 'static {
    fn watch_contexts(
        &self,
        add: Vec<ContextId>,
        remove: Vec<ContextId>,
    ) -> impl std::future::Future<Output = Result<Vec<ContextId>, CallError>> + Send;
}

impl WatchContextsRpc for ActorHandle {
    fn watch_contexts(
        &self,
        add: Vec<ContextId>,
        remove: Vec<ContextId>,
    ) -> impl std::future::Future<Output = Result<Vec<ContextId>, CallError>> + Send {
        ActorHandle::watch_contexts(self, add, remove)
    }
}

/// One relay's share of the process-wide progress-watch reference counts.
/// `acquire`/`release` track which contexts *this* guard is currently
/// holding open (`held`) separately from the shared state (`refs`), so
/// `Drop` knows exactly what to release without re-deriving it.
///
/// `Drop` cannot `.await` the narrowing RPC, so it decrements the shared
/// counts and reserves its chain slot synchronously (an ordinary mutex
/// lock — no async needed for either) and spawns a detached task only to
/// send the RPC. The synchronous half is what makes the guarantee real even
/// if the spawned task is slow, fails, or (in a test with no reactor to run
/// it on) never polls at all: the count is already correct the instant
/// `drop` returns, and any later transition is already queued behind this
/// one.
struct ProgressWatchGuard<A: WatchContextsRpc = ActorHandle> {
    refs: Arc<Mutex<ProgressWatchState>>,
    actor: A,
    held: HashSet<ContextId>,
}

impl<A: WatchContextsRpc> ProgressWatchGuard<A> {
    fn new(refs: Arc<Mutex<ProgressWatchState>>, actor: A) -> Self {
        Self {
            refs,
            actor,
            held: HashSet::new(),
        }
    }

    /// Acquire `ctx` for this guard; issues the widening RPC if this guard's
    /// acquisition is the process's first.
    async fn acquire(&mut self, ctx: ContextId) {
        if !self.held.insert(ctx) {
            return;
        }
        let slot = {
            let mut state = self.refs.lock().unwrap();
            if !progress_watch_acquire(&mut state, ctx) {
                return;
            }
            reserve_watch_slot(&mut state)
        };
        send_watch_change(self.actor.clone(), slot, vec![ctx], vec![]).await;
    }

    /// Release `ctx` from this guard; issues the narrowing RPC if this
    /// guard's release is the process's last.
    async fn release(&mut self, ctx: ContextId) {
        if !self.held.remove(&ctx) {
            return;
        }
        let slot = {
            let mut state = self.refs.lock().unwrap();
            if !progress_watch_release(&mut state, ctx) {
                return;
            }
            reserve_watch_slot(&mut state)
        };
        send_watch_change(self.actor.clone(), slot, vec![], vec![ctx]).await;
    }
}

impl<A: WatchContextsRpc> Drop for ProgressWatchGuard<A> {
    fn drop(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let actor = self.actor.clone();
        let held = std::mem::take(&mut self.held);
        let queued = {
            let mut state = self.refs.lock().unwrap();
            let to_remove: Vec<ContextId> = held
                .into_iter()
                .filter(|ctx| progress_watch_release(&mut state, *ctx))
                .collect();
            (!to_remove.is_empty()).then(|| (reserve_watch_slot(&mut state), to_remove))
        };
        if let Some((slot, to_remove)) = queued {
            tokio::spawn(send_watch_change(actor, slot, vec![], to_remove));
        }
    }
}

/// The relay loop backing a `shell` call's progress narration. Runs for the
/// life of one call (the caller holds its `AbortOnDrop`), widening the
/// actor's watch set onto a delegated turn's context as soon as it starts
/// and narrowing back once that turn ends.
///
/// A failure anywhere in here — a lagged event stream, a `watch_contexts`
/// RPC error, a dead notification transport — is logged at most and never
/// propagated: this task's only job is decoration, and `kj wait`'s durable
/// tail is unaffected by anything that happens to it.
async fn run_progress_relay(
    remote: RemoteState,
    joined_ctx: ContextId,
    peer: Peer<RoleServer>,
    token: ProgressToken,
    watch_refs: Arc<Mutex<ProgressWatchState>>,
) {
    let mut event_rx = remote.actor.subscribe_events();
    let seq = AtomicU64::new(0);
    // This relay's share of the process-wide watch reference counts —
    // released automatically (and safely, across concurrent relays) when
    // the guard drops. See `ProgressWatchGuard`.
    let mut watched = ProgressWatchGuard::new(watch_refs, remote.actor.clone());

    loop {
        let event = match event_rx.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::debug!("progress relay: lagged by {n} events, continuing");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };

        match event {
            ServerEvent::TurnStarted { context_id, .. } if context_id != joined_ctx => {
                let was_held = watched.held.contains(&context_id);
                watched.acquire(context_id).await;
                if !was_held {
                    emit_progress(
                        &peer,
                        &token,
                        &seq,
                        format!("context {} — turn started", context_id.short()),
                    );
                }
            }
            ServerEvent::BlockInserted { context_id, block } => {
                if let Some(line) = progress_line(context_id, &block) {
                    emit_progress(&peer, &token, &seq, line);
                }
            }
            ServerEvent::TurnCompleted {
                context_id,
                stop_reason,
                ..
            } => {
                emit_progress(
                    &peer,
                    &token,
                    &seq,
                    format!(
                        "context {} — turn completed ({})",
                        context_id.short(),
                        turn_stop_reason_label(stop_reason)
                    ),
                );
                watched.release(context_id).await;
            }
            ServerEvent::TurnFailed { context_id, error, .. } => {
                emit_progress(
                    &peer,
                    &token,
                    &seq,
                    format!("context {} — turn failed: {error}", context_id.short()),
                );
                watched.release(context_id).await;
            }
            _ => {}
        }
    }
}

/// Human label for a stop reason in a progress line. Not `Debug` — this text
/// reaches a connected client's UI.
fn turn_stop_reason_label(reason: TurnCompletedStopReason) -> &'static str {
    match reason {
        TurnCompletedStopReason::EndTurn => "ended",
        TurnCompletedStopReason::CancelledSoft | TurnCompletedStopReason::CancelledImmediate => {
            "cancelled"
        }
        TurnCompletedStopReason::MaxTokens => "hit max tokens",
        TurnCompletedStopReason::MaxIterations => "hit max iterations",
    }
}

impl Default for KaijutsuMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl KaijutsuMcp {
    #[tool(
        description = "List broker tools visible to your context, with names, descriptions, categories, and input schemas. Shell commands resolve kaish builtins before broker tools. Requires --connect.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    #[tracing::instrument(skip(self), name = "mcp.list_kernel_tools")]
    async fn list_kernel_tools(&self) -> String {
        let actor = match self.actor() {
            Some(a) => a,
            None => {
                return "Error: list_kernel_tools requires --connect to kaijutsu-server"
                    .to_string();
            }
        };

        match actor.get_tool_schemas().await {
            Ok(schemas) => {
                let tools: Vec<serde_json::Value> = schemas.iter().map(|s| {
                    serde_json::json!({
                        "name": s.name,
                        "description": s.description,
                        "category": s.category,
                        "input_schema": serde_json::from_str::<serde_json::Value>(&s.input_schema).unwrap_or(serde_json::Value::Object(Default::default())),
                    })
                }).collect();
                serde_json::to_string_pretty(&tools)
                    .unwrap_or_else(|e| format!("Error serializing: {e}"))
            }
            Err(e) => format!("Error: {e}"),
        }
    }

    #[tool(
        description = "Run a kaish command (including pipes, variables, and `kj` verbs) in your joined context. Waits by default; pass `run_in_background=true` for an operation receipt, then collect with `kj wait --operation <id>` (or `--ask <id>` if awaiting approval). Wait timeouts do not cancel work. Blocking calls preserve durable cwd/env. Requires `--connect`; your session's context binds on first use.",
        annotations(open_world_hint = true),
        output_schema = shell_output_schema()
    )]
    #[tracing::instrument(skip(self, req), name = "mcp.shell")]
    pub async fn shell(
        &self,
        Parameters(req): Parameters<ShellRequest>,
        peer: Peer<RoleServer>,
        meta: RequestMetaObject,
    ) -> CallToolResult {
        // Progress narration is MCP's own opt-in (a `progressToken` on the
        // call), not a `shell` parameter — resolving it needs the live
        // `Peer` this `#[tool]` wrapper is handed and an integration test
        // cannot construct. `shell_impl` carries the entire behavior and
        // takes the resolved `(peer, token)` pair directly.
        let progress = meta.get_progress_token().map(|token| (peer, token));
        if let Some((traceparent, tracestate)) = extract_passive_trace(&meta) {
            let span = kaijutsu_telemetry::extract_trace_context(&traceparent, &tracestate);
            self.shell_impl_with_meta(req, progress, Some(&meta))
                .instrument(span)
                .await
        } else {
            self.shell_impl_with_meta(req, progress, Some(&meta)).await
        }
    }
}

// Prompt Router

#[prompt_router]
impl KaijutsuMcp {
    /// Summarize a context document's block tree, content, and authorship.
    #[prompt(
        name = "analyze_document",
        description = "Summarize a context document's block tree, content previews, and authorship."
    )]
    pub async fn analyze_document(
        &self,
        Parameters(args): Parameters<AnalyzeDocumentArgs>,
    ) -> Result<GetPromptResult, McpError> {
        let context_id = ContextId::parse(&args.document_id).map_err(|e| {
            McpError::invalid_params(
                format!("Invalid document ID '{}': {}", args.document_id, e),
                None,
            )
        })?;

        let focus = args.focus.as_deref().unwrap_or("all");
        let want_structure = focus == "all" || focus == "structure";

        // Off the mirror on Remote — see `context_blocks_and_version`.
        let (blocks, version) = self
            .context_blocks_and_version(context_id)
            .await
            .map_err(|e| McpError::internal_error(e, None))?
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("Document '{}' not found", args.document_id),
                    None,
                )
            })?;
        let tree_lines = want_structure
            .then(|| format_dag_tree(&ConversationDAG::from_snapshots(blocks.clone()), None, false));

        let mut content = String::new();

        // Document overview
        content.push_str(&format!("# Document: {}\n\n", args.document_id));
        content.push_str("**Kind:** Conversation\n");
        content.push_str(&format!("**Block count:** {}\n", blocks.len()));
        content.push_str(&format!("**Version:** {}\n\n", version));

        // Structure analysis
        if let Some(tree_lines) = tree_lines {
            content.push_str("## Structure\n\n");
            for line in tree_lines {
                content.push_str(&line);
                content.push('\n');
            }
            content.push('\n');
        }

        // Content summaries
        if focus == "all" || focus == "content" {
            content.push_str("## Content Summary\n\n");
            for (i, block) in blocks.iter().enumerate() {
                let preview = content_preview(&block.content, 200);
                content.push_str(&format!(
                    "### Block {} [{}/{}]\n{}\n\n",
                    i + 1,
                    block.role.as_str(),
                    block.kind.as_str(),
                    preview
                ));
            }
        }

        // Activity/metadata
        if focus == "all" || focus == "activity" {
            content.push_str("## Activity\n\n");
            let mut authors: std::collections::HashSet<String> = std::collections::HashSet::new();
            for block in &blocks {
                authors.insert(block.author().to_hex());
            }
            let mut authors_sorted: Vec<_> = authors.into_iter().collect();
            authors_sorted.sort();
            content.push_str(&format!("**Authors:** {}\n", authors_sorted.join(", ")));

            // Count by role
            let mut role_counts: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for block in &blocks {
                *role_counts.entry(block.role.as_str()).or_insert(0) += 1;
            }
            content.push_str("**Blocks by role:**\n");
            for (role, count) in role_counts {
                content.push_str(&format!("  - {}: {}\n", role, count));
            }
        }

        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            content,
        )])
        .with_description(format!("Analysis of document '{}'", args.document_id)))
    }

    /// Search blocks by regex and return matching lines with surrounding lines.
    #[prompt(
        name = "search_context",
        description = "Search blocks by regex and return up to 20 matches with surrounding lines."
    )]
    pub async fn search_context(
        &self,
        Parameters(args): Parameters<SearchContextArgs>,
    ) -> Result<GetPromptResult, McpError> {
        let regex = Regex::new(&args.query).map_err(|e| {
            McpError::invalid_params(format!("Invalid regex '{}': {}", args.query, e), None)
        })?;

        let context_ids: Vec<ContextId> = if let Some(ref doc_id) = args.document_id {
            let id = ContextId::parse(doc_id).map_err(|e| {
                McpError::invalid_params(format!("Invalid document ID '{}': {}", doc_id, e), None)
            })?;
            if self
                .contains_context(id)
                .await
                .map_err(|e| McpError::internal_error(e, None))?
            {
                vec![id]
            } else {
                return Err(McpError::invalid_params(
                    format!("Document '{}' not found", doc_id),
                    None,
                ));
            }
        } else {
            self.context_ids().await
        };

        let mut content = String::new();
        content.push_str(&format!("# Search Results for: `{}`\n\n", args.query));

        let mut total_matches = 0;
        let context_lines = 3;

        for context_id in context_ids {
            // Off the mirror on Remote — see `context_blocks`.
            let snapshots = self
                .context_blocks(context_id)
                .await
                .map_err(|e| McpError::internal_error(e, None))?
                .unwrap_or_default();

            for snapshot in snapshots {
                let lines: Vec<&str> = snapshot.content.lines().collect();
                for (line_idx, line) in lines.iter().enumerate() {
                    if regex.is_match(line) {
                        total_matches += 1;

                        content.push_str(&format!(
                            "## Match in `{}`:{} [{}/{}]\n",
                            context_id.to_hex(),
                            snapshot.id.to_key(),
                            snapshot.role.as_str(),
                            snapshot.kind.as_str()
                        ));
                        content.push_str("```\n");

                        // Context before
                        let start = line_idx.saturating_sub(context_lines);
                        for (i, ctx_line) in lines[start..line_idx].iter().enumerate() {
                            content.push_str(&format!("{:4} │ {}\n", start + i + 1, ctx_line));
                        }

                        // Matching line (highlighted)
                        content.push_str(&format!("{:4} │ >>> {} <<<\n", line_idx + 1, line));

                        // Context after
                        let end = (line_idx + 1 + context_lines).min(lines.len());
                        for (i, ctx_line) in lines[(line_idx + 1)..end].iter().enumerate() {
                            content.push_str(&format!("{:4} │ {}\n", line_idx + 2 + i, ctx_line));
                        }

                        content.push_str("```\n\n");

                        if total_matches >= 20 {
                            content.push_str("*... (truncated, showing first 20 matches)*\n");
                            break;
                        }
                    }
                }
            }
        }

        if total_matches == 0 {
            content.push_str("*No matches found.*\n");
        } else {
            content.push_str(&format!("\n**Total matches:** {}\n", total_matches));
        }

        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            content,
        )])
        .with_description(format!("Search results for '{}'", args.query)))
    }

    /// Prepare an edit for a block with its content, parent block, and goal.
    #[prompt(
        name = "editing_assistant",
        description = "Read a block and its parent to prepare a refine, expand, summarize, or fix edit."
    )]
    pub async fn editing_assistant(
        &self,
        Parameters(args): Parameters<EditingAssistantArgs>,
    ) -> Result<GetPromptResult, McpError> {
        // `locate_block` now folds the existence check and the real read
        // into one — see its doc comment.
        let (context_id, _block_id, snapshot) = self
            .locate_block(&args.block_id)
            .await
            .map_err(|e| McpError::internal_error(e, None))?
            .ok_or_else(|| {
                McpError::invalid_params(format!("Block '{}' not found", args.block_id), None)
            })?;

        let edit_type = args.edit_type.as_deref().unwrap_or("refine");

        let mut content = String::new();

        content.push_str(&format!("# Editing Assistant: {}\n\n", args.block_id));
        content.push_str(&format!("**Document:** {}\n", context_id.to_hex()));
        content.push_str(&format!("**Role:** {}\n", snapshot.role.as_str()));
        content.push_str(&format!("**Kind:** {}\n", snapshot.kind.as_str()));
        content.push_str(&format!("**Edit type:** {}\n\n", edit_type));

        content.push_str("## Current Content\n\n");
        content.push_str("```\n");
        content.push_str(&snapshot.content);
        if !snapshot.content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str("```\n\n");

        // Add parent context if available. A genuine RPC failure here fails
        // the whole prompt rather than silently dropping the parent section
        // — consistent with this migration's no-silent-fallback rule, even
        // though the parent context is "supplementary" content.
        if let Some(parent_id) = snapshot.parent_id {
            let parent_snap = self
                .read_block(context_id, &parent_id)
                .await
                .map_err(|e| McpError::internal_error(e, None))?;
            if let Some(parent_snap) = parent_snap {
                content.push_str("## Parent Context\n\n");
                let preview = content_preview(&parent_snap.content, 500);
                content.push_str(&format!(
                    "[{}/{}]\n```\n{}\n```\n\n",
                    parent_snap.role.as_str(),
                    parent_snap.kind.as_str(),
                    preview
                ));
            }
        }

        // Add edit-type specific instructions
        content.push_str("## Instructions\n\n");
        match edit_type {
            "refine" => {
                content.push_str("Refine this block:\n");
                content.push_str("- Tighten the prose and remove filler.\n");
                content.push_str("- Fix grammar and spelling.\n");
                content.push_str("- Preserve the original meaning.\n");
            }
            "expand" => {
                content.push_str("Expand this block:\n");
                content.push_str("- Add missing detail and concrete examples.\n");
                content.push_str("- State each rule before its reason.\n");
            }
            "summarize" => {
                content.push_str("Summarize this block:\n");
                content.push_str("- Keep the key facts and decisions.\n");
                content.push_str("- Cut repetition while preserving meaning.\n");
            }
            "fix" => {
                content.push_str("Fix the defects in this block:\n");
                content.push_str("- Correct code bugs or broken commands.\n");
                content.push_str("- Resolve contradictions and incomplete sections.\n");
            }
            _ => {
                content.push_str(&format!(
                    "Unrecognized edit_type '{}'. State the changes to make.\n",
                    edit_type
                ));
            }
        }
        content.push_str(&format!(
            "\nApply the change with `kj block edit '{}' replace --start <N> --end <M> --content '<text>'` via the `shell` tool (1-indexed inclusive lines).\n",
            args.block_id
        ));

        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            content,
        )])
        .with_description(format!("Editing assistant for block '{}'", args.block_id)))
    }
}

// The instance's router, which `with_structured_output` edits; the macro's
// default builds a fresh one and would serve the static output schema.
#[tool_handler(router = self.tool_router)]
#[prompt_handler]
impl ServerHandler for KaijutsuMcp {
    /// Every tool call tracks cancellation by `RequestId` and dispatches
    /// through the tool router. `shell` answers in the call, never as an MCP
    /// Task: long work goes through `run_in_background` and `kj wait`.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let cancel_token = context.ct.child_token();
        let _inflight_guard = self.register_inflight(context.id.clone(), cancel_token.clone());

        let is_shell = request.name == "shell";
        let call = async {
            if !is_shell && self.remote().is_some_and(|remote| remote.managed_session.is_some())
                && let Err(error) = self.bind_own_session().await
            {
                return Ok(CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(error)])));
            }
            let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
            self.tool_router.call(tcc).await
        };
        tokio::select! {
            res = call => res,
            _ = cancel_token.cancelled() => {
                if is_shell {
                    self.best_effort_interrupt_joined().await;
                }
                Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text("Request cancelled"),
                ])))
            }
        }
    }

    // `enable_logging` is deprecated by SEP-2577 — see the import-site
    // comment above; kept for now so `logging/setLevel` keeps working.
    #[allow(deprecated)]
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .enable_prompts_list_changed()
            .enable_resources()
            .enable_resources_subscribe()
            .enable_resources_list_changed()
            .enable_logging()
            .enable_completions();
        let capabilities = if self.skills.is_some() {
            capabilities.enable_skills()
        } else {
            capabilities
        }
        .build();
        let mut config = ServerConfig::new(capabilities)
        // Advertise the newest protocol this rmcp knows, not `ProtocolVersion::
        // default()` (= `LATEST` = `V_2025_11_25`, which is NOT the newest known
        // version — `KNOWN_VERSIONS` tops out at `V_2026_07_28` in rmcp 3.4).
        // This value is the *fallback* a client lands on when it asks for
        // a version rmcp doesn't know; leaving it at the default would drop such
        // a client two steps, past a version we fully support. Bump deliberately
        // when rmcp learns a newer version.
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
        .with_instructions(match &self.peer_label {
            Some(label) => format!(
                "Kaijutsu peer-kernel MCP bridge ({label}). Your peer session binds automatically; use `shell` to run bounded kaish and `kj` commands on the target kernel."
            ),
            None => "Kaijutsu kernel MCP server. Your session's context binds itself; use `shell` to run kaish and `kj` commands (`kj help` lists them).".to_string(),
        });
        if let Some(label) = &self.peer_label {
            config.server_info.name = format!("kaijutsu-mcp-peer-{label}");
            config.server_info.version = env!("CARGO_PKG_VERSION").to_string();
        }
        config
    }

    /// SEP-2640 `skills/list`: curated kernel skills only.
    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        self.list_skill_manifests().await
    }

    /// SEP-2640 `skills/get`: one curated kernel skill manifest.
    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        self.get_skill_manifest(&request.uri).await
    }

    // Resources

    /// List parameterized resource templates.
    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let templates = vec![
            ResourceTemplate::new("kaijutsu://docs/{id}", "document")
                .with_title("Document Summary")
                .with_description("Document metadata and block summary for context {id}")
                .with_mime_type("application/json"),
            ResourceTemplate::new("kaijutsu://blocks/{id}/{key}", "block")
                .with_title("Block Content")
                .with_description("Plain text content of block {key} in document {id}")
                .with_mime_type("text/plain"),
            ResourceTemplate::new("kaijutsu://contexts/{id}/drift", "context_drift")
                .with_title("Context Drift Queue")
                .with_description("Pending coalesced drifts targeting context {id}")
                .with_mime_type("application/json"),
            ResourceTemplate::new("kaijutsu://contexts/{id}/turns", "context_turns")
                .with_title("Context Turn Lifecycle")
                .with_description("Recent turn lifecycle events (started, completed, failed) for context {id}")
                .with_mime_type("application/json"),
            ResourceTemplate::new("kaijutsu://contexts/{id}/events", "context_events")
                .with_title("Context Event Digest")
                .with_description("Coalesced digest of recent block and turn events for context {id}")
                .with_mime_type("application/json"),
        ];
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    /// List available concrete resources.
    ///
    /// Individual blocks are addressed via the `kaijutsu://blocks/{id}/{key}`
    /// template rather than enumerated here.
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources = Vec::new();

        resources.push(
            Resource::new("kaijutsu://docs", "documents")
                .with_title("All Documents")
                .with_description("List of all documents in the kernel")
                .with_mime_type("application/json"),
        );

        for doc_id in self.context_ids().await {
            let doc_hex = doc_id.to_hex();
            resources.push(
                Resource::new(format!("kaijutsu://docs/{}", doc_hex), doc_hex.clone())
                    .with_title(format!("Document: {}", doc_hex))
                    .with_description("Conversation document metadata and block summary")
                    .with_mime_type("application/json"),
            );
        }

        if let Some(remote) = self.remote()
            && let Some(joined) = remote.joined.read().await.as_ref()
        {
            let ctx_hex = joined.context_id.to_hex();
            resources.push(
                Resource::new(
                    format!("kaijutsu://contexts/{ctx_hex}/drift"),
                    format!("{ctx_hex}/drift"),
                )
                .with_title(format!("Drift: {}", joined.context_id.short()))
                .with_description("Pending coalesced drifts targeting the joined context")
                .with_mime_type("application/json"),
            );
            resources.push(
                Resource::new(
                    format!("kaijutsu://contexts/{ctx_hex}/turns"),
                    format!("{ctx_hex}/turns"),
                )
                .with_title(format!("Turns: {}", joined.context_id.short()))
                .with_description("Recent turn lifecycle events for the joined context")
                .with_mime_type("application/json"),
            );
            resources.push(
                Resource::new(
                    format!("kaijutsu://contexts/{ctx_hex}/events"),
                    format!("{ctx_hex}/events"),
                )
                .with_title(format!("Events: {}", joined.context_id.short()))
                .with_description("Coalesced digest of recent events for the joined context")
                .with_mime_type("application/json"),
            );
        }

        resources.extend(self.skill_resources().await);

        Ok(ListResourcesResult::with_all_items(resources))
    }

    /// Read a specific resource.
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = &request.uri;

        if skills::is_skill_uri_namespace(uri) {
            let document = self.read_skill_resource(uri).await?;
            return Ok(ReadResourceResult::new(vec![markdown_resource_contents(
                document,
                uri.clone(),
            )])
            .into());
        }

        // Parse URI: kaijutsu://docs, kaijutsu://docs/{id}, kaijutsu://blocks/{id}/{key},
        // kaijutsu://contexts/{id}/{drift|turns|events}
        if uri == "kaijutsu://docs" {
            // Return list of all documents. This wants only a per-context
            // count, but `context_blocks` transfers every block's full
            // content to compute it — there's no cheap count RPC today.
            // Not adding one now; revisit if this resource gets used
            // against contexts big enough for it to matter.
            let mut docs = Vec::new();
            for id in self.context_ids().await {
                let block_count = self
                    .context_blocks(id)
                    .await
                    .map_err(|e| McpError::internal_error(e, None))?
                    .map(|b| b.len())
                    .unwrap_or(0);
                docs.push(serde_json::json!({
                    "id": id.to_hex(),
                    "kind": "Conversation",
                    "block_count": block_count
                }));
            }

            let content = serde_json::to_string_pretty(&docs).unwrap_or_else(|_| "[]".to_string());

            return Ok(
                ReadResourceResult::new(vec![json_resource_contents(content, uri.clone())]).into(),
            );
        }

        if let Some(doc_id_str) = uri.strip_prefix("kaijutsu://docs/") {
            let doc_ctx_id = ContextId::parse(doc_id_str).map_err(|e| {
                McpError::invalid_params(
                    format!("Invalid document ID '{}': {}", doc_id_str, e),
                    None,
                )
            })?;
            // Return document metadata and block list. Off the mirror on
            // Remote — see `context_blocks_and_version`.
            let (blocks, version) = self
                .context_blocks_and_version(doc_ctx_id)
                .await
                .map_err(|e| McpError::internal_error(e, None))?
                .ok_or_else(|| {
                    McpError::invalid_params(format!("Document '{}' not found", doc_id_str), None)
                })?;
            let blocks: Vec<serde_json::Value> = blocks
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "id": s.id.to_key(),
                        "role": s.role.as_str(),
                        "kind": s.kind.as_str(),
                        "status": s.status.as_str(),
                        "content_preview": content_preview(&s.content, 100)
                    })
                })
                .collect();

            let result = serde_json::json!({
                "id": doc_id_str,
                "kind": "Conversation",
                "language": serde_json::Value::Null,
                "version": version,
                "blocks": blocks
            });

            let content =
                serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".to_string());

            return Ok(
                ReadResourceResult::new(vec![json_resource_contents(content, uri.clone())]).into(),
            );
        }

        if let Some(rest) = uri.strip_prefix("kaijutsu://blocks/") {
            // Parse doc_id/block_key
            let parts: Vec<&str> = rest.splitn(2, '/').collect();
            if parts.len() != 2 {
                return Err(McpError::invalid_params(
                    format!("Invalid block URI format: {}", uri),
                    None,
                ));
            }

            let doc_id_str = parts[0];
            let block_key = parts[1];

            // `locate_block` folds the existence check and the real read
            // into one — see its doc comment.
            let (_found_ctx_id, _block_id, snapshot) = self
                .locate_block(block_key)
                .await
                .map_err(|e| McpError::internal_error(e, None))?
                .ok_or_else(|| {
                    McpError::invalid_params(
                        format!(
                            "Block '{}' not found in document '{}'",
                            block_key, doc_id_str
                        ),
                        None,
                    )
                })?;

            return Ok(ReadResourceResult::new(vec![ResourceContents::text(
                snapshot.content.clone(),
                uri.clone(),
            )])
            .into());
        }

        if let Some(sub_uri) = SubscriptionUri::parse(uri) {
            match sub_uri {
                SubscriptionUri::Drift(ctx_id) => {
                    // Unlike other resource reads, this consumes queued drifts.
                    if let Some(pin) = self.remote().and_then(|remote| remote.managed_session.as_ref()) {
                        if ctx_id != pin.context {
                            return Err(McpError::invalid_params("Drift is not for the managed sidecar context", None));
                        }
                        self.bind_own_session().await.map_err(|error| McpError::internal_error(error, None))?;
                    }
                    let drifts: Vec<DriftRecord> = match self.remote() {
                        Some(remote) => {
                            let queue = remote.actor.drift_queue().await.map_err(|e| {
                                McpError::internal_error(format!("Error reading drift queue: {e}"), None)
                            })?;
                            let targeted: Vec<_> = queue
                                .into_iter()
                                .filter(|d| d.target_ctx == ctx_id)
                                .collect();
                            for drift in &targeted {
                                if let Err(e) = remote.actor.drift_cancel(drift.id).await {
                                    tracing::warn!(
                                        drift_id = drift.id,
                                        "Failed to cancel consumed drift: {e}"
                                    );
                                }
                            }
                            let mut remote_drifts: Vec<DriftRecord> = targeted
                                .into_iter()
                                .map(|d| DriftRecord {
                                    id: d.id,
                                    source_ctx: d.source_ctx.to_hex(),
                                    target_ctx: d.target_ctx.to_hex(),
                                    content: d.content,
                                    source_model: d.source_model,
                                    drift_kind: drift_kind_wire(d.drift_kind).to_string(),
                                    created_at: d.created_at,
                                })
                                .collect();
                            remote_drifts.extend(self.subscriptions.drain_local_drifts(ctx_id));
                            remote_drifts
                        }
                        None => self.subscriptions.drain_local_drifts(ctx_id),
                    };
                    let payload = serde_json::json!({
                        "context_id": ctx_id.to_hex(),
                        "drifts": drifts,
                    });
                    let content = serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| "{}".to_string());
                    return Ok(ReadResourceResult::new(vec![json_resource_contents(
                        content,
                        uri.clone(),
                    )])
                    .into());
                }
                SubscriptionUri::Turns(ctx_id) => {
                    let events = self.subscriptions.recent_turns(ctx_id);
                    let payload = serde_json::json!({
                        "context_id": ctx_id.to_hex(),
                        "events": events,
                    });
                    let content = serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| "{}".to_string());
                    return Ok(ReadResourceResult::new(vec![json_resource_contents(
                        content,
                        uri.clone(),
                    )])
                    .into());
                }
                SubscriptionUri::Events(ctx_id) => {
                    let events = self.subscriptions.recent_events(ctx_id);
                    let payload = serde_json::json!({
                        "context_id": ctx_id.to_hex(),
                        "events": events,
                    });
                    let content = serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| "{}".to_string());
                    return Ok(ReadResourceResult::new(vec![json_resource_contents(
                        content,
                        uri.clone(),
                    )])
                    .into());
                }
                SubscriptionUri::Doc(_) => {
                    // Handled above by the `kaijutsu://docs/` branch.
                }
            }
        }

        Err(McpError::invalid_params(
            format!("Unknown resource URI: {}", uri),
            None,
        ))
    }

    /// Accept notification categories advertised by this server and valid
    /// `kaijutsu://` resource subscription URIs.
    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut builder = SubscriptionFilter::builder();
        if requested.prompts_list_changed == Some(true) {
            builder = builder.prompts_list_changed();
        }
        if requested.resources_list_changed == Some(true) {
            builder = builder.resources_list_changed();
        }
        if let Some(ref uris) = requested.resource_subscriptions {
            let valid: Vec<String> = uris
                .iter()
                .filter(|uri| SubscriptionUri::parse(uri).is_some())
                .cloned()
                .collect();
            if !valid.is_empty() {
                builder = builder.resource_subscriptions(valid);
            }
        }
        Some(builder.build())
    }

    /// Stream coalesced `notifications/resources/updated` events for the
    /// accepted resource URIs until the client cancels or the connection drops.
    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        let accepted_uris: Vec<String> = context
            .accepted()
            .resource_subscriptions
            .clone()
            .unwrap_or_default();

        // Map canonical parsed URI -> exact accepted string requested by client.
        let mut accepted_map: std::collections::HashMap<SubscriptionUri, String> =
            std::collections::HashMap::new();
        let mut parsed_uris = Vec::new();
        let mut drift_targets: HashSet<ContextId> = HashSet::new();

        for raw_uri in accepted_uris {
            if let Some(parsed) = SubscriptionUri::parse(&raw_uri) {
                if let SubscriptionUri::Drift(ctx_id) = parsed {
                    drift_targets.insert(ctx_id);
                }
                accepted_map.insert(parsed, raw_uri);
                parsed_uris.push(parsed);
            }
        }

        let _guard = self.subscriptions.register_subscriber(parsed_uris);
        let mut rx = self.subscriptions.subscribe();

        let remote_drift = self
            .remote()
            .filter(|_| !drift_targets.is_empty())
            .cloned();

        let mut change_rx = remote_drift.as_ref().map(|r| r.change.subscribe());
        let mut drift_tick = tokio::time::interval(std::time::Duration::from_secs(2));
        drift_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut seen_drift_ids: HashSet<u64> = HashSet::new();

        loop {
            tokio::select! {
                _ = context.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(uri) => {
                            let target = SubscriptionUri::parse(&uri)
                                .and_then(|parsed| accepted_map.get(&parsed));
                            if let Some(accepted_uri) = target {
                                match context.sink().notify_resource_updated(accepted_uri.clone()).await {
                                    Ok(()) => {}
                                    Err(SubscriptionSendError::SubscriptionClosed) => break,
                                    Err(e) => {
                                        tracing::debug!(uri = %accepted_uri, "subscription notify failed: {e}");
                                        break;
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            // Missed notifications cannot be replayed: tell the
                            // client every subscribed resource may have changed.
                            tracing::warn!("subscription listener lagged by {n} notifications; resyncing all subscribed resources");
                            for accepted_uri in accepted_map.values() {
                                match context.sink().notify_resource_updated(accepted_uri.clone()).await {
                                    Ok(()) => {}
                                    Err(_) => return Ok(()),
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = drift_tick.tick(), if remote_drift.is_some() => {
                    if let Some(ref remote) = remote_drift {
                        poll_remote_drifts(remote, &drift_targets, &mut seen_drift_ids, &self.subscriptions).await;
                    }
                }
                changed = async {
                    match change_rx.as_mut() {
                        Some(rx) => rx.changed().await.is_ok(),
                        None => std::future::pending().await,
                    }
                }, if change_rx.is_some() => {
                    if !changed {
                        change_rx = None;
                        continue;
                    }
                    if let Some(ref remote) = remote_drift {
                        poll_remote_drifts(remote, &drift_targets, &mut seen_drift_ids, &self.subscriptions).await;
                    }
                }
            }
        }

        Ok(())
    }

    // ========================================================================
    // Completion
    // ========================================================================

    /// Provide completions for prompts and resources.
    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, McpError> {
        let values = match &request.r#ref {
            rmcp::model::Reference::Prompt(prompt_ref) => {
                // Complete prompt arguments
                match prompt_ref.name.as_str() {
                    "analyze_document" | "editing_assistant" => {
                        if request.argument.name == "document_id"
                            || request.argument.name == "block_id"
                        {
                            // Complete document IDs
                            self.context_ids()
                                .await
                                .into_iter()
                                .map(|id| id.to_hex())
                                .filter(|id| id.contains(&request.argument.value))
                                .take(10)
                                .collect()
                        } else if request.argument.name == "focus" {
                            // Complete focus values
                            vec!["all", "structure", "content", "activity"]
                                .into_iter()
                                .filter(|v| v.contains(&request.argument.value))
                                .map(String::from)
                                .collect()
                        } else if request.argument.name == "edit_type" {
                            // Complete edit types
                            vec!["refine", "expand", "summarize", "fix"]
                                .into_iter()
                                .filter(|v| v.contains(&request.argument.value))
                                .map(String::from)
                                .collect()
                        } else {
                            Vec::new()
                        }
                    }
                    "search_context" => {
                        if request.argument.name == "document_id" {
                            self.context_ids()
                                .await
                                .into_iter()
                                .map(|id| id.to_hex())
                                .filter(|id| id.contains(&request.argument.value))
                                .take(10)
                                .collect()
                        } else {
                            Vec::new()
                        }
                    }
                    _ => Vec::new(),
                }
            }
            rmcp::model::Reference::Resource(resource_ref) => {
                // Complete resource URIs
                let prefix = &resource_ref.uri;
                if prefix.starts_with("kaijutsu://docs") {
                    self.context_ids()
                        .await
                        .into_iter()
                        .map(|id| format!("kaijutsu://docs/{}", id.to_hex()))
                        .filter(|uri| uri.contains(&request.argument.value))
                        .take(10)
                        .collect()
                } else {
                    Vec::new()
                }
            }
            // `Reference` is `#[non_exhaustive]` upstream — completion
            // requests only ever carry a prompt or resource-template ref
            // today, so a third variant would mean rmcp added a new
            // completion target this handler doesn't know about yet.
            // Returning no completions is safe here (unlike silently
            // guessing a match), so this isn't a crash-worthy case.
            _ => Vec::new(),
        };

        Ok(CompleteResult::new(
            CompletionInfo::new(values).map_err(|e| McpError::invalid_params(e, None))?,
        ))
    }

    // ========================================================================
    // Logging
    // ========================================================================

    /// Set the logging level.
    // `SetLevelRequestParams` (whole struct, including its `level` field) is
    // deprecated by SEP-2577 — see the import-site comment above; kept for
    // now so `logging/setLevel` keeps working.
    #[allow(deprecated)]
    async fn set_level(
        &self,
        request: SetLevelRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let mut level = self
            .server_state
            .log_level
            .lock()
            .map_err(|_| McpError::internal_error("Lock error", None))?;
        *level = request.level;
        tracing::info!("Log level set to {:?}", request.level);
        Ok(())
    }

    // ========================================================================
    // Cancellation
    // ========================================================================

    /// Handle cancellation notifications.
    async fn on_cancelled(
        &self,
        notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) -> () {
        tracing::info!(
            request_id = ?notification.request_id,
            reason = ?notification.reason,
            "Request cancelled"
        );
        if let Some(ref request_id) = notification.request_id
            && let Ok(map) = self.inflight.lock()
            && let Some(token) = map.get(request_id)
        {
            token.cancel();
        }
    }
}

/// Build a `ResourceContents::TextResourceContents` tagged as `application/json`.
fn json_resource_contents(text: String, uri: String) -> ResourceContents {
    ResourceContents::TextResourceContents {
        uri,
        mime_type: Some("application/json".to_string()),
        text,
        meta: None,
    }
}

/// Build a `ResourceContents::TextResourceContents` tagged as Markdown.
fn markdown_resource_contents(text: String, uri: String) -> ResourceContents {
    ResourceContents::TextResourceContents {
        uri,
        mime_type: Some("text/markdown".to_string()),
        text,
        meta: None,
    }
}

/// Wire string for a kernel [`kaijutsu_types::DriftKind`].
fn drift_kind_wire(kind: kaijutsu_types::DriftKind) -> &'static str {
    match kind {
        kaijutsu_types::DriftKind::Push => "push",
        kaijutsu_types::DriftKind::Pull => "pull",
        kaijutsu_types::DriftKind::Merge => "merge",
        kaijutsu_types::DriftKind::Distill => "distill",
        kaijutsu_types::DriftKind::Notification => "notification",
        kaijutsu_types::DriftKind::Fork => "fork",
    }
}

/// Poll the remote kernel's drift queue for unseen drifts targeting any context
/// in `targets`, notifying `subscriptions` once per drift ID.
async fn poll_remote_drifts(
    remote: &RemoteState,
    targets: &HashSet<ContextId>,
    seen_ids: &mut HashSet<u64>,
    subscriptions: &SubscriptionHub,
) {
    let queue = match remote.actor.drift_queue().await {
        Ok(q) => q,
        Err(e) => {
            tracing::debug!("subscription drift poll failed: {e}");
            return;
        }
    };
    let live_ids: HashSet<u64> = queue.iter().map(|d| d.id).collect();
    seen_ids.retain(|id| live_ids.contains(id));

    for drift in queue {
        if targets.contains(&drift.target_ctx) && seen_ids.insert(drift.id) {
            subscriptions.notify_drift(drift.target_ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn content_preview_cuts_multibyte_text_at_a_char_boundary() {
        // 3 bytes per char; byte 100 falls inside the 34th char.
        let text = "会".repeat(60);
        let preview = super::content_preview(&text, 100);
        assert!(preview.ends_with("..."), "{preview}");
        assert!(preview.len() <= 103, "{}", preview.len());
        assert_eq!(super::content_preview("short", 100), "short");
        let ascii = "a".repeat(150);
        assert_eq!(super::content_preview(&ascii, 100), format!("{}...", "a".repeat(100)));
    }

    use super::*;

    /// The peer nick follows the `<kind>/<name>` convention
    /// (docs/rings.md): a session labeled "toad" attaches as
    /// "mcp/toad", not the bare label or the app's legacy bare nick.
    #[test]
    fn peer_nick_for_label_uses_mcp_prefix_convention() {
        assert_eq!(peer_nick_for_label("toad"), "mcp/toad");
        assert_eq!(peer_nick_for_label("e2e-session-123"), "mcp/e2e-session-123");
        assert_eq!(peer_nick_for_label(""), "mcp/");
    }

    use kaijutsu_types::ContextId;

    #[tokio::test]
    async fn managed_shell_cancel_before_submit_does_not_call_the_kernel_again() {
        use kaijutsu_client::ConnectionStatus;
        use rmcp::model::CallToolRequestParams;
        use std::time::Duration;

        let (server_io, _client_io) = tokio::io::duplex(4096);
        let service = rmcp::service::serve_directly::<RoleServer, _, _, _, _>(KaijutsuMcp::new(), server_io, None);
        for managed in [true, false] {
            let context_id = ContextId::new();
            let (actor, mut commands, status) = ActorHandle::with_status_for_test();
            status.send_replace(ConnectionStatus::Connected {
                kernel_id: kaijutsu_types::KernelId::new(), context_id: Some(context_id), since_ms: 0,
            });
            let mut mcp = KaijutsuMcp::new();
            mcp.backend = Backend::Remote(RemoteState {
                actor,
                change: watch::channel(0).0,
                // A prior call joined this context; the shell being canceled has not submitted yet.
                joined: Arc::new(tokio::sync::RwLock::new(Some(JoinedContext {
                    context_id,
                    label: "agent".into(),
                    _pulse_task: Arc::new(AbortOnDrop(tokio::spawn(std::future::pending::<()>()).abort_handle())),
                }))),
                bindings: Arc::default(),
                managed_session: None,
                parent: None,
                character: None,
                subscriptions: mcp.subscriptions.clone(),
            });
            if managed {
                mcp = mcp.with_managed_session(session_binding::ManagedSession {
                    context: context_id, parent: ContextId::new(), agent: "agy-acp".into(), session: "fixture".into(),
                }).unwrap();
            } else {
                *mcp.agent_name.lock().unwrap() = Some("claude-code".into());
                *mcp.session_id.lock().unwrap() = Some("fixture".into());
            }

            let request = CallToolRequestParams::new("shell").with_arguments(
                serde_json::Map::from_iter([("command".into(), serde_json::json!("echo fixture"))]),
            );
            let context = RequestContext::new(RequestId::Number(1), service.peer().clone());
            let cancel = context.ct.clone();
            let mut call = std::pin::pin!(ServerHandler::call_tool(&mcp, request, context));
            let _binding = tokio::select! {
                cmd = commands.recv() => cmd.expect("binding RPC"),
                result = &mut call => panic!("shell returned before its binding RPC: {result:?}"),
                _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("shell did not try to bind"),
            };
            cancel.cancel();

            if !managed {
                // The legacy bridge still attempts an interrupt; dropping the command ends its best-effort wait.
                let interrupt = tokio::select! {
                    cmd = commands.recv() => cmd.expect("legacy interrupt RPC"),
                    result = &mut call => panic!("legacy cancel returned without interrupting: {result:?}"),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("legacy cancel did not try to interrupt"),
                };
                drop(interrupt);
            }
            let result = tokio::select! {
                biased;
                _ = commands.recv() => panic!("unexpected kernel RPC after cancel (managed={managed})"),
                result = &mut call => result.unwrap(),
                _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("cancel waited for the kernel (managed={managed})"),
            };
            let CallToolResponse::Complete(result) = result else {
                panic!("expected a complete cancellation response")
            };
            assert_eq!(result.is_error, Some(true));
            assert_eq!(content_text(&result), "Request cancelled");
            tokio::select! {
                biased;
                _ = commands.recv() => panic!("cancel left a queued kernel RPC (managed={managed})"),
                _ = std::future::ready(()) => {}
            }
        }
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn tool_reads_hide_drafts_but_compose_queries_retain_them() {
        let principal = PrincipalId::new();
        let store = shared_block_store(principal);
        let ctx = ContextId::new();
        store.create_document(ctx, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let draft = store.edit_draft(ctx, principal, 0, "unfinished", 0).unwrap();
        let mcp = KaijutsuMcp::with_store(store.clone());
        assert!(mcp.read_block(ctx, &draft).await.unwrap().is_none());
        assert!(mcp.context_blocks(ctx).await.unwrap().unwrap().is_empty());
        assert!(mcp.context_blocks_and_version(ctx).await.unwrap().unwrap().0.is_empty());
        assert_eq!(store.block_snapshots(ctx).unwrap().len(), 1);
        store.submit_draft(ctx, principal, None).unwrap();
        assert_eq!(mcp.read_block(ctx, &draft).await.unwrap().unwrap().content, "unfinished");
        assert_eq!(mcp.context_blocks(ctx).await.unwrap().unwrap().len(), 1);
    }

    // ========================================================================
    // ShellCompletion JSON envelope
    //
    // Locks in the wire contract returned by `shell`.
    // Agents parse this JSON to extract `stdout`, `exit_code`, structured
    // `data`, and `block_id` for follow-up reads. Changing the shape is
    // an agent-visible break — start here when you do.
    // ========================================================================

    fn make_result_snapshot(content: &str, exit_code: Option<i32>) -> kaijutsu_types::BlockSnapshot {
        let ctx_id = ContextId::new();
        let call_id = kaijutsu_types::BlockId {
            context_id: ctx_id,
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        let result_id = kaijutsu_types::BlockId {
            context_id: ctx_id,
            principal_id: PrincipalId::new(),
            seq: 2,
        };
        kaijutsu_types::BlockSnapshot::tool_result(
            result_id,
            call_id,
            kaijutsu_types::ToolKind::Shell,
            content,
            exit_code.is_some_and(|c| c != 0),
            exit_code,
            None,
        )
    }

    /// Like [`make_result_snapshot`] but with a separate stderr stream.
    fn make_result_snapshot_with_stderr(
        content: &str,
        stderr: &str,
        exit_code: Option<i32>,
    ) -> kaijutsu_types::BlockSnapshot {
        let mut snap = make_result_snapshot(content, exit_code);
        snap.stderr = Some(stderr.to_string());
        snap
    }

    #[test]
    fn test_shell_completion_done_success_envelope() {
        let snap = make_result_snapshot("hello world\n", Some(0));
        let block_key = snap.id.to_key();
        let completion = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 42,
        };
        let json: serde_json::Value = completion.to_value();

        assert_eq!(json["stdout"], "hello world\n");
        assert_eq!(json["stderr"], "", "no stderr → empty string");
        assert_eq!(json["exit_code"], 0);
        assert_eq!(json["status"], "done");
        assert_eq!(json["block_id"], block_key);
        assert_eq!(json["content_type"], "text/plain");
        assert_eq!(json["ephemeral"], false);
        assert!(json["data"].is_null(), "no OutputData → data must be null");
        assert_eq!(json["elapsed_ms"], 42);
    }

    fn content_text(result: &CallToolResult) -> String {
        match result.content.as_slice() {
            [ContentBlock::Text(t)] => t.text.clone(),
            other => panic!("expected one text content block, got {other:?}"),
        }
    }

    /// The model reads the output, not the envelope: plain stdout in
    /// `content`, the whole envelope in `structuredContent` for programs.
    /// Falsified by serializing the envelope into `content`.
    #[test]
    fn content_is_the_output_and_structured_content_the_envelope() {
        let completion = ShellCompletion::Done { snapshot: Box::new(make_result_snapshot("hello\n", Some(0))), elapsed_ms: 7 };
        let value = completion.to_value();
        let result = completion.to_tool_result();
        assert_eq!(result.structured_content.as_ref(), Some(&value), "structuredContent is the envelope");
        assert_eq!(content_text(&result), "hello\n");
        assert_eq!(result.is_error, Some(false));
    }

    /// Claude Code shows the model `structuredContent` whenever a result
    /// has it, so a bridge serving an agent host sends text alone and
    /// declares no output schema; a scripted bridge keeps both. Falsified by
    /// the envelope reaching an agent host, or a script losing it.
    #[test]
    fn an_agent_host_reads_text_alone_and_a_script_gets_the_envelope() {
        let mut env = envelope(ShellStatus::Error);
        env.exit_code = Some(3);
        env.stdout = "partial\n".into();
        let text = shell_tool_result(&env, false);
        assert_eq!(text.structured_content, None);
        assert_eq!(content_text(&text), "partial\n[error, exit 3]");
        assert_eq!(text.is_error, Some(true), "a failure still sets isError");
        let scripted = shell_tool_result(&env, true);
        assert_eq!(scripted.structured_content, Some(env.to_value()));
        // A finished command's nonzero exit is named even when its status is done.
        env.status = ShellStatus::Done;
        assert_eq!(shell_text(&env), "partial\n[exit 3]");

        let host = KaijutsuMcp::new().with_structured_output(false);
        assert!(host.tool_router.map["shell"].attr.output_schema.is_none());
        let script = KaijutsuMcp::new().with_structured_output(true);
        assert!(script.tool_router.map["shell"].attr.output_schema.is_some());
        // What the handler serves (`tools/list`, `get_tool`), not only the map.
        let served = |mcp: &KaijutsuMcp| ServerHandler::get_tool(mcp, "shell").expect("shell is served").output_schema;
        assert!(served(&host).is_none(), "an agent host is served no output schema");
        assert!(served(&script).is_some(), "a script is served the output schema");
    }

    fn envelope(status: ShellStatus) -> ShellEnvelope {
        ShellEnvelope::new(status)
    }

    /// A model reads the command's text. Structured data neither replaces it
    /// nor follows it; `--json` prints the data as stdout.
    #[test]
    fn content_shows_the_text_and_never_the_structured_data() {
        let mut env = envelope(ShellStatus::Done);
        env.exit_code = Some(0);
        env.stdout = "a  live\n".into();
        env.data = Some(serde_json::json!([{"id": "01a2", "live": true}]));
        assert_eq!(shell_text(&env), "a  live\n");
        env.data = None;
        assert_eq!(shell_text(&env), "a  live\n");
        env.stdout = r#"[{"id":"01a2","live":true}]"#.into();
        assert_eq!(shell_text(&env), env.stdout, "what `--json` prints is the text");
    }

    /// A failure says so after the output, with stderr marked.
    #[test]
    fn content_names_a_failure_after_the_output() {
        let mut env = envelope(ShellStatus::Error);
        env.exit_code = Some(3);
        env.stdout = "partial".into();
        env.stderr = "boom\n".into();
        assert_eq!(shell_text(&env), "partial\n[stderr]\nboom\n[error, exit 3]");
    }

    /// A background or held call names what to collect it with.
    #[test]
    fn content_names_the_receipt_for_background_and_held_calls() {
        let mut env = envelope(ShellStatus::Running);
        env.operation_id = Some("op-1".into());
        env.data = Some(serde_json::json!({"command_block_id": "x", "context_id": "y"}));
        let text = shell_text(&env);
        assert!(text.contains("kj wait --operation op-1"), "{text}");
        assert!(!text.contains("command_block_id"), "a receipt's data is not output: {text}");

        env.status = ShellStatus::Waiting;
        env.ask_id = Some("ask-9".into());
        let text = shell_text(&env);
        assert!(text.contains("ask ask-9") && text.contains("kj wait --operation op-1"), "{text}");
    }

    /// Silence is said, not sent as an empty string; warnings and errors
    /// always show.
    #[test]
    fn content_says_no_output_and_keeps_warnings_and_errors() {
        let mut env = envelope(ShellStatus::Done);
        env.exit_code = Some(0);
        assert_eq!(shell_text(&env), "(no output)");
        env.warning = Some("cwd is /".into());
        env.did_spill = Some(true);
        assert_eq!(shell_text(&env), "[warning: cwd is /; output truncated]");
        let mut env = envelope(ShellStatus::Timeout);
        env.error = Some("Timeout after 30s".into());
        assert_eq!(shell_text(&env), "[timeout; Timeout after 30s]");
    }

    /// A nonzero exit sets `isError`, matching the in-kernel `shell` tool.
    /// One tool name, one error rule — the two builders disagreeing about
    /// this is what the shared envelope exists to end.
    #[test]
    fn nonzero_exit_is_a_tool_error() {
        let snap = make_result_snapshot("boom\n", Some(127));
        let result = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 2,
        }
        .to_tool_result();

        assert_eq!(result.is_error, Some(true));
        let body = result.structured_content.as_ref().unwrap();
        assert_eq!(body["exit_code"], 127);
        assert_eq!(
            body["status"], "error",
            "the flag and the status field must never disagree"
        );
    }

    /// Exit 0 is not an error, and neither is a `null` exit code — a code
    /// that has not replicated is unknown, and flagging unknown as failure
    /// would make every slow replication look like a broken command.
    #[test]
    fn zero_exit_is_not_a_tool_error() {
        let result = ShellCompletion::Done {
            snapshot: Box::new(make_result_snapshot("fine\n", Some(0))),
            elapsed_ms: 1,
        }
        .to_tool_result();
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content.as_ref().unwrap()["status"], "done");
    }

    /// A timeout is an error: the tool has no outcome to report, and a
    /// caller that reads it as success acts on output that never arrived.
    #[test]
    fn a_timeout_is_a_tool_error() {
        let result = ShellCompletion::Timeout {
            cmd_block_id: make_result_snapshot("", None).id,
            timeout_secs: 30,
            elapsed_ms: 30_000,
        }
        .to_tool_result();
        assert_eq!(result.is_error, Some(true));
        let body = result.structured_content.as_ref().unwrap();
        assert_eq!(body["status"], "timeout");
        assert_eq!(body["exit_code"], -1);
        assert!(body["error"].as_str().unwrap().contains("Timeout"));
    }

    /// Both builders answer the same tool name, so both must emit the same
    /// keys. This is the assertion that fails if either side grows a field
    /// the other does not have.
    #[test]
    fn the_envelope_carries_every_shared_key() {
        let cases = vec![
            ShellCompletion::Done {
                snapshot: Box::new(make_result_snapshot("x", Some(0))),
                elapsed_ms: 1,
            },
            ShellCompletion::Timeout {
                cmd_block_id: make_result_snapshot("", None).id,
                timeout_secs: 5,
                elapsed_ms: 5_000,
            },
            ShellCompletion::StreamClosed {
                cmd_block_id: make_result_snapshot("", None).id,
                elapsed_ms: 7,
            },
        ];
        for case in cases {
            let value = case.to_value();
            let obj = value.as_object().expect("an object");
            for key in ShellEnvelope::KEYS {
                assert!(obj.contains_key(*key), "key {key} missing from {value}");
            }
        }
    }

    /// This path polls a block snapshot, which carries neither kaish's
    /// `ExecResult` nor the shell's cwd. Those fields must read `null` — "this
    /// path cannot know" — never a fabricated `false`/empty that would read
    /// as fact.
    #[test]
    fn fields_this_path_cannot_know_are_null_not_invented() {
        let value = ShellCompletion::Done {
            snapshot: Box::new(make_result_snapshot("x", Some(0))),
            elapsed_ms: 1,
        }
        .to_value();
        assert_eq!(value["did_spill"], serde_json::Value::Null);
        assert_eq!(value["latch"], serde_json::Value::Null);
        assert_eq!(value["operation_id"], serde_json::Value::Null);
        assert_eq!(value["cwd"], serde_json::Value::Null);
    }

    /// The declared schema and the envelope must not drift. Every `required`
    /// key in the schema has to actually appear in a Done envelope.
    #[test]
    fn output_schema_matches_the_envelope() {
        let snap = make_result_snapshot("x\n", Some(0));
        let value = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 1,
        }
        .to_value();

        let schema = shell_output_schema();
        let required = schema["required"].as_array().expect("required list");
        for key in required {
            let key = key.as_str().unwrap();
            assert!(
                value.get(key).is_some(),
                "schema requires `{key}` but the envelope has no such field"
            );
        }

        let props = schema["properties"].as_object().expect("properties");
        for key in value.as_object().unwrap().keys() {
            assert!(
                props.contains_key(key),
                "envelope emits `{key}` but the schema does not declare it"
            );
        }
    }

    /// `to_json()` must use `OutputData::to_json()`'s semantic form — a kj
    /// structured payload (`rich_json`) rendered verbatim as its own array/
    /// object — not the raw `{headers, root, rich_json}` wire struct that
    /// `serde_json::to_value(&OutputData)` would produce. This is the wiring
    /// this fix restores: `kj` commands populate `rich_json`, but before it
    /// the MCP `shell` tool returned `data: null` for every kj command
    /// because kj's payload never rode `.output` in the first place.
    #[test]
    fn test_shell_completion_done_rich_json_data_is_verbatim_array() {
        let mut snap = make_result_snapshot("bass\nbassline\n", Some(0));
        snap.output = Some(
            kaijutsu_types::OutputData::new()
                .with_rich_json(serde_json::json!(["bass", "bassline"])),
        );
        let completion = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 7,
        };
        let json: serde_json::Value = completion.to_value();

        assert_eq!(
            json["data"],
            serde_json::json!(["bass", "bassline"]),
            "data must be the rich_json array itself, not the {{headers,root,rich_json}} struct"
        );
    }

    #[test]
    fn test_shell_completion_surfaces_stderr_separately() {
        // A successful-with-warnings command: stdout + stderr + exit 0. The
        // envelope keeps them apart (the old merge would have hidden stderr
        // inside stdout).
        let snap =
            make_result_snapshot_with_stderr("build ok\n", "warning: unused variable\n", Some(0));
        let json: serde_json::Value = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 3,
        }
        .to_value();

        assert_eq!(json["stdout"], "build ok\n");
        assert_eq!(json["stderr"], "warning: unused variable\n");
        assert_eq!(
            json["exit_code"], 0,
            "stderr present does not imply failure"
        );
        assert_eq!(json["status"], "done");
    }

    #[test]
    fn test_shell_completion_done_failure_propagates_exit_code() {
        // `false` builtin or `kj` Err — non-zero exit_code persisted on block.
        let snap = make_result_snapshot("error: something broke\n", Some(7));
        let completion = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 5,
        };
        let json: serde_json::Value = completion.to_value();

        assert_eq!(json["exit_code"], 7);
        assert_eq!(json["status"], "error");
        assert_eq!(json["stdout"], "error: something broke\n");
    }

    #[test]
    fn test_shell_completion_missing_exit_code_is_null_not_zero() {
        // A missing exit_code means it hasn't replicated — surface `null`, NOT
        // a false `0`. A `0` reads as success and masks the replication gap
        // that produced the empty-stdout-after-reconnect bug; `null` is self-
        // announcing so callers don't trust a fabricated success.
        let snap = make_result_snapshot("ok\n", None);
        let json: serde_json::Value = ShellCompletion::Done {
            snapshot: Box::new(snap),
            elapsed_ms: 1,
        }
        .to_value();
        assert!(
            json["exit_code"].is_null(),
            "missing exit_code must be null, got {}",
            json["exit_code"]
        );
    }

    #[test]
    fn test_shell_completion_timeout_envelope() {
        let ctx_id = ContextId::new();
        let cmd_block_id = kaijutsu_types::BlockId {
            context_id: ctx_id,
            principal_id: PrincipalId::new(),
            seq: 99,
        };
        let block_key = cmd_block_id.to_key();
        let completion = ShellCompletion::Timeout {
            cmd_block_id,
            timeout_secs: 300,
            elapsed_ms: 300_000,
        };
        let json: serde_json::Value = completion.to_value();

        assert_eq!(json["status"], "timeout");
        assert_eq!(json["exit_code"], -1);
        assert_eq!(json["block_id"], block_key);
        assert_eq!(json["elapsed_ms"], 300_000);
        assert!(
            json["error"].as_str().unwrap().contains("300s"),
            "timeout error string should mention duration: {json}"
        );
    }

    #[test]
    fn test_shell_completion_stream_closed_envelope() {
        let ctx_id = ContextId::new();
        let cmd_block_id = kaijutsu_types::BlockId {
            context_id: ctx_id,
            principal_id: PrincipalId::new(),
            seq: 99,
        };
        let completion = ShellCompletion::StreamClosed {
            cmd_block_id,
            elapsed_ms: 50,
        };
        let json: serde_json::Value = completion.to_value();

        assert_eq!(json["status"], "stream_closed");
        assert_eq!(json["exit_code"], -1);
        assert!(json["error"].is_string());
    }

    // ------------------------------------------------------------------
    // progress_line — the pure render at the core of `shell`'s live
    // narration. See `run_progress_relay` for how these lines reach the
    // wire; this is the falsifiable part.
    // ------------------------------------------------------------------

    fn block_id(ctx: ContextId) -> BlockId {
        BlockId {
            context_id: ctx,
            principal_id: PrincipalId::new(),
            seq: 1,
        }
    }

    #[test]
    fn progress_line_tool_call_names_the_tool() {
        let ctx = ContextId::new();
        let snap = kaijutsu_types::BlockSnapshotBuilder::new(block_id(ctx), BlockKind::ToolCall)
            .tool_name("shell")
            .tool_input("{\"command\":\"cargo check\"}")
            .build();
        let line = progress_line(ctx, &snap).expect("a ToolCall block narrates");
        assert!(line.contains("shell"), "line should name the tool: {line}");
        assert!(line.contains("tool_call"), "line should say what kind of block this is: {line}");
    }

    #[test]
    fn progress_line_text_carries_first_line_of_content() {
        let ctx = ContextId::new();
        let snap = kaijutsu_types::BlockSnapshotBuilder::new(block_id(ctx), BlockKind::Text)
            .content("building the thing")
            .build();
        let line = progress_line(ctx, &snap).expect("a Text block narrates");
        assert!(line.contains("building the thing"), "line should carry the content: {line}");
    }

    #[test]
    fn progress_line_hides_thinking_and_trace() {
        let ctx = ContextId::new();
        let thinking = kaijutsu_types::BlockSnapshotBuilder::new(block_id(ctx), BlockKind::Thinking)
            .content("reasoning about the next step...")
            .build();
        assert!(progress_line(ctx, &thinking).is_none(), "Thinking must never narrate");

        let trace = kaijutsu_types::BlockSnapshotBuilder::new(block_id(ctx), BlockKind::Trace)
            .content("rc lifecycle ran S00-stance.kai")
            .build();
        assert!(progress_line(ctx, &trace).is_none(), "Trace must never narrate");
    }

    #[test]
    fn progress_line_truncates_non_ascii_at_a_char_boundary() {
        let ctx = ContextId::new();
        // Every character here is 3 bytes in UTF-8 and the prefix
        // ("context XXXXXXXX [text] ") is a fixed 24 ASCII bytes, so byte
        // 200 of the formatted line falls inside a character, not on its
        // boundary — the case a raw `&s[..200]` slice would panic on.
        let content = "日本語のテキスト".repeat(20);
        let snap = kaijutsu_types::BlockSnapshotBuilder::new(block_id(ctx), BlockKind::Text)
            .content(content)
            .build();
        let line = progress_line(ctx, &snap).expect("a Text block narrates");
        assert!(
            line.len() <= PROGRESS_LINE_MAX_BYTES,
            "line exceeds the byte cap: {} bytes",
            line.len()
        );
        // A `String` is valid UTF-8 by construction — re-validate explicitly
        // so a future change to the truncation can't silently start
        // producing a lossy conversion instead of a clean cut.
        assert!(std::str::from_utf8(line.as_bytes()).is_ok(), "line must stay valid UTF-8");
    }

    #[test]
    fn progress_line_keeps_only_the_first_line() {
        let ctx = ContextId::new();
        let snap = kaijutsu_types::BlockSnapshotBuilder::new(block_id(ctx), BlockKind::Text)
            .content("first line\nsecond line\nthird line")
            .build();
        let line = progress_line(ctx, &snap).expect("a Text block narrates");
        assert!(line.contains("first line"), "line should carry the first line: {line}");
        assert!(!line.contains("second line"), "line must not carry later lines: {line}");
        assert!(!line.contains("third line"), "line must not carry later lines: {line}");
    }

    // ------------------------------------------------------------------
    // Progress-watch reference counting — the fix for two concurrent
    // `shell` calls' relays racing to narrow a watch the other still
    // relies on. Pure `HashMap<ContextId, usize>` state, no actor or
    // runtime needed for `progress_watch_acquire`/`progress_watch_release`
    // themselves; the guard-drop test needs `#[tokio::test]` only because
    // `Drop` spawns a detached task, matching `AbortOnDrop`'s established
    // pattern in this file.
    // ------------------------------------------------------------------

    /// Two acquirers of the same context: only the first reports "must add
    /// the watch" (the 0→1 transition); the second finds it already held.
    ///
    /// Falsified with: `progress_watch_acquire` always returning `true`
    /// (report add on every acquire) — confirmed failing (second assertion
    /// tripped), then reverted.
    #[test]
    fn progress_watch_second_acquirer_does_not_re_add() {
        let mut state = ProgressWatchState::default();
        let ctx = ContextId::new();
        assert!(
            progress_watch_acquire(&mut state, ctx),
            "first acquirer must add the watch"
        );
        assert!(
            !progress_watch_acquire(&mut state, ctx),
            "second acquirer must not re-add a watch the first one already holds"
        );
    }

    /// After two acquirers, the first release must not report "must
    /// remove" (another holder still relies on the watch); the second
    /// release — the 1→0 transition — must.
    ///
    /// Falsified with: `progress_watch_release` always returning `true`
    /// (report remove on every release) — confirmed failing (first
    /// assertion tripped), then reverted.
    #[test]
    fn progress_watch_only_last_release_removes() {
        let mut state = ProgressWatchState::default();
        let ctx = ContextId::new();
        progress_watch_acquire(&mut state, ctx);
        progress_watch_acquire(&mut state, ctx);
        assert!(
            !progress_watch_release(&mut state, ctx),
            "first release must not remove the watch — a second holder still relies on it"
        );
        assert!(
            progress_watch_release(&mut state, ctx),
            "second (last) release must remove the watch"
        );
    }

    /// A context acquired once and released once round-trips: add, then
    /// remove.
    #[test]
    fn progress_watch_single_acquire_release_round_trips() {
        let mut state = ProgressWatchState::default();
        let ctx = ContextId::new();
        assert!(progress_watch_acquire(&mut state, ctx), "sole acquirer must add the watch");
        assert!(progress_watch_release(&mut state, ctx), "sole release must remove the watch");
    }

    /// A recording double for `WatchContextsRpc`, standing in for
    /// `ActorHandle` so the guard's `Drop` behavior is testable without a
    /// live actor connection.
    #[derive(Clone, Default)]
    struct RecordingActor {
        calls: Arc<Mutex<Vec<(Vec<ContextId>, Vec<ContextId>)>>>,
    }

    impl WatchContextsRpc for RecordingActor {
        fn watch_contexts(
            &self,
            add: Vec<ContextId>,
            remove: Vec<ContextId>,
        ) -> impl std::future::Future<Output = Result<Vec<ContextId>, CallError>> + Send {
            let calls = self.calls.clone();
            async move {
                calls.lock().unwrap().push((add, remove));
                // A real RPC yields before it resolves; so does this, so a
                // test can observe the order calls reach the actor.
                tokio::task::yield_now().await;
                Ok(vec![])
            }
        }
    }

    /// Dropping the guard while it still holds a context releases that
    /// context's reference: a fresh `progress_watch_acquire` afterward
    /// reports "must add" again, proving the shared count really returned
    /// to zero rather than being stranded (the leak `AbortOnDrop` used to
    /// cause, since abort drops the relay's future at its await point and
    /// skips the loop's own release code).
    ///
    /// Falsified with: `Drop for ProgressWatchGuard` reduced to an empty
    /// body (`fn drop(&mut self) {}`) — confirmed failing (the post-drop
    /// acquire returned `false`, i.e. the count was still 1), then
    /// reverted.
    #[tokio::test]
    async fn progress_watch_guard_drop_releases_held_refs() {
        let refs = Arc::new(Mutex::new(ProgressWatchState::default()));
        let ctx = ContextId::new();
        let actor = RecordingActor::default();

        {
            let mut guard = ProgressWatchGuard::new(refs.clone(), actor.clone());
            guard.acquire(ctx).await;
            // Guard drops here via a bare block, with no explicit
            // `release()` call — exactly the `AbortOnDrop` shape in
            // `shell_impl`, where the relay task is aborted rather than
            // run to a clean exit.
        }

        assert!(
            progress_watch_acquire(&mut refs.lock().unwrap(), ctx),
            "acquiring after the guard dropped must report the watch needs adding again \
             — the count did not return to zero"
        );
    }

    /// The actor is FIFO, so a widen that overtakes the narrow it must
    /// follow leaves the new relay without the watch it just asked for.
    /// Relay A drops (spawning its narrowing RPC); relay B immediately
    /// acquires the same context. The actor must see add, remove, add — B's
    /// widen last — not add, add, remove.
    ///
    /// `RecordingActor` records on entry and yields afterward, so an
    /// implementation that does not chain the transitions records B's add
    /// before A's spawned task ever runs.
    ///
    /// Falsified with: `send_watch_change` skipping its `prev.await` —
    /// confirmed failing (`[add, add, remove]`), then reverted.
    #[tokio::test]
    async fn progress_watch_widen_waits_for_the_narrow_it_follows() {
        let refs = Arc::new(Mutex::new(ProgressWatchState::default()));
        let ctx = ContextId::new();
        let actor = RecordingActor::default();

        {
            let mut a = ProgressWatchGuard::new(refs.clone(), actor.clone());
            a.acquire(ctx).await;
        }
        let mut b = ProgressWatchGuard::new(refs.clone(), actor.clone());
        b.acquire(ctx).await;

        let calls = actor.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                (vec![ctx], vec![]),
                (vec![], vec![ctx]),
                (vec![ctx], vec![]),
            ],
            "the second relay's widen must reach the actor after the first relay's narrow"
        );
    }

    #[test]
    fn extract_passive_trace_reads_w3c_fields_and_ignores_malformed_or_empty() {
        let mut obj = serde_json::Map::new();
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        obj.insert(
            "io.kaijutsu.v1.trace".to_string(),
            serde_json::json!({ "traceparent": tp, "tracestate": "congo=t61rcWkgMzE" }),
        );
        let meta = RequestMetaObject::from(obj);
        assert_eq!(
            extract_passive_trace(&meta),
            Some((tp.to_string(), "congo=t61rcWkgMzE".to_string()))
        );

        let empty = RequestMetaObject::from(serde_json::Map::new());
        assert_eq!(extract_passive_trace(&empty), None);

        let mut blank_tp = serde_json::Map::new();
        blank_tp.insert(
            "io.kaijutsu.v1.trace".to_string(),
            serde_json::json!({ "traceparent": "   ", "tracestate": "foo=bar" }),
        );
        assert_eq!(extract_passive_trace(&RequestMetaObject::from(blank_tp)), None);
    }

    #[test]
    fn check_incoming_peer_meta_refuses_self_peering_malformed_and_exhausted_budgets() {
        // 0-hop self-peering refusal (case-insensitive)
        let mut self_obj = serde_json::Map::new();
        self_obj.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("KERNEL-A"));
        let err = check_incoming_peer_meta(&RequestMetaObject::from(self_obj), Some("kernel-a"), true, 1_000)
            .expect_err("self-peering must be refused");
        assert_eq!(err.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(err.reason.contains("0-hop self-peering"), "{err}");

        // Malformed causal metadata fails closed.
        let mut malformed = serde_json::Map::new();
        malformed.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("kernel-a"));
        malformed.insert("io.kaijutsu.v1.causal".into(), serde_json::json!("not-an-object"));
        let err = check_incoming_peer_meta(&RequestMetaObject::from(malformed), Some("kernel-b"), true, 1_000)
            .expect_err("malformed causal metadata must fail closed");
        assert_eq!(err.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(err.reason.contains("malformed"), "{err}");

        // Peer mode without bound target kernel fails closed.
        let mut no_target = serde_json::Map::new();
        no_target.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("kernel-a"));
        let err = check_incoming_peer_meta(&RequestMetaObject::from(no_target), None, true, 1_000)
            .expect_err("peer mode requires bound target kernel id");
        assert_eq!(err.kind, kaijutsu_types::RefusalKind::Denied);

        // Peer mode refuses peer_kernel_id mismatch.
        let mut wrong_peer = serde_json::Map::new();
        wrong_peer.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("kernel-a"));
        wrong_peer.insert(
            "io.kaijutsu.v1.causal".into(),
            serde_json::json!({ "hop_budget": 3, "peer_kernel_id": "kernel-c" }),
        );
        let err = check_incoming_peer_meta(&RequestMetaObject::from(wrong_peer), Some("kernel-b"), true, 1_000)
            .expect_err("mismatched peer_kernel_id must fail closed");
        assert_eq!(err.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(err.reason.contains("peer_kernel_id"), "{err}");

        // Exhausted hop budget refuses loudly.
        let mut zero_hops = serde_json::Map::new();
        zero_hops.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("kernel-a"));
        zero_hops.insert("io.kaijutsu.v1.causal".into(), serde_json::json!({ "hop_budget": 0 }));
        let err = check_incoming_peer_meta(&RequestMetaObject::from(zero_hops), Some("kernel-b"), true, 1_000)
            .expect_err("hop_budget=0 must be refused");
        assert_eq!(err.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(err.reason.contains("hop_budget=0"), "{err}");

        // Expired deadline refuses loudly.
        let mut expired = serde_json::Map::new();
        expired.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("kernel-a"));
        expired.insert(
            "io.kaijutsu.v1.causal".into(),
            serde_json::json!({ "hop_budget": 3, "deadline_epoch_ms": 500 }),
        );
        let err = check_incoming_peer_meta(&RequestMetaObject::from(expired), Some("kernel-b"), true, 1_000)
            .expect_err("expired deadline must be refused");
        assert_eq!(err.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(err.reason.contains("deadline expired"), "{err}");

        // Valid peer hop returns tightened Invocation; inflated hop_budget is clamped to DEFAULT_HOP_BUDGET.
        let mut ok_obj = serde_json::Map::new();
        ok_obj.insert("io.kaijutsu.v1.kernel_id".into(), serde_json::json!("kernel-a"));
        ok_obj.insert(
            "io.kaijutsu.v1.causal".into(),
            serde_json::json!({ "hop_budget": 999, "deadline_epoch_ms": 5_000, "peer_kernel_id": "kernel-b" }),
        );
        let tightened = check_incoming_peer_meta(&RequestMetaObject::from(ok_obj), Some("kernel-b"), true, 1_000)
            .expect("valid peer hop should pass")
            .expect("should return tightened invocation");
        assert_eq!(
            tightened.hop_budget,
            kaijutsu_kernel::invocation::DEFAULT_HOP_BUDGET,
            "incoming claim must never raise hop_budget past local ceiling"
        );
        assert_eq!(tightened.deadline_epoch_ms, Some(5_000));
    }

    #[test]
    fn peer_label_sets_distinct_server_identity() {
        let server = KaijutsuMcp::new().with_peer_label("beta");
        assert_eq!(server.peer_label(), Some("beta"));
        let info = server.get_info();
        assert_eq!(info.server_info.name, "kaijutsu-mcp-peer-beta");
    }
}

/// Extract passive W3C trace context from `_meta["io.kaijutsu.v1.trace"]`.
///
/// Strictly for observability and span correlation — never trusted for
/// authorization, identity, or budget expansion.
pub fn extract_passive_trace(meta: &RequestMetaObject) -> Option<(String, String)> {
    let trace = meta.get("io.kaijutsu.v1.trace")?.as_object()?;
    let traceparent = trace.get("traceparent")?.as_str()?.trim();
    if traceparent.is_empty() {
        return None;
    }
    let tracestate = trace
        .get("tracestate")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    Some((traceparent.to_string(), tracestate))
}

/// Validate incoming peer-kernel `_meta` claims (`io.kaijutsu.v1.kernel_id` and
/// `io.kaijutsu.v1.causal`) against a local ceiling before binding a session or
/// forwarding to the target kernel. Incoming claims may tighten local budgets,
/// never raise them; malformed claims fail closed with `RefusalKind::Denied`.
///
/// Returns the tightened [`Invocation`] to propagate downstream when peer
/// causal metadata was supplied.
pub fn check_incoming_peer_meta(
    meta: &RequestMetaObject,
    target_kernel_id: Option<&str>,
    is_peer_mode: bool,
    now_epoch_ms: u64,
) -> Result<Option<kaijutsu_kernel::invocation::Invocation>, kaijutsu_types::Refusal> {
    let caller_kernel_id = meta
        .get("io.kaijutsu.v1.kernel_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target_kernel_id = target_kernel_id.map(str::trim).filter(|s| !s.is_empty());

    let parsed_claim = match meta.get("io.kaijutsu.v1.causal") {
        Some(causal_val) => {
            let claim = serde_json::from_value::<kaijutsu_kernel::invocation::PeerCausalClaim>(
                causal_val.clone(),
            )
            .map_err(|e| kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::Denied,
                reason: format!("malformed io.kaijutsu.v1.causal metadata: {e}"),
                subject: "io.kaijutsu.v1.causal".into(),
                ask: None,
                remedy: Some("send a valid PeerCausalClaim object".into()),
            })?;
            Some(claim)
        }
        None => None,
    };

    if is_peer_mode && target_kernel_id.is_none() {
        return Err(kaijutsu_types::Refusal {
            kind: kaijutsu_types::RefusalKind::Denied,
            reason: "peer bridge target kernel id is not yet bound; refusing before peer crossing".into(),
            subject: "peer".into(),
            ask: None,
            remedy: Some("verify SSH connectivity to the target kernel and retry".into()),
        });
    }

    if let (Some(target_k), Some(claim)) = (target_kernel_id, parsed_claim.as_ref())
        && let Some(expected_peer) = claim
            .peer_kernel_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && !expected_peer.eq_ignore_ascii_case(target_k)
    {
        return Err(kaijutsu_types::Refusal {
            kind: kaijutsu_types::RefusalKind::Denied,
            reason: format!(
                "peer_kernel_id mismatch: claim targeted '{expected_peer}' but bridge is bound to '{target_k}'"
            ),
            subject: format!("peer:{target_k}"),
            ask: None,
            remedy: Some("route the request through the peer bridge bound to the intended kernel".into()),
        });
    }

    let mut local_inv = kaijutsu_kernel::invocation::Invocation::new(
        PrincipalId::system(),
        None,
        kaijutsu_types::SessionId::new(),
    );
    if let Some(claim) = &parsed_claim {
        local_inv.tighten_from_peer_claim(claim)?;
    }

    if let (Some(caller_k), Some(target_k)) = (caller_kernel_id, target_kernel_id) {
        // Validate self-peering, deadline, token_budget, and hop_budget > 0.
        // ExternalMcpServer already spent the hop for this crossing; do not
        // double-spend here, just verify the tightened state is admissible.
        local_inv.check_peer_crossing(caller_k, target_k, now_epoch_ms, None, None)?;
        if local_inv.origin_kernel_id.is_none() {
            local_inv.origin_kernel_id = Some(caller_k.to_string());
        }
        return Ok(Some(local_inv));
    }

    if parsed_claim.is_some() {
        local_inv.check_peer_crossing("caller", "peer", now_epoch_ms, None, None)?;
        return Ok(Some(local_inv));
    }

    Ok(None)
}
