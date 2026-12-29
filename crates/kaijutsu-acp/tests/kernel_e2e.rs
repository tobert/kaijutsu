//! End-to-end tests driving `kaijutsu-acp` over stdio against an ephemeral kernel.
//!
//! Run with `--features test-fixtures` to include the `mcp-fixture` test:
//! `cargo test -p kaijutsu-acp --features test-fixtures --test kernel_e2e`

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kaijutsu_kernel::llm::stream::StreamEvent;
use kaijutsu_kernel::llm::{MockClient, Provider};
use kaijutsu_server::bootstrap::{BackendChoice, BootstrapOptions, bootstrap};
use kaijutsu_server::{SshServer, SshServerConfig};
use kaijutsu_types::PrincipalId;
use serde_json::{Value, json};

const ACP_BIN: &str = env!("CARGO_BIN_EXE_kaijutsu-acp");

/// The root character: the connection the bridge makes, and the reviewer of
/// every session it opens.
const ROOT: &str = "ann";

/// The character that performs each ACP session.
const PERFORMER: &str = "actor";

/// The file holding [`PERFORMER`]'s own key, beside the root key.
const AGENT_KEY: &str = "agent_key";

/// How long any one response may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// The text `kaijutsu-acp` sends when a session's cwd is `/`.
const ROOT_CWD_WARNING: &str = "warning: this session's cwd is /, which is almost always a mistake; \
                                start the client in your work tree, or `cd DIR` in the shell";

/// A gate with no rules: every statement a model runs through `shell_write`
/// is uncovered, so each one asks its reviewer.
const ASK_EVERYTHING_GATE: &str = "[global]\n";

// ---------------------------------------------------------------------------
// The kernel
// ---------------------------------------------------------------------------

/// The kernel's durable state, which a test reads and seeds directly.
type Db = Arc<parking_lot::Mutex<kaijutsu_kernel::kernel_db::KernelDb>>;

/// A bootstrapped kernel serving on a loopback port, on a thread of its own.
/// Dropping it stops the kernel and removes its state.
struct Kernel {
    port: u16,
    db: Db,
    /// Holds the root key file and the bridge's `HOME`.
    dir: tempfile::TempDir,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Kernel {
    /// Start a kernel whose model answers each completion with the next
    /// entry of `script`.
    fn start(script: Vec<Vec<StreamEvent>>) -> Self {
        let dir = tempfile::tempdir().expect("create the test directory");
        let key_path = dir.path().join("root_key");
        let (ready_tx, ready_rx) = channel::<(u16, Db)>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        // The kernel runs rc and kaish on this thread; see
        // `kaijutsu_kernel::run_test_on_kaish_thread`.
        let thread = kaijutsu_kernel::spawn_kaish_thread("acp-test-kernel", move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the kernel runtime");
            let _entered = runtime.enter();
            let local = tokio::task::LocalSet::new();
            runtime.block_on(local.run_until(serve_kernel(script, key_path, ready_tx, stop_rx)));
        })
        .expect("spawn the kernel thread");
        let (port, db) = ready_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the kernel never reported its port");
        Self { port, db, dir, stop: Some(stop_tx), thread: Some(thread) }
    }

    fn key_path(&self) -> PathBuf {
        self.dir.path().join("root_key")
    }

    /// Spawn the bridge with [`PERFORMER`]'s own key, enrolled to [`ROOT`],
    /// and no `--character`: each session is the connection's own seat.
    fn connect_own_seat(&self) -> AcpClient {
        self.spawn_bridge(&self.dir.path().join(AGENT_KEY), None)
    }

    /// Spawn `kaijutsu-acp` against this kernel with `--character
    /// PERFORMER` and run `initialize`.
    fn connect(&self) -> AcpClient {
        self.connect_as(Some(PERFORMER))
    }

    /// [`Self::connect`] with `--character` set to `character`, or absent.
    /// The bridge connects with the person's key.
    fn connect_as(&self, character: Option<&str>) -> AcpClient {
        self.spawn_bridge(&self.key_path(), character)
    }

