//! Kaijutsu MCP server binary.
//!
//! Exposes the kaijutsu kernel to MCP clients (Claude Code, opencode).
//!
//! ## Usage
//!
//!   # MCP stdio server — the default, and the only way to run it
//!   cargo run -p kaijutsu-mcp
//!   cargo run -p kaijutsu-mcp -- --connect
//!
//!   # One-shot hook client — reads stdin, sends to its host's MCP listener
//!   cargo run -p kaijutsu-mcp -- hook
//!   cargo run -p kaijutsu-mcp -- hook --socket /tmp/kj-hook.sock
//!
//! There is no `serve` subcommand. It used to exist alongside these
//! top-level flags, declaring the same six options a second time, so
//! `--connect serve` set the top-level copy while the subcommand read its
//! own — and ran local while the caller believed it had connected. One
//! declaration means that cannot happen; `serve` is now a loud parse error
//! rather than a quiet wrong mode.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use rmcp::{ServiceExt, transport::stdio};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt};

use kaijutsu_client::{HostKeyArgs, KeyArgs, KeySource};
use kaijutsu_mcp::KaijutsuMcp;
use kaijutsu_mcp::session_binding::ManagedSession;
use kaijutsu_mcp::hook_listener::{
    HookListener, default_socket_path, hook_client_socket_path, send_hook_event,
    sweep_stale_sockets,
};
use kaijutsu_types::{ContextId, timeout::tiers};

const SIDECAR_CONTEXT_ENV: &str = "KAIJUTSU_SIDECAR_CONTEXT";

/// MCP server exposing the kaijutsu kernel.
#[derive(Parser, Debug)]
#[command(name = "kaijutsu-mcp")]
#[command(about = "MCP server for the kaijutsu kernel")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    // The server's options live here and ONLY here. Declaring them a second
    // time on a subcommand gives clap two fields for one flag, and the one
    // the caller sets is not necessarily the one the code reads.
    #[command(flatten)]
    serve: ServeArgs,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// One-shot hook client: reads stdin JSON, sends to daemon socket, prints response.
    Hook(HookArgs),
    /// Read, wake or press Enter in a tmux pane listed in KJ_WAKE_PANES.
    #[command(subcommand)]
    Pane(kaijutsu_mcp::pane::PaneCommand),
}

/// Connection and server arguments. Declared once, at the top level.
#[derive(Args, Debug, Clone)]
struct ServeArgs {
    /// Connect to kaijutsu-server via SSH (uses ssh-agent for auth)
    #[arg(short, long)]
    connect: bool,

    /// SSH host for --connect mode
    #[arg(long, default_value = "localhost")]
    host: String,

    /// SSH port for --connect mode
    #[arg(long, default_value_t = 2222)]
    port: u16,

    #[command(flatten)]
    host_key: HostKeyArgs,

    /// Kernel ID to attach to
    #[arg(long, default_value = "lobby")]
    kernel: String,

    /// Run as a peer-kernel MCP bridge with deterministic session defaults.
    /// Sets default agent `kaijutsu-peer`, model-facing text output, default
    /// session `<origin-kernel>:<label>` (or `mcp-peer:<label>`), and distinct
    /// server identity `kaijutsu-mcp-peer-<label>`.
    #[arg(long, value_name = "LABEL")]
    peer: Option<String>,

    /// Name this bridge's session yourself, for a script with no agent host
    /// to name one: the context binds as agent `script` unless `--agent` or
    /// `KAIJUTSU_AGENT` overrides it, and the same name binds the same context
    /// on the next run. Falls back to `KAIJUTSU_SESSION`. Without it, a hook
    /// event or Claude Code's session file names the session.
    #[arg(long)]
    session: Option<String>,

    /// Agent host name recorded when `--session` binds a context. Falls back
    /// to `KAIJUTSU_AGENT`; a flag wins over its variable. Defaults to `script`
    /// when `--session` is set, which returns structured tool envelopes; any
    /// other agent name returns model-facing text. Ignored without `--session`.
    #[arg(long)]
    agent: Option<String>,

    /// Unix socket path for the hook listener.
    /// Default: $XDG_RUNTIME_DIR/kaijutsu/hook-{ppid}.sock
    #[arg(long)]
    hook_socket: Option<PathBuf>,

    #[command(flatten)]
    key: KeyArgs,

    /// The context, by label or id, that new session contexts are created
    /// under. Falls back to `KAIJUTSU_PARENT`; a flag wins over its
    /// variable. Default: the kernel's only live root context. With several
    /// root contexts and no parent named, binding a session fails and lists them.
    /// Under a root context, a session lands in that root's MCP hub
    /// (`mcp/<root name>`), and the root context is its supervisor.
    #[arg(long)]
    parent: Option<String>,

