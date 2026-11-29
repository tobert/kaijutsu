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
    let id = request["id"].clone();
    writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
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
                if value["id"] == id {
                    return value;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.wait().unwrap();
                panic!("kaijutsu-mcp closed stdout before answering {request} ({status})");
            }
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

/// A script drives `kaijutsu-mcp --connect` with no agent host: no hook
/// event and no Claude Code descriptor names a session, so it names its own
/// with `--session`. The context binds as agent `script`, and the same name
/// binds the same context on the next run. Falsified by a scripted bridge
/// failing its first call for want of a session id.
#[test]
fn a_scripted_bridge_names_its_own_session() {
    let scratch = Scratch::new("script");
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = std_listener.local_addr().unwrap().port();
    let config = kaijutsu_server::SshServerConfig::ephemeral(port);
    let key = scratch.0.join("key");
    config.root_key().write_openssh_file(&key, Default::default()).expect("write test key");
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        rt.block_on(local.run_until(async move {
            std_listener.set_nonblocking(true).unwrap();
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            let _ = kaijutsu_server::SshServer::new(config).run_on_listener(listener).await;
        }));
    });

    let run = |tag: &str| -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
            .args(["--connect", "--insecure", "--host", "127.0.0.1", "--port", &port.to_string()])
            .args(["--character", kaijutsu_server::SshServerConfig::EPHEMERAL_PERFORMER, "--session", "bench-admin", "--key-file"])
            .arg(&key)
            .env("XDG_RUNTIME_DIR", scratch.0.join(tag))
            .env("HOME", &scratch.0)
            .env_remove("KAIJUTSU_KEY_FINGERPRINT")
            .env_remove("KAIJUTSU_KEY_FILE")
            .env_remove("CLAUDECODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kaijutsu-mcp");
        std::fs::create_dir_all(scratch.0.join(tag)).unwrap();
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "script-test", "version": "0"}}});
        writeln!(child.stdin.as_mut().unwrap(), "{init}").unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).unwrap();
        let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "shell", "arguments": {"command": "kj whoami"}}});
        writeln!(child.stdin.as_mut().unwrap(), "{call}").unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| {
                let _ = child.kill();
                panic!("no answer to the shell call")
            });
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["id"] == 2 {
                let _ = child.kill();
                let _ = child.wait();
                return value;
            }
        }
    };

    let first = run("one");
    let env = &first["result"]["structuredContent"];
    assert_eq!(env["status"], "done", "{first:#}");
    assert_eq!(env["data"]["agent_session"]["key"], "script/bench-admin", "{first:#}");
    let context = env["data"]["context"]["context_id"].clone();
    let second = run("two");
    assert_eq!(second["result"]["structuredContent"]["data"]["context"]["context_id"], context, "the same name binds the same context: {second:#}");
}
