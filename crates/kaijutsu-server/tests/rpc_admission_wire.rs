//! Regression tests for Wave 1B RPC admission (`RpcGate` T0-T5) and SSH
//! subsystem deviations S4 (`kaijutsu-share`).
//!
//! Each test exercises the real SSH/Cap'n Proto wire with host exec disabled.
//! Deviations owned by Wave 1A (S2, S3, #19 editor pre-edit, #21 raw VFS
//! writes) are covered on `wave1-1a`.

use crate::common;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{PERFORMER, run_local, seed_context};
use kaijutsu_client::{
    KernelHandle, KeySource, MidiExchangeSlot, RpcClient, SshClient, SshConfig, block_events_channel,
};
use kaijutsu_kernel::drift::DriftOrigin;
use kaijutsu_kernel::kernel_db::{BackendRow, CharacterModelRow, CharacterRow, ContextRow};
use kaijutsu_kernel::mcp::{Capability, ContextToolBinding};
use kaijutsu_kernel::runtime::console_assist::{HumanOrigin, ensure_child};
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{
    BackendId, BlockId, BlockKind, ContextId, ContextState, DriftKind, PrincipalId, Role,
    SSH_SHARE_SUBSYSTEM, Status, now_millis,
};
use russh::keys::{Algorithm, PrivateKey};

struct Rig {
    addr: SocketAddr,
    server: SharedKernel,
    auth_path: PathBuf,
    db_path: PathBuf,
    root: Arc<PrivateKey>,
    owner: PrincipalId,
    performer: PrincipalId,
    console: ContextId,
    clients: std::cell::RefCell<Vec<RpcClient>>,
}

