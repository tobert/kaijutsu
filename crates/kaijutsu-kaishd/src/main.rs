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
    Hello, KEEPALIVE_INTERVAL_SECS, KEEPALIVE_TIMEOUT_SECS, Profile, valid_label,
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
mod guarded_commit;
mod mounts;
mod ops;
mod rpc;
mod workspace;

#[cfg(all(test, target_os = "linux"))]
mod guarded_commit_e2e;
#[cfg(all(test, target_os = "linux"))]
mod tests;

use audit::Audit;
use mounts::{MountSpec, Workspace};
use ops::OpTable;
use rpc::{KaishdProviderImpl, kaishd_reader_options, write_hello};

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
    /// Directory commands start in and stay in, mounted read-write.
    #[arg(long)]
    root: PathBuf,
    /// Also mount this directory read-only, at its own path. Repeatable. The
    /// longest mount that covers a path decides. A mount covers one
    /// filesystem, so `/` shows neither `/proc` nor a separate `/home`.
    #[arg(long = "ro", value_name = "DIR")]
    read_only_mounts: Vec<PathBuf>,
    /// Also mount this directory read-write, at its own path. Repeatable.
    #[arg(long = "rw", value_name = "DIR")]
    read_write_mounts: Vec<PathBuf>,
    /// Refuse this file or directory inside a mount. Repeatable. Mounts govern
    /// kaish and the typed file calls. A program started under `--profile exec`
    /// sees what this account can see.
    #[arg(long = "hide", value_name = "PATH")]
    hidden_paths: Vec<PathBuf>,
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
    /// Explicitly allow `--profile exec` when a guarded kernel path is owned by
    /// the same Unix UID as this process (only for non-root test fixtures).
    #[arg(long)]
    allow_same_uid: bool,
    /// Absolute path to the kernel's data directory. Under `--profile exec`
    /// (unless `--allow-unconfined-exec` is set), startup fails if the path is
    /// empty/relative/missing, overlaps `--root`, shares UID with this process,
    /// or exposes `kernel.db`, `kernel/kernel.db`, `auth.db`, `host_key`,
    /// `config-writes.toml`, `mcp.toml`, or `rc/*/authority.toml`.
    #[arg(long)]
    kernel_data_dir: Option<PathBuf>,
    /// Absolute path to the kernel's config directory (`~/.config/kaijutsu/config`
    /// equivalent containing `rc/*/authority.toml`, `config-writes.toml`, `mcp.toml`).
    #[arg(long)]
    kernel_config_dir: Option<PathBuf>,
    /// Absolute path to the kernel's `auth.db` when stored outside `--kernel-data-dir`.
    #[arg(long)]
    auth_db: Option<PathBuf>,
    /// Absolute path to the kernel's SSH `host_key` when stored outside `--kernel-data-dir`.
    #[arg(long)]
    host_key: Option<PathBuf>,
    /// Additional absolute Ring 0 paths that must remain unreadable and distinct in UID.
    #[arg(long = "forbid-path")]
    forbid_paths: Vec<PathBuf>,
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

    // Admitting builds (`--profile exec`) requires operator-configured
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

    let mounts = MountSpec {
        read_only: args.read_only_mounts.clone(),
        read_write: args.read_write_mounts.clone(),
        hidden: args.hidden_paths.clone(),
    };
    let workspace = Arc::new(Workspace::with_mounts(&args.root, &mounts, args.deny_git)?);
    if profile == Profile::Exec && !args.allow_unconfined_exec {
        for path in workspace.writable_paths() {
            check_workspace_writable(path)?;
        }
    }
    let targets = IsolationTargets {
        kernel_data_dir: args.kernel_data_dir.as_deref(),
        kernel_config_dir: args.kernel_config_dir.as_deref(),
        auth_db: args.auth_db.as_deref(),
        host_key: args.host_key.as_deref(),
        forbid_paths: &args.forbid_paths,
    };
    if targets.any_set() {
        verify_kernel_isolation(
            workspace.root_path(),
            &targets,
            profile,
            args.allow_unconfined_exec,
            args.allow_same_uid,
        )?;
        if !args.allow_unconfined_exec {
            targets.check_not_mounted(&workspace)?;
        }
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

/// Kernel Ring 0 locations verified unreadable and UID-isolated under `--profile exec`.
#[derive(Default)]
pub(crate) struct IsolationTargets<'a> {
    pub(crate) kernel_data_dir: Option<&'a std::path::Path>,
    pub(crate) kernel_config_dir: Option<&'a std::path::Path>,
    pub(crate) auth_db: Option<&'a std::path::Path>,
    pub(crate) host_key: Option<&'a std::path::Path>,
    pub(crate) forbid_paths: &'a [PathBuf],
}

