//! End-to-end tests for `kaijutsu-acp sidecar`.
//!
//! Run with:
//! `cargo test -p kaijutsu-acp --features test-fixtures --test sidecar_e2e`

#![cfg(feature = "test-fixtures")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kaijutsu_kernel::invocation::Invocation;
use kaijutsu_kernel::kernel_db::{CharacterRow, ContextPlacement, KernelDb};
use kaijutsu_kernel::llm::stream::StreamEvent;
use kaijutsu_kernel::llm::{MockClient, Provider};
use kaijutsu_kernel::{Kernel, KjCaller, KjResult};
use kaijutsu_server::bootstrap::{BackendChoice, BootstrapOptions, bootstrap};
use kaijutsu_server::{SshServer, SshServerConfig};
use kaijutsu_types::{BlockKind, ContextId, PrincipalId, Role, SessionId};
use serde_json::{Value, json};

const ACP_BIN: &str = env!("CARGO_BIN_EXE_kaijutsu-acp");
const ACP_FIXTURE: &str = env!("CARGO_BIN_EXE_acp-agent-fixture");
const ROOT: &str = "ann";
const PERFORMER_ACTOR: &str = "actor";
const ASK_EVERYTHING_GATE: &str = "[global]\n";
const TIMEOUT: Duration = Duration::from_secs(30);

type Db = Arc<parking_lot::Mutex<KernelDb>>;
type KjCmd = (Vec<String>, tokio::sync::oneshot::Sender<KjResult>);

