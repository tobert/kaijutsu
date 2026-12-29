//! SSH server for kaijutsu
//!
//! Accepts SSH connections and provides Cap'n Proto RPC over channels.
//! Public key authentication with user identity from SQLite.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use parking_lot::Mutex;
use russh::keys::PrivateKey;
use russh::keys::ssh_key::{self, HashAlg};
use russh::server::{self, Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;
use tokio_util::compat::TokioAsyncReadCompatExt;

use kaijutsu_kernel::KernelMode;
use kaijutsu_types::{
    PrincipalId, SSH_AUDIO_SUBSYSTEM, SSH_CONSOLE_SUBSYSTEM, SSH_CONTROL_SUBSYSTEM,
    SSH_KAISHD_SUBSYSTEM, SSH_SFTP_SUBSYSTEM, SSH_SHARE_SUBSYSTEM,
    SSH_UI_SUBSYSTEM, SSH_VIDEO_SUBSYSTEM, SSH_XR_SUBSYSTEM,
};
#[cfg(test)]
use kaijutsu_types::SSH_RPC_SUBSYSTEM;

use crate::auth_db::{AuthDb, KeyRole};
// `SSH_KAISHD_SUBSYSTEM` imported above.
use crate::{audio_capnp, console_capnp, control_capnp, ui_capnp, video_capnp};
use crate::rpc::{ConnectionState, ServerRegistry};

mod xr;

/// Source for the SSH host key.
#[derive(Clone)]
pub enum KeySource {
    /// Load from file, or generate and save if it doesn't exist.
    Persistent(PathBuf),
    /// Generate ephemeral key (for testing).
    Ephemeral,
}

impl KeySource {
    /// Default persistent key path: ~/.local/share/kaijutsu/host_key
    pub fn default_path() -> PathBuf {
        kaish_kernel::xdg_data_home()
            .join("kaijutsu")
            .join("host_key")
    }

    /// Load or generate the host key.
    pub fn load_or_generate(&self) -> Result<PrivateKey, std::io::Error> {
        match self {
            KeySource::Persistent(path) => load_or_generate_host_key(path),
            KeySource::Ephemeral => {
                PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                    .map_err(std::io::Error::other)
            }
        }
    }
}

/// Load a host key from file, or generate and save a new one.
///
/// Uses Ed25519 keys in OpenSSH format.
pub fn load_or_generate_host_key(path: &Path) -> Result<PrivateKey, std::io::Error> {
    if path.exists() {
        log::info!("Loading host key from {}", path.display());
        let key_data = fs::read_to_string(path)?;
        PrivateKey::from_openssh(&key_data)
            .map_err(|e| std::io::Error::other(format!("Failed to parse host key: {}", e)))
    } else {
        log::info!("Generating new host key at {}", path.display());

        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let key = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            .map_err(std::io::Error::other)?;

        // Save in OpenSSH format
        let key_pem = key
            .to_openssh(ssh_key::LineEnding::LF)
            .map_err(|e| std::io::Error::other(format!("Failed to serialize host key: {}", e)))?;
        fs::write(path, key_pem.as_bytes())?;

        // Set restrictive permissions on Unix
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }

        log::info!(
            "Host key fingerprint: {}",
            key.public_key().fingerprint(HashAlg::Sha256)
        );

        Ok(key)
    }
}

/// SSH server configuration
#[derive(Clone)]
pub struct SshServerConfig {
    pub bind_addr: SocketAddr,
    /// Source for the host key (persistent file or ephemeral).
    pub key_source: KeySource,
    /// Path to auth database (None = in-memory for testing)
    pub auth_db_path: Option<PathBuf>,
    /// Config directory override. None = use XDG default (~/.config/kaijutsu).
    pub config_dir: Option<PathBuf>,
    /// Where every `/config` tree comes from (`crate::config_mounts`).
    /// Required rather than `Option` so tests cannot fall back to user config trees.
    pub config_mounts: crate::config_mounts::ConfigMounts,
    /// Data directory override. None = use XDG default (~/.local/share/kaijutsu/kernel).
    pub data_dir: Option<PathBuf>,
    /// Extra host directories mounted read-write at the same path in the kernel namespace.
    /// Checked by [`validate_rw_mounts`] at boot; empty by default.
    pub rw_mounts: Vec<PathBuf>,
    /// Paths omitted from parent directory listings (still reachable by exact path).
    /// Checked by [`validate_unlisted`] at boot; empty by default.
    pub unlisted: Vec<PathBuf>,
    /// Interactive or headless (`--headless`). Default: interactive.
    pub mode: KernelMode,
    /// Startup confinement handle initialized before worker threads or MCP helpers spawn.
    pub confinement: kaijutsu_confinement::ConfinementHandle,
    /// Maximum number of concurrent SSH connections. Default: 100.
    pub max_connections: usize,
    /// RAII guard that removes an `ephemeral()` temp dir on drop (`Arc` preserves `Clone`).
    _cleanup: Option<std::sync::Arc<TempDirGuard>>,
    /// The private key bound to the `ephemeral()` root character. `None` for
    /// production configs.
    root_key: Option<std::sync::Arc<russh::keys::PrivateKey>>,
}


/// Check the paths to unlist and return them with trailing slashes
/// trimmed. Each must be absolute and may not be `/`; a refusal names the
/// path and fails the boot. The path need not exist: unlisting hides a name
/// from its parent's listing whenever it appears.
pub fn validate_unlisted(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    paths.iter().map(|path| {
        let given = path.to_string_lossy();
        if !given.starts_with('/') {
            return Err(format!("unlisted path '{given}' is not absolute"));
        }
        let trimmed = given.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(format!("unlisted path '{given}' would hide the whole namespace"));
        }
        Ok(PathBuf::from(trimmed))
    }).collect()
}

/// Validate extra read-write host directories, trimming trailing slashes and
/// deduplicating. Each must be absolute, exist, be a directory, and not be `/`
/// or a reserved kernel root. Fails boot on any refusal.
pub fn validate_rw_mounts(dirs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut checked: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let given = dir.to_string_lossy().into_owned();
        if !given.starts_with('/') {
            return Err(format!(
                "read-write mount '{given}' is not absolute; it names a host directory \
                 and the kernel path it is mounted at"
            ));
        }
        let trimmed = given.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(
                "read-write mount '/' would replace the read-only root the whole namespace \
                 rests on; name the directory you want to write to"
                    .to_string(),
            );
        }
        // Extra rw mounts cannot shadow a kernel-owned tree.
        if let Some(reserved) = kaijutsu_types::paths::kernel_root_of(trimmed) {
            return Err(format!(
                "read-write mount '{trimmed}' is at or under '{reserved}', a reserved kernel \
                 root; mount a directory of your own instead"
            ));
        }

        let path = PathBuf::from(trimmed);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!("read-write mount '{trimmed}' is not a directory"));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("read-write mount '{trimmed}' does not exist"));
            }
            Err(e) => {
                return Err(format!("read-write mount '{trimmed}' is unreadable: {e}"));
            }
        }
        if !checked.contains(&path) {
            checked.push(path);
        }
    }
    Ok(checked)
}

/// Removes its directory on drop so `ephemeral()` test configs clean up `/tmp`
/// without pulling `tempfile` into non-dev dependencies.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `~/.config/kaijutsu/config/rc` — derived from `ConfigMounts::default_root`.
pub fn default_rc_dir() -> PathBuf {
    crate::config_mounts::ConfigMounts::new(
        crate::config_mounts::ConfigMounts::default_root(),
    )
    .host_dir(kaijutsu_types::paths::RC_ROOT)
}

/// Pre-seed `rc_root` from embedded defaults and deny host execution.
/// Panics if seeding fails so tests do not run against half-seeded trees.
fn seed_ephemeral_rc(rc_root: &Path, root_name: &str) {
    kaijutsu_kernel::seed_scripts::ensure_rc_seed_files(rc_root)
        .expect("seed the ephemeral rc tree");
    set_ephemeral_host_exec(rc_root, root_name, false);
}

/// Set the exec grant in the ephemeral host-only `authority.toml` templates.
fn set_ephemeral_host_exec(rc_root: &Path, root_name: &str, enabled: bool) {
    let strip_exec = |body: &str| {
        if enabled {
            body.to_string()
        } else {
            body.replace("    \"exec\",\n", "")
                .replace("\"exec\", ", "")
                .replace(", \"exec\"", "")
                .replace("\"exec\"", "")
        }
    };
    let write_template = |name: &str, body: &str| {
        let path = rc_root.join(name).join(kaijutsu_kernel::authority::AUTHORITY_FILE);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create ephemeral authority dir");
        }
        fs::write(path, body).expect("write ephemeral authority.toml");
    };
    for (name, body) in kaijutsu_kernel::authority_seed::authority_templates() {
        write_template(name, &strip_exec(body));
    }
    let append_optional = |body: &str, entries: &[&str]| {
        if entries.is_empty() {
            return body.to_string();
        }
        let formatted: Vec<String> = entries.iter().map(|e| format!("\"{e}\"")).collect();
        let line = format!("optional = [{}]\n", formatted.join(", "));
        let trimmed = body.trim_end();
        format!("{trimmed}\n{line}")
    };
    if let Some(person) = kaijutsu_kernel::authority_seed::authority_template("person") {
        let body = append_optional(&strip_exec(person), &["drive"]);
        write_template(root_name, &body);
    }
    if let Some(banto) = kaijutsu_kernel::authority_seed::authority_template("banto") {
        let body = if enabled && !banto.contains("\"exec\"") {
            banto.replace(
                "\"facade:shell\",",
                "\"facade:shell\",\n    \"exec\",",
            )
        } else {
            strip_exec(banto)
        };
        let body = append_optional(
            &body,
            &[
                "fork",
                "transport",
                "builtin.block",
                "builtin.block:block_create",
                "builtin.block:img_block_from_path",
                "builtin.file",
                "builtin.file:glob",
                "builtin.file:write",
                "drive",
            ],
        );
        write_template(SshServerConfig::EPHEMERAL_PERFORMER, &body);
    }
    // `common::rc_performer` creates `rc-<dir>` characters for role wire tests.
    for (dir, tmpl) in kaijutsu_kernel::authority_seed::authority_templates() {
        write_template(&format!("rc-{dir}"), &strip_exec(tmpl));
    }
}