    /// The live, non-root character that performs new session contexts. Falls
    /// back to `KAIJUTSU_CHARACTER`; a flag wins over its variable. Default:
    /// this connection's own character. A root character performs only its
    /// root console, so a root connection must set this; without it
    /// binding a session refuses.
    #[arg(long)]
    character: Option<String>,
}

/// Hook client arguments.
#[derive(Args, Debug)]
struct HookArgs {
    /// Native hook protocol. Omit for an already-normalized HookEvent.
    #[arg(value_enum)]
    source: Option<NativeHookSource>,

    /// Socket path to connect to.
    /// Default: $XDG_RUNTIME_DIR/kaijutsu/hook-{pid}.sock, where pid is
    /// $CLAUDE_PID or else this process's parent.
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Print the normalized HookEvent without contacting the listener.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum NativeHookSource {
    Claude,
    Codex,
    #[value(alias = "agy")]
    Antigravity,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize tracing to stderr (MCP uses stdio for protocol)
    let filter = EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into());
    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr).with_ansi(false));

    let _otel_guard = kaijutsu_telemetry::init_subscriber(registry, "kaijutsu-mcp");

    let cli = Cli::parse();

    match cli.command {
        Some(Command::Hook(_)) if std::env::var_os(SIDECAR_CONTEXT_ENV).is_some() => {
            anyhow::bail!("Managed sidecar MCP does not use hooks");
        }
        Some(Command::Hook(args)) => run_hook_client(args).await,
        Some(Command::Pane(command)) => kaijutsu_mcp::pane::run(command),
        None => run_serve(cli.serve).await,
    }
}

/// MCP stdio server + hook socket listener.
async fn run_serve(args: ServeArgs) -> Result<()> {
    let managed = managed_session(&args)?;
    let key_source = args.key.key_source()?;
    let host_key_policy = args.host_key.host_key_policy()?;
    let peer_cfg = if managed.is_some() {
        PeerConfig::default()
    } else {
        unmanaged_peer_config(&args)?
    };

    // Detect the hosting agent (Claude Code, etc.). Its session id is not
    // read here: it comes from a hook event or Claude Code's descriptor,
    // both of which follow `/clear`.
    let agent = managed.is_none().then(kaijutsu_agent_tools::detect).flatten();
    let detected_agent_name = agent.as_ref().map(|a| a.agent_name());
    if let Some(name) = detected_agent_name {
        tracing::info!(agent = name, "Detected hosting agent");
    }

    // Cap'n Proto RPC requires LocalSet for !Send types
    let local_set = tokio::task::LocalSet::new();
    local_set.run_until(async {
        let pinned_session = managed.is_some() || peer_cfg.session.is_some();
        let mcp = if args.connect {
            let ssh_dir = dirs::home_dir().map(|home| home.join(".ssh"));
            if let Some(warning) = personal_key_warning(&key_source, ssh_dir.as_deref()) {
                tracing::warn!("{warning}");
            }

            tracing::info!(
                host = %args.host,
                port = %args.port,
                kernel = %args.kernel,
                peer = ?peer_cfg.peer_label,
                "Connecting via SSH"
            );
            let session = peer_cfg.session.clone();
            let (agent_name, structured_output) = resolve_session_agent(
                session.as_deref(),
                peer_cfg.agent.as_deref(),
                detected_agent_name,
            );
            let mut server = KaijutsuMcp::connect_with_policy(
                &args.host,
                args.port,
                session.as_deref(),
                agent_name,
                key_source.clone(),
                host_key_policy.clone(),
            );
            if let Some(pin) = managed {
                server.with_managed_session(pin)?.with_structured_output(false)
            } else {
                server = server
                    .with_parent(args.parent.clone().or_else(|| {
                        std::env::var("KAIJUTSU_PARENT").ok().filter(|value| !value.trim().is_empty())
                    }))
                    .with_character(args.character.clone().or_else(|| {
                        std::env::var("KAIJUTSU_CHARACTER").ok().filter(|value| !value.trim().is_empty())
                    }))
                    // A script reads the envelope; an agent host's model reads text.
                    .with_structured_output(structured_output);
                if let Some(label) = &peer_cfg.peer_label {
                    server = server.with_peer_label(label);
                }
                server
            }
        } else {
            tracing::info!("Starting with in-memory store");
            let mut server = KaijutsuMcp::new();
            if let Some(label) = &peer_cfg.peer_label {
                server = server.with_peer_label(label);
            }
            server
        };

        let socket_path = args.hook_socket.clone().or_else(default_socket_path);
        let owns_socket = Arc::new(AtomicBool::new(false));
        // Filled in by `start_behind_handshake` once the hook listener
        // exists, so `run_serve` can archive through it once stdio actually
        // closes — see `HookListener::archive_if_session_ended`. `None`
        // until then (and stays `None` if the hook socket is disabled).
        let hook_listener: Arc<Mutex<Option<Arc<HookListener>>>> = Arc::new(Mutex::new(None));

        // The hook socket starts behind the MCP handshake, never before it: a
        // host gives a stdio server a short window to answer its first
        // message, and a hook socket a predecessor still holds may not spend it.
        // Pinned sessions (`--session` / `KAIJUTSU_SESSION`) skip the default
        // PPID socket unless `--hook-socket` was explicitly requested.
        let startup = if should_bind_hook_socket(pinned_session, args.hook_socket.as_deref()) {
            Some(tokio::task::spawn_local(start_hook_socket(
                mcp.clone(),
                socket_path.clone(),
                Arc::clone(&owns_socket),
                Arc::clone(&hook_listener),
            )))
        } else {
            tracing::info!("Session pinned via --session/KAIJUTSU_SESSION; skipping default hook socket");
            None
        };

        let service = mcp
            .serve(stdio())
            .await
            .inspect_err(|e| {
                tracing::error!("MCP server error: {:?}", e);
            })?;

        tracing::info!("kaijutsu-mcp server ready");

        // Wait for the service to complete
        service.waiting().await?;
        if let Some(startup) = startup {
            startup.abort();
        }

        // Stdio just closed — the one signal that the hosting session is
        // really gone, not merely a `session.end` hook event (which can fire
        // while the process keeps running). Archive whatever `session.end`
        // was recorded and never cleared; see
        // `HookListener::archive_if_session_ended`.
        if let Some(listener) = hook_listener.lock().ok().and_then(|g| g.clone()) {
            listener.finish_mirrors().await;
            listener.archive_if_session_ended().await;
        }

        // Cleanup socket on exit — ONLY if this process is the one that
        // bound it. Unlinking unconditionally deletes whatever now lives at
        // this shared PPID-derived path, including a successor process's live
        // socket if one bound it after we lost our own liveness check race —
        // see `HookListener::bind_socket`.
        if owns_socket.load(Ordering::SeqCst)
            && let Some(socket_path) = &socket_path
        {
            let _ = tokio::fs::remove_file(socket_path).await;
        }

        tracing::info!("kaijutsu-mcp server shutting down");
        Ok(())
    }).await
}