struct TestKernel {
    port: u16,
    db: Db,
    kernel: Arc<Kernel>,
    kj_tx: tokio::sync::mpsc::UnboundedSender<KjCmd>,
    dir: tempfile::TempDir,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestKernel {
    fn start(script: Vec<Vec<StreamEvent>>, ask_everything: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let key_path = dir.path().join("root_key");
        let gemini_key_path = dir.path().join("gemini_key");
        let (ready_tx, ready_rx) = channel::<(u16, Db, Arc<Kernel>)>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (kj_tx, kj_rx) = tokio::sync::mpsc::unbounded_channel::<KjCmd>();

        let thread = kaijutsu_kernel::spawn_kaish_thread("sidecar-e2e-kernel", move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build runtime");
            let _entered = runtime.enter();
            let local = tokio::task::LocalSet::new();
            runtime.block_on(local.run_until(serve_kernel(
                script,
                ask_everything,
                key_path,
                gemini_key_path,
                ready_tx,
                stop_rx,
                kj_rx,
            )));
        })
        .expect("spawn kernel thread");

        let (port, db, kernel) = ready_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("kernel startup timeout");

        Self {
            port,
            db,
            kernel,
            kj_tx,
            dir,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    fn key_path(&self) -> PathBuf {
        self.dir.path().join("root_key")
    }

    fn gemini_key_path(&self) -> PathBuf {
        self.dir.path().join("gemini_key")
    }

    /// Run a `kj` command as the root console principal on the kernel thread.
    fn kj(&self, args: &[&str]) -> KjResult {
        let argv: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.kj_tx.send((argv, tx)).expect("send kj command");
        rx.blocking_recv().expect("kj command reply")
    }

    fn kj_ok(&self, args: &[&str]) -> Value {
        match self.kj(args) {
            KjResult::Ok { data, .. } => data.unwrap_or(Value::Null),
            KjResult::Err(err) => panic!("kj {:?} failed: {err}", args),
            other => panic!("kj {:?} unexpected result: {other:?}", args),
        }
    }

    fn find_context_by_label(&self, label: &str) -> Option<ContextId> {
        self.db
            .lock()
            .find_context_by_label(label)
            .ok()
            .flatten()
            .map(|r| r.context_id)
    }

    fn wait_for_driver(&self, label: &str) -> ContextId {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(ctx) = self.find_context_by_label(label)
                && self.kernel.sidecars().is_attached(ctx)
            {
                return ctx;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for driver attachment on '{label}'");
    }

    fn blocks(&self, ctx: ContextId) -> Vec<kaijutsu_types::BlockSnapshot> {
        self.kernel
            .blocks()
            .block_snapshots(ctx)
            .unwrap_or_default()
    }

    fn wait_for_block_containing(&self, ctx: ContextId, needle: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            for block in self.blocks(ctx) {
                if block.content.contains(needle) {
                    return block.content;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let dump: Vec<String> = self
            .blocks(ctx)
            .into_iter()
            .map(|b| format!("{:?}/{:?}: {}", b.role, b.kind, b.content))
            .collect();
        panic!(
            "timed out waiting for block containing {needle:?} in {ctx}\nblocks:\n{}",
            dump.join("\n")
        );
    }

    fn wait_for_pending_hook_ask(&self, ctx: ContextId) -> String {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            let found = {
                let db = self.db.lock();
                db.list_pending_asks()
                    .ok()
                    .and_then(|rows| {
                        rows.into_iter()
                            .find(|row| {
                                row.context_id == ctx.as_bytes()
                                    && row.origin == approval_ledger::types::Origin::Hook
                            })
                            .map(|row| row.request_id)
                    })
            };
            if let Some(ask_id) = found {
                return ask_id;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for pending Hook ask in {ctx}");
    }

    fn ask_status(&self, ask_id: &str) -> approval_ledger::types::ApprovalStatus {
        let db = self.db.lock();
        db.get_approval(ask_id)
            .expect("query ask")
            .expect("ask exists")
            .status
    }

    fn hook_asks(&self, ctx: ContextId) -> Vec<approval_ledger::types::ApprovalRow> {
        let mut rows: Vec<approval_ledger::types::ApprovalRow> = self
            .db
            .lock()
            .list_pending_asks()
            .expect("list pending asks")
            .into_iter()
            .filter(|row| {
                row.context_id == ctx.as_bytes()
                    && row.origin == approval_ledger::types::Origin::Hook
            })
            .collect();
        let seen: std::collections::HashSet<String> =
            rows.iter().map(|r| r.request_id.clone()).collect();
        let hist = self.kj_ok(&["ledger", "list", "--history", "--origin", "hook", "--limit", "100"]);
        let db = self.db.lock();
        if let Some(ids) = hist.as_array() {
            for id in ids.iter().filter_map(Value::as_str) {
                if seen.contains(id) {
                    continue;
                }
                if let Some(row) = db.get_approval(id).expect("get_approval")
                    && row.context_id == ctx.as_bytes()
                    && row.origin == approval_ledger::types::Origin::Hook
                {
                    rows.push(row);
                }
            }
        }
        rows
    }

    fn wait_for_idle(&self, ctx: ContextId) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if !self.kernel.turn_in_flight(ctx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for context {ctx} to become idle");
    }
}

impl Drop for TestKernel {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn serve_kernel(
    script: Vec<Vec<StreamEvent>>,
    ask_everything: bool,
    key_path: PathBuf,
    gemini_key_path: PathBuf,
    ready: std::sync::mpsc::Sender<(u16, Db, Arc<Kernel>)>,
    stop: tokio::sync::oneshot::Receiver<()>,
    mut kj_rx: tokio::sync::mpsc::UnboundedReceiver<KjCmd>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let config = SshServerConfig::ephemeral_with_root(port, ROOT);
    let auth_db_path = config.auth_db_path.clone().expect("ephemeral auth db path");
    let opts = BootstrapOptions {
        root: ROOT.to_string(),
        root_key: config.root_key().public_key().clone(),
        key_comment: None,
        backends: vec![BackendChoice::mock("mock-model")],
    };
    bootstrap(&config, &opts).await.expect("bootstrap");

    if ask_everything {
        let gate = config
            .config_mounts
            .host_dir(kaijutsu_types::paths::CONFIG_ROOT)
            .join("gate.toml");
        std::fs::create_dir_all(gate.parent().expect("gate parent")).expect("mkdir gate");
        std::fs::write(&gate, ASK_EVERYTHING_GATE).expect("write gate.toml");
    }

    let openssh = config
        .root_key()
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .expect("serialize key");
    std::fs::write(&key_path, openssh.as_bytes()).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }

    let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_local(async move {
        if let Err(e) = SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await {
            eprintln!("sidecar_e2e: server error: {e}");
        }
    });
    let shared = kernel_rx.await.expect("kernel sink");

    let (root_ctx, root_principal, gemini_principal) = {
        let db = shared.kernel_db.lock();
        let root_char = db.get_character_by_name(ROOT).unwrap().expect("root sheet");
        let root_ctx = root_char.root_ctx.expect("root ctx");
        for name in ["gemini", "claude"] {
            if db.get_character_by_name(name).unwrap().is_none() {
                db.insert_character(&CharacterRow {
                    principal_id: PrincipalId::new(),
                    name: name.to_string(),
                    created_at: kaijutsu_types::now_millis() as i64,
                    retired_at: None,
                    handoff_ctx: None,
                    root_ctx: None,
                    root: false,
                    rc_dir: Some(name.to_string()),
                    console_ctx: None,
                    mcp_hub_ctx: None,
                })
                .expect("insert client character");
            }
        }
        let gemini_principal = db
            .get_character_by_name("gemini")
            .unwrap()
            .expect("gemini sheet")
            .principal_id;
        (root_ctx, root_char.principal_id, gemini_principal)
    };

    // Provision a non-root enrolled SSH key bound to `gemini`.
    {
        use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
        let gemini_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("generate gemini key");
        let auth = kaijutsu_server::AuthDb::open(&auth_db_path).expect("open auth db");
        let fp = auth
            .add_key(gemini_principal, gemini_key.public_key(), Some("gemini"))
            .expect("add gemini key");
        auth.set_key_role(&fp, kaijutsu_server::KeyRole::Unknown)
            .expect("set gemini key role");
        auth.enroll_agent_key(&fp, root_principal)
            .expect("enroll gemini key");
        let openssh = gemini_key.to_openssh(LineEnding::LF).expect("serialize gemini key");
        std::fs::write(&gemini_key_path, openssh.as_bytes()).expect("write gemini key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&gemini_key_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod gemini key");
        }
    }

    let mock = MockClient::new("").with_scripted_stream(script);
    shared
        .kernel
        .llm()
        .write()
        .await
        .register("mock", Arc::new(Provider::Mock(mock)));

    let dispatcher = shared.kj_dispatcher.clone();
    tokio::task::spawn_local(async move {
        while let Some((argv, reply)) = kj_rx.recv().await {
            let inv = Invocation::new(root_principal, Some(root_ctx), SessionId::new());
            let caller = KjCaller {
                privileged: true,
                ..KjCaller::new(inv)
            };
            let res = dispatcher.dispatch(&argv, &caller).await;
            let _ = reply.send(res);
        }
    });

    ready
        .send((port, shared.kernel_db.clone(), shared.kernel.clone()))
        .expect("send ready");
    let _ = stop.await;
    let _ = shared.kernel.shutdown_runtime_worker().await;
}

struct SidecarProc {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl SidecarProc {
    fn spawn(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn kaijutsu-acp sidecar");
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr);
        let pipe = child.stderr.take().expect("stderr pipe");
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let mut buf = sink.lock().expect("stderr lock");
                buf.push_str(&line);
                buf.push('\n');
            }
        });
        Self { child, stderr }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr lock").clone()
    }

    fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SidecarProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn sidecar_cmd(kernel: &TestKernel, character: &str, backend: &str, label: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(ACP_BIN);
    cmd.args(["sidecar", "--connect", "--host", "127.0.0.1", "--port"])
        .arg(kernel.port.to_string())
        .args(["--insecure", "--user", ROOT, "--key-file"])
        .arg(kernel.key_path())
        .args(["--character", character, "--backend", backend, "--label", label, "--cwd"])
        .arg(cwd)
        .env("RUST_LOG", "info")
        .env_remove("KAIJUTSU_KEY_FILE")
        .env_remove("KAIJUTSU_KEY_FINGERPRINT");
    cmd
}

fn workspace() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("kaijutsu-sidecar-e2e-")
        .tempdir_in("/tmp")
        .expect("workspace tempdir")
}

fn parse_prefixed_json(text: &str, prefix: &str) -> Value {
    let raw = text
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("expected prefix {prefix:?}, got: {text:?}"));
    serde_json::from_str(raw).unwrap_or_else(|e| panic!("invalid JSON after {prefix:?}: {e}\n{raw}"))
}

fn done(stop: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: None, output_tokens: None, extra: None }
}