impl Rig {
    async fn new() -> Rig {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port());
        let auth_path = config.auth_db_path.clone().expect("ephemeral auth db");
        let db_path = config.data_dir.as_ref().expect("ephemeral data_dir").join("kernel.db");
        let root = config.root_key();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let server = rx.await.unwrap();
        let (owner, performer, console) = {
            let db = server.kernel_db.lock();
            let owner = db.get_character_by_name(SshServerConfig::EPHEMERAL_ROOT).unwrap().unwrap().principal_id;
            let performer = db.get_character_by_name(PERFORMER).unwrap().unwrap().principal_id;
            let console = match db.root_console(owner).unwrap() {
                Some(id) => id,
                None => {
                    let ws = db.get_or_create_default_workspace(owner).unwrap();
                    let id = ContextId::new();
                    db.insert_context_with_document(
                        &ContextRow {
                            context_id: id,
                            label: Some("console".into()),
                            system_prompt: None,
                            context_state: ContextState::Live,
                            created_at: now_millis() as i64,
                            created_by: owner,
                            forked_from: None,
                            fork_kind: None,
                            archived_at: None,
                            workspace_id: None,
                            preset_id: None,
                            concluded_at: None,
                            last_activity_at: None,
                            promoted_at: None,
                            pinned_slot: None,
                            demoted_at: None,
                            paused_at: None,
                            origin_host: None,
                            performer: None,
                            supervisor_ctx: None,
                            persona: None,
                            board_id: None,
                        },
                        ws,
                    )
                    .unwrap();
                    db.write_context_character(id, owner, None, None).unwrap();
                    db.set_character_root_ctx(owner, Some(id)).unwrap();
                    id
                }
            };
            (owner, performer, console)
        };
        if !server.documents.contains(console) {
            let _ = server.documents.create_document(console, kaijutsu_kernel::DocumentKind::Conversation, None);
        }
        server.kernel.drift().write().register(console, Some("console"), None, owner).ok();
        Rig {
            addr,
            server,
            auth_path,
            db_path,
            root,
            owner,
            performer,
            console,
            clients: Default::default(),
        }
    }

    fn key(&self, principal: PrincipalId, role: KeyRole) -> (Arc<PrivateKey>, String) {
        let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let auth = AuthDb::open(&self.auth_path).unwrap();
        let fp = auth.add_key_with_role(principal, key.public_key(), Some("fixture"), role).unwrap();
        (key, fp)
    }

    fn character(&self, name: &str) -> PrincipalId {
        let id = PrincipalId::new();
        self.server.kernel_db.lock().insert_character(&CharacterRow {
            rc_dir: Some("actor".into()),
            console_ctx: None,
            mcp_hub_ctx: None,
            principal_id: id,
            name: name.into(),
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        }).unwrap();
        id
    }

    async fn session(&self, key: Arc<PrivateKey>) -> KernelHandle {
        let mut ssh = SshClient::new(SshConfig {
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            username: "fixture".into(),
            key_source: KeySource::InMemory(key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let channel = ssh.connect().await.expect("SSH connect");
        let mut client = RpcClient::new(channel.into_stream()).await.expect("RPC client");
        client.retain_ssh_session(ssh);
        let (handle, _) = client.bind_kernel().await.expect("bind kernel");
        self.clients.borrow_mut().push(client);
        handle
    }

    fn assist_context(&self) -> (ContextId, String) {
        let backend = self.server.kernel_db.lock().upsert_backend(&BackendRow {
            backend_id: BackendId::new(),
            name: "mock".into(),
            kind: "mock".into(),
            base_url: None,
            api_key_env: None,
            api_key_file: None,
            key_optional: true,
            request_timeout_secs: None,
            idle_timeout_secs: None,
            max_concurrent: None,
            created_at: 0,
            created_by: PrincipalId::system(),
        }).unwrap();
        let model = CharacterModelRow {
            principal_id: PrincipalId::new(),
            backend_id: backend.backend_id,
            model: "mock-model".into(),
            max_tokens: Some(4096),
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
            decide: None,
            preview_kib: None,
            verbosity: None,
            reasoning_summary: None,
            context_cap: None,
            replay_phase: None,
        };
        let assist = ensure_child(
            &self.server.kernel,
            &HumanOrigin::from_verified_user_key(self.owner),
            self.console,
            model,
        )
        .expect("ensure assist child");
        let label = self
            .server
            .kernel_db
            .lock()
            .get_context(assist)
            .unwrap()
            .unwrap()
            .label
            .expect("assist label");
        (assist, label)
    }

    async fn seed_ctx(&self, label: &str) -> ContextId {
        seed_context(&self.server, self.owner, label).await.unwrap()
    }

    async fn seed_block(&self, ctx: ContextId, text: &str) -> BlockId {
        self.server
            .documents
            .insert_block_as(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                text.to_string(),
                Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(self.owner),
            )
            .unwrap()
    }

    async fn set_binding(&self, ctx: ContextId, binding: ContextToolBinding) {
        self.server.kernel.broker().set_binding(ctx, binding).await.unwrap();
    }
}

/// Deviations #1, #3, #4, #5, #6, #7: private assist contexts must fail closed
/// (opaque "not found" / `found=false`) across T1 read and join RPCs for any
/// caller other than the owner's `user` key.
#[test]
fn t1_private_assist_contexts_are_concealed_across_read_and_join_rpcs() {
    run_local(|| async {
        let rig = Rig::new().await;
        let (assist, assist_label) = rig.assist_context();
        let owner_handle = rig.session(rig.root.clone()).await;
        let other = rig.character("other");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;

        // Owner still sees their own assist context.
        assert!(owner_handle.resolve_context_label(&assist_label).await.unwrap().is_some());

        // #1 resolveContextLabel
        assert!(
            other_handle.resolve_context_label(&assist_label).await.unwrap().is_none(),
            "#1: resolveContextLabel leaked private assist context"
        );
        // #3 turnInFlight
        assert!(
            other_handle.turn_in_flight(assist).await.is_err(),
            "#3: turnInFlight leaked private assist turn state"
        );
        // #4 getContextCwd
        assert!(
            other_handle.get_context_cwd(assist).await.is_err(),
            "#4: getContextCwd leaked private assist cwd"
        );
        // #5 getInputState
        assert!(
            other_handle.get_input_state(assist).await.is_err(),
            "#5: getInputState leaked private assist existence/version"
        );
        // #6 getKjCommandCatalog
        assert!(
            other_handle.get_kj_command_catalog(assist).await.is_err(),
            "#6: getKjCommandCatalog leaked private assist existence"
        );
        // #7 joinContext
        assert!(
            other_handle.join_context(assist, "probe").await.is_err(),
            "#7: joinContext admitted a non-owner to a private assist context"
        );
    });
}

/// Deviation #2: subscribing to block events as a non-user, non-audio key must
/// never register that connection in `MidiExchangeRegistry`.
#[test]
fn t5_subscribe_blocks_filtered_does_not_enroll_non_rig_in_midi_exchange() {
    run_local(|| async {
        let rig = Rig::new().await;
        let other = rig.character("listener");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let handle = rig.session(other_key).await;
        let slot = MidiExchangeSlot::new();
        let (callback, _events) = block_events_channel(32, slot);
        handle
            .subscribe_blocks_filtered(callback, &Default::default(), "listen-only")
            .await
            .unwrap();
        // Give the server task a moment to process the subscription RPC.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            rig.server.kernel.midi_exchange().is_empty(),
            "#2: passive non-rig subscriber was registered in MidiExchangeRegistry"
        );
    });
}

/// Deviation #8: `getToolSchemas` requires a joined context the caller is
/// authorized for (no throwaway UUID allocation, no unauthorized access).
#[test]
fn t2_get_tool_schemas_requires_joined_authorized_context() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("schemas-target").await;
        let other = rig.character("snooper");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;

        assert!(
            other_handle.get_tool_schemas().await.is_err(),
            "#8: unjoined getToolSchemas succeeded instead of failing closed"
        );
        other_handle.join_context(ctx, "snoop").await.unwrap();
        assert!(
            other_handle.get_tool_schemas().await.is_err(),
            "#8: non-owner getToolSchemas succeeded on another context"
        );
    });
}