/// Bind the hook socket and serve it. `None` when the socket is disabled or
/// another live listener owns its path.
async fn start_hook_socket(
    mcp: KaijutsuMcp,
    socket_path: Option<PathBuf>,
    owns_socket: Arc<AtomicBool>,
    hook_listener_slot: Arc<Mutex<Option<Arc<HookListener>>>>,
) {
    let Some(socket_path) = socket_path else {
        tracing::warn!("$XDG_RUNTIME_DIR not set — hook socket disabled. Set --hook-socket explicitly to enable.");
        return;
    };

    // Sweep other processes' abandoned sockets before binding ours —
    // an unclean exit leaves the socket special file behind forever
    // (nothing unlinks it), and they accumulate in the runtime dir.
    if let Some(dir) = socket_path.parent() {
        let removed = sweep_stale_sockets(dir, &socket_path).await;
        tracing::info!(removed, dir = %dir.display(), "Stale hook socket sweep complete");
    }

    // `bind_socket` refuses (rather than silently steals) a path a live
    // listener still owns; `owns_socket` records whether this process bound
    // it, the one condition under which cleanup on exit may unlink it.
    let unix_listener = match HookListener::bind_socket(&socket_path).await {
        Ok(unix_listener) => unix_listener,
        Err(e) => {
            tracing::error!(
                path = %socket_path.display(),
                "Failed to bind hook socket: {e} — continuing without a hook socket \
                 rather than share another listener's endpoint"
            );
            return;
        }
    };
    owns_socket.store(true, Ordering::SeqCst);

    let listener = match mcp.backend() {
        kaijutsu_mcp::Backend::Local(store) => {
            // Local mode: hooks write to the same in-memory store
            let doc_ids = store.list_ids();
            let ctx_id = doc_ids.first()
                .copied()
                .unwrap_or_else(kaijutsu_types::ContextId::new);
            Arc::new(
                HookListener::local(store.clone(), ctx_id)
                    .with_subscriptions(mcp.subscriptions().clone()),
            )
        }
        kaijutsu_mcp::Backend::Remote(remote) => Arc::new(HookListener::remote(
            remote.clone(),
            Arc::clone(mcp.session_id_arc()),
            Arc::clone(mcp.agent_name_arc()),
        )),
    };

    // Publish before spawning `serve` — `run_serve` reads this slot only
    // after `service.waiting()` returns (process shutdown), so there is no
    // race with a hook event that needs it sooner.
    if let Ok(mut slot) = hook_listener_slot.lock() {
        *slot = Some(Arc::clone(&listener));
    }

    let serving = Arc::clone(&listener);
    tokio::spawn(async move {
        if let Err(e) = serving.serve(unix_listener).await {
            tracing::error!("Hook listener error: {e}");
        }
    });

    tracing::info!(socket = %socket_path.display(), "Hook socket started");
}

