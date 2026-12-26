//! `kaijutsu-tui` binary — a ratatui client over the kernel.
//!
//! ```bash
//! # against a kaijutsu-server on localhost:2222
//! kaijutsu-tui
//!
//! # a named context on another host
//! kaijutsu-tui --host kernel.example --context kaijutsu
//! ```
//!
//! **stdout is the screen.** Diagnostics go to a log file under the
//! state directory when stderr is the terminal, since a line landing
//! mid-frame is a corrupted screen; a redirected stderr (`2>tui.log`) is
//! used as given, and `--log` names the file outright. The level is `warn`
//! unless `RUST_LOG` says otherwise.

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use kaijutsu_client::KeyArgs;
use kaijutsu_tui::entry::{TuiEntryMode, TuiLaunchOptions};

#[derive(Parser, Debug)]
#[command(name = "kaijutsu-tui")]
#[command(about = "Terminal client for the kaijutsu kernel")]
struct Cli {
    /// SSH host.
    #[arg(long, default_value = "localhost")]
    host: String,

    /// SSH port.
    #[arg(long, default_value_t = 2222)]
    port: u16,

    /// SSH username (defaults to the local user).
    #[arg(long)]
    user: Option<String>,

    /// Skip known_hosts verification (testing only).
    #[arg(long)]
    insecure: bool,

    #[command(flatten)]
    key: KeyArgs,

    /// Context to attach to, by id or label. Creates it when the label names
    /// nothing live, with this directory as its cwd when the kernel can see
    /// it. Without this, the context this client last viewed opens, else the
    /// live root console, else the highest-ranked live context.
    #[arg(long)]
    context: Option<String>,

    /// Parent, by label or id, for a context `--context` creates. Default:
    /// the kernel's only live root context.
    #[arg(long)]
    parent: Option<String>,

    /// The live character that performs a context `--context` creates: its
    /// rc directory and model shape the context. Default: this session's own
    /// character. A person's session (a root character's key) must pass
    /// this; without it the create refuses. `Ctrl+Z` contexts are always the
    /// person's own.
    #[arg(long)]
    character: Option<String>,

    /// Seconds to wait for the kernel connection before giving up.
    ///
    /// The actor retries a failed handshake forever with backoff, so without
    /// a bound the client would hang instead of saying why.
    #[arg(long, default_value_t = 30)]
    connect_timeout: u64,

    /// Where diagnostics go. Without this, a stderr that is not the
    /// terminal (a redirect or a pipe) is used as given, and a stderr that
    /// is the terminal sends them to `kaijutsu-tui/tui.log` under the state
    /// directory ($XDG_STATE_HOME or ~/.local/state), because stdout is the
    /// screen and a log line landing on it corrupts the frame.
    #[arg(long, value_name = "PATH")]
    log: Option<PathBuf>,

    /// Open the diff viewer on `kj diff <A> [B]` instead of the conversation.
    /// One path diffs disk against the kernel document that owns its text;
    /// two paths diff the two documents.
    #[arg(long, num_args = 1..=2, value_names = ["A", "B"])]
    diff: Option<Vec<String>>,

    /// Request the kitty keyboard protocol (`DISAMBIGUATE_ESCAPE_CODES`) on
    /// the alternate screen so lone `Esc` and `Ctrl+I` arrive distinctly.
    #[arg(long)]
    kitty_keyboard: bool,

    /// Force-enable Kitty graphics protocol (Unicode placeholders for inline
    /// ABC sheet music and the `Ctrl+A s` score viewer). Auto-enabled in plain
    /// Kitty and Ghostty when not inside `screen` or `tmux`.
    #[arg(long, conflicts_with = "no_kitty_graphics")]
    kitty_graphics: bool,