/// Deviation #9: `setLastContext` and `getClientView` are scoped per
/// authenticated principal so one principal cannot read or overwrite another's
/// saved client window state.
#[test]
fn t0_client_view_is_scoped_per_principal() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx_owner = rig.seed_ctx("owner-view").await;
        let ctx_other = rig.seed_ctx("other-view").await;
        let other = rig.character("viewer");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);

        let owner_handle = rig.session(rig.root.clone()).await;
        let other_handle = rig.session(other_key).await;

        owner_handle.set_last_context("shared-client-id", ctx_owner).await.unwrap();
        assert_eq!(
            other_handle.get_client_view("shared-client-id").await.unwrap(),
            None,
            "#9: another principal read owner's client view"
        );
        other_handle.set_last_context("shared-client-id", ctx_other).await.unwrap();
        assert_eq!(
            owner_handle.get_client_view("shared-client-id").await.unwrap(),
            Some(ctx_owner),
            "#9: another principal overwrote owner's client view"
        );
        assert_eq!(
            other_handle.get_client_view("shared-client-id").await.unwrap(),
            Some(ctx_other)
        );
    });
}

/// Deviation #10: `driftQueue` and `driftCancel` enforce per-target
/// authorization and private concealment, while keeping recipient consumption
/// working for `kaijutsu-mcp` (own-seat performer and owner user key).
#[test]
fn t2_drift_queue_and_cancel_are_authorized_per_target() {
    run_local(|| async {
        let rig = Rig::new().await;
        let target_ctx = rig.seed_ctx("drift-target").await;
        let (assist_ctx, _) = rig.assist_context();
        let bystander = rig.character("bystander");
        let (bystander_key, _) = rig.key(bystander, KeyRole::Unknown);
        let (seat_key, _) = rig.key(rig.performer, KeyRole::Unknown);

        let owner_handle = rig.session(rig.root.clone()).await;
        let seat_handle = rig.session(seat_key).await;
        let bystander_handle = rig.session(bystander_key).await;

        let id_normal = rig.server.kernel.drift().write().stage(
            DriftOrigin::Context(rig.console),
            target_ctx,
            "secret-for-performer".to_string(),
            None,
            DriftKind::Push,
            rig.owner,
        ).unwrap();
        let id_private = rig.server.kernel.drift().write().stage(
            DriftOrigin::Context(rig.console),
            assist_ctx,
            "private-assist-drift".to_string(),
            None,
            DriftKind::Push,
            rig.owner,
        ).unwrap();

        // Bystander sees neither row and cannot cancel either.
        let bystander_queue = bystander_handle.drift_queue().await.unwrap();
        assert!(
            bystander_queue.is_empty(),
            "#10: bystander saw staged drifts: {bystander_queue:?}"
        );
        assert!(
            !bystander_handle.drift_cancel(id_normal).await.unwrap(),
            "#10: bystander cancelled another context's staged drift"
        );
        assert!(
            !bystander_handle.drift_cancel(id_private).await.unwrap(),
            "#10: bystander cancelled a private assist staged drift"
        );

        // Recipient seat (kaijutsu-mcp pattern) sees and consumes its own row,
        // never the private assist row.
        let seat_queue = seat_handle.drift_queue().await.unwrap();
        assert_eq!(seat_queue.len(), 1, "seat should see only its own drift: {seat_queue:?}");
        assert_eq!(seat_queue[0].id, id_normal);
        assert!(seat_handle.drift_cancel(id_normal).await.unwrap());

        // Owner sees and can cancel the private assist drift.
        let owner_queue = owner_handle.drift_queue().await.unwrap();
        assert_eq!(owner_queue.len(), 1);
        assert_eq!(owner_queue[0].id, id_private);
        assert!(owner_handle.drift_cancel(id_private).await.unwrap());
    });
}

