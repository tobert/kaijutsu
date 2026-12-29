//! `kaijutsu-acp` — Agent Client Protocol (ACP v1) bridge onto a kaijutsu kernel.
//!
//! Translates ACP v1 JSON-RPC 2.0 over stdio into `kaijutsu-client` RPCs (`ActorHandle`).
//! Kaijutsu acts as the *agent* and the ACP client is the connected player's seat;
//! contexts are performed by the character named with `--character` or the connection key.
//! Speaks ACP v1 only (`unstable_protocol_v2` stays off).

pub mod bridge;
pub mod mcp;
pub mod permission;
pub mod rank;
pub mod session;
pub mod sidecar;
pub mod update;

use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate,
    CloseSessionRequest, CloseSessionResponse,
    DeleteSessionRequest, DeleteSessionResponse, Implementation,
    InitializeRequest, InitializeResponse,
    ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse,
    NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse,
    ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities, SessionId,
    SessionCloseCapabilities, SessionDeleteCapabilities, SessionListCapabilities,
    SessionNotification,
    SessionResumeCapabilities, SessionUpdate, UnstructuredCommandInput,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::ContentBlock;
use agent_client_protocol::{Agent, Client, Error, Stdio};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use kaijutsu_client::ContextMcpServerDecl;
use kaijutsu_types::ContextId;
use parking_lot::Mutex;
use std::collections::HashMap;

use bridge::KernelBridge;
use session::{Session, SessionRegistry, TurnOutcome, run_pump, run_turn, settle_command_delivery};
use update::UpdateMapper;

/// Shared state behind every ACP handler.
pub struct AcpBridge {
    pub kernel: KernelBridge,
    pub sessions: SessionRegistry,
    client_info: Mutex<Option<Implementation>>,
    /// Most recent `cwd` reported by the ACP client at session creation, used as a
    /// `session/list` fallback for contexts with no durable cwd.
    last_client_cwd: Mutex<Option<PathBuf>>,
    /// The MCP servers each live session declared, by context. A prompt
    /// redeclares them, which is a no-op while they run and restarts them
    /// after a reconnect: the kernel stops a connection's servers when that
    /// connection closes.
    mcp_declared: Mutex<HashMap<ContextId, Vec<ContextMcpServerDecl>>>,
}

impl AcpBridge {
    pub fn new(kernel: KernelBridge) -> Self {
        Self {
            kernel,
            sessions: SessionRegistry::default(),
            client_info: Mutex::new(None),
            last_client_cwd: Mutex::new(None),
            mcp_declared: Mutex::new(HashMap::new()),
        }
    }

    pub fn client_info(&self) -> Option<Implementation> {
        self.client_info.lock().clone()
    }

    /// Record the client's self-reported cwd on `new`/`load`/`resume`.
    fn note_client_cwd(&self, cwd: &std::path::Path) {
        *self.last_client_cwd.lock() = Some(cwd.to_path_buf());
    }

    /// The last cwd this ACP client reported at session creation, if any.
    /// Second-choice fallback for `session/list` — see `handle_list_sessions`.
    fn last_client_cwd(&self) -> Option<PathBuf> {
        self.last_client_cwd.lock().clone()
    }
}

/// Capabilities advertised to ACP clients (text-only prompts, stdio MCP, session load/list/delete/resume/close).
fn agent_capabilities() -> AgentCapabilities {
    AgentCapabilities::new()
        .load_session(true)
        .prompt_capabilities(
            PromptCapabilities::new()
                .image(false)
                .audio(false)
                .embedded_context(false),
        )
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .delete(SessionDeleteCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new()),
        )
}

/// Flatten an ACP prompt into the text kaijutsu's input doc accepts.
///
/// Non-text blocks are named rather than dropped in silence — a resource link
/// the model cannot see should at least be visible in the transcript as
/// something that was sent and not understood.
pub fn prompt_text(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        let piece = match block {
            ContentBlock::Text(t) => t.text.clone(),
            ContentBlock::ResourceLink(l) => format!("[resource_link {} {}]", l.name, l.uri),
            ContentBlock::Image(_) => "[image omitted: this bridge forwards text only]".to_string(),
            ContentBlock::Audio(_) => "[audio omitted: this bridge forwards text only]".to_string(),
            ContentBlock::Resource(_) => {
                "[embedded resource omitted: this bridge forwards text only]".to_string()
            }
            _ => "[unsupported content block]".to_string(),
        };
        if !out.is_empty() && !piece.is_empty() {
            out.push('\n');
        }
        out.push_str(&piece);
    }
    out
}

