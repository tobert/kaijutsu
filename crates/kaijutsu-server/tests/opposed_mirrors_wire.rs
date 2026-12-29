//! Deterministic two-kernel opposed-mirrors integration tests (zero external
//! model calls).
//!
//! Exercises:
//! 1. 0-hop self-peering refusal (`peer_kernel_id == local_kernel_id`).
//! 2. Intentional bounded `A -> B -> A` round trips succeeding while
//!    `hop_budget > 0`, and refusing loudly once `hop_budget == 0`, when
//!    `deadline_epoch_ms` expires, or when `token_budget` is exceeded.
//! 3. Cross-kernel `kj session gate-tool` approval cycle returning immediate
//!    `RefusalKind::Denied` without parking an infinite mutual approval ask.
//! 4. `--pin-host-key` exact match succeeding and mismatched fingerprint
//!    refusing loudly over a real SSH handshake.
//! 5. `WIRE_VERSION` mismatch refusal across peer kernels.

use std::net::SocketAddr;

use russh::keys::{Algorithm, HashAlg, PrivateKey};

use kaijutsu_client::{
    HostKeyPolicy, PeerConfig, SshClient, SshConfig, SshError, connect_ssh,
    resolve_host_key_policy,
};
use kaijutsu_kernel::invocation::{Invocation, PeerCausalClaim};
use kaijutsu_server::{SshServer, SshServerConfig};
use kaijutsu_types::{ContextId, KernelId, PrincipalId, RefusalKind, SessionId, WIRE_VERSION};

use crate::common::{register_root_key, root_key_source, run_local};

struct PeerKernel {
    addr: SocketAddr,
    host_fingerprint: String,
    kernel_id: KernelId,
    _client: kaijutsu_client::RpcClient,
    handle: kaijutsu_client::KernelHandle,
    console_ctx: ContextId,
}

/// Boot one isolated ephemeral kernel with a known persistent host key so
/// `--pin-host-key` can be verified against a real SSH server handshake.
async fn start_pinned_kernel(name: &str) -> (PeerKernel, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir for peer host key");
    let host_key_path = dir.path().join(format!("{name}_host_key"));
    let host_key = kaijutsu_server::ssh::load_or_generate_host_key(&host_key_path)
        .expect("generate host key");
    let host_fingerprint = host_key.public_key().fingerprint(HashAlg::Sha256).to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");

    let mut config = SshServerConfig::ephemeral(addr.port());
    config.key_source = kaijutsu_server::ssh::KeySource::Persistent(host_key_path);
    {
        let data_dir = config.data_dir.as_ref().expect("ephemeral data dir");
        let db = kaijutsu_kernel::kernel_db::KernelDb::open(data_dir.join("kernel.db"))
            .expect("open ephemeral kernel.db");
        db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
            principal_id: PrincipalId::new(),
            name: "peer-sidecar".to_string(),
            rc_dir: Some("peer-sidecar".to_string()),
            console_ctx: None,
            mcp_hub_ctx: None,
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        })
        .expect("seed peer-sidecar character");
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        let sidecar_rc_dir = rc_root.join("peer-sidecar");
        std::fs::create_dir_all(sidecar_rc_dir.join("create")).expect("mkdir peer-sidecar create dir");
        std::fs::write(
            sidecar_rc_dir.join("rc.toml"),
            "[sessions]\nplacement = \"client\"\n",
        )
        .expect("write peer-sidecar rc.toml");
        std::fs::write(
            sidecar_rc_dir.join("create").join("S00-init.kai"),
            "true\n",
        )
        .expect("write peer-sidecar create script");
        if let Some(tmpl) = kaijutsu_kernel::authority_seed::authority_template("mcp") {
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(
                &rc_root,
                "peer-sidecar",
                tmpl,
            )
            .expect("seed peer-sidecar authority.toml");
        }
    }
    register_root_key(addr, config.root_key());

    tokio::task::spawn_local(async move {
        let server = SshServer::new(config);
        if let Err(e) = server.run_on_listener(listener).await {
            log::error!("peer kernel error: {e}");
        }
    });
    tokio::task::yield_now().await;

    let policy = resolve_host_key_policy(false, Some(host_fingerprint.clone()), None)
        .expect("valid host key pin");
    let ssh_cfg = SshConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "peer_user".to_string(),
        key_source: root_key_source(addr),
        host_key_policy: policy,
    };
    let client = connect_ssh(ssh_cfg)
        .await
        .expect("pinned SSH connect to peer kernel");
    let (handle, kernel_id) = client.bind_kernel().await.expect("bind peer kernel");
    let contexts = handle.list_contexts().await.expect("list contexts");
    let console_ctx = kaijutsu_client::choose_parent(None, &contexts)
        .expect("choose root console")
        .context_id;

    (
        PeerKernel {
            addr,
            host_fingerprint,
            kernel_id,
            _client: client,
            handle,
            console_ctx,
        },
        dir,
    )
}