/// One-shot hook client: reads stdin, sends to socket, prints response.
/// Fail-open: exits 0 if socket is unreachable, if the listener does not
/// answer within `tiers::HOOK_CLIENT`, or if
/// anything about the input/resolution is ambiguous.
async fn run_hook_client(args: HookArgs) -> Result<()> {
    use tokio::io::AsyncReadExt;

    // Read event JSON from stdin
    let mut input = String::new();
    tokio::io::stdin().read_to_string(&mut input).await?;
    let input = input.trim();

    if input.is_empty() {
        // Nothing to do — fail open
        return Ok(());
    }

    let native: serde_json::Value = match serde_json::from_str(input) {
        Ok(value) => value,
        Err(_) => return Ok(()),
    };
    let native_event = match args.source {
        Some(NativeHookSource::Antigravity) => native.as_object().and_then(kaijutsu_mcp::hook_adapter::antigravity_event_name),
        _ => native.get("hook_event_name").and_then(|v| v.as_str()),
    }.map(String::from);
    let normalized = match args.source {
        Some(NativeHookSource::Claude) => kaijutsu_mcp::hook_adapter::HookSource::Claude.adapt(native),
        Some(NativeHookSource::Codex) => kaijutsu_mcp::hook_adapter::HookSource::Codex.adapt(native),
        Some(NativeHookSource::Antigravity) => {
            kaijutsu_mcp::hook_adapter::HookSource::Antigravity.adapt(native)
        }
        None => serde_json::from_value(native).ok(),
    };
    let Some(event) = normalized else {
        tracing::debug!("Hook stdin is not valid JSON, failing open");
        return Ok(());
    };
    let compact = serde_json::to_string(&event)?;

    if args.dry_run {
        print!("{compact}");
        return Ok(());
    }

    // Deliver to this host's hook socket.
    // One deadline covers send and reply, held under the host's hook timeout.
    let deadline = tiers::HOOK_CLIENT;
    let socket_path = args.socket.clone().or_else(|| hook_client_socket_path(None));
    let Some(socket_path) = socket_path else {
        tracing::debug!("No hook socket for this host, failing open");
        return Ok(());
    };
    let sent = match tokio::time::timeout(deadline, send_hook_event(&socket_path, &compact)).await {
        Ok(sent) => sent,
        Err(_) => {
            eprintln!("kaijutsu: hook listener did not answer within {deadline:?}; not blocking");
            return Ok(());
        }
    };

    // Fail open on any send error
    match sent {
        Ok(Some(response)) => {
            let response = response.trim();
            // The listener answers a request it refused (unknown event,
            // oversize line, invalid JSON) with `{"error": ...}`. Report it on
            // stderr and exit 0: stdout would be injected into the agent's
            // context, and a nonzero exit would block the user's action.
            if let Some(error) = serde_json::from_str::<serde_json::Value>(response)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
            {
                eprintln!("kaijutsu: hook listener refused the event: {error}");
                return Ok(());
            }
            if !response.is_empty() {
                // Check if the response indicates deny
                if let Ok(parsed) =
                    serde_json::from_str::<kaijutsu_mcp::hook_types::HookResponse>(response)
                {
                    if parsed.is_deny() {
                        eprintln!("{}", parsed.reason.as_deref().unwrap_or("blocked by kaijutsu"));
                        std::process::exit(2);
                    }
                    if let (Some(source), Some(native_event)) = (args.source, native_event.as_deref()) {
                        let source = match source {
                            NativeHookSource::Claude => kaijutsu_mcp::hook_adapter::HookSource::Claude,
                            NativeHookSource::Codex => kaijutsu_mcp::hook_adapter::HookSource::Codex,
                            NativeHookSource::Antigravity => {
                                kaijutsu_mcp::hook_adapter::HookSource::Antigravity
                            }
                        };
                        if let Some(output) = source.response(native_event, &parsed) { print!("{output}"); }
                    } else { print!("{response}"); }
                } else {
                    print!("{response}");
                }
            }
        }
        Ok(None) => {
            // Socket doesn't exist — fail open
            tracing::debug!(path = %socket_path.display(), "Hook socket not found, failing open");
        }
        Err(e) => {
            // Connection error — fail open
            tracing::debug!("Hook socket error: {e}, failing open");
        }
    }

    Ok(())
}

/// Whether `run_serve` should bind a hook listener socket.
///
/// When a session is explicitly pinned via `--session` or `KAIJUTSU_SESSION`,
/// the caller (a script or an ACP sidecar) owns session identity and mirroring
/// directly, so the default PPID hook socket is skipped unless `--hook-socket`
/// was explicitly requested.
fn should_bind_hook_socket(pinned_session: bool, explicit_hook_socket: Option<&Path>) -> bool {
    explicit_hook_socket.is_some() || !pinned_session
}