    fn spawn_bridge(&self, key: &Path, character: Option<&str>) -> AcpClient {
        let home = self.dir.path().join("home");
        std::fs::create_dir_all(&home).expect("create the bridge's HOME");
        let mut command = Command::new(ACP_BIN);
        command
            .args(["--connect", "--host", "127.0.0.1", "--port"])
            .arg(self.port.to_string())
            .arg("--key-file")
            .arg(key)
            .args(["--insecure", "--user", ROOT]);
        if let Some(character) = character {
            command.args(["--character", character]);
        }
        command
            .env("HOME", &home)
            .env_remove("KAIJUTSU_KEY_FINGERPRINT")
            .env_remove("KAIJUTSU_KEY_FILE")
            .env("RUST_LOG", "info");
        let mut client = AcpClient::spawn(command);
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "kernel-e2e", "version": "0"},
                }),
            )
            .unwrap_or_else(|e| panic!("initialize: {e}"));
        assert_eq!(init.get("protocolVersion").and_then(Value::as_u64), Some(1), "ACP v1: {init}");
        client
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Bootstrap a kernel, add the performer and the test's gate, script the
/// model, and serve until `stop` fires.
async fn serve_kernel(
    script: Vec<Vec<StreamEvent>>,
    key_path: PathBuf,
    ready: std::sync::mpsc::Sender<(u16, Db)>,
    stop: tokio::sync::oneshot::Receiver<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let config = SshServerConfig::ephemeral_with_root(port, ROOT);
    let opts = BootstrapOptions {
        root: ROOT.to_string(),
        root_key: config.root_key().public_key().clone(),
        key_comment: None,
        backends: vec![BackendChoice::mock("mock-model")],
    };
    bootstrap(&config, &opts).await.expect("bootstrap");

    let gate = config.config_mounts.host_dir(kaijutsu_types::paths::CONFIG_ROOT).join("gate.toml");
    std::fs::create_dir_all(gate.parent().expect("gate.toml has a parent")).expect("create the kernel config dir");
    std::fs::write(&gate, ASK_EVERYTHING_GATE).expect("write gate.toml");

    write_key(&key_path, &config.root_key());
    let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
    let agent_key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
        .expect("generate the agent key");
    write_key(&key_path.with_file_name(AGENT_KEY), &agent_key);

    let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_local(async move {
        if let Err(e) = SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await {
            eprintln!("kernel_e2e: server error: {e}");
        }
    });
    let shared = kernel_rx.await.expect("the server hands back its kernel");

    {
        // Bootstrap creates the shipped actor with the mock model; a session
        // runs its character's one model, copied under `model`.
        let db = shared.kernel_db.lock();
        let actor = db.get_character_by_name(PERFORMER).unwrap().expect("bootstrap creates the kohai");
        assert_eq!(actor.rc_dir.as_deref(), Some("actor"));
        assert_eq!(db.get_character_model(actor.principal_id).unwrap().expect("the kohai has a model").model, "mock-model");
    }
    {
        let db = shared.kernel_db.lock();
        let id = |name: &str| db.get_character_by_name(name).unwrap().expect("a bootstrapped character").principal_id;
        let auth = kaijutsu_server::AuthDb::open(&auth_path).expect("open auth.db");
        let fingerprint = auth.add_key(id(PERFORMER), agent_key.public_key(), Some("acp agent")).expect("bind the agent key");
        auth.enroll_agent_key(&fingerprint, id(ROOT)).expect("enroll the agent key");
    }
    let mock = MockClient::new("").with_scripted_stream(script);
    shared.kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));

    ready.send((port, shared.kernel_db.clone())).expect("report the port");
    let _ = stop.await;
    let _ = shared.kernel.shutdown_runtime_worker().await;
}

fn write_key(path: &Path, key: &russh::keys::PrivateKey) {
    let openssh = key.to_openssh(russh::keys::ssh_key::LineEnding::LF).expect("serialize the key");
    std::fs::write(path, openssh.as_bytes()).expect("write the key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("restrict the key");
    }
}

// ---------------------------------------------------------------------------
// The scripted model
// ---------------------------------------------------------------------------

fn done(stop: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: None, output_tokens: None, extra: None }
}

