//! `kaijutsu-acp` binary — ACP v1 over stdio, kernel over SSH.
//!
//! ```bash
//! # against a kaijutsu-server on localhost:2222
//! kaijutsu-acp --connect
//!
//! # against another host
//! kaijutsu-acp --connect --host kernel.example --port 2222
//! ```
//!
//! An ACP client launches this as a subprocess and speaks JSON-RPC 2.0 on its
//! stdin/stdout. **stdout is the wire** — every diagnostic goes to stderr.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt};

use kaijutsu_acp::bridge::KernelBridge;
use kaijutsu_acp::sidecar::{SidecarArgs, run_sidecar};
use kaijutsu_acp::{AcpBridge, serve_stdio};
use kaijutsu_client::{HostKeyArgs, KeyArgs, KeySource, SshConfig};

#[derive(Parser, Debug)]
#[command(name = "kaijutsu-acp")]
#[command(about = "Agent Client Protocol (v1) bridge and sidecar for the kaijutsu kernel")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    bridge: BridgeArgs,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run a 1:1 managed ACP sidecar driving a stock coding agent for one Kaijutsu context.
    Sidecar(SidecarArgs),
}

#[derive(Args, Debug)]
struct BridgeArgs {
    /// Connect to kaijutsu-server via SSH (agent auth unless `--key-file` or `--key-fingerprint` is given).
    #[arg(short, long)]
    connect: bool,

    /// SSH host.
    #[arg(long, default_value = "localhost")]
    host: String,

    /// SSH port.
    #[arg(long, default_value_t = 2222)]
    port: u16,

    /// SSH username (defaults to the local user).
    #[arg(long)]
    user: Option<String>,

    #[command(flatten)]
    host_key: HostKeyArgs,

    #[command(flatten)]
    key: KeyArgs,

    /// Character that performs each new ACP context (e.g. `coder`).
    /// Defaults to this connection's own character; root/human keys must name one.
    #[arg(long)]
    character: Option<String>,

    /// The context, by label or id, that new sessions are created under.
    /// Default: the kernel's only live root context. With several root
    /// contexts and no parent named, `session/new` fails and lists them.
    #[arg(long)]
    parent: Option<String>,

    /// Deprecated compatibility flag. ACP lifecycle requests supply the
    /// authoritative cwd; this value is accepted but never used as fallback.
    #[arg(long)]
    cwd: Option<PathBuf>,

    /// Seconds to wait for the kernel connection before giving up.
    ///
    /// The actor retries a failed handshake forever with backoff, so without a
    /// bound the bridge would hang instead of telling anyone why.
    #[arg(long, default_value_t = 30)]
    connect_timeout: u64,
}

fn main() -> Result<()> {
    // stderr only — stdout carries the ACP protocol.
    let filter = EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into());
    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr).with_ansi(false));

    let _otel_guard = kaijutsu_telemetry::init_subscriber(registry, "kaijutsu-acp");

    let cli = Cli::parse();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // Cap'n Proto RPC types are !Send, so the actor spawn must happen inside a
    // LocalSet — and the LocalSet must outlive the whole session, not just the
    // connect. Same shape as kaijutsu-mcp's `run_serve`.
    let local = tokio::task::LocalSet::new();
    runtime.block_on(async move {
        let result = local.run_until(async move { run(cli).await }).await;
        // Drop `local` inside block_on so russh ChannelStream teardown still has an active Tokio reactor.
        drop(local);
        result
    })
}

/// Basenames `ssh` itself tries automatically when no `-i` is given — the
/// files a human's own login almost certainly uses. A `--key-file` naming one
/// of these under the user's `~/.ssh` is a personal key pressed into service
/// for the bridge, not a key minted for a model character.
const DEFAULT_PERSONAL_KEY_BASENAMES: &[&str] = &[
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_ed25519_sk",
    "id_ecdsa_sk",
];

/// True when `path` names one of [`DEFAULT_PERSONAL_KEY_BASENAMES`] (with or
/// without a trailing `.pub`) directly inside `ssh_dir` — pure, so the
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

/// Decide whether this `KeySource` probably authenticates as the human rather
/// than a bridge-specific identity, and if so, the one-line warning to log.
/// Pure: `ssh_dir` (typically `~/.ssh`) is passed in rather than read from the
/// environment, so the decision is testable in isolation.
///
/// Warns for the default `KeySource::Agent` (tries every key the agent holds —
/// lands as whichever principal owns the first one accepted) and for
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

/// `~/.ssh`, for [`personal_key_warning`]. `None` when `HOME` is unset, which
/// makes the warning silent rather than guessing at a path.
fn ssh_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ssh"))
}

