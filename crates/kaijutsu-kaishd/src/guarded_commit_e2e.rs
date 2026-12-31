//! Loopback SSH with the real provider transport and guarded writer. This does
//! not exercise daemon startup or OS confinement, and cannot run host commands.

use std::fs;

use kaijutsu_client::{KernelHandle, context_id_from_create_result};
use kaijutsu_kernel::authority_seed::{authority_template, write_authority_file_if_absent};
use kaijutsu_kernel::mcp::{CallContext, InstanceId, KernelCallParams, servers::ShellServer};
use kaijutsu_server::{AuthDb, KeyRole, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::kaishd::RejectReason;
use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
use kaijutsu_types::{ContextId, PrincipalId, RefusalKind, SessionId, Status, ToolKind};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::guarded_commit::fixtures::RepoFixture;

const WORKSPACE: &str = "checkout";
const GENERATION: &str = "g1";
const PROJECT: &str = "notes";
const LEAD: &str = "review-lead";
const WRITER: &str = "note-writer";
const CHANGED_EMAIL: &str = "updated-writer@example.com";
const COMMIT: &str = "git commit -m 'Record reviewed notes' -m 'Keep the staged notes for reference.'";
const COMMIT_MESSAGE: &str = "Record reviewed notes\n\nKeep the staged notes for reference.\n";
const WAIT: Duration = Duration::from_secs(10);

async fn kj(kj: &KernelHandle, context: ContextId, words: &[&str]) -> kaijutsu_client::rpc::KjExecutionResult {
    let argv: Vec<_> = words.iter().map(|word| word.to_string()).collect();
    let result = kj.execute_kj_quiet(context, &argv).await.unwrap();
    assert_eq!(result.exit_code, 0, "{words:?}: {} {}", result.stdout, result.stderr);
    result
}

async fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    timeout(WAIT, async {
        loop {
            if let Some(value) = ready() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn open_commit_ask(server: &SharedKernel, worker: ContextId, actor: PrincipalId, reviewer: PrincipalId, source: &str) -> String {
    let caller = CallContext::new(actor, worker, SessionId::new(), server.kernel.id())
        .with_actor(actor, Some(reviewer));
    let call = KernelCallParams {
        instance: InstanceId::new(ShellServer::INSTANCE), tool: ShellServer::TOOL.into(),
        arguments: serde_json::json!({ "command": source }),
    };
    let err = server.kernel.broker().call_tool(call, &caller, CancellationToken::new()).await
        .expect_err("bound commit must wait for the reviewer");
    assert!(err.is_refusal(RefusalKind::Pending), "{err}");
    let ask = {
        let asks = server.kernel_db.lock().list_pending_asks().unwrap();
        let [ask] = asks.as_slice() else { panic!("expected one pending commit ask") };
        assert_eq!(ask.exec_source.as_deref(), Some(source));
        assert_eq!(ask.reviewer_id.as_deref(), Some(reviewer.as_bytes().as_slice()));
        ask.request_id.clone()
    };
    // The direct broker call returns to its model caller, which would normally
    // publish the waiting pair. Link it here so pickup must settle that receipt.
    let documents = &server.documents;
    let input = documents.insert_tool_call_as(worker, None, documents.last_block_id(worker).as_ref(),
        "shell", serde_json::json!({ "code": source }), Some(ToolKind::Shell), Some(actor), None, None).unwrap();
    let output = documents.insert_tool_result_as(worker, &input, Some(&input), "", Status::Done,
        None, Some(ToolKind::Shell), Some(PrincipalId::system()), None).unwrap();
    documents.set_status(worker, &input, Status::Waiting).unwrap();
    documents.set_status(worker, &output, Status::Waiting).unwrap();
    server.kernel_db.lock().link_ask_blocks(&ask, &input, &output, kaijutsu_kernel::PairOwner::Session).unwrap();
    ask
}

async fn approve(server: &SharedKernel, lead: &KernelHandle, lead_context: ContextId, worker: ContextId, ask: &str) -> ShellEnvelope {
    let operations = server.kernel.shell_operations();
    let original = operations.get_by_ask(ask, worker).unwrap().expect("original commit receipt");
    assert!(original.completed_at.is_none());
    kj(lead, lead_context, &["ledger", "allow", ask]).await;
    let settled = wait_for("the original approved commit receipt", || {
        operations.get_by_ask(ask, worker).unwrap().filter(|state| state.completed_at.is_some())
    }).await;
    assert_eq!(settled.receipt.operation_id, original.receipt.operation_id);
    assert_eq!(settled.receipt.command_block_id, original.receipt.command_block_id);
    assert_eq!(settled.receipt.output_block_id, original.receipt.output_block_id);
    assert!(server.kernel_db.lock().list_pending_asks().unwrap().is_empty());
    settled.envelope.expect("terminal shell envelope")
}

async fn guarded_commit_session() {
    let repo = RepoFixture::new();
    let staged = repo.seed_guarded_case();
    let keys = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = SshServerConfig::ephemeral(addr.port()).with_host_key_path(keys.path().join("host-key"));
    let pin = config.key_source.load_or_generate().unwrap().public_key().fingerprint(HashAlg::Sha256).to_string();
    let root_key = config.root_key();
    let auth_path = config.auth_db_path.clone().unwrap();
    let provider_key = Arc::new(kaijutsu_server::ssh::load_or_generate_host_key(&keys.path().join("provider-key")).unwrap());
    let lead_key = Arc::new(kaijutsu_server::ssh::load_or_generate_host_key(&keys.path().join("review-key")).unwrap());
    let provider = {
        let auth = AuthDb::open(&auth_path).unwrap();
        let owner = auth.authenticate(&root_key.public_key().fingerprint(HashAlg::Sha256).to_string()).unwrap().unwrap();
        auth.add_key_with_role(owner, provider_key.public_key(), Some("fixture provider"), KeyRole::Kaishd).unwrap()
    };
    let kernel_config = config.config_mounts.host_dir(kaijutsu_types::paths::CONFIG_ROOT);
    fs::create_dir_all(&kernel_config).unwrap();
    fs::write(kernel_config.join("gate.toml"), format!(
        "[character.{LEAD}]\nallow = [\"kj context create\"]\n[character.{WRITER}]\nask = [\"git commit\"]\n"
    )).unwrap();
    let rc = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
    write_authority_file_if_absent(&rc, WRITER, authority_template("coder").unwrap()).unwrap();
    write_authority_file_if_absent(&rc, LEAD, r#"version = 1
[native]
grants = ["facade:shell", "builtin.tool_search", "builtin.file:read", "supervise"]
"#).unwrap();

    let (tx, rx) = oneshot::channel();
    let server_task = tokio::task::spawn_local(async move {
        SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
    });
    let server = rx.await.expect("ephemeral SSH server did not start");
    let connection = SshConfig {
        host: addr.ip().to_string(), port: addr.port(), username: SshServerConfig::EPHEMERAL_ROOT.into(),
        key_source: KeySource::InMemory(root_key), host_key_policy: HostKeyPolicy::PinnedFingerprint(pin.clone()),
    };
    let args = Args::try_parse_from([
        "kaijutsu-kaishd", "--host", &connection.host, "--port", &addr.port().to_string(),
        "--username", &connection.username, "--server-fingerprint", &pin,
        "--key-file", "/work/unused-provider-key", "--workspace", WORKSPACE,
        "--generation", GENERATION, "--root", repo.root.to_str().unwrap(), "--profile", "exec",
        "--max-concurrent-ops", "1",
    ]).unwrap();
    let hello = Hello {
        protocol_major: kaijutsu_types::PROTOCOL_MAJOR, provider: provider.clone(),
        workspace: WORKSPACE.into(), workspace_root: repo.root.to_str().unwrap().into(), generation: GENERATION.into(),
        boot_id: [1; 16], conn_seq: 1, profile: Profile::Exec, max_concurrent_ops: args.max_concurrent_ops,
        confinement_backend: "fixture".into(), label: None,
    };
    let ops = Arc::new(OpTable::new_guarded_e2e(repo.workspace.clone(), WORKSPACE.into(), GENERATION.into(), repo.account.clone()));
    let session = run_one_session(&args, provider_key, hello, ops.clone(), None);
    let scenario = async {
        wait_for("provider registration", || server.kernel.execution().resolve(&provider, WORKSPACE).ok()).await;
        let client = kaijutsu_client::connect_ssh(connection.clone()).await.unwrap();
        let (operator, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &operator.list_contexts().await.unwrap()).unwrap().context_id;
        kj(&operator, root, &["character", "create", LEAD, "--rc", "banto"]).await;
        kj(&operator, root, &["character", "create", WRITER, "--rc", "coder"]).await;
        let lead_context = context_id_from_create_result(&kj(&operator, root, &["context", "create", LEAD]).await).unwrap();
        let (reviewer, lineage) = {
            let db = server.kernel_db.lock();
            let reviewer = db.context_holder(lead_context).unwrap().unwrap();
            let lineage = db.live_lineage_root(lead_context).unwrap().unwrap();
            (reviewer, db.get_character(lineage).unwrap().unwrap().name)
        };
        AuthDb::open(&auth_path).unwrap().add_key_with_role(reviewer, lead_key.public_key(),
            Some("fixture reviewer"), KeyRole::Agent).unwrap();
        let client = kaijutsu_client::connect_ssh(SshConfig {
            username: LEAD.into(), key_source: KeySource::InMemory(lead_key), ..connection
        }).await.unwrap();
        assert_eq!(client.whoami().await.unwrap().principal_id, reviewer);
        let (lead, _) = client.bind_kernel().await.unwrap();
        kj(&operator, root, &["workspace", "project", PROJECT, "--execution", &provider, "--export", WORKSPACE]).await;
        for (name, access) in [(LEAD, "member"), (WRITER, "build")] {
            kj(&operator, root, &["workspace", "grant", PROJECT, "--root", &lineage, "--use", name, "--access", access]).await;
        }
        kj(&operator, root, &["workspace", "grant", PROJECT, "--root", &lineage, "--place", LEAD, "--worker", WRITER]).await;
        let worker = context_id_from_create_result(&kj(&lead, lead_context,
            &["context", "create", WRITER, "--workspace", PROJECT]).await).unwrap();
        let actor = server.kernel_db.lock().context_holder(worker).unwrap().unwrap();
        assert_ne!(actor, reviewer);
        let setup_calls = ops.ordinary_start_count();
        assert_eq!(setup_calls, 2, "project configuration and placement probe the provider directory");
        assert_eq!(ops.disallowed_ordinary_start_count(), 0);

        let stale = open_commit_ask(&server, worker, actor, reviewer, COMMIT).await;
        staged.assert_unchanged(&repo);
        repo.set_guarded_account_email(CHANGED_EMAIL);
        let rejected = approve(&server, &lead, lead_context, worker, &stale).await;
        assert_eq!(rejected.status, ShellStatus::Rejected);
        assert_eq!(rejected.exit_code, None);
        assert_eq!(rejected.error.as_deref(), Some(RejectReason::PolicyDenied.guarded_commit_message(false)));
        staged.assert_unchanged(&repo);

        let fresh = open_commit_ask(&server, worker, actor, reviewer, COMMIT).await;
        assert_ne!(fresh, stale);
        staged.assert_unchanged(&repo);
        let committed = approve(&server, &lead, lead_context, worker, &fresh).await;
        assert_eq!(committed.status, ShellStatus::Done);
        assert_eq!(committed.exit_code, Some(0));
        let head = staged.assert_published(&repo, CHANGED_EMAIL, COMMIT_MESSAGE);
        assert_eq!(committed.stdout, format!("guarded commit {}\n", &head[..7]));
        assert_eq!(ops.ordinary_start_count(), setup_calls, "commit calls must not enter ordinary runKaish");
        assert_eq!(ops.disallowed_ordinary_start_count(), 0);
        server.kernel.shutdown_runtime_worker().await.unwrap();
    };
    tokio::select! {
        result = session => match result {
            SessionEnd::ConnectFailed(error) => panic!("provider connection failed: {error:#}"),
            SessionEnd::TerminalRefused => panic!("provider refused before scenario completion"),
            SessionEnd::TransportLost => panic!("provider disconnected before scenario completion"),
        },
        _ = scenario => {},
    }
    server_task.abort();
    let _ = server_task.await;
}

#[test]
#[ignore = "slow Linux loopback SSH test with a real kernel and guarded Git writer"]
fn guarded_commit_rechecks_account_identity_through_ssh_approval() {
    kaijutsu_kernel::run_test_on_kaish_thread(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _entered = runtime.enter();
        runtime.block_on(LocalSet::new().run_until(async {
            timeout(Duration::from_secs(60), guarded_commit_session()).await.expect("guarded commit scenario timed out");
        }));
    });
}
