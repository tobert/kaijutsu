use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use clap::Parser;
use futures::AsyncReadExt;
use kaijutsu_client::ssh::{HostKeyPolicy, KeySource, SshClient, SshConfig};
use kaijutsu_confinement::{ConfinementHandle, ConfinementMode, ExecLimits};
use kaijutsu_types::SSH_KAISHD_SUBSYSTEM;
use kaijutsu_types::kaishd::{
    Hello, KEEPALIVE_INTERVAL_SECS, KEEPALIVE_TIMEOUT_SECS, PROTOCOL_VERSION, Profile, valid_label,
    valid_provider_label,
};
use russh::keys::{HashAlg, PrivateKey, load_secret_key};
use tokio::time::timeout;
use tokio_util::compat::TokioAsyncReadCompatExt;

pub mod kaishd_capnp {
    include!(concat!(env!("OUT_DIR"), "/kaishd_capnp.rs"));
}

mod audit;
mod backend;
mod ops;
mod rpc;
mod workspace;

#[cfg(all(test, target_os = "linux"))]
mod tests;

use audit::Audit;
use ops::OpTable;
use rpc::{KaishdProviderImpl, kaishd_reader_options, write_hello};
use workspace::Workspace;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(about)]
struct Args {
    #[arg(long)]
    host: String,
    #[arg(long)]
    port: u16,
    #[arg(long, default_value = "kaishd")]
    username: String,
    /// Enrolled provider's unencrypted OpenSSH private key.
    #[arg(long)]
    key_file: PathBuf,
    /// Required OpenSSH SHA256:... host key fingerprint.
    #[arg(long)]
    server_fingerprint: String,
    #[arg(long)]
    workspace: String,
    #[arg(long)]
    generation: String,
    /// Local checkout exposed to the kernel.
    #[arg(long)]
    root: PathBuf,
    /// Optional operator-friendly provider label (e.g. `build/linux`).
    #[arg(long)]
    label: Option<String>,
    /// Execution profile (`read-only` or `exec`). `exec` requires cgroup v2 confinement
    /// unless `--allow-unconfined-exec` is explicitly set.
    #[arg(long, default_value = "read-only")]
    profile: String,
    /// Refuse Git reads even when the kernel admits them.
    #[arg(long)]
    deny_git: bool,
    /// Maximum concurrent kaish operations before returning Rejected(Busy).
    #[arg(long, default_value_t = 4)]
    max_concurrent_ops: u32,
    /// Confinement startup mode (`auto` or `required`).
    #[arg(long, default_value = "auto")]
    confinement: String,
    /// Explicitly allow `--profile exec` without delegated cgroup v2 confinement
    /// (for non-delegated dev hosts or loopback test fixtures).
    #[arg(long)]
    allow_unconfined_exec: bool,
    /// Optional path to the kernel's data directory. Under `--profile exec`
    /// (unless `--allow-unconfined-exec` is set), startup fails if the daemon
    /// can read `kernel.db`, `auth.db`, `host_key`, or `rc/*/authority.toml`
    /// there, or if `--root` overlaps that directory.
    #[arg(long)]
    kernel_data_dir: Option<PathBuf>,
    /// Hard memory cap (bytes) for the `exec/` cgroup leaf.
    #[arg(long)]
    exec_memory_max: Option<u64>,
    /// Throttle memory threshold (bytes) for the `exec/` cgroup leaf.
    #[arg(long)]
    exec_memory_high: Option<u64>,
    /// CPU weight for the `exec/` cgroup leaf.
    #[arg(long)]
    exec_cpu_weight: Option<u16>,
    /// PID limit for the `exec/` cgroup leaf.
    #[arg(long)]
    exec_pids_max: Option<u64>,
    /// Exit instead of reconnecting after the first connection ends.
    #[arg(long)]
    no_reconnect: bool,
}

