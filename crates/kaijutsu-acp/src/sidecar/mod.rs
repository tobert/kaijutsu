//! 1:1 managed ACP sidecar (`kaijutsu-acp sidecar`).
//!
//! Launches a stock ACP v1 coding agent (`agy acp`, `claude-agent-acp`, or a
//! custom command) as a child process, attaches to one Kaijutsu context as
//! `driver/<context_id>`, forwards `kaijutsu-mcp` pinned to that context,
//! bridges turns/interrupts/effort via `kj session`, mirrors output blocks
//! under `PrincipalId::for_agent_session(&session_id)`, and routes tool
//! permission escalations into Kaijutsu's approval ledger.

pub mod backend;
pub mod config;
pub mod mirror;
pub mod permission;
pub mod prompt_builder;
pub mod usage;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, EnvVariable, Implementation, InitializeRequest,
    McpServer, McpServerStdio, NewSessionRequest, PromptRequest, RequestPermissionRequest,
    SessionNotification, SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::{Agent, ByteStreams, Client};
use anyhow::{Context, Result, bail};
use clap::Args;
use kaijutsu_client::{
    ActorHandle, ConnectionStatus, HostKeyArgs, KeyArgs, PeerConfig, ServerEvent, SessionAttach,
    SshConfig, choose_parent,
};
use kaijutsu_types::{BlockId, BlockQuery, ContextId, PrincipalId};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

use crate::bridge::KernelBridge;
use backend::{BackendKind, resolve_session_id, seat_orientation_card};
use config::{EffortLevel, ModeChoice, SessionConfigState};
use mirror::TurnMirror;
use prompt_builder::PromptBuilder;
use usage::TurnUsage;

/// Cap for retained child stderr diagnostics.
const STDERR_CAP_BYTES: usize = 64 * 1024;
const AGY_DEFAULT_MODEL: &str = "gemini-4-neon";

/// CLI arguments for `kaijutsu-acp sidecar`.
#[derive(Args, Debug, Clone)]
pub struct SidecarArgs {
    /// Connect to kaijutsu-server via SSH (agent auth unless `--key-file` or `--key-fingerprint` is given).
    #[arg(short, long)]
    pub connect: bool,

    /// SSH host.
    #[arg(long, default_value = "localhost")]
    pub host: String,

    /// SSH port.
    #[arg(long, default_value_t = 2222)]
    pub port: u16,

    /// SSH username (defaults to the local user).
    #[arg(long)]
    pub user: Option<String>,

    #[command(flatten)]
    pub host_key: HostKeyArgs,

    #[command(flatten)]
    pub key: KeyArgs,

    /// Character that performs the sidecar context (required for root/human keys).
    #[arg(long)]
    pub character: Option<String>,

    /// Parent context, by label or id, under which a new session context is created.
    #[arg(long)]
    pub parent: Option<String>,

    /// Seconds to wait for the kernel SSH connection before giving up.
    #[arg(long, default_value_t = 30)]
    pub connect_timeout: u64,

    /// ACP agent backend preset (`agy`, `claude`, or `custom`).
    #[arg(long, value_enum, default_value_t = BackendKind::Agy)]
    pub backend: BackendKind,

    /// Optional Kaijutsu context label (`kj session attach --label`).
    #[arg(long)]
    pub label: Option<String>,

    /// Explicit Kaijutsu session ID (default: `{host}:{label}` when `--label` is set, else UUID v4).
    #[arg(long)]
    pub session: Option<String>,

    /// Working directory for the child ACP agent (default: current directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Extra directory to add to the ACP agent workspace and sandbox (repeatable).
    #[arg(long = "add-dir")]
    pub add_dirs: Vec<PathBuf>,

    /// ACP model ID. AGY defaults to `gemini-4-neon` and requires the agent to confirm the selection.
    /// Other backends use their agent default unless a model is requested and a selector is advertised.
    #[arg(long)]
    pub model: Option<String>,

    /// Optional base reasoning effort (`low`, `medium`, `high`, or `max`).
    #[arg(long, value_enum)]
    pub effort: Option<EffortLevel>,

    /// Optional session mode (`default`, `accept-edits`, `auto`, `plan`, or `bypass-permissions`).
    #[arg(long, value_enum)]
    pub mode: Option<ModeChoice>,

    /// Path to `kaijutsu-mcp` (default: sibling `kaijutsu-mcp` next to this binary, else `kaijutsu-mcp`).
    #[arg(long)]
    pub mcp_bin: Option<PathBuf>,