fn shell_call(id: &str, command: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUse { id: id.into(), name: "shell".into(), input: json!({ "command": command }), signature: None },
        done("tool_use"),
    ]
}

fn reply(text: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextStart, StreamEvent::TextDelta(text.into()), StreamEvent::TextEnd, done("end_turn")]
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn agy_drive_ping_drift_and_effort_end_to_end() {
    let kernel = TestKernel::start(vec![], false);
    let cwd = workspace();
    let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "agy-work", cwd.path());
    cmd.args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy"]);
    let _sidecar = SidecarProc::spawn(cmd);

    let ctx = kernel.wait_for_driver("agy-work");
    assert_eq!(kernel.db.lock().context_placement(ctx).unwrap(), ContextPlacement::Client);

    // `persistent` effort is rejected on sidecar contexts.
    let KjResult::Err(err) = kernel.kj(&["drive", "agy-work", "--effort", "persistent", "--prompt", "no"]) else {
        panic!("expected persistent effort to be refused");
    };
    assert!(err.contains("low, medium, high, or max"), "unexpected err: {err}");

    kernel.kj_ok(&["drift", "push", "agy-work", "drift-payload"]);
    kernel.kj_ok(&["drive", "agy-work", "--effort", "max", "--prompt", "EMIT_FULL_TURN"]);

    let text = kernel.wait_for_block_containing(ctx, "FULL_TURN:");
    kernel.wait_for_idle(ctx);
    let report = parse_prefixed_json(&text, "FULL_TURN:");
    assert_eq!(report["mode"], "auto");
    assert_eq!(report["effort"], "xhigh");
    assert!(report["prompt"].as_str().unwrap().contains("drift-payload"));
    assert!(report["prompt"].as_str().unwrap().contains("EMIT_FULL_TURN"));
    let card = report["meta"]["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .expect("agy systemPrompt.append");
    assert!(card.contains("agy-work"), "card missing label: {card}");
    assert!(card.contains(&cwd.path().display().to_string()), "card missing cwd: {card}");

    let blocks = kernel.blocks(ctx);
    assert!(blocks.iter().any(|b| b.kind == BlockKind::Thinking && b.content.contains("planning next step")));
    assert!(blocks.iter().any(|b| b.kind == BlockKind::ToolCall && b.tool_name.as_deref() == Some("read_file")));
    assert!(blocks.iter().any(|b| b.kind == BlockKind::ToolResult && b.content.contains("readme contents")));
    assert!(
        !blocks.iter().any(|b| b.tool_name.as_deref() == Some("mcp__kaijutsu__shell")),
        "duplicate mcp__kaijutsu__shell must be suppressed"
    );

    let usage = kernel
        .db
        .lock()
        .get_context_usage(ctx)
        .unwrap()
        .expect("context usage recorded");
    assert_eq!(usage.provider, "agy-acp");
    assert_eq!(usage.input_tokens, 42_000);
    assert_eq!(usage.output_tokens, 1_200);
    assert_eq!(usage.cache_read_tokens, 30_000);
    assert_eq!(usage.reasoning_tokens, 400);
    assert_eq!(usage.cache_ttl_secs, 300);

    // Ping triggers a second turn with base effort restored (`medium`).
    kernel.kj_ok(&["ping", "agy-work"]);
    let ping_text = kernel.wait_for_block_containing(ctx, "ECHO:");
    let ping_report = parse_prefixed_json(&ping_text, "ECHO:");
    assert_eq!(ping_report["effort"], "medium");
    assert!(ping_report["prompt"].as_str().unwrap().contains("<notification>"));
}