/// Deviation #11: non-quiet `executeKj` must enforce `check_shell_facade`.
#[test]
fn t2_execute_kj_non_quiet_checks_shell_facade() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("kj-no-shell").await;
        rig.set_binding(ctx, ContextToolBinding::default()).await;
        let owner_handle = rig.session(rig.root.clone()).await;

        let outcome = owner_handle
            .execute_kj(ctx, &["context".into(), "list".into()])
            .await;
        assert!(
            outcome.is_err(),
            "#11: non-quiet executeKj bypassed missing shell facade: {outcome:?}"
        );
    });
}

/// Deviations #12, #13, #14, #15: `completeBlock`, `setBlockExcluded`,
/// `moveBlock`, and `setContextCwd` must refuse callers who neither own nor
/// perform the target context.
#[test]
fn t2_block_and_cwd_mutations_refuse_unauthorized_callers() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("guarded-ctx").await;
        let b1 = rig.seed_block(ctx, "first").await;
        let b2 = rig.seed_block(ctx, "second").await;
        let other = rig.character("attacker");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;

        // #12 completeBlock
        assert!(
            other_handle.complete_block(ctx, &b1, Status::Error, true, Some(42)).await.is_err(),
            "#12: unauthorized caller mutated block status/exit_code"
        );
        // #13 setBlockExcluded
        assert!(
            other_handle.set_block_excluded(ctx, &b1, true).await.is_err(),
            "#13: unauthorized caller excluded a block"
        );
        // #14 moveBlock
        assert!(
            other_handle.move_block(ctx, &b2, None).await.is_err(),
            "#14: unauthorized caller moved a block"
        );
        // #15 setContextCwd
        assert!(
            other_handle.set_context_cwd(ctx, "/tmp").await.is_err(),
            "#15: unauthorized caller overwrote context cwd"
        );
    });
}

/// Deviation #16: `commitCapture` requires owning/performing the target context
/// in addition to `commit_capture` facade.
#[test]
fn t2_commit_capture_refuses_unauthorized_caller() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("capture-ctx").await;
        let mut binding = ContextToolBinding::default();
        binding.grant(Capability::Facade("commit_capture".into()));
        rig.set_binding(ctx, binding).await;

        let other = rig.character("spoofer");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;

        let res = other_handle
            .commit_capture(ctx, kaijutsu_audio::MIDI_CAPTURE_MIME, &[])
            .await;
        let err = res.expect_err("#16: unauthorized caller passed commitCapture gate").to_string();
        assert!(
            !err.contains("beat scheduler"),
            "#16: request reached the beat scheduler instead of being refused at admission: {err}"
        );
    });
}