fn managed_env_text(name: &str) -> Result<Option<String>> {
    std::env::var_os(name).map(|value| {
        let value = value.into_string().map_err(|_| anyhow::anyhow!("{name} must be UTF-8"))?;
        anyhow::ensure!(!value.trim().is_empty(), "{name} must not be empty");
        Ok(value)
    }).transpose()
}

fn full_context_id(value: &str) -> Option<ContextId> {
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    ContextId::parse(value).ok()
}

fn managed_session(args: &ServeArgs) -> Result<Option<ManagedSession>> {
    let Some(context) = managed_env_text(SIDECAR_CONTEXT_ENV)? else { return Ok(None) };
    anyhow::ensure!(args.connect, "Managed sidecar MCP requires --connect");
    anyhow::ensure!(args.hook_socket.is_none(), "Managed sidecar MCP does not use --hook-socket");
    anyhow::ensure!(args.peer.is_none(), "Managed sidecar MCP does not use --peer");

    let context = full_context_id(&context)
        .ok_or_else(|| anyhow::anyhow!("{SIDECAR_CONTEXT_ENV} must be a full 32-hex context ID"))?;
    let parent = managed_env_text("KAIJUTSU_PARENT")?.as_deref().and_then(full_context_id)
        .ok_or_else(|| anyhow::anyhow!("Managed sidecar MCP requires a full 32-hex KAIJUTSU_PARENT"))?;
    let agent = managed_env_text("KAIJUTSU_AGENT")?
        .ok_or_else(|| anyhow::anyhow!("Managed sidecar MCP requires KAIJUTSU_AGENT"))?;
    let session = managed_env_text("KAIJUTSU_SESSION")?
        .ok_or_else(|| anyhow::anyhow!("Managed sidecar MCP requires KAIJUTSU_SESSION"))?;
    let character = managed_env_text("KAIJUTSU_CHARACTER")?;

    for (name, flag, pinned) in [
        ("--agent", args.agent.as_deref(), Some(agent.as_str())),
        ("--session", args.session.as_deref(), Some(session.as_str())),
        ("--character", args.character.as_deref(), character.as_deref()),
    ] {
        anyhow::ensure!(flag.is_none() || flag == pinned, "{name} conflicts with the managed sidecar session");
    }
    if let Some(flag) = args.parent.as_deref() {
        anyhow::ensure!(full_context_id(flag) == Some(parent), "--parent conflicts with the managed sidecar session");
    }
    Ok(Some(ManagedSession { context, parent, agent, session }))
}

fn unmanaged_peer_config(args: &ServeArgs) -> Result<PeerConfig> {
    let origin_kernel_env = std::env::var("KAIJUTSU_ORIGIN_KERNEL").ok();
    let origin_kernel = origin_kernel_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_session = args
        .session
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from)
        .or_else(|| {
            std::env::var("KAIJUTSU_SESSION")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        });
    let env_agent = std::env::var("KAIJUTSU_AGENT").ok();
    let explicit_agent = resolve_explicit_agent(args.agent.as_deref(), env_agent.as_deref());
    resolve_peer_config(args.peer.as_deref(), origin_kernel, raw_session, explicit_agent)
}

/// Default agent host name used when `--peer '<label>'` is passed.
const PEER_AGENT_NAME: &str = "kaijutsu-peer";

/// Resolved session, agent, and peer-label defaults for `run_serve`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PeerConfig {
    peer_label: Option<String>,
    session: Option<String>,
    agent: Option<String>,
}

/// Apply `--peer '<label>'` defaults on top of explicit `--session` / `--agent`
/// values. Rejects an empty `--peer` label loudly.
fn resolve_peer_config(
    peer: Option<&str>,
    origin_kernel: Option<&str>,
    explicit_session: Option<String>,
    explicit_agent: Option<&str>,
) -> Result<PeerConfig> {
    let Some(raw_peer) = peer else {
        return Ok(PeerConfig {
            peer_label: None,
            session: explicit_session,
            agent: explicit_agent.map(String::from),
        });
    };
    let label = raw_peer.trim();
    if label.is_empty()
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        anyhow::bail!(
            "--peer label '{raw_peer}' is invalid; use non-empty ASCII letters, digits, '-', or '_'"
        );
    }
    let origin = origin_kernel
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("mcp-peer");
    let session = explicit_session.unwrap_or_else(|| format!("{origin}:{label}"));
    let agent = explicit_agent.unwrap_or(PEER_AGENT_NAME).to_string();
    Ok(PeerConfig {
        peer_label: Some(label.to_string()),
        session: Some(session),
        agent: Some(agent),
    })
}

/// Pick the explicit agent host from `--agent`, falling back to a non-empty
/// `KAIJUTSU_AGENT`. Whitespace-only values count as unset.
fn resolve_explicit_agent<'a>(flag: Option<&'a str>, env: Option<&'a str>) -> Option<&'a str> {
    flag.filter(|value| !value.trim().is_empty())
        .or_else(|| env.filter(|value| !value.trim().is_empty()))
}

