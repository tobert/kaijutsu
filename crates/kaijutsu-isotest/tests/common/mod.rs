//! Shared harness for the isotest suite: boot a real `kaijutsu-server` child
//! process, connect over loopback SSH with `kaijutsu-client`, join the root
//! character's root context. See `crates/kaijutsu-isotest/` for the rationale.
//!
//! `tests/common/mod.rs` (a subdirectory, not a bare `tests/common.rs`) is
//! the standard Rust convention for code shared between integration test
//! binaries without cargo treating it as a test target of its own.
#![allow(dead_code)] // not every test binary uses every helper here

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_client::rpc::KernelHandle;
use kaijutsu_client::{connect_ssh, KeySource, RpcClient, SshConfig};
use kaijutsu_types::{BlockKind, BlockQuery, ContextId, Status};
use russh::keys::{Algorithm, PrivateKey};

/// Skip unless we're inside the contrib/isotest container. Keeps a bare host
/// `cargo test` fast, and keeps this suite from acting on a machine with a
/// live kernel. Returns `true` when the caller should skip (and has already
/// printed why).
pub fn skip_unless_isotest() -> bool {
    if std::env::var("KAIJUTSU_ISOTEST").as_deref() != Ok("1") {
        eprintln!("skipped: run via contrib/isotest (KAIJUTSU_ISOTEST=1)");
        return true;
    }
    false
}

/// Every credential this suite mints carries this label — in the auth.db
/// nick, the pubkey comment, and the SSH username — so nothing it creates
/// can be mistaken for a durable identity.
pub const EPHEMERAL_LABEL: &str = "isotest-ephemeral";

pub fn server_bin() -> PathBuf {
    PathBuf::from(
        std::env::var("KAIJUTSU_SERVER_BIN")
            .expect("KAIJUTSU_SERVER_BIN is set by contrib/isotest"),
    )
}

/// capnp-rpc types are !Send: every test body runs on a current-thread
/// runtime inside a LocalSet, same as kaijutsu-server/tests/common.
pub fn run_local<F: std::future::Future<Output = ()>>(f: F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    rt.block_on(local.run_until(f));
}

/// The harness's setup commands, allowed in the root context it joins.
///
/// The harness tests process isolation and VFS protection, not the gate.
/// Every other statement still meets the shipped policy.
const HARNESS_ROOT_ALLOW: &[&str] = &[
    "kj context set",
    "kj binding allow",
    "/usr/bin/sleep",
    "/usr/bin/timeout",
    "cancel_shell_operation",
];

/// Write `/config/kernel/gate.toml` under `home` before boot: the shipped
/// policy with [`HARNESS_ROOT_ALLOW`] added to its `[root]` allow tier, which
/// covers every context a root character performs. Without it each setup
/// command raises an ask that the root must confirm and the harness never
/// answers (`docs/approval-identity.md`, "Gate policy layers"). The keys join the shipped table,
/// since a second `[root]` table does not parse.
fn write_harness_gate_policy(home: &std::path::Path) {
    let kernel_config = home.join(".config/kaijutsu/config/kernel");
    std::fs::create_dir_all(&kernel_config).expect("create /config/kernel host dir");
    let allow = HARNESS_ROOT_ALLOW.iter().map(|key| format!("  \"{key}\",\n")).collect::<String>();
    let shipped = include_str!("../../../../assets/defaults/gate.toml");
    const ROOT_ALLOW: &str = "\n[root]\nallow = [\n";
    assert_eq!(shipped.matches(ROOT_ALLOW).count(), 1, "the shipped gate.toml has one [root] allow list to extend");
    let policy = shipped.replace(ROOT_ALLOW, &format!("{ROOT_ALLOW}{allow}"));
    std::fs::write(kernel_config.join("gate.toml"), policy).expect("write harness gate.toml");
}

/// A kaijutsu-server child process on its own $HOME, plus the client key the
/// server was taught to accept (`kaijutsu-server init` runs before boot,
/// binding it to the root character — unknown keys are always rejected and
/// there is no registration RPC).
pub struct TestKernel {
    pub child: Child,
    pub home: PathBuf,
    pub port: u16,
    pub key: Arc<PrivateKey>,
}

impl TestKernel {
    pub fn boot(name: &str, port: u16) -> Self {
        let home = std::env::temp_dir().join(format!("isotest-{name}"));
        Self::boot_at(home, port)
    }

