//! Integration tests for kaijutsu RPC over SSH
//!
//! Uses ephemeral SSH keys generated in memory for testing.

use std::net::SocketAddr;

use crate::common;
use common::*;

/// The ephemeral server's `init` step binds the connecting key to a live
/// root character named `SshServerConfig::EPHEMERAL_ROOT` ("tester") — the
/// SSH username ("test_user") is not compared and does not appear in the
/// resolved identity.
#[test]
fn test_whoami() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let identity = client.whoami().await.unwrap();
        assert_eq!(identity.username, kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT);
        assert_eq!(identity.display_name, kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT);
    });
}

/// An unknown key, one never bound in the server's `auth.db`, is rejected
/// (`ConnectionHandler::auth_publickey`, `Auth::Reject`); the server never
/// mints or binds a character for it.
#[test]
fn an_unknown_key_is_rejected_not_auto_registered() {
    run_local(|| async {
        let addr = start_server().await;

        let config = kaijutsu_client::SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "test_user".to_string(),
            key_source: kaijutsu_client::KeySource::ephemeral(),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = kaijutsu_client::SshClient::new(config);
        let result = ssh.connect().await;
        assert!(
            result.is_err(),
            "an unknown key must be rejected, not auto-registered: {result:?}"
        );
    });
}

/// A character's name renders identically over the wire regardless of how
/// many times or which connection asks: `whoami`'s `Identity` is filled from
/// `KernelDb::name_for`, the one resolver every name read goes through
/// (`docs/character.md`, "One name, one source").
#[test]
fn character_name_renders_identically_over_repeated_whoami_calls() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let first = client.whoami().await.unwrap();
        let second = client.whoami().await.unwrap();
        assert_eq!(first.username, second.username);
        assert_eq!(first.display_name, second.display_name);
        assert_eq!(first.principal_id, second.principal_id);
        assert_eq!(first.username, kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT);
    });
}

/// The server dispatches the RPC handler by subsystem name, not by channel
/// ordinal. A channel that requests an unknown subsystem must never be bound to
/// RPC — so an RPC call over it must fail (or never be answered), never succeed.
/// This is the regression guard for the named-subsystem migration: if dispatch
/// silently fell back to "attach RPC to any channel", whoami would succeed here.
#[test]
fn test_unknown_subsystem_is_not_bound_to_rpc() {
    run_local(|| async {
        let addr = start_server().await;

        let config = kaijutsu_client::SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "test_user".to_string(),
            key_source: root_key_source(addr),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = kaijutsu_client::SshClient::new(config);

        // Auth succeeds and the channel opens, but the server must refuse to
        // bind an unknown subsystem — no Cap'n Proto handler is attached.
        let channel = ssh
            .connect_subsystem("definitely-not-a-real-subsystem")
            .await
            .expect("channel open + subsystem request should still send");
        let client = kaijutsu_client::RpcClient::new(channel.into_stream())
            .await
            .expect("rpc client init over the raw stream");

        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), client.whoami()).await;

        match result {
            Ok(Ok(_)) => {
                panic!("whoami succeeded — server wrongly bound an unknown subsystem to RPC")
            }
            // Channel refused/closed → RPC fails fast. Correct.
            Ok(Err(_)) => {}
            // No handler ever answered → also correct: nothing was bound.
            Err(_elapsed) => {}
        }
    });
}

#[test]
fn test_list_kernels_shows_shared_kernel() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        // The shared kernel is created at server startup — always one kernel
        let kernels = client.list_kernels().await.unwrap();
        assert_eq!(kernels.len(), 1, "Expected one shared kernel");
    });
}

#[test]
fn test_bind_kernel_creates_kernel() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        // Attach to a kernel (server auto-creates)
        let (kernel, kernel_id) = client.bind_kernel().await.unwrap();
        let info = kernel.get_info().await.unwrap();
        assert!(!kernel_id.is_nil());
        assert_eq!(info.id, kernel_id);
    });
}

/// Drives the raw `bindKernel` capnp method with an explicit wire version,
/// bypassing `kaijutsu_client::RpcClient::bind_kernel` (which always sends
/// the crate's own `WIRE_VERSION`, so it can never exercise a mismatch), and
/// returns the refusal's error text. Panics if the kernel does not refuse.
async fn bind_kernel_raw_expect_refused(addr: SocketAddr, client_wire_version: u32) -> String {
    let config = kaijutsu_client::SshConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "test_user".to_string(),
        key_source: root_key_source(addr),
        host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
    };
    let mut ssh = kaijutsu_client::SshClient::new(config);
    let channel = ssh.connect().await.expect("SSH connect failed");

    // Mirrors `RpcClient::from_stream`, but keeps the raw `world::Client`
    // so the caller can set an explicitly wrong wire version.
    let compat_stream = tokio_util::compat::TokioAsyncReadCompatExt::compat(channel.into_stream());
    let (reader, writer) = futures::AsyncReadExt::split(compat_stream);
    let rpc_network = Box::new(capnp_rpc::twoparty::VatNetwork::new(
        futures::io::BufReader::new(reader),
        futures::io::BufWriter::new(writer),
        capnp_rpc::rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));
    let mut rpc_system = capnp_rpc::RpcSystem::new(rpc_network, None);
    let world: kaijutsu_client::kaijutsu_capnp::world::Client =
        rpc_system.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
    tokio::task::spawn_local(rpc_system);

    let mut request = world.bind_kernel_request();
    request.get().set_wire_version(client_wire_version);
    match request.send().promise.await {
        Ok(_) => panic!("mismatched wire version must be refused, not tolerated"),
        Err(e) => e.to_string(),
    }
}

/// A client older than the kernel (sends a version below
/// `kaijutsu_types::WIRE_VERSION`) is refused, and the client — the stale
/// side — gets the rebuild advice. Regression guard for the defect where
/// the remedy named the wrong side regardless of which one was actually
/// stale.
#[test]
fn test_bind_kernel_rejects_stale_client() {
    run_local(|| async {
        let addr = start_server().await;
        // 0 is the reserved "predates this field" sentinel — always below
        // any real version, so this is always the client-stale direction.
        const STALE_CLIENT_VERSION: u32 = 0;
        let msg = bind_kernel_raw_expect_refused(addr, STALE_CLIENT_VERSION).await;

        assert!(
            msg.contains(&STALE_CLIENT_VERSION.to_string()),
            "error must name the client's wire version: {msg}"
        );
        assert!(
            msg.contains(&kaijutsu_types::WIRE_VERSION.to_string()),
            "error must name the kernel's wire version: {msg}"
        );
        assert!(msg.contains("client is stale"), "error must blame the client: {msg}");
        assert!(
            !msg.contains("kernel is stale"),
            "error must not also blame the kernel, which is correct: {msg}"
        );
    });
}

/// A client newer than the kernel (sends a version above
/// `kaijutsu_types::WIRE_VERSION`) is refused too, and this time the
/// *kernel* — the stale side — gets the rebuild-and-restart advice, not the
/// client that is actually correct.
#[test]
fn test_bind_kernel_rejects_stale_kernel() {
    run_local(|| async {
        let addr = start_server().await;
        const NEWER_CLIENT_VERSION: u32 = 999_999;
        assert!(
            NEWER_CLIENT_VERSION > kaijutsu_types::WIRE_VERSION,
            "test constant must actually be newer than the real version"
        );
        let msg = bind_kernel_raw_expect_refused(addr, NEWER_CLIENT_VERSION).await;

        assert!(
            msg.contains(&NEWER_CLIENT_VERSION.to_string()),
            "error must name the client's wire version: {msg}"
        );
        assert!(
            msg.contains(&kaijutsu_types::WIRE_VERSION.to_string()),
            "error must name the kernel's wire version: {msg}"
        );
        assert!(msg.contains("kernel is stale"), "error must blame the kernel: {msg}");
        assert!(
            !msg.contains("client is stale"),
            "error must not also blame the client, which is correct: {msg}"
        );
    });
}