/// Resolve `(agent_name, structured_output)` for `KaijutsuMcp::connect`.
/// With `--session`, the default agent is `script` (which receives structured
/// envelopes); naming any other agent returns model-facing text. Without
/// `--session`, the detected hosting agent is used with text output.
fn resolve_session_agent<'a>(
    session: Option<&str>,
    explicit_agent: Option<&'a str>,
    detected_agent_name: Option<&'a str>,
) -> (Option<&'a str>, bool) {
    if session.is_some() {
        let agent = explicit_agent.filter(|value| !value.trim().is_empty()).or(Some("script"));
        let structured_output = agent == Some("script");
        (agent, structured_output)
    } else {
        (detected_agent_name, false)
    }
}

/// Basenames `ssh` itself tries automatically when no `-i` is given — the
/// files a human's own login almost certainly uses. A `--key-file` naming
/// one of these under the user's `~/.ssh` is a personal key pressed into
/// service for the bridge, not a key minted for a model character.
const DEFAULT_PERSONAL_KEY_BASENAMES: &[&str] = &[
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_ed25519_sk",
    "id_ecdsa_sk",
];

/// True when `path` names one of [`DEFAULT_PERSONAL_KEY_BASENAMES`] (with or
/// without a trailing `.pub`) directly inside `ssh_dir` — pure so the
/// decision is testable without touching `$HOME` or the filesystem.
fn is_default_personal_key_path(path: &Path, ssh_dir: &Path) -> bool {
    if path.parent() != Some(ssh_dir) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name.strip_suffix(".pub").unwrap_or(name);
    DEFAULT_PERSONAL_KEY_BASENAMES.contains(&name)
}