/// Deviation #17: `prompt` must check `submit_input` facade before submitting.
#[test]
fn t3_prompt_checks_submit_input_facade() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("prompt-no-facade").await;
        rig.set_binding(ctx, ContextToolBinding::default()).await;
        let owner_handle = rig.session(rig.root.clone()).await;

        let res = owner_handle.prompt("hello", ctx).await;
        assert!(
            res.is_err(),
            "#17: prompt bypassed missing submit_input facade: {res:?}"
        );
    });
}

/// Deviation #18: `replExec` must enforce `check_shell_facade` on the running
/// context before executing statements.
#[test]
fn t3_repl_exec_checks_shell_facade() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("repl-no-shell").await;
        let owner_handle = rig.session(rig.root.clone()).await;
        let attached = owner_handle.repl_attach(ctx, "test").await.unwrap();

        rig.set_binding(ctx, ContextToolBinding::default()).await;
        let res = owner_handle.repl_exec(attached.repl_id, "echo forbidden").await;
        assert!(
            res.is_err(),
            "#18: replExec bypassed missing shell facade: {res:?}"
        );
    });
}

/// Deviation #20: `reportClockEstimate` and `reportMidiPresence` must refuse
/// non-owner, non-audio-node principals.
#[test]
fn t5_clock_and_midi_presence_refuse_unprivileged_keys() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("rig-target").await;
        let other = rig.character("random-agent");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;

        let clock = other_handle
            .report_clock_estimate(ctx, 1.0, 2.0, 1, "spoof")
            .await;
        let clock_err = clock.expect_err("#20: unprivileged caller passed reportClockEstimate").to_string();
        assert!(
            !clock_err.contains("beat scheduler"),
            "#20: clock estimate reached beat scheduler instead of failing admission: {clock_err}"
        );

        let midi = other_handle
            .report_midi_presence("spoof-device", true, "alsa", &[], 1, "spoof-host")
            .await;
        assert!(
            midi.is_err(),
            "#20: unprivileged caller spoofed reportMidiPresence"
        );
    });
}

