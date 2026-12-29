//! Drive the real `kjc` binary against a real kernel: an ephemeral server
//! on a loopback port, reached with the root key it minted.
use std::path::Path;
use std::process::{Command, Output};

use kaijutsu_server::{SshServer, SshServerConfig};

/// A kernel serving on a loopback port for the life of the test process.
fn start_kernel(key_path: &Path) -> u16 {
    let config = SshServerConfig::ephemeral(0);
    let rc = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
    for (name, body) in [
        ("kjc", include_str!("../../../assets/defaults/authority/mcp.toml")),
        ("worker", include_str!("../../../assets/defaults/authority/coder.toml")),
    ] {
        let dir = rc.join(name);
        std::fs::create_dir_all(&dir).expect("create test authority dir");
        std::fs::write(dir.join("authority.toml"), body).expect("seed test authority.toml");
    }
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
    kjc_command()
        .args(["--insecure", "--host", "127.0.0.1", "--port", &port.to_string(), "--key-file"])
        .arg(key)
        .args(args)
        .output()
        .expect("run kjc")
}

fn kjc_command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kjc"));
    cmd.env_remove("KJC_CONTEXT")
        .env_remove("KJC_SESSION")
        .env_remove("KJC_CHARACTER")
        .env_remove("KAIJUTSU_PARENT")
        .env_remove("KAIJUTSU_KEY_FILE")
        .env_remove("KAIJUTSU_KEY_FINGERPRINT");
    cmd
}

fn text(bytes: &[u8]) -> String { String::from_utf8_lossy(bytes).into_owned() }

#[test]
fn kjc_help_distinguishes_host_arguments_from_kaish_source() {
    let help = |args: &[&str]| {
        let out = kjc_command().args(args).output().expect("run kjc help");
        assert!(out.status.success(), "{}", text(&out.stderr));
        text(&out.stdout)
    };
    let top = help(&["--help"]);
    assert!(top.contains("host shell") && top.contains("one kaish"), "{top}");
    let kj = help(&["kj", "--help"]);
    assert!(kj.contains("separate arguments") && kj.contains("before the verb") && kj.contains("after the verb"), "{kj}");
    assert!(kj.contains("kjc kj --json character list") && kj.contains("character list --json"), "{kj}");
    let sh = help(&["sh", "--help"]);
    assert!(sh.contains("one argument") && sh.contains("kjc sh '"), "{sh}");
}

#[test]
fn kjc_rejects_a_command_packed_into_the_verb_without_splitting_it() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let port = start_kernel(&key);
    let out = kjc(port, &key, SshServerConfig::EPHEMERAL_ROOT, &["kj", "context list"]);
    let error = text(&out.stderr);
    assert!(!out.status.success() && out.stdout.is_empty(), "{}", text(&out.stdout));
    assert!(error.contains("separate arguments") && error.contains("kjc sh"), "{error}");
}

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

    let quoted = kjc(port, &key, "verify", &["sh", "echo 'two  words $HOME' && echo done"]);
    assert_eq!(text(&quoted.stdout), "two  words $HOME\ndone\n", "{}", text(&quoted.stderr));
    let extra = kjc(port, &key, "verify", &["sh", "echo", "extra"]);
    assert_eq!(extra.status.code(), Some(2), "{}", text(&extra.stderr));

    let failed = kjc(port, &key, "verify", &["sh", "false"]);
    assert_eq!(failed.status.code(), Some(1), "a failing command's exit code comes back");

    let missing = kjc(port, &key, "tester's notes", &["kj", "context", "list"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing.stderr).contains(r"--name 'tester'\''s notes'"), "{}", text(&missing.stderr));
    let flag = kjc_with(port, &key, &["--context=--confirm", "kj", "whoami"]);
    assert!(text(&flag.stderr).contains("--name='--confirm'"), "{}", text(&flag.stderr));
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
    assert!(text(&unmade.stderr).contains(&format!("--context '{root}' kj character create 'kjc' --rc 'mcp'")), "{}", text(&unmade.stderr));

    let custom = kjc_with(port, &key, &["--character", "reader's helper", "kj", "whoami"]);
    assert!(text(&custom.stderr).contains(r"kj character create 'reader'\''s helper' --rc 'mcp'"), "{}", text(&custom.stderr));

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
    assert!(json(&["character", "list"])[0].is_string());
    assert!(json(&["character", "list", "--json"])[0]["name"].is_string());
    let shell_json = kjc(port, &key, root, &["sh", "kj --json context status -- ."]);
    assert!(shell_json.status.success(), "{}{}", text(&shell_json.stdout), text(&shell_json.stderr));
    let unsupported = kjc(port, &key, root, &["kj", "context", "current", "--json"]);
    assert!(!unsupported.status.success(), "a trailing flag belongs to the verb");
    let failed = kjc(port, &key, root, &["kj", "--json", "context", "info", "missing"]);
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    assert!(!failed.stderr.is_empty());
}