/// Decide whether this `KeySource` probably authenticates as the human
/// rather than a bridge-specific identity, and if so, the one-line warning
/// to log. Pure: `ssh_dir` (typically `~/.ssh`) is passed in rather than read
/// from the environment, so the decision is testable in isolation.
///
/// Warns for the default `KeySource::Agent` (tries every key the agent
/// holds — lands as whichever principal owns the first one accepted) and for
/// `KeySource::File` naming a default personal key path. Never warns for
/// `KeySource::AgentKey` (one fingerprint, named on purpose) or a
/// `KeySource::File` outside the default-personal-key set.
fn personal_key_warning(key_source: &KeySource, ssh_dir: Option<&Path>) -> Option<String> {
    match key_source {
        KeySource::Agent => Some(
            "connecting with whatever key the SSH agent offers first; the bridge will act \
             as that principal — set KAIJUTSU_KEY_FINGERPRINT or --key-file to a \
             per-character key (docs/character.md, \"The bridge identity\")"
                .to_string(),
        ),
        KeySource::File { path, .. } => {
            let ssh_dir = ssh_dir?;
            is_default_personal_key_path(path, ssh_dir).then(|| {
                format!(
                    "--key-file (or KAIJUTSU_KEY_FILE) names {}, which looks like your \
                     personal SSH key; the bridge will act as you — point it at a \
                     per-character key instead (docs/character.md, \"The bridge identity\")",
                    path.display()
                )
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- command line --

    #[test]
    fn connect_is_declared_once_so_it_cannot_be_read_from_the_wrong_field() {
        // `--connect` with no subcommand is what both live MCP configs pass.
        let cli = Cli::try_parse_from(["kaijutsu-mcp", "--connect"]).expect("bare --connect parses");
        assert!(cli.serve.connect, "the flag must reach the field run_serve reads");
        assert!(cli.command.is_none(), "no subcommand means serve");
    }

    /// `--connect serve` used to set the top-level copy of the flag while
    /// `run_serve` read the subcommand's own — so it ran local and answered
    /// "requires --connect" to a caller that had passed exactly that. With one
    /// declaration the same input is a parse error instead of a wrong mode.
    #[test]
    fn the_old_silently_local_invocation_is_now_a_parse_error() {
        let err = Cli::try_parse_from(["kaijutsu-mcp", "--connect", "serve"])
            .expect_err("`serve` is not a subcommand any more");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::InvalidSubcommand,
            "an unrecognized positional must be refused, never absorbed"
        );
    }

    /// A bench or CI kernel mints a fresh host key each boot. Without this
    /// flag the client learns it by TOFU and writes the operator's real
    /// `~/.ssh/known_hosts`, and the next boot on the same port fails with a
    /// host-key mismatch. `kaijutsu-acp` has had the escape hatch; this is
    /// the same one, spelled the same way.
    #[test]
    fn insecure_reaches_the_field_run_serve_reads() {
        let cli = Cli::try_parse_from(["kaijutsu-mcp", "--connect", "--insecure"])
            .expect("--insecure parses alongside --connect");
        assert!(cli.serve.host_key.insecure, "the flag must reach the field run_serve reads");
        assert_eq!(
            cli.serve.host_key.host_key_policy().unwrap(),
            kaijutsu_client::HostKeyPolicy::AcceptAny
        );
    }

    #[test]
    fn known_hosts_verification_is_on_unless_asked_otherwise() {
        let cli = Cli::try_parse_from(["kaijutsu-mcp", "--connect"]).expect("bare --connect parses");
        assert!(!cli.serve.host_key.insecure, "skipping verification must be opt-in");
        assert_eq!(
            cli.serve.host_key.host_key_policy().unwrap(),
            kaijutsu_client::HostKeyPolicy::DefaultKnownHosts
        );
    }

    #[test]
    fn pin_host_key_and_known_hosts_parse_and_refuse_conflicts() {
        const VALID_PIN: &str = "SHA256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";
        const LOWER_PIN: &str = "sha256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";

        let pinned = Cli::try_parse_from([
            "kaijutsu-mcp",
            "--connect",
            "--pin-host-key",
            LOWER_PIN,
        ])
        .expect("--pin-host-key parses");
        assert_eq!(
            pinned.serve.host_key.host_key_policy().unwrap(),
            kaijutsu_client::HostKeyPolicy::PinnedFingerprint(VALID_PIN.into())
        );

        let kh = Cli::try_parse_from([
            "kaijutsu-mcp",
            "--connect",
            "--known-hosts",
            "/work/peer_known_hosts",
        ])
        .expect("--known-hosts parses");
        assert_eq!(
            kh.serve.host_key.host_key_policy().unwrap(),
            kaijutsu_client::HostKeyPolicy::KnownHostsFile(PathBuf::from("/work/peer_known_hosts"))
        );

        assert!(
            Cli::try_parse_from([
                "kaijutsu-mcp",
                "--connect",
                "--insecure",
                "--pin-host-key",
                VALID_PIN,
            ])
            .is_err(),
            "--insecure and --pin-host-key must conflict"
        );
        assert!(
            Cli::try_parse_from([
                "kaijutsu-mcp",
                "--connect",
                "--pin-host-key",
                VALID_PIN,
                "--known-hosts",
                "/work/kh",
            ])
            .is_err(),
            "--pin-host-key and --known-hosts must conflict"
        );
    }

    #[test]
    fn peer_flag_sets_deterministic_agent_session_and_model_text_output() {
        let cli = Cli::try_parse_from(["kaijutsu-mcp", "--connect", "--peer", "beta"])
            .expect("--peer parses");
        assert_eq!(cli.serve.peer.as_deref(), Some("beta"));

        let resolved = resolve_peer_config(cli.serve.peer.as_deref(), Some("alpha"), None, None)
            .expect("resolve peer");
        assert_eq!(resolved.peer_label.as_deref(), Some("beta"));
        assert_eq!(resolved.session.as_deref(), Some("alpha:beta"));
        assert_eq!(resolved.agent.as_deref(), Some("kaijutsu-peer"));
        let (agent, structured) = resolve_session_agent(
            resolved.session.as_deref(),
            resolved.agent.as_deref(),
            None,
        );
        assert_eq!(agent, Some("kaijutsu-peer"));
        assert!(!structured, "--peer must serve model-facing text, not script JSON");

        // Without origin kernel, falls back to mcp-peer:<label>.
        let fallback = resolve_peer_config(Some("beta_2"), None, None, None).unwrap();
        assert_eq!(fallback.session.as_deref(), Some("mcp-peer:beta_2"));

        // Empty or invalid --peer label fails loudly.
        for bad in ["   ", "beta:bad", "beta/slash", "beta space"] {
            assert!(
                resolve_peer_config(Some(bad), None, None, None).is_err(),
                "expected invalid --peer label {bad:?} to fail"
            );
        }
    }

    #[test]
    fn pinned_session_skips_default_hook_socket() {
        assert!(should_bind_hook_socket(false, None));
        assert!(!should_bind_hook_socket(true, None));
        assert!(should_bind_hook_socket(true, Some(Path::new("/tmp/h.sock"))));
    }

    #[test]
    fn session_agent_resolution_handles_default_flag_env_and_detected_host() {
        assert_eq!(resolve_session_agent(Some("s1"), None, Some("claude-code")), (Some("script"), true));
        assert_eq!(resolve_session_agent(Some("s1"), Some("agy-acp"), Some("claude-code")), (Some("agy-acp"), false));
        assert_eq!(resolve_session_agent(Some("s1"), Some("script"), None), (Some("script"), true));
        assert_eq!(resolve_session_agent(Some("s1"), Some("   "), None), (Some("script"), true));
        assert_eq!(resolve_session_agent(None, Some("agy-acp"), Some("claude-code")), (Some("claude-code"), false));
        assert_eq!(resolve_session_agent(None, None, None), (None, false));
    }

    #[test]
    fn explicit_agent_prefers_flag_over_env_and_ignores_blanks() {
        assert_eq!(resolve_explicit_agent(Some("agy-acp"), Some("env-agent")), Some("agy-acp"));
        assert_eq!(resolve_explicit_agent(None, Some("agy-acp")), Some("agy-acp"));
        assert_eq!(resolve_explicit_agent(Some("  "), Some("agy-acp")), Some("agy-acp"));
        assert_eq!(resolve_explicit_agent(None, Some("")), None);
        assert_eq!(resolve_explicit_agent(None, None), None);
    }

    #[test]
    fn agent_flag_parses_with_session_and_defaults_to_none() {
        let with_agent = Cli::try_parse_from(["kaijutsu-mcp", "--connect", "--session", "s1", "--agent", "agy-acp"])
            .expect("--agent parses alongside --session");
        assert_eq!(with_agent.serve.session.as_deref(), Some("s1"));
        assert_eq!(with_agent.serve.agent.as_deref(), Some("agy-acp"));
        assert_eq!(
            resolve_session_agent(
                with_agent.serve.session.as_deref(),
                resolve_explicit_agent(with_agent.serve.agent.as_deref(), None),
                None,
            ),
            (Some("agy-acp"), false),
        );

        let without_agent = Cli::try_parse_from(["kaijutsu-mcp", "--connect", "--session", "s1"])
            .expect("--session parses without --agent");
        assert_eq!(without_agent.serve.agent, None);
        assert_eq!(
            resolve_session_agent(
                without_agent.serve.session.as_deref(),
                resolve_explicit_agent(without_agent.serve.agent.as_deref(), Some("agy-acp")),
                None,
            ),
            (Some("agy-acp"), false),
        );
    }

    // -- is_default_personal_key_path / personal_key_warning --

    #[test]
    fn default_personal_key_basenames_under_ssh_dir_match() {
        let ssh_dir = Path::new("/home/ann/.ssh");
        for name in DEFAULT_PERSONAL_KEY_BASENAMES {
            assert!(
                is_default_personal_key_path(&ssh_dir.join(name), ssh_dir),
                "{name} should match"
            );
            // The .pub half of the pair is the same personal identity.
            assert!(
                is_default_personal_key_path(&ssh_dir.join(format!("{name}.pub")), ssh_dir),
                "{name}.pub should match"
            );
        }
    }

    #[test]
    fn a_custom_named_key_under_ssh_dir_does_not_match() {
        let ssh_dir = Path::new("/home/ann/.ssh");
        assert!(!is_default_personal_key_path(
            &ssh_dir.join("kaijutsu-lead"),
            ssh_dir
        ));
    }

    #[test]
    fn a_default_named_key_outside_ssh_dir_does_not_match() {
        // Same basename, wrong directory — a project-local key someone
        // happened to name id_ed25519 is not the user's personal identity.
        let ssh_dir = Path::new("/home/ann/.ssh");
        assert!(!is_default_personal_key_path(
            Path::new("/home/ann/src/kaijutsu/id_ed25519"),
            ssh_dir
        ));
    }

    #[test]
    fn agent_source_always_warns() {
        let warning = personal_key_warning(&KeySource::Agent, Some(Path::new("/home/ann/.ssh")))
            .expect("Agent must warn");
        assert!(warning.contains("KAIJUTSU_KEY_FINGERPRINT"));
        assert!(warning.contains("--key-file"));
        assert!(warning.contains("docs/character.md"));
    }

    #[test]
    fn agent_key_by_fingerprint_never_warns() {
        let source = KeySource::agent_key("SHA256:abc");
        assert!(personal_key_warning(&source, Some(Path::new("/home/ann/.ssh"))).is_none());
    }

    #[test]
    fn default_personal_key_file_warns_and_names_the_path() {
        let source = KeySource::from_file("/home/ann/.ssh/id_ed25519");
        let warning = personal_key_warning(&source, Some(Path::new("/home/ann/.ssh")))
            .expect("a default personal key file must warn");
        assert!(warning.contains("/home/ann/.ssh/id_ed25519"));
        assert!(warning.contains("--key-file"));
        assert!(warning.contains("KAIJUTSU_KEY_FILE"));
        assert!(warning.contains("docs/character.md"));
    }

    #[test]
    fn a_named_character_key_file_never_warns() {
        let source = KeySource::from_file("/home/ann/.ssh/kaijutsu-lead");
        assert!(personal_key_warning(&source, Some(Path::new("/home/ann/.ssh"))).is_none());
    }

    #[test]
    fn key_file_warning_is_silent_when_ssh_dir_is_unknown() {
        // No $HOME resolved — cannot judge "under ~/.ssh", so stay quiet
        // rather than guess.
        let source = KeySource::from_file("/home/ann/.ssh/id_ed25519");
        assert!(personal_key_warning(&source, None).is_none());
    }
}