/// SSH deviation S4: `kaijutsu-share` must refuse `KeyRole::Unknown` without
/// live enrollment, and drop a registered share on keepalive after revocation.
#[test]
fn s4_share_refuses_unenrolled_unknown_key() {
    run_local(|| async {
        let rig = Rig::new().await;
        let other = rig.character("unenrolled");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let mut ssh = SshClient::new(SshConfig {
            host: rig.addr.ip().to_string(),
            port: rig.addr.port(),
            username: "fixture".into(),
            key_source: KeySource::InMemory(other_key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let dir = tempfile::tempdir().unwrap();
        let client_id = format!("unenrolled-{}", uuid::Uuid::new_v4());
        let args = vec![kaijutsu_client::ShareArg {
            name: "s".into(),
            path: dir.path().to_path_buf(),
            rw: false,
        }];
        let config = kaijutsu_client::ShareServerConfig::new(&args, client_id.clone(), "unenrolled").unwrap();
        let handler = kaijutsu_client::ShareHandler::new(config);
        if let Ok(channel) = ssh.connect_subsystem(SSH_SHARE_SUBSYSTEM).await {
            russh_sftp::server::run(channel.into_stream(), handler).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(
            !rig.server.kernel.share_registry().is_live(&client_id).await,
            "S4: unenrolled KeyRole::Unknown was admitted to kaijutsu-share"
        );
    });
}

/// Kaibo #1: `reportClockEstimate` must reject non-finite, negative, absurd
/// beats and far-future `epoch_ns` before reaching the beat scheduler.
#[test]
fn t5_clock_estimate_rejects_invalid_beats_and_future_epochs() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("clock-bounds").await;
        let owner_handle = rig.session(rig.root.clone()).await;
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        for (beat, tempo, epoch) in [
            (f64::NAN, 2.0, now_ns),
            (f64::INFINITY, 2.0, now_ns),
            (-1.0, 2.0, now_ns),
            (1e15, 2.0, now_ns),
            (1.0, 0.0, now_ns),
            (1.0, f64::INFINITY, now_ns),
            (1.0, 2.0, now_ns.saturating_add(60_000_000_000)),
        ] {
            let err = owner_handle
                .report_clock_estimate(ctx, beat, tempo, epoch, "test")
                .await
                .expect_err("invalid clock estimate must be refused")
                .to_string();
            assert!(
                !err.contains("beat scheduler"),
                "invalid ({beat}, {tempo}, {epoch}) reached beat scheduler: {err}"
            );
        }
    });
}

/// Kaibo #3: `reportMidiPresence` must refuse far-future `epoch_ns` stamps.
#[test]
fn t5_midi_presence_rejects_future_epoch_ns() {
    run_local(|| async {
        let rig = Rig::new().await;
        let owner_handle = rig.session(rig.root.clone()).await;
        let far_future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            + 60_000_000_000;
        let res = owner_handle
            .report_midi_presence("future-dev", true, "alsa", &[], far_future, "test-host")
            .await;
        assert!(res.is_err(), "future epoch_ns must be rejected in reportMidiPresence");
    });
}

/// Kaibo #2: an agent key cannot borrow `Capability::Editor` by joining a
/// foreign context it neither owns nor performs.
#[test]
fn t2_editor_refuses_capability_borrowed_from_foreign_joined_context() {
    run_local(|| async {
        let rig = Rig::new().await;
        let foreign_ctx = rig.seed_ctx("foreign-editor").await;
        // Grant `editor` via a host `authority.toml` override for PERFORMER so the test
        // exercises `editor_capability_refusal` rather than failing at binding setup.
        if let Some(rc_root) = rig
            .server
            .kernel
            .vfs()
            .resolve_real_path_sync(std::path::Path::new(kaijutsu_types::paths::RC_ROOT))
        {
            let auth_path = rc_root.join(PERFORMER).join("authority.toml");
            let existing = std::fs::read_to_string(&auth_path).unwrap();
            let updated = existing.replace("\"facade:shell\",", "\"facade:shell\",\n    \"editor\",");
            assert_ne!(updated, existing, "expected performer authority.toml to contain facade:shell:\n{existing}");
            std::fs::write(&auth_path, updated).unwrap();
        }
        let mut binding = ContextToolBinding::default();
        binding.grant(Capability::Editor);
        rig.set_binding(foreign_ctx, binding).await;

        let agent = rig.character("editor-borrower");
        let (agent_key, _) = rig.key(agent, KeyRole::Unknown);
        let handle = rig.session(agent_key).await;
        handle.join_context(foreign_ctx, "borrow").await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "original\n").unwrap();
        rig.server
            .kernel
            .mount(dir.path(), kaijutsu_kernel::vfs::LocalBackend::new(dir.path()))
            .await;

        let opened = handle.editor_open(&file.display().to_string()).await.unwrap();
        let err = handle.editor_insert(opened.session, "hacked").await;
        assert!(
            err.is_err(),
            "agent borrowed Capability::Editor from foreign joined context: {err:?}"
        );
        let save_err = handle.editor_save(opened.session).await;
        assert!(
            save_err.is_err(),
            "editorSave succeeded using foreign joined context: {save_err:?}"
        );
    });
}

/// Kaibo #6: `replExec` must refuse execution when the running context holds
/// only `shell_readonly` (since the persistent REPL is writable).
#[test]
fn t3_repl_exec_refuses_shell_readonly_only_context() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("repl-readonly").await;
        let owner_handle = rig.session(rig.root.clone()).await;
        let attached = owner_handle.repl_attach(ctx, "test").await.unwrap();

        if let Some(rc_root) = rig
            .server
            .kernel
            .vfs()
            .resolve_real_path_sync(std::path::Path::new(kaijutsu_types::paths::RC_ROOT))
        {
            let auth_path = rc_root.join(PERFORMER).join("authority.toml");
            let existing = std::fs::read_to_string(&auth_path).unwrap();
            let updated = existing.replace(
                "\"facade:shell\",",
                "\"facade:shell\",\n    \"facade:shell_readonly\",",
            );
            assert_ne!(updated, existing, "expected performer authority.toml to contain facade:shell:\n{existing}");
            std::fs::write(&auth_path, updated).unwrap();
        }
        let mut binding = ContextToolBinding::default();
        binding.grant(Capability::Facade("shell_readonly".into()));
        rig.set_binding(ctx, binding).await;

        let res = owner_handle.repl_exec(attached.repl_id, "echo should-not-run").await;
        assert!(
            res.is_err(),
            "replExec ran on a shell_readonly-only context: {res:?}"
        );
    });
}