/// Retiring `invokePeer` made version 4 clients stale: a v4 client is refused
/// with the rebuild-the-client advice, a client one version ahead is refused
/// with the stale-kernel advice, and a pre-versioned client (0) is refused as
/// stale. The current version binds (every `connect_client` test).
#[test]
fn test_bind_kernel_refuses_the_version_before_and_after_the_current_one() {
    run_local(|| async {
        let addr = start_server().await;
        assert_eq!(kaijutsu_types::WIRE_VERSION, 5, "invokePeer's retirement is wire version 5");

        const PREVIOUS: u32 = 4;
        let msg = bind_kernel_raw_expect_refused(addr, PREVIOUS).await;
        assert!(msg.contains("client wire version 4") && msg.contains("kernel wire version 5"), "{msg}");
        assert!(msg.contains("client is stale"), "{msg}");

        let msg = bind_kernel_raw_expect_refused(addr, kaijutsu_types::WIRE_VERSION + 1).await;
        assert!(msg.contains("client wire version 6") && msg.contains("kernel wire version 5"), "{msg}");
        assert!(msg.contains("kernel is stale"), "{msg}");

        let msg = bind_kernel_raw_expect_refused(addr, 0).await;
        assert!(msg.contains("client wire version 0") && msg.contains("client is stale"), "{msg}");

        let client = connect_client(addr).await;
        client.bind_kernel().await.expect("the current version binds");
    });
}

#[test]
fn test_kernel_appears_in_list() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        // Attach to a kernel
        let (_kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // Check it appears in list
        let kernels = client.list_kernels().await.unwrap();
        assert_eq!(kernels.len(), 1);
    });
}

/// get_config reads a config host file over the wire (client → SSH → capnp →
/// rpc.rs → /config/kernel VFS). A fresh kernel seeds the embedded defaults, so
/// theme.toml comes back non-empty; an unknown file is a loud error, not "".
#[test]
fn test_get_config_reads_kernel_owned_theme() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // Seeded theme.toml round-trips (bare name resolves under /config/kernel).
        let theme = kernel.get_config("theme.toml").await.unwrap();
        assert!(theme.contains("bg"), "seeded theme.toml should carry bg: {theme}");

        // Unknown config file surfaces an error rather than empty content.
        let err = kernel.get_config("nonesuch.toml").await;
        assert!(err.is_err(), "unknown config must error, got {err:?}");
    });
}

/// `Vfs.snapshot` round-trip over the real wire: client → SSH → capnp →
/// rpc.rs `VfsImpl::snapshot` → kernel `MountTable::snapshot` → recursive
/// capnp `SnapshotNode` reply → client's owned tree. `/config/rc` is seeded with
/// lifecycle scripts at kernel boot, so it is guaranteed non-empty — and it
/// is a `LocalBackend` mount over a host directory (`docs/rc-on-disk.md`), so
/// this is also the wire coverage for snapshotting a real filesystem.
///
/// The virtual-backend half moved to
/// `test_vfs_snapshot_of_a_virtual_backend_is_never_ignored`: rc used to be
/// the virtual mount that proved `ignored: false`, and once it became a real
/// directory that assertion here would have passed only because the seeded
/// tree happens to carry no `.gitignore`.
#[test]
fn test_vfs_snapshot_round_trips_over_rpc() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let result = kernel.vfs_snapshot("/config/rc", 3, 500).await.unwrap();

        assert_eq!(result.root.name, "rc");
        assert!(matches!(
            result.root.kind,
            kaijutsu_client::VfsFileType::Directory
        ));
        assert!(
            !result.root.children.is_empty(),
            "seeded /config/rc should have entries"
        );
        assert_eq!(result.generation, result.root.generation);

        // A tiny cap forces a visible cut, proving truncated_here/truncated
        // survive the wire round-trip (not just the in-process walker).
        let cut = kernel.vfs_snapshot("/config/rc", 3, 1).await.unwrap();
        assert!(cut.truncated, "max_entries=1 must truncate a populated tree");
        assert!(cut.root.truncated_here);
    });
}

/// A document-backed mount reports `ignored: false` for every node over the
/// wire: gitignore semantics come off a real filesystem, and there is none
/// under `/config/kernel`. `/config/rc` carried this until it moved to disk.
#[test]
fn test_vfs_snapshot_of_a_virtual_backend_is_never_ignored() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let result = kernel.vfs_snapshot("/config/kernel", 3, 500).await.unwrap();
        assert!(
            !result.root.children.is_empty(),
            "seeded /config/kernel should have entries"
        );

        fn assert_never_ignored(node: &kaijutsu_client::SnapshotNode) {
            assert!(
                !node.ignored,
                "virtual backend node reported ignored: {}",
                node.name
            );
            for child in &node.children {
                assert_never_ignored(child);
            }
        }
        assert_never_ignored(&result.root);
    });
}

#[test]
fn test_create_context_returns_valid_id() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();
        let context_id = create_context(&kernel, "test-ctx").await.unwrap();

        assert!(
            !context_id.is_nil(),
            "createContext should return a non-nil ContextId"
        );
    });
}

#[test]
fn test_create_context_appears_in_list() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // Count contexts before
        let before = kernel.list_contexts().await.unwrap();
        let before_count = before.len();

        let context_id = create_context(&kernel, "my-label").await.unwrap();

        // Should appear in list with correct label
        let after = kernel.list_contexts().await.unwrap();
        assert_eq!(
            after.len(),
            before_count + 1,
            "New context should appear in list"
        );

        let found = after.iter().find(|c| c.id == context_id);
        assert!(found.is_some(), "Created context should be findable by ID");
        assert_eq!(found.unwrap().label, "my-label");
    });
}

/// Stage 1 (time-well) kernel truth, server slice: `listContexts` must
/// populate `ContextHandleInfo.lastActivityAt` from the kernel DB's
/// `last_activity_at` column, alongside the existing `set_concluded_at` (both
/// come off the same `ContextRow`). Context creation itself already runs rc
/// lifecycle (e.g. the stance block), so a fresh context can already carry a
/// stamp — the invariant under test is that a *subsequent* block-mutating op
/// (here, `shell_execute`'s synchronous command-block insert, which goes
/// through `BlockStore::journal_op`) advances it to a fresh, recent value.
#[test]
fn test_context_last_activity_at_populated_after_block_op() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "activity-stamp").await.unwrap();
        kernel
            .join_context(context_id, "test-instance")
            .await
            .unwrap();

        let before = kernel.list_contexts().await.unwrap();
        let found_before = before
            .iter()
            .find(|c| c.id == context_id)
            .expect("just-created context must appear in list_contexts");
        // May already be `Some(_)` (rc create lifecycle inserts blocks too) —
        // the point of this test is the *advance* past t0, not a bare `None`.
        let before_stamp = found_before.last_activity_at;

        // `journal_op` re-stamps a context at most once a second
        // (`ACTIVITY_STAMP_INTERVAL_MS` in block_store.rs); the create
        // lifecycle just stamped it, so wait out the interval or the probe
        // op rides on that stamp and never moves it.
        tokio::time::sleep(std::time::Duration::from_millis(1_050)).await;
        let t0 = kaijutsu_types::now_millis();
        kernel
            .shell_execute("echo activity-stamp-probe", context_id, true)
            .await
            .unwrap_or_else(|e| panic!("shell_execute failed: {e}"));

        let after = kernel.list_contexts().await.unwrap();
        let found_after = after
            .iter()
            .find(|c| c.id == context_id)
            .expect("context must still appear in list_contexts after the block op");
        let stamped = found_after.last_activity_at.expect(
            "a block-mutating op (shell_execute's command-block insert) must stamp \
             last_activity_at via journal_op -> touch_context_activity",
        );
        assert!(
            stamped >= t0,
            "stamp {stamped} should be >= t0 {t0} recorded just before the block op"
        );
        if let Some(before) = before_stamp {
            assert!(
                stamped > before,
                "stamp {stamped} should advance past the pre-op stamp {before}"
            );
        }
    });
}