    /// Do not attach a `kaijutsu-mcp` stdio server in `session/new` `mcpServers`.
    #[arg(long)]
    pub no_mcp: bool,

    /// Allow API key environment variables to pass through and skip Antigravity tier checks.
    #[arg(long)]
    pub allow_api_key_env: bool,

    /// Explicit ACP agent command and arguments (required for `--backend custom`).
    #[arg(last = true)]
    pub agent_cmd: Vec<String>,
}

/// Default `kaijutsu-mcp` executable path: sibling next to `current_exe()` when present.
pub fn default_mcp_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("kaijutsu-mcp");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("kaijutsu-mcp")
}

/// Build the `kaijutsu-mcp` stdio server declaration pinned to `session_id`.
pub fn build_mcp_server_decl(
    args: &SidecarArgs,
    backend_agent: &str,
    session_id: &str,
) -> McpServerStdio {
    build_mcp_server_decl_pinned(args, backend_agent, session_id, None, Vec::new())
}

fn build_mcp_server_decl_pinned(
    args: &SidecarArgs,
    backend_agent: &str,
    session_id: &str,
    resolved_parent: Option<&str>,
    env: Vec<EnvVariable>,
) -> McpServerStdio {
    let mcp_bin = args.mcp_bin.clone().unwrap_or_else(default_mcp_bin);
    let mut mcp_args = vec![
        "--connect".to_string(),
        "--host".to_string(),
        args.host.clone(),
        "--port".to_string(),
        args.port.to_string(),
        "--agent".to_string(),
        backend_agent.to_string(),
        "--session".to_string(),
        session_id.to_string(),
    ];
    if args.host_key.insecure {
        mcp_args.push("--insecure".to_string());
    }
    if let Some(pin) = &args.host_key.pin_host_key {
        mcp_args.push("--pin-host-key".to_string());
        mcp_args.push(pin.clone());
    }
    if let Some(kh) = &args.host_key.known_hosts {
        mcp_args.push("--known-hosts".to_string());
        mcp_args.push(kh.display().to_string());
    }
    if let Some(character) = &args.character {
        mcp_args.push("--character".to_string());
        mcp_args.push(character.clone());
    }
    if let Some(parent) = resolved_parent.or(args.parent.as_deref()) {
        mcp_args.push("--parent".to_string());
        mcp_args.push(parent.to_string());
    }
    if let Some(key_file) = &args.key.key_file {
        mcp_args.push("--key-file".to_string());
        mcp_args.push(key_file.display().to_string());
    }
    if let Some(fp) = &args.key.key_fingerprint {
        mcp_args.push("--key-fingerprint".to_string());
        mcp_args.push(fp.clone());
    }
    McpServerStdio::new("kaijutsu", mcp_bin).args(mcp_args).env(env)
}

struct SharedState {
    config: Mutex<SessionConfigState>,
    usage: Mutex<TurnUsage>,
    turn_cancel: Mutex<CancellationToken>,
    events_tx: mpsc::UnboundedSender<MirrorEvent>,
}

enum MirrorEvent {
    Thought(String),
    Message(String),
    ToolCall(agent_client_protocol::v1::schema::ToolCall),
    ToolCallUpdate(agent_client_protocol::v1::schema::ToolCallUpdate),
}

struct ClaimedTurnInfo {
    turn_id: String,
    after_block_id: BlockId,
    last_settled_block_id: Option<BlockId>,
    effort: Option<String>,
    reset_effort: bool,
}

enum InterruptResult {
    Interrupted { immediate: bool },
    Settled,
}

