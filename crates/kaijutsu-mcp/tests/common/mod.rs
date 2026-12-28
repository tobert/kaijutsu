//! Shared harness for the session-mirror e2e tests: a real ephemeral SSH
//! server, a `KaijutsuMcp` connected to it, and a `HookListener` driven with
//! the normalized events Claude Code's own payloads adapt to.

#![allow(dead_code)] // Not every test binary uses every helper.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kaijutsu_client::{KeySource, SshConfig};
use kaijutsu_kernel::kernel_db::{CharacterRow, KernelDb};
use kaijutsu_mcp::hook_adapter::HookSource;
use kaijutsu_mcp::hook_listener::HookListener;
use kaijutsu_mcp::hook_types::{HookEvent, HookResponse};
use kaijutsu_mcp::{Backend, KaijutsuMcp, RemoteState};
use kaijutsu_server::{SshServer, SshServerConfig};
use kaijutsu_types::{BlockKind, BlockSnapshot, ContextId, PrincipalId, Role};
use tokio::net::TcpListener;
use tokio::task::LocalSet;

/// The character every MCP session here plays; its rc directory is `mcp`.
pub const MCP_CHARACTER: &str = "mcp-session";

/// capnp-rpc requires a current-thread runtime with a LocalSet.
pub fn run_local<F: std::future::Future<Output = ()>>(f: F) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = LocalSet::new();
    rt.block_on(local.run_until(f));
}

thread_local! {
    /// The person's own `user` key for the server this test started, and its address.
    static OWNER_KEY: std::cell::RefCell<Option<KeySource>> = const { std::cell::RefCell::new(None) };
    static SERVER_ADDR: std::cell::Cell<Option<SocketAddr>> = const { std::cell::Cell::new(None) };
}

/// A connection as the person, for the steps of a test that observe or act as
/// her: the bridge's key is an enrolled agent's, which may start and end its own
/// seat and read and write nothing else in her console.
pub async fn as_owner() -> kaijutsu_client::ActorHandle {
    let key = OWNER_KEY.with(|slot| slot.borrow().clone()).expect("seed_mcp_character ran for this test");
    let addr = SERVER_ADDR.with(std::cell::Cell::get).expect("a bridge connected to the server");
    let actor = kaijutsu_client::spawn_actor(SshConfig {
        host: addr.ip().to_string(), port: addr.port(), username: "owner".to_string(),
        key_source: key, host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
    }, None, "mcp-e2e-owner".into(), false);
    for _ in 0..500 {
        match actor.whoami().await {
            Ok(_) => return actor,
            Err(kaijutsu_client::CallError::NotReady(_)) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(error) => panic!("owner connection failed: {error}"),
        }
    }
    panic!("the owner's connection never became ready");
}

/// Seed the character an MCP session plays into the ephemeral kernel.db.
///
/// The config's key is rebound to that character, as a deployed bridge's own
/// key is: the bridge connects as the character it plays, so it holds that
/// character's seat, which is what lets its hook mirror write there.
pub fn seed_mcp_character(config: &SshServerConfig) {
    let principal = PrincipalId::new();
    // The bridge is an ordinary character now, not the root, so the `kj` verbs
    // these tests run through it, which a root runs unasked, are allowed in the gate.
    allow_in_shipped_gate(config, &["kj context archive", "kj drift push", "echo"]);
    let auth = kaijutsu_server::AuthDb::open(config.auth_db_path.as_ref().expect("an ephemeral config has an auth db"))
        .expect("open the ephemeral auth.db");
    let fingerprint = auth
        .rebind_key_with_role(principal, config.root_key().public_key(), Some("mcp session"), kaijutsu_server::KeyRole::Unknown)
        .expect("bind the bridge's key to the character it plays");
    let kernel_db = KernelDb::open(config.data_dir.as_ref().expect("an ephemeral config has a data dir").join("kernel.db"))
        .expect("open the ephemeral kernel.db");
    // The operator's deliberate act, as `kaijutsu-server enroll-agent-key` does it: this
    // bridge key works for the person whose root console it binds its sessions under.
    let owner = kernel_db.list_characters(false).expect("list the characters").into_iter()
        .find(|row| row.root).expect("an ephemeral kernel has a root character").principal_id;
    auth.enroll_agent_key(&fingerprint, owner).expect("enroll the bridge's key to the person it works for");
    // The person's own key, so a test can observe and act as her, which the bridge's key may not.
    let owner_key = SshServerConfig::ephemeral(0).root_key();
    auth.add_key_with_role(owner, owner_key.public_key(), Some("owner"), kaijutsu_server::KeyRole::User)
        .expect("bind the person's own key");
    OWNER_KEY.with(|slot| *slot.borrow_mut() = Some(KeySource::InMemory(owner_key)));
    kernel_db
        .insert_character(&CharacterRow {
            rc_dir: Some("mcp".into()),
            console_ctx: None,
            mcp_hub_ctx: None,
            principal_id: principal,
            name: MCP_CHARACTER.to_string(),
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        })
        .expect("seed the mcp session character");
    if let Some(mcp_tmpl) = kaijutsu_kernel::authority_seed::authority_template("mcp") {
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, MCP_CHARACTER, mcp_tmpl)
            .expect("seed mcp-session authority.toml");
    }
}

