//! Drive the real `kjc` binary against a real kernel: an ephemeral server
//! on a loopback port, reached with the root key it minted.
use std::path::Path;
use std::process::{Command, Output};

use kaijutsu_server::{SshServer, SshServerConfig};

/// A kernel serving on a loopback port for the life of the test process.
fn start_kernel(key_path: &Path) -> u16 {
    let config = SshServerConfig::ephemeral(0);
    config.root_key().write_openssh_file(key_path, Default::default()).expect("write the root key");
    let (port_tx, port_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        rt.block_on(local.run_until(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            port_tx.send(listener.local_addr().unwrap().port()).unwrap();
            let _ = SshServer::new(config).run_on_listener(listener).await;
        }));
    });
    port_rx.recv().expect("the kernel thread reports its port")
}

fn kjc(port: u16, key: &Path, context: &str, args: &[&str]) -> Output {
    kjc_with(port, key, &[&["--context", context], args].concat())
}

/// kjc with no `--context`: it binds a session.
fn kjc_with(port: u16, key: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kjc"))
        .args(["--insecure", "--host", "127.0.0.1", "--port", &port.to_string(), "--key-file"])
        .arg(key)
        .args(args)
        .env_remove("KJC_CONTEXT")
        .env_remove("KJC_SESSION")
        .env_remove("KJC_CHARACTER")
        .env_remove("KAIJUTSU_PARENT")
        .env_remove("KAIJUTSU_KEY_FILE")
        .env_remove("KAIJUTSU_KEY_FINGERPRINT")
        .output()
        .expect("run kjc")
}

fn text(bytes: &[u8]) -> String { String::from_utf8_lossy(bytes).into_owned() }

#[test]
fn kjc_runs_kj_verbs_and_shell_commands_and_returns_their_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let port = start_kernel(&key);
    let root = SshServerConfig::EPHEMERAL_ROOT;

    let made = kjc(port, &key, root, &["kj", "character", "create", "performer", "--rc", "coder"]);
    assert!(made.status.success(), "character: {}{}", text(&made.stdout), text(&made.stderr));
    let created = kjc(port, &key, root, &["kj", "context", "create", "performer", "--name", "verify"]);
    assert!(created.status.success(), "create: {}{}", text(&created.stdout), text(&created.stderr));

    let listed = kjc(port, &key, "verify", &["kj", "block", "list", "--tail", "1"]);
    assert!(listed.status.success(), "list: {}", text(&listed.stderr));
    assert!(text(&listed.stdout).contains("showing the last 1 of"), "{}", text(&listed.stdout));

    let echoed = kjc(port, &key, "verify", &["sh", "echo hello from kjc"]);
    assert_eq!(echoed.status.code(), Some(0), "{}", text(&echoed.stderr));
    assert_eq!(text(&echoed.stdout), "hello from kjc\n");

    let failed = kjc(port, &key, "verify", &["sh", "false"]);
    assert_eq!(failed.status.code(), Some(1), "a failing command's exit code comes back");

    let missing = kjc(port, &key, "no-such-context", &["kj", "context", "list"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing.stderr).contains("--name no-such-context"), "{}", text(&missing.stderr));
}

/// With no `--context`, kjc binds the session `kjc` and every call lands in
/// its one context, performed by the `kjc` character; `--session` names
/// another. Falsified by a context per call, by binding without the
/// character, or by a missing character failing without saying how to make it.
#[test]
fn kjc_without_a_context_funnels_into_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let port = start_kernel(&key);
    let root = SshServerConfig::EPHEMERAL_ROOT;

    let unmade = kjc_with(port, &key, &["kj", "whoami"]);
    assert_eq!(unmade.status.code(), Some(1));
    assert!(text(&unmade.stderr).contains("kj character create kjc"), "{}", text(&unmade.stderr));

    let made = kjc(port, &key, root, &["kj", "character", "create", "kjc", "--rc", "mcp"]);
    assert!(made.status.success(), "character: {}{}", text(&made.stdout), text(&made.stderr));

    let first = kjc_with(port, &key, &["kj", "whoami"]);
    assert!(first.status.success(), "{}{}", text(&first.stdout), text(&first.stderr));
    assert!(text(&first.stdout).contains(" in kjc ("), "{}", text(&first.stdout));
    assert!(text(&first.stdout).contains("mirrors: kjc/kjc"), "{}", text(&first.stdout));
    assert!(text(&first.stdout).contains("\nperformed by kjc\n"), "the kjc character performs it: {}", text(&first.stdout));
    let echoed = kjc_with(port, &key, &["sh", "echo again"]);
    assert_eq!(text(&echoed.stdout), "again\n", "{}", text(&echoed.stderr));
    let again = kjc_with(port, &key, &["kj", "whoami"]);
    assert_eq!(text(&again.stdout), text(&first.stdout), "a second call lands in the same context");

    let named = kjc_with(port, &key, &["--session", "deploy", "kj", "whoami"]);
    assert!(named.status.success(), "{}", text(&named.stderr));
    assert!(text(&named.stdout).contains(" in kjc-deploy ("), "{}", text(&named.stdout));
    assert!(text(&named.stdout).contains("mirrors: kjc/deploy"), "{}", text(&named.stdout));

    let both = kjc_with(port, &key, &["--context", root, "--session", "x", "kj", "whoami"]);
    assert_eq!(both.status.code(), Some(2), "--context and --session conflict: {}", text(&both.stderr));
}

#[test]
fn kjc_json_reads_the_rpc_value_without_reparsing_a_shell_command() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let port = start_kernel(&key);
    let root = SshServerConfig::EPHEMERAL_ROOT;
    let json = |args: &[&str]| {
        let out = kjc(port, &key, root, &[&["kj", "--json"], args].concat());
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let status = json(&["system", "status"]);
    assert_eq!(status["quiesced"], false);
    assert_eq!(status["asks_pending"], 0);
    let ps = json(&["system", "ps"]);
    assert_eq!(ps.as_array().unwrap().len(), 1);
    assert_eq!(ps[0]["command"], r#"kj "system" "ps""#);
    assert_eq!(json(&["context", "info", root])["label"], root);
    let failed = kjc(port, &key, root, &["kj", "--json", "context", "info", "missing"]);
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    assert!(!failed.stderr.is_empty());
}