#[test]
fn test_create_context_joinable() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();
        let context_id = create_context(&kernel, "joinable").await.unwrap();

        // Should be joinable
        let joined_id = kernel
            .join_context(context_id, "test-instance")
            .await
            .unwrap();
        assert_eq!(
            joined_id, context_id,
            "Joining a created context should return the same ID"
        );
    });
}

#[test]
fn test_create_context_invalid_label_is_hard_error() {
    // Regression for "ghost contexts" bug: KernelDb rejects labels containing ':'
    // via validate_label(). Before the fix, rpc.rs logged a warn and continued
    // to register the context in DriftRouter, leaving a ghost that was live in
    // memory but missing from the KernelDb (and thus lost on restart).
    //
    // The fix must (1) return Err from create_context when KernelDb insert fails
    // and (2) not leak the context into DriftRouter.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let before = kernel.list_contexts().await.unwrap();
        let before_count = before.len();

        let result = create_context(&kernel, "bad:label").await;
        assert!(
            result.is_err(),
            "create_context with ':' in label must return Err (got {:?})",
            result
        );

        let after = kernel.list_contexts().await.unwrap();
        assert_eq!(
            after.len(),
            before_count,
            "no ghost context should be registered after a failed create"
        );
    });
}

#[test]
fn test_join_nonexistent_context_fails() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // Joining a random context that was never created should fail
        let random_id = kaijutsu_types::ContextId::new();
        let result = kernel.join_context(random_id, "test-instance").await;
        assert!(
            result.is_err(),
            "join_context with nonexistent ID should fail"
        );
    });
}

#[test]
fn test_create_context_unique_ids() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;

        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();
        let id1 = create_context(&kernel, "ctx-a").await.unwrap();
        let id2 = create_context(&kernel, "ctx-b").await.unwrap();

        assert_ne!(id1, id2, "Each created context should have a unique ID");
    });
}

// ============================================================================
// Broker commands through retained shell execution
// ============================================================================

#[test]
fn shell_dispatches_broker_tool_over_ssh() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "broker-shell").await.unwrap();
        let (_, output, status) = shell_exec_wait(&kernel, "whoami", context).await;
        assert_eq!(status, kaijutsu_types::Status::Done, "{output}");
        let identity: serde_json::Value = serde_json::from_str(&output).expect("broker identity JSON");
        assert_eq!(identity["context_id"], context.to_hex(), "{identity}");
    });
}

#[test]
fn unknown_shell_command_retains_its_diagnostic_over_ssh() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "broker-error").await.unwrap();
        let (command, _, status) = shell_exec_wait(&kernel, "no_such_tool", context).await;
        assert_eq!(status, kaijutsu_types::Status::Error);
        let blocks = kernel.get_blocks(context, &kaijutsu_types::BlockQuery::All).await.unwrap();
        let output = blocks.iter().find(|block| block.tool_call_id == Some(command)
            && block.kind == kaijutsu_types::BlockKind::ToolResult).unwrap();
        assert!(output.stderr.as_deref().unwrap_or("").contains("no_such_tool"), "{output:?}");
    });
}

// ============================================================================
// Async Execute Tests
// ============================================================================

/// Helper: attach kernel, create context, join it. Returns KernelHandle.
async fn setup_execute_context(
    addr: std::net::SocketAddr,
) -> (kaijutsu_client::RpcClient, kaijutsu_client::KernelHandle) {
    let client = connect_client(addr).await;
    let (kernel, _) = client.bind_kernel().await.unwrap();
    let ctx_id = create_context(&kernel, "exec-test").await.unwrap();
    kernel.join_context(ctx_id, "test-exec").await.unwrap();
    (client, kernel)
}

/// `execute_shell_command` runs
/// kaish directly, bypassing `Broker::call_tool` entirely, so it evaluates
/// PreCall hooks itself: a `PreCall Deny` matched on `shell_write` refuses
/// `shell_execute` too. This
/// installs the hook directly on the live kernel's broker (reached via
/// `start_server_with_kernel_handle`, same pattern `ledger_events_wire.rs`
/// uses) and proves it now blocks the RPC end to end, not just a real MCP
/// tool call.
#[test]
fn pre_call_deny_on_shell_write_blocks_shell_execute_end_to_end() {
    run_local(|| async {
        let (addr, kernel) = start_server_with_kernel_handle().await;

        // Create the context before the hook: `kj context create` runs through
        // the same shell_write gate the hook denies.
        let client = connect_client(addr).await;
        let (kj_kernel, _kernel_id) = client.bind_kernel().await.unwrap();
        let context_id = create_context(&kj_kernel, "gate-e2e").await.unwrap();

        kernel
            .kernel
            .broker()
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(kaijutsu_kernel::mcp::HookEntry {
                id: kaijutsu_kernel::mcp::HookId("deny-shell-write-e2e".into()),
                match_instance: None,
                match_tool: Some(kaijutsu_kernel::mcp::GlobPattern("shell".into())),
                match_context: None,
                match_principal: None,
                action: kaijutsu_kernel::mcp::HookAction::Deny("no shells today".into()),
                priority: 0,
                kaish_script_id: None,
            });

        kj_kernel.join_context(context_id, "gate-e2e").await.unwrap();

        let result = kj_kernel
            .shell_execute("echo should-not-run", context_id, true)
            .await;
        assert!(
            result.is_err(),
            "a PreCall Deny on shell_write must block execute_shell_command end to end, \
             got {result:?}"
        );
    });
}

#[test]
fn test_execute_returns_immediately() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        // Subscribe to output first.
        let mut rx = kernel.subscribe_output().await.unwrap();

        // Execute a command that sleeps 2 seconds.
        let start = std::time::Instant::now();
        let exec_id = kernel.execute("sleep 2").await.unwrap();
        let elapsed = start.elapsed();

        // The RPC should return immediately (well under 2s).
        assert!(exec_id > 0, "exec_id should be positive");
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "execute() should return immediately, took {:?}",
            elapsed
        );

        // Wait for exit code event to confirm completion.
        let exit_event = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_for_exit_code(&mut rx, exec_id),
        )
        .await
        .expect("timed out waiting for exit code");
        assert_eq!(exit_event, 0, "sleep 2 should exit with code 0");
    });
}

#[test]
fn test_execute_output_events() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let mut rx = kernel.subscribe_output().await.unwrap();

        // Run a command that produces stdout.
        let exec_id = kernel.execute("echo hello").await.unwrap();

        // Collect all events for this exec_id.
        let events = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            collect_output_events(&mut rx, exec_id),
        )
        .await
        .expect("timed out waiting for output events");

        let stdout: String = events
            .iter()
            .filter_map(|e| match e {
                kaijutsu_client::OutputEvent::Stdout { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            stdout.contains("hello"),
            "stdout should contain 'hello', got: {:?}",
            stdout
        );

        let exit_code = events
            .iter()
            .find_map(|e| match e {
                kaijutsu_client::OutputEvent::ExitCode { code, .. } => Some(*code),
                _ => None,
            })
            .expect("should have exit code event");
        assert_eq!(exit_code, 0);

        // Run a failing command.
        let exec_id2 = kernel.execute("false").await.unwrap();
        let events2 = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            collect_output_events(&mut rx, exec_id2),
        )
        .await
        .expect("timed out waiting for failing command events");

        let exit_code2 = events2
            .iter()
            .find_map(|e| match e {
                kaijutsu_client::OutputEvent::ExitCode { code, .. } => Some(*code),
                _ => None,
            })
            .expect("should have exit code event for failing command");
        assert_ne!(exit_code2, 0, "false should exit non-zero");
    });
}