/// Kaibo #7: `driftQueue` must redact a private/isolated `origin` context ID
/// even when the caller may read the target context.
#[test]
fn t1_drift_queue_redacts_hidden_origin_context_id() {
    run_local(|| async {
        let rig = Rig::new().await;
        let target_ctx = rig.seed_ctx("drift-visible-target").await;
        let (assist_ctx, _) = rig.assist_context();
        let (seat_key, _) = rig.key(rig.performer, KeyRole::Unknown);
        let seat_handle = rig.session(seat_key).await;

        let id = rig.server.kernel.drift().write().stage(
            DriftOrigin::Context(assist_ctx),
            target_ctx,
            "from-private".to_string(),
            None,
            DriftKind::Push,
            rig.owner,
        ).unwrap();

        let queue = seat_handle.drift_queue().await.unwrap();
        let row = queue.iter().find(|d| d.id == id).expect("target seat sees its drift");
        assert_eq!(
            row.source_ctx,
            ContextId::nil(),
            "driftQueue leaked private origin context ID: {:?}",
            row.source_ctx
        );
    });
}

/// Kaibo #12: isolated contexts stay concealed across `listContexts` and
/// `getAsk` over the wire for non-owners.
#[test]
fn t1_isolated_context_is_concealed_over_rpc() {
    run_local(|| async {
        let rig = Rig::new().await;
        let isolated = rig.seed_ctx("isolated-wire-test").await;
        let other = rig.character("observer");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;
        let owner_handle = rig.session(rig.root.clone()).await;

        assert!(
            owner_handle.list_contexts().await.unwrap().iter().any(|c| c.id == isolated),
            "owner should see isolated context"
        );
        assert!(
            !other_handle.list_contexts().await.unwrap().iter().any(|c| c.id == isolated),
            "non-owner saw isolated context in listContexts"
        );
        assert!(
            other_handle.resolve_context_label("isolated-wire-test").await.unwrap().is_none(),
            "non-owner resolved isolated context label"
        );
    });
}

/// Kaibo #11/#12: `getAsk` redacts detail fields for asks originating in an
/// isolated context when queried by a non-owner.
#[test]
fn t1_isolated_get_ask_redacts_detail_fields() {
    run_local(|| async {
        let rig = Rig::new().await;
        let isolated = rig.seed_ctx("isolated-ask-test").await;
        let other = rig.character("ask-observer");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;

        let ask_id = {
            let conn = rusqlite::Connection::open(&rig.db_path).unwrap();
            approval_ledger::ask::create_ask(
                &conn,
                &approval_ledger::types::NewAsk {
                    context_id: isolated.as_bytes().to_vec(),
                    actor_id: rig.performer.as_bytes().to_vec(),
                    reviewer_id: rig.owner.as_bytes().to_vec(),
                    principal_id: rig.owner.as_bytes().to_vec(),
                    origin: approval_ledger::types::Origin::Hook,
                    instance: Some("secret-instance".into()),
                    tool: Some("secret-tool".into()),
                    hook_id: Some("secret-hook".into()),
                    description: "secret tool call".into(),
                    statements: vec![],
                    authorized_label: Some("secret-label".into()),
                    rc_run_id: None,
                    expires_at: None,
                    options: vec![],
                    signals: vec![],
                    cwd: Some("/secret/cwd".into()),
                    exec_source: Some("secret command".into()),
                    exec_stdin: None,
                    continuation_epoch: None,
                    env: vec![approval_ledger::types::NewAskEnv {
                        name: "SECRET_KEY".into(),
                        value: Some("SECRET_VAL".into()),
                    }],
                },
            )
            .unwrap()
        };

        let detail = other_handle
            .get_ask(&ask_id)
            .await
            .unwrap()
            .expect("ask row exists");
        assert_eq!(detail.summary.context_id, None, "isolated context_id leaked");
        assert!(!detail.summary.has_exec_source, "has_exec_source leaked");
        assert_eq!(detail.label, None, "label leaked");
        assert_eq!(detail.exec_source, None, "exec_source leaked");
        assert_eq!(detail.cwd, None, "cwd leaked");
        assert!(detail.env.is_empty(), "env leaked");
        assert_eq!(detail.redeemed_at_ms, None, "redeemed_at_ms leaked");
        assert_eq!(detail.publication_abandoned, None, "publication_abandoned leaked");
    });
}