/// One completion that calls `shell_write` with `command`.
fn shell_write(id: &str, command: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUse { id: id.into(), name: "shell".into(), input: json!({ "command": command }), signature: None },
        done("tool_use"),
    ]
}

/// One completion that says `text` and ends the turn.
fn reply(text: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextStart, StreamEvent::TextDelta(text.into()), StreamEvent::TextEnd, done("end_turn")]
}

// ---------------------------------------------------------------------------
// The ACP client
// ---------------------------------------------------------------------------

/// A JSON-RPC error response, as `code` and the whole error object.
#[derive(Debug)]
struct RpcError {
    code: i64,
    error: Value,
    stderr: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}\n--- bridge stderr ---\n{}", self.code, self.error, self.stderr)
    }
}

/// `kaijutsu-acp` as a child process, and the client state around it:
/// every `session/update` it sent, every permission request, and the
/// answers queued for the next ones.
struct AcpClient {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    stderr: Arc<Mutex<String>>,
    next_id: i64,
    updates: Vec<Value>,
    /// Each `session/request_permission`'s params, in arrival order.
    permissions: Vec<Value>,
    /// The option kind to select for each next permission request. A
    /// request that finds the queue empty is answered `cancelled`.
    answers: VecDeque<&'static str>,
}

impl AcpClient {
    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {ACP_BIN}: {e}"));
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr);
        let pipe = child.stderr.take().expect("piped stderr");
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let mut held = sink.lock().expect("stderr sink");
                held.push_str(&line);
                held.push('\n');
            }
        });
        let stdin = child.stdin.take().expect("piped stdin");
        Self {
            child,
            stdin,
            lines,
            stderr,
            next_id: 1,
            updates: Vec::new(),
            permissions: Vec::new(),
            answers: VecDeque::new(),
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr sink").clone()
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").and_then(|()| self.stdin.flush()).expect("write to the bridge's stdin");
    }

    /// Send a request and wait for its response, answering every request
    /// the bridge sends in the meantime.
    fn request(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let message = self.next_message(deadline, method);
            if message.get("method").is_some() {
                self.dispatch(message);
                continue;
            }
            if message.get("id").and_then(Value::as_i64) != Some(id) {
                panic!("a response to a request we did not send: {message}");
            }
            if let Some(error) = message.get("error") {
                return Err(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    error: error.clone(),
                    stderr: self.stderr(),
                });
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn next_message(&mut self, deadline: Instant, waiting_for: &str) -> Value {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match self.lines.recv_timeout(remaining) {
            Ok(line) => serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("the bridge wrote a stdout line that is not JSON ({e}): {line:?}")),
            Err(RecvTimeoutError::Timeout) => {
                panic!("timed out waiting for {waiting_for}\n--- bridge stderr ---\n{}", self.stderr())
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("the bridge closed stdout while we waited for {waiting_for}\n--- bridge stderr ---\n{}", self.stderr())
            }
        }
    }

    /// Record a notification, or answer a request the bridge sent.
    fn dispatch(&mut self, message: Value) {
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned() else {
            if method == "session/update" {
                self.updates.push(params);
            }
            return;
        };
        if method == "session/request_permission" {
            let outcome = match self.answers.pop_front() {
                Some(kind) => {
                    let option = params
                        .get("options")
                        .and_then(Value::as_array)
                        .and_then(|options| {
                            options.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
                        })
                        .and_then(|o| o.get("optionId").cloned())
                        .unwrap_or_else(|| panic!("the request offered no {kind} option: {params}"));
                    json!({"outcome": "selected", "optionId": option})
                }
                None => json!({"outcome": "cancelled"}),
            };
            self.permissions.push(params);
            self.send(&json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}}));
            return;
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("kernel_e2e does not implement {method}")},
        }));
    }

    fn new_session(&mut self, cwd: &Path, mcp_servers: Value) -> Result<String, RpcError> {
        let result = self.request("session/new", json!({"cwd": cwd, "mcpServers": mcp_servers}))?;
        Ok(result
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("session/new returned no sessionId: {result}"))
            .to_string())
    }

    fn open(&mut self, cwd: &Path) -> String {
        self.new_session(cwd, json!([])).unwrap_or_else(|e| panic!("session/new in {}: {e}", cwd.display()))
    }

    /// Send a prompt, answering permission requests with `answers` in
    /// order, and return the prompt's stop reason.
    fn prompt(&mut self, session: &str, text: &str, answers: &[&'static str]) -> String {
        self.answers = answers.iter().copied().collect();
        let response = self
            .request("session/prompt", json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}))
            .unwrap_or_else(|e| panic!("session/prompt {text:?}: {e}"));
        assert!(self.answers.is_empty(), "queued permission answers were never asked for: {:?}", self.answers);
        response
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("session/prompt returned no stopReason: {response}"))
            .to_string()
    }

    /// Every `agent_message_chunk` text so far, joined.
    fn agent_text(&self) -> String {
        self.updates
            .iter()
            .filter(|u| u.pointer("/update/sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk"))
            .filter_map(|u| u.pointer("/update/content/text").and_then(Value::as_str))
            .collect()
    }

    /// The last status each `shell_write` tool call reported, in
    /// announcement order.
    fn shell_write_statuses(&self) -> Vec<String> {
        let mut calls: Vec<(String, String)> = Vec::new();
        for params in &self.updates {
            let Some(update) = params.get("update") else { continue };
            let Some(id) = update.get("toolCallId").and_then(Value::as_str) else { continue };
            let status = update.get("status").and_then(Value::as_str);
            match update.get("sessionUpdate").and_then(Value::as_str) {
                Some("tool_call") => {
                    let title = update.get("title").and_then(Value::as_str).unwrap_or_default();
                    if title.contains("shell") {
                        calls.push((id.to_string(), status.unwrap_or_default().to_string()));
                    }
                }
                Some("tool_call_update") => {
                    if let (Some(call), Some(status)) = (calls.iter_mut().find(|(seen, _)| seen == id), status) {
                        call.1 = status.to_string();
                    }
                }
                _ => {}
            }
        }
        calls.into_iter().map(|(_, status)| status).collect()
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The text a permission request shows: its tool call's title.
fn permission_title(params: &Value) -> String {
    params.pointer("/toolCall/title").and_then(Value::as_str).unwrap_or_default().to_string()
}

/// A session directory on host disk under `/tmp`, which the kernel mounts
/// read-write, so the model's `mkdir` lands where the test can look.
fn workspace() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("kaijutsu-acp-e2e-").tempdir_in("/tmp").expect("create the session directory")
}

