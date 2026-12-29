//! Terminal-fit integration harness support: an ephemeral `kaijutsu-server`
//! plus a real `kaijutsu-tui` binary running inside a pty parsed with `vt100`.
//!
//! `EphemeralServer` runs the server on its own thread/runtime/`LocalSet`.
//! `TuiSession` counts cursor-position queries (`ESC [ 6 n`) and terminal modes
//! so probes can verify invariants without hanging on un-answered queries.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

/// Probes run one at a time. Each owns its own kernel, tempdir, port and
/// pty, so there is no shared state to race on — but seven real SSH
/// handshakes plus seven child processes in flight at once made parallel
/// runs flaky, so every probe takes this guard first. A probe that panicked
/// while holding it must not poison the rest of the run.
pub fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Raise the soft open-file limit once per test process.
///
/// `EphemeralServer` drop cancels the accept loop, but the kernel it built
/// keeps its beat-scheduler thread, runtime worker and SQLite handles for the
/// life of the process (observed: an earlier probe's `kernel.db` is still open
/// during the next; the beat thread owns the kernel and its ingress receiver
/// while the kernel owns the sender). Each probe therefore leaves roughly 15 to
/// 20 descriptors behind, which exhausts macOS's default soft limit of 256 about 16 probes in.
/// The server answers a failed runtime build (EMFILE) with
/// `process::exit(1)`, which libtest reports as "test exited abnormally".
/// Until the server releases a dropped kernel, give the process room for the
/// whole suite.
#[cfg(unix)]
fn raise_open_file_limit() {
    static RAISE: std::sync::Once = std::sync::Once::new();
    RAISE.call_once(|| {
        // macOS refuses RLIM_INFINITY and anything above OPEN_MAX (10240).
        const WANT: libc::rlim_t = 10_240;
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is a valid, writable `rlimit` for the call's duration.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0, "getrlimit(RLIMIT_NOFILE)");
        let target = WANT.min(limit.rlim_max);
        if limit.rlim_cur >= target {
            return;
        }
        limit.rlim_cur = target;
        // SAFETY: `limit` is a valid `rlimit`; raising the soft limit up to the hard limit.
        let rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        assert_eq!(rc, 0, "setrlimit(RLIMIT_NOFILE, {target}): {}", std::io::Error::last_os_error());
    });
}

#[cfg(not(unix))]
fn raise_open_file_limit() {}

// The ephemeral server

/// A `kaijutsu-server` bound to an ephemeral loopback port, running on its
/// own OS thread for the life of this handle. Dropping it cancels the
/// server and joins the thread — every probe gets its own kernel and its
/// own tempdir (`SshServerConfig::ephemeral`'s `TempDirGuard` cleans that up
/// in turn), so probes never share state.
pub struct EphemeralServer {
    pub addr: SocketAddr,
    /// The root key `SshServerConfig::ephemeral` bound for this server; the
    /// server rejects every other key. `write_ephemeral_key` writes it to a
    /// file for the `kaijutsu-tui` binary.
    pub root_key: Arc<russh::keys::PrivateKey>,
    cancel: Arc<tokio::sync::Notify>,
    runtime: tokio::runtime::Handle,
    join: Option<std::thread::JoinHandle<()>>,
}

impl EphemeralServer {
    /// Start the server and block until it has actually bound a port.
    pub fn start() -> Self {
        Self::start_with_kernel_handle().0
    }

    pub fn start_with_kernel_handle() -> (Self, tokio::sync::oneshot::Receiver<kaijutsu_server::SharedKernel>) {
        raise_open_file_limit();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
        let cancel = Arc::new(tokio::sync::Notify::new());
        let cancel_task = cancel.clone();

        let join = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build ephemeral-server runtime");
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind ephemeral port");
                let bound = listener.local_addr().expect("read bound addr");

                let config = kaijutsu_server::SshServerConfig::ephemeral(bound.port());
                // The picker probes fork siblings and changes their placement.
                let rc = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
                for ch in ["performer", "banto"] {
                    let path = rc.join(ch).join("authority.toml");
                    let base = std::fs::read_to_string(&path).ok()
                        .or_else(|| kaijutsu_kernel::authority_seed::authority_template("banto").map(str::to_string))
                        .expect("authority template");
                    let mut out = base.replace("\"fork\", ", "").replace(", \"fork\"", "");
                    out = out.replace("grants = [\n", "grants = [\n    \"fork\",\n    \"operator\",\n");
                    std::fs::create_dir_all(path.parent().unwrap()).expect("create authority dir");
                    std::fs::write(&path, out).expect("seed picker authority.toml");
                }
                ready_tx.send((bound, config.root_key(), tokio::runtime::Handle::current())).expect("report bound addr + key");
                let server = kaijutsu_server::SshServer::new(config);
                tokio::select! {
                    res = server.run_on_listener_with_kernel_sink(listener, kernel_tx) => {
                        if let Err(e) = res {
                            eprintln!("ephemeral kaijutsu-server exited: {e}");
                        }
                    }
                    _ = cancel_task.notified() => {}
                }
            });
        });

        let (addr, root_key, runtime) = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("ephemeral server bound a port");
        (Self { addr, root_key, cancel, runtime, join: Some(join) }, kernel_rx)
    }

    /// Hold this isolated server's single-thread runtime until the guard drops.
    pub fn pause(&self) -> ServerPause {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        self.runtime.spawn(async move {
            let _ = entered_tx.send(());
            let _ = resume_rx.recv();
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).expect("server entered pause");
        ServerPause(resume_tx)
    }
}

pub struct ServerPause(std::sync::mpsc::Sender<()>);