impl IsolationTargets<'_> {
    fn any_set(&self) -> bool {
        self.kernel_data_dir.is_some()
            || self.kernel_config_dir.is_some()
            || self.auth_db.is_some()
            || self.host_key.is_some()
            || !self.forbid_paths.is_empty()
    }

    /// Refuse a mount that shows a guarded path. `--hide` it to mount around it.
    pub(crate) fn check_not_mounted(&self, workspace: &Workspace) -> Result<()> {
        let named = [self.kernel_data_dir, self.kernel_config_dir, self.auth_db, self.host_key];
        for guarded in named.into_iter().flatten().chain(self.forbid_paths.iter().map(PathBuf::as_path)) {
            let real = guarded.canonicalize().unwrap_or_else(|_| guarded.to_path_buf());
            if let Some(mount) = workspace.exposes(&real) {
                anyhow::bail!("mount '{}' shows guarded path '{}'; add --hide '{}'", mount.display(), guarded.display(), real.display());
            }
        }
        Ok(())
    }
}

/// Fail loudly at startup if `--profile exec` cannot write to its workspace
/// (for example when `ProtectSystem=strict` is missing a `ReadWritePaths` drop-in).
pub(crate) fn check_workspace_writable(workspace_root: &std::path::Path) -> Result<()> {
    let probe = workspace_root.join(format!(".kaishd-write-probe-{}", uuid::Uuid::new_v4()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    let _file = opts.open(&probe).map_err(|e| {
        anyhow::anyhow!(
            "workspace '{}' is not writable for --profile exec ({e}); add a ReadWritePaths drop-in matching KAISHD_ROOT",
            workspace_root.display()
        )
    })?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn validate_guarded_path(label: &str, path: &std::path::Path, expect_dir: bool) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty(),
        "{label} must not be empty"
    );
    ensure!(
        path.is_absolute(),
        "{label} '{}' must be an absolute path",
        path.display()
    );
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if expect_dir {
                ensure!(
                    meta.is_dir(),
                    "{label} '{}' must be an existing directory",
                    path.display()
                );
            }
            Ok(path.to_path_buf())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // An unreadable guarded path inside a 0700 parent dir owned by
            // kaijutsu-server is the expected isolated state.
            Ok(path.to_path_buf())
        }
        Err(e) => anyhow::bail!(
            "{label} '{}' could not be verified: {e}",
            path.display()
        ),
    }
}

fn check_no_overlap(ws: &std::path::Path, label: &str, guarded: &std::path::Path) -> Result<()> {
    let g = guarded.canonicalize().unwrap_or_else(|_| guarded.to_path_buf());
    ensure!(
        !ws.starts_with(&g) && !g.starts_with(ws),
        "workspace root '{}' overlaps {label} '{}'; refuse to run --profile exec",
        ws.display(),
        g.display()
    );
    Ok(())
}

#[cfg(unix)]
fn check_distinct_uid(path: &std::path::Path, allow_same_uid: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if allow_same_uid {
        return Ok(());
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let euid = unsafe { libc_geteuid() };
            ensure!(
                meta.uid() != euid,
                "Ring 0 isolation check failed: '{}' is owned by this process's UID ({euid}); \
                 run kaijutsu-kaishd under a separate kaijutsu-work Unix account",
                path.display()
            );
            Ok(())
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(())
        }
        Err(e) => anyhow::bail!(
            "Ring 0 isolation check failed while inspecting '{}': {e}",
            path.display()
        ),
    }
}

#[cfg(not(unix))]
fn check_distinct_uid(_path: &std::path::Path, _allow_same_uid: bool) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
unsafe fn libc_geteuid() -> u32 {
    // Use rustix already linked into kaijutsu-kaishd on Linux.
    #[cfg(target_os = "linux")]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        u32::MAX
    }
}

