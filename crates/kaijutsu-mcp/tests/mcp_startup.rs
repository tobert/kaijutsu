//! `kaijutsu-mcp --connect` answers MCP before the kernel does.
//!
//! Claude Code gives a stdio server a short window to answer its version
//! probe; a server that answers late gets a pipelined legacy `initialize`
//! that rmcp handles badly, and one that exits gets no tools at all. The
//! kernel connection and hook socket both happen behind the MCP handshake, so
//! neither can hold it: not a kernel that is down.
//!
//! These run the real binary, with `XDG_RUNTIME_DIR` pointed at a scratch
//! directory so the hook socket never meets a live session's.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kaijutsu_client::{HostKeyPolicy, KernelHandle, KeySource, RpcClient, SessionAttach, SshConfig, choose_parent, connect_ssh};
use kaijutsu_kernel::kernel_db::KernelDb;
use kaijutsu_server::{AuthDb, KeyRole, SshServer, SshServerConfig};
use kaijutsu_types::{BlockKind, BlockQuery, ContextId, PrincipalId};
use serde_json::{Value, json};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("kj-mcp-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A port nothing listens on: bind, read the number, release it.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn spawn_connected_mcp(scratch: &Scratch, port: u16) -> Child {
    let key = scratch.0.join("key");
    kaijutsu_server::SshServerConfig::ephemeral(0)
        .root_key()
        .write_openssh_file(&key, Default::default())
        .expect("write test key");
    Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
        .args(["--connect", "--host", "127.0.0.1", "--port", &port.to_string(), "--character", "performer", "--key-file"])
        .arg(&key)
        .env("XDG_RUNTIME_DIR", &scratch.0)
        .env_remove("KAIJUTSU_KEY_FINGERPRINT")
        .env_remove("KAIJUTSU_KEY_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kaijutsu-mcp")
}

/// Send `request` and wait up to `limit` for the line answering its id.
fn answer_within(child: &mut Child, request: Value, limit: Duration) -> Value {
    writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
    reply_within(child, &request, limit)
        .unwrap_or_else(|| panic!("kaijutsu-mcp closed stdout before answering {request} ({})", child.wait().unwrap()))
}

fn reply_within(child: &mut Child, request: &Value, limit: Duration) -> Option<Value> {
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let started = Instant::now();
    loop {
        let remaining = limit.checked_sub(started.elapsed()).unwrap_or_else(|| {
            let _ = child.kill();
            panic!("no answer to {request} within {limit:?}")
        });
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["id"] == request["id"] {
                    return Some(value);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

#[test]
fn the_discover_probe_is_answered_while_the_kernel_is_unreachable() {
    let scratch = Scratch::new("down");
    let mut child = spawn_connected_mcp(&scratch, closed_port());

    let answer = answer_within(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": "probe", "method": "server/discover",
            "params": { "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": { "name": "startup-test", "version": "0" },
            } },
        }),
        Duration::from_secs(2),
    );
    assert!(answer["result"]["supportedVersions"].is_array(), "{answer:#}");
    let _ = child.kill();
}

struct SessionServer {
    scratch: Scratch,
    port: u16,
    mcp_key: &'static str,
}

impl SessionServer {
    fn start(tag: &str) -> Self {
        Self::start_with_key(tag, "key", |_, _| {})
    }