/// Build and run the ACP agent over stdio until the client disconnects.
///
/// Must be called from inside a `tokio::task::LocalSet` — the Cap'n Proto
/// actor spawned by [`KernelBridge::connect`] is `!Send` internally.
pub async fn serve_stdio(bridge: Arc<AcpBridge>) -> Result<(), Error> {
    let init = Arc::clone(&bridge);
    let new = Arc::clone(&bridge);
    let load = Arc::clone(&bridge);
    let resume = Arc::clone(&bridge);
    let list = Arc::clone(&bridge);
    let delete = Arc::clone(&bridge);
    let close = Arc::clone(&bridge);
    let prompt = Arc::clone(&bridge);
    let cancel = Arc::clone(&bridge);
    let permission = Arc::clone(&bridge);

    Agent
        .v1()
        .name("kaijutsu-acp")
        .with_spawned(move |cx| async move {
            permission::start_permission_pump(&permission, cx).await;
            Ok(())
        })
        .on_receive_request(
            async move |req: InitializeRequest, responder, cx| {
                handle_initialize(&init, req, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, cx| {
                handle_new_session(Arc::clone(&new), req, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: LoadSessionRequest, responder, cx| {
                handle_load_session(Arc::clone(&load), req, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: ResumeSessionRequest, responder, cx| {
                handle_resume_session(Arc::clone(&resume), req, responder, cx).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: ListSessionsRequest, responder, _cx| {
                handle_list_sessions(Arc::clone(&list), req, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: DeleteSessionRequest, responder, _cx| {
                handle_delete_session(Arc::clone(&delete), req, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: CloseSessionRequest, responder, _cx| {
                handle_close_session(Arc::clone(&close), req, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, cx| {
                handle_prompt(Arc::clone(&prompt), req, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notif: agent_client_protocol::v1::schema::CancelNotification, _cx| {
                handle_cancel(Arc::clone(&cancel), notif).await
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}

/// Negotiate down to at most ACP v1.
pub fn negotiate_version(client_asked: ProtocolVersion) -> ProtocolVersion {
    if client_asked.as_u16() >= ProtocolVersion::V1.as_u16() {
        ProtocolVersion::V1
    } else {
        client_asked
    }
}

fn handle_initialize(
    bridge: &Arc<AcpBridge>,
    req: InitializeRequest,
    responder: Responder<InitializeResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
    let negotiated = negotiate_version(req.protocol_version);
    let client_info = req.client_info.clone();
    *bridge.client_info.lock() = client_info.clone();
    if let Some(info) = &client_info {
        let kernel = bridge.kernel.clone();
        let info = info.clone();
        cx.spawn(async move {
            match kernel.attach_client_peer(&info.name).await {
                Ok(nick) => tracing::info!(%nick, version = %info.version, "ACP client attached as peer"),
                Err(e) => tracing::warn!(client = %info.name, "ACP client peer attach failed (non-fatal): {e}"),
            }
            Ok(())
        })?;
    }
    tracing::info!(
        client_asked = req.protocol_version.as_u16(),
        negotiated = negotiated.as_u16(),
        client = client_info.as_ref().map(|info| info.name.as_str()),
        "initialize"
    );
    responder.respond(
        InitializeResponse::new(negotiated)
            .agent_capabilities(agent_capabilities())
            .agent_info(Implementation::new(
                "kaijutsu-acp",
                env!("CARGO_PKG_VERSION"),
            )),
    )
}

async fn handle_new_session(
    bridge: Arc<AcpBridge>,
    req: NewSessionRequest,
    responder: Responder<NewSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
    let mcp_servers = match mcp::declarations(&req.mcp_servers) {
        Ok(d) => d,
        Err(reason) => return responder.respond_with_error(invalid_mcp(reason)),
    };
    if let Err(e) = validate_acp_cwd(&req.cwd) {
        return responder.respond_with_error(invalid_cwd(&req.cwd, e));
    }
    bridge.note_client_cwd(&req.cwd);
    // The ACP session id is ours to mint; the kernel keys the context by it.
    let session_id = SessionId::new(uuid::Uuid::new_v4().to_string());
    let opened = match bridge.kernel.attach_session(session_id.0.as_ref(), &req.cwd).await {
        Ok(o) => o,
        Err(e) => return responder.respond_with_error(attach_error(&req.cwd, e)),
    };
    if let Err(e) = declare_mcp_servers(&bridge, opened.context_id, mcp_servers).await {
        if let Err(cleanup) = bridge.kernel.archive_context(opened.context_id).await {
            tracing::warn!(
                context = %opened.context_id.short(),
                error = %cleanup,
                "failed to archive fresh context after its MCP servers were refused"
            );
        }
        return responder.respond_with_error(e);
    }
    match start_session(&bridge, &session_id, opened.context_id, opened.label, &cx, false).await {
        Ok(()) => {
            warn_root_cwd(&cx, &session_id, &req.cwd);
            responder.respond(NewSessionResponse::new(session_id))
        }
        Err(e) => responder.respond_with_error(e),
    }
}

/// The ACP error for a failed attach: `invalid_cwd` when the kernel refused
/// the directory, `invalid_params` naming the option when a person has no
/// character to perform the session, else `internal_error`.
fn attach_error(cwd: &std::path::Path, e: anyhow::Error) -> Error {
    if e.downcast_ref::<bridge::CwdRefused>().is_some() {
        return invalid_cwd(cwd, e);
    }
    if let Some(refused) = e.downcast_ref::<bridge::KjRefused>()
        && refused.0.contains("--character")
    {
        return Error::invalid_params().data(serde_json::json!({
            "reason": format!("{e}; or load or resume an existing session instead"),
        }));
    }
    internal(e)
}

/// Re-attach a session the kernel already bound (`session/load`,
/// `session/resume`). A session id the kernel never bound is not found; a
/// dead context under a bound one is replaced by the kernel, never revived.
/// Returns the context, its label, and whether the kernel made a fresh one.
async fn reattach(
    bridge: &AcpBridge,
    session_id: &SessionId,
    cwd: &std::path::Path,
) -> Result<bridge::AttachedSession, Error> {
    let bound = bridge.kernel.bound_sessions().await.map_err(internal)?;
    if !bound.iter().any(|b| b.session_id == session_id.0.as_ref()) {
        return Err(agent_client_protocol::v1::schema::Error::resource_not_found(Some(format!(
            "no such session: {session_id} — the kernel never bound it"
        )))
        .into());
    }
    let attached = bridge.kernel.attach_session(session_id.0.as_ref(), cwd).await.map_err(|e| attach_error(cwd, e))?;
    if !attached.created
        && let Err(e) = bridge.kernel.set_context_cwd(attached.context_id, cwd).await
    {
        return Err(invalid_cwd(cwd, e));
    }
    Ok(attached)
}

async fn handle_load_session(
    bridge: Arc<AcpBridge>,
    req: LoadSessionRequest,
    responder: Responder<LoadSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
    let mcp_servers = match mcp::declarations(&req.mcp_servers) {
        Ok(d) => d,
        Err(reason) => return responder.respond_with_error(invalid_mcp(reason)),
    };
    let attached = match reattach(&bridge, &req.session_id, &req.cwd).await {
        Ok(a) => a,
        Err(e) => return responder.respond_with_error(e),
    };
    let context_id = attached.context_id;
    bridge.note_client_cwd(&req.cwd);
    if let Err(e) = declare_mcp_servers(&bridge, context_id, mcp_servers).await {
        return responder.respond_with_error(e);
    }
    // Replay the transcript: `session/load` exists so a client can render the
    // conversation it is rejoining.
    match start_session(&bridge, &req.session_id, context_id, attached.label, &cx, true).await {
        Ok(()) => {
            warn_root_cwd(&cx, &req.session_id, &req.cwd);
            responder.respond(LoadSessionResponse::new())
        }
        Err(e) => responder.respond_with_error(e),
    }
}

async fn handle_resume_session(
    bridge: Arc<AcpBridge>,
    req: ResumeSessionRequest,
    responder: Responder<ResumeSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
    let mcp_servers = match mcp::declarations(&req.mcp_servers) {
        Ok(d) => d,
        Err(reason) => return responder.respond_with_error(invalid_mcp(reason)),
    };
    let attached = match reattach(&bridge, &req.session_id, &req.cwd).await {
        Ok(a) => a,
        Err(e) => return responder.respond_with_error(e),
    };
    let context_id = attached.context_id;
    bridge.note_client_cwd(&req.cwd);
    if let Err(e) = declare_mcp_servers(&bridge, context_id, mcp_servers).await {
        return responder.respond_with_error(e);
    }
    match start_session(&bridge, &req.session_id, context_id, attached.label, &cx, false).await {
        Ok(()) => {
            warn_root_cwd(&cx, &req.session_id, &req.cwd);
            responder.respond(ResumeSessionResponse::new())
        }
        Err(e) => responder.respond_with_error(e),
    }
}

/// Hand a session's MCP servers to the kernel and remember them for
/// [`redeclare_mcp_servers`]. An empty list withdraws them. A refusal names
/// the server: `invalid_params` when the declaration must change,
/// `internal_error` when a server failed to start.
async fn declare_mcp_servers(
    bridge: &AcpBridge,
    context_id: ContextId,
    servers: Vec<ContextMcpServerDecl>,
) -> Result<(), Error> {
    let known = bridge.mcp_declared.lock().contains_key(&context_id);
    if servers.is_empty() && !known {
        return Ok(());
    }
    match bridge.kernel.declare_mcp_servers(context_id, servers.clone()).await {
        Ok(Ok(instances)) => {
            if servers.is_empty() {
                bridge.mcp_declared.lock().remove(&context_id);
            } else {
                tracing::info!(context = %context_id.short(), ?instances, "session MCP servers running");
                bridge.mcp_declared.lock().insert(context_id, servers);
            }
            Ok(())
        }
        Ok(Err(refusal)) if refusal.invalid => Err(invalid_mcp(refusal.message)),
        // The kernel's words are the error's message too: an editor may show
        // nothing else, and a refusal names what the connection lacks.
        Ok(Err(refusal)) => {
            let mut error = Error::internal_error().data(serde_json::json!({ "reason": refusal.message }));
            error.message = refusal.message;
            Err(error)
        }
        Err(e) => {
            let reason = format!("{e:#}");
            let mut error = Error::internal_error().data(serde_json::json!({ "reason": reason }));
            error.message = reason;
            Err(error)
        }
    }
}

/// Withdraw a session's servers as it closes. The kernel takes a withdrawal
/// from the same callers as a declaration, so one that may no longer declare
/// (its context archived, or `exec` revoked) is refused. The session still
/// closes, and the kernel stops the servers when this connection ends.
async fn withdraw_mcp_servers(bridge: &AcpBridge, context_id: ContextId) {
    if let Err(e) = declare_mcp_servers(bridge, context_id, Vec::new()).await {
        tracing::warn!(context = %context_id.short(), error = %e.message, "could not withdraw the session's MCP servers");
        bridge.mcp_declared.lock().remove(&context_id);
    }
}

/// Declare a session's MCP servers again before a prompt. While they run
/// this changes nothing; after a reconnect it restarts them.
async fn redeclare_mcp_servers(bridge: &AcpBridge, context_id: ContextId) -> Result<(), Error> {
    let Some(servers) = bridge.mcp_declared.lock().get(&context_id).cloned() else {
        return Ok(());
    };
    declare_mcp_servers(bridge, context_id, servers).await
}

fn invalid_mcp(reason: String) -> Error {
    Error::invalid_params().data(serde_json::json!({ "reason": reason }))
}

fn invalid_cwd(cwd: &std::path::Path, error: anyhow::Error) -> Error {
    Error::invalid_params().data(serde_json::json!({
        "reason": error.to_string(),
        "cwd": cwd,
    }))
}

fn validate_acp_cwd(cwd: &std::path::Path) -> anyhow::Result<()> {
    if !cwd.is_absolute() {
        anyhow::bail!("ACP cwd must be absolute: {}", cwd.display());
    }
    Ok(())
}

/// Warn the client when its session's cwd is `/` (usually unintentional).
fn warn_root_cwd(cx: &ConnectionTo<Client>, session_id: &SessionId, cwd: &std::path::Path) {
    if !kaijutsu_types::shell_envelope::is_root_cwd(cwd) {
        return;
    }
    let message = "warning: this session's cwd is /, which is almost always a mistake; \
                   start the client in your work tree, or `cd DIR` in the shell";
    tracing::warn!(session = %session_id, "{message}");
    if let Err(e) = cx.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AgentMessageChunk(crate::update::text_chunk(message)),
    )) {
        tracing::warn!(session = %session_id, error = %e, "could not send the root cwd warning");
    }
}

/// Bind a session and start its pump. Idempotent: loading an already-bound
/// session is a no-op rather than a second pump on the same context.
async fn start_session(
    bridge: &Arc<AcpBridge>,
    session_id: &SessionId,
    context_id: kaijutsu_types::ContextId,
    label: String,
    cx: &ConnectionTo<Client>,
    replay_history: bool,
) -> Result<(), Error> {
    if let Some(session) = bridge.sessions.get(session_id) {
        tracing::info!(session = %session_id, "session already bound; keeping its pump");
        refresh_command_catalog(bridge, session_id, &session, cx, true).await?;
        return Ok(());
    }
    let commands = bridge.kernel.kj_command_catalog(context_id).await.map_err(internal)?;
    let (mirror, feed_rx) = bridge
        .kernel
        .hydrate_context(context_id)
        .await
        .map_err(internal)?;

    let session = Session::new(
        context_id,
        label,
        UpdateMapper::new(session_id.clone()).with_kernel_id(bridge.kernel.kernel_id()),
        commands,
    );
    let Some(session) = bridge.sessions.bind(session_id.clone(), session) else {
        // Lost a race with a concurrent bind; the winner's pump is running.
        return Ok(());
    };

    send_command_catalog(session_id, &session.commands(), cx)?;

    let kernel = bridge.kernel.clone();
    let pump_cx = cx.clone();
    let pump_id = session_id.clone();
    cx.spawn(async move {
        run_pump(kernel, session, pump_id, pump_cx, mirror, feed_rx, replay_history).await
    })?;
    Ok(())
}

fn available_commands(commands: &[kaijutsu_client::rpc::KjCommandInfo]) -> Vec<AvailableCommand> {
    commands
        .iter()
        .map(|command| {
            let available = AvailableCommand::new(&command.name, &command.description);
            if command.input_hint.is_empty() {
                available
            } else {
                available.input(AvailableCommandInput::Unstructured(
                    UnstructuredCommandInput::new(&command.input_hint),
                ))
            }
        })
        .collect()
}

fn send_command_catalog(
    session_id: &SessionId,
    commands: &[kaijutsu_client::rpc::KjCommandInfo],
    cx: &ConnectionTo<Client>,
) -> Result<(), Error> {
    cx.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
            available_commands(commands),
        )),
    ))
}

/// Refresh only at a request boundary, never while a prompt is executing.
/// This keeps the advertised names in step with loadout changes without
/// allowing a catalog mutation to reinterpret an in-flight prompt.
async fn refresh_command_catalog(
    bridge: &AcpBridge,
    session_id: &SessionId,
    session: &Arc<Session>,
    cx: &ConnectionTo<Client>,
    force_send: bool,
) -> Result<(), Error> {
    let commands = bridge
        .kernel
        .kj_command_catalog(session.context_id)
        .await
        .map_err(internal)?;
    let changed = session.replace_commands(commands);
    if changed || force_send {
        send_command_catalog(session_id, &session.commands(), cx)?;
    }
    Ok(())
}

/// `session/list` in a single kernel round trip.
/// Fallback cwd order: `req.cwd`, then `AcpBridge::last_client_cwd`, then `.`
/// (avoiding `std::env::current_dir()`, which reflects the bridge process, not the client).
async fn handle_list_sessions(
    bridge: Arc<AcpBridge>,
    req: ListSessionsRequest,
    responder: Responder<ListSessionsResponse>,
) -> Result<(), Error> {
    let fallback_cwd = req
        .cwd
        .clone()
        .or_else(|| bridge.last_client_cwd())
        .unwrap_or_else(|| PathBuf::from("."));
    let listed = async {
        let bound = bridge.kernel.bound_sessions().await?;
        let contexts = bridge.kernel.list_contexts().await?;
        Ok::<_, anyhow::Error>((bound, contexts))
    };
    match listed.await {
        Ok((bound, contexts)) => {
            let ids = bound.into_iter().map(|b| (b.context_id, SessionId::new(b.session_id))).collect();
            let sessions = rank::ranked_sessions(&contexts, &ids, &fallback_cwd);
            responder.respond(ListSessionsResponse::new(sessions))
        }
        Err(e) => responder.respond_with_error(internal(e)),
    }
}

/// Archive the durable kj context, then tear down only this process's live
/// ACP binding. Kernel archive is idempotent, so a client may safely retry a
/// successful delete after losing its response.
async fn handle_delete_session(
    bridge: Arc<AcpBridge>,
    req: DeleteSessionRequest,
    responder: Responder<DeleteSessionResponse>,
) -> Result<(), Error> {
    let bound = match bridge.kernel.bound_sessions().await {
        Ok(bound) => bound,
        Err(e) => return responder.respond_with_error(internal(e)),
    };
    let Some(binding) = bound.iter().find(|b| b.session_id == req.session_id.0.as_ref()) else {
        return responder.respond_with_error(
            agent_client_protocol::v1::schema::Error::resource_not_found(Some(format!(
                "no such session: {} — the kernel never bound it",
                req.session_id
            )))
            .into(),
        );
    };
    let context_id = binding.context_id;
    if !binding.live {
        // An archive runs from the archived context itself for a bound
        // session, so a retry has nothing left to do.
        bridge.sessions.unbind(&req.session_id);
        return responder.respond(DeleteSessionResponse::new());
    }
    withdraw_mcp_servers(&bridge, context_id).await;
    match bridge.kernel.archive_context(context_id).await {
        Ok(()) => {
            bridge.sessions.unbind(&req.session_id);
            responder.respond(DeleteSessionResponse::new())
        }
        Err(e) => responder.respond_with_error(agent_client_protocol::v1::schema::Error::resource_not_found(Some(e.to_string())).into()),
    }
}

/// `session/close` — stop the session's turn, withdraw its MCP servers, and
/// stop its event pump. The context stays live in the kernel; a later
/// `session/load` or `session/resume` attaches it again.
async fn handle_close_session(
    bridge: Arc<AcpBridge>,
    req: CloseSessionRequest,
    responder: Responder<CloseSessionResponse>,
) -> Result<(), Error> {
    let Some(session) = bridge.sessions.get(&req.session_id) else {
        return responder.respond_with_error(
            agent_client_protocol::v1::schema::Error::resource_not_found(Some(format!(
                "no such session: {} — it is not open on this connection",
                req.session_id
            )))
            .into(),
        );
    };
    if let Err(e) = bridge.kernel.interrupt(session.context_id, false).await {
        return responder.respond_with_error(internal(e));
    }
    withdraw_mcp_servers(&bridge, session.context_id).await;
    bridge.sessions.unbind(&req.session_id);
    responder.respond(CloseSessionResponse::new())
}

/// `session/prompt` — spawned, never run in the dispatch loop.
///
/// A turn can run for minutes. Holding the dispatch loop for that long would
/// make `session/cancel` unreachable, which is precisely the notification a
/// user sends when a turn is running long.
fn handle_prompt(
    bridge: Arc<AcpBridge>,
    req: PromptRequest,
    responder: Responder<PromptResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
    let prompt_cx = cx.clone();
    cx.spawn(async move {
        let Some(session) = bridge.sessions.get(&req.session_id) else {
            return responder.respond_with_error(
                agent_client_protocol::v1::schema::Error::resource_not_found(Some(format!(
                    "no such session: {} — call session/new or session/load first",
                    req.session_id
                )))
                .into(),
            );
        };
        if let Err(e) = refresh_command_catalog(
            &bridge,
            &req.session_id,
            &session,
            &prompt_cx,
            false,
        )
        .await
        {
            return responder.respond_with_error(e);
        }
        if let Err(e) = redeclare_mcp_servers(&bridge, session.context_id).await {
            return responder.respond_with_error(e);
        }

        match classify_command(&req.prompt, &session.commands()) {
            Ok(Some(command)) => {
                let result = match bridge
                    .kernel
                    .execute_kj(session.context_id, command.argv)
                    .await
                {
                    Ok(result) => result,
                    Err(e) => return responder.respond_with_error(internal(e)),
                };
                settle_command_delivery(
                    &bridge.kernel,
                    &session,
                    result.command_block_id,
                )
                .await;
                if let Some(latch) = result.latch {
                    return responder.respond_with_error(
                        Error::internal_error().data(serde_json::json!({
                            "reason": format!(
                                "kj command requires explicit confirmation: {}",
                                latch.message
                            ),
                            "latch": {
                                "command": latch.command,
                                "target": latch.target,
                            },
                            "confirmation": "not performed; submit an explicit follow-up command",
                        })),
                    );
                }
                if result.exit_code != 0 {
                    return responder.respond_with_error(
                        Error::internal_error().data(serde_json::json!({
                            "reason": "kj command failed",
                            "exitCode": result.exit_code,
                            "stdout": result.stdout,
                            "stderr": result.stderr,
                        })),
                    );
                }
                return responder.respond(PromptResponse::new(
                    agent_client_protocol::v1::schema::StopReason::EndTurn,
                ));
            }
            Ok(None) => {}
            Err(reason) => {
                return responder.respond_with_error(
                    Error::invalid_params().data(serde_json::json!({ "reason": reason })),
                );
            }
        }
        let text = prompt_text(&req.prompt);
        match run_turn(&bridge.kernel, &session, &req.session_id, &prompt_cx, &text).await {
            Ok(TurnOutcome::Stopped(stop)) => responder.respond(PromptResponse::new(stop)),
            // A broken turn is an error, not a turn that ended quietly. ACP's
            // StopReason has no "failed", and reporting `end_turn` for a
            // crashed turn would be a silent fallback.
            Ok(TurnOutcome::Failed(err)) => responder.respond_with_error(
                Error::internal_error().data(serde_json::json!({ "turnFailed": err })),
            ),
            Err(e) => responder.respond_with_error(internal(e)),
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
struct CommandPrompt {
    argv: Vec<String>,
}

/// Recognize only the exact shape ACP clients use for an invoked advertised
/// command. Everything else remains ordinary model chat, including unknown
/// slash text and prompts carrying a second content block.
fn classify_command(
    prompt: &[ContentBlock],
    commands: &[kaijutsu_client::rpc::KjCommandInfo],
) -> Result<Option<CommandPrompt>, String> {
    let [ContentBlock::Text(text)] = prompt else {
        return Ok(None);
    };
    let Some(body) = text.text.strip_prefix('/') else {
        return Ok(None);
    };
    let (name, input) = match body.find(' ') {
        Some(boundary) => (&body[..boundary], Some(&body[boundary + 1..])),
        None => (body, None),
    };
    let Some(command) = commands.iter().find(|command| command.name == name) else {
        return Ok(None);
    };

    let mut argv = command.argv_prefix.clone();
    let input = input.unwrap_or("");
    if command.input_hint.is_empty() {
        if !input.trim().is_empty() {
            return Err(format!("/{name} does not accept input"));
        }
    } else if !input.trim().is_empty() {
        let parsed = shell_words::split(input)
            .map_err(|e| format!("invalid input for /{name}: {e}"))?;
        argv.extend(parsed);
    }
    Ok(Some(CommandPrompt { argv }))
}

/// `session/cancel` — soft interrupt.
///
/// Soft is the right default: the in-flight model call finishes, so the
/// transcript keeps a complete phrase instead of a truncated fragment, and
/// only the agentic loop stops. The in-flight `session/prompt` then observes
/// `TurnCompleted { CancelledSoft }` and answers `stopReason: cancelled` —
/// which is what ACP requires of a cancelled prompt.
async fn handle_cancel(
    bridge: Arc<AcpBridge>,
    notif: agent_client_protocol::v1::schema::CancelNotification,
) -> Result<(), Error> {
    let Some(session) = bridge.sessions.get(&notif.session_id) else {
        tracing::warn!(session = %notif.session_id, "cancel for an unknown session");
        return Ok(());
    };
    match bridge.kernel.interrupt(session.context_id, false).await {
        Ok(true) => tracing::info!(session = %notif.session_id, "soft interrupt sent"),
        Ok(false) => tracing::info!(session = %notif.session_id, "nothing running to cancel"),
        Err(e) => tracing::error!(session = %notif.session_id, error = %e, "interrupt failed"),
    }
    Ok(())
}

fn internal(e: impl std::fmt::Display) -> Error {
    Error::internal_error().data(serde_json::json!({ "reason": e.to_string() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{ResourceLink, TextContent};

    fn command(
        name: &str,
        hint: &str,
        prefix: &[&str],
    ) -> kaijutsu_client::rpc::KjCommandInfo {
        kaijutsu_client::rpc::KjCommandInfo {
            name: name.into(),
            description: format!("Run {name}"),
            input_hint: hint.into(),
            argv_prefix: prefix.iter().map(|part| (*part).to_string()).collect(),
        }
    }

    #[test]
    fn text_blocks_join_with_newlines() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("first")),
            ContentBlock::Text(TextContent::new("second")),
        ];
        assert_eq!(prompt_text(&blocks), "first\nsecond");
    }

    #[test]
    fn a_single_text_block_passes_through_untouched() {
        let blocks = vec![ContentBlock::Text(TextContent::new("hello 日本語"))];
        assert_eq!(prompt_text(&blocks), "hello 日本語");
    }

    #[test]
    fn unsupported_content_is_named_not_silently_dropped() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("look at")),
            ContentBlock::ResourceLink(ResourceLink::new("notes.md", "file:///notes.md")),
        ];
        let out = prompt_text(&blocks);
        assert!(out.contains("look at"));
        assert!(
            out.contains("resource_link") && out.contains("file:///notes.md"),
            "a dropped block must leave a trace in the transcript: {out}"
        );
    }

    #[test]
    fn an_empty_prompt_is_empty_not_a_stray_newline() {
        assert_eq!(prompt_text(&[]), "");
    }

    #[test]
    fn catalog_projects_names_descriptions_and_only_real_input_hints() {
        let commands = available_commands(&[
            command("models", "", &["models"]),
            command("context-info", "[context]", &["context", "info"]),
        ]);
        assert_eq!(commands[0].name, "models");
        assert_eq!(commands[0].description, "Run models");
        assert!(commands[0].input.is_none());
        assert!(matches!(
            &commands[1].input,
            Some(AvailableCommandInput::Unstructured(input))
                if input.hint == "[context]"
        ));
    }

    #[test]
    fn advertised_slash_command_builds_structured_argv() {
        let commands = [command(
            "context-info",
            "[context]",
            &["context", "info"],
        )];
        let prompt = [ContentBlock::Text(TextContent::new(
            "/context-info 'label with spaces'",
        ))];
        assert_eq!(
            classify_command(&prompt, &commands).unwrap(),
            Some(CommandPrompt {
                argv: vec!["context".into(), "info".into(), "label with spaces".into()],
            })
        );
    }

    #[test]
    fn command_splits_only_at_first_ascii_space() {
        let commands = [command("model", "[--context <context>]", &["model"])];
        let prompt = [ContentBlock::Text(TextContent::new(
            "/model --context 'alpha beta'",
        ))];
        assert_eq!(
            classify_command(&prompt, &commands).unwrap().unwrap().argv,
            ["model", "--context", "alpha beta"]
        );

        let tab = [ContentBlock::Text(TextContent::new("/model\t--context alpha"))];
        assert_eq!(classify_command(&tab, &commands).unwrap(), None);
    }

    #[test]
    fn unknown_slash_and_multiblock_prompts_remain_chat() {
        let commands = [command("models", "", &["models"])];
        let unknown = [ContentBlock::Text(TextContent::new("/not-a-command hello"))];
        assert_eq!(classify_command(&unknown, &commands).unwrap(), None);

        let multi = [
            ContentBlock::Text(TextContent::new("/models")),
            ContentBlock::ResourceLink(ResourceLink::new("notes", "file:///notes")),
        ];
        assert_eq!(classify_command(&multi, &commands).unwrap(), None);
    }

    #[test]
    fn no_input_commands_reject_arguments_and_bad_quotes_are_clear() {
        let no_input = [command("models", "", &["models"])];
        let extra = [ContentBlock::Text(TextContent::new("/models surprise"))];
        assert!(
            classify_command(&extra, &no_input)
                .unwrap_err()
                .contains("does not accept input")
        );

        let with_input = [command("context-info", "[context]", &["context", "info"])];
        let unclosed = [ContentBlock::Text(TextContent::new("/context-info 'oops"))];
        assert!(
            classify_command(&unclosed, &with_input)
                .unwrap_err()
                .contains("invalid input")
        );
    }

    #[test]
    fn we_negotiate_down_to_v1_never_up() {
        assert_eq!(negotiate_version(ProtocolVersion::V1), ProtocolVersion::V1);
        // A client speaking a later protocol still gets v1 — that is all we
        // implement, and saying otherwise would be a lie the client acts on.
        assert_eq!(
            negotiate_version(ProtocolVersion::LATEST),
            ProtocolVersion::V1
        );
        assert_eq!(negotiate_version(ProtocolVersion::V0), ProtocolVersion::V0);
    }

    #[test]
    fn we_advertise_only_what_we_actually_forward() {
        let caps = agent_capabilities();
        assert!(caps.load_session, "session/load is implemented");
        assert!(
            caps.session_capabilities.list.is_some(),
            "session/list serves the rank"
        );
        assert!(
            caps.session_capabilities.resume.is_some(),
            "session/resume attaches without replay"
        );
        assert!(
            caps.session_capabilities.delete.is_some(),
            "session/delete archives contexts"
        );
        // Advertising image/audio we would drop is worse than declining them.
        assert!(!caps.prompt_capabilities.image);
        assert!(!caps.prompt_capabilities.audio);
        assert!(!caps.prompt_capabilities.embedded_context);
    }

    #[test]
    fn relative_new_session_cwd_is_rejected_before_kernel_work() {
        let err = validate_acp_cwd(std::path::Path::new("relative/project"))
            .expect_err("ACP requires absolute cwd");
        assert!(err.to_string().contains("must be absolute"));
        validate_acp_cwd(std::path::Path::new("/absolute/project")).unwrap();
    }
}