#[test]
fn test_interrupt_cancels_execution() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let mut rx = kernel.subscribe_output().await.unwrap();

        // Start a long-running command.
        let exec_id = kernel.execute("sleep 60").await.unwrap();

        // Give it a moment to start, then interrupt.
        tokio::task::yield_now().await;
        kernel.interrupt(exec_id).await.unwrap();

        // Should get an exit code event (non-zero).
        let exit_code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_for_exit_code(&mut rx, exec_id),
        )
        .await
        .expect("timed out waiting for interrupted exit code");
        assert_eq!(exit_code, 130, "an interrupted command reports kaish's cancellation code");

        // Verify the kernel is not broken — next execute should work.
        let exec_id2 = kernel.execute("echo ok").await.unwrap();
        let exit_code2 = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_for_exit_code(&mut rx, exec_id2),
        )
        .await
        .expect("timed out waiting for post-interrupt command");
        assert_eq!(exit_code2, 0, "post-interrupt command should succeed");
    });
}

#[test]
fn test_concurrent_execute_rejected() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let mut rx = kernel.subscribe_output().await.unwrap();

        // Start a long-running command.
        let exec_id = kernel.execute("sleep 5").await.unwrap();

        // Yield to let the background task start.
        tokio::task::yield_now().await;

        // Second execute should fail while first is running.
        let result = kernel.execute("echo hi").await;
        assert!(
            result.is_err(),
            "concurrent execute should be rejected while one is running"
        );

        // Clean up: interrupt the first command.
        kernel.interrupt(exec_id).await.unwrap();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_for_exit_code(&mut rx, exec_id),
        )
        .await;
    });
}

// ============================================================================
// Test Helpers
// ============================================================================

/// Wait for an ExitCode event for the given exec_id, discarding other events.
async fn wait_for_exit_code(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<kaijutsu_client::OutputEvent>,
    exec_id: u64,
) -> i32 {
    loop {
        match rx.recv().await {
            Some(kaijutsu_client::OutputEvent::ExitCode { exec_id: id, code }) if id == exec_id => {
                return code;
            }
            Some(_) => continue,
            None => panic!("output channel closed before exit code received"),
        }
    }
}

/// Regression: many short-lived connections rapidly create+join contexts.
///
/// Before parking_lot::RwLock<DriftRouter> the same lock was a tokio fair
/// RwLock. `kj/stage.rs` reached it via `blocking_read()` from inside an
/// async fn, which could deadlock a current_thread runtime if a writer was
/// queued. This test exercises concurrent writers (create_context) and a
/// reader (list_contexts) on the shared drift router across many SSH
/// connections in quick succession — it should not hang or wedge.
#[test]
fn test_drift_router_concurrent_access_does_not_wedge() {
    run_local(|| async {
        let addr = start_server().await;

        // Open three concurrent clients on the same kernel; each creates a
        // context then lists. The lock is shared across all of them.
        let make = |label: &'static str| async move {
            let client = connect_client(addr).await;
            let (kernel, _) = client.bind_kernel().await.unwrap();
            let ctx = create_context(&kernel, label).await.unwrap();
            let listed = kernel.list_contexts().await.unwrap();
            assert!(
                listed.iter().any(|c| c.id == ctx),
                "context just created should appear in list",
            );
            ctx
        };

        let (a, b, c) = tokio::join!(make("a"), make("b"), make("c"));
        // Cheap sanity: distinct ids.
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
    });
}

/// Regression: a client that subscribes to block events then drops cleanly
/// must not wedge the server's bridge task. The bridge observes the
/// connection cancellation token and exits its select loop. Before this
/// change the bridge only exited when a callback `req.send().promise.await`
/// returned Err, which can take arbitrarily long if the peer half-closed
/// without sending FIN.
#[test]
fn test_subscribe_blocks_filtered_cleans_up_on_client_drop() {
    run_local(|| async {
        let addr = start_server().await;
        {
            let client = connect_client(addr).await;
            let (kernel, _) = client.bind_kernel().await.unwrap();
            let ctx = create_context(&kernel, "subscribe-cleanup").await.unwrap();
            kernel.join_context(ctx, "drop-test").await.unwrap();
            // Subscribe with no events expected — just register the callback,
            // then let `client` drop at end of scope.
            // (The actor crate sets up subscriptions internally via setup_subscriptions.)
            let _ = kernel.list_contexts().await.unwrap();
        } // client + kernel + connection dropped here

        // Open a fresh client. If the previous bridge task wedged on the
        // shared kernel/lock, this would hang. Bound the entire round-trip
        // with a short timeout so a regression surfaces as a test failure
        // rather than a hang.
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let client = connect_client(addr).await;
            let (kernel, _) = client.bind_kernel().await.unwrap();
            kernel.list_contexts().await.unwrap()
        })
        .await;
        assert!(
            result.is_ok(),
            "post-drop reconnect must succeed within 5s — bridge cleanup wedged?",
        );
    });
}

/// Collect all output events for the given exec_id until ExitCode is received.
async fn collect_output_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<kaijutsu_client::OutputEvent>,
    exec_id: u64,
) -> Vec<kaijutsu_client::OutputEvent> {
    let mut events = Vec::new();
    loop {
        match rx.recv().await {
            Some(event) => {
                let is_exit = matches!(
                    &event,
                    kaijutsu_client::OutputEvent::ExitCode { exec_id: id, .. } if *id == exec_id
                );
                let matches_id = match &event {
                    kaijutsu_client::OutputEvent::Stdout { exec_id: id, .. } => *id == exec_id,
                    kaijutsu_client::OutputEvent::Stderr { exec_id: id, .. } => *id == exec_id,
                    kaijutsu_client::OutputEvent::ExitCode { exec_id: id, .. } => *id == exec_id,
                };
                if matches_id {
                    events.push(event);
                }
                if is_exit {
                    return events;
                }
            }
            None => panic!("output channel closed before exit code received"),
        }
    }
}

// ─── Shell vars / cwd are durable, context-scoped L1 state ─────────────────
// After the per-connection kaish was retired, shell-var RPCs read/write the
// context's durable env (L1 `context_env`) rather than a connection-local
// shell. These tests lock that contract.

/// Addressed cwd calls must target their explicit context even while the actor
/// is joined elsewhere. The setter also validates through kaish's VFS backend:
/// a rejected path must not overwrite the last durable value.
#[test]
fn test_context_cwd_is_addressed_and_vfs_validated() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context_a = create_context(&kernel, "addressed-cwd-a").await.unwrap();
        let context_b = create_context(&kernel, "addressed-cwd-b").await.unwrap();

        // Keep B as the ambient binding throughout every addressed operation.
        kernel.join_context(context_b, "addressed-cwd-test").await.unwrap();
        assert_eq!(
            kernel.get_context_cwd(context_a).await.unwrap(),
            None,
            "addressed reads preserve unset rather than fabricating /docs"
        );
        let target = env!("CARGO_MANIFEST_DIR");
        kernel.set_context_cwd(context_a, target).await.unwrap();

        assert_eq!(
            kernel.get_context_cwd(context_a).await.unwrap(),
            Some(target.to_owned())
        );
        assert_eq!(
            kernel.get_context_cwd(context_b).await.unwrap(),
            None,
            "setting A must not follow the connection's ambient binding to B"
        );

        let missing = format!("{target}/definitely-not-a-directory");
        let error = kernel.set_context_cwd(context_a, &missing).await.unwrap_err();
        assert!(
            error.to_string().contains("not a directory"),
            "VFS refusal should cross the wire clearly: {error}"
        );
        assert_eq!(
            kernel.get_context_cwd(context_a).await.unwrap(),
            Some(target.to_owned()),
            "a rejected cwd must not replace durable state"
        );

        let error = kernel.set_context_cwd(context_a, "relative/path").await.unwrap_err();
        assert!(
            error.to_string().contains("must be absolute"),
            "the shared RPC seam must reject relative paths: {error}"
        );
        assert_eq!(
            kernel.get_context_cwd(context_a).await.unwrap(),
            Some(target.to_owned()),
            "a relative cwd must not replace durable state"
        );

        let removed = tempfile::tempdir().unwrap();
        kernel.set_context_cwd(context_a, removed.path().to_str().unwrap()).await.unwrap();
        drop(removed);
        kernel.set_context_cwd(context_a, target).await
            .expect("setting a valid cwd must repair an unavailable previous directory");
        assert_eq!(kernel.get_context_cwd(context_a).await.unwrap(), Some(target.to_owned()));

        let unknown = kaijutsu_types::ContextId::new();
        let error = kernel.get_context_cwd(unknown).await.unwrap_err();
        assert!(
            error.to_string().contains("context not found"),
            "unknown contexts should fail loudly: {error}"
        );
    });
}