    fn start_with_key(tag: &str, mcp_key: &'static str, seed: impl FnOnce(&SshServerConfig, &Scratch)) -> Self {
        let scratch = Scratch::new(tag);
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let config = SshServerConfig::ephemeral(port);
        let key = scratch.0.join("key");
        config.root_key().write_openssh_file(&key, Default::default()).expect("write test key");
        seed(&config, &scratch);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(async move {
                std_listener.set_nonblocking(true).unwrap();
                let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                SshServer::new(config).run_on_listener(listener).await.unwrap();
            }));
        });
        Self { scratch, port, mcp_key }
    }

    async fn connect(&self, key: &str) -> RpcClient {
        connect_ssh(SshConfig {
            host: "127.0.0.1".into(),
            port: self.port,
            key_source: KeySource::from_file(self.scratch.0.join(key)),
            host_key_policy: HostKeyPolicy::AcceptAny,
            ..Default::default()
        }).await.unwrap()
    }

    fn spawn(&self, tag: &str, argv: &[&str], env: &[(&str, &str)]) -> Child {
        let runtime = self.scratch.0.join(tag);
        std::fs::create_dir_all(&runtime).unwrap();
        Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
            .args(["--insecure", "--host", "127.0.0.1", "--port", &self.port.to_string(), "--key-file"])
            .arg(self.scratch.0.join(self.mcp_key))
            .args(argv)
            .current_dir(&runtime)
            .env("XDG_RUNTIME_DIR", runtime)
            .env("HOME", &self.scratch.0)
            .env_remove("KAIJUTSU_KEY_FINGERPRINT")
            .env_remove("KAIJUTSU_KEY_FILE")
            .env_remove("KAIJUTSU_SIDECAR_CONTEXT")
            .env_remove("KAIJUTSU_SESSION")
            .env_remove("KAIJUTSU_AGENT")
            .env_remove("KAIJUTSU_CHARACTER")
            .env_remove("KAIJUTSU_PARENT")
            .env_remove("CLAUDECODE")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kaijutsu-mcp")
    }

    fn shell(&self, tag: &str, argv: &[&str], env: &[(&str, &str)], command: &str) -> Value {
        let mut child = self.spawn(tag, argv, env);
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "session-test", "version": "0"}}});
        writeln!(child.stdin.as_mut().unwrap(), "{init}").unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).unwrap();
        let answer = answer_within(&mut child, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "shell", "arguments": {"command": command}}}), Duration::from_secs(60));
        let _ = child.kill();
        let _ = child.wait();
        answer
    }
}

/// A script without hooks can name its session, and the same name binds the
/// same context on the next run.
#[test]
fn a_scripted_bridge_names_its_own_session() {
    let server = SessionServer::start("script");
    let run = |tag| server.shell(tag, &[
        "--connect", "--character", SshServerConfig::EPHEMERAL_PERFORMER, "--session", "bench-admin",
    ], &[], "kj whoami");

    let first = run("one");
    let env = &first["result"]["structuredContent"];
    assert_eq!(env["status"], "done", "{first:#}");
    assert_eq!(env["data"]["agent_session"]["key"], "script/bench-admin", "{first:#}");
    let context = env["data"]["context"]["context_id"].clone();
    let second = run("two");
    assert_eq!(second["result"]["structuredContent"]["data"]["context"]["context_id"], context, "the same name binds the same context: {second:#}");
}

const AGENT: &str = "agy-acp";
const SESSION: &str = "fixture.example.ts.net:session";
const WHOAMI: &str = "kj --json whoami";

fn managed_env<'a>(context: &'a str, parent: &'a str, session: &'a str) -> [(&'static str, &'a str); 4] {
    [
        ("KAIJUTSU_SIDECAR_CONTEXT", context),
        ("KAIJUTSU_PARENT", parent),
        ("KAIJUTSU_AGENT", AGENT),
        ("KAIJUTSU_SESSION", session),
    ]
}

async fn seed_session(kernel: &KernelHandle, parent: ContextId, session: &str, label: &str) -> ContextId {
    seed_session_as(kernel, parent, session, label, SshServerConfig::EPHEMERAL_PERFORMER).await
}

async fn seed_session_as(kernel: &KernelHandle, parent: ContextId, session: &str, label: &str, character: &str) -> ContextId {
    let attach = SessionAttach {
        agent: AGENT,
        session,
        label: Some(label),
        character: Some(character),
        ..Default::default()
    };
    let data = kj_data(kernel, parent, &attach.argv()).await;
    assert_eq!(data["created"], true, "{data:#}");
    ContextId::parse(data["context_id"].as_str().unwrap()).unwrap()
}

async fn kj_data(kernel: &KernelHandle, parent: ContextId, args: &[String]) -> Value {
    let result = kernel.execute_kj_quiet(parent, args).await.unwrap();
    assert_eq!(result.exit_code, 0, "{args:?}: {} {}", result.stdout, result.stderr);
    result.data.expect("kj returned structured data")
}