#[test]
fn claude_backend_scrubs_anthropic_key_isolates_hooks_and_sets_accept_edits_mode() {
    let kernel = TestKernel::start(vec![], false);
    let cwd = workspace();
    let mut cmd = sidecar_cmd(&kernel, "claude", "claude", "claude-work", cwd.path());
    cmd.env("ANTHROPIC_API_KEY", "sk-should-be-scrubbed")
        .args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "claude"]);
    let _sidecar = SidecarProc::spawn(cmd);

    let ctx = kernel.wait_for_driver("claude-work");
    kernel.kj_ok(&["drive", "claude-work", "--effort", "max", "--prompt", "REPORT_STATE"]);
    let text = kernel.wait_for_block_containing(ctx, "STATE:");
    let report = parse_prefixed_json(&text, "STATE:");

    assert_eq!(report["flavor"], "claude");
    assert_eq!(report["mode"], "acceptEdits");
    assert_eq!(report["effort"], "high");
    assert!(report["env"]["ANTHROPIC_API_KEY"].is_null());
    assert_eq!(report["meta"]["claudeCode"]["options"]["settingSources"], json!([]));
    let card = report["meta"]["systemPrompt"]["append"].as_str().expect("claude systemPrompt.append");
    assert!(card.contains("claude-work"), "{card}");
    assert!(card.contains(&cwd.path().display().to_string()), "{card}");
}