#[test]
fn unreadable_context_cwd_is_an_rpc_error_not_unset() {
    run_local(|| async {
        let state = tempfile::tempdir().unwrap();
        let addr = start_server_with_state_dir(state.path().to_owned()).await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "cwd-read-fault").await.unwrap();
        assert_eq!(kernel.get_context_cwd(context).await.unwrap(), None);
        for argv in [vec!["context", "switch", "--help"], vec!["attach", "--help"]] {
            let help = kernel.execute_kj_quiet(context, &argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>()).await.unwrap();
            assert_eq!(help.exit_code, 0, "{}", help.stderr);
            eprintln!("{}", help.stdout);
        }
        rusqlite::Connection::open(state.path().join("kernel.db")).unwrap().execute_batch(
            "ALTER TABLE context_shell RENAME TO unavailable_context_shell"
        ).unwrap();
        let error = kernel.get_context_cwd(context).await
            .expect_err("unreadable cwd must not be reported as unset");
        assert!(error.to_string().contains("context_shell"), "{error}");
        let error = kernel.list_contexts().await.expect_err("context listing must not hide a cwd read fault");
        assert!(error.to_string().contains("context_shell"), "{error}");
    });
}

#[test]
fn test_kj_rpc_is_addressed_curated_and_keeps_ambient_context() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context_a = create_context(&kernel, "addressed-kj-'a").await.unwrap();
        let context_b = create_context(&kernel, "addressed-kj-b").await.unwrap();
        kernel.join_context(context_b, "addressed-kj-test").await.unwrap();

        let catalog = kernel.get_kj_command_catalog(context_a).await.unwrap();
        let names: Vec<_> = catalog.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"context-current"));
        assert!(!names.contains(&"attach") && !names.contains(&"context-switch"));

        let argv = vec!["context".into(), "info".into(), "addressed-kj-'a".into()];
        let execution = kernel.execute_kj(context_a, &argv).await.unwrap();
        assert_eq!(execution.exit_code, 0);
        assert!(execution.stdout.contains("addressed-kj-'a"), "{:?}", execution.stdout);
        let (ambient, _) = kernel.get_context_id().await.unwrap();
        assert_eq!(ambient, context_b, "addressed kj must not mutate the actor's ambient context");

        let blocks = kernel.get_blocks(context_a, &kaijutsu_types::BlockQuery::All).await.unwrap();
        assert!(blocks.iter().any(|b| b.tool_name.as_deref() == Some("kj")),
            "kj execution must persist through the Builtin tool block path");

        if names.contains(&"fork") {
            let fork_argv = vec![
                "fork".into(), "--name".into(), "addressed-kj-child".into(), "--switch".into(),
            ];
            let forked = kernel.execute_kj(context_a, &fork_argv).await.unwrap();
            assert_eq!(forked.exit_code, 0, "{}", forked.stderr);
            let (ambient, _) = kernel.get_context_id().await.unwrap();
            assert_eq!(ambient, context_b, "KjResult::Switch from fork must stay inside the addressed shell");
        }
    });
}

/// `executeKj`'s `data` field carries `KjResult::Ok`'s structured payload
/// back over the wire, always wired (no `--json` opt-in). `kj context list`
/// is a known `.data` producer (a JSON array of context handles); `kj
/// context current` is a known non-producer (`KjResult::ok`, plain text
/// only). This is the round-trip regression guard: a client must be able to
/// `serde_json` the field's content, not just observe that it exists.
#[test]
fn test_execute_kj_carries_structured_data_when_the_verb_produces_it() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context_a = create_context(&kernel, "kj-data-a").await.unwrap();
        let _context_b = create_context(&kernel, "kj-data-b").await.unwrap();

        let list_argv = vec!["context".into(), "list".into()];
        let listed = kernel.execute_kj(context_a, &list_argv).await.unwrap();
        assert_eq!(listed.exit_code, 0, "{}", listed.stderr);
        let data = listed.data.as_ref().unwrap_or_else(|| {
            panic!("kj context list must wire structured data; stdout was: {}", listed.stdout)
        });
        let handles = data.as_array().unwrap_or_else(|| {
            panic!("kj context list's data must be a JSON array, got: {data:?}")
        });
        let handle_strings: Vec<&str> = handles.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            handle_strings.contains(&"kj-data-a") && handle_strings.contains(&"kj-data-b"),
            "expected both context handles in the round-tripped data array, got: {handle_strings:?}"
        );

        let current_argv = vec!["context".into(), "current".into()];
        let current = kernel.execute_kj(context_a, &current_argv).await.unwrap();
        assert_eq!(current.exit_code, 0, "{}", current.stderr);
        assert_eq!(
            current.data, None,
            "kj context current is a plain-text KjResult::ok with no structured payload; \
             the wire field must decode back to None (empty string), not Some"
        );
    });
}

#[test]
fn test_shell_var_round_trips_through_context() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        kernel
            .set_shell_var(
                "GREETING",
                &kaijutsu_client::ShellValue::String("hello".into()),
            )
            .await
            .unwrap();

        let (value, found) = kernel.get_shell_var("GREETING").await.unwrap();
        assert!(found, "var should be found after set");
        assert_eq!(
            value,
            Some(kaijutsu_client::ShellValue::String("hello".into()))
        );

        let vars = kernel.list_shell_vars().await.unwrap();
        assert!(
            vars.iter().any(|(k, v)| k == "GREETING"
                && *v == kaijutsu_client::ShellValue::String("hello".into())),
            "list_shell_vars should include the set var, got: {:?}",
            vars
        );
    });
}

/// Shell vars live in the context's durable L1 env, not on a per-connection
/// kaish. A var set by one connection MUST be visible to a second connection
/// joined to the same context. This would fail under the old per-connection
/// model where each connection held its own transient shell scope.
#[test]
fn test_shell_var_shared_across_connections() {
    run_local(|| async {
        let addr = start_server().await;

        // Connection A creates + joins a context and sets a var.
        let client_a = connect_client(addr).await;
        let (kernel_a, _) = client_a.bind_kernel().await.unwrap();
        let ctx_id = create_context(&kernel_a, "shared-env").await.unwrap();
        kernel_a.join_context(ctx_id, "conn-a").await.unwrap();
        kernel_a
            .set_shell_var(
                "SHARED",
                &kaijutsu_client::ShellValue::String("from-a".into()),
            )
            .await
            .unwrap();

        // Connection B joins the SAME context and reads the var back.
        let client_b = connect_client(addr).await;
        let (kernel_b, _) = client_b.bind_kernel().await.unwrap();
        kernel_b.join_context(ctx_id, "conn-b").await.unwrap();

        let (value, found) = kernel_b.get_shell_var("SHARED").await.unwrap();
        assert!(
            found,
            "var set on connection A must be visible to connection B (durable L1)"
        );
        assert_eq!(
            value,
            Some(kaijutsu_client::ShellValue::String("from-a".into()))
        );
    });
}

/// A durable env var seeds every materialized shell, so `$VAR` expands inside an
/// interactive `execute`. Proves the L1 → materialized-shell seeding path that
/// replaced the cached per-connection kaish.
#[test]
fn test_shell_var_seeds_materialized_shell() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        kernel
            .set_shell_var(
                "SEEDED",
                &kaijutsu_client::ShellValue::String("visible".into()),
            )
            .await
            .unwrap();

        let mut rx = kernel.subscribe_output().await.unwrap();
        let exec_id = kernel.execute("echo $SEEDED").await.unwrap();
        let events = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            collect_output_events(&mut rx, exec_id),
        )
        .await
        .expect("timed out waiting for output events");

        let stdout: String = events
            .iter()
            .filter_map(|e| match e {
                kaijutsu_client::OutputEvent::Stdout { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            stdout.contains("visible"),
            "materialized shell should expand the durable env var, got: {:?}",
            stdout
        );
    });
}