async fn call_ids(kernel: &KernelHandle, context: ContextId) -> Vec<kaijutsu_types::BlockId> {
    kernel.get_blocks(context, &BlockQuery::All).await.unwrap().into_iter()
        .filter(|block| block.kind == BlockKind::ToolCall).map(|block| block.id).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn managed_mcp_requires_the_exact_live_binding() {
    let server = SessionServer::start("managed-binding");
    tokio::task::LocalSet::new().run_until(async {
        let client = server.connect("key").await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let parent = choose_parent(None, &kernel.list_contexts().await.unwrap()).unwrap().context_id;
        let context = seed_session(&kernel, parent, SESSION, "session").await;
        let decoy = seed_session(&kernel, parent, "decoy", "decoy").await;
        let archived = seed_session(&kernel, parent, "archived", "archived").await;
        let archive = kernel.execute_kj_quiet(parent, &[
            "context".into(), "archive".into(), archived.to_hex(), "--confirm".into(),
        ]).await.unwrap();
        assert_eq!(archive.exit_code, 0, "{} {}", archive.stdout, archive.stderr);

        let parent_hex = parent.to_hex();
        let context_hex = context.to_hex();
        let show = ["session".into(), "show".into(), context_hex.clone()];
        let bound = kj_data(&kernel, parent, &show).await;
        assert_eq!(bound["context_id"], context_hex);
        assert_eq!(bound["live"], true);
        assert_eq!(bound["agent"], AGENT);
        assert_eq!(bound["session_id"], SESSION);

        let mut injected_env = managed_env(&context_hex, &parent_hex, SESSION).to_vec();
        injected_env.push(("KAIJUTSU_CHARACTER", SshServerConfig::EPHEMERAL_PERFORMER));
        let injected = server.shell("injected", &[
            "--connect", "--session", SESSION, "--agent", AGENT, "--parent", &parent_hex,
            "--character", SshServerConfig::EPHEMERAL_PERFORMER,
        ], &injected_env, WHOAMI);
        let global = server.shell("global", &["--connect"], &managed_env(&context_hex, &parent_hex, SESSION), WHOAMI);
        for answer in [injected, global] {
            assert!(answer["error"].is_null() && answer["result"]["isError"] != true, "{answer:#}");
            let text = answer["result"]["content"][0]["text"].as_str().expect("whoami text");
            let identity: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("whoami data: {e}: {answer:#}"));
            assert_eq!(identity["context"]["context_id"], context_hex, "{answer:#}");
            assert_eq!(identity["agent_session"]["key"], format!("{AGENT}/{SESSION}"), "{answer:#}");
            assert_eq!(identity["context"]["performer"], SshServerConfig::EPHEMERAL_PERFORMER, "{answer:#}");
            assert_eq!(identity["requested_by"]["name"], SshServerConfig::EPHEMERAL_ROOT, "{answer:#}");
        }

        let stale = kj_data(&kernel, parent, &["session".into(), "show".into(), archived.to_hex()]).await;
        assert_eq!(stale["live"], false, "{stale:#}");
        let list = ["session".into(), "list".into()];
        let mut unexpected = Vec::new();
        for (case, pin, session) in [
            ("wrong-id", decoy, SESSION),
            ("absent-binding", context, "absent"),
            ("archived-binding", archived, "archived"),
        ] {
            let expected = kj_data(&kernel, parent, &list).await;
            let context_calls = call_ids(&kernel, context).await;
            let decoy_calls = call_ids(&kernel, decoy).await;
            let pin_hex = pin.to_hex();
            let mut env = managed_env(&pin_hex, &parent_hex, session).to_vec();
            env.push(("KAIJUTSU_CHARACTER", SshServerConfig::EPHEMERAL_PERFORMER));
            let answer = server.shell(case, &["--connect"], &env, WHOAMI);
            let bindings_unchanged = kj_data(&kernel, parent, &list).await == expected;
            let context_untouched = call_ids(&kernel, context).await == context_calls;
            let decoy_untouched = call_ids(&kernel, decoy).await == decoy_calls;
            if answer["result"]["isError"] != true || !bindings_unchanged || !context_untouched || !decoy_untouched {
                unexpected.push((case, answer, bindings_unchanged, context_untouched, decoy_untouched));
            }
        }
        assert!(unexpected.is_empty(), "expected (case, tool error, unchanged bindings, untouched context, untouched decoy): {unexpected:#?}");
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn managed_mcp_respects_an_enrolled_agents_seat() {
    const AGENT_KEY: &str = "agent-key";
    const FOREIGN: &str = "rc-gemini";
    let server = SessionServer::start_with_key("managed-agent", AGENT_KEY, |config, scratch| {
        let db = KernelDb::open(config.data_dir.as_ref().unwrap().join("kernel.db")).unwrap();
        let owner = db.get_character_by_name(SshServerConfig::EPHEMERAL_ROOT).unwrap().unwrap().principal_id;
        let performer = db.get_character_by_name(SshServerConfig::EPHEMERAL_PERFORMER).unwrap().unwrap();
        let principal = performer.principal_id;
        db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
            principal_id: PrincipalId::new(), name: FOREIGN.into(), rc_dir: Some("gemini".into()), ..performer
        }).unwrap();

        let KeySource::InMemory(key) = KeySource::ephemeral() else { panic!("expected a fixture key") };
        let auth = AuthDb::open(config.auth_db_path.as_ref().unwrap()).unwrap();
        let fp = auth.add_key_with_role(principal, key.public_key(), Some("sidecar fixture"), KeyRole::Agent).unwrap();
        auth.enroll_agent_key(&fp, owner).unwrap();
        assert_eq!(auth.role_for(&fp).unwrap(), Some((principal, KeyRole::Agent)));
        assert_eq!(auth.enrolled_owner(&fp, principal).unwrap(), Some(owner));
        key.write_openssh_file(&scratch.0.join(AGENT_KEY), Default::default()).unwrap();
    });
    tokio::task::LocalSet::new().run_until(async {
        let owner_client = server.connect("key").await;
        let (owner, _) = owner_client.bind_kernel().await.unwrap();
        let agent_client = server.connect(AGENT_KEY).await;
        let (agent, _) = agent_client.bind_kernel().await.unwrap();
        let parent = choose_parent(None, &owner.list_contexts().await.unwrap()).unwrap().context_id;
        let own_hex = seed_session(&agent, parent, SESSION, "own-seat").await.to_hex();
        let foreign = seed_session_as(&owner, parent, "foreign", "foreign-seat", FOREIGN).await;
        let foreign_hex = foreign.to_hex();
        let parent_hex = parent.to_hex();

        let own = server.shell("own-seat", &["--connect"], &managed_env(&own_hex, &parent_hex, SESSION), WHOAMI);
        assert!(own["error"].is_null() && own["result"]["isError"] != true, "{own:#}");
        let text = own["result"]["content"][0]["text"].as_str().expect("whoami text");
        let identity: Value = serde_json::from_str(text).expect("whoami data");
        assert_eq!(identity["context"]["context_id"], own_hex, "{own:#}");
        assert_eq!(identity["agent_session"]["key"], format!("{AGENT}/{SESSION}"), "{own:#}");
        assert_eq!(identity["requested_by"]["name"], SshServerConfig::EPHEMERAL_PERFORMER, "{own:#}");

        // The foreign tuple is correct and live. Only the authenticated key differs in standing.
        let show = ["session".into(), "show".into(), foreign_hex.clone()];
        let binding = kj_data(&owner, parent, &show).await;
        assert_eq!(binding["context_id"], foreign_hex);
        assert_eq!(binding["live"], true);
        let denied = agent.execute_kj_quiet(parent, &show).await.unwrap();
        assert!(denied.exit_code != 0 && denied.data.is_none(), "foreign binding was visible: {denied:?}");
        let before = call_ids(&owner, foreign).await;
        let refused = server.shell("foreign-seat", &["--connect"], &managed_env(&foreign_hex, &parent_hex, "foreign"), WHOAMI);
        assert_eq!(refused["result"]["isError"], true, "{refused:#}");
        assert_eq!(call_ids(&owner, foreign).await, before, "foreign shell must not be authored");
    }).await;
}

#[test]
fn managed_mcp_rejects_conflicting_launch_options() {
    let server = SessionServer::start("managed-options");
    let context = ContextId::new().to_hex();
    let parent = ContextId::new().to_hex();
    let env = managed_env(&context, &parent, SESSION);
    let socket = server.scratch.0.join("explicit.sock");
    let probe = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "session-test", "version": "0"},
    }}});
    let mut unexpected = Vec::new();
    for (case, argv) in [
        ("agent-override", vec!["--connect", "--agent", "other-agent"]),
        ("session-override", vec!["--connect", "--session", "decoy"]),
        ("explicit-hook", vec!["--connect", "--hook-socket", socket.to_str().unwrap()]),
        ("local", vec![]),
    ] {
        let mut child = server.spawn(case, &argv, &env);
        if let Err(error) = writeln!(child.stdin.as_mut().unwrap(), "{probe}") {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{case}: {error}");
        }
        if let Some(reply) = reply_within(&mut child, &probe, Duration::from_secs(5)) {
            let _ = child.kill();
            let _ = child.wait();
            unexpected.push((case, reply));
        } else {
            assert!(!child.wait().unwrap().success(), "{case}: expected a startup refusal");
        }
    }
    assert!(unexpected.is_empty(), "invalid managed launches served MCP: {unexpected:#?}");
    assert!(!socket.exists(), "managed MCP bound the explicit hook socket");
}