enum SessionEnd {
    TransportLost,
    TerminalRefused,
    ConnectFailed(anyhow::Error),
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        valid_label(&args.workspace) && valid_label(&args.generation),
        "workspace and generation must each match [A-Za-z0-9_-]{{1,128}}"
    );
    if let Some(label) = &args.label {
        ensure!(
            valid_provider_label(label),
            "label must match [A-Za-z0-9_/-]{{1,128}} without leading/trailing `/` or `SHA256:`"
        );
    }
    ensure!(
        args.max_concurrent_ops >= 1,
        "max-concurrent-ops must be at least 1"
    );

    let profile = match args.profile.as_str() {
        "read-only" | "readonly" | "read_only" => Profile::ReadOnly,
        "exec" => Profile::Exec,
        other => anyhow::bail!("invalid --profile '{other}' (expected 'read-only' or 'exec')"),
    };

    // Wave 3 contract: admitting builds (`--profile exec`) requires operator-configured
    // cgroup v2 confinement unless explicitly opted out via `--allow-unconfined-exec`.
    let confinement_mode = match args.confinement.as_str() {
        "required" => ConfinementMode::Required,
        "auto" => {
            if profile == Profile::Exec && !args.allow_unconfined_exec {
                ConfinementMode::Required
            } else {
                ConfinementMode::Auto
            }
        }
        other => anyhow::bail!("invalid --confinement '{other}' (expected 'auto' or 'required')"),
    };
    let mut limits = ExecLimits::default();
    if let Some(v) = args.exec_memory_max {
        limits.exec_memory_max_bytes = Some(v);
    }
    if let Some(v) = args.exec_memory_high {
        limits.exec_memory_high_bytes = Some(v);
    }
    if let Some(v) = args.exec_cpu_weight {
        limits.exec_cpu_weight = v;
    }
    if let Some(v) = args.exec_pids_max {
        limits.exec_pids_max = Some(v);
    }
    limits.max_concurrent_launches = args.max_concurrent_ops as usize;

    // Initialize confinement BEFORE building the Tokio runtime so cgroup v2 self-migration
    // observes an exclusive single-process anchor when delegated.
    let confinement = ConfinementHandle::init(confinement_mode, limits)?;
    let confinement_backend = format!("{:?}", confinement.backend_status().kind).to_lowercase();

    let workspace = Arc::new(Workspace::open(&args.root, args.deny_git)?);
    if let Some(kernel_data_dir) = &args.kernel_data_dir {
        verify_kernel_isolation(
            workspace.root_path(),
            kernel_data_dir,
            profile,
            args.allow_unconfined_exec,
        )?;
    }
    let key = Arc::new(load_secret_key(&args.key_file, None)?);
    let provider_fp = key.public_key().fingerprint(HashAlg::Sha256).to_string();
    let boot_id = *uuid::Uuid::new_v4().as_bytes();
    let audit = Audit::from_env().map(Arc::new);

    let ops = Arc::new(OpTable::new(
        Arc::clone(&workspace),
        confinement,
        args.workspace.clone(),
        args.generation.clone(),
        profile,
        args.max_concurrent_ops,
        audit.clone(),
    ));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        run_loop(
            &args,
            profile,
            key,
            provider_fp,
            boot_id,
            confinement_backend,
            workspace,
            ops,
            audit,
        )
        .await
    })
}