impl SshServerConfig {
    /// The name of the root character `ephemeral()` creates.
    pub const EPHEMERAL_ROOT: &'static str = "tester";

    /// The name of the live, non-root character `ephemeral()` also creates. A
    /// root performs only its root console, so a test that makes a context
    /// with `kj context create <character>` names this one. It runs the
    /// `banto` rc directory: the supervisor that drives and answers asks.
    pub const EPHEMERAL_PERFORMER: &'static str = "performer";

    /// Create [`Self::EPHEMERAL_PERFORMER`] in `kernel_db` unless it exists.
    pub fn seed_ephemeral_performer(kernel_db: &kaijutsu_kernel::kernel_db::KernelDb) {
        if kernel_db
            .get_character_by_name(Self::EPHEMERAL_PERFORMER)
            .expect("read the ephemeral performer")
            .is_some()
        {
            return;
        }
        kernel_db
            .insert_character(&kaijutsu_kernel::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(),
                name: Self::EPHEMERAL_PERFORMER.to_string(),
                created_at: kaijutsu_types::now_millis() as i64,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                root: false,
            })
            .expect("create the ephemeral performer character");
    }

    /// Create a test config in a fresh temporary directory.
    ///
    /// Runs `init` there: a root character named [`Self::EPHEMERAL_ROOT`]
    /// with a generated key bound in an `auth.db` file. Connect with
    /// [`Self::root_key`]. A test that sets its own `auth_db_path` binds its
    /// own keys; the root character still lets the kernel start.
    pub fn ephemeral(port: u16) -> Self {
        Self::ephemeral_with_root(port, Self::EPHEMERAL_ROOT)
    }

    /// [`Self::ephemeral`] with the root character named `root_name`.
    pub fn ephemeral_with_root(port: u16, root_name: &str) -> Self {
        // PID + timestamp + atomic counter prevents parallel tests in the same
        // process from colliding on the same SystemTime tick and SQLite DB.
        // TempDirGuard cleans up on drop.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kaijutsu-test-{}-{}-{}",
            std::process::id(),
            stamp,
            seq
        ));
        std::fs::create_dir_all(&path).ok();
        let config_mounts = crate::config_mounts::ConfigMounts::new(path.join("config"));
        seed_ephemeral_rc(&config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT), root_name);

        let root_key = russh::keys::PrivateKey::random(
            &mut rand::rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .expect("generate the ephemeral root key");
        let auth_db_path = path.join("auth.db");
        {
            let kernel_db = kaijutsu_kernel::kernel_db::KernelDb::open(path.join("kernel.db"))
                .expect("open the ephemeral kernel.db");
            let auth_db = AuthDb::open(&auth_db_path).expect("open the ephemeral auth.db");
            crate::init::init_root(
                &kernel_db,
                &auth_db,
                root_name,
                root_key.public_key(),
                Some("ephemeral root"),
            )
            .expect("init the ephemeral root character");
            // The root key stands in for a person's own key, which typing into
            // a context requires to be a `user` key; `init` leaves it `unknown`.
            let fingerprint = root_key.public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
            assert!(
                auth_db.set_key_role(&fingerprint, crate::auth_db::KeyRole::User).expect("set the ephemeral root key role"),
                "the ephemeral root key is bound"
            );
            Self::seed_ephemeral_performer(&kernel_db);
        }

        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            key_source: KeySource::Ephemeral,
            auth_db_path: Some(auth_db_path),
            config_dir: Some(path.clone()),
            config_mounts,
            data_dir: Some(path.clone()),
            rw_mounts: Vec::new(),
            unlisted: Vec::new(),
            mode: KernelMode::Interactive,
            confinement: kaijutsu_confinement::ConfinementHandle::noop_for_tests(),
            max_connections: 100,
            _cleanup: Some(std::sync::Arc::new(TempDirGuard(path))),
            root_key: Some(std::sync::Arc::new(root_key)),
        }
    }

    /// The private key bound to the `ephemeral()` root character.
    ///
    /// Panics on a production config, which has no generated key.
    pub fn root_key(&self) -> std::sync::Arc<russh::keys::PrivateKey> {
        self.root_key.clone().expect("root_key is set only by SshServerConfig::ephemeral")
    }

    /// Restore the shipped `exec` capability grants in an ephemeral server's
    /// temporary rc binding files.
    ///
    /// In-kernel `EmbeddedKaish` keeps `ExternalExec::Deny` unconditionally;
    /// this only enables `Capability::Exec` for remote `kaijutsu-kaishd`
    /// `Profile::Exec` dispatch and shipped-seed pin checks.
    pub fn with_exec_capability(self) -> Self {
        assert!(
            self._cleanup.is_some(),
            "with_exec_capability is only valid on an ephemeral server config"
        );
        let rc_root = self.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        let mut root_name = Self::EPHEMERAL_ROOT.to_string();
        if let Some(data_dir) = self.data_dir.as_deref()
            && let Ok(db) = kaijutsu_kernel::kernel_db::KernelDb::open(data_dir.join("kernel.db"))
            && let Ok(chars) = db.list_characters(false)
            && let Some(root) = chars.into_iter().find(|c| c.root)
        {
            root_name = root.name;
        }
        set_ephemeral_host_exec(&rc_root, &root_name, true);
        self
    }

    /// Create production config with persistent host key and auth database.
    pub fn production(port: u16) -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], port)),
            key_source: KeySource::Persistent(KeySource::default_path()),
            auth_db_path: Some(AuthDb::default_path()),
            config_dir: None, // Use XDG default
            config_mounts: crate::config_mounts::ConfigMounts::new(
                crate::config_mounts::ConfigMounts::default_root(),
            ),
            data_dir: None,   // Use XDG default
            rw_mounts: Vec::new(),
            unlisted: Vec::new(),
            mode: KernelMode::Interactive,
            confinement: kaijutsu_confinement::ConfinementHandle::noop_for_tests(),
            max_connections: 100,
            _cleanup: None,
            root_key: None,
        }
    }

    /// Use a persistent host key at the given path.
    pub fn with_host_key_path(mut self, path: PathBuf) -> Self {
        self.key_source = KeySource::Persistent(path);
        self
    }
}

/// SSH server
pub struct SshServer {
    config: SshServerConfig,
}

/// Periodically sample `service/` and `exec/` cgroup v2 counters into OTel gauges.
fn spawn_confinement_telemetry(
    confinement: kaijutsu_confinement::ConfinementHandle,
    shutdown: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let snapshot = confinement.snapshot_telemetry();
                    kaijutsu_telemetry::record_confinement_telemetry(&snapshot);
                }
            }
        }
    });
}

/// On SIGTERM or SIGINT, stop command admission, await settlement, then
/// checkpoint the database and exit. A weak handle keeps host Drop reachable.
fn spawn_signal_shutdown(kernel: std::sync::Weak<crate::rpc::SharedKernelState>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut term, mut int) = match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(t), Ok(i)) => (t, i),
        (Err(e), _) | (_, Err(e)) => {
            log::warn!("signal handler not installed; commands cannot drain on stop: {e}");
            return;
        }
    };
    tokio::spawn(async move {
        let name = tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        };
        let Some(kernel) = kernel.upgrade() else { return; };
        log::info!("{name} received; settling accepted shell commands before exit");
        kernel.shutdown.cancel();
        kernel.kernel.stop_beat_scheduler();
        let exit_code = match kernel.kernel.shutdown_runtime_worker().await {
            Ok(()) => 0,
            Err(error) => {
                log::error!("{name} runtime worker shutdown failed: {error}");
                1
            }
        };
        match kernel.kernel_db.lock().checkpoint() {
            Ok((busy, _, _)) if busy != 0 => {
                log::warn!("{name} wal_checkpoint(TRUNCATE) busy; WAL left for next open");
            }
            Ok(_) => {}
            Err(e) => log::warn!("{name} wal_checkpoint failed: {e}"),
        }
        std::process::exit(exit_code);
    });
}

/// The russh settings every listener runs with.
fn russh_config(host_key: PrivateKey) -> russh::server::Config {
    russh::server::Config {
        // 100ms delay on rejected keys (after the first, which is 0ms).
        // This is a local dev server bound to 127.0.0.1 — brute-force
        // timing attack defense is unnecessary, and 1s per rejected agent
        // key adds painful latency during SSH agent enumeration.
        auth_rejection_time: std::time::Duration::from_millis(100),
        auth_rejection_time_initial: Some(std::time::Duration::from_secs(0)),
        keys: vec![host_key],
        // Keepalive ~90s dead-peer detection (30s × 3, matching kaijutsu-client::constants).
        keepalive_interval: Some(std::time::Duration::from_secs(30)),
        keepalive_max: 3,
        // Interactive traffic: one keystroke is one small RPC write, and
        // Nagle would hold it until the previous write is acknowledged,
        // which delayed ACK can stretch to 40ms.
        nodelay: true,
        ..Default::default()
    }
}