#[test]
fn permission_requests_bridge_to_kj_ledger_and_remember_rules() {
    let kernel = TestKernel::start(vec![], true);
    let cwd = workspace();
    let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "perm-work", cwd.path());
    cmd.args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy"]);
    let _sidecar = SidecarProc::spawn(cmd);

    let ctx = kernel.wait_for_driver("perm-work");
    kernel.kj_ok(&["drive", "perm-work", "--prompt", "ASK_PERMISSION"]);
    let ask_id = kernel.wait_for_pending_hook_ask(ctx);
    let asks = kernel.hook_asks(ctx);
    assert_eq!(asks.len(), 1);
    assert!(asks[0].auto_reason.is_none());

    kernel.kj_ok(&["ledger", "allow", &ask_id, "--remember", "session"]);
    let first = kernel.wait_for_block_containing(ctx, "PERMISSION_OUTCOME:");
    kernel.wait_for_idle(ctx);
    assert!(first.contains("allow_once"), "unexpected outcome: {first}");

    // Second identical request bypasses human review via the remembered rule
    // while recording a policy auto-allowed audit row (`decided_by: None`).
    kernel.kj_ok(&["drive", "perm-work", "--prompt", "ASK_PERMISSION SECOND_ASK"]);
    kernel.wait_for_idle(ctx);
    let asks = kernel.hook_asks(ctx);
    let escalated = asks.iter().filter(|r| r.auto_reason.is_none()).count();
    let auto_allowed = asks
        .iter()
        .filter(|r| {
            r.auto_reason.is_some()
                && r.decided_by.is_none()
                && r.status == approval_ledger::types::ApprovalStatus::Allowed
        })
        .count();
    assert_eq!(escalated, 1, "remembered rule must not escalate a second human ask");
    assert_eq!(auto_allowed, 1, "remembered rule must record one policy auto-allowed audit row");
    let outcomes: Vec<String> = kernel
        .blocks(ctx)
        .into_iter()
        .filter(|b| b.content.contains("PERMISSION_OUTCOME:"))
        .map(|b| b.content)
        .collect();
    assert_eq!(outcomes.len(), 2, "expected two permission outcomes, got: {outcomes:?}");
    assert!(outcomes[1].contains("allow_once"), "unexpected second outcome: {:?}", outcomes[1]);

    // Distinct unremembered target opens a second escalated ask; `kj ledger deny` maps to `reject_once`.
    kernel.kj_ok(&["drive", "perm-work", "--prompt", "ASK_PERMISSION DENY_TARGET"]);
    let deny_ask_id = kernel.wait_for_pending_hook_ask(ctx);
    assert_eq!(kernel.hook_asks(ctx).iter().filter(|r| r.auto_reason.is_none()).count(), 2);
    kernel.kj_ok(&["ledger", "deny", &deny_ask_id, "--reason", "not permitted"]);
    kernel.wait_for_idle(ctx);
    assert_eq!(kernel.ask_status(&deny_ask_id), approval_ledger::types::ApprovalStatus::Denied);
    let outcomes: Vec<String> = kernel
        .blocks(ctx)
        .into_iter()
        .filter(|b| b.content.contains("PERMISSION_OUTCOME:"))
        .map(|b| b.content)
        .collect();
    assert_eq!(outcomes.len(), 3, "expected three permission outcomes, got: {outcomes:?}");
    assert!(outcomes[2].contains("reject_once"), "unexpected deny outcome: {:?}", outcomes[2]);
}