// ============================================================================
// Per-client durable view state (docs/shared-state.md "Retiring KV")
// ============================================================================

/// `setLastContext` / `getClientView` round-trip over the real wire — the
/// typed replacement for the app's one production KV use
/// (`<client-id>.current_context`).
#[test]
fn test_client_view_round_trips_over_rpc() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let client_id = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            kernel.get_client_view(&client_id).await.unwrap(),
            None,
            "no view recorded yet"
        );

        let ctx_id = create_context(&kernel, "client-view-a").await.unwrap();
        kernel.set_last_context(&client_id, ctx_id).await.unwrap();

        assert_eq!(
            kernel.get_client_view(&client_id).await.unwrap(),
            Some(ctx_id),
            "view survives write→read over the wire"
        );
    });
}

/// A second `setLastContext` for the same client overwrites the first — one
/// row per installation, not a history of every context ever viewed.
#[test]
fn test_client_view_set_twice_returns_latest() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let client_id = uuid::Uuid::new_v4().to_string();
        let ctx_a = create_context(&kernel, "client-view-b").await.unwrap();
        let ctx_b = create_context(&kernel, "client-view-c").await.unwrap();

        kernel.set_last_context(&client_id, ctx_a).await.unwrap();
        kernel.set_last_context(&client_id, ctx_b).await.unwrap();

        assert_eq!(
            kernel.get_client_view(&client_id).await.unwrap(),
            Some(ctx_b),
            "second set overwrites the first"
        );
    });
}

/// Two client ids don't clobber each other's view — the whole point of
/// keying by client_id instead of a single global row (mirrors
/// `test_shell_var_shared_across_connections`'s isolation shape, but across
/// distinct client ids on ONE connection rather than distinct connections).
#[test]
fn test_client_view_is_namespaced_per_client() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let client_a = uuid::Uuid::new_v4().to_string();
        let client_b = uuid::Uuid::new_v4().to_string();
        let ctx_a = create_context(&kernel, "client-view-d").await.unwrap();
        let ctx_b = create_context(&kernel, "client-view-e").await.unwrap();

        kernel.set_last_context(&client_a, ctx_a).await.unwrap();
        kernel.set_last_context(&client_b, ctx_b).await.unwrap();

        assert_eq!(kernel.get_client_view(&client_a).await.unwrap(), Some(ctx_a));
        assert_eq!(kernel.get_client_view(&client_b).await.unwrap(), Some(ctx_b));
    });
}

// ============================================================================
// Time-well ring placement (docs/timewell.md)
// ============================================================================

/// `kj context promote|demote|pause|resume` over `executeKj` — the path the
/// app's and the tui's placement keys take — round-trip over the real wire,
/// and `listContexts` reflects the ladder as it steps: promoted →
/// unpromoted → demoted → latched → archived once confirmed, with
/// pause/resume independent of ring placement. The verbs run from a
/// steward context, because no seat places its own context.
#[test]
fn test_promote_demote_pause_round_trip_over_rpc() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let ctx = create_context(&kernel, "ring-rider").await.unwrap();
        let steward = create_context(&kernel, "steward").await.unwrap();

        let find = |contexts: &[kaijutsu_client::ContextInfo], id: kaijutsu_types::ContextId| {
            contexts.iter().find(|c| c.id == id).cloned()
        };
        let placement = |verb: &str, confirm: bool| {
            let mut argv = vec!["context".to_string(), verb.to_string(), ctx.to_hex()];
            if confirm {
                argv.push("--confirm".to_string());
            }
            argv
        };

        let mut pin = placement("promote", false);
        pin.extend(["--slot".to_string(), "7".to_string()]);
        let promoted = kernel.execute_kj_quiet(steward, &pin).await.unwrap();
        assert_eq!(promoted.exit_code, 0, "{}", promoted.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        let row = find(&contexts, ctx).expect("promoted context still listed");
        assert_eq!(row.pinned_slot, Some(7));
        assert_eq!(kernel.resolve_context_label("ring-rider").await.unwrap().unwrap().pinned_slot, Some(7));
        assert!(row.promoted_at.is_some());
        assert!(row.demoted_at.is_none());

        // promoted → unpromoted
        let stepped = kernel.execute_kj(steward, &placement("demote", false)).await.unwrap();
        assert_eq!(stepped.exit_code, 0, "{}", stepped.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        let row = find(&contexts, ctx).unwrap();
        assert!(row.promoted_at.is_none());
        assert_eq!(row.pinned_slot, None);
        assert!(row.demoted_at.is_none());
        assert!(!row.archived);

        // neither → demoted
        let stepped = kernel.execute_kj(steward, &placement("demote", false)).await.unwrap();
        assert_eq!(stepped.exit_code, 0, "{}", stepped.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        let row = find(&contexts, ctx).unwrap();
        assert!(row.demoted_at.is_some());
        assert!(!row.archived);

        // already demoted → the archiving step comes back as a latch with
        // its confirming command, and nothing is archived.
        let latched = kernel.execute_kj(steward, &placement("demote", false)).await.unwrap();
        let latch = latched.latch.expect("the archiving demote latches");
        assert_eq!(latch.command, "kj context demote");
        assert_eq!(latch.message, format!("kj context demote {} --confirm", ctx.to_hex()));
        let contexts = kernel.list_contexts().await.unwrap();
        assert!(!find(&contexts, ctx).unwrap().archived, "a latched demote archives nothing");

        let archived = kernel.execute_kj(steward, &placement("demote", true)).await.unwrap();
        assert_eq!(archived.exit_code, 0, "{}", archived.stderr);
        assert!(archived.latch.is_none());
        let contexts = kernel.list_contexts().await.unwrap();
        let row = find(&contexts, ctx).unwrap();
        assert!(row.archived, "the confirmed demote step archives the context");

        // A further demote fails loudly, not as a silent no-op.
        let past = kernel.execute_kj(steward, &placement("demote", true)).await.unwrap();
        assert_ne!(past.exit_code, 0);
        assert!(past.stderr.contains("cannot demote an archived context"), "{}", past.stderr);

        // Promote is the resurrection door: promoting the archived context
        // unarchives it and seats it in ring 0.
        let resurrected = kernel.execute_kj(steward, &placement("promote", false)).await.unwrap();
        assert_eq!(resurrected.exit_code, 0, "{}", resurrected.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        let row = find(&contexts, ctx).unwrap();
        assert!(!row.archived, "promote must resurrect an archived context");
        assert_eq!(row.pinned_slot, Some(0));
        assert!(row.promoted_at.is_some());
        assert!(row.demoted_at.is_none());

        // Pause/resume are independent of ring placement.
        let ctx2 = create_context(&kernel, "napper").await.unwrap();
        let paused = kernel.execute_kj(ctx2, &["context".to_string(), "pause".to_string(), ctx2.to_hex()]).await.unwrap();
        assert_eq!(paused.exit_code, 0, "{}", paused.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        assert!(find(&contexts, ctx2).unwrap().paused_at.is_some());
        let resumed = kernel.execute_kj(ctx2, &["context".to_string(), "resume".to_string(), ctx2.to_hex()]).await.unwrap();
        assert_eq!(resumed.exit_code, 0, "{}", resumed.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        assert!(find(&contexts, ctx2).unwrap().paused_at.is_none());
    });
}

/// The well's `a`: `kj context archive` over `executeKj` latches, the
/// confirmed run archives, and a retried confirmed run still succeeds.
#[test]
fn test_kj_context_archive_latches_then_archives_over_rpc() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;

        let ctx = create_context(&kernel, "solo-archive").await.unwrap();
        let steward = create_context(&kernel, "archive-steward").await.unwrap();
        let archive = |confirm: bool| {
            let mut argv = vec!["context".to_string(), "archive".to_string(), ctx.to_hex()];
            if confirm {
                argv.push("--confirm".to_string());
            }
            argv
        };

        let latched = kernel.execute_kj(ctx, &archive(false)).await.unwrap();
        let latch = latched.latch.expect("an unconfirmed archive latches");
        assert_eq!(latch.message, format!("kj context archive {} --confirm", ctx.to_hex()));
        let contexts = kernel.list_contexts().await.unwrap();
        assert!(!contexts.iter().find(|c| c.id == ctx).unwrap().archived, "a latch archives nothing");

        let archived = kernel.execute_kj(ctx, &archive(true)).await.unwrap();
        assert_eq!(archived.exit_code, 0, "{}", archived.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        assert!(contexts.iter().find(|c| c.id == ctx).unwrap().archived);

        // An archived context runs no new work, so the retry runs from
        // another context.
        let again = kernel.execute_kj(steward, &archive(true)).await.unwrap();
        assert_eq!(again.exit_code, 0, "{}", again.stderr);
        assert!(again.stdout.contains("already archived"), "{}", again.stdout);
    });
}

/// A person's keys on a coder card run the verbs from inside the card, whose
/// loadout lacks Operator. The connection's root character carries the console
/// privilege there: promote, the demote ladder, and a confirmed archive all
/// succeed (`docs/character.md`, "The console places contexts").
#[test]
fn test_the_human_places_and_archives_a_coder_card_from_inside_it() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;
        let verb = |verb: &str, ctx: kaijutsu_types::ContextId, confirm: bool| {
            let mut argv = vec!["context".to_string(), verb.to_string(), ctx.to_hex()];
            if confirm {
                argv.push("--confirm".to_string());
            }
            argv
        };

        let card = create_context_with_rc_dir(&kernel, "card", "actor").await.unwrap();
        for step in ["promote", "demote", "demote"] {
            let result = kernel.execute_kj(card, &verb(step, card, false)).await.unwrap();
            assert_eq!(result.exit_code, 0, "{step}: {}", result.stderr);
        }
        let latched = kernel.execute_kj(card, &verb("demote", card, false)).await.unwrap();
        assert!(latched.latch.is_some(), "the archiving step still latches: {}", latched.stderr);
        let archived = kernel.execute_kj(card, &verb("demote", card, true)).await.unwrap();
        assert_eq!(archived.exit_code, 0, "{}", archived.stderr);

        let other = create_context_with_rc_dir(&kernel, "other-card", "actor").await.unwrap();
        let archived = kernel.execute_kj(other, &verb("archive", other, true)).await.unwrap();
        assert_eq!(archived.exit_code, 0, "{}", archived.stderr);
        let contexts = kernel.list_contexts().await.unwrap();
        for id in [card, other] {
            assert!(contexts.iter().find(|c| c.id == id).unwrap().archived);
        }
    });
}