impl Drop for ServerPause {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

impl Drop for EphemeralServer {
    fn drop(&mut self) {
        self.cancel.notify_waiters();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Write `server`'s root key to `<dir>/id_ed25519` in OpenSSH format, for
/// `kaijutsu-tui --key-file <path>`. Returns the key file path.
///
/// Must be `server`'s own key: the server rejects any key its `init` step
/// did not bind.
pub fn write_ephemeral_key(server: &EphemeralServer, dir: &Path) -> PathBuf {
    use russh::keys::ssh_key::LineEnding;

    let encoded = server.root_key.to_openssh(LineEnding::LF).expect("encode key as OpenSSH");
    let path = dir.join("id_ed25519");
    std::fs::write(&path, encoded.as_bytes()).expect("write key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    path
}

/// Run `with` against `server`'s kernel over a client connection of its
/// own, as the root principal the client under test also uses.
fn with_kernel<T>(
    server: &EphemeralServer,
    with: impl AsyncFnOnce(&kaijutsu_client::KernelHandle) -> T,
) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build probe-client runtime");
    // The connection's tasks are dropped with the `LocalSet`, which must
    // happen inside the runtime.
    let _enter = rt.enter();
    let local = tokio::task::LocalSet::new();
    let out = local.block_on(&rt, async {
        let client = kaijutsu_client::connect_ssh(kaijutsu_client::SshConfig {
            host: server.addr.ip().to_string(),
            port: server.addr.port(),
            username: "probe".into(),
            key_source: kaijutsu_client::KeySource::InMemory(server.root_key.clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        })
        .await
        .expect("connect the probe client");
        let (kernel, _) = client.bind_kernel().await.expect("bind the probe client");
        with(&kernel).await
    });
    drop(local);
    out
}

pub fn live_context_ids(server: &EphemeralServer, label: &str) -> Vec<kaijutsu_types::ContextId> {
    with_kernel(server, async |kernel| {
        kernel.list_contexts().await.expect("list contexts").into_iter()
            .filter(|info| !info.archived && info.label == label)
            .map(|info| info.id)
            .collect()
    })
}

/// The blocks the kernel holds across every live context: what a client that
/// authors nothing leaves unchanged.
pub fn kernel_block_count(server: &EphemeralServer) -> usize {
    with_kernel(server, async |kernel| {
        let mut total = 0;
        for info in kernel.list_contexts().await.expect("list contexts") {
            if info.archived {
                continue;
            }
            total += kernel
                .get_blocks(info.id, &kaijutsu_types::BlockQuery::All)
                .await
                .expect("read a context's blocks")
                .len();
        }
        total
    })
}

/// Every context's draft as the kernel holds it for `server`'s root
/// principal: the kernel side of what the client's compose line shows.
pub fn kernel_drafts(server: &EphemeralServer) -> Vec<String> {
    with_kernel(server, async |kernel| {
        let mut drafts = Vec::new();
        for info in kernel.list_contexts().await.expect("list contexts") {
            drafts.push(kernel.get_input_state(info.id).await.expect("read a draft").content);
        }
        drafts
    })
}

/// The text registers the kernel holds for `server`'s root principal, as
/// `(name, text)`.
pub fn kernel_registers(server: &EphemeralServer) -> Vec<(char, String)> {
    with_kernel(server, async |kernel| {
        let cells = kernel.registers_get().await.expect("read the kernel's registers");
        cells.into_iter().map(|cell| (cell.name, cell.text)).collect()
    })
}

/// Write `writes` to the root principal's registers over a connection of
/// its own, which the client under test hears as a push.
pub fn put_registers(server: &EphemeralServer, writes: &[kaijutsu_types::editor::RegisterWrite]) {
    with_kernel(server, async |kernel| {
        kernel.registers_put(writes).await.expect("put register writes");
    })
}

/// Check that every context but the root seat and its model-less MCP hub
/// has a performer, so a submit
/// is accepted rather than refused before it commits. The client under test
/// creates its contexts as the ephemeral kernel's performer character
/// (`--character`), so they have one. The ephemeral kernel has no model, so
/// the turn itself then fails to start, after the user message lands.
pub fn cast_a_performer(server: &EphemeralServer) {
    with_kernel(server, async |kernel| {
        let contexts = kernel.list_contexts().await.expect("list contexts");
        let root = kaijutsu_client::choose_parent(None, &contexts).expect("a root seat").context_id;
        // The hub is the context the root's sheet names.
        let sheet = kernel
            .execute_kj_quiet(root, &["character".to_string(), "show".to_string(), kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT.to_string()])
            .await
            .expect("run kj character show");
        let hub = sheet.data.as_ref().and_then(|data| data.get("mcp_hub_ctx")).and_then(|hub| hub.as_str()).map(str::to_string);
        let played = contexts
            .iter()
            .filter(|info| info.id != root && Some(info.id.to_hex()) != hub);
        for info in played {
            let result = kernel
                .execute_kj_quiet(root, &["context".to_string(), "info".to_string(), info.id.to_hex()])
                .await
                .expect("run kj context info");
            assert_eq!(result.exit_code, 0, "kj context info: {}", result.stderr);
            let performer = result.data.as_ref().and_then(|data| data.get("performer_name")).and_then(|name| name.as_str());
            assert_eq!(
                performer,
                Some(kaijutsu_server::SshServerConfig::EPHEMERAL_PERFORMER),
                "context {} should be performed by the character the client created it as",
                info.label
            );
        }
    })
}

/// Every live context as `(label, performed_by_person, performer_name)`:
/// the wire fact from the listing, and the performer read from the kernel
/// with `kj context info`.
#[allow(dead_code)] // Shared helper: not every test binary that compiles `support` uses it.
pub fn contexts_and_performers(server: &EphemeralServer) -> Vec<(String, bool, Option<String>)> {
    with_kernel(server, async |kernel| {
        let contexts = kernel.list_contexts().await.expect("list contexts");
        let root = kaijutsu_client::choose_parent(None, &contexts).expect("a root seat").context_id;
        let mut out = Vec::new();
        for info in contexts.iter().filter(|info| !info.archived) {
            let result = kernel
                .execute_kj_quiet(root, &["context".to_string(), "info".to_string(), info.id.to_hex()])
                .await
                .expect("run kj context info");
            assert_eq!(result.exit_code, 0, "kj context info: {}", result.stderr);
            let performer = result
                .data
                .as_ref()
                .and_then(|data| data.get("performer_name"))
                .and_then(|name| name.as_str())
                .map(str::to_string);
            out.push((info.label.clone(), info.performed_by_person, performer));
        }
        out
    })
}

/// Grant the `operator` capability to the context labelled `label`, from the
/// root seat. `kj context create` needs it, and a coder seat holds none.
#[allow(dead_code)] // Shared helper: not every test binary that compiles `support` uses it.
pub fn grant_operator(server: &EphemeralServer, label: &str) {
    with_kernel(server, async |kernel| {
        let contexts = kernel.list_contexts().await.expect("list contexts");
        let root = kaijutsu_client::choose_parent(None, &contexts).expect("a root seat").context_id;
        let target = contexts.iter().find(|info| info.label == label).unwrap_or_else(|| panic!("no context {label}")).id;
        let argv: Vec<String> = ["binding", "allow", "operator", &target.to_hex()].iter().map(|a| a.to_string()).collect();
        let result = kernel.execute_kj_quiet(root, &argv).await.expect("run kj");
        assert_eq!(result.exit_code, 0, "kj {argv:?}: {}", result.stderr);
    })
}

/// Make a console played by the ephemeral kernel's performer, then
/// push `text` into it from the root seat. The drift lands held, with an
/// ask for the root principal the client under test also uses.
#[allow(dead_code)] // Shared helper: not every test binary that compiles `support` uses it.
pub fn drift_into_a_root_console(server: &EphemeralServer, text: &str) {
    with_kernel(server, async |kernel| {
        let contexts = kernel.list_contexts().await.expect("list contexts");
        let root = kaijutsu_client::choose_parent(None, &contexts).expect("a root seat").context_id;
        for argv in [
            vec!["context", "create", kaijutsu_server::SshServerConfig::EPHEMERAL_PERFORMER, "--name", "console"],
            // The console is the context the root's sheet points at.
            vec!["character", "set", kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT, "--console", "console"],
            vec!["drift", "push", "console", text],
        ] {
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            let result = kernel.execute_kj_quiet(root, &argv).await.expect("run kj");
            assert_eq!(result.exit_code, 0, "kj {argv:?}: {}", result.stderr);
        }
    })
}

// The pty session

/// The real `kaijutsu-tui` binary, running inside a pty, with its output
/// parsed live by a `vt100::Parser`.
pub struct TuiSession {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    parser: Arc<Mutex<vt100::Parser>>,
    reader: Option<std::thread::JoinHandle<()>>,
    /// Cursor-position requests seen since the session started. The client
    /// sends none; the count is the probe's receipt.
    cursor_queries: Arc<AtomicUsize>,
    /// Synchronized updates begun (`ESC [ ? 2026 h`) less those ended
    /// (`ESC [ ? 2026 l`). Zero whenever the client is between frames — a
    /// terminal left inside an update shows nothing at all.
    sync_depth: Arc<Mutex<i64>>,
    /// Alternate scroll (DECSET 1007) enables and disables seen so far, in
    /// that order — the client turns it on with the screen and off again on
    /// the way out.
    alt_scroll: Arc<Mutex<(usize, usize)>>,
    /// Focus reporting (DECSET 1004) enables and disables seen so far, the
    /// same shape as `alt_scroll` and sent in the same places.
    focus_reporting: Arc<Mutex<(usize, usize)>>,
    /// The text of every window-title write (OSC 0 and OSC 2), in order.
    titles: Arc<Mutex<Vec<String>>>,
    /// `(pushes, pops)` of xterm's title stack (`CSI 22 ; 0 t` /
    /// `CSI 23 ; 0 t`) — the client pushes with the screen and pops on the
    /// way out, so the shell's own title comes back.
    title_stack: Arc<Mutex<(usize, usize)>>,
    /// `(pushes, pops)` of the kitty keyboard-enhancement flag stack
    /// (`CSI > 1 u` / `CSI < 1 u`) — pushed with the screen only when
    /// `--kitty-keyboard` asked for it, popped on the way out, the same
    /// shape as `title_stack`.
    keyboard_enhancement: Arc<Mutex<(usize, usize)>>,
    /// Keyboard-enhancement queries seen (`CSI ? u`, kitty's
    /// `supports_keyboard_enhancement`). The client never sends one — it
    /// requests the protocol or does not, but never probes for it
    /// (`the_client_never_asks_where_the_cursor_is`).
    keyboard_queries: Arc<AtomicUsize>,
    /// Keyboard-enhancement pushes and pops that arrived while the
    /// alternate screen was NOT active. Kitty keeps one flag stack per
    /// screen buffer, so a push before `?1049h` or a pop after `?1049l`
    /// lands on the primary screen's stack and leaks to the shell; the
    /// client orders them inside the screen, and this must stay zero.
    keyboard_off_screen: Arc<AtomicUsize>,
    /// Desktop notifications written: `(OSC 777, OSC 9)`. An ask that lands
    /// while the terminal is unfocused writes one of each.
    notifications: Arc<Mutex<(usize, usize)>>,
    /// The decoded text of every clipboard write (`ESC ] 52 ; c ; <base64>
    /// BEL`) seen so far. A yank is the only caller, so this is exactly what
    /// went to the clipboard.
    clipboard: Arc<Mutex<Vec<String>>>,
    /// The client's own log ([`Self::log_path`]); [`Self::dump`] ends with
    /// its tail.
    log: PathBuf,
    rows: u16,
    cols: u16,
}

/// How many lines of the client's log [`TuiSession::dump`] appends.
const LOG_TAIL_LINES: usize = 40;

/// How much scrollback the parser keeps. Generous relative to what any
/// probe here prints — a few completed blocks plus the picker's own churn.
const SCROLLBACK_LINES: usize = 500;

impl TuiSession {
    /// Spawn `kaijutsu-tui` against `server`, authenticating with the key at
    /// `key_path`, inside a `rows`x`cols` pty.
    pub fn spawn(server: SocketAddr, key_path: &Path, rows: u16, cols: u16) -> Self {
        Self::spawn_with(server, key_path, rows, cols, &[], &[])
    }

    /// Like [`spawn`](Self::spawn), as the root character itself: no
    /// `--character` and no `--context`, so the client opens the root's own
    /// console, the way a person starts it on a new install.
    #[allow(dead_code)] // Shared helper: not every test binary that compiles `support` uses it.
    pub fn spawn_as_root(server: SocketAddr, key_path: &Path, rows: u16, cols: u16) -> Self {
        Self::spawn_seat(server, key_path, rows, cols, &[], &[], false)
    }

    /// Like [`spawn`](Self::spawn), with extra environment for the binary —
    /// the probe hooks `run.rs` reads at startup (`KAIJUTSU_TUI_PROBE_PANIC`)
    /// and `RUST_LOG`, which raises what reaches [`Self::log_path`].
    pub fn spawn_with_env(server: SocketAddr, key_path: &Path, rows: u16, cols: u16, env: &[(&str, &str)]) -> Self {
        Self::spawn_with(server, key_path, rows, cols, env, &[])
    }

    /// Like [`spawn`](Self::spawn), with extra CLI arguments — `--kitty-
    /// keyboard`, for the probes that need the flag on.
    pub fn spawn_with_args(server: SocketAddr, key_path: &Path, rows: u16, cols: u16, args: &[&str]) -> Self {
        Self::spawn_with(server, key_path, rows, cols, &[], args)
    }

    /// Where `--log` sends the client's diagnostics: beside the key, so a
    /// probe can read what the client recorded about itself, and a failing
    /// probe's [`Self::dump`] shows its tail. The level is
    /// `warn,kaijutsu_tui=debug` unless the probe sets `RUST_LOG`, or the run
    /// sets `KAIJUTSU_TEST_TUI_LOG` for every session.
    pub fn log_path(key_path: &Path) -> PathBuf {
        key_path.with_file_name("tui.log")
    }

    /// The directory the client under test is given as `XDG_<kind>_HOME`
    /// (`data`, `state`, `cache`, `config`): beside its key, so nothing it
    /// reads or seeds is shared with a real client on the same host.
    pub fn xdg_home(key_path: &Path, kind: &str) -> PathBuf {
        key_path.with_file_name("xdg").join(kind)
    }

    /// Where the client under test keeps `<dir>/kaijutsu/...` data files. The
    /// `dirs` crate honors `XDG_DATA_HOME` only off macOS; there it follows
    /// `$HOME`, which `spawn_seat` points beside the key.
    pub fn data_home(key_path: &Path) -> PathBuf {
        if cfg!(target_os = "macos") {
            Self::macos_home(key_path).join("Library").join("Application Support")
        } else {
            Self::xdg_home(key_path, "data")
        }
    }

    fn macos_home(key_path: &Path) -> PathBuf {
        key_path.with_file_name("home")
    }

    fn spawn_with(
        server: SocketAddr,
        key_path: &Path,
        rows: u16,
        cols: u16,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        Self::spawn_seat(server, key_path, rows, cols, env, args, true)
    }

    /// `as_performer`: open `probe` as [`kaijutsu_server::SshServerConfig::EPHEMERAL_PERFORMER`];
    /// otherwise open the root's own console with no `--character`.
    fn spawn_seat(
        server: SocketAddr,
        key_path: &Path,
        rows: u16,
        cols: u16,
        env: &[(&str, &str)],
        args: &[&str],
        as_performer: bool,
    ) -> Self {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .expect("open pty");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_kaijutsu-tui"));
        cmd.arg("--host");
        cmd.arg(server.ip().to_string());
        cmd.arg("--port");
        cmd.arg(server.port().to_string());
        cmd.arg("--user");
        cmd.arg("test_user");
        if as_performer {
            cmd.arg("--character");
            cmd.arg(kaijutsu_server::SshServerConfig::EPHEMERAL_PERFORMER);
        }
        cmd.arg("--insecure");
        cmd.arg("--key-file");
        cmd.arg(key_path);
        if as_performer {
            cmd.arg("--context");
            cmd.arg("probe");
        }
        cmd.arg("--connect-timeout");
        cmd.arg("30");
        // The log goes beside the key rather than into the state directory
        // of whoever runs the suite; a failing probe can read it there.
        cmd.arg("--log");
        cmd.arg(Self::log_path(key_path));
        for arg in args {
            cmd.arg(arg);
        }
        // `kaijutsu_tui=debug` names the key-path decisions (a submit, a
        // context watched), so a failing probe's dump says what the client
        // did. `KAIJUTSU_TEST_TUI_LOG` raises it for a whole run, for
        // example with `kaijutsu_client=debug`.
        let level = std::env::var("KAIJUTSU_TEST_TUI_LOG").unwrap_or_else(|_| "warn,kaijutsu_tui=debug".into());
        cmd.env("RUST_LOG", level);
        // The client's per-installation state (its client id, log directory,
        // CAS cache) lives beside the key rather than in the directories of
        // whoever runs the suite, which a real client on the host shares.
        for (var, kind) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_CONFIG_HOME", "config"),
        ] {
            cmd.env(var, Self::xdg_home(key_path, kind));
        }
        // macOS ignores the XDG variables above, so `$HOME` moves too, or the
        // client would seed its id and state into the real user's Library.
        if cfg!(target_os = "macos") {
            // `portable_pty` starts the child in `$HOME` unless told otherwise.
            let home = Self::macos_home(key_path);
            std::fs::create_dir_all(&home).expect("create the client's HOME");
            cmd.env("HOME", home);
        }
        cmd.env("TERM", "xterm-256color");
        // These probes inspect SGR styling. Individual probes can opt into
        // a monochrome environment through the overrides below.
        cmd.env_remove("NO_COLOR");
        for (key, value) in env {
            cmd.env(key, value);
        }

        let child = pair.slave.spawn_command(cmd).expect("spawn kaijutsu-tui");
        // Drop the parent's slave-side handle so the master sees EOF when
        // the child exits, rather than holding the pty open forever.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().expect("clone pty reader");
        let writer: Box<dyn Write + Send> = pair.master.take_writer().expect("take pty writer");
        let writer = Arc::new(Mutex::new(writer));

        let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, SCROLLBACK_LINES)));