    /// Boot on an explicit $HOME — the restart test reuses one across boots.
    ///
    /// The server refuses to start against a `kernel.db` with no live root
    /// character (`docs/character.md`, "Bootstrap: the person creates
    /// themself"), and there is no registration RPC to create one after the
    /// fact. So the order is init-before-boot: run `kaijutsu-server init
    /// --as <name> --key <pubfile>` (the same `$HOME`/XDG env the server
    /// itself will use) to create the root character and bind this test's
    /// key BEFORE the server process ever starts, then spawn it.
    pub fn boot_at(home: PathBuf, port: u16) -> Self {
        std::fs::create_dir_all(&home).expect("create test home");

        // Test rigs ALWAYS use an ephemeral key, clearly labeled as such:
        // generated fresh per boot, never reused, and the label survives
        // into the key comment so a stray entry is unmistakably a throwaway.
        let key = Arc::new(
            PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
                .expect("generate ephemeral client key"),
        );
        let mut pubkey = key.public_key().clone();
        pubkey.set_comment(EPHEMERAL_LABEL);
        let pub_path = home.join("isotest-ephemeral.pub");
        std::fs::write(
            &pub_path,
            pubkey.to_openssh().expect("serialize client pubkey"),
        )
        .expect("write client pubkey");

        let status = Command::new(server_bin())
            .args(["init", "--as", "tester", "--key", pub_path.to_str().unwrap()])
            .env("HOME", &home)
            .status()
            .expect("run init");
        assert!(status.success(), "init failed with {status}");
        write_harness_gate_policy(&home);

        // Server output goes to files under $HOME so `contrib/isotest --keep`
        // debugging can read the story after the fact.
        let out = std::fs::File::create(home.join("server.stdout.log")).unwrap();
        let err = std::fs::File::create(home.join("server.stderr.log")).unwrap();
        let child = Command::new(server_bin())
            .args(["--port", &port.to_string()])
            .env("HOME", &home)
            .env("TMPDIR", &home)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .expect("spawn kaijutsu-server");

        TestKernel { child, home, port, key }
    }