/// Verify OS-level Ring 0 isolation from the kernel's data directory.
///
/// Under `--profile exec` without `--allow-unconfined-exec`, refuses startup if
/// the workspace overlaps `kernel_data_dir` or if this process can open any
/// Ring 0 file (`kernel.db`, `kernel/kernel.db`, `auth.db`, `host_key`, or
/// `rc/*/authority.toml`).
pub(crate) fn verify_kernel_isolation(
    workspace_root: &std::path::Path,
    kernel_data_dir: &std::path::Path,
    profile: Profile,
    allow_unconfined_exec: bool,
) -> Result<()> {
    if profile != Profile::Exec || allow_unconfined_exec {
        return Ok(());
    }
    let ws = workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf());
    let kd = kernel_data_dir.canonicalize().unwrap_or_else(|_| kernel_data_dir.to_path_buf());
    ensure!(
        !ws.starts_with(&kd) && !kd.starts_with(&ws),
        "workspace root '{}' overlaps kernel data dir '{}'; refuse to run --profile exec",
        ws.display(),
        kd.display()
    );
    for rel in ["kernel.db", "kernel/kernel.db", "auth.db", "host_key"] {
        let candidate = kd.join(rel);
        match std::fs::File::open(&candidate) {
            Ok(_) => anyhow::bail!(
                "Ring 0 isolation check failed: '{}' is readable by this process; \
                 run kaijutsu-kaishd under a separate kaijutsu-work Unix account",
                candidate.display()
            ),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(_) => {}
        }
    }
    let rc_dir = kd.join("rc");
    if let Ok(entries) = std::fs::read_dir(&rc_dir) {
        for entry in entries.flatten() {
            let auth_file = entry.path().join("authority.toml");
            if std::fs::File::open(&auth_file).is_ok() {
                anyhow::bail!(
                    "Ring 0 isolation check failed: '{}' is readable by this process; \
                     run kaijutsu-kaishd under a separate kaijutsu-work Unix account",
                    auth_file.display()
                );
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    args: &Args,
    profile: Profile,
    key: Arc<PrivateKey>,
    provider_fp: String,
    boot_id: [u8; 16],
    confinement_backend: String,
    workspace: Arc<Workspace>,
    ops: Arc<OpTable>,
    audit: Option<Arc<Audit>>,
) -> Result<()> {
    let mut conn_seq: u64 = 0;
    let mut ever_registered = false;
    let mut backoff = Duration::from_millis(200);

    loop {
        conn_seq += 1;
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            provider: provider_fp.clone(),
            workspace: args.workspace.clone(),
            workspace_root: workspace.root_path().display().to_string(),
            generation: args.generation.clone(),
            boot_id,
            conn_seq,
            profile,
            max_concurrent_ops: args.max_concurrent_ops,
            confinement_backend: confinement_backend.clone(),
            label: args.label.clone(),
        };

        let outcome = tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => return Ok(()),
            res = run_one_session(args, Arc::clone(&key), hello, Arc::clone(&ops), audit.as_deref()) => res,
        };

        match outcome {
            SessionEnd::TerminalRefused => {
                if ever_registered {
                    return Ok(());
                }
                anyhow::bail!("provider registration or authentication refused");
            }
            SessionEnd::TransportLost => {
                ever_registered = true;
                backoff = Duration::from_millis(200);
                if args.no_reconnect {
                    return Ok(());
                }
            }
            SessionEnd::ConnectFailed(err) => {
                if !ever_registered {
                    return Err(err);
                }
                if args.no_reconnect {
                    return Ok(());
                }
            }
        }

        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

async fn run_one_session(
    args: &Args,
    key: Arc<PrivateKey>,
    hello: Hello,
    ops: Arc<OpTable>,
    audit: Option<&Audit>,
) -> SessionEnd {
    let mut ssh = SshClient::new(SshConfig {
        host: args.host.clone(),
        port: args.port,
        username: args.username.clone(),
        key_source: KeySource::InMemory(key),
        host_key_policy: HostKeyPolicy::PinnedFingerprint(args.server_fingerprint.clone()),
    });

    let channel = match timeout(CONNECT_TIMEOUT, ssh.connect_subsystem(SSH_KAISHD_SUBSYSTEM)).await {
        Ok(Ok(ch)) => ch,
        Ok(Err(
            kaijutsu_client::ssh::SshError::AuthFailed(_)
            | kaijutsu_client::ssh::SshError::ChannelFailed(_)
            | kaijutsu_client::ssh::SshError::HostKeyMismatch { .. }
            | kaijutsu_client::ssh::SshError::HostKeyVerificationFailed(_),
        )) => {
            return SessionEnd::TerminalRefused;
        }
        Ok(Err(e)) => {
            return SessionEnd::ConnectFailed(e.into());
        }
        Err(_) => return SessionEnd::ConnectFailed(anyhow::anyhow!("SSH connect timed out")),
    };

    let (reader, writer) = channel.into_stream().compat().split();
    let network = twoparty::VatNetwork::new(
        reader,
        writer,
        rpc_twoparty_capnp::Side::Client,
        kaishd_reader_options(),
    );
    let mut rpc_system = RpcSystem::new(Box::new(network), None);
    let host: kaishd_capnp::kaishd_host::Client =
        rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
    let disconnector = rpc_system.get_disconnector();

    let rpc_task = tokio::task::spawn_local(rpc_system);

    let provider_client: kaishd_capnp::kaishd_provider::Client =
        capnp_rpc::new_client(KaishdProviderImpl { ops });

    let start = Instant::now();
    let mut reg_req = host.register_request();
    write_hello(reg_req.get().init_hello(), &hello);
    reg_req.get().set_provider(provider_client);

    let session = match timeout(REGISTER_TIMEOUT, reg_req.send().promise).await {
        Ok(Ok(resp)) => match resp.get().and_then(|r| r.get_session()) {
            Ok(session) => {
                if let Some(log) = audit {
                    log.registration(start, true);
                }
                session
            }
            Err(_) => {
                if let Some(log) = audit {
                    log.registration(start, false);
                }
                let _ = disconnector.await;
                rpc_task.abort();
                return SessionEnd::TerminalRefused;
            }
        },
        Ok(Err(_)) | Err(_) => {
            if let Some(log) = audit {
                log.registration(start, false);
            }
            let _ = disconnector.await;
            rpc_task.abort();
            return SessionEnd::TerminalRefused;
        }
    };

    let mut keepalive = tokio::time::interval(Duration::from_secs(KEEPALIVE_INTERVAL_SECS));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;

    let mut rpc_task = rpc_task;
    loop {
        tokio::select! {
            biased;
            _ = &mut rpc_task => {
                return SessionEnd::TransportLost;
            }
            _ = keepalive.tick() => {
                let ok = matches!(
                    timeout(
                        Duration::from_secs(KEEPALIVE_TIMEOUT_SECS),
                        session.ping_request().send().promise,
                    )
                    .await,
                    Ok(Ok(_))
                );
                if !ok {
                    let _ = disconnector.await;
                    rpc_task.abort();
                    return SessionEnd::TransportLost;
                }
            }
        }
    }
}