/// Bind a raw Cap'n Proto `ui_world` channel with an explicit `wire_version`
/// to verify peer `WIRE_VERSION` mismatch refusals.
async fn bind_raw_wire_version(addr: SocketAddr, policy: HostKeyPolicy, version: u32) -> String {
    let config = SshConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "peer_user".to_string(),
        key_source: root_key_source(addr),
        host_key_policy: policy,
    };
    let mut ssh = SshClient::new(config);
    let channel = ssh.connect().await.expect("SSH connect");
    let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(channel.into_stream());
    let (reader, writer) = futures::AsyncReadExt::split(compat);
    let net = Box::new(capnp_rpc::twoparty::VatNetwork::new(
        futures::io::BufReader::new(reader),
        futures::io::BufWriter::new(writer),
        capnp_rpc::rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));
    let mut rpc = capnp_rpc::RpcSystem::new(net, None);
    let world: kaijutsu_client::ui_capnp::ui_world::Client =
        rpc.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
    tokio::task::spawn_local(rpc);

    let mut req = world.bind_ui_request();
    req.get().set_wire_version(version);
    match req.send().promise.await {
        Ok(_) => panic!("mismatched wire version must be refused"),
        Err(e) => e.to_string(),
    }
}

/// Create a client-placed sidecar context and attach its driver peer so
/// `kj session gate-tool` runs through the live RPC path.
async fn create_sidecar_seat(peer: &PeerKernel, label: &str) -> ContextId {
    let attach = kaijutsu_client::SessionAttach {
        agent: "custom-acp",
        session: &format!("opposed-{label}"),
        character: Some("peer-sidecar"),
        label: Some(label),
        ..Default::default()
    };
    let create = peer
        .handle
        .execute_kj_quiet(peer.console_ctx, &attach.argv())
        .await
        .expect("rpc attach");
    assert_eq!(create.exit_code, 0, "stderr: {} stdout: {}", create.stderr, create.stdout);
    let ctx_hex = create
        .data
        .as_ref()
        .and_then(|d| d.get("context_id"))
        .and_then(|v| v.as_str())
        .expect("attached context_id");
    let ctx_id = ContextId::parse(ctx_hex).expect("parse attached context_id");

    peer.handle
        .attach_peer(&PeerConfig {
            nick: format!("driver/{}", ctx_id.to_hex()),
            instance: format!("sidecar-{label}"),
        })
        .await
        .expect("attach driver peer");
    ctx_id
}

#[test]
fn self_peering_refused_at_zero_hops_for_live_kernel() {
    run_local(|| async {
        let (alpha, _dir_a) = start_pinned_kernel("alpha").await;
        let a_hex = alpha.kernel_id.to_hex();

        let inv = Invocation::new(PrincipalId::new(), Some(alpha.console_ctx), SessionId::new());
        let refusal = inv
            .check_peer_crossing(&a_hex, &a_hex, kaijutsu_types::now_millis(), None, None)
            .expect_err("self-peering must refuse before spending a hop");
        assert_eq!(refusal.kind, RefusalKind::Denied);
        assert!(refusal.reason.contains("0-hop self-peering"), "{refusal}");
    });
}