    /// Retry-connect until the listener answers and auth completes. The
    /// server binds its listener during boot; from a child process the
    /// honest readiness signal is a successful authenticated connection.
    pub async fn connect_client(&self, key_source: KeySource) -> RpcClient {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let config = SshConfig {
                host: "127.0.0.1".into(),
                port: self.port,
                username: EPHEMERAL_LABEL.into(),
                key_source: key_source.clone(),
                host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny, // no known_hosts TOFU writes in the container
            };
            match connect_ssh(config).await {
                Ok(client) => return client,
                Err(e) => {
                    if Instant::now() > deadline {
                        panic!(
                            "server on port {} never became connectable: {e}\n--- server.stderr.log:\n{}",
                            self.port,
                            std::fs::read_to_string(self.home.join("server.stderr.log"))
                                .unwrap_or_default()
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// Connect with the in-memory ephemeral key and bind the kernel.
    pub async fn connect(&self) -> KernelHandle {
        let client = self
            .connect_client(KeySource::InMemory(self.key.clone()))
            .await;
        let (kernel, _id) = client.bind_kernel().await.expect("bind_kernel");
        // Leak the RpcClient so its connection outlives this call: dropping
        // it would tear down the transport under the KernelHandle.
        std::mem::forget(client);
        kernel
    }

    pub fn sigkill(&mut self) {
        self.child.kill().expect("SIGKILL server");
        self.child.wait().expect("reap server");
    }

    pub fn sigterm_and_wait(&mut self) {
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait().expect("try_wait server") {
                Some(_) => return,
                None if Instant::now() > deadline => {
                    // SIGTERM is allowed to be un-handled someday-graceful,
                    // but it must not hang; escalate loudly.
                    panic!("server ignored SIGTERM for 10s");
                }
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

/// Join the root character's root context (admin: exec + facade:shell out of
/// the box) and return the handle ready for tool calls. The context's label
/// is the root character's name — `"tester"`, the name `TestKernel::boot_at`
/// passes to `kaijutsu-server init`.
pub async fn join_root(kernel: &KernelHandle) -> ContextId {
    let root = kernel
        .resolve_context_label("tester")
        .await
        .expect("resolve_context_label")
        .expect("the root character's root context exists on a fresh kernel");
    kernel
        .join_context(root.id, "isotest")
        .await
        .expect("join root context");
    root.id
}

/// Start an asynchronous shell operation and return its durable receipt ID.
pub async fn start_bg(kernel: &KernelHandle, context: ContextId, command: &str) -> String {
    let submission = kernel
        .shell_submit(command, context, false)
        .await
        .expect("submit background shell operation");
    assert!(submission.refusal.is_none(), "background shell operation was refused: {:?}", submission.refusal);
    submission.operation_id
}

/// Execute kaish through the retained interactive shell RPC and wait for its
/// durable output block. Host fixtures use std::fs.
pub async fn run_shell(kernel: &KernelHandle, context: ContextId, command: &str) -> String {
    let submission = kernel
        .shell_submit(command, context, false)
        .await
        .unwrap_or_else(|e| panic!("submit shell command `{command}`: {e}"));
    assert!(submission.refusal.is_none(), "setup command was refused: `{command}` -> {:?}", submission.refusal);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let blocks = kernel.get_blocks(context, &BlockQuery::All).await.expect("read shell output");
        if let Some(output) = blocks.iter().find(|block|
            block.kind == BlockKind::ToolResult
                && block.tool_call_id == Some(submission.command_block_id)
                && matches!(block.status, Status::Done | Status::Error)
        ) {
            assert_eq!(output.status, Status::Done,
                "setup command failed: `{command}` -> stdout={:?} stderr={:?}",
                output.content, output.stderr);
            return output.content.clone();
        }
        assert!(Instant::now() < deadline, "shell command did not settle: `{command}`");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Resolve an operation's kaish job id through durable operation metadata.
pub async fn bg_job_id(kernel: &KernelHandle, context: ContextId, bg_id: &str) -> u64 {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let argv = ["wait", "--operation", bg_id, "--timeout", "0"]
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        let result = kernel.execute_kj_quiet(context, &argv).await.expect("read shell operation");
        assert_eq!(result.exit_code, 0, "kj wait failed: {}", result.stderr);
        if let Some(job_id) = result.data.as_ref()
            .and_then(|data| data.pointer("/state/receipt/job_id"))
            .and_then(|value| value.as_str())
        {
            return job_id.parse::<u64>().expect("numeric kaish job id");
        }
        assert!(std::time::Instant::now() < deadline,
            "operation {bg_id} never attached a kaish job: {:?}", result.data);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Resolve an operation's external process-group leader in the container's
/// otherwise-empty PID namespace. The durable job attachment proves startup
/// reached kaish; `/proc` observes the process that lifecycle tests exercise.
pub async fn bg_pid(
    kernel: &KernelHandle,
    context: ContextId,
    bg_id: &str,
    command: &str,
) -> u32 {
    let job_id = bg_job_id(kernel, context, bg_id).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let processes = pids_matching(command);
        if let Some((pid, _)) = processes.first() {
            assert_eq!(processes.len(), 1,
                "job {job_id} has ambiguous external process leaders: {processes:?}");
            return *pid;
        }
        assert!(std::time::Instant::now() < deadline,
            "no external process for job {job_id} matching `{command}`");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Cancel an operation's kaish job through the retained shell surface.
pub async fn cancel_bg(kernel: &KernelHandle, context: ContextId, bg_id: &str) {
    run_shell(kernel, context, &format!("cancel_shell_operation --id '{bg_id}'")).await;
}

// ---------------------------------------------------------------------------
// /proc scanning — the whole point of the empty PID namespace. Used only by
// the process-lifecycle suite (isolation.rs); harmless to have available here.

pub fn proc_pids() -> Vec<u32> {
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .collect()
}

pub fn cmdline(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            String::from_utf8_lossy(&b)
                .split('\0')
                .collect::<Vec<_>>()
                .join(" ")
                .trim()
                .to_string()
        })
        .unwrap_or_default()
}

pub fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

pub fn pids_matching(pattern: &str) -> Vec<(u32, String)> {
    proc_pids()
        .into_iter()
        .map(|p| (p, cmdline(p)))
        .filter(|(_, c)| c.contains(pattern))
        .collect()
}

/// Count ESTABLISHED TCP connections involving `port` (hex-matched against
/// /proc/net/tcp{,6}). Lets the disconnect test *observe* the transport
/// actually closing instead of trusting a client-side drop to imply it.
pub fn established_conns(port: u16) -> usize {
    let needle = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|s| s.lines().skip(1).map(str::to_string).collect::<Vec<_>>())
        .filter(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            // fields: sl local_address rem_address st ...  st 01 = ESTABLISHED
            f.len() > 3 && (f[1].ends_with(&needle) || f[2].ends_with(&needle)) && f[3] == "01"
        })
        .count()
}

pub fn wait_gone(pid: u32, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !pid_alive(pid)
}

/// The free invariant: after teardown, this namespace holds only PID 1
/// (catatonit), ourselves, and whatever the test explicitly allows.
pub fn assert_no_survivors(allowed: &[u32]) {
    let me = std::process::id();
    let survivors: Vec<(u32, String)> = proc_pids()
        .into_iter()
        .filter(|p| *p != 1 && *p != me && !allowed.contains(p))
        .map(|p| (p, cmdline(p)))
        .collect();
    assert!(
        survivors.is_empty(),
        "processes survived teardown: {survivors:?}"
    );
}