#[test]
fn interrupt_cancels_acp_turn_and_abandons_pending_ask() {
    let kernel = TestKernel::start(vec![], true);
    let cwd = workspace();
    let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "int-work", cwd.path());
    cmd.args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy"]);
    let _sidecar = SidecarProc::spawn(cmd);

    let ctx = kernel.wait_for_driver("int-work");
    kernel.kj_ok(&["drive", "int-work", "--prompt", "BLOCK_UNTIL_CANCEL WITH_PERMISSION"]);
    let ask_id = kernel.wait_for_pending_hook_ask(ctx);

    kernel.kj_ok(&["interrupt", "--immediate", "int-work"]);
    kernel.wait_for_idle(ctx);

    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if kernel.ask_status(&ask_id) == approval_ledger::types::ApprovalStatus::Abandoned {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("expected ask {ask_id} to be Abandoned, got {:?}", kernel.ask_status(&ask_id));
}

#[test]
fn sidecar_disconnect_faults_inflight_turn_and_restores_passive_client_hold() {
    let kernel = TestKernel::start(vec![], false);
    let cwd = workspace();
    let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "disc-work", cwd.path());
    cmd.args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy"]);
    let mut sidecar = SidecarProc::spawn(cmd);

    let ctx = kernel.wait_for_driver("disc-work");
    kernel.kj_ok(&["drive", "disc-work", "--prompt", "BLOCK_UNTIL_CANCEL"]);
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline && !kernel.kernel.turn_in_flight(ctx) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(kernel.kernel.turn_in_flight(ctx), "turn must be in flight before kill");

    sidecar.kill_and_wait();

    let err_block = kernel.wait_for_block_containing(ctx, "sidecar driver disconnected during turn");
    assert!(err_block.contains("sidecar driver disconnected during turn"));
    kernel.wait_for_idle(ctx);
    assert!(!kernel.kernel.sidecars().is_attached(ctx));

    // Context reverts to passive client-placed hold with no driver attached.
    let after = kernel.kj(&["drive", "disc-work", "--prompt", "after disconnect"]);
    assert!(matches!(after, KjResult::Err(_)), "expected drive without driver to fail, got {after:?}");
}

#[test]
fn agy_api_key_env_is_scrubbed_and_missing_tier_refuses_without_override() {
    let kernel = TestKernel::start(vec![], false);
    let cwd = workspace();

    // Part A: API keys are scrubbed from the child process.
    {
        let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "scrub-work", cwd.path());
        cmd.env("GEMINI_API_KEY", "g-secret")
            .env("GOOGLE_API_KEY", "go-secret")
            .args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy"]);
        let _sidecar = SidecarProc::spawn(cmd);
        let ctx = kernel.wait_for_driver("scrub-work");
        kernel.kj_ok(&["drive", "scrub-work", "--prompt", "REPORT_STATE"]);
        let text = kernel.wait_for_block_containing(ctx, "STATE:");
        let report = parse_prefixed_json(&text, "STATE:");
        assert!(report["env"]["GEMINI_API_KEY"].is_null());
        assert!(report["env"]["GOOGLE_API_KEY"].is_null());
    }

    // Part B: Missing tier refuses without --allow-api-key-env.
    {
        let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "no-tier-work", cwd.path());
        cmd.args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy", "--omit-tier"]);
        let mut proc = SidecarProc::spawn(cmd);
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = proc.child.try_wait().expect("try_wait") {
                break status;
            }
            if Instant::now() >= deadline {
                panic!("sidecar without tier should have exited\nstderr:\n{}", proc.stderr());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(!status.success(), "expected non-zero exit without tier");
        let stderr = proc.stderr();
        assert!(
            stderr.contains("_meta.antigravity.tier"),
            "expected tier error in stderr, got:\n{stderr}"
        );
    }

    // Part C: --allow-api-key-env permits running without tier.
    {
        let mut cmd = sidecar_cmd(&kernel, "gemini", "agy", "override-tier-work", cwd.path());
        cmd.args([
            "--no-mcp",
            "--allow-api-key-env",
            "--",
            ACP_FIXTURE,
            "--flavor",
            "agy",
            "--omit-tier",
        ]);
        let _sidecar = SidecarProc::spawn(cmd);
        let _ctx = kernel.wait_for_driver("override-tier-work");
    }
}