/// A person's key with no `--character` has nobody to perform a new
/// session, since a person's context runs no model: `session/new` is
/// refused as invalid params, naming the option and the person.
///
/// Falsified by creating the session for the person, or by failing it as
/// an internal error.
#[test]
fn a_person_s_session_with_no_character_is_refused_and_names_the_option() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect_as(None);
    let cwd = workspace();
    let error = client
        .request("session/new", json!({"cwd": cwd.path(), "mcpServers": []}))
        .expect_err("a person performs no ACP session");
    assert_eq!(error.code, -32602, "invalid params: {error}");
    let reason = error.error["data"]["reason"].as_str().unwrap_or_default().to_string();
    assert!(reason.contains("--character") && reason.contains(ROOT), "{error}");
}

// ---------------------------------------------------------------------------
// Permission round trip
// ---------------------------------------------------------------------------

/// A model's gated `shell_write` asks; the bridge raises
/// `session/request_permission`; the client allows; the held turn runs the
/// command and goes on to its reply.
#[test]
fn an_allowed_ask_runs_the_command_and_the_turn_goes_on() {
    let kernel = Kernel::start(vec![shell_write("w1", "mkdir granted"), reply("granted exists now")]);
    let mut client = kernel.connect();
    let cwd = workspace();
    let session = client.open(cwd.path());

    let stop = client.prompt(&session, "make the granted directory", &["allow_once"]);

    assert_eq!(stop, "end_turn");
    assert_eq!(client.permissions.len(), 1, "one ask: {:?}", client.permissions);
    let title = permission_title(&client.permissions[0]);
    assert!(title.contains("mkdir granted"), "the request names the statement: {title:?}");
    assert!(cwd.path().join("granted").is_dir(), "the allowed command ran");
    assert_eq!(client.shell_write_statuses(), ["completed"]);
    assert!(client.agent_text().contains("granted exists now"), "the same turn went on: {:?}", client.agent_text());
}