impl SshServer {
    pub fn new(config: SshServerConfig) -> Self {
        Self { config }
    }

    /// Run the SSH server, binding to the configured address.
    pub async fn run(&self) -> Result<(), std::io::Error> {
        let socket = TcpListener::bind(self.config.bind_addr).await?;
        log::info!("Starting SSH server on {}", self.config.bind_addr);
        self.run_on_listener(socket).await
    }

    /// Run the SSH server on a pre-bound listener.
    ///
    /// Useful for tests: bind port 0 first to get the address, then pass the
    /// listener here. The listener stays bound during initialization, so
    /// incoming connections queue in the OS backlog instead of getting refused.
    pub async fn run_on_listener(&self, socket: TcpListener) -> Result<(), std::io::Error> {
        self.run_on_listener_inner(socket, None, #[cfg(test)] None).await
    }

    /// Like [`Self::run_on_listener`], but sends the constructed `SharedKernel`
    /// through `kernel_tx` before accepting connections (for in-process callers/tests
    /// that need to drive shutdown or inspect kernel state).
    #[doc(hidden)]
    pub async fn run_on_listener_with_kernel_sink(
        &self,
        socket: TcpListener,
        kernel_tx: tokio::sync::oneshot::Sender<crate::rpc::SharedKernel>,
    ) -> Result<(), std::io::Error> {
        self.run_on_listener_inner(socket, Some(kernel_tx), #[cfg(test)] None).await
    }

    async fn run_on_listener_inner(
        &self,
        socket: TcpListener,
        kernel_tx: Option<tokio::sync::oneshot::Sender<crate::rpc::SharedKernel>>,
        #[cfg(test)] xr: Option<Arc<xr::Rehearsal>>,
    ) -> Result<(), std::io::Error> {
        #[cfg(test)]
        if xr.is_some() {
            assert!(self.config._cleanup.is_some() && socket.local_addr()?.ip().is_loopback());
        }

        // Single-writer lock shared with `kaijutsu-server kj` so two processes
        // cannot open and run rc/workers over the same `kernel.db`. It is taken
        // before `auth.db` is opened so a second start refuses before running
        // any `auth.db` schema writes.
        let data_dir = crate::offline::resolve_data_dir(self.config.data_dir.as_deref());
        let _kernel_lock = crate::offline::KernelLock::acquire(&data_dir)
            .map_err(std::io::Error::other)?;

        // Load or generate the host key
        let host_key = self.config.key_source.load_or_generate()?;
        log::info!(
            "Host key fingerprint: {}",
            host_key.public_key().fingerprint(HashAlg::Sha256)
        );

        // Open or create the auth database
        let auth_db = match &self.config.auth_db_path {
            Some(path) => {
                log::info!("Using auth database: {}", path.display());
                AuthDb::open(path).map_err(std::io::Error::other)?
            }
            None => {
                log::warn!("Using an in-memory auth database with no keys; no one can connect");
                AuthDb::temporary().map_err(std::io::Error::other)?
            }
        };

        if auth_db.is_empty().map_err(std::io::Error::other)? {
            log::warn!(
                "Auth database is empty, so no one can connect. Stop the server and run \
                 kaijutsu-server bootstrap, or kaijutsu-server init --as <name> --key <pubkey-file>"
            );
        }

        let config = russh_config(host_key);

        // Create the shared kernel at server startup — 会の場所 (the meeting place).
        // All connections share this single kernel.
        let shared_kernel = crate::rpc::create_shared_kernel_with_confinement(
            self.config.mode,
            self.config.confinement.clone(),
            self.config.config_dir.as_deref(),
            &self.config.config_mounts,
            self.config.data_dir.as_deref(),
            self.config.auth_db_path.as_deref(),
            &self.config.rw_mounts,
            &self.config.unlisted,
        )
        .await
        .map_err(|e| std::io::Error::other(format!("Failed to create shared kernel: {}", e)))?;

        if kaijutsu_telemetry::otel_enabled()
            && matches!(
                self.config.confinement.backend_status().kind,
                kaijutsu_confinement::BackendKind::CgroupV2
            )
        {
            spawn_confinement_telemetry(
                self.config.confinement.clone(),
                shared_kernel.shutdown.clone(),
            );
        }

        // Off-clock operational weather sampler backing `/run/pulse/weather.json`
        // and the `weather.updated` Timing FlowBus topic (never on `beat-scheduler`).
        kaijutsu_kernel::weather::spawn_weather_sampler(
            Arc::clone(&shared_kernel.kernel),
            kaijutsu_kernel::weather::WeatherConfig::default(),
            shared_kernel.shutdown.clone(),
        );

        // Subscribe before publishing the kernel so startup fails rather than leaving approved work undelivered.
        shared_kernel.kernel.start_approval_delivery().map_err(std::io::Error::other)?;
        shared_kernel.kernel.warn_if_unguarded().await;

        // The kernel asks the keyring whether an agent is enrolled to a person
        // each time an enrolled key's own-seat bootstrap is used, and checks
        // exact SSH key fingerprints on approval replay, so both are
        // registered before anything can call in.
        let auth_db = Arc::new(Mutex::new(auth_db));
        struct AuthDbAdmission(Arc<Mutex<AuthDb>>);
        impl kaijutsu_kernel::KeyAdmissionCheck for AuthDbAdmission {
            fn is_user_key(&self, principal: PrincipalId, fingerprint: &str) -> Result<bool, String> {
                match self.0.lock().role_for(fingerprint) {
                    Ok(Some((p, KeyRole::User))) => Ok(p == principal),
                    Ok(_) => Ok(false),
                    Err(e) => Err(format!("could not read key role: {e}")),
                }
            }
            fn is_bound_key(&self, principal: PrincipalId, fingerprint: &str) -> Result<bool, String> {
                match self.0.lock().role_for(fingerprint) {
                    Ok(Some((p, role))) => Ok(p == principal && role != KeyRole::Kaishd),
                    Ok(None) => Ok(false),
                    Err(e) => Err(format!("could not read key binding: {e}")),
                }
            }
            fn is_enrolled_key(
                &self,
                agent: PrincipalId,
                owner: PrincipalId,
                fingerprint: &str,
            ) -> Result<bool, String> {
                self.0
                    .lock()
                    .enrolled_owner(fingerprint, agent)
                    .map(|found| found == Some(owner))
                    .map_err(|e| format!("could not read enrollment: {e}"))
            }
            fn is_agent_enrolled(&self, agent: PrincipalId, owner: PrincipalId) -> Result<bool, String> {
                self.0
                    .lock()
                    .agent_enrolled_to(agent, owner)
                    .map_err(|e| format!("could not read enrollment: {e}"))
            }
        }
        shared_kernel.kernel.register_key_admission(Arc::new(AuthDbAdmission(auth_db.clone())));
        let enrollment_keyring = auth_db.clone();
        shared_kernel.kernel.register_agent_enrollment(Arc::new(move |agent, owner| {
            match enrollment_keyring.lock().agent_enrolled_to(agent, owner) {
                Ok(enrolled) => enrolled,
                Err(error) => {
                    log::error!("seat bootstrap: could not read the enrollment, refusing: {error}");
                    false
                }
            }
        }));

        // Best-effort: a caller that dropped its receiver should not abort boot.
        if let Some(kernel_tx) = kernel_tx {
            let _ = kernel_tx.send(shared_kernel.clone());
        }

        // Signal-driven exit must await accepted command settlement; Drop can
        // signal cancellation but cannot await the runtime worker.
        spawn_signal_shutdown(Arc::downgrade(&shared_kernel));

        // Start external MCP servers here (after VFS and broker exist) rather than
        // inside `create_shared_kernel`, so building a kernel does not spawn subprocesses.
        crate::rpc::start_external_mcp_servers(&shared_kernel.kernel).await;

        // Build/pin council seats off the startup path so a slow server cannot delay serving.
        shared_kernel.kernel.start_council_seats();

        let registry = Arc::new(ServerRegistry {
            kernel: shared_kernel,
            auth_db: auth_db.clone(),
        });

        log::info!("Shared kernel created: {}", registry.kernel.name);

        // The single coalescing beat scheduler: drives per-context hyoushigi
        // timelines on their wall-clock beat (musician contexts). Installs its
        // ingress on the kernel so the rc lifecycle can arm/disarm musicians.
        crate::beat::spawn_beat_scheduler(registry.clone());

        // Pushes merged state to open editor sessions when a peer edits a bound block.
        crate::rpc::spawn_editor_reconciler(registry.clone());

        let active_connections = Arc::new(AtomicUsize::new(0));
        log::info!("Max connections: {}", self.config.max_connections);

        let mut server = Server {
            auth_db,
            #[cfg(test)]
            xr,
            registry,
            active_connections,
            max_connections: self.config.max_connections,
        };

        server
            .run_on_socket(Arc::new(config), &socket)
            .await
            .map_err(std::io::Error::other)
    }
}

/// Server factory - creates handlers for each connection
struct Server {
    auth_db: Arc<Mutex<AuthDb>>,
    #[cfg(test)]
    xr: Option<Arc<xr::Rehearsal>>,
    /// Shared kernel and MCP pool (created at server startup)
    registry: Arc<ServerRegistry>,
    /// Number of currently active SSH connections.
    active_connections: Arc<AtomicUsize>,
    /// Maximum allowed concurrent connections.
    max_connections: usize,
}

impl server::Server for Server {
    type Handler = ConnectionHandler;

    fn new_client(&mut self, peer_addr: Option<SocketAddr>) -> Self::Handler {
        ConnectionHandler::new(
            self.auth_db.clone(),
            peer_addr,
            self.registry.clone(),
            self.active_connections.clone(),
            self.max_connections,
            #[cfg(test)]
            self.xr.clone(),
        )
    }

    fn handle_session_error(&mut self, error: <Self::Handler as server::Handler>::Error) {
        // A peer that hangs up (a client reconnecting after a bounce, a tui
        // closed mid-channel) is ordinary; only unexpected failures are errors.
        match &error {
            russh::Error::IO(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                log::debug!("Session closed by peer: {e}");
            }
            _ => log::error!("Session error: {:?}", error),
        }
    }
}

/// Handler for a single SSH connection
struct ConnectionHandler {
    auth_db: Arc<Mutex<AuthDb>>,
    #[cfg(test)]
    xr: Option<Arc<xr::Rehearsal>>,
    peer_addr: Option<SocketAddr>,
    identity: Option<(PrincipalId, KeyRole)>,
    /// Fingerprint of the key that authenticated this connection, kept so the
    /// RPC layer can re-read the key's role at the time of a call.
    key_fingerprint: Option<String>,
    /// Shared kernel and MCP pool (created at server startup)
    registry: Arc<ServerRegistry>,
    /// Channels opened but not yet bound to a subsystem. `channel_open_session`
    /// stashes each one here; `subsystem_request` drains it and dispatches by
    /// name (RPC, SFTP, and share subsystems).
    pending_channels: HashMap<ChannelId, Channel<Msg>>,
    /// Shared counter of active connections (decremented on drop).
    active_connections: Arc<AtomicUsize>,
    /// Maximum allowed concurrent connections.
    max_connections: usize,
    /// Whether this handler has been counted in active_connections.
    counted: bool,
}

impl ConnectionHandler {
    fn new(
        auth_db: Arc<Mutex<AuthDb>>,
        peer_addr: Option<SocketAddr>,
        registry: Arc<ServerRegistry>,
        active_connections: Arc<AtomicUsize>,
        max_connections: usize,
        #[cfg(test)] xr: Option<Arc<xr::Rehearsal>>,
    ) -> Self {
        Self {
            auth_db,
            #[cfg(test)]
            xr,
            peer_addr,
            identity: None,
            key_fingerprint: None,
            registry,
            pending_channels: HashMap::new(),
            active_connections,
            max_connections,
            counted: false,
        }
    }
}

/// Protocol v2 Cap'n Proto SSH subsystems dispatched on dedicated `LocalSet` threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcSubsystem {
    Ui,
    Console,
    Control,
    Audio,
    Video,
}

impl RpcSubsystem {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ui => SSH_UI_SUBSYSTEM,
            Self::Console => SSH_CONSOLE_SUBSYSTEM,
            Self::Control => SSH_CONTROL_SUBSYSTEM,
            Self::Audio => SSH_AUDIO_SUBSYSTEM,
            Self::Video => SSH_VIDEO_SUBSYSTEM,
        }
    }

    fn reader_options(self) -> capnp::message::ReaderOptions {
        match self {
            Self::Ui => kaijutsu_wire::ui_reader_options(),
            Self::Console => kaijutsu_wire::console_reader_options(),
            Self::Control => kaijutsu_wire::control_reader_options(),
            Self::Audio => kaijutsu_wire::audio_reader_options(),
            Self::Video => kaijutsu_wire::video_reader_options(),
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            SSH_UI_SUBSYSTEM => Some(Self::Ui),
            SSH_CONSOLE_SUBSYSTEM => Some(Self::Console),
            SSH_CONTROL_SUBSYSTEM => Some(Self::Control),
            SSH_AUDIO_SUBSYSTEM => Some(Self::Audio),
            SSH_VIDEO_SUBSYSTEM => Some(Self::Video),
            _ => None,
        }
    }
}