/// Kaibo #7: `listTracks` hides private/isolated `score_context` and `attached`
/// context IDs from non-owners.
#[test]
fn t1_list_tracks_filters_hidden_context_ids() {
    run_local(|| async {
        let rig = Rig::new().await;
        let isolated = rig.seed_ctx("isolated-track-score").await;
        // `rig.console` is performed by `rig.owner` (distinct from `PERFORMER`) and is visible.
        let visible = rig.console;
        let other = rig.character("track-observer");
        let (other_key, _) = rig.key(other, KeyRole::Unknown);
        let other_handle = rig.session(other_key).await;
        let owner_handle = rig.session(rig.root.clone()).await;

        let track_id = kaijutsu_types::TrackId::new("secret-track").unwrap();
        let attach = |ctx| {
            rig.server.kernel.send_beat_request(kaijutsu_kernel::hyoushigi::BeatCommand::Attach {
                track: track_id.clone(),
                context_id: ctx,
                attachment: kaijutsu_kernel::hyoushigi::Attachment::musician_default(),
                policy: kaijutsu_kernel::hyoushigi::BeatPolicy::musician_default(),
            })
        };
        attach(isolated).expect("beat scheduler running").await.unwrap().unwrap();
        attach(visible).expect("beat scheduler running").await.unwrap().unwrap();

        let owner_tracks = owner_handle.list_tracks().await.unwrap();
        let owner_track = owner_tracks.iter().find(|t| t.id == track_id.as_str()).expect("owner sees track");
        let real_score = owner_track.score_context_id;
        // Mark the track's score context isolated too so we test both `score_context_id` and `attached`.
        {
            let conn = rusqlite::Connection::open(&rig.db_path).unwrap();
            conn.execute(
                "UPDATE contexts SET label = 'isolated-real-score' WHERE context_id = ?1",
                [real_score.as_bytes().as_slice()],
            )
            .unwrap();
        }
        assert!(owner_track.attached.contains(&isolated));
        assert!(owner_track.attached.contains(&visible));

        let other_tracks = other_handle.list_tracks().await.unwrap();
        let other_track = other_tracks.iter().find(|t| t.id == track_id.as_str()).expect("other sees track");
        assert_eq!(
            other_track.score_context_id,
            ContextId::nil(),
            "listTracks leaked hidden score_context_id"
        );
        assert!(
            !other_track.attached.contains(&isolated),
            "listTracks leaked hidden attached context ID: {:?}",
            other_track.attached
        );
        assert!(other_track.attached.contains(&visible));
    });
}

/// Kaibo #10: enrolled agent `seat_bootstrap` succeeds on the owner's root
/// console even when the console holds no `facade:shell`.
#[test]
fn t2_enrolled_seat_bootstrap_works_without_shell_facade() {
    run_local(|| async {
        let rig = Rig::new().await;
        rig.set_binding(rig.console, ContextToolBinding::default()).await;
        let agent = rig.character("bootstrap-agent");
        let (agent_key, fp) = rig.key(agent, KeyRole::Unknown);
        AuthDb::open(&rig.auth_path)
            .unwrap()
            .enroll_agent_key(&fp, rig.owner)
            .unwrap();
        let handle = rig.session(agent_key).await;
        let reply = handle
            .execute_kj_quiet(
                rig.console,
                &[
                    "character".into(),
                    "show".into(),
                    "bootstrap-agent".into(),
                ],
            )
            .await
            .expect("seat bootstrap without facade:shell should reach kj");
        assert_eq!(reply.exit_code, 0, "{}{}", reply.stdout, reply.stderr);
    });
}
