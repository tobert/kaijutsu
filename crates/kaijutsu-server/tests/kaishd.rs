//! Wave 2 wire and loopback tests for `kaijutsu-kaishd` (`kaishd.capnp` over `SSH_KAISHD_SUBSYSTEM`).
//!
//! Default tests run mock `KaishdProvider` peers over real SSH + `capnp-rpc` against
//! shipped `assets/defaults/gate.toml` (no `[global].allow` expansion).
//! Ignored Linux tests exercise the real compiled `kaijutsu-kaishd` binary.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use capnp::capability::Promise;
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use futures::AsyncReadExt;
use kaijutsu_client::{
    HostKeyPolicy, KeySource, SshClient, SshConfig, context_create_argv,
    context_id_from_create_result,
};
use kaijutsu_kernel::mcp::{
    CallContext, InstanceId, KernelCallParams, KernelToolResult, McpResult, ToolContent,
    servers::ShellServer,
};
use kaijutsu_server::kaishd_capnp::{self, kaishd_host, kaishd_provider};
use kaijutsu_server::{AuthDb, KeyRole, SharedKernel, SshServer, SshServerConfig, kaishd_reader_options};
use kaijutsu_types::kaishd::{
    Hello, OpStatus, OpStatusState, PROTOCOL_VERSION, Profile, Reject, RejectReason,
    RunKaishReply, RunKaishRequest, RunOutcome, Termination,
};
use kaijutsu_types::{
    ContextId, SSH_KAISHD_SUBSYSTEM, SSH_UI_SUBSYSTEM, SSH_SFTP_SUBSYSTEM, SSH_SHARE_SUBSYSTEM,
    SSH_XR_SUBSYSTEM, SessionId,
};
use russh::ChannelMsg;
use russh::keys::{Algorithm, HashAlg, PrivateKey};
use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use crate::common::{PERFORMER, run_local};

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
            let key =
                kaijutsu_server::ssh::load_or_generate_host_key(&dir.join("provider-key")).unwrap();
            (key, HostKeyPolicy::PinnedFingerprint(pin))
        } else {
            (
                PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap(),
                HostKeyPolicy::AcceptAny,
            )
        };
        // The shipped gate.toml and one operator key, `wc`, for the unbound
        // control and the bound builder. Read-only inspection needs no key.
        let kernel_config = config.config_mounts.host_dir(kaijutsu_types::paths::CONFIG_ROOT);
        std::fs::create_dir_all(&kernel_config).unwrap();
        std::fs::write(
            kernel_config.join("gate.toml"),
            concat!(include_str!("../../../assets/defaults/gate.toml"), "\n[global]\nallow = [\"wc\"]\n"),
        )
        .unwrap();

        // Kaibo-style read-only performer (no `exec`) + exec-capable builder performer.
        let rc_root = config
            .config_mounts
            .host_dir(kaijutsu_types::paths::RC_ROOT);
        let dir = rc_root.join("probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("authority.toml"),
            r#"version = 1
[native]
grants = ["facade:shell", "facade:shell_readonly", "builtin.file:read", "builtin.block:block_read", "builtin.resources", "builtin.tool_search", "builtin.kernel_info", "supervise", "drive", "drift"]
"#,
        )
        .unwrap();
        let builder_dir = rc_root.join("builder");
        std::fs::create_dir_all(&builder_dir).unwrap();
        std::fs::write(
            builder_dir.join("authority.toml"),
            r#"version = 1
[native]
grants = ["facade:shell", "facade:shell_readonly", "exec", "builtin.file", "builtin.block:block_read", "builtin.resources", "builtin.tool_search", "builtin.kernel_info", "supervise", "drive", "drift"]
"#,
        )
        .unwrap();

        let root = config.root_key();
        let auth_path = config.auth_db_path.clone().unwrap();
        let fingerprint = {
            let db = AuthDb::open(&auth_path).unwrap();
            let owner = db
                .authenticate(&root.public_key().fingerprint(HashAlg::Sha256).to_string())
                .unwrap()
                .unwrap();
            db.add_key_with_role(owner, key.public_key(), Some("fixture"), KeyRole::Kaishd)
                .unwrap()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let listener = tokio::task::spawn_local(async move {
            SshServer::new(config)
                .run_on_listener_with_kernel_sink(listener, tx)
                .await
                .unwrap();
        });
        let server = rx.await.unwrap();
        let provider = SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: SshServerConfig::EPHEMERAL_ROOT.into(),
            key_source: KeySource::InMemory(Arc::new(key)),
            host_key_policy,
        };
        let root = SshConfig {
            key_source: KeySource::InMemory(root),
            ..provider.clone()
        };
        Self {
            addr,
            server,
            provider,
            fingerprint,
            auth_path,
            root,
            listener,
        }
    }

    async fn wait_online(&self, expected: bool) {
        timeout(WAIT, async {
            while self
                .server
                .kernel
                .execution()
                .resolve(&self.fingerprint, "checkout")
                .is_ok()
                != expected
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("provider did not reach online={expected}"));
    }
}

struct MockConnection {
    ssh: SshClient,
    host: kaishd_host::Client,
    session: Option<kaishd_capnp::kaishd_session::Client>,
    rpc_task: tokio::task::JoinHandle<Result<(), capnp::Error>>,
}

impl MockConnection {
    async fn connect_and_register(
        config: &SshConfig,
        hello: &Hello,
        provider: kaishd_provider::Client,
    ) -> Result<Self, String> {
        let mut ssh = SshClient::new(config.clone());
        let channel = ssh
            .connect_subsystem(SSH_KAISHD_SUBSYSTEM)
            .await
            .map_err(|e| e.to_string())?;
        let (reader, writer) = channel.into_stream().compat().split();
        let network = twoparty::VatNetwork::new(
            reader,
            writer,
            rpc_twoparty_capnp::Side::Client,
            kaishd_reader_options(),
        );
        let mut rpc_system = RpcSystem::new(Box::new(network), None);
        let host: kaishd_host::Client = rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
        let rpc_task = tokio::task::spawn_local(rpc_system);

        let mut req = host.register_request();
        write_hello(req.get().init_hello(), hello);
        req.get().set_provider(provider);
        let resp = timeout(WAIT, req.send().promise)
            .await
            .map_err(|_| "register timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let session = resp
            .get()
            .and_then(|r| r.get_session())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            ssh,
            host,
            session: Some(session),
            rpc_task,
        })
    }

    async fn disconnect(mut self) {
        self.session.take();
        self.rpc_task.abort();
        let _ = self.ssh.disconnect().await;
    }
}

type RunHandler = Box<dyn Fn(RunKaishRequest) -> RunKaishReply>;

struct MockProvider {
    ping_ok: Rc<RefCell<bool>>,
    hang_ping: Rc<RefCell<bool>>,
    handler: Rc<RunHandler>,
    await_map: Rc<RefCell<HashMap<String, OpStatusState>>>,
    hang_run_ids: Rc<RefCell<HashMap<String, oneshot::Sender<()>>>>,
    seen_programs: Rc<RefCell<Vec<String>>>,
    artifact_bytes: Rc<RefCell<HashMap<String, Vec<u8>>>>,
}