#[test]
fn kjc_kj_preserves_literal_arguments_and_flag_shaped_operands() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let port = start_kernel(&key);
    let root = SshServerConfig::EPHEMERAL_ROOT;
    for body in ["two  words 'a' \"b\" \\ $HOME $(echo no) `echo no` ; 00123#4\n会術", ""] {
        let made = kjc(port, &key, root, &["kj", "--json", "block", "create", "--role", "user", "--kind", "text", "--content", body]);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let ids: Vec<String> = serde_json::from_slice(&made.stdout).unwrap();
        let read = kjc(port, &key, root, &["kj", "block", "read", &ids[0], "--no-line-numbers"]);
        assert_eq!(text(&read.stdout), format!("{body}\n"), "{}", text(&read.stderr));
    }
    let help = kjc(port, &key, root, &["kj", "shadow", "describe", "--help"]);
    assert!(text(&help.stdout).contains("'0123abcd#7'"), "{}{}", text(&help.stdout), text(&help.stderr));
    for args in [&["kj", "context", "info", "--", "--confirm"][..], &["kj", "context", "info", "help"]] {
        let lookup = kjc(port, &key, root, args);
        assert!(!lookup.status.success(), "{args:?}: {}", text(&lookup.stdout));
        assert!(text(&lookup.stderr).contains(args.last().unwrap()), "{}", text(&lookup.stderr));
    }
}

#[test]
fn kjc_latch_offers_a_host_command_for_the_same_context_and_operands() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let port = start_kernel(&key);
    let root = SshServerConfig::EPHEMERAL_ROOT;
    let label = "tester's $notes `echo no`";
    let made = kjc(port, &key, root, &["kj", "character", "create", "worker", "--rc", "coder"]);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let created = kjc(port, &key, root, &["kj", "context", "create", "worker", "--name", label]);
    assert!(created.status.success(), "{}", text(&created.stderr));
    let held = kjc(port, &key, root, &["kj", "context", "retag", "--", "--confirm", label]);
    let error = text(&held.stderr);
    assert_eq!(held.status.code(), Some(2), "{error}");
    let hint = error.lines().find_map(|line| line.strip_prefix("To confirm, run: ")).unwrap_or_else(|| panic!("{error}"));
    assert!(hint.contains(r"'tester'\''s $notes `echo no`'"), "{hint}");
    let words = kaijutsu_client::kj_argv(hint).unwrap();
    assert_eq!(words, [
        "kjc", "--host", "127.0.0.1", "--port", &port.to_string(), "--insecure", "--key-file", key.to_str().unwrap(),
        "--context", root, "kj", "context", "retag", "--confirm", "--", "--confirm", label,
    ], "{hint}");
    let replay = kjc_command().args(&words[1..]).output().expect("run the host confirmation");
    assert!(replay.status.success(), "{}", text(&replay.stderr));
    let lookup = kjc(port, &key, root, &["kj", "--json", "context", "info", "--", "--confirm"]);
    assert!(lookup.status.success(), "{}", text(&lookup.stderr));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&lookup.stdout).unwrap()["label"], "--confirm");
}