/// The same round trip answered deny: the command does not run, the tool
/// call fails, and the held turn still goes on to its reply.
#[test]
fn a_denied_ask_leaves_the_workspace_alone_and_the_turn_goes_on() {
    let kernel = Kernel::start(vec![shell_write("w1", "mkdir refused"), reply("refused was not made")]);
    let mut client = kernel.connect();
    let cwd = workspace();
    let session = client.open(cwd.path());

    let stop = client.prompt(&session, "make the refused directory", &["reject_once"]);

    assert_eq!(stop, "end_turn");
    assert_eq!(client.permissions.len(), 1, "one ask: {:?}", client.permissions);
    assert!(!cwd.path().join("refused").exists(), "a denied command must not run");
    assert_eq!(client.shell_write_statuses(), ["failed"]);
    assert!(client.agent_text().contains("refused was not made"), "the same turn went on: {:?}", client.agent_text());
}

/// "Always allow" runs the command and remembers a rule: the next identical
/// statement runs with no permission request.
#[test]
fn an_always_allow_answer_lets_the_same_statement_run_without_asking() {
    let kernel = Kernel::start(vec![
        shell_write("w1", "mkdir -p made"),
        reply("ran once"),
        shell_write("w2", "mkdir -p made"),
        reply("ran twice"),
    ]);
    let mut client = kernel.connect();
    let cwd = workspace();
    let made = cwd.path().join("made");
    let session = client.open(cwd.path());

    assert_eq!(client.prompt(&session, "make the made directory", &["allow_always"]), "end_turn");
    assert_eq!(client.permissions.len(), 1, "the first statement asks: {:?}", client.permissions);
    assert!(made.is_dir(), "the always-allowed command ran");

    std::fs::remove_dir(&made).expect("clear the directory between prompts");
    assert_eq!(client.prompt(&session, "make it again", &[]), "end_turn");
    assert_eq!(
        client.permissions.len(),
        1,
        "the remembered rule covers the identical statement: {:?}",
        client.permissions
    );
    assert!(made.is_dir(), "the remembered statement ran again");
    assert_eq!(client.shell_write_statuses(), ["completed", "completed"]);
    assert!(client.agent_text().contains("ran twice"), "{:?}", client.agent_text());
}

// ---------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------

/// A plain prompt streams the model's text to the client as agent chunks
/// and ends with `end_turn`.
#[test]
fn a_chat_prompt_streams_agent_text_and_ends_the_turn() {
    let kernel = Kernel::start(vec![reply("mock speaking through acp")]);
    let mut client = kernel.connect();
    let cwd = workspace();
    let session = client.open(cwd.path());

    assert_eq!(client.prompt(&session, "say something", &[]), "end_turn");
    assert!(
        client.agent_text().contains("mock speaking through acp"),
        "the model's text reached the client: {:?}",
        client.agent_text()
    );
    assert!(client.permissions.is_empty(), "a chat asks nothing: {:?}", client.permissions);
}

// ---------------------------------------------------------------------------
// Session cwd
// ---------------------------------------------------------------------------

/// A cwd the kernel host does not have is `invalid_params` naming the cwd,
/// and a later session in a real directory still opens.
#[test]
fn a_session_cwd_missing_on_the_kernel_host_is_invalid_params() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect();
    let cwd = workspace();
    let missing = cwd.path().join("not-here");

    let error = client.new_session(&missing, json!([])).expect_err("a missing cwd must refuse session/new");
    assert_eq!(error.code, -32602, "invalid_params, not internal: {error}");
    assert!(error.error.to_string().contains(missing.to_str().expect("utf-8 path")), "the error names the cwd: {error}");

    client.open(cwd.path());
}

/// A session at `/` opens, and the client is told the cwd is almost always
/// a mistake. A session in a work tree is not.
#[test]
fn a_session_at_the_root_opens_with_a_warning() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect();
    let cwd = workspace();

    client.open(cwd.path());
    assert!(!client.agent_text().contains(ROOT_CWD_WARNING), "a work tree is not warned about: {:?}", client.agent_text());

    client.open(Path::new("/"));
    assert!(
        client.agent_text().contains(ROOT_CWD_WARNING),
        "the client is told; saw {:?}\n--- bridge stderr ---\n{}",
        client.agent_text(),
        client.stderr()
    );
}

