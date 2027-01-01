//! Regression tests for RPC admission (`RpcGate` T0-T5) and SSH subsystem
//! admission.
//!
//! Each test exercises the real SSH/Cap'n Proto wire with host exec disabled.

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
    midi_root: PathBuf,
    rc_root: PathBuf,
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
        let midi_root = config.config_mounts.host_dir(kaijutsu_types::paths::MIDI_ROOT);
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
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
            let _ = server.documents.create_document(console, kaijutsu_kernel::DocKind::Conversation, None);
        }
        server.kernel.drift().write().register(console, Some("console"), None, owner).ok();
        Rig {
            addr,
            server,
            auth_path,
            db_path,
            midi_root,
            rc_root,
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

    /// Connect `key` on `kaijutsu-audio`.
    async fn try_audio(
        &self, key: Arc<PrivateKey>,
    ) -> Result<(kaijutsu_client::AudioClient, kaijutsu_client::AudioHandle), kaijutsu_client::ConnectError> {
        let client = kaijutsu_client::connect_ssh_audio(SshConfig {
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            username: "fixture".into(),
            key_source: KeySource::InMemory(key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        })
        .await?;
        let (audio, _) = client.bind_audio().await?;
        Ok((client, audio))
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

/// `kaijutsu-audio` opens to an audio key of a live `audio/<host>` character
/// and to no other role, so clock estimates, MIDI presence and captures come
/// only from a rig.
#[test]
fn t5_only_an_audio_key_opens_the_audio_subsystem() {
    run_local(|| async {
        let rig = Rig::new().await;
        let host = rig.character("audio/studio");
        for role in [KeyRole::Unknown, KeyRole::User, KeyRole::Device, KeyRole::Agent] {
            let (key, _) = rig.key(host, role);
            match rig.try_audio(key).await {
                Err(kaijutsu_client::ConnectError::Ssh(kaijutsu_client::SshError::SubsystemRefused { .. })) => {}
                Err(other) => panic!("{role:?}: expected SubsystemRefused, got {other}"),
                Ok(_) => panic!("{role:?} opened kaijutsu-audio"),
            }
        }
        let (key, _) = rig.key(host, KeyRole::Audio);
        rig.try_audio(key).await.map(|_| ()).expect("the rig's own key opens it");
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
        let (audio_key, _) = rig.key(rig.character("audio/studio"), KeyRole::Audio);
        let (_client, audio) = rig.try_audio(audio_key).await.unwrap();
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
            let err = audio
                .report_clock_estimate(ctx, beat, tempo, epoch, "test")
                .await
                .expect_err("invalid clock estimate must be refused")
                .to_string();
            assert!(
                err.contains("reportClockEstimate: "),
                "invalid ({beat}, {tempo}, {epoch}) got past the bounds: {err}"
            );
        }
    });
}

/// Kaibo #3: `reportMidiPresence` must refuse far-future `epoch_ns` stamps.
#[test]
fn t5_midi_presence_rejects_future_epoch_ns() {
    run_local(|| async {
        let rig = Rig::new().await;
        let (audio_key, _) = rig.key(rig.character("audio/studio"), KeyRole::Audio);
        let (_client, audio) = rig.try_audio(audio_key).await.unwrap();
        let far_future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            + 60_000_000_000;
        let res = audio
            .report_midi_presence("future-dev", true, "alsa", &[], far_future, "test-host")
            .await;
        let err = res.expect_err("future epoch_ns must be rejected").to_string();
        assert!(err.contains("too far in the future"), "{err}");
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
            matches!(
                res,
                Err(kaijutsu_client::RpcError::Refused(ref r))
                    if r.kind == kaijutsu_types::RefusalKind::FacadeDenied
            ),
            "replExec on a shell_readonly-only context must return typed FacadeDenied refusal, got: {res:?}"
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
        let (other_key, fp) = rig.key(other, KeyRole::Agent);
        AuthDb::open(&rig.auth_path)
            .unwrap()
            .enroll_agent_key(&fp, rig.owner)
            .unwrap();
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

/// `KeyRole::Audio` is barred from `kaijutsu-ui`, connects
/// directly over `kaijutsu-audio`, reads audio-allowed config (refusing
/// `/config/rc/**`), and reaches `Audio.commitCapture` on a readable context
/// with `facade:commit_capture` without being that context's model performer.
#[test]
fn w2_audio_rig_reads_config_without_ui_and_commits_capture() {
    run_local(|| async {
        let rig = Rig::new().await;
        let ctx = rig.seed_ctx("audio-score").await;
        let mut binding = ContextToolBinding::default();
        binding.grant(Capability::Facade("commit_capture".into()));
        rig.set_binding(ctx, binding).await;

        let audio_principal = rig.character("audio/studio");
        let (audio_key, _) = rig.key(audio_principal, KeyRole::Audio);
        let cfg = SshConfig {
            host: rig.addr.ip().to_string(),
            port: rig.addr.port(),
            username: "audio".into(),
            key_source: KeySource::InMemory(audio_key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };

        for subsystem in [kaijutsu_types::SSH_UI_SUBSYSTEM, kaijutsu_types::SSH_SFTP_SUBSYSTEM] {
            let mut ssh = SshClient::new(cfg.clone());
            let refused = ssh.connect_subsystem(subsystem).await.err()
                .unwrap_or_else(|| panic!("KeyRole::Audio must be refused on {subsystem}"));
            assert!(refused.is_permanent(), "redialing cannot fix a role refusal: {refused}");
            assert!(matches!(refused, kaijutsu_client::SshError::SubsystemRefused { .. }), "{refused}");
        }

        // Connect directly over kaijutsu-audio.
        let audio_client = kaijutsu_client::connect_ssh_audio(cfg).await.unwrap();
        let (audio_handle, _) = audio_client.bind_audio().await.unwrap();

        // listMidiProfiles works over kaijutsu-audio.
        let _profiles = audio_handle.list_midi_profiles().await.unwrap();

        // readAudioConfig refuses paths outside audio allowlist.
        let denied = audio_handle
            .read_audio_config("/config/rc/person/authority.toml")
            .await;
        assert!(
            matches!(
                denied,
                Err(kaijutsu_client::RpcError::Vfs {
                    kind: kaijutsu_types::VfsErrorKind::PermissionDenied,
                    ..
                })
            ),
            "readAudioConfig must deny /config/rc/**: {denied:?}"
        );

        // B3: commitCapture reaches the beat scheduler (not refused at admission!)
        // even though `audio/studio` is NOT `ctx`'s model performer (`performer`).
        let res = audio_handle
            .commit_capture(ctx, kaijutsu_audio::MIDI_CAPTURE_MIME, &[])
            .await;
        let err = res
            .expect_err("empty capture batch fails at beat scheduler, not admission")
            .to_string();
        assert!(
            !err.contains("permission") && !err.contains("user key") && !err.contains("refused"),
            "audio rig was blocked at admission instead of reaching beat scheduler: {err}"
        );

        // Removing `facade:commit_capture` returns a typed Refused(FacadeDenied).
        rig.set_binding(ctx, ContextToolBinding::default()).await;
        let no_facade = audio_handle
            .commit_capture(ctx, kaijutsu_audio::MIDI_CAPTURE_MIME, &[])
            .await;
        assert!(
            matches!(
                no_facade,
                Err(kaijutsu_client::RpcError::Refused(ref r))
                    if r.kind == kaijutsu_types::RefusalKind::FacadeDenied
            ),
            "expected FacadeDenied without facade:commit_capture, got: {no_facade:?}"
        );
    });
}

#[test]
fn t1_quiet_artifact_preview_honors_exact_revision_and_revocation_over_ssh() {
    use kaijutsu_client::rpc::KjExecutionResult;
    use kaijutsu_web::{http, preview::Preview};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn request(addr: SocketAddr, path: &str, authenticated: bool) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            // Base64 of the fixture username and the 64 'a' characters below.
            let auth = if authenticated {
                format!("Authorization: Basic dmlld2VyOmFh{}YWE=\r\n", "YWFh".repeat(20))
            } else {
                String::new()
            };
            stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            response
        }).await.expect("loopback HTTP request must settle")
    }

    async fn artifact(kj: &KernelHandle, ctx: ContextId, args: &[&str], exit: i32) -> KjExecutionResult {
        let argv = std::iter::once("artifact").chain(args.iter().copied()).map(String::from).collect::<Vec<_>>();
        let result = kj.execute_kj_quiet(ctx, &argv).await.expect("expected a terminal kj result over SSH");
        assert_eq!(result.exit_code, exit, "{argv:?}: {result:?}");
        assert!(result.command_block_id.is_none() && result.latch.is_none(), "{result:?}");
        if exit == 0 {
            assert!(result.stderr.is_empty(), "{result:?}");
        } else {
            assert!(result.stdout.is_empty() && result.data.is_none(), "{result:?}");
            assert_eq!(result.stderr.trim_end(), format!("kj artifact {}: not found: artifact '{}' not found", args[0], args[1]));
        }
        result
    }

    run_local(|| async {
        let rig = Rig::new().await;
        let viewer_ctx = rig.seed_ctx("preview-reader").await;
        let other_ctx = rig.seed_ctx("preview-other-seat").await;
        let (viewer_key, _) = rig.key(rig.performer, KeyRole::Unknown);
        let viewer = rig.session(viewer_key).await;
        let owner = rig.session(rig.root.clone()).await;
        let snapshots = || [rig.console, viewer_ctx, other_ctx].map(|ctx| rig.server.documents.block_snapshots(ctx).unwrap());
        let before = snapshots();

        let text = "  First line\n\nRésumé: <draft>";
        let put = artifact(&owner, rig.console, &["put", "--subject", "Preview fixture", "--text", text], 0).await.data.unwrap();
        let id = put["artifact_id"].as_str().unwrap();
        let bare = format!("artifact:{id}");
        let v1 = format!("{bare}@1");
        let v2 = format!("{bare}@2");
        assert_eq!(put["ref"].as_str(), Some(v1.as_str()));
        artifact(&viewer, viewer_ctx, &["get", &v1], 1).await;

        let grant = artifact(&owner, rig.console, &["share", &v1, "--scope", "context", "--target", &viewer_ctx.to_hex(), "--mode", "this_revision"], 0).await.data.unwrap();
        let grant_id = grant["grant_id"].as_i64().unwrap().to_string();
        let newer = artifact(&owner, rig.console, &["update", &bare, "--base-rev", "1", "--text", "Unshared second revision"], 0).await.data.unwrap();
        assert_eq!(newer["ref"].as_str(), Some(v2.as_str()));

        let info = artifact(&viewer, viewer_ctx, &["info", &v1], 0).await.data.unwrap();
        assert_eq!(info["ref"].as_str(), Some(v1.as_str()));
        assert_eq!(info["mime_type"], "text/plain");
        assert_eq!(info["size_bytes"].as_u64(), Some(text.len() as u64));
        assert!(info["current_rev"].is_null(), "the pinned share does not reveal the current revision");
        let preview = artifact(&viewer, viewer_ctx, &["get", &v1], 0).await;
        assert_eq!(preview.stdout, format!("{text}\n"), "kj appends a newline; stdout is a preview, not the stored bytes");
        assert!(preview.data.is_none());

        // The SSH character performs both seats. Only the addressed seat has the grant.
        artifact(&viewer, other_ctx, &["get", &v1], 1).await;
        for target in [&bare, &v2] {
            artifact(&viewer, viewer_ctx, &["get", target], 1).await;
        }
        artifact(&owner, rig.console, &["revoke", &bare, "--grant-id", &grant_id], 0).await;
        artifact(&viewer, viewer_ctx, &["info", &v1], 1).await;
        artifact(&viewer, viewer_ctx, &["get", &v1], 1).await;
        let owner_info = artifact(&owner, rig.console, &["info", &bare], 0).await.data.unwrap();
        assert_eq!(owner_info["ref"].as_str(), Some(v2.as_str()));
        assert_eq!(owner_info["hash"], newer["hash"]);
        assert_eq!(snapshots(), before, "quiet RPCs must not publish commands or artifact contents");

        let reads = rig.server.kernel_db.lock().cas_reads(Some(rig.performer), None, 100).unwrap();
        let gets: Vec<_> = reads.iter().filter(|row| row.route == "kj artifact get").collect();
        assert_eq!(gets.len(), 6, "each viewer get is audited: {gets:?}");
        let allowed: Vec<_> = gets.iter().filter(|row| row.allowed).collect();
        assert_eq!(allowed.len(), 1, "only the pinned read was authorized: {gets:?}");
        assert_eq!(allowed[0].requester, rig.performer);
        assert_eq!(allowed[0].context, Some(viewer_ctx));
        assert_eq!(allowed[0].hash.as_deref(), put["hash"].as_str());
        assert!(gets.iter().filter(|row| !row.allowed).all(|row| row.hash.is_none()));

        let grant = artifact(&owner, rig.console, &["share", &v1, "--scope", "context", "--target", &viewer_ctx.to_hex(), "--mode", "this_revision"], 0).await.data.unwrap();
        let grant_id = grant["grant_id"].as_i64().unwrap().to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let path = format!("/artifact/{id}@1");
        let preview = Preview::new(viewer_ctx, &v1).unwrap();
        let server = tokio::task::spawn_local(async move {
            let reference = preview.artifact_ref().to_owned();
            http::serve(listener, &reference, &"a".repeat(64), move || {
                let (preview, viewer) = (preview.clone(), viewer.clone());
                async move { preview.read(&viewer).await }
            }).await.unwrap();
        });
        let viewer_reads = || rig.server.kernel_db.lock().cas_reads(Some(rig.performer), None, 100).unwrap();
        let denied = request(addr, &path, false).await;
        assert_eq!(viewer_reads().len(), reads.len(), "HTTP authentication must precede SSH reads");

        let response = request(addr, &path, true).await;
        let (head, body) = response.split_once("\r\n\r\n").expect("HTTP response headers");
        assert!(head.starts_with("HTTP/1.1 200 "), "authenticated pinned preview failed: {response:?}");
        assert!(denied.starts_with("HTTP/1.1 401 "), "{denied:?}");
        let head = head.to_ascii_lowercase();
        assert!(head.contains("\r\ncontent-type: text/plain"), "{head:?}");
        assert!(head.contains("\r\ncache-control: no-store"), "{head:?}");
        assert_eq!(body, text, "strip the transport newline, not any of the stored text");
        assert_eq!(viewer_reads().len(), reads.len() + 2, "one authorized info and get");

        artifact(&owner, rig.console, &["revoke", &bare, "--grant-id", &grant_id], 0).await;
        let revoked = request(addr, &path, true).await;
        assert!(revoked.starts_with("HTTP/1.1 404 "), "must not serve a cached preview: {revoked:?}");
        assert!(!revoked.contains(text) && !revoked.contains(put["hash"].as_str().unwrap()));
        assert_eq!(viewer_reads().len(), reads.len() + 3, "recheck info after revoke; do not attempt get");
        assert_eq!(snapshots(), before, "HTTP previews must not publish conversation blocks");
        server.abort();
    });
}

#[test]
fn t5_audio_cas_reads_ranges_and_rechecks_grants_on_the_open_reader() {
    use kaijutsu_cas::{ContentHash, ContentStore};
    use kaijutsu_client::{RpcError, audio_rpc::MAX_AUDIO_CAS_CHUNK_BYTES};
    use kaijutsu_kernel::kernel_db::{
        ArtifactSourceKind, GrantMode, GrantScope, NewArtifactOrigin, PutArtifactParams, RetentionClass,
    };
    use kaijutsu_types::VfsErrorKind;

    run_local(|| async {
        let rig = Rig::new().await;
        let principal = rig.character("audio/example");
        let (key, _) = rig.key(principal, KeyRole::Audio);
        let (client, audio) = rig.try_audio(key).await.unwrap();
        assert_eq!(client.whoami().await.unwrap().principal_id, principal);
        let other = rig.character("audio/other");
        let (other_key, _) = rig.key(other, KeyRole::Audio);
        let (_other_client, other_audio) = rig.try_audio(other_key).await.unwrap();

        let body: Vec<u8> = (0..MAX_AUDIO_CAS_CHUNK_BYTES + 17).map(|i| (i % 251) as u8).collect();
        let hash = rig.server.kernel.cas().store(&body, "application/octet-stream").unwrap();
        let (artifact, grant) = {
            let db = rig.server.kernel_db.lock();
            let (artifact, _) = db.create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "Private sample".into(),
                filename: None,
                retention_class: RetentionClass::SessionWork,
                content_hash: hash.to_string(),
                mime_type: "application/octet-stream".into(),
                size_bytes: body.len() as i64,
                note: None,
                request_key: None,
                origin: NewArtifactOrigin {
                    actor_id: rig.owner,
                    requester_id: rig.owner,
                    context_id: Some(rig.console),
                    block_key: None,
                    turn_id: None,
                    tool_call_key: None,
                    source_kind: ArtifactSourceKind::Put,
                    source_path: None,
                },
            }).unwrap();
            let grant = db.create_artifact_grant(
                &artifact.artifact_id, GrantMode::ThisRevision, 1, GrantScope::Context,
                &format!("principal:{}", principal.to_hex()), rig.owner,
            ).unwrap();
            (artifact.artifact_id, grant.grant_id)
        };

        let missing = ContentHash::from_data(b"not stored");
        for target in [&hash, &missing] {
            assert!(matches!(other_audio.open_cas(target).await,
                Err(RpcError::Vfs { kind: VfsErrorKind::NotFound, .. })));
        }
        let reader = audio.open_cas(&hash).await.unwrap();
        let split = MAX_AUDIO_CAS_CHUNK_BYTES;
        assert_eq!(reader.len(), body.len() as u64);
        assert_eq!(reader.read(0, split).await.unwrap().as_slice(), &body[..split as usize]);
        assert_eq!(reader.read(u64::from(split), 17).await.unwrap().as_slice(), &body[split as usize..]);
        for (offset, len) in [(0, 0), (0, split + 1), (u64::MAX, 2), (reader.len() - 1, 2)] {
            let verdict = reader.read(offset, len).await;
            assert!(matches!(verdict, Err(RpcError::Vfs { kind: VfsErrorKind::InvalidPath, .. })), "{verdict:?}");
        }
        assert_eq!(rig.server.kernel_db.lock().revoke_artifact_grants(&artifact, Some(grant), None, None, rig.owner).unwrap(), 1);
        assert!(matches!(reader.read(0, 1).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::NotFound, .. })), "revocation must affect a minted reader");

        let rows = rig.server.kernel_db.lock().cas_reads(Some(principal), Some(hash.as_str()), 100).unwrap();
        assert_eq!(rows.len(), 1, "audit one object open, not each range: {rows:?}");
        assert!(rows[0].allowed && rows[0].requester == principal && rows[0].performer == principal);
        assert_eq!(rows[0].context, None);
    });
}