        let cursor_queries = Arc::new(AtomicUsize::new(0));
        let sync_depth = Arc::new(Mutex::new(0i64));
        let alt_scroll = Arc::new(Mutex::new((0usize, 0usize)));
        let focus_reporting = Arc::new(Mutex::new((0usize, 0usize)));
        let titles = Arc::new(Mutex::new(Vec::new()));
        let title_stack = Arc::new(Mutex::new((0usize, 0usize)));
        let keyboard_enhancement = Arc::new(Mutex::new((0usize, 0usize)));
        let keyboard_queries = Arc::new(AtomicUsize::new(0));
        let keyboard_off_screen = Arc::new(AtomicUsize::new(0));
        let notifications = Arc::new(Mutex::new((0usize, 0usize)));
        let clipboard = Arc::new(Mutex::new(Vec::new()));
        let reader_parser = parser.clone();
        let reader_writer = writer.clone();
        let reader_count = cursor_queries.clone();
        let counts = Counts {
            sync_depth: sync_depth.clone(),
            alt_scroll: alt_scroll.clone(),
            focus_reporting: focus_reporting.clone(),
            titles: titles.clone(),
            title_stack: title_stack.clone(),
            keyboard_enhancement: keyboard_enhancement.clone(),
            keyboard_queries: keyboard_queries.clone(),
            keyboard_off_screen: keyboard_off_screen.clone(),
            on_alt_screen: AtomicBool::new(false),
            notifications: notifications.clone(),
            clipboard: clipboard.clone(),
        };
        let reader = std::thread::spawn(move || {
            read_loop(reader, reader_parser, reader_writer, reader_count, counts)
        });