impl ConnectionHandler {
    /// Spawn a subsystem's Cap'n Proto RPC handler on a dedicated OS thread
    /// (capnp-rpc requires a current-thread runtime + `LocalSet`).
    fn spawn_subsystem_thread(
        &self,
        channel: Channel<Msg>,
        principal: PrincipalId,
        subsystem: RpcSubsystem,
    ) -> bool {
        let stream = channel.into_stream();
        let registry = self.registry.clone();
        let key_fingerprint = self.key_fingerprint.clone();
        let short_id_for_thread = principal.short();
        let session_label = format!(
            "kj-{}-{}-{:?}",
            subsystem.as_str(),
            principal.short(),
            self.peer_addr.as_ref().map(|a| a.port()).unwrap_or(0),
        );

        if let Err(e) = kaijutsu_kernel::spawn_kaish_thread(session_label.clone(), move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!(
                        "Failed to build tokio runtime for {} ({}): {} — exiting",
                        short_id_for_thread, subsystem.as_str(), e,
                    );
                    std::process::exit(1);
                }
            };
            let _entered = rt.enter();
            let local = tokio::task::LocalSet::new();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                local.block_on(&rt, async move {
                    run_subsystem(stream, principal, key_fingerprint, registry, subsystem).await;
                });
            }));
            if let Err(panic) = result {
                let msg = panic.downcast_ref::<&'static str>().copied()
                    .or_else(|| panic.downcast_ref::<String>().map(|s| s.as_str()))
                    .unwrap_or("<non-string panic payload>");
                log::error!(
                    "RPC thread ({}) for {} panicked: {}",
                    subsystem.as_str(),
                    short_id_for_thread,
                    msg,
                );
            }
        }) {
            log::error!(
                "Failed to spawn RPC thread {}: {}",
                session_label, e,
            );
            return false;
        }

        true
    }
}

impl Drop for ConnectionHandler {
    fn drop(&mut self) {
        if self.counted {
            let prev = self.active_connections.fetch_sub(1, Ordering::Relaxed);
            log::debug!(
                "Connection closed for {:?}, active connections: {}",
                self.peer_addr,
                prev - 1,
            );
        }
    }
}

/// Run Cap'n Proto RPC over an SSH channel stream.
///
/// `ConnectionState::Drop` cancels the per-connection token (unblocking `LocalSet`
/// bridges) and cleans up `session_contexts` even if `rpc_system.await` stalls.
/// `run_rpc_watchdog` logs idle stalls on the channel.
/// Drops a connection's session from the kernel's key registry when it closes.
struct ForgetSessionKey {
    kernel: Arc<kaijutsu_kernel::Kernel>,
    session: kaijutsu_types::SessionId,
}

impl Drop for ForgetSessionKey {
    fn drop(&mut self) {
        self.kernel.forget_session_user_key(self.session);
    }
}

/// Explicit Cap'n Proto `ReaderOptions` traversal limit (in 8-byte words) for
/// `kaijutsu-rpc` (16 MiB), matching `kaijutsu-kaishd`.
pub const RPC_READER_TRAVERSAL_LIMIT_WORDS: usize =
    kaijutsu_types::kaishd::READER_TRAVERSAL_LIMIT_WORDS as usize;
/// Explicit Cap'n Proto `ReaderOptions` nesting limit for `kaijutsu-rpc`,
/// matching `kaijutsu-kaishd`.
pub const RPC_READER_NESTING_LIMIT: i32 = kaijutsu_types::kaishd::READER_NESTING_LIMIT;

/// Explicit Cap'n Proto `ReaderOptions` used by `kaijutsu-ui`.
pub fn rpc_reader_options() -> capnp::message::ReaderOptions {
    kaijutsu_wire::ui_reader_options()
}