/// A running ephemeral server and the root key that opens it.
pub struct Server {
    pub addr: SocketAddr,
    pub key: KeySource,
    pub config: SshServerConfig,
}

/// Start an ephemeral server on a random port.
pub async fn start_server() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = SshServerConfig::ephemeral(addr.port());
    seed_mcp_character(&config);
    let key = KeySource::InMemory(config.root_key());
    spawn_server(listener, config.clone());
    tokio::task::yield_now().await;
    Server { addr, key, config }
}

pub fn spawn_server(listener: TcpListener, config: SshServerConfig) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        if let Err(e) = SshServer::new(config).run_on_listener(listener).await {
            log::error!("Server error: {e}");
        }
    })
}

/// A `KaijutsuMcp` on `server` as its root, playing [`MCP_CHARACTER`]. With
/// `session_id` `None` it knows no session until a hook event names one.
pub fn connect_mcp(server: &Server, session_id: Option<&str>) -> KaijutsuMcp {
    connect_with(server.addr, server.key.clone(), session_id, Some(MCP_CHARACTER))
}

pub fn connect_with(addr: SocketAddr, key_source: KeySource, session_id: Option<&str>, character: Option<&str>) -> KaijutsuMcp {
    SERVER_ADDR.with(|slot| slot.set(Some(addr)));
    let config = SshConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "test_user".to_string(),
        key_source,
        host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
    };
    KaijutsuMcp::connect_with_config(config, session_id).with_character(character.map(String::from))
}

pub fn remote(mcp: &KaijutsuMcp) -> &RemoteState {
    let Backend::Remote(remote) = mcp.backend() else { panic!("expected a Remote backend") };
    remote
}

/// A listener serving `mcp`'s session identity, as `main` builds it.
pub fn listener_for(mcp: &KaijutsuMcp) -> Arc<HookListener> {
    Arc::new(HookListener::remote(
        remote(mcp).clone(),
        Arc::clone(mcp.session_id_arc()),
        Arc::clone(mcp.agent_name_arc()),
    ))
}