#[test]
fn t5_audio_cas_requires_audit_reads_cas_and_current_key() {
    use kaijutsu_cas::ContentStore;
    use kaijutsu_client::RpcError;
    use kaijutsu_types::VfsErrorKind;

    run_local(|| async {
        let rig = Rig::new().await;
        let principal = rig.character("audio/example");
        let (key, fp) = rig.key(principal, KeyRole::Audio);
        let (_client, audio) = rig.try_audio(key).await.unwrap();
        let cas = rig.server.kernel.cas();
        let hash = cas.store(b"one retained byte range", "application/octet-stream").unwrap();
        let empty = cas.store(b"", "application/octet-stream").unwrap();
        let reader = audio.open_cas(&hash).await.unwrap();
        let empty_reader = audio.open_cas(&empty).await.unwrap();
        assert!(empty_reader.is_empty());
        assert!(matches!(empty_reader.read(0, 1).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::InvalidPath, .. })));
        assert_eq!(reader.read(0, 3).await.unwrap().as_slice(), b"one");

        rig.server.kernel_db.lock().set_character_reads_cas(principal, false).unwrap();
        assert!(matches!(reader.read(0, 1).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::PermissionDenied, .. })));
        assert!(matches!(audio.open_cas(&hash).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::PermissionDenied, .. })));
        rig.server.kernel_db.lock().set_character_reads_cas(principal, true).unwrap();

        let db = rusqlite::Connection::open(&rig.db_path).unwrap();
        db.execute_batch("CREATE TRIGGER fail_cas_read BEFORE INSERT ON cas_reads BEGIN SELECT RAISE(ABORT, 'injected record fault'); END;").unwrap();
        assert!(matches!(audio.open_cas(&hash).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::Io, .. })), "an unrecorded open must not mint a reader");
        assert_eq!(reader.read(0, 1).await.unwrap().as_slice(), b"o", "continuations do not insert audit rows");

        let auth = AuthDb::open(&rig.auth_path).unwrap();
        assert!(auth.set_key_role(&fp, KeyRole::Agent).unwrap());
        assert!(matches!(reader.read(0, 1).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::PermissionDenied, .. })), "a minted reader must still check the key");
        assert!(matches!(audio.open_cas(&hash).await,
            Err(RpcError::Vfs { kind: VfsErrorKind::PermissionDenied, .. })));
    });
}