// ---------------------------------------------------------------------------
// Session binding
// ---------------------------------------------------------------------------

/// The agent host name the bridge binds its sessions under.
const AGENT: &str = "acp";

/// The kernel's top-level `acp` bindings, as `(session id, context)`.
fn acp_bindings(kernel: &Kernel) -> Vec<(String, kaijutsu_types::ContextId)> {
    kernel
        .db
        .lock()
        .list_agent_sessions(Some(AGENT))
        .expect("list the acp bindings")
        .into_iter()
        .filter(|row| row.is_top_level())
        .map(|row| (row.session_id, row.context_id))
        .collect()
}

/// `session/new` binds its context through `kj session attach --agent acp`:
/// the kernel holds a binding keyed by the session id the client was handed,
/// and the context's label is the kernel's own.
///
/// Falsified by creating the context without a binding, or by naming it from
/// the bridge.
#[test]
fn a_new_session_binds_its_context_through_attach() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect();
    let cwd = workspace();
    let session = client.open(cwd.path());

    let bindings = acp_bindings(&kernel);
    assert_eq!(bindings.len(), 1, "one binding: {bindings:?}");
    assert_eq!(bindings[0].0, session, "the binding is keyed by the ACP session id");

    let row = kernel.db.lock().get_context(bindings[0].1).unwrap().expect("the bound context exists");
    let leaf = cwd.path().file_name().unwrap().to_str().unwrap().to_string();
    let first8: String = session.chars().take(8).collect();
    assert_eq!(row.label.as_deref(), Some(format!("acp-{leaf}-{first8}").as_str()), "the kernel picks the label");
    assert!(row.archived_at.is_none());
}

/// `session/list` reads the kernel's `acp` bindings with `kj session list
/// --agent acp` (the bridge's `bound_sessions`): it returns the session the
/// client opened, and only the bound ones.
///
/// Falsified by a list that drops the binding, or one that names sessions the
/// kernel never bound.
#[test]
fn listing_sessions_returns_the_kernels_bound_ones() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect();
    let cwd = workspace();
    let empty = client
        .request("session/list", json!({"cwd": cwd.path()}))
        .unwrap_or_else(|e| panic!("session/list: {e}\n{}", client.stderr()));
    assert_eq!(empty["sessions"].as_array().map(Vec::len), Some(0), "nothing bound yet: {empty}");
    let session = client.open(cwd.path());
    let listed = client
        .request("session/list", json!({"cwd": cwd.path()}))
        .unwrap_or_else(|e| panic!("session/list: {e}\n{}", client.stderr()));
    let ids: Vec<&str> = listed["sessions"].as_array().expect("sessions").iter().filter_map(|s| s["sessionId"].as_str()).collect();
    assert_eq!(ids, vec![session.as_str()], "{listed}");
}

/// `session/load` of a bound session lands in the context it already has,
/// from this connection and from a fresh bridge process, and mints no
/// second binding. A session id the kernel never bound is not found.
///
/// Falsified by loading through a new attach key, or by creating on load.
#[test]
fn loading_the_same_session_lands_in_the_same_context() {
    let kernel = Kernel::start(Vec::new());
    let cwd = workspace();
    let session = {
        let mut client = kernel.connect();
        let session = client.open(cwd.path());
        client
            .request("session/load", json!({"sessionId": session, "cwd": cwd.path(), "mcpServers": []}))
            .unwrap_or_else(|e| panic!("session/load: {e}\n{}", client.stderr()));
        session
    };
    let before = acp_bindings(&kernel);
    assert_eq!(before.len(), 1, "{before:?}");

    let mut second = kernel.connect();
    second
        .request("session/load", json!({"sessionId": session, "cwd": cwd.path(), "mcpServers": []}))
        .unwrap_or_else(|e| panic!("session/load from a fresh bridge: {e}\n{}", second.stderr()));
    assert_eq!(acp_bindings(&kernel), before, "load rebinds nothing");

    let unknown = second
        .request("session/load", json!({"sessionId": "never-bound", "cwd": cwd.path(), "mcpServers": []}))
        .expect_err("a session the kernel never bound is not found");
    assert_eq!(unknown.code, -32002, "resource not found: {unknown}");
    assert_eq!(acp_bindings(&kernel), before, "a refused load creates no context");
}