/// `setLastContext` only records the client's view: visiting a fresh,
/// demoted, or archived context never changes its ring placement.
#[test]
fn test_set_last_context_persists_view_and_never_auto_promotes() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;
        let client_id = uuid::Uuid::new_v4().to_string();

        let fresh = create_context(&kernel, "visit-stays-unplaced").await.unwrap();
        kernel.set_last_context(&client_id, fresh).await.unwrap();
        assert_eq!(kernel.get_client_view(&client_id).await.unwrap(), Some(fresh));
        let contexts = kernel.list_contexts().await.unwrap();
        let row = contexts.iter().find(|c| c.id == fresh).unwrap();
        assert!(row.promoted_at.is_none(), "a visit must not promote a fresh context");

        let demoted = create_context(&kernel, "stay-demoted").await.unwrap();
        let steward = create_context(&kernel, "steward").await.unwrap();
        let argv = ["context".to_string(), "demote".to_string(), demoted.to_hex()];
        let stepped = kernel.execute_kj(steward, &argv).await.unwrap();
        assert_eq!(stepped.exit_code, 0, "{}", stepped.stderr);
        kernel.set_last_context(&client_id, demoted).await.unwrap();
        assert_eq!(kernel.get_client_view(&client_id).await.unwrap(), Some(demoted));
        let contexts = kernel.list_contexts().await.unwrap();
        let row = contexts.iter().find(|c| c.id == demoted).unwrap();
        assert!(
            row.promoted_at.is_none(),
            "explicit demotion is sticky — a visit must not re-promote it"
        );

        // Archived is sticky too: visits never resurrect — only an explicit
        // promote opens the resurrection door.
        let buried = create_context(&kernel, "stay-buried").await.unwrap();
        let argv = ["context".to_string(), "archive".to_string(), buried.to_hex(), "--confirm".to_string()];
        let archived = kernel.execute_kj(buried, &argv).await.unwrap();
        assert_eq!(archived.exit_code, 0, "{}", archived.stderr);
        kernel.set_last_context(&client_id, buried).await.unwrap();
        assert_eq!(kernel.get_client_view(&client_id).await.unwrap(), Some(buried));
        let contexts = kernel.list_contexts().await.unwrap();
        let row = contexts.iter().find(|c| c.id == buried).unwrap();
        assert!(row.archived, "a visit must not resurrect an archived context");
        assert!(row.promoted_at.is_none());
    });
}

/// The active ring's hard cap (10 seats) is enforced over the real wire:
/// promoting an 11th context fails loudly, while `setLastContext` still
/// succeeds on the full ring because visits never promote.
#[test]
fn test_active_ring_cap_enforced_over_rpc() {
    run_local(|| async {
        let addr = start_server().await;
        let (_client, kernel) = setup_execute_context(addr).await;
        let steward = create_context(&kernel, "steward").await.unwrap();

        for i in 0..10 {
            let ctx = create_context(&kernel, &format!("cap-seat-{i}")).await.unwrap();
            let argv = ["context".to_string(), "promote".to_string(), ctx.to_hex()];
            let promoted = kernel.execute_kj(steward, &argv).await.unwrap();
            assert_eq!(promoted.exit_code, 0, "{}", promoted.stderr);
        }

        let overflow = create_context(&kernel, "cap-overflow").await.unwrap();
        let argv = ["context".to_string(), "promote".to_string(), overflow.to_hex()];
        let refused = kernel.execute_kj(steward, &argv).await.unwrap();
        assert_ne!(refused.exit_code, 0);
        assert!(refused.stderr.contains("active ring full"), "{}", refused.stderr);

        // Visiting never promotes, so a visit succeeds on a full ring and
        // leaves the context unplaced.
        let client_id = uuid::Uuid::new_v4().to_string();
        kernel
            .set_last_context(&client_id, overflow)
            .await
            .expect("set_last_context must succeed on a full ring: visits never promote");
        assert_eq!(kernel.get_client_view(&client_id).await.unwrap(), Some(overflow));
        let contexts = kernel.list_contexts().await.unwrap();
        let row = contexts.iter().find(|c| c.id == overflow).unwrap();
        assert!(
            row.promoted_at.is_none(),
            "a visit must not promote, full ring or not"
        );
    });
}