impl MockProvider {
    fn new(handler: impl Fn(RunKaishRequest) -> RunKaishReply + 'static) -> Self {
        Self {
            ping_ok: Rc::new(RefCell::new(true)),
            hang_ping: Rc::new(RefCell::new(false)),
            handler: Rc::new(Box::new(handler)),
            await_map: Rc::new(RefCell::new(HashMap::new())),
            hang_run_ids: Rc::new(RefCell::new(HashMap::new())),
            seen_programs: Rc::new(RefCell::new(Vec::new())),
            artifact_bytes: Rc::new(RefCell::new(HashMap::new())),
        }
    }
}

#[allow(refining_impl_trait)]
impl kaishd_provider::Server for MockProvider {
    fn ping(
        self: Rc<Self>,
        _params: kaishd_provider::PingParams,
        _results: kaishd_provider::PingResults,
    ) -> Promise<(), capnp::Error> {
        if *self.hang_ping.borrow() {
            return Promise::from_future(std::future::pending());
        }
        if *self.ping_ok.borrow() {
            Promise::ok(())
        } else {
            Promise::err(capnp::Error::failed("ping refused".into()))
        }
    }

    fn run_kaish(
        self: Rc<Self>,
        params: kaishd_provider::RunKaishParams,
        mut results: kaishd_provider::RunKaishResults,
    ) -> Promise<(), capnp::Error> {
        let req = read_run_req(params.get().unwrap().get_req().unwrap());
        self.seen_programs.borrow_mut().push(req.program.clone());
        if let Some(notify) = self.hang_run_ids.borrow_mut().remove(&req.program) {
            let _ = notify.send(());
            return Promise::from_future(std::future::pending());
        }
        let reply = (self.handler)(req);
        write_run_reply(results.get().init_res(), &reply);
        Promise::ok(())
    }

    fn query_status(
        self: Rc<Self>,
        params: kaishd_provider::QueryStatusParams,
        mut results: kaishd_provider::QueryStatusResults,
    ) -> Promise<(), capnp::Error> {
        let list = params.get().unwrap().get_op_ids().unwrap();
        let mut out = results.get().init_statuses(list.len());
        let map = self.await_map.borrow();
        for (i, item) in list.iter().enumerate() {
            let id = item.unwrap().to_str().unwrap();
            let state = map.get(id).cloned().unwrap_or(OpStatusState::Unknown);
            write_op_status(
                out.reborrow().get(i as u32),
                &OpStatus {
                    op_id: id.into(),
                    state,
                },
            );
        }
        Promise::ok(())
    }

    fn cancel(
        self: Rc<Self>,
        _params: kaishd_provider::CancelParams,
        mut results: kaishd_provider::CancelResults,
    ) -> Promise<(), capnp::Error> {
        results.get().set_cancelled(true);
        Promise::ok(())
    }

    fn await_op(
        self: Rc<Self>,
        params: kaishd_provider::AwaitOpParams,
        mut results: kaishd_provider::AwaitOpResults,
    ) -> Promise<(), capnp::Error> {
        let id = params
            .get()
            .unwrap()
            .get_op_id()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let state = self
            .await_map
            .borrow()
            .get(&id)
            .cloned()
            .unwrap_or_else(|| {
                // Fallback: wildcard entry "*" lets bounce tests match dynamically generated op_id.
                self.await_map
                    .borrow()
                    .get("*")
                    .cloned()
                    .unwrap_or(OpStatusState::Unknown)
            });
        write_op_status(results.get().init_status(), &OpStatus { op_id: id, state });
        Promise::ok(())
    }

    fn file_read(
        self: Rc<Self>,
        _params: kaishd_provider::FileReadParams,
        mut results: kaishd_provider::FileReadResults,
    ) -> Promise<(), capnp::Error> {
        let mut r = results.get().init_res().init_rejected();
        r.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
        r.set_message("mock file_read unconfigured");
        Promise::ok(())
    }

    fn file_edit(
        self: Rc<Self>,
        _params: kaishd_provider::FileEditParams,
        mut results: kaishd_provider::FileEditResults,
    ) -> Promise<(), capnp::Error> {
        let mut r = results.get().init_res().init_rejected();
        r.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
        r.set_message("mock file_edit unconfigured");
        Promise::ok(())
    }

    fn file_write(
        self: Rc<Self>,
        _params: kaishd_provider::FileWriteParams,
        mut results: kaishd_provider::FileWriteResults,
    ) -> Promise<(), capnp::Error> {
        let mut r = results.get().init_res().init_rejected();
        r.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
        r.set_message("mock file_write unconfigured");
        Promise::ok(())
    }

    fn read_artifact(
        self: Rc<Self>,
        params: kaishd_provider::ReadArtifactParams,
        mut results: kaishd_provider::ReadArtifactResults,
    ) -> Promise<(), capnp::Error> {
        let req = params.get().unwrap().get_req().unwrap();
        let path = req.get_path().unwrap().to_str().unwrap().to_string();
        let offset = req.get_offset() as usize;
        let max_bytes = req.get_max_bytes() as usize;
        let map = self.artifact_bytes.borrow();
        let Some(bytes) = map.get(&path) else {
            let mut r = results.get().init_res().init_rejected();
            r.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
            r.set_message(format!("artifact not found: {path}"));
            return Promise::ok(());
        };
        if offset > bytes.len() {
            let mut r = results.get().init_res().init_rejected();
            r.set_reason(kaishd_capnp::RejectReason::InvalidProgram);
            r.set_message("offset past eof");
            return Promise::ok(());
        }
        let end = offset.saturating_add(max_bytes).min(bytes.len());
        let mut ok = results.get().init_res().init_ok();
        ok.set_data(&bytes[offset..end]);
        ok.set_total_bytes(bytes.len() as u64);
        ok.set_eof(end >= bytes.len());
        ok.set_path(&path);
        Promise::ok(())
    }
}

fn hello_v2(
    provider: &str,
    workspace_root: &str,
    generation: &str,
    boot_id: [u8; 16],
    conn_seq: u64,
) -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        provider: provider.into(),
        workspace: "checkout".into(),
        workspace_root: workspace_root.into(),
        generation: generation.into(),
        boot_id,
        conn_seq,
        profile: Profile::ReadOnly,
        max_concurrent_ops: 4,
        confinement_backend: "none".into(),
        label: None,
    }
}

fn ok_outcome(stdout: &str, cwd: &str) -> RunOutcome {
    RunOutcome {
        exit_code: 0,
        termination: Termination::Normal,
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
        data_json: None,
        content_type: None,
        cwd: cwd.into(),
        truncated: false,
        duration_us: 10,
        source_head: None,
    }
}

async fn refused(config: SshConfig, subsystem: &str) {
    let mut ssh = SshClient::new(config);
    let mut channel = ssh
        .connect_subsystem(subsystem)
        .await
        .expect("authenticate and request subsystem");
    let message = timeout(WAIT, channel.wait())
        .await
        .expect("subsystem decision");
    assert!(
        matches!(message, Some(ChannelMsg::Failure)),
        "{subsystem}: {message:?}"
    );
}