/// Bind `mcp`'s own session, retrying while the actor is still connecting.
pub async fn bind_with_retry(mcp: &KaijutsuMcp) -> kaijutsu_mcp::session_binding::Bound {
    let mut last = String::new();
    for _ in 0..200 {
        match mcp.bind_own_session().await {
            Ok(bound) => return bound,
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the session never bound; last error: {last}");
}

// -- Claude Code's native payloads, adapted as `kaijutsu-mcp hook claude` does --

pub fn adapt(native: serde_json::Value) -> HookEvent {
    HookSource::Claude.adapt(native).expect("a recognized Claude event")
}

pub fn prompt(sid: &str, text: &str) -> HookEvent {
    adapt(serde_json::json!({"session_id": sid, "hook_event_name": "UserPromptSubmit", "prompt": text}))
}

pub fn stop(sid: &str, reply: &str) -> HookEvent {
    adapt(serde_json::json!({"session_id": sid, "hook_event_name": "Stop", "last_assistant_message": reply}))
}

pub fn session_start(sid: &str, source: &str) -> HookEvent {
    adapt(serde_json::json!({"session_id": sid, "hook_event_name": "SessionStart", "source": source, "model": "claude-test"}))
}

pub fn session_end(sid: &str, reason: &str) -> HookEvent {
    adapt(serde_json::json!({"session_id": sid, "hook_event_name": "SessionEnd", "reason": reason}))
}

pub fn bash_after(sid: &str) -> HookEvent {
    adapt(serde_json::json!({
        "session_id": sid, "hook_event_name": "PostToolUse", "tool_name": "Bash",
        "tool_input": {"command": "ls"}, "tool_response": "total 0",
    }))
}

pub fn bash_before(sid: &str) -> HookEvent {
    adapt(serde_json::json!({
        "session_id": sid, "hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": "ls"},
    }))
}

pub fn subagent_start(sid: &str, agent_id: &str, kind: &str) -> HookEvent {
    adapt(serde_json::json!({"session_id": sid, "hook_event_name": "SubagentStart", "agent_id": agent_id, "agent_type": kind}))
}

pub fn subagent_stop(sid: &str, agent_id: &str, kind: &str, reply: &str) -> HookEvent {
    adapt(serde_json::json!({
        "session_id": sid, "hook_event_name": "SubagentStop", "agent_id": agent_id,
        "agent_type": kind, "last_assistant_message": reply,
    }))
}

/// A Claude Code helper (a recap, a prompt suggestion): a subagent event
/// with no `agent_type`.
pub fn helper_start(sid: &str, agent_id: &str) -> HookEvent {
    adapt(serde_json::json!({"session_id": sid, "hook_event_name": "SubagentStart", "agent_id": agent_id, "agent_type": ""}))
}

pub fn helper_stop(sid: &str, agent_id: &str, reply: &str) -> HookEvent {
    adapt(serde_json::json!({
        "session_id": sid, "hook_event_name": "SubagentStop", "agent_id": agent_id, "last_assistant_message": reply,
    }))
}

/// The bindings `kj session list` reports for `sid`'s subagents.
pub async fn subagent_bindings(mcp: &KaijutsuMcp, sid: &str) -> Vec<serde_json::Value> {
    bound_sessions(mcp)
        .await
        .as_array()
        .expect("session list data is an array")
        .iter()
        .filter(|s| s["session_id"] == sid && s["subagent_id"].as_str().is_some_and(|id| !id.is_empty()))
        .cloned()
        .collect()
}

pub fn agent_tool_after(sid: &str, prompt: &str, agent_id: &str) -> HookEvent {
    adapt(serde_json::json!({
        "session_id": sid, "hook_event_name": "PostToolUse", "tool_name": "Agent",
        "tool_input": {"prompt": prompt, "subagent_type": "Explore"},
        "tool_response": {"status": "completed", "agentId": agent_id, "content": [{"type": "text", "text": "done"}]},
    }))
}

/// The text of a hook reply's `context`, or empty.
pub fn note(response: &HookResponse) -> String {
    response.context.clone().unwrap_or_default()
}

/// A reply with no mirror error in it, from hook work that ran to its end.
pub fn assert_mirrored(response: &HookResponse) {
    let note = note(response);
    assert!(!note.contains("mirror error") && !note.contains("was cut short"), "the event was not mirrored: {note}");
}

/// Every block in `ctx`, read from the kernel.
pub async fn blocks(mcp: &KaijutsuMcp, ctx: ContextId) -> Vec<BlockSnapshot> {
    remote(mcp).actor.get_all_blocks(ctx).await.expect("read the context's blocks")
}

/// `(role, text)` of the text blocks the mirror wrote, the rest of the
/// document (shell commands, rc output) left out.
pub async fn mirrored(mcp: &KaijutsuMcp, ctx: ContextId, author: PrincipalId) -> Vec<(Role, String)> {
    blocks(mcp, ctx)
        .await
        .into_iter()
        .filter(|b| b.kind == BlockKind::Text && b.author() == author)
        .map(|b| (b.role, b.content))
        .collect()
}

/// The sessions the kernel has bound, as `kj session list` reports them.
pub async fn bound_sessions(mcp: &KaijutsuMcp) -> serde_json::Value {
    let _ = mcp;
    let owner = as_owner().await;
    let contexts = owner.list_contexts().await.expect("list contexts");
    let root = kaijutsu_client::choose_parent(None, &contexts).expect("one root console");
    let result = owner
        .execute_kj_quiet(root.context_id, ["session", "list"].map(String::from).to_vec())
        .await
        .expect("kj session list");
    assert_eq!(result.exit_code, 0, "kj session list: {}", result.stderr);
    result.data.unwrap_or(serde_json::Value::Null)
}

/// Wait until the actor answers, so a count taken before the first event is real.
pub async fn wait_connected(mcp: &KaijutsuMcp) {
    for _ in 0..200 {
        if remote(mcp).actor.list_contexts().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the actor never connected");
}

pub type SharedSession = Arc<Mutex<Option<String>>>;

/// A tool call fired from inside a subagent: Claude Code runs the parent
/// session's hooks and names the subagent in `agent_id`/`agent_type`.
pub fn bash_before_in(sid: &str, agent_id: &str, kind: &str) -> HookEvent {
    adapt(serde_json::json!({
        "session_id": sid, "hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": "ls"}, "agent_id": agent_id, "agent_type": kind,
    }))
}

/// Write the shipped `gate.toml` into `config`'s kernel config with `keys`
/// added to its global allow tier.
pub fn allow_in_shipped_gate(config: &SshServerConfig, keys: &[&str]) {
    let path = config.config_mounts.host_dir(kaijutsu_types::paths::CONFIG_ROOT).join("gate.toml");
    std::fs::create_dir_all(path.parent().expect("gate.toml has a parent dir")).expect("create the kernel config dir");
    let shipped = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/defaults/gate.toml"))
        .expect("read the shipped gate.toml");
    assert!(!shipped.lines().any(|line| line == "[global]"), "the shipped gate.toml has no global section");
    let added: Vec<String> = keys.iter().map(|k| format!("{k:?}")).collect();
    let widened = format!("{shipped}\n[global]\nallow = [{}]\n", added.join(", "));
    std::fs::write(&path, widened).expect("write gate.toml");
}