#[test]
fn ouroboros_sidecar_drives_kaijutsu_acp_with_two_hop_ledger_and_cancel() {
    let outer_kernel = TestKernel::start(vec![], true);
    let inner_kernel = TestKernel::start(
        vec![
            shell_call("o1", "mkdir ouroboros-ok"),
            reply("tail eaten"),
            shell_call("o2", "mkdir never-runs"),
            reply("should never run"),
        ],
        true,
    );
    let cwd = workspace();

    let mut cmd = sidecar_cmd(&outer_kernel, "gemini", "custom", "ouroboros", cwd.path());
    cmd.args(["--no-mcp", "--allow-api-key-env", "--", ACP_BIN, "--connect", "--host", "127.0.0.1", "--port"])
        .arg(inner_kernel.port.to_string())
        .args(["--insecure", "--user", ROOT, "--key-file"])
        .arg(inner_kernel.key_path())
        .args(["--character", PERFORMER_ACTOR]);
    let _sidecar = SidecarProc::spawn(cmd);

    let outer_ctx = outer_kernel.wait_for_driver("ouroboros");

    // Round 1: Drift + Drive + Two-Hop Ledger Allow.
    outer_kernel.kj_ok(&["drift", "push", "ouroboros", "ouroboros-drift-payload"]);
    outer_kernel.kj_ok(&["drive", "ouroboros", "--prompt", "build the ring"]);

    let outer_ask_id = outer_kernel.wait_for_pending_hook_ask(outer_ctx);
    outer_kernel.kj_ok(&["ledger", "allow", &outer_ask_id]);

    outer_kernel.wait_for_block_containing(outer_ctx, "tail eaten");
    outer_kernel.wait_for_idle(outer_ctx);
    assert!(cwd.path().join("ouroboros-ok").is_dir(), "inner command should have run");

    let inner_bindings = inner_kernel
        .db
        .lock()
        .list_agent_sessions(Some("acp"))
        .expect("inner bindings");
    let inner_ctx = inner_bindings[0].context_id;
    let saw_both = inner_kernel.blocks(inner_ctx).into_iter().any(|b| {
        b.role == Role::User
            && b.content.contains("ouroboros-drift-payload")
            && b.content.contains("build the ring")
    });
    assert!(saw_both, "inner kernel prompt block should contain both drift and drive text");

    // Round 2: Two-Hop Interrupt & Ask Abandonment.
    outer_kernel.kj_ok(&["drive", "ouroboros", "--prompt", "hold and cancel"]);
    let outer_ask_2 = outer_kernel.wait_for_pending_hook_ask(outer_ctx);

    outer_kernel.kj_ok(&["interrupt", "--immediate", "ouroboros"]);
    outer_kernel.wait_for_idle(outer_ctx);

    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline
        && outer_kernel.ask_status(&outer_ask_2) != approval_ledger::types::ApprovalStatus::Abandoned
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        outer_kernel.ask_status(&outer_ask_2),
        approval_ledger::types::ApprovalStatus::Abandoned
    );
    assert!(!cwd.path().join("never-runs").exists(), "cancelled command must not run");
}

