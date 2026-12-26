//! Integration tests for RPC and Shell context synchronization.

use crate::common;
use common::*;
use kaijutsu_types::Status;

#[test]
fn a_joined_contexts_shell_reports_that_context() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // 1. Create and join a context via RPC
        let ctx_id = create_context(&kernel, "sync-test").await.unwrap();
        kernel.join_context(ctx_id, "test-instance").await.unwrap();

        // 2. A shell command there reports that context
        let (_, stdout, _) = shell_exec_wait(&kernel, "kj context current", ctx_id).await;
        assert!(stdout.contains("sync-test"), "Shell stdout should contain context label. Got: {}", stdout);
        assert!(stdout.contains(&ctx_id.short()), "Shell stdout should contain context short ID");
    });
}

#[test]
fn test_shell_switch_updates_rpc() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // 1. Create two contexts
        let ctx_a = create_context(&kernel, "alpha").await.unwrap();
        let ctx_b = create_context(&kernel, "beta").await.unwrap();

        // 2. Join alpha initially
        kernel.join_context(ctx_a, "test-instance").await.unwrap();

        // 3. Switch to beta via shell
        let (_, output, status) = shell_exec_wait(&kernel, "kj context switch beta", ctx_a).await;
        assert_eq!(status, Status::Done, "kj context switch failed: {output}");
        assert_eq!(kernel.get_context_id().await.unwrap().0, ctx_b, "the connection follows the switch");

        // 4. A context-dependent RPC with no context argument now targets beta:
        // set_shell_var writes to the connection's current context.
        kernel
            .set_shell_var(
                "SWITCH_MARK",
                &kaijutsu_client::ShellValue::String("beta".into()),
            )
            .await
            .unwrap();

        // A fresh connection that joins beta explicitly sees the var...
        let verifier = connect_client(addr).await;
        let (vkernel, _) = verifier.bind_kernel().await.unwrap();
        vkernel.join_context(ctx_b, "verify-beta").await.unwrap();
        let (beta_val, beta_found) = vkernel.get_shell_var("SWITCH_MARK").await.unwrap();
        assert!(beta_found, "var set after switch must land in beta");
        assert_eq!(
            beta_val,
            Some(kaijutsu_client::ShellValue::String("beta".into()))
        );

        // ...and the same verifier, rejoined to alpha, does NOT — proving the
        // write resolved to beta, not the stale pre-switch context.
        vkernel.join_context(ctx_a, "verify-alpha").await.unwrap();
        let (_, alpha_found) = vkernel.get_shell_var("SWITCH_MARK").await.unwrap();
        assert!(
            !alpha_found,
            "var must be absent in alpha — require_context() resolved to beta"
        );
    });
}

#[test]
fn test_session_isolation_unified() {
    run_local(|| async {
        let addr = start_server().await;
        
        // 1. Connect Client A and join 'alpha'
        let client_a = connect_client(addr).await;
        let (kernel_a, _) = client_a.bind_kernel().await.unwrap();
        let ctx_a = create_context(&kernel_a, "alpha").await.unwrap();
        kernel_a.join_context(ctx_a, "instance-a").await.unwrap();

        // 2. Connect Client B and join 'beta'
        let client_b = connect_client(addr).await;
        let (kernel_b, _) = client_b.bind_kernel().await.unwrap();
        let ctx_b = create_context(&kernel_b, "beta").await.unwrap();
        kernel_b.join_context(ctx_b, "instance-b").await.unwrap();

        // 3. Each connection holds its own current context
        assert_eq!(kernel_a.get_context_id().await.unwrap().0, ctx_a);
        assert_eq!(kernel_b.get_context_id().await.unwrap().0, ctx_b);

        // 4. A switches from its shell; B does not move
        let ctx_g = create_context(&kernel_a, "gamma").await.unwrap();
        let (_, output, status) = shell_exec_wait(&kernel_a, "kj context switch gamma", ctx_a).await;
        assert_eq!(status, Status::Done, "{output}");
        assert_eq!(kernel_a.get_context_id().await.unwrap().0, ctx_g, "session A should have moved to gamma");
        assert_eq!(kernel_b.get_context_id().await.unwrap().0, ctx_b, "session B should still be in beta");
    });
}
