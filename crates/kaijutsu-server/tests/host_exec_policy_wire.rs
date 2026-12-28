//! In-kernel host subprocesses are permanently disabled (`ExternalExec::Deny`);
//! workspace commands run over the loopback `kaijutsu-kaishd` harness.

use crate::common;

use common::kaishd_harness::LoopbackKaishd;
use common::{
    connect_client, create_context, register_root_key, run_local, shell_exec_wait, start_server,
};
use kaijutsu_client::{context_create_argv, context_id_from_create_result};
use kaijutsu_server::{SshServer, SshServerConfig};
use kaijutsu_types::Status;

#[test]
fn ephemeral_server_denies_host_exec() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "no-host-exec").await.unwrap();

        let (_, output, status) = shell_exec_wait(&kernel, "/usr/bin/printf denied", context).await;

        assert_eq!(status, Status::Error, "external command unexpectedly ran: {output}");
    });
}

#[test]
fn loopback_kaishd_runs_exec_profile_without_in_kernel_host_exec() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port()).with_exec_capability();
        common::allow_in_shipped_gate(&config, &["/usr/bin/printf", "printf"]);
        let auth_path = config.auth_db_path.clone().unwrap();
        register_root_key(addr, config.root_key());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::task::spawn_local(async move {
            SshServer::new(config)
                .run_on_listener_with_kernel_sink(listener, tx)
                .await
                .unwrap();
        });
        let server = rx.await.unwrap();
        let owner = {
            let db = server.kernel_db.lock();
            db.get_character_by_name(SshServerConfig::EPHEMERAL_ROOT)
                .unwrap()
                .unwrap()
                .principal_id
        };
        let workspace = tempfile::tempdir().unwrap();
        let kaishd = LoopbackKaishd::start(
            addr,
            &auth_path,
            owner,
            workspace.path().to_path_buf(),
            "repo",
            "g1",
            "test/exec",
        )
        .await;

        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kernel.list_contexts().await.unwrap())
            .unwrap()
            .context_id;
        let mut args = context_create_argv("bound-exec", common::PERFORMER, None);
        args.extend(["--execution", "test/exec", "--workspace", "repo"].map(String::from));
        let bound_ctx = context_id_from_create_result(&kernel.execute_kj_quiet(root, &args).await.unwrap()).unwrap();
        // Bound contexts route `builtin.shell:shell` over `kaishd.capnp` (never in-kernel `shell_execute`).
        let performer = server
            .kernel_db
            .lock()
            .get_context(bound_ctx)
            .unwrap()
            .unwrap()
            .performer
            .unwrap();
        let params = kaijutsu_kernel::mcp::KernelCallParams {
            instance: kaijutsu_kernel::mcp::InstanceId::new(kaijutsu_kernel::mcp::servers::ShellServer::INSTANCE),
            tool: kaijutsu_kernel::mcp::servers::ShellServer::TOOL.to_string(),
            arguments: serde_json::json!({ "command": "/usr/bin/printf remote-ok" }),
        };
        let cc = kaijutsu_kernel::mcp::CallContext::new(
            performer,
            bound_ctx,
            kaijutsu_types::SessionId::new(),
            server.kj_dispatcher.kernel_id(),
        );
        let result = server
            .kernel
            .broker()
            .call_tool(params, &cc, tokio_util::sync::CancellationToken::new())
            .await
            .expect("broker routes bound shell call to loopback kaishd");
        let [kaijutsu_kernel::mcp::ToolContent::Json(envelope)] = result.content.as_slice() else {
            panic!("unexpected tool content: {result:?}");
        };
        assert_eq!(envelope["status"], "done", "loopback kaishd failed: {envelope}");
        assert_eq!(envelope["stdout"], "remote-ok");

        // Unbound context in the same server still denies in-kernel host exec.
        let local_ctx = create_context(&kernel, "unbound-denied").await.unwrap();
        let (_, local_out, local_status) = shell_exec_wait(&kernel, "/usr/bin/printf denied", local_ctx).await;
        assert_eq!(local_status, Status::Error, "unbound shell unexpectedly ran: {local_out}");

        kaishd.disconnect().await;
        let _ = server.kernel.shutdown_runtime_worker().await;
        server_task.abort();
    });
}

/// Even with shipped `exec` bindings restored, in-kernel `EmbeddedKaish` keeps
/// `ExternalExec::Deny`, so `sh -c` hits the guard and `python3` does not run
/// as an in-kernel host subprocess.
#[test]
fn in_kernel_shell_denies_sh_and_python_even_with_exec_capability() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port()).with_exec_capability();
        register_root_key(addr, config.root_key());
        tokio::task::spawn_local(async move {
            let _ = SshServer::new(config).run_on_listener(listener).await;
        });
        tokio::task::yield_now().await;

        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "no-in-kernel-python").await.unwrap();

        let denied = kernel
            .shell_execute("sh -c 'echo hi'", context, false)
            .await
            .expect_err("the guard must be active on this context");
        assert!(denied.to_string().contains("shell-escape-guard"), "{denied}");

        let (_, output, status) = shell_exec_wait(&kernel, "python3 -c 'print(6*7)'", context).await;
        assert_eq!(status, Status::Error, "in-kernel python3 must not run: {output}");
    });
}
