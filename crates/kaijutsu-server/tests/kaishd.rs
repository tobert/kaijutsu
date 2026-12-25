//! The default wire tests use a canned Git HEAD. Only the ignored Linux test
//! launches a process: the explicitly selected provider, never a shell or Git.

use crate::common::{PERFORMER, run_local};
use kaijutsu_client::{HostKeyPolicy, KeySource, SshClient, SshConfig, context_create_argv, context_id_from_create_result};
use kaijutsu_kernel::mcp::{CallContext, InstanceId, KernelCallParams, KernelToolResult, McpError, McpResult, ToolContent, servers::ShellServer};
use kaijutsu_server::{AuthDb, KeyRole, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{ContextId, SSH_KAISHD_SUBSYSTEM, SSH_RPC_SUBSYSTEM, SSH_SFTP_SUBSYSTEM, SSH_SHARE_SUBSYSTEM, SessionId};
use kaijutsu_types::kaishd::{Hello, Reply, Request};
use russh::{ChannelMsg, keys::{Algorithm, HashAlg, PrivateKey}};
use serde_json::json;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const HEAD: &str = "abcd1234abcd1234abcd1234abcd1234abcd1234";
const CAT: &str = "cat .kaishd-sentinel";
const WAIT: Duration = Duration::from_secs(10);

struct Fixture {
    addr: SocketAddr,
    server: SharedKernel,
    provider: SshConfig,
    fingerprint: String,
    auth_path: std::path::PathBuf,
    root: SshConfig,
    listener: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        Self::start_with_keys(None).await
    }

    async fn start_with_keys(keys: Option<&std::path::Path>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = SshServerConfig::ephemeral(addr.port());
        let (key, host_key_policy) = if let Some(dir) = keys {
            config = config.with_host_key_path(dir.join("host-key"));
            let host = config.key_source.load_or_generate().unwrap();
            let pin = host.public_key().fingerprint(HashAlg::Sha256).to_string();
            let key = kaijutsu_server::ssh::load_or_generate_host_key(&dir.join("provider-key")).unwrap();
            (key, HostKeyPolicy::PinnedFingerprint(pin))
        } else {
            (PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap(), HostKeyPolicy::AcceptAny)
        };
        // Embed the policy so the standalone test binary needs no source checkout.
        let kernel_config = config.config_mounts.host_dir(kaijutsu_types::paths::CONFIG_ROOT);
        std::fs::create_dir_all(&kernel_config).unwrap();
        let policy = include_str!("../../../assets/defaults/gate.toml");
        let global = "[global]\nallow = [\n";
        assert_eq!(policy.matches(global).count(), 1);
        std::fs::write(kernel_config.join("gate.toml"), policy.replacen(global,
            &format!("{global}  \"pwd\", \"cat\", \"git rev-parse\", \"kj context info\",\n"), 1)).unwrap();
        // Only the remote performer may execute. Leave the control and console rc trees alone.
        let dir = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT).join("probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("authority.toml"), r#"version = 1
[native]
grants = ["facade:shell", "exec", "builtin.block:block_read", "builtin.file:read", "builtin.resources", "builtin.tool_search", "builtin.kernel_info", "supervise", "drive", "drift"]
"#).unwrap();
        let root = config.root_key();
        // The same principal has both keys: only the authenticated key's role distinguishes them.
        let auth_path = config.auth_db_path.clone().unwrap();
        let fingerprint = {
            let db = AuthDb::open(&auth_path).unwrap();
            let owner = db.authenticate(&root.public_key().fingerprint(HashAlg::Sha256).to_string()).unwrap().unwrap();
            db.add_key_with_role(owner, key.public_key(), Some("fixture"), KeyRole::Kaishd).unwrap()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let listener = tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let server = rx.await.unwrap();
        let provider = SshConfig {
            host: addr.ip().to_string(), port: addr.port(), username: SshServerConfig::EPHEMERAL_ROOT.into(),
            key_source: KeySource::InMemory(Arc::new(key)), host_key_policy,
        };
        let root = SshConfig { key_source: KeySource::InMemory(root), ..provider.clone() };
        Self { addr, server, provider, fingerprint, auth_path, root, listener }
    }

    async fn hello(&self, provider: &str, generation: &str) -> (SshClient, BufReader<russh::ChannelStream<russh::client::Msg>>) {
        let mut ssh = SshClient::new(self.provider.clone());
        let mut channel = ssh.connect_subsystem(SSH_KAISHD_SUBSYSTEM).await.unwrap();
        assert!(matches!(timeout(WAIT, channel.wait()).await.unwrap(), Some(ChannelMsg::Success)));
        let mut wire = BufReader::new(channel.into_stream());
        let hello = Hello { version: 1, provider: provider.into(), workspace: "checkout".into(), generation: generation.into() };
        wire.write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes()).await.unwrap();
        if provider == self.fingerprint {
            let mut ready = String::new();
            timeout(WAIT, wire.read_line(&mut ready)).await.expect("registration decision").unwrap();
            assert_eq!(ready, "ready-v1\n");
        }
        (ssh, wire)
    }

    async fn wait_online(&self, expected: bool) {
        timeout(WAIT, async {
            while self.server.kernel.execution().resolve(&self.fingerprint, "checkout").is_ok() != expected {
                sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap_or_else(|_| panic!("provider did not reach online={expected}"));
    }
}

async fn refused(config: SshConfig, subsystem: &str) {
    let mut ssh = SshClient::new(config);
    let mut channel = ssh.connect_subsystem(subsystem).await.expect("authenticate and request subsystem");
    let message = timeout(WAIT, channel.wait()).await.expect("subsystem decision");
    assert!(matches!(message, Some(ChannelMsg::Failure)), "{subsystem}: {message:?}");
}

#[test]
fn provider_and_person_cannot_exchange_subsystems() {
    run_local(|| async {
        let f = Fixture::start().await;
        refused(f.root.clone(), SSH_KAISHD_SUBSYSTEM).await;
        for subsystem in [SSH_RPC_SUBSYSTEM, SSH_SFTP_SUBSYSTEM, SSH_SHARE_SUBSYSTEM] {
            refused(f.provider.clone(), subsystem).await;
        }
    });
}

#[test]
fn hello_cannot_claim_another_keys_fingerprint() {
    run_local(|| async {
        let f = Fixture::start().await;
        let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let claimed = other.public_key().fingerprint(HashAlg::Sha256).to_string();
        let (_ssh, mut wire) = f.hello(&claimed, "g1").await;
        let mut line = String::new();
        assert_eq!(timeout(WAIT, wire.read_line(&mut line)).await.expect("invalid hello closes channel").unwrap(), 0);
        for id in [&claimed, &f.fingerprint] {
            assert!(f.server.kernel.execution().resolve(id, "checkout").is_err());
        }
    });
}

#[test]
fn revocation_withdraws_the_connected_provider_before_dispatch() {
    run_local(|| async {
        let f = Fixture::start().await;
        let (_ssh, mut wire) = f.hello(&f.fingerprint, "g1").await;
        let registry = f.server.kernel.execution();
        let binding = registry.resolve(&f.fingerprint, "checkout").unwrap();
        assert!(AuthDb::open(&f.auth_path).unwrap().remove_key(&f.fingerprint).unwrap());
        registry.run(&binding, "pwd").await.expect_err("revoked provider must lose its session");
        let mut line = String::new();
        assert_eq!(timeout(WAIT, wire.read_line(&mut line)).await.expect("revoked channel closes").unwrap(), 0, "{line}");
        f.wait_online(false).await;
    });
}

async fn call_shell(server: &SharedKernel, context: ContextId, command: &str, background: bool) -> McpResult<KernelToolResult> {
    let (performer, reviewer) = {
        let db = server.kernel_db.lock();
        let performer = db.get_context(context).unwrap().unwrap().performer.unwrap();
        (performer, db.context_holder(db.supervisor_of(context).unwrap().unwrap()).unwrap())
    };
    let caller = CallContext::new(performer, context, SessionId::new(), server.kernel.id()).with_actor(performer, reviewer);
    let mut arguments = json!({"command": command});
    if background {
        arguments["run_in_background"] = json!(true);
    }
    let params = KernelCallParams {
        instance: InstanceId::new(ShellServer::INSTANCE), tool: ShellServer::TOOL.into(), arguments,
    };
    server.kernel.broker().call_tool(params, &caller, CancellationToken::new()).await
}

async fn shell(server: &SharedKernel, context: ContextId, command: &str, background: bool) -> Result<String, String> {
    let result = call_shell(server, context, command, background).await.unwrap();
    let [ToolContent::Json(envelope)] = result.content.as_slice() else { panic!("{result:?}") };
    if result.is_error {
        assert_eq!(envelope["status"], "rejected", "{command}: {envelope}");
        return Err(envelope.to_string());
    }
    assert_eq!(envelope["status"], "done", "{command}: {envelope}");
    Ok(envelope["stdout"].as_str().expect("stdout").trim_end().to_string())
}

#[test]
fn bound_shell_routes_only_probes_and_never_falls_back() {
    run_local(|| async {
        let f = Fixture::start().await;
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join(".kaishd-sentinel"), "kernel-only").unwrap();
        std::fs::write(remote.path().join(".kaishd-sentinel"), "provider-only").unwrap();
        let remote_path = remote.path().display().to_string();
        let (mut ssh, mut wire) = f.hello(&f.fingerprint, "g1").await;
        f.wait_online(true).await;
        let worker = tokio::task::spawn_local(async move {
            let mut commands = Vec::new();
            loop {
                let mut line = String::new();
                if wire.read_line(&mut line).await.unwrap() == 0 { break; }
                let request: Request = serde_json::from_str(&line).unwrap();
                assert_eq!(request.workspace, "checkout");
                assert_eq!(request.generation, "g1");
                let output = match request.command.as_str() {
                    "pwd" => remote.path().display().to_string(),
                    CAT => std::fs::read_to_string(remote.path().join(".kaishd-sentinel")).unwrap(),
                    "git rev-parse HEAD" => HEAD.to_string(),
                    other => panic!("unexpected provider command: {other}"),
                };
                commands.push(request.command);
                let reply = Reply { id: request.id, result: Ok(output) };
                wire.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
            }
            commands
        });
        let (placed, control) = exercise_placement(&f, local.path(), &remote_path).await;
        ssh.disconnect().await.unwrap();
        f.wait_online(false).await;
        let commands = timeout(WAIT, worker).await.unwrap().unwrap();
        assert_eq!(commands, ["pwd", CAT, "git rev-parse HEAD"]);
        check_offline(&f, placed, control).await;

        let (mut replacement, mut wire) = f.hello(&f.fingerprint, "g2").await;
        let current = f.server.kernel.execution().resolve(&f.fingerprint, "checkout").unwrap();
        assert_eq!(current.generation, "g2");
        shell(&f.server, placed, "pwd", false).await.expect_err("g1 context must not follow g2");
        replacement.disconnect().await.unwrap();
        let mut line = String::new();
        assert_eq!(timeout(WAIT, wire.read_line(&mut line)).await.unwrap().unwrap(), 0, "stale probe: {line}");
    });
}

async fn exercise_placement(f: &Fixture, local: &std::path::Path, remote_path: &str) -> (ContextId, ContextId) {
    timeout(Duration::from_secs(45), async {
        let client = kaijutsu_client::connect_ssh(f.root.clone()).await.unwrap();
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let cwd = local.to_str().unwrap();
        let control = kj.execute_kj_quiet(root, &context_create_argv("control", PERFORMER, Some(cwd))).await.unwrap();
        let control = context_id_from_create_result(&control).unwrap();
        assert_eq!(shell(&f.server, control, CAT, false).await.unwrap(), "kernel-only");
        let character = ["character", "create", "probe", "--rc", "banto"].map(String::from);
        let result = kj.execute_kj_quiet(root, &character).await.unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        let remote_args = |label: &str, performer: &str| {
            let mut args = context_create_argv(label, performer, None);
            args.extend(["--execution", f.fingerprint.as_str(), "--workspace", "checkout"].map(String::from));
            args
        };
        let denied = kj.execute_kj_quiet(root, &remote_args("no-exec", PERFORMER)).await.unwrap();
        let denied = context_id_from_create_result(&denied).unwrap();
        let binding = f.server.kernel.broker().binding(&denied).await.unwrap();
        assert!(binding.allows_tool(&InstanceId::new(ShellServer::INSTANCE), ShellServer::TOOL));
        assert!(!binding.has_authority("exec"));
        let error = call_shell(&f.server, denied, "pwd", false).await.expect_err("shell alone cannot spend exec");
        assert!(matches!(error, McpError::CapabilityDenied { .. }), "{error:?}");
        let created = kj.execute_kj_quiet(root, &remote_args("placed", "probe")).await.unwrap();
        let placed = context_id_from_create_result(&created).unwrap();
        let binding = f.server.kernel.broker().binding(&placed).await.unwrap();
        assert!(binding.allows_tool(&InstanceId::new(ShellServer::INSTANCE), ShellServer::TOOL));
        assert!(binding.has_authority("exec"));
        for (command, expected) in [("pwd", remote_path), (CAT, "provider-only"), ("git rev-parse HEAD", HEAD)] {
            assert_eq!(shell(&f.server, placed, command, false).await.unwrap(), expected);
        }
        shell(&f.server, placed, "pwd; kj context list", false).await.expect_err("mixed command");
        shell(&f.server, placed, "pwd", true).await.expect_err("background probe");
        (placed, control)
    }).await.expect("placement checks timed out")
}

async fn check_offline(f: &Fixture, placed: ContextId, control: ContextId) {
    shell(&f.server, placed, "pwd", false).await.expect_err("no local pwd after disconnect");
    let info = shell(&f.server, placed, "kj context info .", false).await.unwrap();
    let placement = format!("Execution: {} workspace: checkout (unavailable)", f.fingerprint);
    assert!(info.contains(&placement), "{info}");
    assert_eq!(shell(&f.server, control, CAT, false).await.unwrap(), "kernel-only");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "set KAIJUTSU_KAISHD_BIN to an absolute path to a trusted kaijutsu-kaishd binary"]
fn real_daemon_loopback() {
    daemon_canary(false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "set KAIJUTSU_KAISHD_BIN to a trusted daemon; intentionally withholds the SSH greeting"]
fn real_daemon_timeout_cleanup() {
    daemon_canary(true);
}

#[cfg(target_os = "linux")]
fn daemon_canary(stall: bool) {
    use futures::FutureExt;
    use std::{fs, os::unix::fs::PermissionsExt, panic::AssertUnwindSafe, path::PathBuf, process::{Child, Command, ExitStatus, Stdio}};

    struct Provider(Child);
    impl Provider {
        async fn reap(&mut self) -> std::io::Result<ExitStatus> {
            timeout(WAIT, async {
                loop {
                    if let Some(status) = self.0.try_wait()? { return Ok(status); }
                    sleep(Duration::from_millis(10)).await;
                }
            }).await.map_err(|_| std::io::Error::other("daemon was not reaped within deadline"))?
        }
    }

    impl Drop for Provider {
        fn drop(&mut self) {
            // Backstop only. Explicit teardown runs outside the test body's deadline.
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
            }
        }
    }

    let binary = PathBuf::from(std::env::var_os("KAIJUTSU_KAISHD_BIN").expect("set KAIJUTSU_KAISHD_BIN"));
    assert!(binary.is_absolute(), "supply an absolute daemon path");
    let binary = binary.canonicalize().unwrap();
    assert!(binary.is_file());
    run_local(move || async move {
        let (temp, dir, local, checkout, logs, f, stalled) = timeout(Duration::from_secs(30), async {
            let temp = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o700)).tempdir().unwrap();
            let dir = temp.path().canonicalize().unwrap();
            let local = dir.join("kernel");
            let checkout = dir.join("checkout");
            let logs = dir.join("logs");
            fs::create_dir(&local).unwrap();
            fs::create_dir(&logs).unwrap();
            fs::create_dir_all(checkout.join(".git/refs/heads")).unwrap();
            fs::write(checkout.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            fs::write(checkout.join(".git/refs/heads/main"), format!("{HEAD}\n")).unwrap();
            fs::write(local.join(".kaishd-sentinel"), "kernel-only").unwrap();
            fs::write(checkout.join(".kaishd-sentinel"), "provider-only").unwrap();
            let f = Fixture::start_with_keys(Some(&dir)).await;
            let stalled = if stall { Some(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()) } else { None };
            (temp, dir, local, checkout, logs, f, stalled)
        }).await.expect("loopback fixture startup timed out");
        let HostKeyPolicy::PinnedFingerprint(pin) = &f.provider.host_key_policy else { panic!("missing pin") };
        let addr = stalled.as_ref().map(|socket| socket.local_addr().unwrap()).unwrap_or(f.addr);
        assert!(addr.ip().is_loopback());
        let mut daemon = Provider(Command::new(binary)
            .env_clear().env("KAIJUTSU_OTEL_FILE_DIR", &logs)
            .stdin(Stdio::null()).current_dir(&dir)
            .arg("--host").arg(addr.ip().to_string()).arg("--port").arg(addr.port().to_string())
            .arg("--server-fingerprint").arg(pin).arg("--key-file").arg(dir.join("provider-key"))
            .args(["--workspace", "checkout", "--generation", "g1"]).arg("--root").arg(&checkout)
            .spawn().expect("start the selected kaijutsu-kaishd"));
        let pid = daemon.0.id();
        let checks = async {
            f.wait_online(true).await;
            let (placed, control) = exercise_placement(&f, &local, checkout.to_str().unwrap()).await;

            // Revoke instead of killing on success: the peer sees EOF and drains its local audit log.
            assert!(AuthDb::open(&f.auth_path).unwrap().remove_key(&f.fingerprint).unwrap());
            shell(&f.server, placed, "pwd", false).await.expect_err("revoked key");
            f.wait_online(false).await;
            let exit = daemon.reap().await.expect("daemon did not exit after EOF");
            assert!(exit.success(), "daemon exited with {exit}");
            check_offline(&f, placed, control).await;

            let records = fs::read_to_string(logs.join("logs.jsonl")).unwrap();
            assert_eq!(records.matches("kaishd.registration").count(), 1);
            for field in ["kaishd.request", "request.id", "admitted"] {
                assert_eq!(records.matches(field).count(), 3, "expected three probes: {field}");
            }
            for field in ["duration_us", "success"] {
                assert_eq!(records.matches(field).count(), 4, "registration and three probes: {field}");
            }
            for secret in ["provider-only", "kernel-only", HEAD, ".kaishd-sentinel", "git rev-parse", "pwd", "PRIVATE KEY",
                dir.to_str().unwrap(), f.fingerprint.as_str(), pin.as_str()] {
                assert!(!records.contains(secret), "audit record leaked fixture data");
            }
        };
        let mut connection = None;
        let outcome = AssertUnwindSafe(async {
            // Hold the peer before SSH authentication. Failure to connect is not a registration timeout.
            if let Some(listener) = &stalled {
                let (stream, peer) = timeout(WAIT, listener.accept()).await.expect("daemon never connected").unwrap();
                assert!(peer.ip().is_loopback());
                connection = Some(stream);
            }
            let budget = if stall { Duration::from_millis(300) } else { Duration::from_secs(60) };
            timeout(budget, checks).await
        }).catch_unwind().await;

        // Keep the process and both listeners outside the cancelled future. Reap before
        // closing the stalled socket so natural EOF cannot mask a missing kill.
        let before_cleanup = daemon.0.try_wait();
        let kill = if matches!(before_cleanup, Ok(Some(_))) { Ok(()) } else { daemon.0.kill() };
        let reaped = daemon.reap().await;
        drop(daemon);
        drop(connection);
        drop(stalled);
        let shutdown = timeout(WAIT, f.server.kernel.shutdown_runtime_worker()).await;
        f.listener.abort();
        let listener = timeout(WAIT, f.listener).await;
        temp.close().unwrap();
        assert!(!dir.try_exists().unwrap(), "temporary credentials or checkout remain");
        assert!(listener.unwrap().unwrap_err().is_cancelled());
        assert!(!f.auth_path.parent().unwrap().try_exists().unwrap(), "ephemeral server config remains");
        for socket in [addr, f.addr] {
            let error = timeout(WAIT, tokio::net::TcpStream::connect(socket)).await.unwrap().expect_err("listener still open");
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
        }
        kill.expect("could not terminate daemon");
        let status = reaped.expect("could not reap daemon");
        assert!(!PathBuf::from(format!("/proc/{pid}")).try_exists().unwrap(), "daemon PID {pid} remains");
        shutdown.unwrap().unwrap();
        match outcome {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(result) if stall => {
                result.expect_err("stalled daemon registered");
                use std::os::unix::process::ExitStatusExt;
                assert!(before_cleanup.unwrap().is_none(), "daemon exited before the timeout cleanup");
                assert_eq!(status.signal(), Some(9), "timeout must kill a live daemon: {status}");
            }
            Ok(result) => result.expect("loopback daemon test timed out"),
        }
    });
}