#[test]
fn enrolled_performer_key_queues_concurrent_drives_and_preserves_reattach_history() {
    let kernel = TestKernel::start(vec![], false);
    let cwd = workspace();

    let spawn_enrolled = || {
        let mut cmd = Command::new(ACP_BIN);
        cmd.args(["sidecar", "--connect", "--host", "127.0.0.1", "--port"])
            .arg(kernel.port.to_string())
            .args(["--insecure", "--user", "gemini", "--key-file"])
            .arg(kernel.gemini_key_path())
            .args([
                "--character", "gemini", "--backend", "agy", "--label", "enrolled-work", "--cwd",
            ])
            .arg(cwd.path())
            .args(["--no-mcp", "--", ACP_FIXTURE, "--flavor", "agy"])
            .env("RUST_LOG", "info")
            .env_remove("KAIJUTSU_KEY_FILE")
            .env_remove("KAIJUTSU_KEY_FINGERPRINT");
        SidecarProc::spawn(cmd)
    };

    // 1. Enrolled non-root `gemini` key attaches and queues concurrent drives in FIFO order.
    let mut sidecar = spawn_enrolled();
    let ctx = kernel.wait_for_driver("enrolled-work");

    kernel.kj_ok(&["drive", "enrolled-work", "--prompt", "HOLD_250MS FIRST_TURN"]);
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline && !kernel.kernel.turn_in_flight(ctx) {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(kernel.kernel.turn_in_flight(ctx), "first turn must be active before queueing second");
    kernel.kj_ok(&["drive", "enrolled-work", "--prompt", "SECOND_QUEUED_TURN"]);

    let _ = kernel.wait_for_block_containing(ctx, "FIRST_TURN");
    let _ = kernel.wait_for_block_containing(ctx, "SECOND_QUEUED_TURN");
    kernel.wait_for_idle(ctx);

    let blocks = kernel.blocks(ctx);
    assert!(
        !blocks.iter().any(|b| b.status == kaijutsu_types::Status::Error),
        "queued concurrent drive must not produce an error block: {blocks:?}"
    );
    let pos1 = blocks
        .iter()
        .position(|b| b.content.contains("ECHO:") && b.content.contains("FIRST_TURN"))
        .expect("first ECHO block");
    let pos2 = blocks
        .iter()
        .position(|b| b.content.contains("ECHO:") && b.content.contains("SECOND_QUEUED_TURN"))
        .expect("second ECHO block");
    assert!(pos1 < pos2, "queued turns must complete in FIFO order");

    // 2. Restart sidecar after an offline drift: prior turns are NOT re-sent,
    //    offline drift IS delivered, and `<prior_context_tail>` lands in `_meta`.
    sidecar.kill_and_wait();
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline && kernel.kernel.sidecars().is_attached(ctx) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!kernel.kernel.sidecars().is_attached(ctx));

    kernel.kj_ok(&["drift", "push", "enrolled-work", "offline-drift-payload"]);

    let _sidecar2 = spawn_enrolled();
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline && !kernel.kernel.sidecars().is_attached(ctx) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(kernel.kernel.sidecars().is_attached(ctx), "reattached sidecar must attach");

    kernel.kj_ok(&["drive", "enrolled-work", "--prompt", "REPORT_STATE THIRD_AFTER_REATTACH"]);
    let text = kernel.wait_for_block_containing(ctx, "STATE:");
    kernel.wait_for_idle(ctx);
    let report = parse_prefixed_json(&text, "STATE:");
    let prompt = report["prompt"].as_str().expect("prompt string");
    assert!(prompt.contains("offline-drift-payload"), "missing offline drift: {prompt}");
    assert!(prompt.contains("THIRD_AFTER_REATTACH"), "missing third prompt: {prompt}");
    assert!(!prompt.contains("FIRST_TURN"), "must not re-send answered first turn: {prompt}");
    assert!(!prompt.contains("SECOND_QUEUED_TURN"), "must not re-send answered second turn: {prompt}");

    let card = report["meta"]["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .expect("agy systemPrompt.append from agentCapabilities._meta");
    assert!(card.contains("<kaijutsu_sidecar>"), "{card}");
    assert!(card.contains("<prior_context_tail>"), "{card}");
    assert!(card.contains("FIRST_TURN"), "{card}");
    assert!(card.contains("SECOND_QUEUED_TURN"), "{card}");
}