    /// Force-disable Kitty graphics protocol even in plain Kitty.
    #[arg(long)]
    no_kitty_graphics: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let log_sink = open_log_sink(log_file(cli.log.clone()))?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // Cap'n Proto RPC types are `!Send`, so the actor spawn must happen
    // inside a LocalSet, and the LocalSet must outlive the whole session.
    // OTel attaches inside `block_on` so tonic batch exporters see the reactor.
    let local = tokio::task::LocalSet::new();
    runtime.block_on(async move {
        let _otel_guard = init_tracing(log_sink);
        let result = local.run_until(async move { run(cli).await }).await;
        // `run_until` returns as soon as the inner future resolves — it does
        // not wait for the tasks the LocalSet still holds. Dropping `local`
        // here keeps russh's teardown on a thread that still has a reactor.
        drop(local);
        drop(_otel_guard);
        result
    })
}

/// The log file to write, or `None` for stderr: the `--log` path when
/// given, else the state-directory file when stderr is the terminal.
fn log_file(chosen: Option<PathBuf>) -> Option<PathBuf> {
    if chosen.is_some() {
        return chosen;
    }
    if !std::io::stderr().is_terminal() {
        return None;
    }
    let state = dirs::state_dir().or_else(dirs::cache_dir)?;
    Some(state.join("kaijutsu-tui").join("tui.log"))
}

/// Open any requested log file before taking the terminal screen, so an
/// unwritable path fails loudly upfront rather than falling back onto stdout.
fn open_log_sink(file: Option<PathBuf>) -> Result<Option<std::fs::File>> {
    let Some(path) = file else {
        return Ok(None);
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("create the log directory {}", dir.display()))?;
    }
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open the log file {}", path.display()))?;
    Ok(Some(opened))
}

/// Quiet by default: `warn` unless `RUST_LOG` says otherwise. Attaches
/// `kaijutsu_telemetry::try_otel_layer("kaijutsu-tui")` when OTel export is
/// enabled, degrading cleanly to local logging if exporter construction fails.
fn init_tracing(file: Option<std::fs::File>) -> Option<kaijutsu_telemetry::OtelGuard> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(tracing::Level::WARN.to_string()));
    let registry = tracing_subscriber::registry().with(filter);
    match (file, kaijutsu_telemetry::otel_enabled()) {
        (Some(file), true) => match kaijutsu_telemetry::try_otel_layer("kaijutsu-tui") {
            Ok((otel_layer, guard)) => {
                registry
                    .with(fmt::layer().with_writer(file).with_ansi(false))
                    .with(otel_layer)
                    .init();
                Some(guard)
            }
            Err(err) => {
                registry.with(fmt::layer().with_writer(file).with_ansi(false)).init();
                tracing::warn!(error = %err, "OpenTelemetry exporter setup failed; continuing without OTel export");
                None
            }
        },
        (Some(file), false) => {
            registry.with(fmt::layer().with_writer(file).with_ansi(false)).init();
            None
        }
        (None, true) => match kaijutsu_telemetry::try_otel_layer("kaijutsu-tui") {
            Ok((otel_layer, guard)) => {
                registry
                    .with(fmt::layer().with_writer(std::io::stderr).with_ansi(false))
                    .with(otel_layer)
                    .init();
                Some(guard)
            }
            Err(err) => {
                registry.with(fmt::layer().with_writer(std::io::stderr).with_ansi(false)).init();
                tracing::warn!(error = %err, "OpenTelemetry exporter setup failed; continuing without OTel export");
                None
            }
        },
        (None, false) => {
            registry.with(fmt::layer().with_writer(std::io::stderr).with_ansi(false)).init();
            None
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let kitty_graphics = if cli.kitty_graphics {
        Some(true)
    } else if cli.no_kitty_graphics {
        Some(false)
    } else {
        None
    };
    let opts = TuiLaunchOptions {
        mode: TuiEntryMode::LegacyDirect,
        intent: kaijutsu_tui::entry::ConsoleEntryIntent::Welcome,
        verified_target: None,
        host: Some(cli.host),
        port: cli.port,
        user: cli.user,
        insecure: cli.insecure,
        key: cli.key,
        context: cli.context,
        parent: cli.parent,
        character: cli.character,
        connect_timeout: std::time::Duration::from_secs(cli.connect_timeout),
        diff: cli.diff,
        kitty_keyboard: cli.kitty_keyboard,
        kitty_graphics,
    };
    kaijutsu_tui::entry::run_direct(opts).await
}