#[test]
fn provider_and_person_cannot_exchange_subsystems() {
    run_local(|| async {
        let f = Fixture::start().await;
        refused(f.root.clone(), SSH_KAISHD_SUBSYSTEM).await;
        for subsystem in [
            SSH_UI_SUBSYSTEM,
            kaijutsu_types::SSH_CONSOLE_SUBSYSTEM,
            kaijutsu_types::SSH_CONTROL_SUBSYSTEM,
            kaijutsu_types::SSH_AUDIO_SUBSYSTEM,
            SSH_SFTP_SUBSYSTEM,
            SSH_SHARE_SUBSYSTEM,
            SSH_XR_SUBSYSTEM,
        ] {
            refused(f.provider.clone(), subsystem).await;
        }
    });
}

#[test]
fn agent_enrollment_does_not_authorize_a_headset() {
    run_local(|| async {
        let f = Fixture::start().await;
        let auth = AuthDb::open(&f.auth_path).unwrap();
        let owner = auth.authenticate(&f.fingerprint).unwrap().unwrap();
        let agent = f.server.kernel_db.lock().get_character_by_name(PERFORMER)
            .unwrap().unwrap().principal_id;
        // Use separate keys for both enrollment states. An SSH refusal can
        // arrive before authentication's background last-used write finishes.
        let mut cases = Vec::new();
        for role in [KeyRole::Unknown, KeyRole::Agent] {
            for enrolled in [false, true] {
                let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
                let fp = auth.add_key_with_role(agent, key.public_key(), Some("headset"), role).unwrap();
                if enrolled {
                    auth.enroll_agent_key(&fp, owner).unwrap();
                }
                assert_eq!(auth.enrolled_owner(&fp, agent).unwrap(), enrolled.then_some(owner));
                cases.push(SshConfig {
                    key_source: KeySource::InMemory(Arc::new(key)), username: "headset".into(),
                    ..f.root.clone()
                });
            }
        }
        drop(auth);
        for config in cases {
            refused(config, SSH_XR_SUBSYSTEM).await;
        }
    });
}

#[test]
fn hello_cannot_claim_another_keys_fingerprint_or_register_twice() {
    run_local(|| async {
        let f = Fixture::start().await;
        let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let claimed = other.public_key().fingerprint(HashAlg::Sha256).to_string();
        let bad = hello_v2(&claimed, "/work/checkout", "g1", [1u8; 16], 1);
        let p: kaishd_provider::Client =
            capnp_rpc::new_client(MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("", ""))));
        assert!(MockConnection::connect_and_register(&f.provider, &bad, p).await.is_err());
        for id in [&claimed, &f.fingerprint] {
            assert!(f.server.kernel.execution().resolve(id, "checkout").is_err());
        }

        // Valid registration succeeds, and a second `register` on the same channel is refused.
        let good = hello_v2(&f.fingerprint, "/work/checkout", "g1", [2u8; 16], 1);
        let p1: kaishd_provider::Client =
            capnp_rpc::new_client(MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("", ""))));
        let conn = MockConnection::connect_and_register(&f.provider, &good, p1)
            .await
            .unwrap();
        let mut second = conn.host.register_request();
        write_hello(second.get().init_hello(), &good);
        let p2: kaishd_provider::Client =
            capnp_rpc::new_client(MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("", ""))));
        second.get().set_provider(p2);
        assert!(timeout(WAIT, second.send().promise).await.unwrap().is_err());
        conn.disconnect().await;
    });
}

#[test]
fn revocation_withdraws_the_connected_provider_before_dispatch() {
    run_local(|| async {
        let f = Fixture::start().await;
        let h = hello_v2(&f.fingerprint, "/work/checkout", "g1", [3u8; 16], 1);
        let p: kaishd_provider::Client =
            capnp_rpc::new_client(MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("ok", ""))));
        let conn = MockConnection::connect_and_register(&f.provider, &h, p)
            .await
            .unwrap();
        let registry = f.server.kernel.execution();
        let binding = registry.resolve(&f.fingerprint, "checkout").unwrap();
        assert!(AuthDb::open(&f.auth_path).unwrap().remove_key(&f.fingerprint).unwrap());
        let req = RunKaishRequest {
            op_id: "op-revoked".into(),
            workspace: "checkout".into(),
            generation: "g1".into(),
            cwd: String::new(),
            program: "pwd".into(),
            stdin: None,
            env: Vec::new(),
            timeout_ms: 5_000,
            output_limit_bytes: 65_536,
            read_only: true,
            background: false,
        };
        registry
            .run_kaish(&binding, req)
            .await
            .expect_err("revoked provider must lose its session");
        f.wait_online(false).await;
        conn.disconnect().await;
    });
}

async fn call_shell_tool(
    server: &SharedKernel,
    context: ContextId,
    instance: &str,
    tool: &str,
    command: &str,
    stdin: Option<&str>,
    background: bool,
) -> McpResult<KernelToolResult> {
    let (performer, reviewer) = {
        let db = server.kernel_db.lock();
        let performer = db.get_context(context).unwrap().unwrap().performer.unwrap();
        (
            performer,
            db.context_holder(db.supervisor_of(context).unwrap().unwrap())
                .unwrap(),
        )
    };
    let caller = CallContext::new(performer, context, SessionId::new(), server.kernel.id())
        .with_actor(performer, reviewer);
    let mut arguments = json!({"command": command});
    if let Some(s) = stdin {
        arguments["stdin"] = json!(s);
    }
    if background {
        arguments["run_in_background"] = json!(true);
    }
    let params = KernelCallParams {
        instance: InstanceId::new(instance),
        tool: tool.into(),
        arguments,
    };
    server
        .kernel
        .broker()
        .call_tool(params, &caller, CancellationToken::new())
        .await
}

async fn shell_env(
    server: &SharedKernel,
    context: ContextId,
    command: &str,
    stdin: Option<&str>,
    background: bool,
) -> serde_json::Value {
    let result = call_shell_tool(
        server,
        context,
        ShellServer::INSTANCE,
        ShellServer::TOOL,
        command,
        stdin,
        background,
    )
    .await
    .unwrap();
    let [ToolContent::Json(envelope)] = result.content.as_slice() else {
        panic!("{result:?}")
    };
    envelope.clone()
}

async fn shell_ro_env(server: &SharedKernel, context: ContextId, command: &str) -> serde_json::Value {
    let result = call_shell_tool(
        server,
        context,
        ShellServer::INSTANCE_READONLY,
        ShellServer::TOOL_READONLY,
        command,
        None,
        false,
    )
    .await
    .unwrap();
    let [ToolContent::Json(envelope)] = result.content.as_slice() else {
        panic!("{result:?}")
    };
    envelope.clone()
}