fn check_file_unreadable(path: &std::path::Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, Mode, OFlags, openat};
        match openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(_) => anyhow::bail!(
                "Ring 0 isolation check failed: '{}' is readable by this process; \
                 run kaijutsu-kaishd under a separate kaijutsu-work Unix account",
                path.display()
            ),
            Err(rustix::io::Errno::LOOP) => anyhow::bail!(
                "Ring 0 isolation check failed: '{}' is a symlink; \
                 refuse to run --profile exec against a symlinked Ring 0 path",
                path.display()
            ),
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::ACCESS | rustix::io::Errno::PERM | rustix::io::Errno::NOTDIR) => Ok(()),
            Err(e) => anyhow::bail!(
                "Ring 0 isolation check failed while probing '{}': {e}",
                path.display()
            ),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        match std::fs::File::open(path) {
            Ok(_) => anyhow::bail!(
                "Ring 0 isolation check failed: '{}' is readable by this process; \
                 run kaijutsu-kaishd under a separate kaijutsu-work Unix account",
                path.display()
            ),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(())
            }
            Err(e) => anyhow::bail!(
                "Ring 0 isolation check failed while probing '{}': {e}",
                path.display()
            ),
        }
    }
}

fn check_rc_authority_unreadable(rc_dir: &std::path::Path) -> Result<()> {
    match std::fs::read_dir(rc_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|e| {
                    anyhow::anyhow!(
                        "Ring 0 isolation check failed reading '{}': {e}",
                        rc_dir.display()
                    )
                })?;
                check_file_unreadable(&entry.path().join("authority.toml"))?;
            }
            Ok(())
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(())
        }
        Err(e) => anyhow::bail!(
            "Ring 0 isolation check failed reading '{}': {e}",
            rc_dir.display()
        ),
    }
}

/// Verify OS-level Ring 0 isolation from the kernel's data/config paths.
///
/// Under `--profile exec` without `--allow-unconfined-exec`, refuses startup if
/// any guarded path is empty/relative/missing, overlaps the workspace, shares
/// UID with this process (unless `allow_same_uid`), is a symlink, or exposes
/// readable `kernel.db`, `kernel/kernel.db`, `auth.db`, `host_key`,
/// `config-writes.toml`, `mcp.toml`, or `rc/*/authority.toml`.
pub(crate) fn verify_kernel_isolation(
    workspace_root: &std::path::Path,
    targets: &IsolationTargets<'_>,
    profile: Profile,
    allow_unconfined_exec: bool,
    allow_same_uid: bool,
) -> Result<()> {
    if profile != Profile::Exec || allow_unconfined_exec {
        return Ok(());
    }
    let ws = workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf());

    for (label, maybe_dir) in [
        ("--kernel-data-dir", targets.kernel_data_dir),
        ("--kernel-config-dir", targets.kernel_config_dir),
    ] {
        let Some(raw) = maybe_dir else { continue };
        let dir = validate_guarded_path(label, raw, true)?;
        check_no_overlap(&ws, label, &dir)?;
        check_distinct_uid(&dir, allow_same_uid)?;
        for rel in [
            "kernel.db",
            "kernel/kernel.db",
            "auth.db",
            "host_key",
            "config-writes.toml",
            "kernel/config-writes.toml",
            "mcp.toml",
            "kernel/mcp.toml",
        ] {
            let candidate = dir.join(rel);
            check_file_unreadable(&candidate)?;
            check_distinct_uid(&candidate, allow_same_uid)?;
        }
        check_rc_authority_unreadable(&dir.join("rc"))?;
        check_rc_authority_unreadable(&dir.join("config/rc"))?;
    }

    for (label, maybe_file) in [
        ("--auth-db", targets.auth_db),
        ("--host-key", targets.host_key),
    ] {
        let Some(raw) = maybe_file else { continue };
        let path = validate_guarded_path(label, raw, false)?;
        check_no_overlap(&ws, label, &path)?;
        check_file_unreadable(&path)?;
        check_distinct_uid(&path, allow_same_uid)?;
    }

    for raw in targets.forbid_paths {
        let path = validate_guarded_path("--forbid-path", raw, false)?;
        check_no_overlap(&ws, "--forbid-path", &path)?;
        check_file_unreadable(&path)?;
        check_distinct_uid(&path, allow_same_uid)?;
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
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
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