async fn run_subsystem(
    stream: russh::ChannelStream<Msg>,
    principal: PrincipalId,
    key_fingerprint: Option<String>,
    registry: Arc<ServerRegistry>,
    subsystem: RpcSubsystem,
) {
    let last_activity = Rc::new(Cell::new(Instant::now()));
    let stream = ActivityStream::new(stream.compat(), last_activity.clone());
    let (reader, writer) = futures::AsyncReadExt::split(stream);

    let session_contexts = registry.kernel.session_contexts.clone();
    let fingerprint_for_kernel = key_fingerprint.clone();
    let connection = Rc::new(RefCell::new(ConnectionState::new(
        principal,
        key_fingerprint,
        session_contexts.clone(),
    )));
    connection.borrow_mut().keyring = Some(registry.auth_db.clone());
    let session_id = connection.borrow().session_id;
    let key_reader = crate::console_assist_wire::Reader::of(&connection.borrow());
    registry.kernel.kernel.register_session_user_key(session_id, Arc::new(move || key_reader.is_user_key()));
    if let Some(fp) = fingerprint_for_kernel {
        registry.kernel.kernel.register_session_key_fingerprint(session_id, fp);
    }
    let _forget = ForgetSessionKey { kernel: registry.kernel.kernel.clone(), session: session_id };
    let disconnect = connection.borrow().disconnect_token();

    let bootstrap_cap: capnp::capability::Client = match subsystem {
        RpcSubsystem::Ui => {
            let client: ui_capnp::ui_world::Client =
                capnp_rpc::new_client(crate::rpc::UiWorldImpl::new(registry, connection));
            client.client
        }
        RpcSubsystem::Console => {
            let client: console_capnp::console_world::Client =
                capnp_rpc::new_client(crate::rpc::ConsoleWorldImpl::new(registry, connection));
            client.client
        }
        RpcSubsystem::Control => {
            let client: control_capnp::control_world::Client =
                capnp_rpc::new_client(crate::rpc::ControlWorldImpl::new(registry, connection));
            client.client
        }
        RpcSubsystem::Audio => {
            let client: audio_capnp::audio_world::Client =
                capnp_rpc::new_client(crate::rpc::AudioWorldImpl::new(registry, connection));
            client.client
        }
        RpcSubsystem::Video => {
            let client: video_capnp::video_world::Client =
                capnp_rpc::new_client(crate::rpc::VideoWorldImpl::new(registry, connection));
            client.client
        }
    };

    let network = twoparty::VatNetwork::new(
        reader,
        writer,
        rpc_twoparty_capnp::Side::Server,
        subsystem.reader_options(),
    );
    let rpc_system = RpcSystem::new(Box::new(network), Some(bootstrap_cap));

    log::info!(
        "RPC session ({}) started for {} session={}",
        subsystem.as_str(),
        principal.short(),
        session_id.short(),
    );

    // Concurrent watchdog: logs if rpc_system stops responding. When
    // rpc_system completes (Ok, Err, or returns from drop), we cancel the
    // watchdog. If it doesn't complete because the LocalSet wedged, the
    // watchdog still runs and surfaces the problem in logs.
    let watchdog_cancel = tokio_util::sync::CancellationToken::new();
    let watchdog_token = watchdog_cancel.clone();
    let watchdog_id = principal.short();
    let watchdog_session = session_id;
    let watchdog_activity = last_activity.clone();
    let watchdog = tokio::task::spawn_local(async move {
        run_rpc_watchdog(
            watchdog_token,
            watchdog_id,
            watchdog_session,
            watchdog_activity,
        )
        .await
    });

    let rpc_result = tokio::select! {
        r = rpc_system => r,
        _ = disconnect.cancelled() => {
            log::warn!(
                "Dropping RPC session for {} session={}: {}. The client \
                 reconnects and resyncs; we do not serve a partial view.",
                principal.short(),
                session_id.short(),
                disconnect.reason().unwrap_or("no reason recorded"),
            );
            Ok(())
        }
    };
    watchdog_cancel.cancel();
    let _ = watchdog.await;

    match rpc_result {
        Ok(()) => log::info!(
            "RPC session ended cleanly for {} session={}",
            principal.short(),
            session_id.short(),
        ),
        Err(e) => log::error!(
            "RPC system error for {} session={}: {}",
            principal.short(),
            session_id.short(),
            e,
        ),
    }
    // session_contexts cleanup lives in ConnectionState::Drop (RAII) so it
    // can't be skipped when the future is dropped without completing.
}

/// How often the watchdog wakes to check connection liveness.
const RPC_WATCHDOG_INTERVAL: Duration = Duration::from_secs(60);

/// Idle warn threshold; sits above the ~90s SSH keepalive dead-peer window so
/// dead peers are reaped by transport EOF before warning.
const RPC_IDLE_WARN_THRESHOLD: Duration = Duration::from_secs(120);

/// Decide whether an idle duration warrants a stall warning. Pulled out so
/// the boundary is unit-testable without driving the whole watchdog loop.
fn should_warn_idle(idle: Duration) -> bool {
    idle >= RPC_IDLE_WARN_THRESHOLD
}

/// Watchdog for `run_rpc`: warns when no bytes move for [`RPC_IDLE_WARN_THRESHOLD`].
/// If the LocalSet itself wedges, the watchdog stops ticking too.
async fn run_rpc_watchdog(
    cancel: tokio_util::sync::CancellationToken,
    principal_short_id: String,
    session_id: kaijutsu_types::SessionId,
    last_activity: Rc<Cell<Instant>>,
) {
    let mut tick = tokio::time::interval(RPC_WATCHDOG_INTERVAL);
    tick.tick().await; // first tick fires immediately; drop it
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tick.tick() => {
                let idle = last_activity.get().elapsed();
                if should_warn_idle(idle) {
                    log::warn!(
                        "RPC session for {} session={} open but idle for {:?} \
                         (no RPC traffic) — possible stall",
                        principal_short_id,
                        session_id.short(),
                        idle,
                    );
                }
            }
        }
    }
}

/// Wraps an `AsyncRead + AsyncWrite` stream, stamping `last_activity` when
/// non-zero bytes move in either direction (ignoring zero-byte EOF/wakeups).
struct ActivityStream<S> {
    inner: S,
    last_activity: Rc<Cell<Instant>>,
}

impl<S> ActivityStream<S> {
    fn new(inner: S, last_activity: Rc<Cell<Instant>>) -> Self {
        Self {
            inner,
            last_activity,
        }
    }
}

impl<S: futures::io::AsyncRead + Unpin> futures::io::AsyncRead for ActivityStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(n)) = &result
            && *n > 0
        {
            this.last_activity.set(Instant::now());
        }
        result
    }
}

impl<S: futures::io::AsyncWrite + Unpin> futures::io::AsyncWrite for ActivityStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &result
            && *n > 0
        {
            this.last_activity.set(Instant::now());
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_close(cx)
    }
}

async fn binding_is_current(
    auth_db: &Arc<Mutex<AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
) -> bool {
    let db = auth_db.clone();
    let fp = fingerprint.to_owned();
    let binding = tokio::task::spawn_blocking(move || db.lock().role_for(&fp)).await;
    matches!(binding, Ok(Ok(Some(current))) if current == (principal, role))
}

/// Pure role-level subsystem check. Live identity checks (`is_live_person`,
/// enrollment lookup, `audio/<host>`) run additionally in `subsystem_request`.
fn admits_subsystem(role: KeyRole, name: &str) -> bool {
    match name {
        SSH_KAISHD_SUBSYSTEM => role == KeyRole::Kaishd,
        SSH_CONSOLE_SUBSYSTEM => role == KeyRole::User,
        SSH_CONTROL_SUBSYSTEM => matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Device),
        SSH_AUDIO_SUBSYSTEM => role == KeyRole::Audio,
        SSH_VIDEO_SUBSYSTEM => matches!(role, KeyRole::Video | KeyRole::User),
        SSH_XR_SUBSYSTEM => matches!(role, KeyRole::Device | KeyRole::User),
        SSH_UI_SUBSYSTEM => matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Device | KeyRole::Unknown),
        SSH_SFTP_SUBSYSTEM | SSH_SHARE_SUBSYSTEM => matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Unknown),
        // Legacy `kaijutsu-rpc` and all unknown/exec names are refused outright.
        _ => false,
    }
}

/// Live `auth.db` + `kernel.db` handshake gate run on every `subsystem_request`
/// before any Cap'n Proto bytes are parsed.
async fn verify_live_subsystem_access(
    auth_db: &Arc<Mutex<AuthDb>>,
    kernel_db: &Arc<Mutex<kaijutsu_kernel::kernel_db::KernelDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
    name: &str,
) -> bool {
    if !binding_is_current(auth_db, fingerprint, principal, role).await {
        return false;
    }
    match name {
        SSH_CONSOLE_SUBSYSTEM => {
            if role != KeyRole::User {
                return false;
            }
            let db = kernel_db.clone();
            tokio::task::spawn_blocking(move || db.lock().is_live_person(principal))
                .await
                .is_ok_and(|res| matches!(res, Ok(true)))
        }
        SSH_CONTROL_SUBSYSTEM => {
            if role == KeyRole::User {
                return true;
            }
            if !matches!(role, KeyRole::Agent | KeyRole::Device) {
                return false;
            }
            let db = auth_db.clone();
            let fp = fingerprint.to_owned();
            let enrolled = tokio::task::spawn_blocking(move || db.lock().enrolled_owner(&fp, principal))
                .await
                .is_ok_and(|res| matches!(res, Ok(Some(_))));
            if enrolled {
                return true;
            }
            if role == KeyRole::Device {
                let kdb = kernel_db.clone();
                return tokio::task::spawn_blocking(move || kdb.lock().is_live_person(principal))
                    .await
                    .is_ok_and(|res| matches!(res, Ok(true)));
            }
            false
        }
        SSH_AUDIO_SUBSYSTEM => {
            if !matches!(role, KeyRole::Audio | KeyRole::User) {
                return false;
            }
            let db = kernel_db.clone();
            tokio::task::spawn_blocking(move || {
                crate::rpc_admission::is_live_audio_node_principal(&db, principal)
            })
            .await
            .unwrap_or(false)
        }
        SSH_VIDEO_SUBSYSTEM => matches!(role, KeyRole::Video | KeyRole::User),
        SSH_XR_SUBSYSTEM => {
            if role == KeyRole::User {
                return true;
            }
            if role != KeyRole::Device {
                return false;
            }
            let db = auth_db.clone();
            let fp = fingerprint.to_owned();
            tokio::task::spawn_blocking(move || db.lock().enrolled_owner(&fp, principal))
                .await
                .is_ok_and(|res| matches!(res, Ok(Some(_))))
        }
        SSH_UI_SUBSYSTEM => matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Device | KeyRole::Unknown),
        SSH_KAISHD_SUBSYSTEM => role == KeyRole::Kaishd,
        SSH_SFTP_SUBSYSTEM | SSH_SHARE_SUBSYSTEM => {
            matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Unknown)
        }
        _ => false,
    }
}