#[test]
fn bound_shell_routes_readonly_kaish_ast_and_never_falls_back() {
    run_local(|| async {
        let f = Fixture::start().await;
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join(".kaishd-sentinel"), "kernel-only").unwrap();
        std::fs::write(remote.path().join(".kaishd-sentinel"), "provider-only").unwrap();
        let remote_path = remote.path().display().to_string();
        let remote_path_for_handler = remote_path.clone();

        let mock = MockProvider::new(move |req| {
            assert_eq!(req.workspace, "checkout");
            assert_eq!(req.generation, "g1");
            match req.program.as_str() {
                "pwd" => {
                    let out = if req.cwd.is_empty() {
                        format!("{remote_path_for_handler}\n")
                    } else {
                        format!("{remote_path_for_handler}/{}\n", req.cwd)
                    };
                    RunKaishReply::Completed(ok_outcome(&out, &req.cwd))
                }
                CAT => RunKaishReply::Completed(ok_outcome("provider-only\n", &req.cwd)),
                "cd src && pwd" => RunKaishReply::Completed(ok_outcome(
                    &format!("{remote_path_for_handler}/src\n"),
                    "src",
                )),
                "jq -r '.k'" => {
                    let s = String::from_utf8(req.stdin.unwrap_or_default()).unwrap();
                    RunKaishReply::Completed(ok_outcome(&format!("echo:{s}"), &req.cwd))
                }
                other => RunKaishReply::Rejected(Reject {
                    reason: RejectReason::PolicyDenied,
                    message: format!("unexpected mock program: {other}"),
                }),
            }
        });
        let seen = Rc::clone(&mock.seen_programs);
        let provider_client: kaishd_provider::Client = capnp_rpc::new_client(mock);
        let h = hello_v2(&f.fingerprint, &remote_path, "g1", [10u8; 16], 1);
        let conn = MockConnection::connect_and_register(&f.provider, &h, provider_client)
            .await
            .unwrap();
        f.wait_online(true).await;

        let client = kaijutsu_client::connect_ssh(f.root.clone()).await.unwrap();
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap())
            .unwrap()
            .context_id;
        let control = kj
            .execute_kj_quiet(
                root,
                &context_create_argv("control", PERFORMER, Some(local.path().to_str().unwrap())),
            )
            .await
            .unwrap();
        let control = context_id_from_create_result(&control).unwrap();

        let create_char = ["character", "create", "probe", "--rc", "banto"].map(String::from);
        let r = kj.execute_kj_quiet(root, &create_char).await.unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.stderr);

        let make_bound = |label: &str| {
            let mut args = context_create_argv(label, "probe", None);
            args.extend(
                ["--execution", f.fingerprint.as_str(), "--workspace", "checkout"]
                    .map(String::from),
            );
            args
        };
        let placed1 =
            context_id_from_create_result(&kj.execute_kj_quiet(root, &make_bound("placed1")).await.unwrap())
                .unwrap();
        let placed2 =
            context_id_from_create_result(&kj.execute_kj_quiet(root, &make_bound("placed2")).await.unwrap())
                .unwrap();

        // Kaibo-style: `probe` has NO `Capability::Exec`, yet read-only inspection works!
        let binding = f.server.kernel.broker().binding(&placed1).await.unwrap();
        assert!(!binding.has_authority("exec"));

        let env = shell_env(&f.server, placed1, "pwd", None, false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert_eq!(env["stdout"].as_str().unwrap().trim(), remote_path);

        let env = shell_env(&f.server, placed1, CAT, None, false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert_eq!(env["stdout"].as_str().unwrap().trim(), "provider-only");

        // Stdin passes through cleanly.
        let env = shell_env(&f.server, placed1, "jq -r '.k'", Some("payload"), false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert_eq!(env["stdout"], "echo:payload");

        // `cd src && pwd` persists rel_cwd on placed1, NOT on placed2.
        let env = shell_env(&f.server, placed1, "cd src && pwd", None, false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert_eq!(env["cwd"], format!("{remote_path}/src"));
        let env2 = shell_env(&f.server, placed2, "pwd", None, false).await;
        assert_eq!(env2["stdout"].as_str().unwrap().trim(), remote_path);

        // `shell_readonly` discards cwd updates.
        let ro = shell_ro_env(&f.server, placed2, "cd src && pwd").await;
        assert_eq!(ro["status"], "done", "{ro}");
        assert!(ro["cwd"].is_null(), "shell_readonly must not persist cwd: {ro}");
        let after_ro = shell_env(&f.server, placed2, "pwd", None, false).await;
        assert_eq!(after_ro["stdout"].as_str().unwrap().trim(), remote_path);

        // AST routing rejects mixed programs and unsafe kernel-host `kj` writes before dispatch.
        for bad in [
            "pwd; kj context list",
            "kj context info $(cat .kaishd-sentinel)",
            "kj context info . > /tmp/pwn",
            "kj block cat 'abc#1' --out /tmp/pwn",
        ] {
            let env = shell_env(&f.server, placed1, bad, None, false).await;
            assert_eq!(env["status"], "rejected", "expected rejected for `{bad}`: {env}");
        }

        // Disconnect provider: no local fallback, while `kj context info .` still works locally!
        conn.disconnect().await;
        f.wait_online(false).await;
        let offline = shell_env(&f.server, placed1, "pwd", None, false).await;
        assert_eq!(offline["status"], "rejected", "{offline}");
        let info = shell_env(&f.server, placed1, "kj context info .", None, false).await;
        assert_eq!(info["status"], "done", "{info}");
        let info_out = info["stdout"].as_str().unwrap();
        assert!(
            info_out.contains(&format!("Execution: {} workspace: checkout (unavailable)", f.fingerprint)),
            "{info_out}"
        );
        // Unbound control context still reads local file untouched (`wc` is a kaish builtin with an allow key).
        let ctrl_env = shell_env(&f.server, control, "wc -c .kaishd-sentinel", None, false).await;
        assert_eq!(ctrl_env["status"], "done", "{ctrl_env}");
        assert!(ctrl_env["stdout"].as_str().unwrap().contains("11"), "{ctrl_env}");

        // Reconnect with generation g2: g1 context must NOT follow g2.
        let p_g2: kaishd_provider::Client = capnp_rpc::new_client(MockProvider::new(|_| {
            panic!("g1 context must not reach g2 provider")
        }));
        let h_g2 = hello_v2(&f.fingerprint, &remote_path, "g2", [11u8; 16], 1);
        let conn_g2 = MockConnection::connect_and_register(&f.provider, &h_g2, p_g2)
            .await
            .unwrap();
        let stale = shell_env(&f.server, placed1, "pwd", None, false).await;
        assert_eq!(stale["status"], "rejected", "{stale}");
        conn_g2.disconnect().await;
        assert!(!seen.borrow().is_empty());
    });
}

#[test]
fn bounce_crash_split_brain_and_busy_over_capnp() {
    run_local(|| async {
        let f = Fixture::start().await;
        let boot1 = [21u8; 16];
        let boot2 = [22u8; 16];

        // 1. Connect boot1 (conn_seq=1) and set up a hanging op to simulate network bounce.
        let mock1 = MockProvider::new(|req| {
            if req.program == "busy" {
                RunKaishReply::Rejected(Reject {
                    reason: RejectReason::Busy,
                    message: "max_concurrent_ops reached".into(),
                })
            } else {
                RunKaishReply::Completed(ok_outcome("direct\n", ""))
            }
        });
        let (started_tx, started_rx) = oneshot::channel();
        mock1
            .hang_run_ids
            .borrow_mut()
            .insert("slow-bounce".into(), started_tx);
        let hang_ping1 = Rc::clone(&mock1.hang_ping);

        let h1 = hello_v2(&f.fingerprint, "/work/checkout", "g1", boot1, 1);
        let conn1 =
            MockConnection::connect_and_register(&f.provider, &h1, capnp_rpc::new_client(mock1))
                .await
                .unwrap();
        f.wait_online(true).await;

        let binding = f.server.kernel.execution().resolve(&f.fingerprint, "checkout").unwrap();

        // Busy saturation maps cleanly to Rejected(Busy).
        let busy_req = RunKaishRequest {
            op_id: "op-busy".into(),
            workspace: "checkout".into(),
            generation: "g1".into(),
            cwd: String::new(),
            program: "busy".into(),
            stdin: None,
            env: Vec::new(),
            timeout_ms: 5_000,
            output_limit_bytes: 65_536,
            read_only: true,
            background: false,
        };
        let busy_reply = f
            .server
            .kernel
            .execution()
            .run_kaish(&binding, busy_req)
            .await
            .unwrap();
        assert!(matches!(
            busy_reply,
            RunKaishReply::Rejected(Reject {
                reason: RejectReason::Busy,
                ..
            })
        ));

        // 2. Split-brain check: while boot1 answers ping, boot2 MUST be refused!
        let h_split = hello_v2(&f.fingerprint, "/work/checkout", "g1", boot2, 1);
        let p_split: kaishd_provider::Client =
            capnp_rpc::new_client(MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("", ""))));
        assert!(
            MockConnection::connect_and_register(&f.provider, &h_split, p_split)
                .await
                .is_err(),
            "split-brain newcomer must be refused while old boot_id answers ping"
        );

        // 3. Network bounce: start `slow-bounce` on conn1, then reconnect with same boot1 + conn_seq=2!
        let kernel_for_op = Arc::clone(&f.server.kernel);
        let binding_for_op = binding.clone();
        let op_task = tokio::task::spawn_local(async move {
            kernel_for_op
                .execution()
                .run_kaish(
                    &binding_for_op,
                    RunKaishRequest {
                        op_id: "op-bounce-1".into(),
                        workspace: "checkout".into(),
                        generation: "g1".into(),
                        cwd: String::new(),
                        program: "slow-bounce".into(),
                        stdin: None,
                        env: Vec::new(),
                        timeout_ms: 5_000,
                        output_limit_bytes: 65_536,
                        read_only: true,
                        background: false,
                    },
                )
                .await
        });
        timeout(WAIT, started_rx).await.unwrap().unwrap();

        let mock2 = MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("from-conn2\n", "")));
        mock2.await_map.borrow_mut().insert(
            "op-bounce-1".into(),
            OpStatusState::Completed(ok_outcome("recovered-after-bounce\n", "")),
        );
        let hang_ping2 = Rc::clone(&mock2.hang_ping);
        let (crash_started_tx, crash_started_rx) = oneshot::channel();
        mock2
            .hang_run_ids
            .borrow_mut()
            .insert("slow-crash".into(), crash_started_tx);

        let h2 = hello_v2(&f.fingerprint, "/work/checkout", "g1", boot1, 2);
        let conn2 =
            MockConnection::connect_and_register(&f.provider, &h2, capnp_rpc::new_client(mock2))
                .await
                .unwrap();
        // Old socket teardown MUST NOT evict conn2.
        conn1.disconnect().await;
        assert!(f.server.kernel.execution().available(&binding));

        let recovered = timeout(WAIT, op_task).await.unwrap().unwrap().unwrap();
        let RunKaishReply::Completed(o) = recovered else {
            panic!("expected recovered Completed outcome, got {recovered:?}");
        };
        assert_eq!(String::from_utf8_lossy(&o.stdout), "recovered-after-bounce\n");

        // 4. Crash-restart: start `slow-crash` on boot1/conn2, hang ping on conn2, connect boot2!
        let _ = hang_ping1;
        let kernel_for_crash = Arc::clone(&f.server.kernel);
        let binding_for_crash = binding.clone();
        let crash_task = tokio::task::spawn_local(async move {
            kernel_for_crash
                .execution()
                .run_kaish(
                    &binding_for_crash,
                    RunKaishRequest {
                        op_id: "op-crash-1".into(),
                        workspace: "checkout".into(),
                        generation: "g1".into(),
                        cwd: String::new(),
                        program: "slow-crash".into(),
                        stdin: None,
                        env: Vec::new(),
                        timeout_ms: 5_000,
                        output_limit_bytes: 65_536,
                        read_only: true,
                        background: false,
                    },
                )
                .await
        });
        timeout(WAIT, crash_started_rx).await.unwrap().unwrap();
        *hang_ping2.borrow_mut() = true;

        let h_boot2 = hello_v2(&f.fingerprint, "/work/checkout", "g1", boot2, 1);
        let p_boot2: kaishd_provider::Client = capnp_rpc::new_client(MockProvider::new(|_| {
            RunKaishReply::Completed(ok_outcome("from-boot2\n", ""))
        }));
        let conn3 = MockConnection::connect_and_register(&f.provider, &h_boot2, p_boot2)
            .await
            .expect("dead boot1 must be displaced by boot2");
        conn2.disconnect().await;

        let crash_err = timeout(WAIT, crash_task)
            .await
            .unwrap()
            .unwrap()
            .expect_err("crashed op must return StreamClosed");
        assert!(
            matches!(crash_err, kaijutsu_kernel::execution::RunError::StreamClosed(_)),
            "{crash_err:?}"
        );
        conn3.disconnect().await;
    });
}