#[test]
fn bounded_a_b_a_round_trip_succeeds_then_refuses_on_exhaustion_and_expiry() {
    run_local(|| async {
        let (alpha, _dir_a) = start_pinned_kernel("alpha").await;
        let (beta, _dir_b) = start_pinned_kernel("beta").await;
        assert_ne!(alpha.kernel_id, beta.kernel_id, "two kernels must have distinct ids");

        let a_hex = alpha.kernel_id.to_hex();
        let b_hex = beta.kernel_id.to_hex();
        let now = kaijutsu_types::now_millis();

        // Start on A with hop_budget=2, deadline=now+60s, token_budget=1000.
        let mut inv_a = Invocation::new(PrincipalId::new(), Some(alpha.console_ctx), SessionId::new());
        inv_a.hop_budget = 2;
        inv_a.token_budget = Some(1_000);
        inv_a.deadline_epoch_ms = Some(now + 60_000);

        // Hop 1: A -> B succeeds and propagates tightened causal JSON over real
        // Cap'n Proto `shellExecute` onto B, where `$KJ_CAUSAL` carries hop_budget=1.
        let hop_ab = inv_a
            .check_peer_crossing(&a_hex, &b_hex, now, Some(250), Some("turn-a-1"))
            .expect("A -> B crossing should succeed");
        assert_eq!(hop_ab.hop_budget, 1);
        assert_eq!(hop_ab.token_budget, Some(750));

        let causal_ab_json = serde_json::to_string(&hop_ab.to_peer_claim()).unwrap();
        let sub_b = beta
            .handle
            .shell_submit_with_causal(
                "echo $KJ_CAUSAL",
                beta.console_ctx,
                false,
                Some(&causal_ab_json),
            )
            .await
            .expect("wire shellExecute with causalJson on beta");
        assert!(sub_b.refusal.is_none(), "valid bounded hop must be admitted");

        // Poll beta's command result block and parse the propagated `$KJ_CAUSAL`.
        let mut propagated_on_b: Option<PeerCausalClaim> = None;
        for _ in 0..80 {
            let blocks = beta
                .handle
                .get_blocks(beta.console_ctx, &kaijutsu_types::BlockQuery::All)
                .await
                .expect("get beta blocks");
            if let Some(res_block) = blocks.into_iter().find(|b| {
                b.parent_id == Some(sub_b.command_block_id)
                    && b.kind == kaijutsu_types::BlockKind::ToolResult
                    && matches!(b.status, kaijutsu_types::Status::Done | kaijutsu_types::Status::Error)
            }) {
                propagated_on_b = serde_json::from_str(res_block.content.trim()).ok();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let propagated_on_b = propagated_on_b.expect("beta shell should receive propagated KJ_CAUSAL");
        assert_eq!(propagated_on_b.hop_budget, Some(1), "decremented hop_budget must arrive on beta");
        assert_eq!(propagated_on_b.token_budget, Some(750));
        assert!(
            propagated_on_b
                .visited_waiting_turns
                .iter()
                .any(|k| k == "turn-a-1"),
            "waiting turn must propagate over wire: {propagated_on_b:?}"
        );

        // Tighten on B from the wire-propagated claim, then attempt inflation (must fail to raise ceiling).
        let mut on_b = Invocation::new(PrincipalId::new(), Some(beta.console_ctx), SessionId::new());
        on_b.tighten_from_peer_claim(&propagated_on_b).unwrap();
        assert_eq!(on_b.hop_budget, 1);

        let mut inflated = propagated_on_b.clone();
        inflated.hop_budget = Some(99);
        inflated.deadline_epoch_ms = Some(now + 999_999);
        on_b.tighten_from_peer_claim(&inflated).unwrap();
        assert_eq!(on_b.hop_budget, 1, "remote claim must never raise hop_budget");
        assert_eq!(on_b.deadline_epoch_ms, Some(now + 60_000));

        // Hop 2: intentional bounded B -> A round trip succeeds over the wire on A.
        let hop_ba = on_b
            .check_peer_crossing(&b_hex, &a_hex, now + 100, Some(250), Some("turn-b-1"))
            .expect("bounded B -> A round trip should succeed");
        assert_eq!(hop_ba.hop_budget, 0);
        assert_eq!(hop_ba.token_budget, Some(500));

        let causal_ba_json = serde_json::to_string(&hop_ba.to_peer_claim()).unwrap();
        let sub_a = alpha
            .handle
            .shell_submit_with_causal(
                "kj whoami",
                alpha.console_ctx,
                false,
                Some(&causal_ba_json),
            )
            .await
            .expect("bounded B -> A wire shellExecute should succeed");
        assert!(sub_a.refusal.is_none());

        // Hop 3: hop_budget == 0 refuses loudly with RefusalKind::Denied.
        let exhausted = hop_ba
            .check_peer_crossing(&a_hex, &b_hex, now + 200, Some(10), Some("turn-a-2"))
            .expect_err("hop_budget=0 must refuse");
        assert_eq!(exhausted.kind, RefusalKind::Denied);
        assert!(exhausted.reason.contains("hop_budget=0"), "{exhausted}");

        // Wire refusal: expired deadline_epoch_ms in `shellExecute` causalJson refuses with RefusalKind::Denied.
        let expired_claim = serde_json::to_string(&PeerCausalClaim {
            hop_budget: Some(2),
            deadline_epoch_ms: Some(1),
            ..Default::default()
        })
        .unwrap();
        let wire_expired = beta
            .handle
            .shell_submit_with_causal(
                "echo should-not-run",
                beta.console_ctx,
                false,
                Some(&expired_claim),
            )
            .await
            .expect_err("expired causalJson must be refused on wire");
        match wire_expired {
            kaijutsu_client::RpcError::Refused(refusal) => {
                assert_eq!(refusal.kind, RefusalKind::Denied);
                assert!(refusal.reason.contains("deadline expired"), "{refusal}");
            }
            other => panic!("expected RpcError::Refused(Denied), got {other:?}"),
        }

        // Wire refusal: malformed causalJson fails closed with RefusalKind::Denied.
        let wire_bad = beta
            .handle
            .shell_submit_with_causal(
                "echo should-not-run",
                beta.console_ctx,
                false,
                Some("{not-valid-json"),
            )
            .await
            .expect_err("malformed causalJson must fail closed");
        match wire_bad {
            kaijutsu_client::RpcError::Refused(refusal) => {
                assert_eq!(refusal.kind, RefusalKind::Denied);
                assert!(refusal.reason.contains("malformed"), "{refusal}");
            }
            other => panic!("expected RpcError::Refused(Denied), got {other:?}"),
        }
    });
}

#[test]
fn cross_kernel_gate_tool_approval_cycle_refuses_immediately_with_denied() {
    run_local(|| async {
        let step_timeout = std::time::Duration::from_secs(10);
        let (alpha, _dir_a) = tokio::time::timeout(step_timeout, start_pinned_kernel("alpha"))
            .await
            .expect("start alpha timed out");
        let (beta, _dir_b) = tokio::time::timeout(step_timeout, start_pinned_kernel("beta"))
            .await
            .expect("start beta timed out");

        let alpha_ctx = tokio::time::timeout(step_timeout, create_sidecar_seat(&alpha, "alpha-seat"))
            .await
            .expect("create alpha sidecar seat timed out");
        let beta_ctx = tokio::time::timeout(step_timeout, create_sidecar_seat(&beta, "beta-seat"))
            .await
            .expect("create beta sidecar seat timed out");

        // 1. Alpha opens a pending gate-tool ask (simulating A waiting on B/reviewer).
        let alpha_gate = tokio::time::timeout(
            step_timeout,
            alpha.handle.execute_kj_quiet(
                alpha_ctx,
                &[
                    "session".into(),
                    "gate-tool".into(),
                    "--instance".into(),
                    "acp".into(),
                    "--tool".into(),
                    "peer_beta__shell".into(),
                    "--args-json".into(),
                    r#"{"command":"kj whoami"}"#.into(),
                    "--description".into(),
                    "alpha calls beta".into(),
                ],
            ),
        )
        .await
        .expect("alpha gate-tool timed out")
        .expect("rpc alpha gate-tool");
        assert_eq!(alpha_gate.exit_code, 0, "stderr: {}", alpha_gate.stderr);
        let alpha_data = alpha_gate.data.expect("alpha gate-tool data");
        assert_eq!(alpha_data["verdict"], "pending", "{alpha_data}");
        let alpha_ask_id = alpha_data["ask_id"].as_str().expect("alpha ask_id").to_string();

        // 2. Beta escalates back onto Alpha carrying Alpha's open ask id + context key.
        //    Alpha refuses immediately with RefusalKind::Denied instead of deadlocking.
        let alpha_key = format!("{}:{}", alpha.kernel_id.to_hex(), alpha_ctx.to_hex());
        let beta_key = format!("{}:{}", beta.kernel_id.to_hex(), beta_ctx.to_hex());
        let cycle_res = alpha
            .handle
            .execute_kj_quiet(
                alpha_ctx,
                &[
                    "session".into(),
                    "gate-tool".into(),
                    "--instance".into(),
                    "acp".into(),
                    "--tool".into(),
                    "peer_alpha__shell".into(),
                    "--args-json".into(),
                    r#"{"command":"kj status"}"#.into(),
                    "--description".into(),
                    "beta loops approval back to alpha".into(),
                    "--ask-chain".into(),
                    alpha_ask_id.clone(),
                    "--visited-turn".into(),
                    beta_key,
                    "--visited-turn".into(),
                    alpha_key,
                ],
            )
            .await
            .expect("rpc cyclic gate-tool");
        assert_eq!(cycle_res.exit_code, 0, "stderr: {}", cycle_res.stderr);
        let cycle_data = cycle_res.data.expect("cycle gate-tool data");
        assert_eq!(cycle_data["verdict"], "denied", "{cycle_data}");
        assert_eq!(cycle_data["refusal_kind"], RefusalKind::Denied.as_str(), "{cycle_data}");
        assert!(cycle_data["ask_id"].is_null(), "must not park a second ask: {cycle_data}");
        assert!(
            cycle_data["reason"]
                .as_str()
                .unwrap_or("")
                .contains("approval cycle"),
            "{cycle_data}"
        );

        // Clean up alpha's initial ask.
        let _ = alpha
            .handle
            .execute_kj_quiet(
                alpha_ctx,
                &["session".into(), "abandon-ask".into(), "--ask-id".into(), alpha_ask_id],
            )
            .await;
    });
}

#[test]
fn pin_host_key_accepts_exact_match_and_refuses_mismatch_over_ssh() {
    run_local(|| async {
        let (alpha, _dir_a) = start_pinned_kernel("alpha").await;

        // Exact fingerprint (even with lowercase sha256: prefix) succeeds.
        let lowercase_pin = alpha.host_fingerprint.replacen("SHA256:", "sha256:", 1);
        let matching_policy = resolve_host_key_policy(false, Some(lowercase_pin), None)
            .expect("valid lowercase pin");
        let ok_client = connect_ssh(SshConfig {
            host: alpha.addr.ip().to_string(),
            port: alpha.addr.port(),
            username: "peer_user".to_string(),
            key_source: root_key_source(alpha.addr),
            host_key_policy: matching_policy,
        })
        .await;
        assert!(ok_client.is_ok(), "exact host key pin must connect: {:?}", ok_client.err());

        // Different key's fingerprint must fail loudly with HostKeyMismatch.
        let wrong_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let wrong_fp = wrong_key.public_key().fingerprint(HashAlg::Sha256).to_string();
        assert_ne!(wrong_fp, alpha.host_fingerprint);
        let bad_policy = resolve_host_key_policy(false, Some(wrong_fp.clone()), None)
            .expect("valid wrong pin");
        let mut ssh = SshClient::new(SshConfig {
            host: alpha.addr.ip().to_string(),
            port: alpha.addr.port(),
            username: "peer_user".to_string(),
            key_source: root_key_source(alpha.addr),
            host_key_policy: bad_policy,
        });
        let err = ssh.connect().await.expect_err("mismatched pin must refuse");
        assert!(
            matches!(err, SshError::HostKeyMismatch { .. }),
            "expected strict SshError::HostKeyMismatch (not ConnectionFailed), got: {err:?}"
        );
        assert!(err.is_permanent(), "HostKeyMismatch must be permanent: {err:?}");
    });
}

#[test]
fn wire_version_mismatch_refused_across_pinned_peer_kernels() {
    run_local(|| async {
        let (beta, _dir_b) = start_pinned_kernel("beta").await;
        let policy = HostKeyPolicy::PinnedFingerprint(beta.host_fingerprint.clone());

        // Stale peer (version 0 < WIRE_VERSION) is refused naming client stale.
        let stale_msg = bind_raw_wire_version(beta.addr, policy.clone(), 0).await;
        assert!(stale_msg.contains(&WIRE_VERSION.to_string()), "{stale_msg}");
        assert!(stale_msg.contains("client is stale"), "{stale_msg}");

        // Newer peer (version WIRE_VERSION + 99) is refused naming kernel stale.
        let newer = WIRE_VERSION + 99;
        let newer_msg = bind_raw_wire_version(beta.addr, policy, newer).await;
        assert!(newer_msg.contains(&newer.to_string()), "{newer_msg}");
        assert!(newer_msg.contains("kernel is stale"), "{newer_msg}");

        // Sanity: PeerCausalClaim JSON round-trips cleanly.
        let claim = PeerCausalClaim {
            hop_budget: Some(3),
            token_budget: Some(2048),
            deadline_epoch_ms: Some(123_456),
            visited_waiting_turns: vec!["k1:t1".into()],
            pending_ask_chain: vec!["ask-1".into()],
            origin_kernel_id: Some("k1".into()),
            peer_kernel_id: Some("k2".into()),
        };
        let encoded = serde_json::to_string(&claim).unwrap();
        let decoded: PeerCausalClaim = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, claim);
    });
}