impl server::Handler for ConnectionHandler {
    type Error = russh::Error;

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let principal = match &self.identity {
            Some((id, _)) => *id,
            None => {
                log::warn!("Channel open without authentication");
                reply
                    .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
                return Ok(());
            }
        };

        // On the first channel open for this connection, claim a slot in the
        // active-connections counter. Reject if we're at capacity.
        if !self.counted {
            let current = self.active_connections.fetch_add(1, Ordering::Relaxed);
            if current >= self.max_connections {
                self.active_connections.fetch_sub(1, Ordering::Relaxed);
                log::warn!(
                    "Connection rejected for {} ({:?}): at capacity ({}/{})",
                    principal.short(),
                    self.peer_addr,
                    current,
                    self.max_connections,
                );
                reply
                    .reject(russh::ChannelOpenFailure::ResourceShortage)
                    .await;
                return Ok(());
            }
            self.counted = true;
            log::debug!(
                "Connection accepted for {} ({:?}), active connections: {}",
                principal.short(),
                self.peer_addr,
                current + 1,
            );
        }

        // Stash the channel inert. It carries no traffic until the client
        // names a subsystem via `subsystem_request`, which drains the map and
        // dispatches by name. This retention-and-dispatch scaffold is shared by
        // every named tenant of the session-channel surface (RPC, SFTP, and
        // share).
        let channel_id = channel.id();
        log::debug!(
            "Channel {} opened for {}, awaiting subsystem request",
            channel_id,
            principal.short(),
        );
        self.pending_channels.insert(channel_id, channel);
        reply.accept().await;