/// Run the 1:1 ACP sidecar loop until shutdown, child exit, or fatal error.
pub async fn run_sidecar(args: SidecarArgs) -> Result<()> {
    if !args.connect {
        bail!(
            "kaijutsu-acp sidecar requires --connect: start kaijutsu-server and pass \
             --connect [--host H] [--port P]."
        );
    }

    let backend = args.backend.spec();
    let cwd_raw = match &args.cwd {
        Some(path) => path.clone(),
        None => std::env::current_dir().context("resolve current directory")?,
    };
    let cwd = std::fs::canonicalize(&cwd_raw).unwrap_or(cwd_raw);
    let cwd_str = cwd
        .to_str()
        .with_context(|| format!("--cwd is not valid UTF-8: {}", cwd.display()))?;

    let mut add_dirs: Vec<String> = Vec::with_capacity(args.add_dirs.len());
    for raw in &args.add_dirs {
        let candidate = if raw.is_absolute() {
            raw.clone()
        } else {
            cwd.join(raw)
        };
        let resolved = std::fs::canonicalize(&candidate)
            .with_context(|| format!("--add-dir does not exist or is inaccessible: {}", candidate.display()))?;
        if !resolved.is_dir() {
            bail!("--add-dir is not a directory: {}", resolved.display());
        }
        let s = resolved
            .to_str()
            .with_context(|| format!("--add-dir is not valid UTF-8: {}", resolved.display()))?
            .to_string();
        if !add_dirs.contains(&s) {
            add_dirs.push(s);
        }
    }

    let agent_cmd = backend.resolve_command(&args.agent_cmd, &add_dirs)?;

    let key_source = args.key.key_source()?;
    let host_key_policy = args.host_key.host_key_policy()?;
    let ssh_config = SshConfig {
        host: args.host.clone(),
        port: args.port,
        username: args.user.clone().unwrap_or_else(whoami::username),
        key_source,
        host_key_policy,
    };

    let kernel = KernelBridge::connect(
        ssh_config,
        args.character.clone(),
        args.parent.clone(),
        Duration::from_secs(args.connect_timeout),
    )
    .await?;
    let actor = kernel.actor().clone();

    let host = hostname::get().ok().and_then(|h| h.into_string().ok());
    let session_id = resolve_session_id(args.session.as_deref(), args.label.as_deref(), host.as_deref());
    let session_principal = PrincipalId::for_agent_session(&session_id);

    let contexts = actor.list_contexts().await.context("list contexts")?;
    let parent = choose_parent(args.parent.as_deref(), &contexts)
        .map_err(|e| anyhow::anyhow!("sidecar session: {e}"))?;

    let attach = SessionAttach {
        agent: backend.agent,
        session: &session_id,
        label: args.label.as_deref(),
        character: args.character.as_deref(),
        cwd: Some(cwd_str),
        host: host.as_deref(),
        ..Default::default()
    };
    let attached = actor
        .attach_session(parent.context_id, &attach)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(refused) = &attached.cwd_refused {
        tracing::info!(
            context = %attached.context_id.short(),
            cwd = %cwd.display(),
            reason = %refused,
            "kernel declined remote cwd for kernel shell; sidecar agent will use local cwd"
        );
    }

    let resolved_parent = parent.context_id.to_hex();
    let identity_env: Vec<EnvVariable> = if !args.no_mcp && backend.kind == BackendKind::Agy {
        let mut env = vec![
            EnvVariable::new("KAIJUTSU_SIDECAR_CONTEXT", attached.context_id.to_hex()),
            EnvVariable::new("KAIJUTSU_PARENT", resolved_parent.clone()),
            EnvVariable::new("KAIJUTSU_AGENT", backend.agent),
            EnvVariable::new("KAIJUTSU_SESSION", session_id.clone()),
        ];
        if let Some(character) = &args.character {
            env.push(EnvVariable::new("KAIJUTSU_CHARACTER", character.clone()));
        }
        env
    } else {
        Vec::new()
    };

    let driver_nick = format!("driver/{}", attached.context_id.to_hex());
    let driver_instance = format!("sidecar-{}", uuid::Uuid::new_v4());
    actor
        .attach_peer(PeerConfig {
            nick: driver_nick.clone(),
            instance: driver_instance,
        })
        .await
        .context("attach driver peer")?;

    tracing::info!(
        context = %attached.context_id.short(),
        label = %attached.label,
        session = %session_id,
        driver = %driver_nick,
        backend = backend.agent,
        host = ?host,
        cwd = %cwd.display(),
        add_dirs = ?add_dirs,
        "sidecar driver attached"
    );

    let mut prompt_builder = PromptBuilder::new(session_principal);
    let mut needs_reattach_seed = !attached.created;
    let prior_tail = if !attached.created {
        let existing = actor
            .get_blocks_query(attached.context_id, BlockQuery::All)
            .await
            .context("read existing context blocks on reattach")?;
        PromptBuilder::build_prior_context_tail(&existing, session_principal)
    } else {
        None
    };

    let seat_card = seat_orientation_card(
        attached.context_id,
        &attached.label,
        args.character.as_deref(),
        host.as_deref(),
        &cwd,
        &backend,
        &add_dirs,
        prior_tail.as_deref(),
    );

    // Spawn child ACP agent process.
    let mut cmd = tokio::process::Command::new(&agent_cmd[0]);
    cmd.args(&agent_cmd[1..])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !args.allow_api_key_env {
        for var in backend.scrub_env {
            cmd.env_remove(var);
        }
    }
    if args.no_mcp {
        for var in [
            "KAIJUTSU_SIDECAR_CONTEXT",
            "KAIJUTSU_SESSION",
            "KAIJUTSU_AGENT",
            "KAIJUTSU_CHARACTER",
            "KAIJUTSU_PARENT",
        ] {
            cmd.env_remove(var);
        }
    } else if backend.kind == BackendKind::Agy {
        for var in &identity_env {
            cmd.env(&var.name, &var.value);
        }
        if args.character.is_none() {
            cmd.env_remove("KAIJUTSU_CHARACTER");
        }
    } else {
        cmd.env_remove("KAIJUTSU_SIDECAR_CONTEXT");
        cmd.env("KAIJUTSU_SESSION", &session_id)
            .env("KAIJUTSU_AGENT", backend.agent);
        if let Some(character) = &args.character {
            cmd.env("KAIJUTSU_CHARACTER", character);
        } else {
            cmd.env_remove("KAIJUTSU_CHARACTER");
        }
        if let Some(parent) = &args.parent {
            cmd.env("KAIJUTSU_PARENT", parent);
        } else {
            cmd.env_remove("KAIJUTSU_PARENT");
        }
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn ACP agent '{}'", agent_cmd[0]))?;
    let stdin = child.stdin.take().context("child stdin not piped")?;
    let stdout = child.stdout.take().context("child stdout not piped")?;
    let stderr = child.stderr.take().context("child stderr not piped")?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_sink = Arc::clone(&stderr_buf);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!(target: "acp_agent_stderr", "{line}");
            let mut buf = stderr_sink.lock();
            if buf.len() + line.len() + 1 > STDERR_CAP_BYTES {
                let overflow = (buf.len() + line.len() + 1) - STDERR_CAP_BYTES;
                let drain_to = buf
                    .char_indices()
                    .find(|(idx, _)| *idx >= overflow)
                    .map(|(idx, _)| idx)
                    .unwrap_or(buf.len());
                buf.drain(..drain_to);
            }
            buf.push_str(&line);
            buf.push('\n');
        }
    });

    let shutdown = CancellationToken::new();
    let (mirror_tx, mirror_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(SharedState {
        config: Mutex::new(SessionConfigState::default()),
        usage: Mutex::new(TurnUsage::default()),
        turn_cancel: Mutex::new(CancellationToken::new()),
        events_tx: mirror_tx,
    });

    let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let notif_shared = Arc::clone(&shared);
    let perm_shared = Arc::clone(&shared);
    let perm_actor = actor.clone();
    let perm_shutdown = shutdown.clone();
    let context_id = attached.context_id;
    let instance_name = backend.instance;

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<ConnectionTo<Agent>>>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let args_for_loop = args.clone();
    let add_dirs_for_loop = add_dirs.clone();
    let session_for_loop = session_id.clone();
    let identity_env_for_loop = identity_env;
    let resolved_parent_for_loop = resolved_parent;
    let actor_for_loop = actor.clone();
    let shutdown_for_loop = shutdown.clone();
    let shared_for_loop = Arc::clone(&shared);

    let acp_task = tokio::spawn(async move {
        let mut ready_tx = Some(ready_tx);
        let result = Client
            .v1()
            .on_receive_notification(
                async move |notif: SessionNotification, _cx| {
                    match notif.update {
                        SessionUpdate::AgentThoughtChunk(chunk) => {
                            if let ContentBlock::Text(text) = chunk.content {
                                let _ = notif_shared.events_tx.send(MirrorEvent::Thought(text.text));
                            }
                        }
                        SessionUpdate::AgentMessageChunk(chunk) => {
                            if let ContentBlock::Text(text) = chunk.content {
                                let _ = notif_shared.events_tx.send(MirrorEvent::Message(text.text));
                            }
                        }
                        SessionUpdate::ToolCall(call) => {
                            let _ = notif_shared.events_tx.send(MirrorEvent::ToolCall(call));
                        }
                        SessionUpdate::ToolCallUpdate(update) => {
                            let _ = notif_shared.events_tx.send(MirrorEvent::ToolCallUpdate(update));
                        }
                        SessionUpdate::UsageUpdate(usage) => {
                            notif_shared.usage.lock().record_usage_update(&usage);
                        }
                        SessionUpdate::ConfigOptionUpdate(update) => {
                            let mut config = notif_shared.config.lock();
                            if backend.kind != BackendKind::Agy
                                || config.agy_session_id.as_ref() == Some(&notif.session_id)
                            {
                                config.update_options(update.config_options);
                            }
                        }
                        SessionUpdate::CurrentModeUpdate(update) => {
                            notif_shared.config.lock().update_current_mode(update.current_mode_id);
                        }
                        _ => {}
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let cancel = perm_shared.turn_cancel.lock().clone();
                    let resp = permission::handle_permission_request(
                        &perm_actor,
                        context_id,
                        instance_name,
                        &req,
                        cancel,
                        perm_shutdown.clone(),
                    )
                    .await;
                    responder.respond(resp)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Ok(cx));
                }
                let _ = done_rx.await;
                Ok(())
            })
            .await;
        if let Err(err) = &result {
            tracing::error!(error = ?err, "ACP client connection ended with error");
        }
        result
    });

    let run_result = async {
        let cx = ready_rx
            .await
            .context("ACP client task exited before handshake")??;

        let init_resp = cx
            .send_request(
                InitializeRequest::new(ProtocolVersion::V1).client_info(Implementation::new(
                    "kaijutsu-acp-sidecar",
                    env!("CARGO_PKG_VERSION"),
                )),
            )
            .block_task()
            .await
            .context("ACP initialize failed")?;

        tracing::info!(
            agent = init_resp.agent_info.as_ref().map(|i| i.name.as_str()),
            version = init_resp.agent_info.as_ref().map(|i| i.version.as_str()),
            "ACP agent initialized"
        );

        let mcp_servers = if args_for_loop.no_mcp {
            Vec::new()
        } else if backend.kind == BackendKind::Agy {
            vec![McpServer::Stdio(build_mcp_server_decl_pinned(
                &args_for_loop,
                backend.agent,
                &session_for_loop,
                Some(&resolved_parent_for_loop),
                identity_env_for_loop,
            ))]
        } else {
            vec![McpServer::Stdio(build_mcp_server_decl(
                &args_for_loop,
                backend.agent,
                &session_for_loop,
            ))]
        };
        let mut new_req = NewSessionRequest::new(cwd.clone()).mcp_servers(mcp_servers);
        if let Some(meta) =
            backend.build_new_session_meta(&init_resp, &seat_card, &add_dirs_for_loop)
        {
            new_req = new_req.meta(meta);
        }
        let new_resp = cx
            .send_request(new_req)
            .block_task()
            .await
            .context("ACP session/new failed")?;

        backend.verify_subscription_tier(&init_resp, &new_resp, args_for_loop.allow_api_key_env)?;

        let acp_session_id = new_resp.session_id.clone();
        {
            let mut config = shared_for_loop.config.lock();
            *config = SessionConfigState::from_new_session(new_resp.config_options.unwrap_or_default(), new_resp.modes);
            if backend.kind == BackendKind::Agy {
                config.agy_session_id = Some(acp_session_id.clone());
            }
        }

        let initial_mode = args_for_loop
            .mode
            .map(ModeChoice::as_kebab)
            .or(backend.default_mode);
        if let Some(mode) = initial_mode {
            config::apply_mode(&cx, &acp_session_id, mode, &shared_for_loop.config).await?;
        }
        let required_model = (backend.kind == BackendKind::Agy)
            .then(|| args_for_loop.model.as_deref().unwrap_or(AGY_DEFAULT_MODEL));
        if let Some(model) = required_model {
            config::apply_required_model(&cx, &acp_session_id, model, &shared_for_loop.config).await?;
        } else if let Some(model) = &args_for_loop.model {
            config::apply_model(&cx, &acp_session_id, model, &shared_for_loop.config).await?;
        }

        let base_effort: Option<String> = match args_for_loop.effort {
            Some(level) => {
                config::apply_effort(&cx, &acp_session_id, level.as_str(), &shared_for_loop.config)
                    .await?
                    .or_else(|| Some(level.as_str().to_string()))
            }
            None => shared_for_loop.config.lock().current_effort(),
        };
        if let Some(model) = required_model {
            config::require_current_model(&shared_for_loop.config, model)?;
        }

        let mut mirror = TurnMirror::new(context_id, session_principal).with_kernel_id(kernel.kernel_id());
        let mut mirror_rx = mirror_rx;
        let mut events_rx = actor_for_loop.subscribe_events();
        let mut status_rx = actor_for_loop.watch_status();

        loop {
            if shutdown_for_loop.is_cancelled() {
                break;
            }
            if matches!(
                actor_for_loop.current_status(),
                ConnectionStatus::Terminal { .. }
            ) {
                bail!("kernel connection entered terminal state");
            }
            if let Ok(Some(exit_status)) = child.try_wait() {
                let tail = stderr_buf.lock().clone();
                if tail.is_empty() {
                    bail!("ACP agent process exited with {exit_status}");
                }
                bail!("ACP agent process exited with {exit_status}\n--- agent stderr ---\n{tail}");
            }

            let Some(claimed) = claim_turn(&actor_for_loop, context_id).await? else {
                tokio::select! {
                    () = shutdown_for_loop.cancelled() => break,
                    () = wait_for_termination_signal() => {
                        shutdown_for_loop.cancel();
                        break;
                    }
                    event = events_rx.recv() => {
                        match event {
                            Ok(ServerEvent::TurnStarted { context_id: ev_ctx, .. }) if ev_ctx == context_id => {}
                            Ok(ServerEvent::Reconnected) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            _ => {}
                        }
                    }
                    changed = status_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                continue;
            };

            let mut applied_override = false;
            if claimed.reset_effort {
                if let Some(base) = &base_effort {
                    let _ = config::apply_effort(&cx, &acp_session_id, base, &shared_for_loop.config).await;
                }
            } else if let Some(level) = &claimed.effort {
                let applied = config::apply_effort(&cx, &acp_session_id, level, &shared_for_loop.config)
                    .await
                    .unwrap_or(None);
                applied_override = applied.is_some() && applied.as_deref() != base_effort.as_deref();
            }

            let blocks = actor_for_loop
                .get_blocks_query(context_id, BlockQuery::All)
                .await
                .context("read context blocks for turn")?;
            if needs_reattach_seed {
                prompt_builder.seed_reattached(&blocks, claimed.last_settled_block_id);
                needs_reattach_seed = false;
            }
            let prompt_text = prompt_builder
                .build_turn_prompt(&blocks, claimed.after_block_id)
                .unwrap_or_else(|| "[turn requested with no new input blocks]".to_string());

            drain_mirror_events(&mut mirror_rx, &mut mirror, &actor_for_loop).await;
            let _ = mirror.flush_all(&actor_for_loop, false).await;
            mirror.reset_for_turn();
            *shared_for_loop.usage.lock() = TurnUsage::default();

            // Effort can change the advertised selector. Capture the confirmed
            // model before prompting, not from updates that arrive during the turn.
            let observed_model = if let Some(model) = required_model {
                match config::require_current_model(&shared_for_loop.config, model) {
                    Ok(observed) => Some(observed),
                    Err(err) => {
                        let detail = format!("ACP model verification failed before prompt: {err:#}");
                        if let Err(settle_err) = settle_turn(
                            &actor_for_loop, context_id, &claimed.turn_id, "failed", None,
                            Some(&detail), backend.provider, backend.instance, &TurnUsage::default(),
                        ).await {
                            tracing::warn!(turn = %claimed.turn_id, error = %settle_err,
                                "failed to settle turn before prompt; driver disconnect will clear it");
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let model_name = observed_model.as_deref()
                .or(args_for_loop.model.as_deref())
                .unwrap_or(backend.instance);

            let turn_cancel = CancellationToken::new();
            *shared_for_loop.turn_cancel.lock() = turn_cancel.clone();

            let (int_tx, mut int_rx) = tokio::sync::oneshot::channel::<InterruptResult>();
            let wait_actor = actor_for_loop.clone();
            let wait_turn_id = claimed.turn_id.clone();
            let wait_cx = cx.clone();
            let wait_session_id = acp_session_id.clone();
            let wait_cancel = turn_cancel.clone();
            let wait_shutdown = shutdown_for_loop.clone();

            let wait_task = tokio::spawn(async move {
                loop {
                    if wait_cancel.is_cancelled() || wait_shutdown.is_cancelled() {
                        break;
                    }
                    let outcome = wait_interrupt_once(&wait_actor, context_id, &wait_turn_id, 60_000).await;
                    match outcome {
                        Ok(Some(InterruptResult::Interrupted { immediate })) => {
                            tracing::info!(turn = %wait_turn_id, immediate, "forwarding kernel interrupt to ACP agent");
                            let _ = wait_cx.send_notification(CancelNotification::new(wait_session_id.clone()));
                            let _ = int_tx.send(InterruptResult::Interrupted { immediate });
                            wait_cancel.cancel();
                            break;
                        }
                        Ok(Some(InterruptResult::Settled)) => {
                            let _ = int_tx.send(InterruptResult::Settled);
                            break;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(turn = %wait_turn_id, error = %err, "wait-interrupt failed");
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                }
            });

            let prompt_req = PromptRequest::new(
                acp_session_id.clone(),
                vec![ContentBlock::Text(TextContent::new(prompt_text))],
            );
            let prompt_res = cx.send_request(prompt_req).block_task().await;

            let mut interrupt_info = int_rx.try_recv().ok();
            turn_cancel.cancel();
            wait_task.abort();
            if interrupt_info.is_none() {
                interrupt_info = int_rx.try_recv().ok();
            }
            *shared_for_loop.turn_cancel.lock() = CancellationToken::new();

            drain_mirror_events(&mut mirror_rx, &mut mirror, &actor_for_loop).await;
            let cancelled = matches!(&prompt_res, Ok(resp) if resp.stop_reason == StopReason::Cancelled)
                || matches!(interrupt_info, Some(InterruptResult::Interrupted { .. }));
            if let Err(err) = mirror.flush_all(&actor_for_loop, cancelled).await {
                tracing::warn!(turn = %claimed.turn_id, error = %err, "failed to flush mirrored blocks");
            }

            let (stop_reason, error_detail) = match prompt_res {
                Ok(resp) => match resp.stop_reason {
                    StopReason::EndTurn => ("end-turn", None),
                    StopReason::Cancelled => {
                        let immediate = matches!(
                            interrupt_info,
                            Some(InterruptResult::Interrupted { immediate: true })
                        );
                        (
                            if immediate {
                                "cancelled-immediate"
                            } else {
                                "cancelled-soft"
                            },
                            None,
                        )
                    }
                    StopReason::MaxTokens => ("max-tokens", None),
                    StopReason::MaxTurnRequests => ("max-iterations", None),
                    StopReason::Refusal => ("failed", Some("ACP agent refused the turn".to_string())),
                    _ => ("end-turn", None),
                },
                Err(err) => ("failed", Some(format!("ACP prompt failed: {err:?}"))),
            };

            let usage = shared_for_loop.usage.lock().clone();
            let mut settle_err = None;
            for delay_ms in [0_u64, 250, 500, 1000, 2000] {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                match settle_turn(
                    &actor_for_loop,
                    context_id,
                    &claimed.turn_id,
                    stop_reason,
                    mirror.last_output_block(),
                    error_detail.as_deref(),
                    backend.provider,
                    model_name,
                    &usage,
                )
                .await
                {
                    Ok(()) => {
                        settle_err = None;
                        break;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if msg.contains("has no active sidecar turn")
                            || msg.contains("has no attached sidecar driver")
                        {
                            tracing::warn!(
                                turn = %claimed.turn_id,
                                error = %msg,
                                "turn was already cleared on kernel before settle-turn arrived"
                            );
                            settle_err = None;
                            break;
                        }
                        tracing::warn!(turn = %claimed.turn_id, error = %msg, "kj session settle-turn attempt failed");
                        settle_err = Some(err);
                    }
                }
            }
            if let Some(err) = settle_err {
                bail!(
                    "failed to settle turn {} after 5 attempts (exiting so driver disconnect clears the turn): {err:#}",
                    claimed.turn_id
                );
            }

            if applied_override
                && let Some(base) = &base_effort
                && let Err(err) = config::apply_effort(&cx, &acp_session_id, base, &shared_for_loop.config).await
            {
                tracing::debug!(error = %err, "failed to restore base effort after turn override");
            }
        }

        Ok::<(), anyhow::Error>(())
    }
    .await;

    shutdown.cancel();
    let _ = done_tx.send(());
    let _ = child.kill().await;
    let _ = acp_task.await;

    if let Err(err) = run_result {
        let tail = stderr_buf.lock().clone();
        if !tail.is_empty() && !err.to_string().contains("--- agent stderr ---") {
            return Err(anyhow::anyhow!("{err}\n--- agent stderr ---\n{tail}"));
        }
        return Err(err);
    }
    Ok(())
}

async fn drain_mirror_events(
    rx: &mut mpsc::UnboundedReceiver<MirrorEvent>,
    mirror: &mut TurnMirror,
    actor: &ActorHandle,
) {
    while let Ok(ev) = rx.try_recv() {
        let res = match ev {
            MirrorEvent::Thought(text) => {
                mirror.push_thought(&text);
                Ok(())
            }
            MirrorEvent::Message(text) => mirror.push_message(actor, &text).await,
            MirrorEvent::ToolCall(call) => mirror.on_tool_call(actor, &call).await,
            MirrorEvent::ToolCallUpdate(update) => mirror.on_tool_call_update(actor, &update).await,
        };
        if let Err(err) = res {
            tracing::warn!(error = %err, "failed to mirror ACP event into context");
        }
    }
}

async fn claim_turn(actor: &ActorHandle, context_id: ContextId) -> Result<Option<ClaimedTurnInfo>> {
    let argv = vec!["session".to_string(), "claim-turn".to_string()];
    let res = actor
        .execute_kj_quiet(context_id, argv)
        .await
        .context("kj session claim-turn")?;
    if res.exit_code != 0 {
        let detail = if res.stderr.trim().is_empty() { &res.stdout } else { &res.stderr };
        bail!("kj session claim-turn refused: {}", detail.trim());
    }
    let data = res.data.unwrap_or(Value::Null);
    if !data.get("active").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(None);
    }
    let turn_id = data
        .get("turn_id")
        .and_then(Value::as_str)
        .context("claim-turn missing turn_id")?
        .to_string();
    let after_key = data
        .get("after_block_key")
        .and_then(Value::as_str)
        .context("claim-turn missing after_block_key")?;
    let after_block_id = BlockId::from_key(after_key)
        .with_context(|| format!("claim-turn invalid after_block_key '{after_key}'"))?;
    let last_settled_block_id = data
        .get("last_settled_block_key")
        .and_then(Value::as_str)
        .and_then(BlockId::from_key);
    let effort = data.get("effort").and_then(Value::as_str).map(str::to_owned);
    let reset_effort = data
        .get("reset_effort")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Some(ClaimedTurnInfo {
        turn_id,
        after_block_id,
        last_settled_block_id,
        effort,
        reset_effort,
    }))
}

async fn wait_interrupt_once(
    actor: &ActorHandle,
    context_id: ContextId,
    turn_id: &str,
    timeout_ms: u64,
) -> Result<Option<InterruptResult>> {
    let argv = vec![
        "session".to_string(),
        "wait-interrupt".to_string(),
        "--turn-id".to_string(),
        turn_id.to_string(),
        "--timeout-ms".to_string(),
        timeout_ms.to_string(),
    ];
    let res = actor.execute_kj_quiet(context_id, argv).await?;
    if res.exit_code != 0 {
        let detail = if res.stderr.trim().is_empty() { &res.stdout } else { &res.stderr };
        bail!("kj session wait-interrupt refused: {}", detail.trim());
    }
    let data = res.data.unwrap_or(Value::Null);
    if data.get("interrupted").and_then(Value::as_bool).unwrap_or(false) {
        let immediate = data.get("immediate").and_then(Value::as_bool).unwrap_or(false);
        return Ok(Some(InterruptResult::Interrupted { immediate }));
    }
    if data.get("settled").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(Some(InterruptResult::Settled));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn settle_turn(
    actor: &ActorHandle,
    context_id: ContextId,
    turn_id: &str,
    stop_reason: &str,
    output_block: Option<BlockId>,
    error: Option<&str>,
    provider: &str,
    model: &str,
    usage: &TurnUsage,
) -> Result<()> {
    let mut argv = vec![
        "session".to_string(),
        "settle-turn".to_string(),
        "--turn-id".to_string(),
        turn_id.to_string(),
        "--stop-reason".to_string(),
        stop_reason.to_string(),
    ];
    if let Some(block_id) = output_block {
        argv.push("--output-block".to_string());
        argv.push(block_id.to_key());
    }
    if let Some(err) = error {
        argv.push("--error".to_string());
        argv.push(err.to_string());
    }
    usage.append_settle_args(&mut argv, provider, model);
    let res = actor.execute_kj_quiet(context_id, argv).await?;
    if res.exit_code != 0 {
        let detail = if res.stderr.trim().is_empty() { &res.stdout } else { &res.stderr };
        bail!("kj session settle-turn refused: {}", detail.trim());
    }
    Ok(())
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("register SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: SidecarArgs,
    }

    #[test]
    fn build_mcp_server_decl_forwards_pin_host_key_and_known_hosts() {
        const VALID_PIN: &str = "SHA256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";
        let pinned = Wrapper::try_parse_from([
            "sidecar",
            "--connect",
            "--host",
            "beta.example.ts.net",
            "--port",
            "2222",
            "--pin-host-key",
            VALID_PIN,
        ])
        .unwrap()
        .args;
        let decl = build_mcp_server_decl(&pinned, "custom-acp", "sess-1");
        assert!(decl.args.windows(2).any(|w| w == ["--pin-host-key", VALID_PIN]));
        assert!(!decl.args.contains(&"--insecure".to_string()));

        let kh = Wrapper::try_parse_from([
            "sidecar",
            "--connect",
            "--known-hosts",
            "/work/known_hosts",
        ])
        .unwrap()
        .args;
        let decl_kh = build_mcp_server_decl(&kh, "custom-acp", "sess-2");
        assert!(decl_kh.args.windows(2).any(|w| w == ["--known-hosts", "/work/known_hosts"]));
    }
}