/// `getContextVersion` is the projected, oplog-free counterpart to
/// `getBlocks`'s `version` field — added so a caller that only needs
/// staleness/gap detection never has to fetch or decode anything it would
/// otherwise throw away. The two must never diverge: they both read
/// `DocumentEntry::version()` off the same `BlockStore` entry (`documents.version()` vs
/// `documents.query_versioned()`), so this equality assertion is the one that
/// would actually fail if a future change split them onto different sources
/// of truth. (Originally cross-checked against the now-deleted
/// `getContextSync`'s version field — 2026-08-15 wire flag day,
/// docs/change-feed.md — `get_blocks_versioned` is the surviving surface with
/// the same property.)
#[test]
fn test_get_context_version_matches_get_blocks_versioned() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "context-version-probe").await.unwrap();
        kernel
            .join_context(context_id, "context-version-test")
            .await
            .unwrap();

        let v0 = kernel.get_context_version(context_id).await.unwrap();
        let (_, blocks_v0) = kernel
            .get_blocks_versioned(context_id, &kaijutsu_types::BlockQuery::All)
            .await
            .unwrap();
        assert_eq!(
            v0, blocks_v0,
            "a fresh context's getContextVersion must match getBlocksVersioned's version field"
        );

        // A block-mutating op must bump the version, and both RPCs must
        // observe the same post-mutation value.
        let principal = client.whoami().await.unwrap().principal_id;
        kernel
            .author_block(&kaijutsu_client::AuthorBlock::text(
                context_id,
                principal,
                kaijutsu_types::Role::User,
                "context-version probe block",
            ))
            .await
            .unwrap();

        let v1 = kernel.get_context_version(context_id).await.unwrap();
        let (_, blocks_v1) = kernel
            .get_blocks_versioned(context_id, &kaijutsu_types::BlockQuery::All)
            .await
            .unwrap();
        assert!(
            v1 >= v0,
            "version must be monotonically non-decreasing across a block-mutating op: {v0} -> {v1}"
        );
        assert_eq!(
            v1, blocks_v1,
            "getContextVersion must still match getBlocksVersioned's version after a mutation \
             — the point of this test is that it would fail if the two diverged"
        );
    });
}

/// `getBlocks` answers with the version its blocks were read at
/// (docs/change-feed.md rules 23-25). A client joins a snapshot to the live
/// feed by discarding every buffered delivery at or below this number, so it
/// has to be the same counter the feed's events carry — `getContextVersion`
/// reads that counter, and this asserts the two agree before and after a
/// mutation. It also has to travel over the wire: the version is a new return
/// field, and an unread field is the failure mode this migration has already
/// been bitten by twice.
#[test]
fn test_get_blocks_returns_the_version_it_read_at() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "get-blocks-version").await.unwrap();
        kernel
            .join_context(context_id, "get-blocks-version-test")
            .await
            .unwrap();

        let (blocks0, v0) = kernel
            .get_blocks_versioned(context_id, &kaijutsu_types::BlockQuery::All)
            .await
            .unwrap();
        assert_eq!(
            v0,
            kernel.get_context_version(context_id).await.unwrap(),
            "getBlocks must report the same counter getContextVersion does"
        );

        let principal = client.whoami().await.unwrap().principal_id;
        kernel
            .author_block(&kaijutsu_client::AuthorBlock::text(
                context_id,
                principal,
                kaijutsu_types::Role::User,
                "a block that moves the version",
            ))
            .await
            .unwrap();

        let (blocks1, v1) = kernel
            .get_blocks_versioned(context_id, &kaijutsu_types::BlockQuery::All)
            .await
            .unwrap();
        assert!(
            v1 > v0,
            "authoring a block must move the version getBlocks reports: {v0} -> {v1}"
        );
        assert_eq!(
            blocks1.len(),
            blocks0.len() + 1,
            "the blocks and the version must describe the same instant"
        );
        assert_eq!(
            v1,
            kernel.get_context_version(context_id).await.unwrap(),
            "getBlocks and getContextVersion must not drift apart after a mutation"
        );
    });
}

/// ANSI ingest over the wire (docs/ansi-and-beyond.md).
///
/// A shell command that emits SGR must reach every client as a *clean* block
/// plus a span map plus a provenance tag — never as escape bytes in content.
/// This is the server-side half of the hook: `shell_execute`'s stdout path
/// strips before `edit_text_as` and lands the spans after it (an edit clears
/// spans, so the reverse order would silently lose them).
///
/// The plain-output half of the assertion is the fast path: the *command*
/// block, and any escape-free output, must stay exactly as they were —
/// no tag, no spans.
#[test]
fn test_shell_ansi_output_arrives_stripped_with_spans_on_the_wire() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "ansi-ingest").await.unwrap();
        kernel.join_context(context_id, "test-instance").await.unwrap();

        // A literal ESC byte in the code — the `[ OK ]`-in-green boot line.
        let cmd_block_id = kernel
            .shell_execute("echo \"[ \u{1b}[32mOK\u{1b}[0m ] booted\"", context_id, true)
            .await
            .expect("shell_execute");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let output = loop {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for shell output");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let blocks = kernel
                .get_blocks(context_id, &kaijutsu_types::BlockQuery::All)
                .await
                .expect("get_blocks");
            if let Some(b) = blocks.iter().find(|b| {
                b.kind == kaijutsu_types::BlockKind::ToolResult
                    && b.tool_call_id == Some(cmd_block_id)
                    && matches!(
                        b.status,
                        kaijutsu_types::Status::Done | kaijutsu_types::Status::Error
                    )
            }) {
                break b.clone();
            }
        };

        assert!(
            !output.content.contains('\u{1b}'),
            "escape bytes must never reach a client: {:?}",
            output.content
        );
        assert!(
            output.content.contains("[ OK ] booted"),
            "content must be the stripped projection: {:?}",
            output.content
        );
        assert!(
            !output.style_spans.is_empty(),
            "the green OK must arrive as a span, not a color code"
        );
        let tag = output
            .provenance
            .as_ref()
            .expect("a projected block must carry its provenance tag over the wire");
        assert_eq!(tag.transform, "ansi-strip");

        // Span offsets must address the content the client actually holds.
        let span = &output.style_spans[0];
        assert!(
            output.content.is_char_boundary(span.start as usize)
                && output.content.is_char_boundary(span.end as usize),
            "span {span:?} must land on char boundaries of {:?}",
            output.content
        );
        assert_eq!(&output.content[span.start as usize..span.end as usize], "OK");

        // Fast path: the command block never went through the transform.
        let blocks = kernel
            .get_blocks(context_id, &kaijutsu_types::BlockQuery::All)
            .await
            .expect("get_blocks");
        let cmd = blocks
            .iter()
            .find(|b| b.id == cmd_block_id)
            .expect("command block");
        assert!(cmd.style_spans.is_empty() && cmd.provenance.is_none());
    });
}

#[test]
fn test_local_task_teardown_keeps_the_runtime_entered() {
    struct RuntimeAtDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for RuntimeAtDrop {
        fn drop(&mut self) {
            self.0.store(tokio::runtime::Handle::try_current().is_ok(), std::sync::atomic::Ordering::SeqCst);
        }
    }
    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = entered.clone();
    run_local(move || async move {
        let (started, ready) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            let _guard = RuntimeAtDrop(observed);
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
    });
    assert!(entered.load(std::sync::atomic::Ordering::SeqCst), "task destructors need the runtime during LocalSet teardown");
}

/// A board topic is a document the board verbs own: `authorBlock` refuses to
/// add a block to one, so every post passes the board's authorization.
#[test]
fn author_block_refuses_a_board_topic_document() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "author-block-topic-probe").await.unwrap();
        kernel.join_context(context_id, "author-block-topic").await.unwrap();
        let argv: Vec<String> = ["board", "post", ".", "--title", "probe", "first post"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let posted = kernel.execute_kj_quiet(context_id, &argv).await.unwrap();
        assert_eq!(posted.exit_code, 0, "{}", posted.stderr);
        let topic = posted.data.as_ref().unwrap()["document_id"].as_str().unwrap().to_string();
        let topic = kaijutsu_types::ContextId::parse(&topic).unwrap();

        let principal = client.whoami().await.unwrap().principal_id;
        let err = kernel
            .author_block(&kaijutsu_client::AuthorBlock::text(
                topic,
                principal,
                kaijutsu_types::Role::User,
                "bypass",
            ))
            .await
            .expect_err("authorBlock must refuse a topic document");
        // A topic is not a context and has no lineage root, so the owner gate
        // refuses it first, in the words of a context that is not there.
        assert!(err.to_string().contains("context not found"), "{err}");
    });
}