/// A bound context that was archived is replaced by a fresh one under the
/// same session id; the archived one is not brought back.
///
/// Falsified by joining the archived context on load.
#[test]
fn an_archived_context_is_replaced_not_resurrected() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect();
    let cwd = workspace();
    let session = client.open(cwd.path());
    let old = acp_bindings(&kernel)[0].1;
    // `session/delete` archives through `kj context archive`, which frees the
    // label; the binding stays.
    client
        .request("session/delete", json!({"sessionId": session}))
        .unwrap_or_else(|e| panic!("session/delete: {e}\n{}", client.stderr()));

    client
        .request("session/load", json!({"sessionId": session, "cwd": cwd.path(), "mcpServers": []}))
        .unwrap_or_else(|e| panic!("session/load: {e}\n{}", client.stderr()));

    let bindings = acp_bindings(&kernel);
    assert_eq!(bindings.len(), 1, "{bindings:?}");
    assert_eq!(bindings[0].0, session, "the session id is unchanged");
    assert_ne!(bindings[0].1, old, "a fresh context replaced the dead one");
    let db = kernel.db.lock();
    assert!(db.get_context(old).unwrap().unwrap().archived_at.is_some(), "the old context stays archived");
    assert!(db.get_context(bindings[0].1).unwrap().unwrap().archived_at.is_none());
}

// ---------------------------------------------------------------------------
// Session delete
// ---------------------------------------------------------------------------

/// `session/delete` archives the session's context through `kj context
/// archive`, and the kernel archives its judge shadow, the child the judge
/// character performs, with its seat. A retried delete succeeds.
#[test]
fn deleting_a_session_archives_its_context_and_its_judge_shadow() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect();
    let cwd = workspace();
    let session = client.open(cwd.path());
    let seat = acp_bindings(&kernel).into_iter().find(|(sid, _)| *sid == session).expect("the session is bound").1;

    let shadow = kaijutsu_types::ContextId::new();
    {
        let db = kernel.db.lock();
        let mut row = db.get_context(seat).expect("read the seat").expect("the seat exists");
        row.context_id = shadow;
        row.label = Some("judge-shadow".into());
        row.performer = None;
        row.forked_from = Some(seat);
        let workspace = db.get_or_create_default_workspace(row.created_by).expect("default workspace");
        db.insert_context_with_document(&row, workspace).expect("insert the shadow");
        db.insert_edge(&kaijutsu_kernel::kernel_db::ContextEdgeRow {
            edge_id: uuid::Uuid::now_v7(),
            source_id: seat,
            target_id: shadow,
            metadata: None,
            created_at: kaijutsu_types::now_millis() as i64,
        })
        .expect("seat the shadow under the session");
        // Bootstrap creates the judge character with no model.
        let judge = db.get_character_by_name("judge").unwrap().expect("bootstrap creates the judge").principal_id;
        let nagaya = db
            .upsert_backend(&kaijutsu_kernel::kernel_db::BackendRow {
                backend_id: kaijutsu_types::BackendId::new(), name: "nagaya".into(), kind: "council".into(),
                base_url: None, api_key_env: None, api_key_file: None, key_optional: true,
                request_timeout_secs: None, idle_timeout_secs: None, max_concurrent: None, created_at: 0,
                created_by: PrincipalId::system(),
            })
            .expect("a council-server backend");
        db.set_character_model(&kaijutsu_kernel::kernel_db::CharacterModelRow {
            principal_id: judge, backend_id: nagaya.backend_id, model: "gemma".into(), max_tokens: None,
            temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        })
        .expect("give the judge its council server");
        db.note_supervisor_intent(shadow, Some(seat)).expect("the shadow answers to the session");
        db.update_performer(shadow, Some(judge)).expect("the judge character performs the shadow");
        db.mark_judge_shadow(shadow).expect("the council made it as the session's shadow");
    }

    client
        .request("session/delete", json!({"sessionId": session}))
        .unwrap_or_else(|e| panic!("session/delete: {e}\n--- bridge stderr ---\n{}", client.stderr()));

    client
        .request("session/delete", json!({"sessionId": session}))
        .unwrap_or_else(|e| panic!("a retried session/delete succeeds: {e}"));

    let db = kernel.db.lock();
    let archived = |id| db.get_context(id).expect("read").expect("rows are retained").archived_at.is_some();
    assert!(archived(seat), "session/delete archives the session's context");
    assert!(archived(shadow), "the kernel archived its judge shadow with it");
}