/// `UiKernel.executeKj` refuses `kj::person` and root-console admin
/// verbs with `RefusalKind::Denied` naming `kaijutsu-console`, while
/// `Console.executeKj` admits them for the root `User` key.
#[test]
fn w2_ui_execute_kj_refuses_person_and_console_admin_verbs() {
    run_local(|| async {
        let rig = Rig::new().await;
        let cfg = SshConfig {
            host: rig.addr.ip().to_string(),
            port: rig.addr.port(),
            username: "root".into(),
            key_source: KeySource::InMemory(rig.root.clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = SshClient::new(cfg);
        let chan = ssh.connect().await.unwrap();
        let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(chan.into_stream());
        let (r, w) = futures::AsyncReadExt::split(compat);
        let net = Box::new(capnp_rpc::twoparty::VatNetwork::new(
            futures::io::BufReader::new(r),
            futures::io::BufWriter::new(w),
            capnp_rpc::rpc_twoparty_capnp::Side::Client,
            kaijutsu_wire::ui_reader_options(),
        ));
        let mut rpc = capnp_rpc::RpcSystem::new(net, None);
        let world: kaijutsu_client::ui_capnp::ui_world::Client =
            rpc.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        let _rpc_task = tokio::task::spawn_local(rpc);
        let mut bind = world.bind_ui_request();
        bind.get().set_protocol_major(kaijutsu_types::PROTOCOL_MAJOR);
        let ui_kernel = bind.send().promise.await.unwrap().get().unwrap().get_kernel().unwrap();

        for argv in [
            vec!["system", "quiesce"],
            vec!["db", "checkpoint"],
            vec!["binding", "refresh"],
            vec!["alias", "set", "x", "y"],
            vec!["backend", "remove", "missing"],
            vec!["mcp", "reload"],
            vec!["hook", "list"],
        ] {
            let mut req = ui_kernel.execute_kj_request();
            req.get().set_context_id(rig.console.as_bytes());
            req.get().set_quiet(true);
            {
                let mut a = req.get().init_argv(argv.len() as u32);
                for (i, w) in argv.iter().enumerate() {
                    a.set(i as u32, w);
                }
            }
            let resp = req.send().promise.await.unwrap();
            match resp.get().unwrap().get_outcome().unwrap().which().unwrap() {
                kaijutsu_client::common_capnp::execute_kj_outcome::Refused(r) => {
                    let r = r.unwrap();
                    assert_eq!(
                        r.get_kind().unwrap(),
                        kaijutsu_client::common_capnp::RefusalKind::Denied,
                        "argv {argv:?} must return Denied"
                    );
                    let reason = r.get_reason().unwrap().to_str().unwrap();
                    assert!(
                        reason.contains("kaijutsu-console"),
                        "refusal for {argv:?} must name kaijutsu-console: {reason}"
                    );
                }
                kaijutsu_client::common_capnp::execute_kj_outcome::Ok(_) => {
                    panic!("UiKernel.executeKj must refuse {argv:?}");
                }
            }
        }

        // Meanwhile `KernelHandle::execute_kj_quiet` for root routes over `Console.executeKj`
        // and runs `db checkpoint` cleanly.
        let owner_handle = rig.session(rig.root.clone()).await;
        let res = owner_handle
            .execute_kj_quiet(rig.console, &["db".into(), "checkpoint".into()])
            .await
            .expect("Console.executeKj should admit db checkpoint for root");
        assert_eq!(res.exit_code, 0, "{}{}", res.stdout, res.stderr);
    });
}

/// `Control.bindSession` passes `--type` (not `--subagent-type`),
/// rejects flag-leading strings, enforces live non-root agent + live root owner,
/// and propagates real `created` boolean.
#[test]
fn w2_control_bind_session_validates_flags_and_reports_created() {
    run_local(|| async {
        let rig = Rig::new().await;
        let (agent_key, fp) = rig.key(rig.performer, KeyRole::Agent);
        AuthDb::open(&rig.auth_path)
            .unwrap()
            .enroll_agent_key(&fp, rig.owner)
            .unwrap();
        let cfg = SshConfig {
            host: rig.addr.ip().to_string(),
            port: rig.addr.port(),
            username: "agent".into(),
            key_source: KeySource::InMemory(agent_key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = SshClient::new(cfg);
        let chan = ssh
            .connect_subsystem(kaijutsu_types::SSH_CONTROL_SUBSYSTEM)
            .await
            .unwrap();
        let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(chan.into_stream());
        let (r, w) = futures::AsyncReadExt::split(compat);
        let net = Box::new(capnp_rpc::twoparty::VatNetwork::new(
            futures::io::BufReader::new(r),
            futures::io::BufWriter::new(w),
            capnp_rpc::rpc_twoparty_capnp::Side::Client,
            kaijutsu_wire::control_reader_options(),
        ));
        let mut rpc = capnp_rpc::RpcSystem::new(net, None);
        let world: kaijutsu_client::control_capnp::control_world::Client =
            rpc.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        let _rpc_task = tokio::task::spawn_local(rpc);
        let mut bind = world.bind_control_request();
        bind.get().set_protocol_major(kaijutsu_types::PROTOCOL_MAJOR);
        let control = bind.send().promise.await.unwrap().get().unwrap().get_control().unwrap();

        // Flag-leading string must be refused before reaching `kj session attach`.
        let mut bad = control.bind_session_request();
        {
            let mut b = bad.get().init_request();
            b.set_agent("-injected");
            b.set_session_key("sess-1");
        }
        let resp = bad.send().promise.await.unwrap();
        assert!(matches!(
            resp.get().unwrap().get_outcome().unwrap().which().unwrap(),
            kaijutsu_client::control_capnp::bind_session_outcome::Refused(_)
        ));

        // First attach creates a fresh context (`created == true`).
        let mut first = control.bind_session_request();
        {
            let mut b = first.get().init_request();
            b.set_agent("claude-code");
            b.set_session_key("sess-w2");
            b.set_origin_host("workstation.example");
        }
        let resp1 = first.send().promise.await.unwrap();
        let ctx1 = match resp1.get().unwrap().get_outcome().unwrap().which().unwrap() {
            kaijutsu_client::control_capnp::bind_session_outcome::Bound(b) => {
                let b = b.unwrap();
                assert!(b.get_created(), "first bindSession must report created=true");
                ContextId::try_from_slice(b.get_context_id().unwrap()).unwrap()
            }
            kaijutsu_client::control_capnp::bind_session_outcome::Refused(e) => {
                panic!("first bindSession refused: {}", e.unwrap().to_str().unwrap());
            }
        };

        // Second attach with same key reuses it (`created == false`) and subagent `--type` works.
        let mut second = control.bind_session_request();
        {
            let mut b = second.get().init_request();
            b.set_agent("claude-code");
            b.set_session_key("sess-w2");
        }
        let resp2 = second.send().promise.await.unwrap();
        match resp2.get().unwrap().get_outcome().unwrap().which().unwrap() {
            kaijutsu_client::control_capnp::bind_session_outcome::Bound(b) => {
                let b = b.unwrap();
                assert!(!b.get_created(), "repeat bindSession must report created=false");
                assert_eq!(ContextId::try_from_slice(b.get_context_id().unwrap()).unwrap(), ctx1);
            }
            kaijutsu_client::control_capnp::bind_session_outcome::Refused(e) => {
                panic!("repeat bindSession refused: {}", e.unwrap().to_str().unwrap());
            }
        }

        // Subagent attach with `--type Explore` via live root User key on kaijutsu-control.
        let root_cfg = SshConfig {
            host: rig.addr.ip().to_string(),
            port: rig.addr.port(),
            username: "root".into(),
            key_source: KeySource::InMemory(rig.root.clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut root_ssh = SshClient::new(root_cfg);
        let root_chan = root_ssh
            .connect_subsystem(kaijutsu_types::SSH_CONTROL_SUBSYSTEM)
            .await
            .unwrap();
        let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(root_chan.into_stream());
        let (r, w) = futures::AsyncReadExt::split(compat);
        let net = Box::new(capnp_rpc::twoparty::VatNetwork::new(
            futures::io::BufReader::new(r),
            futures::io::BufWriter::new(w),
            capnp_rpc::rpc_twoparty_capnp::Side::Client,
            kaijutsu_wire::control_reader_options(),
        ));
        let mut root_rpc = capnp_rpc::RpcSystem::new(net, None);
        let root_world: kaijutsu_client::control_capnp::control_world::Client =
            root_rpc.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        let _root_rpc_task = tokio::task::spawn_local(root_rpc);
        let mut bind_root = root_world.bind_control_request();
        bind_root.get().set_protocol_major(kaijutsu_types::PROTOCOL_MAJOR);
        let root_control = bind_root
            .send()
            .promise
            .await
            .unwrap()
            .get()
            .unwrap()
            .get_control()
            .unwrap();

        let mut sub = root_control.bind_session_request();
        {
            let mut b = sub.get().init_request();
            b.set_agent("claude-code");
            b.set_session_key("sess-w2");
            b.set_subagent_id("sub-1");
            b.set_subagent_type("Explore");
        }
        let resp3 = sub.send().promise.await.unwrap();
        match resp3.get().unwrap().get_outcome().unwrap().which().unwrap() {
            kaijutsu_client::control_capnp::bind_session_outcome::Bound(b) => {
                let b = b.unwrap();
                assert!(b.get_created(), "subagent bindSession must report created=true");
                let label = b.get_label().unwrap().to_str().unwrap();
                assert!(label.contains("Explore"), "subagent label must include --type: {label}");
            }
            kaijutsu_client::control_capnp::bind_session_outcome::Refused(e) => {
                panic!("subagent bindSession with --type refused: {}", e.unwrap().to_str().unwrap());
            }
        }

        // Revoking an enrolled Agent key's role to Unknown on an already-open
        // Control channel must immediately fail subsequent listAsks and bindSession (#4/#12).
        let auth = AuthDb::open(&rig.auth_path).unwrap();
        assert!(auth.set_key_role(&fp, KeyRole::Unknown).unwrap());
        drop(auth);

        let mut after_demote = control.list_asks_request();
        after_demote.get().init_filter();
        assert!(
            after_demote.send().promise.await.is_err(),
            "open Control channel must refuse listAsks after key is reclassified to Unknown"
        );
        let mut bind_after = control.bind_session_request();
        {
            let mut b = bind_after.get().init_request();
            b.set_agent("claude-code");
            b.set_session_key("sess-after-demote");
        }
        let resp4 = bind_after.send().promise.await.unwrap();
        assert!(
            matches!(
                resp4.get().unwrap().get_outcome().unwrap().which().unwrap(),
                kaijutsu_client::control_capnp::bind_session_outcome::Refused(_)
            ),
            "open Control channel must refuse bindSession after key is reclassified to Unknown"
        );
    });
}

#[test]
fn w2_ui_shell_execute_refuses_console_only_verbs_static_and_dynamic() {
    run_local(|| async {
        let rig = Rig::new().await;
        let root = rig.session(rig.root.clone()).await;
        let root_ctx = rig.console;

        // 1. Static planned `kj system quiesce` over UiKernel.shellExecute is refused
        //    immediately with RefusalKind::Denied naming kaijutsu-console.
        let err = root
            .shell_execute("kj system quiesce", root_ctx, true)
            .await
            .expect_err("UiKernel.shellExecute must refuse kj system quiesce");
        match err {
            kaijutsu_client::RpcError::Refused(r) => {
                assert_eq!(
                    r.kind,
                    kaijutsu_types::RefusalKind::Denied,
                    "expected Denied, got {r:?}"
                );
                assert!(
                    r.reason.contains("kaijutsu-console"),
                    "expected kaijutsu-console in refusal: {r:?}"
                );
            }
            other => panic!("expected typed Denied refusal, got {other:?}"),
        }

        // 2. Dynamic variable expansion (`CMD=quiesce; kj system $CMD`) over
        //    UiKernel.shellExecute never executes `kj system quiesce` (held by
        //    PreCall gate on the wire), and even inside a UI-restricted
        //    `EmbeddedKaish` (past any PreCall gate) `Invocation.deny_console_only_verbs`
        //    blocks it at runtime inside `KjDispatcher::dispatch`.
        let wire_dyn = root
            .shell_execute("CMD=quiesce; kj system $CMD", root_ctx, true)
            .await;
        assert!(
            wire_dyn.is_err(),
            "dynamic console-only verb over UiKernel.shellExecute must not run: {wire_dyn:?}"
        );
        let identity = kaijutsu_kernel::runtime::context_shell::ShellIdentity {
            requester: rig.owner,
            performer: rig.owner,
            reviewer: None,
            context: root_ctx,
            session: kaijutsu_types::SessionId::new(),
        };
        let ui_shell = kaijutsu_kernel::runtime::embedded_kaish::EmbeddedKaish::for_context_ui_restricted(
            &rig.server.kj_dispatcher,
            "ui-restricted-test",
            identity,
            kaijutsu_kernel::runtime::context_shell::ShellPolicy::Internal,
            kaijutsu_kernel::runtime::context_shell::ShellCwd::Context,
            rig.server.kj_dispatcher.semantic_index(),
            rig.server.kj_dispatcher.block_source(),
        )
        .await
        .expect("build UI-restricted shell");
        let exec = ui_shell
            .execute_with_options("CMD=quiesce; kj system $CMD", Default::default())
            .await
            .expect("kaish runs script");
        assert_ne!(
            exec.code, 0,
            "dynamic kj system quiesce inside UI-restricted shell must fail: {exec:?}"
        );
        assert!(
            exec.err.contains("kaijutsu-console"),
            "expected kaijutsu-console refusal in stderr, got: {:?}",
            exec.err
        );
    });
}

#[test]
fn w2_audio_read_config_refuses_symlinks() {
    run_local(|| async {
        let rig = Rig::new().await;
        let audio_principal = PrincipalId::new();
        {
            let db = rig.server.kernel_db.lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("musician".into()),
                console_ctx: None,
                mcp_hub_ctx: None,
                principal_id: audio_principal,
                name: "audio/symlink-rig".into(),
                created_at: 0,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                root: false,
            })
            .unwrap();
        }
        let (audio_key, _) = rig.key(audio_principal, KeyRole::Audio);
        // Plant a symlink at an allowlisted audio path pointing at a non-audio file.
        let midi_dir = rig.midi_root.join("devices");
        std::fs::create_dir_all(&midi_dir).unwrap();
        let rc_secret = rig.rc_root.join("secret.toml");
        std::fs::create_dir_all(rc_secret.parent().unwrap()).unwrap();
        std::fs::write(&rc_secret, "secret = true\n").unwrap();
        std::os::unix::fs::symlink(&rc_secret, midi_dir.join("escape.toml")).unwrap();

        let cfg = SshConfig {
            host: rig.addr.ip().to_string(),
            port: rig.addr.port(),
            username: "audio-symlink".into(),
            key_source: KeySource::InMemory(audio_key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let audio_client = kaijutsu_client::connect_ssh_audio(cfg).await.unwrap();
        let (audio_handle, _) = audio_client.bind_audio().await.unwrap();

        let err = audio_handle
            .read_audio_config("/config/midi/devices/escape.toml")
            .await
            .expect_err("symlinked file at allowlisted audio config path must be refused");
        assert!(
            matches!(
                err,
                kaijutsu_client::RpcError::Vfs {
                    kind: kaijutsu_types::VfsErrorKind::PermissionDenied,
                    ..
                }
            ),
            "expected PermissionDenied for symlink escape, got {err:?}"
        );
    });
}