#[test]
fn background_remote_op_resolves_label_survives_bounce_and_settles_receipt() {
    run_local(|| async {
        let f = Fixture::start().await;
        let boot1 = [31u8; 16];

        let mock1 = MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("direct\n", "")));
        let (started_tx, started_rx) = oneshot::channel();
        mock1
            .hang_run_ids
            .borrow_mut()
            .insert("bg-bounce-test".into(), started_tx);

        let mut h1 = hello_v2(&f.fingerprint, "/work/checkout", "g1", boot1, 1);
        h1.label = Some("build/linux".into());
        let conn1 =
            MockConnection::connect_and_register(&f.provider, &h1, capnp_rpc::new_client(mock1))
                .await
                .unwrap();
        f.wait_online(true).await;

        let client = kaijutsu_client::connect_ssh(f.root.clone()).await.unwrap();
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap())
            .unwrap()
            .context_id;
        let create_char = ["character", "create", "probe", "--rc", "banto"].map(String::from);
        assert_eq!(
            kj.execute_kj_quiet(root, &create_char).await.unwrap().exit_code,
            0
        );

        // Select by friendly label `build/linux` — durable binding stores the stable fingerprint!
        let mut args = context_create_argv("bg-ctx", "probe", None);
        args.extend(["--execution", "build/linux", "--workspace", "checkout"].map(String::from));
        let ctx_id =
            context_id_from_create_result(&kj.execute_kj_quiet(root, &args).await.unwrap())
                .unwrap();
        let stored = f.server.kernel_db.lock().execution_binding(ctx_id).unwrap().unwrap();
        assert_eq!(stored.fingerprint, f.fingerprint);

        // Start a durable background remote op!
        let running = shell_env(&f.server, ctx_id, "bg-bounce-test", None, true).await;
        assert_eq!(running["status"], "running", "{running}");
        let op_id = running["operation_id"].as_str().unwrap().to_string();

        timeout(WAIT, started_rx).await.unwrap().unwrap();

        // Network bounce mid-op: reconnect with same boot_id, conn_seq=2 and recover via awaitOp!
        let mock2 = MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("direct\n", "")));
        mock2.await_map.borrow_mut().insert(
            op_id.clone(),
            OpStatusState::Completed(ok_outcome("bg-recovered-output\n", "")),
        );
        let mut h2 = hello_v2(&f.fingerprint, "/work/checkout", "g1", boot1, 2);
        h2.label = Some("build/linux".into());
        let conn2 =
            MockConnection::connect_and_register(&f.provider, &h2, capnp_rpc::new_client(mock2))
                .await
                .unwrap();
        conn1.disconnect().await;

        // Wait for durable receipt settlement in ShellOperationRegistry!
        timeout(WAIT, async {
            loop {
                if let Some(state) = f
                    .server
                    .kernel
                    .shell_operations()
                    .get(&op_id, ctx_id)
                    .unwrap()
                    && state.completed_at.is_some()
                {
                    let env = state.envelope.expect("settled envelope");
                    assert_eq!(env.status, kaijutsu_types::shell_envelope::ShellStatus::Done);
                    assert_eq!(env.stdout, "bg-recovered-output\n");
                    break;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("background remote op did not settle after bounce");

        conn2.disconnect().await;
    });
}

#[test]
fn stage_remote_artifact_over_ssh_stores_multichunk_bytes_in_kernel_cas() {
    use kaijutsu_cas::ContentStore;
    use kaijutsu_types::kaishd::MAX_ARTIFACT_CHUNK_BYTES;

    run_local(|| async {
        let f = Fixture::start().await;
        // Larger than one 256 KiB chunk so the test exercises multi-chunk staging.
        let payload: Vec<u8> = (0u8..=255)
            .cycle()
            .take((MAX_ARTIFACT_CHUNK_BYTES as usize) + 12_345)
            .collect();
        let mock = MockProvider::new(|_| RunKaishReply::Completed(ok_outcome("", "")));
        mock.artifact_bytes
            .borrow_mut()
            .insert("out/render.bin".into(), payload.clone());
        let h = hello_v2(&f.fingerprint, "/work/checkout", "g1", [9u8; 16], 1);
        let conn = MockConnection::connect_and_register(&f.provider, &h, capnp_rpc::new_client(mock))
            .await
            .unwrap();
        let binding = kaijutsu_kernel::execution::Binding {
            provider: f.fingerprint.clone(),
            workspace: "checkout".into(),
            generation: "g1".into(),
            fingerprint: f.fingerprint.clone(),
        };

        let owner_reader = kaijutsu_kernel::kernel_db::ArtifactReader {
            requester: kaijutsu_types::PrincipalId::system(),
            performer: kaijutsu_types::PrincipalId::system(),
            context: None,
            owner_user_key: true,
        };
        let (art_id, hash, size, rel) = f
            .server
            .kernel
            .execution()
            .stage_remote_artifact(
                &binding,
                &owner_reader,
                f.server.kernel.kernel_db(),
                "",
                "out/render.bin",
                "application/octet-stream",
                f.server.kernel.cas().as_ref(),
            )
            .await
            .expect("stage multi-chunk artifact into kernel CAS");
        assert!(!art_id.is_empty());
        assert_eq!(rel, "out/render.bin");
        assert_eq!(size, payload.len() as u64);
        let stored = f
            .server
            .kernel
            .cas()
            .retrieve(&hash)
            .unwrap()
            .expect("staged artifact must exist in kernel CAS");
        assert_eq!(stored, payload);

        // Missing artifact fails loudly without storing empty data.
        let err = f
            .server
            .kernel
            .execution()
            .stage_remote_artifact(
                &binding,
                &owner_reader,
                f.server.kernel.kernel_db(),
                "",
                "out/missing.bin",
                "application/octet-stream",
                f.server.kernel.cas().as_ref(),
            )
            .await
            .expect_err("missing artifact must fail");
        assert!(err.contains("missing.bin"), "{err}");

        conn.disconnect().await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "set KAIJUTSU_KAISHD_BIN to an absolute path to a trusted kaijutsu-kaishd binary"]
fn real_daemon_loopback() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, ExitStatus, Stdio};

    struct Provider(Child);
    impl Provider {
        async fn reap(&mut self) -> std::io::Result<ExitStatus> {
            timeout(WAIT, async {
                loop {
                    if let Some(status) = self.0.try_wait()? {
                        return Ok(status);
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| std::io::Error::other("daemon was not reaped within deadline"))?
        }
    }
    impl Drop for Provider {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
            }
        }
    }

    let binary =
        PathBuf::from(std::env::var_os("KAIJUTSU_KAISHD_BIN").expect("set KAIJUTSU_KAISHD_BIN"));
    assert!(binary.is_absolute());
    let binary = binary.canonicalize().unwrap();

    run_local(move || async move {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let local = dir.join("kernel");
        let checkout = dir.join("checkout");
        let logs = dir.join("logs");
        fs::create_dir(&local).unwrap();
        fs::create_dir(&logs).unwrap();
        fs::create_dir_all(checkout.join("src")).unwrap();
        fs::write(local.join(".kaishd-sentinel"), "kernel-only").unwrap();
        fs::write(checkout.join(".kaishd-sentinel"), "provider-only\n").unwrap();
        fs::write(checkout.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

        // Real git repo so kaish-tools-git (`git info`, `git log`) works end-to-end.
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "initial"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&checkout)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let f = Fixture::start_with_keys(Some(&dir)).await;
        let HostKeyPolicy::PinnedFingerprint(pin) = &f.provider.host_key_policy else {
            panic!("missing pin")
        };

        let mut daemon = Provider(
            Command::new(binary)
                .env_clear()
                .env("KAIJUTSU_OTEL_FILE_DIR", &logs)
                .stdin(Stdio::null())
                .current_dir(&dir)
                .arg("--host")
                .arg(f.addr.ip().to_string())
                .arg("--port")
                .arg(f.addr.port().to_string())
                .arg("--server-fingerprint")
                .arg(pin)
                .arg("--key-file")
                .arg(dir.join("provider-key"))
                .args(["--workspace", "checkout", "--generation", "g1"])
                .arg("--root")
                .arg(&checkout)
                .spawn()
                .expect("start kaijutsu-kaishd"),
        );

        f.wait_online(true).await;

        let client = kaijutsu_client::connect_ssh(f.root.clone()).await.unwrap();
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap())
            .unwrap()
            .context_id;
        let create_char = ["character", "create", "probe", "--rc", "banto"].map(String::from);
        assert_eq!(kj.execute_kj_quiet(root, &create_char).await.unwrap().exit_code, 0);

        let mut args = context_create_argv("placed", "probe", None);
        args.extend(
            ["--execution", f.fingerprint.as_str(), "--workspace", "checkout"].map(String::from),
        );
        let placed =
            context_id_from_create_result(&kj.execute_kj_quiet(root, &args).await.unwrap())
                .unwrap();

        // Real kaish inspection + kaish-tools-git + cwd persistence over Cap'n Proto!
        let env = shell_env(&f.server, placed, CAT, None, false).await;
        assert_eq!(env["stdout"].as_str().unwrap().trim(), "provider-only");

        let env = shell_env(&f.server, placed, "grep -n 'answer' src/lib.rs", None, false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert!(env["stdout"].as_str().unwrap().contains("answer"));

        let env = shell_env(&f.server, placed, "git info", None, false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert!(env["stdout"].as_str().unwrap().contains("main"));

        let env = shell_env(&f.server, placed, "cd src && pwd", None, false).await;
        assert_eq!(env["status"], "done", "{env}");
        assert!(env["stdout"].as_str().unwrap().trim().ends_with("/src"));

        // Path escapes and writes fail closed on the real daemon.
        for bad in ["cd /", "cat /etc/passwd", "echo pwn > pwn.txt", "echo pwn > /v/blobs/pwn.txt"] {
            let env = shell_env(&f.server, placed, bad, None, false).await;
            assert_eq!(env["status"], "error", "expected error for `{bad}`: {env}");
        }
        assert!(!checkout.join("src/pwn.txt").exists());
        assert!(!checkout.join("pwn.txt").exists());

        // Revoke key -> daemon exits cleanly (status 0) and drains audit logs without secret leakage.
        assert!(AuthDb::open(&f.auth_path).unwrap().remove_key(&f.fingerprint).unwrap());
        let _ = shell_env(&f.server, placed, "pwd", None, false).await;
        f.wait_online(false).await;
        let exit = daemon.reap().await.expect("daemon did not exit after revocation");
        assert!(exit.success(), "daemon exited with {exit}");

        let records = fs::read_to_string(logs.join("logs.jsonl")).unwrap();
        assert_eq!(records.matches("kaishd.registration").count(), 1);
        assert!(records.matches("kaishd.request").count() >= 4);
        for secret in ["provider-only", "kernel-only", "PRIVATE KEY", f.fingerprint.as_str(), pin.as_str()] {
            assert!(!records.contains(secret), "audit record leaked {secret}");
        }

        let _ = f.server.kernel.shutdown_runtime_worker().await;
        f.listener.abort();
        let _ = f.listener.await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "set KAIJUTSU_KAISHD_BIN to an absolute path to a trusted kaijutsu-kaishd binary"]
fn real_daemon_exec_and_file_tools_loopback() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    struct Provider(Child);
    impl Drop for Provider {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let binary =
        PathBuf::from(std::env::var_os("KAIJUTSU_KAISHD_BIN").expect("set KAIJUTSU_KAISHD_BIN"));
    let binary = binary.canonicalize().unwrap();

    run_local(move || async move {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let checkout = dir.join("checkout");
        fs::create_dir_all(checkout.join("src")).unwrap();
        fs::write(
            checkout.join("src/app.rs"),
            "pub fn version() -> &'static str {\n    \"v1\"\n}\n",
        )
        .unwrap();

        let f = Fixture::start_with_keys(Some(&dir)).await;
        let HostKeyPolicy::PinnedFingerprint(pin) = &f.provider.host_key_policy else {
            panic!("missing pin")
        };

        let _daemon = Provider(
            Command::new(&binary)
                .env_clear()
                .stdin(Stdio::null())
                .current_dir(&dir)
                .arg("--host")
                .arg(f.addr.ip().to_string())
                .arg("--port")
                .arg(f.addr.port().to_string())
                .arg("--server-fingerprint")
                .arg(pin)
                .arg("--key-file")
                .arg(dir.join("provider-key"))
                .args([
                    "--workspace",
                    "checkout",
                    "--generation",
                    "g1",
                    "--label",
                    "build/linux",
                    "--profile",
                    "exec",
                    "--allow-unconfined-exec",
                ])
                .arg("--root")
                .arg(&checkout)
                .spawn()
                .expect("start exec kaijutsu-kaishd"),
        );

        f.wait_online(true).await;

        let client = kaijutsu_client::connect_ssh(f.root.clone()).await.unwrap();
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap())
            .unwrap()
            .context_id;
        // Create `probe` (no exec) and `builder` (has exec + builtin.file).
        for (name, rc) in [("probe", "banto"), ("builder", "banto")] {
            let cmd = ["character", "create", name, "--rc", rc].map(String::from);
            assert_eq!(kj.execute_kj_quiet(root, &cmd).await.unwrap().exit_code, 0);
        }

        // Bind both via friendly label `build/linux`.
        let mut probe_args = context_create_argv("no-exec", "probe", None);
        probe_args.extend(["--execution", "build/linux", "--workspace", "checkout"].map(String::from));
        let no_exec =
            context_id_from_create_result(&kj.execute_kj_quiet(root, &probe_args).await.unwrap())
                .unwrap();

        let mut builder_args = context_create_argv("builder-ctx", "builder", None);
        builder_args.extend(["--execution", "build/linux", "--workspace", "checkout"].map(String::from));
        let builder =
            context_id_from_create_result(&kj.execute_kj_quiet(root, &builder_args).await.unwrap())
                .unwrap();

        // `no-exec` MUST be refused CapabilityDenied on Profile::Exec writable shell!
        let err = call_shell_tool(
            &f.server,
            no_exec,
            ShellServer::INSTANCE,
            ShellServer::TOOL,
            "/usr/bin/id",
            None,
            false,
        )
        .await
        .expect_err("Profile::Exec must require Capability::Exec");
        assert!(matches!(err, kaijutsu_kernel::mcp::McpError::CapabilityDenied { .. }));

        // `builder` runs external command over `Profile::Exec` (using `wc` or `id` with gate allow?
        // Wait: `builder` uses `shell_readonly` or we can allow `id`? Even better: test typed file tools
        // + background shell op!).
        let call_file = |tool: &'static str, arguments: serde_json::Value| {
            let server = f.server.clone();
            async move {
                let (performer, reviewer) = {
                    let db = server.kernel_db.lock();
                    let performer = db.get_context(builder).unwrap().unwrap().performer.unwrap();
                    (
                        performer,
                        db.context_holder(db.supervisor_of(builder).unwrap().unwrap())
                            .unwrap(),
                    )
                };
                let caller =
                    CallContext::new(performer, builder, SessionId::new(), server.kernel.id())
                        .with_actor(performer, reviewer);
                let params = KernelCallParams {
                    instance: InstanceId::new("builtin.file"),
                    tool: tool.into(),
                    arguments,
                };
                server
                    .kernel
                    .broker()
                    .call_tool(params, &caller, CancellationToken::new())
                    .await
                    .unwrap()
            }
        };

        // 1. Typed remote `read` returns N:hash→ anchors.
        let r1 = call_file("read", json!({"path": "src/app.rs"})).await;
        assert!(!r1.is_error, "{r1:?}");
        let ToolContent::Text(text1) = &r1.content[0] else {
            panic!("{r1:?}");
        };
        let line2_anchor = text1
            .lines()
            .nth(1)
            .unwrap()
            .split('→')
            .next()
            .unwrap()
            .to_string();

        // 2. Concurrent disk edit invalidates the anchor -> `edit` refuses stale anchor!
        fs::write(
            checkout.join("src/app.rs"),
            "pub fn version() -> &'static str {\n    \"v2-concurrent\"\n}\n",
        )
        .unwrap();
        let stale = call_file(
            "edit",
            json!({"path": "src/app.rs", "anchor": line2_anchor, "new_string": "    \"v3\""}),
        )
        .await;
        assert!(stale.is_error, "stale anchor must fail loud: {stale:?}");

        // 3. Re-read fresh anchor and edit succeeds!
        let r2 = call_file("read", json!({"path": "src/app.rs"})).await;
        let ToolContent::Text(text2) = &r2.content[0] else {
            panic!("{r2:?}");
        };
        let fresh_anchor = text2
            .lines()
            .nth(1)
            .unwrap()
            .split('→')
            .next()
            .unwrap()
            .to_string();
        let ok_edit = call_file(
            "edit",
            json!({"path": "src/app.rs", "anchor": fresh_anchor, "new_string": "    \"v3-final\""}),
        )
        .await;
        assert!(!ok_edit.is_error, "{ok_edit:?}");
        assert!(
            fs::read_to_string(checkout.join("src/app.rs"))
                .unwrap()
                .contains("v3-final")
        );

        // 4. Typed remote `write` creates a confined file on the remote checkout.
        let ok_write = call_file(
            "write",
            json!({"path": "src/generated.rs", "content": "pub const OK: bool = true;\n"}),
        )
        .await;
        assert!(!ok_write.is_error, "{ok_write:?}");
        assert_eq!(
            fs::read_to_string(checkout.join("src/generated.rs")).unwrap(),
            "pub const OK: bool = true;\n"
        );

        // 5. Durable background shell op (`wc -l src/app.rs`, allowed by the key above) settles receipt!
        let bg = shell_env(&f.server, builder, "wc -l src/app.rs", None, true).await;
        assert_eq!(bg["status"], "running", "{bg}");
        let op_id = bg["operation_id"].as_str().unwrap().to_string();
        timeout(WAIT, async {
            loop {
                if let Some(st) = f.server.kernel.shell_operations().get(&op_id, builder).unwrap()
                    && st.completed_at.is_some()
                {
                    let env = st.envelope.unwrap();
                    assert_eq!(env.status, kaijutsu_types::shell_envelope::ShellStatus::Done);
                    assert!(env.stdout.contains('3'), "expected 3 lines: {}", env.stdout);
                    break;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("real daemon background op did not settle");

        let _ = f.server.kernel.shutdown_runtime_worker().await;
        f.listener.abort();
        let _ = f.listener.await;
    });
}

// ── Test wire helpers ────────────────────────────────────────────────────────

fn write_hello(mut builder: kaishd_capnp::hello::Builder<'_>, h: &Hello) {
    builder.set_protocol_version(h.protocol_version);
    builder.set_provider(&h.provider);
    builder.set_workspace(&h.workspace);
    builder.set_workspace_root(&h.workspace_root);
    builder.set_generation(&h.generation);
    builder.set_boot_id(&h.boot_id);
    builder.set_conn_seq(h.conn_seq);
    builder.set_profile(match h.profile {
        Profile::ReadOnly => kaishd_capnp::Profile::ReadOnly,
        Profile::Exec => kaishd_capnp::Profile::Exec,
    });
    builder.set_max_concurrent_ops(h.max_concurrent_ops);
    builder.set_confinement_backend(&h.confinement_backend);
    builder.set_label(h.label.as_deref().unwrap_or(""));
}

fn read_run_req(reader: kaishd_capnp::run_kaish_request::Reader<'_>) -> RunKaishRequest {
    let stdin = match reader.get_stdin().which().unwrap() {
        kaishd_capnp::run_kaish_request::stdin::None(()) => None,
        kaishd_capnp::run_kaish_request::stdin::Bytes(b) => Some(b.unwrap().to_vec()),
    };
    RunKaishRequest {
        op_id: reader.get_op_id().unwrap().to_str().unwrap().to_string(),
        workspace: reader.get_workspace().unwrap().to_str().unwrap().to_string(),
        generation: reader.get_generation().unwrap().to_str().unwrap().to_string(),
        cwd: reader.get_cwd().unwrap().to_str().unwrap().to_string(),
        program: reader.get_program().unwrap().to_str().unwrap().to_string(),
        stdin,
        env: Vec::new(),
        timeout_ms: reader.get_timeout_ms(),
        output_limit_bytes: reader.get_output_limit_bytes(),
        read_only: reader.get_read_only(),
        background: reader.get_background(),
    }
}

fn write_reject(mut builder: kaishd_capnp::reject::Builder<'_>, rej: &Reject) {
    builder.set_reason(match rej.reason {
        RejectReason::Busy => kaishd_capnp::RejectReason::Busy,
        RejectReason::PolicyDenied => kaishd_capnp::RejectReason::PolicyDenied,
        RejectReason::WorkspaceMismatch => kaishd_capnp::RejectReason::WorkspaceMismatch,
        RejectReason::InvalidCwd => kaishd_capnp::RejectReason::InvalidCwd,
        RejectReason::InvalidProgram => kaishd_capnp::RejectReason::InvalidProgram,
        RejectReason::StaleAnchor => kaishd_capnp::RejectReason::StaleAnchor,
    });
    builder.set_message(&rej.message);
}

fn write_outcome(mut builder: kaishd_capnp::run_outcome::Builder<'_>, o: &RunOutcome) {
    builder.set_exit_code(o.exit_code);
    builder.set_termination(match o.termination {
        Termination::Normal => kaishd_capnp::Termination::Normal,
        Termination::TimedOut => kaishd_capnp::Termination::TimedOut,
        Termination::Canceled => kaishd_capnp::Termination::Canceled,
    });
    builder.set_stdout(&o.stdout);
    builder.set_stderr(&o.stderr);
    builder.set_data_json(o.data_json.as_deref().unwrap_or(""));
    builder.set_content_type(o.content_type.as_deref().unwrap_or(""));
    builder.set_cwd(&o.cwd);
    builder.set_truncated(o.truncated);
    builder.set_duration_us(o.duration_us);
    builder.set_source_head(o.source_head.as_deref().unwrap_or(""));
}

fn write_run_reply(builder: kaishd_capnp::run_kaish_reply::Builder<'_>, reply: &RunKaishReply) {
    match reply {
        RunKaishReply::Completed(o) => write_outcome(builder.init_completed(), o),
        RunKaishReply::Rejected(r) => write_reject(builder.init_rejected(), r),
    }
}

fn write_op_status(mut builder: kaishd_capnp::op_status::Builder<'_>, st: &OpStatus) {
    builder.set_op_id(&st.op_id);
    let mut state = builder.get_state();
    match &st.state {
        OpStatusState::Running => state.set_running(()),
        OpStatusState::Completed(o) => write_outcome(state.init_completed(), o),
        OpStatusState::Rejected(r) => write_reject(state.init_rejected(), r),
        OpStatusState::Unknown => state.set_unknown(()),
    }
}