// ---------------------------------------------------------------------------
// Client-declared MCP servers
// ---------------------------------------------------------------------------

#[cfg(feature = "test-fixtures")]
const MCP_FIXTURE: &str = env!("CARGO_BIN_EXE_mcp-fixture");

/// Wait for the fixture to write its pidfile, and return the pid.
#[cfg(feature = "test-fixtures")]
fn wait_for_pid(pidfile: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(text) = std::fs::read_to_string(pidfile)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "the fixture never wrote {}", pidfile.display());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// True while `pid` names a process that has not exited. A zombie has
/// exited; only its parent's reaping is left.
#[cfg(feature = "test-fixtures")]
fn process_alive(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat.rsplit(')').next().and_then(|rest| rest.split_whitespace().next());
            state != Some("Z") && state != Some("X")
        }
        Err(_) => false,
    }
}

/// `session/resume` and `session/load` with the server declarations the
/// session opened with keep the running server process: no second process
/// starts, and the first one keeps running.
#[test]
#[cfg_attr(
    not(feature = "test-fixtures"),
    ignore = "needs `--features test-fixtures`, which builds the mcp-fixture server it declares"
)]
fn resuming_with_the_same_servers_keeps_the_running_process() {
    #[cfg(feature = "test-fixtures")]
    {
        let kernel = Kernel::start(Vec::new());
        let mut client = kernel.connect();
        let cwd = workspace();
        let pidfile = cwd.path().join("fixture.pid");
        let servers = json!([{
            "name": "fixture",
            "command": MCP_FIXTURE,
            "args": [],
            "env": [{"name": "MCP_FIXTURE_PIDFILE", "value": pidfile}],
        }]);

        let session = client
            .new_session(cwd.path(), servers.clone())
            .unwrap_or_else(|e| panic!("session/new with the fixture: {e}"));
        let pid = wait_for_pid(&pidfile);
        assert!(process_alive(pid), "the fixture runs once session/new returns");
        std::fs::remove_file(&pidfile).expect("clear the pidfile");

        client
            .request("session/resume", json!({"sessionId": session, "cwd": cwd.path(), "mcpServers": servers}))
            .unwrap_or_else(|e| panic!("session/resume: {e}"));
        client
            .request("session/load", json!({"sessionId": session, "cwd": cwd.path(), "mcpServers": servers}))
            .unwrap_or_else(|e| panic!("session/load: {e}"));

        std::thread::sleep(Duration::from_millis(500));
        assert!(!pidfile.exists(), "a second fixture process started on resume or load");
        assert!(process_alive(pid), "the original fixture process stopped on resume or load");
    }
}

/// The bridge on its character's own key (not an `OwnerUserKey`): declaring a
/// server is refused, the editor's error says why, and the server's program
/// does not start.
#[test]
fn an_own_seat_without_exec_is_told_why_its_servers_are_refused() {
    let kernel = Kernel::start(Vec::new());
    let mut client = kernel.connect_own_seat();
    let cwd = workspace();
    let marker = cwd.path().join("started");
    let servers = json!([{"name": "marker", "command": "/usr/bin/touch", "args": [marker], "env": []}]);

    let error = client.new_session(cwd.path(), servers).expect_err("the seat may not start a server");

    assert!(!marker.exists(), "a refused declaration started the program: {error}");
    let message = error.error["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("`user` key")
            || message.contains("owns this context")
            || message.contains("kaijutsu-console refused"),
        "{error}"
    );
}