        Self {
            child,
            master: pair.master,
            writer,
            parser,
            reader: Some(reader),
            cursor_queries,
            sync_depth,
            alt_scroll,
            focus_reporting,
            titles,
            title_stack,
            keyboard_enhancement,
            keyboard_queries,
            keyboard_off_screen,
            notifications,
            clipboard,
            log: Self::log_path(key_path),
            rows,
            cols,
        }
    }

    /// Write raw bytes to the pty as if typed: `"hello"`, `"\x01\""` for
    /// Ctrl+A then `"`, `"\x03\x03"` for Ctrl+C twice, `"\x1b"` for Esc.
    pub fn send(&self, raw: &str) {
        let mut w = self.writer.lock().expect("writer lock");
        w.write_all(raw.as_bytes()).expect("write to pty");
        w.flush().expect("flush pty writer");
    }

    /// Resize the pty (which raises SIGWINCH for the child, same as a real
    /// terminal resize) and the parser's idea of the screen size to match.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .expect("resize pty");
        self.parser.lock().expect("parser lock").screen_mut().set_size(rows, cols);
        self.rows = rows;
        self.cols = cols;
    }

    /// The visible screen, one string per row, left-to-right, no formatting.
    pub fn screen_text(&self) -> Vec<String> {
        let p = self.parser.lock().expect("parser lock");
        p.screen().rows(0, self.cols).collect()
    }

    /// `(scrollback, visible)` captured under a single lock acquisition, so
    /// the two agree on exactly the same moment.
    ///
    /// The client owns the alternate screen, whose scrollback a terminal
    /// does not keep, so the scrollback half describes the screen the shell
    /// had: what a probe reads after the client has exited, or what it
    /// printed before taking the screen.
    pub fn history_snapshot(&self) -> (Vec<String>, Vec<String>) {
        let mut p = self.parser.lock().expect("parser lock");
        let cols = self.cols;
        let visible: Vec<String> = p.screen().rows(0, cols).collect();

        p.screen_mut().set_scrollback(usize::MAX);
        let total = p.screen().scrollback();
        let mut scrollback = Vec::with_capacity(total);
        let mut offset = total;
        while offset > 0 {
            p.screen_mut().set_scrollback(offset);
            if let Some(row) = p.screen().rows(0, cols).next() {
                scrollback.push(row);
            }
            offset -= 1;
        }
        p.screen_mut().set_scrollback(0);
        (scrollback, visible)
    }

    /// Poll `pred` against the live screen until it returns true or
    /// `timeout` elapses. Returns whether it matched.
    pub fn wait_until<F>(&self, timeout: Duration, pred: F) -> bool
    where
        F: Fn(&vt100::Screen) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let p = self.parser.lock().expect("parser lock");
                if pred(p.screen()) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Cursor-position requests (`ESC [ 6 n`) the client has sent so far.
    pub fn cursor_queries(&self) -> usize {
        self.cursor_queries.load(Ordering::SeqCst)
    }

    /// Keyboard-enhancement queries (`ESC [ ? u`) sent so far (expected 0:
    /// requested via `--kitty-keyboard` rather than probed).
    pub fn keyboard_queries(&self) -> usize {
        self.keyboard_queries.load(Ordering::SeqCst)
    }

    /// Keyboard-enhancement pushes and pops that landed while the
    /// alternate screen was not active — on the primary screen's flag
    /// stack, where they would leak to the shell. Always zero: the client
    /// pushes after `?1049h` and pops before `?1049l` (`run::enter_terminal`,
    /// `run::restore_terminal`, `run::suspend`).
    pub fn keyboard_off_screen(&self) -> usize {
        self.keyboard_off_screen.load(Ordering::SeqCst)
    }

    /// Synchronized updates the client began and has not ended. Any value
    /// but zero at rest means a frame left the terminal holding its paint.
    pub fn sync_updates_open(&self) -> i64 {
        *self.sync_depth.lock().expect("sync depth lock")
    }

    /// `(enables, disables)` of alternate scroll (DECSET 1007) seen so far.
    pub fn alternate_scroll(&self) -> (usize, usize) {
        *self.alt_scroll.lock().expect("alt scroll lock")
    }

    /// `(enables, disables)` of focus reporting (DECSET 1004) seen so far.
    pub fn focus_reporting(&self) -> (usize, usize) {
        *self.focus_reporting.lock().expect("focus reporting lock")
    }

    /// Every window title the client has set so far, in order.
    pub fn titles(&self) -> Vec<String> {
        self.titles.lock().expect("titles lock").clone()
    }

    /// `(pushes, pops)` of the xterm title stack seen so far.
    pub fn title_stack(&self) -> (usize, usize) {
        *self.title_stack.lock().expect("title stack lock")
    }

    /// `(pushes, pops)` of the kitty keyboard-enhancement flag stack
    /// (`CSI > 1 u` / `CSI < 1 u`) seen so far — zero unless the session was
    /// spawned with `--kitty-keyboard`.
    pub fn keyboard_enhancement(&self) -> (usize, usize) {
        *self.keyboard_enhancement.lock().expect("keyboard enhancement lock")
    }

    /// `(OSC 777, OSC 9)` desktop notifications written so far.
    pub fn notifications(&self) -> (usize, usize) {
        *self.notifications.lock().expect("notifications lock")
    }

    /// Every clipboard write (OSC 52) the client has made so far, decoded.
    pub fn clipboard(&self) -> Vec<String> {
        self.clipboard.lock().expect("clipboard lock").clone()
    }

    /// Rows of the transcript area painted in reverse — the reader's own
    /// line while the view is off the tail.
    pub fn reader_rows(&self, transcript_rows: usize) -> Vec<usize> {
        let p = self.parser.lock().expect("parser lock");
        reader_rows(p.screen(), transcript_rows)
    }

    /// Rows of the transcript area carrying a background — the `v` mark's
    /// paint, which nothing else above the band uses.
    pub fn marked_rows(&self, transcript_rows: usize) -> Vec<usize> {
        let p = self.parser.lock().expect("parser lock");
        marked_rows(p.screen(), transcript_rows)
    }

    /// Whether the client has turned bracketed paste on (DECSET 2004).
    pub fn bracketed_paste(&self) -> bool {
        self.parser.lock().expect("parser lock").screen().bracketed_paste()
    }

    /// Whether the parsed terminal is on the alternate screen buffer.
    pub fn on_alternate_screen(&self) -> bool {
        self.parser.lock().expect("parser lock").screen().alternate_screen()
    }

    /// Whether the pty's line discipline is cooked — `ICANON` and `ECHO`
    /// both on, the way a shell expects to find it. Read through the master
    /// side, which on Linux reports the slave's termios, so it can be read
    /// after the child has exited.
    #[cfg(unix)]
    pub fn cooked(&self) -> Option<bool> {
        use std::os::unix::io::RawFd;
        let fd: RawFd = self.master.as_raw_fd()?;
        // SAFETY: `termios` is plain data and `tcgetattr` only writes into it.
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
            return None;
        }
        Some(term.c_lflag & libc::ICANON != 0 && term.c_lflag & libc::ECHO != 0)
    }

    /// The child process's pid, for a probe that needs to inspect its OS
    /// process state directly (`Ctrl+Z`'s suspend: `portable_pty` has no
    /// "is this job stopped" query of its own).
    pub fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Block until the child exits or `timeout` elapses.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<portable_pty::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A labeled, line-numbered rendering of the current screen, for
    /// assertion failure messages — a failing probe should print the screen
    /// it actually saw.
    pub fn dump(&self, label: &str) -> String {
        let mut out = format!("--- {label} ({}x{}) ---\n", self.rows, self.cols);
        for (i, line) in self.screen_text().iter().enumerate() {
            out.push_str(&format!("{i:3} | {line}\n"));
        }
        let log = std::fs::read_to_string(&self.log).unwrap_or_else(|e| format!("(unreadable: {e})\n"));
        let lines: Vec<&str> = log.lines().collect();
        out.push_str(&format!("--- client log tail ({}) ---\n", self.log.display()));
        for line in &lines[lines.len().saturating_sub(LOG_TAIL_LINES)..] {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Feed pty output into the parser, counting and answering every
/// cursor-position query (`ESC [ 6 n`, CSI DSR) as it arrives.
///
/// The client sends none: a full-screen viewport never asks where the
/// cursor is, which is what `the_client_never_asks_where_the_cursor_is`
/// proves. The answer stays so that a query from anywhere is a counted
/// fact rather than a hang — crossterm fails a blocked read after two
/// seconds with "the cursor position could not be read within a normal
/// duration", which would read as a timeout rather than as the query it is.
///
/// Bytes are fed to the parser incrementally, up to and including each
/// query, so the reported position reflects the screen state at the moment
/// the query was made rather than whatever arrived after it in the same
/// read. A small tail is held back between reads in case a query's bytes
/// are split across two `read()` calls.
fn read_loop(
    mut reader: Box<dyn Read + Send>,
    parser: Arc<Mutex<vt100::Parser>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    queries: Arc<AtomicUsize>,
    counts: Counts,
) {
    const DSR_CURSOR: &[u8] = b"\x1b[6n";
    let mut buf = [0u8; 4096];
    let mut carry: Vec<u8> = Vec::new();

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        carry.extend_from_slice(&buf[..n]);
        counts.fold(&buf[..n]);

        while let Some(pos) = find_subslice(&carry, DSR_CURSOR) {
            let split_at = pos + DSR_CURSOR.len();
            let head: Vec<u8> = carry.drain(..split_at).collect();
            let (row, col) = {
                let mut p = parser.lock().expect("parser lock");
                p.process(&head);
                p.screen().cursor_position()
            };
            queries.fetch_add(1, Ordering::SeqCst);
            let reply = format!("\x1b[{};{}R", row + 1, col + 1);
            if let Ok(mut w) = writer.lock() {
                let _ = w.write_all(reply.as_bytes());
                let _ = w.flush();
            }
        }

        // No complete query left in `carry`. Feed everything except a short
        // tail that might be the front half of a query split across reads.
        let keep = carry.len().saturating_sub(DSR_CURSOR.len() - 1);
        if keep > 0 {
            let head: Vec<u8> = carry.drain(..keep).collect();
            parser.lock().expect("parser lock").process(&head);
        }
    }

    if !carry.is_empty() {
        parser.lock().expect("parser lock").process(&carry);
    }
}

/// The tallies the read loop keeps over the raw byte stream, for the
/// sequences `vt100` does not model.
///
/// Counted on the raw stream rather than through the parser. A read boundary
/// inside a sequence would miscount; the client writes each one in a single
/// `execute!` or a single `write_all`, so the bytes arrive whole.
struct Counts {
    sync_depth: Arc<Mutex<i64>>,
    alt_scroll: Arc<Mutex<(usize, usize)>>,
    focus_reporting: Arc<Mutex<(usize, usize)>>,
    titles: Arc<Mutex<Vec<String>>>,
    title_stack: Arc<Mutex<(usize, usize)>>,
    keyboard_enhancement: Arc<Mutex<(usize, usize)>>,
    keyboard_queries: Arc<AtomicUsize>,
    keyboard_off_screen: Arc<AtomicUsize>,
    /// Whether the last `?1049h`/`?1049l` seen left the alternate screen
    /// active — carried across read chunks, since a push and the screen
    /// switch it must follow need not arrive in one read.
    on_alt_screen: AtomicBool,
    notifications: Arc<Mutex<(usize, usize)>>,
    clipboard: Arc<Mutex<Vec<String>>>,
}

impl Counts {
    fn fold(&self, bytes: &[u8]) {
        let count = |needle: &[u8]| occurrences(bytes, needle);

        let delta = count(b"\x1b[?2026h") as i64 - count(b"\x1b[?2026l") as i64;
        if delta != 0 {
            let mut depth = self.sync_depth.lock().expect("sync depth lock");
            // Ending an update the terminal never began is a no-op for the
            // terminal, so it is one here: the depth floors at zero.
            *depth = (*depth + delta).max(0);
        }

        let (on, off) = (count(b"\x1b[?1007h"), count(b"\x1b[?1007l"));
        if on + off > 0 {
            let mut seen = self.alt_scroll.lock().expect("alt scroll lock");
            seen.0 += on;
            seen.1 += off;
        }

        let (on, off) = (count(b"\x1b[?1004h"), count(b"\x1b[?1004l"));
        if on + off > 0 {
            let mut seen = self.focus_reporting.lock().expect("focus reporting lock");
            seen.0 += on;
            seen.1 += off;
        }

        let (push, pop) = (count(b"\x1b[22;0t"), count(b"\x1b[23;0t"));
        if push + pop > 0 {
            let mut seen = self.title_stack.lock().expect("title stack lock");
            seen.0 += push;
            seen.1 += pop;
        }

        // `CSI > 1 u` (`PushKeyboardEnhancementFlags(DISAMBIGUATE_ESCAPE_
        // CODES)`) and `CSI < 1 u` (`PopKeyboardEnhancementFlags`) —
        // crossterm 0.29's exact bytes for the one flag combination this
        // client ever pushes.
        let (push, pop) = (count(b"\x1b[>1u"), count(b"\x1b[<1u"));
        if push + pop > 0 {
            let mut seen = self.keyboard_enhancement.lock().expect("keyboard enhancement lock");
            seen.0 += push;
            seen.1 += pop;
        }
        let queried = count(b"\x1b[?u");
        if queried > 0 {
            self.keyboard_queries.fetch_add(queried, Ordering::SeqCst);
        }
        // Order matters for the flag stack: walk the screen switches and
        // the pushes/pops in the order they were written, and count every
        // push or pop that lands while the primary screen is showing.
        let mut marks: Vec<(usize, bool, bool)> = Vec::new(); // (pos, is_screen_switch, on)
        for (needle, is_screen, on) in [
            (&b"\x1b[?1049h"[..], true, true),
            (&b"\x1b[?1049l"[..], true, false),
            (&b"\x1b[>1u"[..], false, true),
            (&b"\x1b[<1u"[..], false, false),
        ] {
            let mut from = 0;
            while let Some(at) = find_subslice(&bytes[from..], needle) {
                marks.push((from + at, is_screen, on));
                from += at + needle.len();
            }
        }
        if !marks.is_empty() {
            marks.sort_by_key(|m| m.0);
            let mut on_alt = self.on_alt_screen.load(Ordering::SeqCst);
            let mut off_screen = 0;
            for (_, is_screen, on) in marks {
                if is_screen {
                    on_alt = on;
                } else if !on_alt {
                    off_screen += 1;
                }
            }
            self.on_alt_screen.store(on_alt, Ordering::SeqCst);
            if off_screen > 0 {
                self.keyboard_off_screen.fetch_add(off_screen, Ordering::SeqCst);
            }
        }

        let (osc777, osc9) = (count(b"\x1b]777;notify;"), count(b"\x1b]9;"));
        if osc777 + osc9 > 0 {
            let mut seen = self.notifications.lock().expect("notifications lock");
            seen.0 += osc777;
            seen.1 += osc9;
        }

        self.fold_titles(bytes);
        self.fold_clipboard(bytes);
    }

    /// Decode every window-title write in `bytes`: OSC 0 (icon and title)
    /// and OSC 2 (title), terminated by BEL or ST.
    ///
    /// OSC 9 shares the `ESC ]` introducer and not the number, so a
    /// notification never counts as a title.
    fn fold_titles(&self, bytes: &[u8]) {
        for introducer in [b"\x1b]0;".as_slice(), b"\x1b]2;".as_slice()] {
            let mut rest = bytes;
            while let Some(at) = find_subslice(rest, introducer) {
                let body = &rest[at + introducer.len()..];
                let Some(end) = body
                    .iter()
                    .position(|b| *b == 0x07)
                    .or_else(|| find_subslice(body, b"\x1b\\"))
                else {
                    break;
                };
                if let Ok(text) = std::str::from_utf8(&body[..end]) {
                    self.titles.lock().expect("titles lock").push(text.to_string());
                }
                rest = &body[end..];
            }
        }
    }

    /// Decode every complete OSC 52 write in `bytes`: the base64 between
    /// `ESC ] 52 ; c ;` and the BEL the client terminates it with.
    fn fold_clipboard(&self, bytes: &[u8]) {
        const OSC52: &[u8] = b"\x1b]52;c;";
        let mut rest = bytes;
        while let Some(at) = find_subslice(rest, OSC52) {
            let body = &rest[at + OSC52.len()..];
            let Some(end) = body.iter().position(|b| *b == 0x07) else { break };
            if let Some(text) = base64_decode(&body[..end]) {
                self.clipboard.lock().expect("clipboard lock").push(text);
            }
            rest = &body[end..];
        }
    }
}

/// Rows of the transcript area painted in reverse — the reader's own line.
///
/// Free rather than a method, because a `wait_until` predicate is handed the
/// screen with the parser already locked and that lock is not reentrant.
pub fn reader_rows(screen: &vt100::Screen, transcript_rows: usize) -> Vec<usize> {
    painted_rows(screen, transcript_rows, |cell| cell.inverse())
}

/// Rows of the transcript area carrying a background — the `v` mark's paint.
pub fn marked_rows(screen: &vt100::Screen, transcript_rows: usize) -> Vec<usize> {
    painted_rows(screen, transcript_rows, |cell| {
        !cell.inverse() && cell.bgcolor() != vt100::Color::Default
    })
}

fn painted_rows<F: Fn(&vt100::Cell) -> bool>(
    screen: &vt100::Screen,
    transcript_rows: usize,
    paint: F,
) -> Vec<usize> {
    let (rows, cols) = screen.size();
    (0..transcript_rows.min(usize::from(rows)))
        .filter(|&row| {
            (0..cols).any(|col| {
                screen
                    .cell(u16::try_from(row).unwrap_or(u16::MAX), col)
                    .is_some_and(&paint)
            })
        })
        .collect()
}

/// Standard padded base64, the alphabet `copy::osc52_sequence` writes.
/// `None` on anything that is not one — a probe should say "that was not
/// base64" rather than compare against a silently emptied string.
fn base64_decode(data: &[u8]) -> Option<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    for chunk in data.chunks(4) {
        let pad = chunk.iter().filter(|b| **b == b'=').count();
        let mut n = 0u32;
        for (i, byte) in chunk.iter().enumerate() {
            let six = if *byte == b'=' { 0 } else { ALPHABET.iter().position(|a| a == byte)? as u32 };
            n |= six << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    String::from_utf8(out).ok()
}

fn occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    haystack.windows(needle.len()).filter(|w| *w == needle).count()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