async fn run(cli: Cli) -> Result<()> {
    if let Some(Command::Sidecar(args)) = cli.command {
        return run_sidecar(args).await;
    }
    let cli = cli.bridge;
    if !cli.connect {
        anyhow::bail!(
            "kaijutsu-acp requires --connect: there is no embedded kernel mode. \
             Start kaijutsu-server and pass --connect [--host H] [--port P]."
        );
    }
    if let Some(cwd) = &cli.cwd {
        tracing::warn!(
            cwd = %cwd.display(),
            "--cwd is deprecated and ignored; ACP session cwd is authoritative"
        );
    }

    let key_source = cli.key.key_source()?;
    let host_key_policy = cli.host_key.host_key_policy()?;
    // stderr, never stdout: stdout is the ACP wire.
    if let Some(warning) = personal_key_warning(&key_source, ssh_dir().as_deref()) {
        tracing::warn!("{warning}");
    }

    let config = SshConfig {
        host: cli.host.clone(),
        port: cli.port,
        username: cli.user.clone().unwrap_or_else(whoami::username),
        key_source,
        host_key_policy,
    };

    tracing::info!(
        host = %config.host,
        port = config.port,
        user = %config.username,
        character = ?cli.character,
        "kaijutsu-acp starting"
    );

    let kernel = KernelBridge::connect(
        config,
        cli.character,
        cli.parent,
        std::time::Duration::from_secs(cli.connect_timeout),
    )
    .await?;
    let bridge = Arc::new(AcpBridge::new(kernel));

    tracing::info!("serving ACP v1 on stdio");
    serve_stdio(bridge)
        .await
        .map_err(|e| anyhow::anyhow!("acp connection ended: {e:?}"))?;
    tracing::info!("client disconnected");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_agent_source_warns_about_acting_as_the_human() {
        let warning = personal_key_warning(&KeySource::Agent, Some(Path::new("/home/ann/.ssh")))
            .expect("the agent default must warn");
        assert!(warning.contains("KAIJUTSU_KEY_FINGERPRINT"), "{warning}");
    }

    #[test]
    fn a_named_agent_fingerprint_never_warns() {
        let source = KeySource::agent_key("SHA256:abc");
        assert!(personal_key_warning(&source, Some(Path::new("/home/ann/.ssh"))).is_none());
    }

    #[test]
    fn a_default_personal_key_file_warns_and_names_the_path() {
        let source = KeySource::from_file("/home/ann/.ssh/id_ed25519");
        let warning = personal_key_warning(&source, Some(Path::new("/home/ann/.ssh")))
            .expect("a personal key must warn");
        assert!(warning.contains("/home/ann/.ssh/id_ed25519"), "{warning}");
    }

    #[test]
    fn a_named_character_key_file_never_warns() {
        let source = KeySource::from_file("/home/ann/.ssh/kaijutsu-lead");
        assert!(personal_key_warning(&source, Some(Path::new("/home/ann/.ssh"))).is_none());
    }

    #[test]
    fn key_file_warning_is_silent_when_the_ssh_dir_is_unknown() {
        let source = KeySource::from_file("/home/ann/.ssh/id_ed25519");
        assert!(personal_key_warning(&source, None).is_none());
    }

    #[test]
    fn host_key_pin_and_known_hosts_parse_and_refuse_conflicts_on_bridge_and_sidecar() {
        const VALID_PIN: &str = "SHA256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";
        const LOWER_PIN: &str = "sha256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";

        let bridge_pin = Cli::try_parse_from([
            "kaijutsu-acp",
            "--connect",
            "--pin-host-key",
            LOWER_PIN,
        ])
        .expect("bridge --pin-host-key parses");
        assert_eq!(
            bridge_pin.bridge.host_key.host_key_policy().unwrap(),
            kaijutsu_client::HostKeyPolicy::PinnedFingerprint(VALID_PIN.into())
        );

        let bridge_kh = Cli::try_parse_from([
            "kaijutsu-acp",
            "--connect",
            "--known-hosts",
            "/work/known_hosts",
        ])
        .expect("bridge --known-hosts parses");
        assert_eq!(
            bridge_kh.bridge.host_key.host_key_policy().unwrap(),
            kaijutsu_client::HostKeyPolicy::KnownHostsFile(PathBuf::from("/work/known_hosts"))
        );

        assert!(
            Cli::try_parse_from([
                "kaijutsu-acp",
                "--connect",
                "--insecure",
                "--pin-host-key",
                VALID_PIN,
            ])
            .is_err(),
            "conflicting bridge host-key flags must be refused"
        );

        let sidecar_pin = Cli::try_parse_from([
            "kaijutsu-acp",
            "sidecar",
            "--connect",
            "--pin-host-key",
            VALID_PIN,
        ])
        .expect("sidecar --pin-host-key parses");
        match sidecar_pin.command {
            Some(Command::Sidecar(s)) => {
                assert_eq!(
                    s.host_key.host_key_policy().unwrap(),
                    kaijutsu_client::HostKeyPolicy::PinnedFingerprint(VALID_PIN.into())
                );
            }
            other => panic!("expected Sidecar command, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from([
                "kaijutsu-acp",
                "sidecar",
                "--connect",
                "--pin-host-key",
                VALID_PIN,
                "--known-hosts",
                "/work/kh",
            ])
            .is_err(),
            "conflicting sidecar host-key flags must be refused"
        );
    }
}