        Ok(())
    }

    async fn exec_request(&mut self, channel: ChannelId, _data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
        self.pending_channels.remove(&channel);
        session.channel_failure(channel)?;
        session.close(channel)
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        self.pending_channels.remove(&channel);
        session.channel_failure(channel)?;
        session.close(channel)
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Every exit path must ack with channel_success or channel_failure:
        // the client requests with want_reply, so a silent return hangs it.
        let (principal, role, fingerprint) = match (self.identity, self.key_fingerprint.clone()) {
            (Some((id, role)), Some(fp))
                if admits_subsystem(role, name)
                    || (name == SSH_AUDIO_SUBSYSTEM && role == KeyRole::User) =>
            {
                (id, role, fp)
            }
            #[cfg(test)]
            (Some((id, role)), Some(fp)) if name == SSH_XR_SUBSYSTEM
                && self.xr.as_ref().is_some_and(|xr| xr.matches(id, role, &fp)) => (id, role, fp),
            _ => {
                log::warn!(
                    "Subsystem request {:?} not permitted on channel {}",
                    name,
                    channel,
                );
                self.pending_channels.remove(&channel);
                session.channel_failure(channel)?;
                return session.close(channel);
            }
        };

        let chan = match self.pending_channels.remove(&channel) {
            Some(chan) => chan,
            None => {
                log::warn!(
                    "Subsystem request {:?} for unknown channel {} from {}",
                    name,
                    channel,
                    principal.short(),
                );
                session.channel_failure(channel)?;
                return Ok(());
            }
        };

        // Re-read auth.db (and kernel.db for live root person / live audio/<host>)
        // on every subsystem request before parsing any Cap'n Proto message.
        #[cfg(test)]
        let xr_rehearsal_match = name == SSH_XR_SUBSYSTEM
            && self.xr.as_ref().is_some_and(|xr| xr.matches(principal, role, &fingerprint));
        #[cfg(not(test))]
        let xr_rehearsal_match = false;
        let allowed = if xr_rehearsal_match {
            binding_is_current(&self.auth_db, &fingerprint, principal, role).await
        } else {
            verify_live_subsystem_access(
                &self.auth_db,
                &self.registry.kernel.kernel_db,
                &fingerprint,
                principal,
                role,
                name,
            )
            .await
        };
        if !allowed {
            log::warn!("Refusing subsystem {name} for {} ({role:?}): live admission failed", principal.short());
            session.channel_failure(channel)?;
            return session.close(channel);
        }

        match name {
            SSH_XR_SUBSYSTEM => {
                #[cfg(test)]
                if xr_rehearsal_match {
                    if self.xr.as_ref().is_some_and(|xr| xr.accept(chan, self.auth_db.clone())) {
                        return session.channel_success(channel);
                    }
                    session.channel_failure(channel)?;
                    return session.close(channel);
                }
                if xr::spawn_xr_session_thread(
                    chan,
                    principal,
                    role,
                    fingerprint,
                    self.registry.clone(),
                ) {
                    session.channel_success(channel)?;
                } else {
                    session.channel_failure(channel)?;
                }
                Ok(())
            }
            SSH_KAISHD_SUBSYSTEM => {
                if crate::kaishd::spawn_session_thread(
                    chan.into_stream(),
                    fingerprint,
                    self.registry.kernel.kernel.clone(),
                    self.auth_db.clone(),
                    principal,
                ) {
                    session.channel_success(channel)?;
                } else {
                    session.channel_failure(channel)?;
                }
                Ok(())
            }
            subsystem_name if RpcSubsystem::from_name(subsystem_name).is_some() => {
                let subsystem = RpcSubsystem::from_name(subsystem_name).unwrap();
                log::debug!(
                    "Binding channel {} to {} for {}",
                    channel,
                    subsystem.as_str(),
                    principal.short(),
                );
                if self.spawn_subsystem_thread(chan, principal, subsystem) {
                    session.channel_success(channel)?;
                } else {
                    session.channel_failure(channel)?;
                }
                Ok(())
            }
            SSH_SFTP_SUBSYSTEM => {
                log::debug!(
                    "Binding channel {} to {} for {}",
                    channel,
                    SSH_SFTP_SUBSYSTEM,
                    principal.short(),
                );
                // SFTP handler futures are `Send`, so unlike the capnp RPC path
                // this runs on the server's ambient runtime — no dedicated
                // thread. `run` spawns the per-connection processing loop and
                // returns; the loop owns the channel stream until EOF.
                // Forward SFTP re-reads `auth.db` and `config-writes.toml` on
                // every mutating call and restricts all mutations to verified
                // `OwnerUserKey` or an explicit host write grant. Read-only
                // reverse shares (`/r`, `SSH_SHARE_SUBSYSTEM`) remain separate.
                let kernel = &self.registry.kernel.kernel;
                let reader = crate::console_assist_wire::Reader::new(
                    principal, self.key_fingerprint.clone(), Some(self.registry.auth_db.clone()));
                let reader_for_owner = reader.clone();
                let weak = Arc::downgrade(kernel);
                let reach: kaijutsu_kernel::vfs::ConfigReach = Arc::new(move || match weak.upgrade() {
                    Some(kernel) => reader.config_writes(&kernel),
                    None => kaijutsu_kernel::vfs::ConfigWrites::Unusable {
                        name: "this connection".to_string(),
                        reason: "the kernel is shutting down".to_string(),
                    },
                });
                let vfs = std::sync::Arc::new(kaijutsu_kernel::vfs::ScopedVfs::live(
                    kernel.vfs().clone(), reach));
                let session_handler = crate::sftp::SftpSession::with_owner_key_check(
                    principal,
                    vfs,
                    self.registry.kernel.kernel_db.clone(),
                    Arc::new(move || reader_for_owner.is_user_key()),
                );
                russh_sftp::server::run(chan.into_stream(), session_handler).await;
                session.channel_success(channel)?;
                Ok(())
            }
            SSH_SHARE_SUBSYSTEM => {
                log::debug!(
                    "Binding channel {} to {} for {} — role swap: kernel plays SFTP client",
                    channel,
                    SSH_SHARE_SUBSYSTEM,
                    principal.short(),
                );
                // Reverse-SFTP share: client serves its own SFTP `Handler` and
                // the kernel connects as an SFTP client (`RawSftpSession`).
                // Registration runs inside the spawned task so `channel_success`
                // fires immediately without waiting on /index reads.
                let share_registry = self.registry.kernel.kernel.share_registry().clone();
                let share_auth = crate::share::ShareAuth::new(
                    self.auth_db.clone(),
                    fingerprint,
                    principal,
                    role,
                );
                tokio::spawn(crate::share::run_share_session(
                    chan.into_stream(),
                    share_auth,
                    share_registry,
                ));
                session.channel_success(channel)?;
                Ok(())
            }
            other => {
                log::warn!(
                    "Unknown subsystem {:?} requested by {} on channel {}",
                    other,
                    principal.short(),
                    channel,
                );
                // Refuse the request, then close the channel so the client sees
                // prompt closure rather than an idle channel lingering to the
                // inactivity timeout. (channel_failure alone leaves it open per
                // the SSH spec.) `chan` drops here too.
                session.channel_failure(channel)?;
                session.close(channel)?;
                Ok(())
            }
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let public_key = key.public_key;
        let fingerprint = public_key.fingerprint(HashAlg::Sha256).to_string();
        let peer = self
            .peer_addr
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into());

        log::debug!(
            "Auth attempt: user={}, fingerprint={}, peer={}",
            user,
            fingerprint,
            peer
        );

        // Clone what we need for spawn_blocking
        let db = self.auth_db.clone();
        let fp = fingerprint.clone();

        // Look up the key in the database (blocking I/O in spawn_blocking)
        let auth_result = tokio::task::spawn_blocking(move || {
            let db = db.lock();
            db.authenticate_with_role(&fp)
        })
        .await
        .map_err(|e| {
            log::error!("spawn_blocking panicked: {}", e);
            russh::Error::Disconnect
        })?;

        match auth_result {
            Ok(Some((principal_id, role))) => {
                // Update last_used timestamp (fire and forget, non-blocking)
                let db = self.auth_db.clone();
                let fp = fingerprint.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = db.lock().update_last_used(&fp) {
                        log::warn!("Failed to update last_used for {}: {}", fp, e);
                    }
                });

                log::info!(
                    "Auth accepted: {} from {} [{}]",
                    principal_id.short(),
                    peer,
                    fingerprint
                );

                self.identity = Some((principal_id, role));
                self.key_fingerprint = Some(fingerprint.clone());

                Ok(Auth::Accept)
            }
            Ok(None) => {
                log::warn!(
                    "Auth rejected: unknown key {} (ssh user={}) from {}",
                    fingerprint,
                    user,
                    peer
                );
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
            Err(e) => {
                log::error!("Auth database error: {}", e);
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Drop any still-unbound channel so a client that opens then closes
        // without naming a subsystem doesn't leak an entry.
        self.pending_channels.remove(&channel);
        log::debug!("Channel {} closed", channel);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn kaishd_subsystem_is_exclusive_in_both_directions() {
        for role in [
            KeyRole::User,
            KeyRole::Agent,
            KeyRole::Device,
            KeyRole::Audio,
            KeyRole::Video,
            KeyRole::Unknown,
            KeyRole::Kaishd,
        ] {
            assert_eq!(admits_subsystem(role, SSH_KAISHD_SUBSYSTEM), role == KeyRole::Kaishd);
            assert!(!admits_subsystem(role, SSH_RPC_SUBSYSTEM));
            assert!(!admits_subsystem(role, "exec"));
            assert!(!admits_subsystem(role, "kaijutsu-kaishd-extra"));
        }
    }

    /// Wave 2 SSH handshake subsystem gating contract across all 7 roles.
    #[test]
    fn wave2_subsystem_handshake_gating() {
        for role in [
            KeyRole::User,
            KeyRole::Agent,
            KeyRole::Device,
            KeyRole::Audio,
            KeyRole::Video,
            KeyRole::Unknown,
            KeyRole::Kaishd,
        ] {
            assert_eq!(
                admits_subsystem(role, SSH_CONSOLE_SUBSYSTEM),
                role == KeyRole::User,
                "kaijutsu-console for {role:?}"
            );
            assert_eq!(
                admits_subsystem(role, SSH_CONTROL_SUBSYSTEM),
                matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Device),
                "kaijutsu-control for {role:?}"
            );
            assert_eq!(
                admits_subsystem(role, SSH_AUDIO_SUBSYSTEM),
                role == KeyRole::Audio,
                "kaijutsu-audio pure role for {role:?}"
            );
            assert_eq!(
                admits_subsystem(role, SSH_VIDEO_SUBSYSTEM),
                matches!(role, KeyRole::Video | KeyRole::User),
                "kaijutsu-video for {role:?}"
            );
            assert_eq!(
                admits_subsystem(role, SSH_XR_SUBSYSTEM),
                matches!(role, KeyRole::Device | KeyRole::User),
                "kaijutsu-xr for {role:?}"
            );
            assert_eq!(
                admits_subsystem(role, SSH_UI_SUBSYSTEM),
                matches!(role, KeyRole::User | KeyRole::Agent | KeyRole::Device | KeyRole::Unknown),
                "kaijutsu-ui for {role:?}"
            );
            assert!(
                !admits_subsystem(role, SSH_RPC_SUBSYSTEM),
                "legacy kaijutsu-rpc must be refused for {role:?}"
            );
        }
    }

    /// Wave 2 live handshake checks reading real `auth.db` and `kernel.db`.
    #[tokio::test]
    async fn wave2_live_subsystem_handshake_reads_auth_and_kernel_db() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(Mutex::new(AuthDb::temporary().unwrap()));
        let kdb = Arc::new(Mutex::new(
            kaijutsu_kernel::kernel_db::KernelDb::open(dir.path().join("kernel.db")).unwrap(),
        ));
        let make_key = || {
            PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap()
                .public_key()
                .clone()
        };
        let fp = |k: &russh::keys::PublicKey| k.fingerprint(russh::keys::HashAlg::Sha256).to_string();

        let person = PrincipalId::new();
        let non_root_user = PrincipalId::new();
        let enrolled_agent = PrincipalId::new();
        let unenrolled_agent = PrincipalId::new();
        let enrolled_device = PrincipalId::new();
        let unenrolled_device = PrincipalId::new();
        let audio_rig = PrincipalId::new();
        let audio_user_host = PrincipalId::new();
        let video_rig = PrincipalId::new();

        {
            let db = kdb.lock();
            for (pid, name, root) in [
                (person, "amy", true),
                (non_root_user, "helper", false),
                (audio_rig, "audio/rig", false),
                (audio_user_host, "audio/studio", false),
            ] {
                db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
                    principal_id: pid,
                    name: name.to_string(),
                    rc_dir: None,
                    root_ctx: None,
                    console_ctx: None,
                    mcp_hub_ctx: None,
                    handoff_ctx: None,
                    created_at: 0,
                    retired_at: None,
                    root,
                })
                .unwrap();
            }
        }

        let [k_person, k_non_root, k_ea, k_ua, k_ed, k_ud, k_audio, k_audio_user, k_video] =
            std::array::from_fn(|_| make_key());
        {
            let a = auth.lock();
            a.add_key_with_role(person, &k_person, None, KeyRole::User).unwrap();
            a.add_key_with_role(non_root_user, &k_non_root, None, KeyRole::User).unwrap();
            a.add_key_with_role(enrolled_agent, &k_ea, None, KeyRole::Agent).unwrap();
            a.enroll_agent_key(&fp(&k_ea), person).unwrap();
            a.add_key_with_role(unenrolled_agent, &k_ua, None, KeyRole::Agent).unwrap();
            a.add_key_with_role(enrolled_device, &k_ed, None, KeyRole::Device).unwrap();
            a.enroll_agent_key(&fp(&k_ed), person).unwrap();
            a.add_key_with_role(unenrolled_device, &k_ud, None, KeyRole::Device).unwrap();
            a.add_key_with_role(audio_rig, &k_audio, None, KeyRole::Audio).unwrap();
            a.add_key_with_role(audio_user_host, &k_audio_user, None, KeyRole::User).unwrap();
            a.add_key_with_role(video_rig, &k_video, None, KeyRole::Video).unwrap();
        }

        // kaijutsu-console: live User AND live root person only.
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_person), person, KeyRole::User, SSH_CONSOLE_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_non_root), non_root_user, KeyRole::User, SSH_CONSOLE_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_ea), enrolled_agent, KeyRole::Agent, SSH_CONSOLE_SUBSYSTEM).await);

        // kaijutsu-control: live User, enrolled Agent, or enrolled Device.
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_person), person, KeyRole::User, SSH_CONTROL_SUBSYSTEM).await);
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_ea), enrolled_agent, KeyRole::Agent, SSH_CONTROL_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_ua), unenrolled_agent, KeyRole::Agent, SSH_CONTROL_SUBSYSTEM).await);
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_ed), enrolled_device, KeyRole::Device, SSH_CONTROL_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_ud), unenrolled_device, KeyRole::Device, SSH_CONTROL_SUBSYSTEM).await);

        // kaijutsu-audio: live Audio OR User matching live audio/<host>.
        let non_audio_rig = PrincipalId::new();
        let k_bad_audio = make_key();
        auth.lock()
            .add_key_with_role(non_audio_rig, &k_bad_audio, None, KeyRole::Audio)
            .unwrap();
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_audio), audio_rig, KeyRole::Audio, SSH_AUDIO_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_bad_audio), non_audio_rig, KeyRole::Audio, SSH_AUDIO_SUBSYSTEM).await);
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_audio_user), audio_user_host, KeyRole::User, SSH_AUDIO_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_person), person, KeyRole::User, SSH_AUDIO_SUBSYSTEM).await);

        // kaijutsu-video: Video or User.
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_video), video_rig, KeyRole::Video, SSH_VIDEO_SUBSYSTEM).await);
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_person), person, KeyRole::User, SSH_VIDEO_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_ea), enrolled_agent, KeyRole::Agent, SSH_VIDEO_SUBSYSTEM).await);

        // kaijutsu-xr: enrolled Device or User (unenrolled Device refused).
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_ed), enrolled_device, KeyRole::Device, SSH_XR_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_ud), unenrolled_device, KeyRole::Device, SSH_XR_SUBSYSTEM).await);
        assert!(verify_live_subsystem_access(&auth, &kdb, &fp(&k_person), person, KeyRole::User, SSH_XR_SUBSYSTEM).await);
        assert!(!verify_live_subsystem_access(&auth, &kdb, &fp(&k_ea), enrolled_agent, KeyRole::Agent, SSH_XR_SUBSYSTEM).await);
    }

    #[test]
    fn accepted_sockets_disable_nagle() {
        let key = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            .expect("generate a host key");
        assert!(russh_config(key).nodelay, "keystroke-sized writes must not wait on Nagle");
    }

    #[test]
    fn signal_shutdown_waits_for_shell_settlement() {
        const CHILD_DIR: &str = "KAIJUTSU_TEST_SIGNAL_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2)
                .thread_stack_size(kaijutsu_kernel::KAISH_RC_THREAD_STACK).enable_all().build().unwrap();
            runtime.block_on(async {
                use kaijutsu_kernel::mcp::{CallContext, Capability, ContextToolBinding, InstanceId, KernelCallParams};
                let principal = PrincipalId::new();
                let db = kaijutsu_kernel::KernelDb::open(dir.join("kernel.db")).unwrap();
                db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: principal, name: "signal-test".into(), created_at: 1,
                    retired_at: None, handoff_ctx: None, root_ctx: None, root: true,
                }).unwrap();
                drop(db);
                let rc_dir = dir.join("config/rc/signal-test");
                std::fs::create_dir_all(&rc_dir).unwrap();
                std::fs::write(
                    rc_dir.join("authority.toml"),
                    "version = 1\n[native]\ngrants = [\"facade:shell_readonly\"]\n",
                ).unwrap();
                let shared = crate::rpc::create_shared_kernel(None,
                    &crate::config_mounts::ConfigMounts::new(dir.join("config")), Some(&dir), &[], &[]).await.unwrap();
                let context = shared.kernel_db.lock().get_character(principal).unwrap().unwrap().root_ctx.unwrap();
                if !shared.kernel.blocks().contains(context) {
                    shared.kernel.blocks().create_document(context, kaijutsu_kernel::DocumentKind::Conversation, None).unwrap();
                }
                let mut binding = ContextToolBinding::new();
                binding.grant(Capability::Facade("shell_readonly".into()));
                shared.kernel.broker().set_binding(context, binding).await.unwrap();
                spawn_signal_shutdown(Arc::downgrade(&shared));
                let call = CallContext::new(principal, context, kaijutsu_types::SessionId::new(), shared.id);
                let result = shared.kernel.broker().call_tool(KernelCallParams {
                    instance: InstanceId::new("builtin.shell_readonly"), tool: "shell_readonly".into(),
                    arguments: serde_json::json!({"command": "echo started; sleep 30; echo never", "run_in_background": true}),
                }, &call, tokio_util::sync::CancellationToken::new()).await.unwrap();
                let id = result.structured.unwrap()["operation_id"].as_str().unwrap().to_owned();
                let state = shared.kernel.shell_operations().get(&id, context).unwrap().unwrap();
                let jobs = shared.kernel.context_job_manager(context);
                let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while jobs.read_stdout(job.id).await.unwrap().is_empty() { tokio::task::yield_now().await; }
                }).await.unwrap();
                fs::write(dir.join("operation"), id).unwrap();
                assert!(std::process::Command::new("kill").args(["-TERM", &std::process::id().to_string()]).status().unwrap().success());
                tokio::time::sleep(Duration::from_secs(10)).await;
                panic!("signal handler did not exit");
            });
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let log = fs::File::create(dir.path().join("child.log")).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ssh::tests::signal_shutdown_waits_for_shell_settlement", "--nocapture"])
            .env(CHILD_DIR, dir.path()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() { break status; }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("signal shutdown stalled: {}", fs::read_to_string(dir.path().join("child.log")).unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "child failed: {}", fs::read_to_string(dir.path().join("child.log")).unwrap());
        let id = fs::read_to_string(dir.path().join("operation")).unwrap();
        let db = rusqlite::Connection::open_with_flags(dir.path().join("kernel.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        use rusqlite::OptionalExtension;
        let envelope: Option<String> = db.query_row(
            "SELECT envelope_json FROM shell_operations WHERE operation_id=?1 AND completed_at IS NOT NULL",
            [&id], |row| row.get(0),
        ).optional().unwrap();
        let envelope: kaijutsu_types::shell_envelope::ShellEnvelope = serde_json::from_str(
            &envelope.expect("SIGTERM exited before accepted shell settlement committed")).unwrap();
        assert!(envelope.is_error());
        assert_eq!(envelope.exit_code, Some(130));
        assert!(!envelope.stdout.contains("never"));
    }

    /// An `Instant` far enough in the past that any real `Instant::now()`
    /// taken during the test is strictly newer — lets us assert "got stamped"
    /// without sleeping.
    fn stale_instant() -> Instant {
        Instant::now() - Duration::from_secs(3600)
    }

    #[tokio::test]
    async fn activity_stream_stamps_on_read() {
        let last = Rc::new(Cell::new(stale_instant()));
        let before = last.get();
        let mut stream = ActivityStream::new(futures::io::Cursor::new(vec![1u8, 2, 3, 4]), last.clone());

        let mut buf = [0u8; 4];
        let n = stream.read(&mut buf).await.unwrap();

        assert_eq!(n, 4);
        assert!(last.get() > before, "a non-empty read must refresh last_activity");
    }

    #[tokio::test]
    async fn activity_stream_stamps_on_write() {
        let last = Rc::new(Cell::new(stale_instant()));
        let before = last.get();
        let mut stream = ActivityStream::new(futures::io::Cursor::new(Vec::new()), last.clone());

        let n = stream.write(&[1u8, 2, 3]).await.unwrap();

        assert_eq!(n, 3);
        assert!(last.get() > before, "a non-empty write must refresh last_activity");
    }

    #[tokio::test]
    async fn activity_stream_does_not_stamp_on_eof() {
        let last = Rc::new(Cell::new(stale_instant()));
        let before = last.get();
        // Empty cursor: the first read is EOF (Ok(0)).
        let mut stream = ActivityStream::new(futures::io::Cursor::new(Vec::<u8>::new()), last.clone());

        let mut buf = [0u8; 4];
        let n = stream.read(&mut buf).await.unwrap();

        assert_eq!(n, 0);
        assert_eq!(
            last.get(),
            before,
            "an EOF (zero-byte) read must NOT count as activity",
        );
    }

    #[test]
    fn should_warn_idle_only_past_threshold() {
        assert!(!should_warn_idle(Duration::from_secs(0)));
        assert!(!should_warn_idle(RPC_IDLE_WARN_THRESHOLD - Duration::from_secs(1)));
        assert!(should_warn_idle(RPC_IDLE_WARN_THRESHOLD));
        assert!(should_warn_idle(RPC_IDLE_WARN_THRESHOLD + Duration::from_secs(1)));
    }

    /// The error a refused mount produces, or the panic message if it was
    /// accepted.
    fn rw_refusal(dir: &str) -> String {
        match validate_rw_mounts(&[PathBuf::from(dir)]) {
            Err(e) => e,
            Ok(_) => panic!("{dir} must not be accepted as a read-write mount"),
        }
    }

    #[test]
    fn a_read_write_mount_must_be_an_absolute_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            validate_rw_mounts(&[dir.path().to_path_buf()]).unwrap(),
            vec![dir.path().to_path_buf()],
            "an existing absolute directory is what this flag is for"
        );

        let relative = rw_refusal("work/project");
        assert!(relative.contains("absolute"), "{relative}");
        assert!(relative.contains("work/project"), "{relative}");

        let missing = dir.path().join("not-here");
        let error = validate_rw_mounts(std::slice::from_ref(&missing))
            .expect_err("a missing path is refused");
        assert!(error.contains("does not exist"), "{error}");
        assert!(error.contains(&missing.display().to_string()), "{error}");

        let file = dir.path().join("a-file");
        std::fs::write(&file, "x").unwrap();
        let error = validate_rw_mounts(&[file]).expect_err("a file is refused");
        assert!(error.contains("not a directory"), "{error}");
    }

    #[test]
    fn a_read_write_mount_may_not_take_over_a_reserved_root() {
        // `/` read-write would undo the read-only root the whole namespace
        // rests on.
        let root = rw_refusal("/");
        assert!(root.contains("read-only root"), "{root}");

        for reserved in [
            "/config",
            "/config/rc",
            "/config/kernel/deeper",
            "/run",
            "/run/midi",
            "/v",
            "/v/cas",
            "/r",
            "/dev",
        ] {
            let error = rw_refusal(reserved);
            assert!(
                error.contains(reserved) && error.contains("reserved"),
                "{reserved}: {error}"
            );
        }
    }

    #[test]
    fn a_reserved_root_is_matched_at_component_boundaries() {
        // `/configuration` merely starts with `/config`; it is an ordinary
        // directory and must be mountable.
        let dir = tempfile::tempdir().unwrap();
        let lookalike = dir.path().join("runner");
        std::fs::create_dir(&lookalike).unwrap();
        assert!(validate_rw_mounts(&[lookalike]).is_ok());

        let error = rw_refusal("/configuration");
        assert!(
            error.contains("does not exist"),
            "a lookalike is judged as an ordinary path, not a reserved one: {error}"
        );
    }

    #[test]
    fn rpc_reader_options_sets_explicit_bounds() {
        let opts = rpc_reader_options();
        assert_eq!(
            opts.traversal_limit_in_words,
            Some(kaijutsu_types::kaishd::READER_TRAVERSAL_LIMIT_WORDS as usize)
        );
        assert_eq!(opts.nesting_limit, kaijutsu_types::kaishd::READER_NESTING_LIMIT);
        assert!(opts.traversal_limit_in_words.unwrap() < 8 * 1024 * 1024);
        assert!(opts.nesting_limit > 0 && opts.nesting_limit < 64);
    }

    #[test]
    fn a_trailing_slash_is_trimmed_and_repeats_collapse() {
        let dir = tempfile::tempdir().unwrap();
        let with_slash = PathBuf::from(format!("{}/", dir.path().display()));
        assert_eq!(
            validate_rw_mounts(&[with_slash.clone(), dir.path().to_path_buf()]).unwrap(),
            vec![dir.path().to_path_buf()],
            "the same directory named twice is mounted once"
        );
    }
}
