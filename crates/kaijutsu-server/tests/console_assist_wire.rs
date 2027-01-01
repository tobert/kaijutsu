//! Console assist over the product SSH/RPC wire: the key-role gate, the
//! owner's submit, decide and stop, and what an old client still sees.
//!
//! The gate is per call: the kernel re-reads the connection's key role from
//! `auth.db` every time, so a demotion or a rebind refuses on a session that
//! is already open. Models are scripted (`MockClient`); no provider is called.

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::run_local;
use kaijutsu_client::console_assist::{Answer, AssistCallError, AssistState, ProposalOp, ProposalOutcome, Refusal};
use kaijutsu_client::{KernelHandle, KeySource, RpcClient, SshClient, SshConfig};
use kaijutsu_kernel::kernel_db::{BackendRow, CharacterModelRow, CharacterRow, ContextRow};
use kaijutsu_kernel::llm::{MockClient, Provider, stream::StreamEvent};
use kaijutsu_kernel::runtime::console_assist::{HumanOrigin, OP_CREATE_COLLABORATOR, ensure_child};
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{AskFilter, BackendId, BlockKind, BlockQuery, ContextId, ContextState, PrincipalId, Role, now_millis};
use russh::keys::{Algorithm, PrivateKey};

const TEMPLATE: &str = "helper-template";

fn done(reason: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None }
}

fn text_reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::TextEnd,
        StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
    ]
}

/// A reply that proposes a collaborator and so ends the turn.
fn propose_reply(label: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUse {
            id: "p1".into(),
            name: "propose".into(),
            input: serde_json::json!({ "op": { "type": "create_collaborator", "label": label, "template": TEMPLATE } }),
            signature: None,
        },
        done("tool_use"),
    ]
}

struct Rig {
    addr: SocketAddr,
    kernel: SharedKernel,
    auth_path: PathBuf,
    ann: PrincipalId,
    console: ContextId,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
    fingerprints: HashMap<&'static str, String>,
    _clients: std::cell::RefCell<Vec<RpcClient>>,
    /// The task running the server, and the config it runs on, so a test can
    /// stop it and boot another over the same state directory ([`Rig::reopen`]).
    server: Option<tokio::task::JoinHandle<()>>,
    config: SshServerConfig,
}

impl Rig {
    /// A server whose root character `ann` owns a console and holds three
    /// keys (`user`, `unknown`, `mcp`), plus `bob`, a character with a
    /// `user` key and no console. `script` is what the assist model says.
    async fn new(script: Vec<Vec<StreamEvent>>) -> Rig {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // A collaborator is made only from the shipped, reviewed create scripts. The
        // ephemeral rc tree strips the exec grant from `kohai/create/S10-binding.kai`,
        // so without this the pin check refuses it. In-kernel host exec stays off.
        let config = SshServerConfig::ephemeral_with_root(addr.port(), "ann").with_exec_capability();
        // Characters using the `actor` rc directory under other names need their
        // host-only authority.toml seeded directly in the ephemeral tree.
        if let Some(actor_tmpl) = kaijutsu_kernel::authority_seed::authority_template("actor") {
            let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
            for name in ["scout", "bob", TEMPLATE] {
                kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, name, actor_tmpl).unwrap();
            }
        }
        // An agent's own shell asks at PreCall for a command the shipped gate does not cover.
        common::allow_in_shipped_gate(&config, &["echo", "kj context archive"]);
        let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
        let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
        let ann = kaijutsu_kernel::KernelDb::open(&db_path)
            .unwrap().get_character_by_name("ann").unwrap().expect("ann is root").principal_id;
        let bob = PrincipalId::new();
        let scout = PrincipalId::new();
        // The ephemeral performer plays every ordinary context a test makes, so
        // its key is an agent's key for its own seat.
        let performer = kaijutsu_kernel::KernelDb::open(&db_path)
            .unwrap().get_character_by_name(common::PERFORMER).unwrap().expect("the ephemeral performer").principal_id;

        let mut keys: HashMap<&'static str, Arc<PrivateKey>> = HashMap::new();
        let mut fingerprints = HashMap::new();
        let auth = AuthDb::open(&auth_path).unwrap();
        for (name, principal, role) in [
            ("user", ann, KeyRole::User),
            ("unknown", ann, KeyRole::Unknown),
            ("mcp", ann, KeyRole::Agent),
            ("bob", bob, KeyRole::User),
            ("agent", performer, KeyRole::Unknown),
            // A second key on the agent's character, for rotation.
            ("agent2", performer, KeyRole::Unknown),
            // A actor agent, whose seat the kernel lets it create without `operator`.
            ("scout", scout, KeyRole::Unknown),
        ] {
            let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
            let fingerprint = auth.add_key(principal, key.public_key(), Some(name)).unwrap();
            auth.set_key_role(&fingerprint, role).unwrap();
            fingerprints.insert(name, fingerprint);
            keys.insert(name, key);
        }
        drop(auth);

        let (tx, rx) = tokio::sync::oneshot::channel();
        let booted = config.clone();
        let server = tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let kernel = rx.await.unwrap();

        let console = {
            let db = kernel.kernel_db.lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: bob, name: "bob".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.insert_character(&CharacterRow {
                rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: scout, name: "scout".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.insert_character(&CharacterRow {
                rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(), name: TEMPLATE.into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            match db.root_console(ann).unwrap() {
                Some(console) => console,
                None => {
                    // The same shape `seed_test_root_console` gives its fixture person.
                    let workspace = db.get_or_create_default_workspace(ann).unwrap();
                    let console = ContextId::new();
                    db.insert_context_with_document(
                        &ContextRow {
                            context_id: console, label: Some("ann-console".into()), system_prompt: None,
                            context_state: ContextState::Live, created_at: now_millis() as i64,
                            created_by: ann, forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                            demoted_at: None, paused_at: None, origin_host: None, performer: None,
                            supervisor_ctx: None, persona: None, board_id: None,
                        },
                        workspace,
                    ).unwrap();
                    db.write_context_character(console, ann, None, None).unwrap();
                    db.set_character_root_ctx(ann, Some(console)).unwrap();
                    console
                }
            }
        };
        let mock = MockClient::new("").with_scripted_stream(script);
        kernel.kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
        Rig { addr, kernel, auth_path, ann, console, keys, fingerprints, _clients: Default::default(), server: Some(server), config: booted }
    }

    /// Stop this server and boot another over the same state directory, as a
    /// restart does: the kernel, its block store and every connection are new,
    /// and only `kernel.db` and `auth.db` carry over. The assist model is not
    /// registered again.
    async fn reopen(&mut self) {
        self.kernel.kernel.stop_runtime_worker();
        let task = self.server.take().expect("a running server");
        task.abort();
        let _ = task.await;
        self._clients.borrow_mut().clear();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        self.addr = listener.local_addr().unwrap();
        let config = self.config.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.server = Some(tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        }));
        self.kernel = rx.await.expect("the reopened server boots");
    }

    /// Make ann's assist child with the scripted model, as the bootstrap
    /// that configures the assist will.
    fn configure_assist(&self) -> ContextId {
        let db = self.kernel.kernel_db.lock();
        let backend = db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(), name: "mock".into(), kind: "mock".into(), base_url: None,
            api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
            idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
        }).unwrap();
        drop(db);
        let model = CharacterModelRow {
            principal_id: PrincipalId::new(), backend_id: backend.backend_id, model: "mock-model".into(),
            max_tokens: Some(4096), temperature: None, top_p: None, effort: None, thinking_budget: None,
            thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None,
            context_cap: None, replay_phase: None,
        };
        // Test setup stands in for the RPC layer's role check.
        let origin = HumanOrigin::from_verified_user_key(self.ann);
        ensure_child(&self.kernel.kernel, &origin, self.console, model).expect("make the assist child")
    }

    async fn handle(&self, who: &'static str) -> (RpcClient, KernelHandle) {
        let mut ssh = SshClient::new(SshConfig {
            host: self.addr.ip().to_string(), port: self.addr.port(), username: who.to_string(),
            key_source: KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let channel = ssh.connect().await.expect("SSH connect");
        let mut client = RpcClient::new(channel.into_stream()).await.expect("RPC client");
        client.retain_ssh_session(ssh);
        let (handle, _) = client.bind_kernel().await.expect("bind kernel");
        (client, handle)
    }

    /// A session as `who`, kept open for the test's length.
    async fn session(&self, who: &'static str) -> KernelHandle {
        let (client, handle) = self.handle(who).await;
        self._clients.borrow_mut().push(client);
        handle
    }

    fn auth(&self) -> AuthDb {
        AuthDb::open(&self.auth_path).unwrap()
    }

    fn set_role(&self, who: &'static str, role: KeyRole) {
        assert!(self.auth().set_key_role(&self.fingerprints[who], role).unwrap());
    }

    /// A pending proposal for the current epoch, made the way `propose` makes it:
    /// with the template's pin in the payload.
    async fn proposal(&self, assist: ContextId, label: &str) -> String {
        self.proposal_from(assist, label, TEMPLATE).await
    }

    async fn proposal_from(&self, assist: ContextId, label: &str, template: &str) -> String {
        let payload = kaijutsu_kernel::runtime::console_assist::pinned_collaborator_payload_for_test(
            self.kernel.kernel.vfs(), &self.kernel.kernel_db, label, template,
        ).await.expect("pin the template");
        let db = self.kernel.kernel_db.lock();
        db.create_console_proposal(
            assist, OP_CREATE_COLLABORATOR, &payload,
            &format!("Create a context '{label}' performed by '{template}', answering to your console. It gets no prompt and starts no turn."),
        ).unwrap()
    }

    /// What a refused call must leave alone: the assist's turns and blocks, and
    /// every proposal's run state and ask status.
    fn footprint(&self, assist: ContextId, asks: &[&str]) -> (usize, usize, Vec<String>) {
        let db = self.kernel.kernel_db.lock();
        let states = asks.iter().map(|id| {
            let proposal = db.console_proposal(id).unwrap().expect("a proposal");
            let ask = db.get_approval(id).unwrap().expect("an ask");
            format!("{} {}", proposal.run_state.as_str(), ask.status)
        }).collect();
        (
            db.list_turns(assist, 100).unwrap().len(),
            self.kernel.kernel.blocks().block_snapshots(assist).unwrap().len(),
            states,
        )
    }

    fn live_contexts_labeled(&self, label: &str) -> usize {
        self.kernel.kernel_db.lock().list_all_contexts().unwrap().into_iter()
            .filter(|row| row.label.as_deref() == Some(label) && row.archived_at.is_none()).count()
    }

    async fn settle(&self, assist: ContextId) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.kernel.kernel.turn_in_flight(assist) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("the assist turn never ended");
    }

    /// Poll `status` until `pick` accepts a state.
    async fn await_state<T>(&self, handle: &KernelHandle, pick: impl Fn(&AssistState) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let state = handle.console_assist_status(self.console).await.expect("status");
            if let Some(found) = pick(&state) {
                return found;
            }
            assert!(tokio::time::Instant::now() < deadline, "no state matched; last was {state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn refused<T: std::fmt::Debug>(answer: Result<Answer<T>, AssistCallError>) -> Refusal {
    match answer.expect("the call reaches the kernel") {
        Answer::Refused(reason) => reason,
        Answer::Done(done) => panic!("expected a refusal, the kernel did it: {done:?}"),
    }
}

fn done_of<T: std::fmt::Debug>(answer: Result<Answer<T>, AssistCallError>) -> T {
    match answer.expect("the call reaches the kernel") {
        Answer::Done(done) => done,
        Answer::Refused(reason) => panic!("expected the kernel to do it, it refused: {reason:?}"),
    }
}

/// An Unknown key and a SpecializedMcp key on ann's own principal reach
/// nothing: not the state, not a submit, a decide or a stop, and the
/// assist's turns, blocks and proposals do not move.
#[test]
fn an_unknown_or_specialized_key_on_the_owners_principal_is_refused_everywhere() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("never")]).await;
        let assist = rig.configure_assist();
        let ask = rig.proposal(assist, "scribe").await;
        let before = rig.footprint(assist, &[&ask]);
        for who in ["unknown", "mcp"] {
            let handle = rig.session(who).await;
            assert_eq!(
                handle.console_assist_status(rig.console).await.unwrap(),
                AssistState::Unavailable(Refusal::NotUserKey),
                "{who}: status"
            );
            assert_eq!(refused(handle.console_assist_submit(rig.console, "make a helper").await), Refusal::NotUserKey);
            assert_eq!(refused(handle.console_assist_decide(&ask, true).await), Refusal::NotUserKey);
            assert_eq!(refused(handle.console_assist_stop(rig.console).await), Refusal::NotUserKey);
        }
        rig.settle(assist).await;
        assert_eq!(rig.footprint(assist, &[&ask]), before, "a refused call touched the assist");
        assert_eq!(rig.live_contexts_labeled("scribe"), 0);
    });
}

/// A non-owner's `user` key is refused as not the owner, for the console it
/// does not own and for a proposal it did not receive.
#[test]
fn a_user_key_on_another_principal_is_not_the_owner() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("never")]).await;
        let assist = rig.configure_assist();
        let ask = rig.proposal(assist, "scribe").await;
        let before = rig.footprint(assist, &[&ask]);
        let bob = rig.session("bob").await;
        assert_eq!(
            bob.console_assist_status(rig.console).await.unwrap(),
            AssistState::Unavailable(Refusal::NotUserKey),
            "bob: status"
        );
        assert_eq!(refused(bob.console_assist_submit(rig.console, "hi").await), Refusal::NotUserKey);
        assert_eq!(refused(bob.console_assist_decide(&ask, true).await), Refusal::NotUserKey);
        assert_eq!(refused(bob.console_assist_stop(rig.console).await), Refusal::NotUserKey);
        assert_eq!(rig.footprint(assist, &[&ask]), before);
        assert_eq!(rig.live_contexts_labeled("scribe"), 0);
    });
}

/// The whole owner path with a scripted model: not configured, then idle,
/// a submit whose turn proposes, deny, a second submit, allow, and a replay
/// of the decision.
#[test]
fn a_user_key_submits_a_proposal_and_decides_it_once() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("scribe"), propose_reply("scribe")]).await;
        let owner = rig.session("user").await;
        assert_eq!(
            owner.console_assist_status(rig.console).await.unwrap(),
            AssistState::Unavailable(Refusal::NotConfigured),
        );
        assert_eq!(refused(owner.console_assist_submit(rig.console, "make a helper").await), Refusal::NotConfigured);
        let assist = rig.configure_assist();
        assert_eq!(
            owner.console_assist_status(rig.console).await.unwrap(),
            AssistState::Idle { model: "mock-model".into() },
        );

        let first = done_of(owner.console_assist_submit(rig.console, "make a helper").await);
        assert_eq!(first.assist_ctx, assist);
        let proposal = rig.await_state(&owner, |s| match s {
            AssistState::AwaitingDecision(p) => Some(p.clone()),
            _ => None,
        }).await;
        assert_eq!(proposal.epoch, first.epoch);
        assert_eq!(proposal.op, ProposalOp::CreateCollaborator { label: "scribe".into(), template: TEMPLATE.into() });
        assert!(proposal.effect.contains("'scribe'") && proposal.effect.contains(TEMPLATE), "{}", proposal.effect);
        assert!(!proposal.undo_hint.is_empty());
        rig.settle(assist).await;

        let denied = done_of(owner.console_assist_decide(&proposal.ask_id, false).await);
        assert!(!denied.allowed);
        assert_eq!(denied.outcome, ProposalOutcome::Denied);
        assert_eq!(rig.live_contexts_labeled("scribe"), 0, "a deny makes nothing");
        match rig.await_state(&owner, |s| matches!(s, AssistState::Result(_)).then(|| s.clone())).await {
            AssistState::Result(result) => {
                assert_eq!(result.ask_id, proposal.ask_id);
                assert_eq!(result.outcome, ProposalOutcome::Denied);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(refused(owner.console_assist_decide(&proposal.ask_id, true).await), Refusal::AlreadyDecided);

        let second = done_of(owner.console_assist_submit(rig.console, "try again").await);
        assert!(second.epoch > first.epoch, "a submit opens a new epoch");
        let proposal = rig.await_state(&owner, |s| match s {
            AssistState::AwaitingDecision(p) => Some(p.clone()),
            _ => None,
        }).await;
        rig.settle(assist).await;
        let allowed = done_of(owner.console_assist_decide(&proposal.ask_id, true).await);
        assert!(allowed.allowed);
        assert_eq!(allowed.outcome, ProposalOutcome::Done, "{}", allowed.detail);
        let created = allowed.created_ctx.expect("an allow names the context it made");
        assert_eq!(rig.live_contexts_labeled("scribe"), 1);
        assert_eq!(
            rig.kernel.kernel_db.lock().get_context(created).unwrap().unwrap().label.as_deref(),
            Some("scribe"),
        );
        assert_eq!(refused(owner.console_assist_decide(&proposal.ask_id, true).await), Refusal::AlreadyDecided);
        assert_eq!(rig.live_contexts_labeled("scribe"), 1, "a replayed allow made nothing more");
        match rig.await_state(&owner, |s| matches!(s, AssistState::Result(_)).then(|| s.clone())).await {
            AssistState::Result(result) => assert_eq!(result.outcome, ProposalOutcome::Done),
            other => panic!("{other:?}"),
        }
    });
}

/// Demoting the key in auth.db takes effect on a session that is already
/// open: the next call on the same connection is refused.
#[test]
fn a_demoted_key_loses_authority_on_its_open_session() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("never")]).await;
        let assist = rig.configure_assist();
        let ask = rig.proposal(assist, "scribe").await;
        let owner = rig.session("user").await;
        assert!(matches!(owner.console_assist_status(rig.console).await.unwrap(), AssistState::AwaitingDecision(_)));
        let before = rig.footprint(assist, &[&ask]);

        rig.set_role("user", KeyRole::Unknown);
        assert_eq!(refused(owner.console_assist_decide(&ask, true).await), Refusal::NotUserKey);
        assert_eq!(refused(owner.console_assist_submit(rig.console, "again").await), Refusal::NotUserKey);
        assert_eq!(refused(owner.console_assist_stop(rig.console).await), Refusal::NotUserKey);
        assert_eq!(owner.console_assist_status(rig.console).await.unwrap(), AssistState::Unavailable(Refusal::NotUserKey));
        assert_eq!(rig.footprint(assist, &[&ask]), before);
        assert_eq!(rig.live_contexts_labeled("scribe"), 0);

        // Promoting it again restores the same session: the role is read, not cached.
        rig.set_role("user", KeyRole::User);
        assert!(matches!(owner.console_assist_status(rig.console).await.unwrap(), AssistState::AwaitingDecision(_)));
    });
}

/// A rebind is a new trust decision: the role resets to unknown, and the
/// open session is refused, whether the key stays on ann or moves.
#[test]
fn a_rebound_key_is_refused_on_its_open_session() {
    run_local(|| async {
        for to_other_principal in [false, true] {
            let rig = Rig::new(vec![propose_reply("never")]).await;
            let assist = rig.configure_assist();
            let ask = rig.proposal(assist, "scribe").await;
            let owner = rig.session("user").await;
            assert!(matches!(owner.console_assist_status(rig.console).await.unwrap(), AssistState::AwaitingDecision(_)));
            let before = rig.footprint(assist, &[&ask]);

            let target = if to_other_principal { PrincipalId::new() } else { rig.ann };
            rig.auth().rebind_key(target, rig.keys["user"].public_key(), Some("rebound")).unwrap();
            assert_eq!(rig.auth().role_for(&rig.fingerprints["user"]).unwrap(), Some((target, KeyRole::Unknown)));
            assert_eq!(refused(owner.console_assist_decide(&ask, true).await), Refusal::NotUserKey, "to other: {to_other_principal}");
            assert_eq!(refused(owner.console_assist_submit(rig.console, "hi").await), Refusal::NotUserKey);
            assert_eq!(rig.footprint(assist, &[&ask]), before);
            assert_eq!(rig.live_contexts_labeled("scribe"), 0);
        }
    });
}

/// A stop abandons the undecided proposal: a later decision is refused and
/// runs nothing, on the same connection and on a fresh one. An allowed
/// decision replayed after a reconnect is refused and makes nothing more.
#[test]
fn stop_and_replay_after_reconnect_run_nothing() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("never")]).await;
        let assist = rig.configure_assist();
        let stopped_ask = rig.proposal(assist, "scribe").await;
        let owner = rig.session("user").await;

        let receipt = done_of(owner.console_assist_stop(rig.console).await);
        assert_eq!(receipt.abandoned_ask_ids, vec![stopped_ask.clone()]);
        assert!(!receipt.turn_cancelled);
        assert_eq!(owner.console_assist_status(rig.console).await.unwrap(), AssistState::Stopped { epoch: receipt.epoch });
        let late = refused(owner.console_assist_decide(&stopped_ask, true).await);
        assert_eq!(late, Refusal::Stale);
        let (_reconnected_client, reconnected) = rig.handle("user").await;
        let late = refused(reconnected.console_assist_decide(&stopped_ask, true).await);
        assert_eq!(late, Refusal::Stale);
        assert_eq!(rig.live_contexts_labeled("scribe"), 0, "a decision after a stop made a context");
        assert_eq!(
            rig.kernel.kernel_db.lock().get_approval(&stopped_ask).unwrap().unwrap().status.as_str(),
            "abandoned",
        );

        // A new submit opens a new epoch; allow once, then replay on a new connection.
        rig.kernel.kernel_db.lock().bump_assist_epoch(assist).unwrap();
        let ask = rig.proposal(assist, "scribe").await;
        let allowed = done_of(owner.console_assist_decide(&ask, true).await);
        assert_eq!(allowed.outcome, ProposalOutcome::Done, "{}", allowed.detail);
        assert_eq!(rig.live_contexts_labeled("scribe"), 1);
        let (_again_client, again) = rig.handle("user").await;
        assert_eq!(refused(again.console_assist_decide(&ask, true).await), Refusal::AlreadyDecided);
        assert_eq!(refused(again.console_assist_decide(&ask, false).await), Refusal::AlreadyDecided);
        assert_eq!(rig.live_contexts_labeled("scribe"), 1);
    });
}

/// The ledger reads do not show an assist proposal, and the owner's other
/// calls work beside it.
#[test]
fn the_ledger_reads_show_no_assist_ask() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("never")]).await;
        let assist = rig.configure_assist();
        let ask = rig.proposal(assist, "scribe").await;
        let owner = rig.session("user").await;

        let listing = owner.list_asks(&AskFilter::default()).await.unwrap();
        assert!(listing.asks.iter().all(|summary| summary.request_id != ask), "listAsks shows an assist proposal: {:?}", listing.asks);
        assert!(owner.get_ask(&ask).await.unwrap().is_none(), "getAsk shows an assist proposal");
        assert!(!owner.list_contexts().await.unwrap().is_empty());
    });
}

/// The read gate: who may read an assist context, and what each read path
/// does when a key is demoted, rebound or removed. Contents are synthetic
/// tokens; no provider is called.
mod read_gate {
    use super::*;
    use kaijutsu_client::{FeedEvent, MidiExchangeSlot, ServerEvent, block_events_channel, context_feed_channel, turn_events_channel};
    use kaijutsu_types::{BlockId, BlockKind, BlockQuery, ContentType, DocKind, Role, Status};
    use tokio::sync::{broadcast, mpsc};

    const SECRET: &str = "AMBER-HERON-9";
    const ORDINARY: &str = "COBALT-FINCH-3";
    const QUIET: Duration = Duration::from_millis(400);

    impl Rig {
        fn ensure_doc(&self, ctx: ContextId) {
            use kaijutsu_kernel::BlockStoreError;
            match self.kernel.kernel.blocks().create_document_in_workspace(ctx, DocKind::Conversation, None, None) {
                Ok(()) | Err(BlockStoreError::DocumentAlreadyExists(_)) => {}
                Err(error) => panic!("document for {ctx}: {error}"),
            }
        }

        /// A block of `text` at the tail of `ctx`, authored by ann.
        fn plant(&self, ctx: ContextId, text: &str) -> BlockId {
            self.ensure_doc(ctx);
            let blocks = self.kernel.kernel.blocks();
            blocks.insert_block_as(
                ctx, None, blocks.last_block_id(ctx).as_ref(), Role::User, BlockKind::Text,
                text, Status::Done, ContentType::Plain, Some(self.ann),
            ).expect("plant a block")
        }

        /// An ordinary context under ann's console, performed by a stranger.
        fn plain_ctx(&self, label: &str) -> ContextId {
            let ctx = ContextId::new();
            let db = self.kernel.kernel_db.lock();
            let workspace = db.get_or_create_default_workspace(self.ann).unwrap();
            db.insert_context_with_document(
                &ContextRow {
                    context_id: ctx, label: Some(label.into()), system_prompt: None,
                    context_state: ContextState::Live, created_at: now_millis() as i64,
                    created_by: self.ann, forked_from: Some(self.console), fork_kind: None, archived_at: None,
                    workspace_id: None, preset_id: None, concluded_at: None, last_activity_at: None,
                    promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None, origin_host: None, performer: None,
                    supervisor_ctx: None, persona: None, board_id: None,
                },
                workspace,
            ).unwrap();
            drop(db);
            self.ensure_doc(ctx);
            self.kernel.kernel.drift().write().register(ctx, Some(label), Some(self.console), self.ann).expect("register the context");
            ctx
        }

        /// A second person's assist context, made at the table level the way
        /// `ensure_child` leaves it: an internal actor performs it and the
        /// assist table names the owner.
        fn private_ctx_of(&self, owner: PrincipalId) -> ContextId {
            let ctx = ContextId::new();
            let db = self.kernel.kernel_db.lock();
            let actor = db.ensure_internal_actor(owner).unwrap();
            let workspace = db.get_or_create_default_workspace(self.ann).unwrap();
            db.insert_context_with_document(
                &ContextRow {
                    context_id: ctx, label: Some("their-assist".into()), system_prompt: None,
                    context_state: ContextState::Live, created_at: now_millis() as i64,
                    created_by: owner, forked_from: Some(self.console), fork_kind: None, archived_at: None,
                    workspace_id: None, preset_id: None, concluded_at: None, last_activity_at: None,
                    promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None, origin_host: None, performer: Some(actor),
                    supervisor_ctx: None, persona: None, board_id: None,
                },
                workspace,
            ).unwrap();
            db.register_console_assist(ctx, owner, self.console, actor).unwrap();
            drop(db);
            self.ensure_doc(ctx);
            ctx
        }

        fn bob(&self) -> PrincipalId {
            self.auth().list_all_keys().unwrap().into_iter()
                .find(|key| key.fingerprint == self.fingerprints["bob"]).unwrap().principal_id
        }
    }

    /// Everything a feed delivered, until it goes quiet.
    async fn drain(rx: &mut mpsc::Receiver<FeedEvent>) -> Vec<FeedEvent> {
        let mut seen = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout(QUIET, rx.recv()).await {
            seen.push(event);
        }
        seen
    }

    fn feed_mentions(events: &[FeedEvent], token: &str) -> bool {
        events.iter().any(|event| matches!(event, FeedEvent::Changed(_)) && format!("{event:?}").contains(token))
    }

    fn feed_ended(events: &[FeedEvent]) -> bool {
        events.iter().any(|event| matches!(event, FeedEvent::Terminated { .. }))
    }

    /// Block inserts on a firehose, as `(context, content)`, until it goes quiet.
    async fn drain_blocks(rx: &mut broadcast::Receiver<ServerEvent>) -> Vec<(ContextId, String)> {
        let mut seen = Vec::new();
        while let Ok(Ok(event)) = tokio::time::timeout(QUIET, rx.recv()).await {
            if let ServerEvent::BlockInserted { context_id, block } = event {
                seen.push((context_id, block.content.clone()));
            }
        }
        seen
    }

    fn mentions(seen: &[(ContextId, String)], ctx: ContextId) -> bool {
        seen.iter().any(|(c, _)| *c == ctx)
    }

    /// An error with the context's id masked, so two refusals compare by wording.
    fn wording(error: impl std::fmt::Display, ctx: ContextId) -> String {
        error.to_string().replace(&ctx.to_string(), "X").replace(&ctx.to_hex(), "X")
    }

    async fn nothing_for(handle: &KernelHandle, assist: ContextId, who: &str) {
        let ghost = ContextId::new();
        let refused = handle.get_blocks(assist, &BlockQuery::All).await.expect_err(&format!("{who}: get_blocks"));
        let absent = handle.get_blocks(ghost, &BlockQuery::All).await.expect_err("an absent context is an error");
        assert_eq!(wording(&refused, assist), wording(&absent, ghost), "{who}: get_blocks tells assist from absent");
        assert!(!refused.to_string().contains(SECRET));
        let refused = handle.get_context_version(assist).await.expect_err(&format!("{who}: version"));
        let absent = handle.get_context_version(ghost).await.expect_err("absent");
        assert_eq!(wording(&refused, assist), wording(&absent, ghost), "{who}: version");
    }

    async fn subscribe_sees_nothing(rig: &Rig, handle: &KernelHandle, assist: ContextId, who: &str) {
        let (observer, mut rx) = context_feed_channel(64);
        handle.subscribe_context(assist, observer).await.expect("a refused subscribe looks like any other");
        rig.plant(assist, "after the subscribe");
        let seen = drain(&mut rx).await;
        assert!(!feed_mentions(&seen, "after the subscribe") && !feed_mentions(&seen, SECRET), "{who}: the feed delivered: {seen:?}");
    }

    #[test]
    fn foreign_principal_get_blocks_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            rig.plant(assist, SECRET);
            let bob = rig.session("bob").await;
            nothing_for(&bob, assist, "bob").await;
        });
    }

    #[test]
    fn foreign_principal_subscribe_context_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let bob = rig.session("bob").await;
            subscribe_sees_nothing(&rig, &bob, assist, "bob").await;
        });
    }

    #[test]
    fn same_principal_unknown_key_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            rig.plant(assist, SECRET);
            let handle = rig.session("unknown").await;
            nothing_for(&handle, assist, "unknown").await;
            subscribe_sees_nothing(&rig, &handle, assist, "unknown").await;
        });
    }

    #[test]
    fn same_principal_specialized_mcp_key_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            rig.plant(assist, SECRET);
            let handle = rig.session("mcp").await;
            nothing_for(&handle, assist, "mcp").await;
            subscribe_sees_nothing(&rig, &handle, assist, "mcp").await;
        });
    }

    /// Control: the owner's `user` key reads blocks, history and the live feed,
    /// lists the context, and still runs the console assist verbs.
    #[test]
    fn owner_user_key_allowed() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            rig.plant(assist, SECRET);
            let owner = rig.session("user").await;
            let blocks = owner.get_blocks(assist, &BlockQuery::All).await.unwrap();
            assert!(blocks.iter().any(|b| b.content == SECRET));
            assert!(owner.get_context_version(assist).await.unwrap() > 0);
            assert!(owner.list_contexts().await.unwrap().iter().any(|c| c.id == assist), "the owner's list shows the assist");

            let (observer, mut rx) = context_feed_channel(64);
            owner.subscribe_context(assist, observer).await.unwrap();
            rig.plant(assist, "live line");
            let seen = drain(&mut rx).await;
            assert!(feed_mentions(&seen, "live line"), "the owner's feed delivered nothing: {seen:?}");
            assert!(matches!(owner.console_assist_status(rig.console).await.unwrap(), AssistState::Idle { .. }));
        });
    }

    /// Demotion ends a live dedicated feed on its next event, delivers nothing
    /// after it, and leaves the connection working.
    #[test]
    fn demotion_during_live_subscription_ends_dedicated_feed() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let owner = rig.session("user").await;
            let (observer, mut rx) = context_feed_channel(64);
            owner.subscribe_context(assist, observer).await.unwrap();
            rig.plant(assist, "before demotion");
            assert!(feed_mentions(&drain(&mut rx).await, "before demotion"), "control: the feed was live");

            rig.set_role("user", KeyRole::Unknown);
            rig.plant(assist, SECRET);
            let seen = drain(&mut rx).await;
            assert!(!feed_mentions(&seen, SECRET), "an event arrived after the demotion: {seen:?}");
            assert!(feed_ended(&seen), "the feed was not ended: {seen:?}");
            // The connection stays up: an ordinary read still works.
            let plain = rig.plain_ctx("ordinary");
            rig.plant(plain, ORDINARY);
            assert!(owner.get_blocks(plain, &BlockQuery::All).await.unwrap().iter().any(|b| b.content == ORDINARY));
            assert!(owner.get_blocks(assist, &BlockQuery::All).await.is_err());
        });
    }

    /// A rebind resets the key, so the feed ends and the rebound key cannot
    /// read the assist, nor the one of the person it was rebound to.
    #[test]
    fn rebind_during_live_subscription_ends_feed() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let bobs = rig.private_ctx_of(rig.bob());
            rig.plant(bobs, SECRET);
            let owner = rig.session("user").await;
            let (observer, mut rx) = context_feed_channel(64);
            owner.subscribe_context(assist, observer).await.unwrap();
            rig.plant(assist, "before rebind");
            assert!(feed_mentions(&drain(&mut rx).await, "before rebind"));

            rig.auth().rebind_key(rig.bob(), rig.keys["user"].public_key(), Some("rebound")).unwrap();
            rig.plant(assist, SECRET);
            let seen = drain(&mut rx).await;
            assert!(!feed_mentions(&seen, SECRET), "{seen:?}");
            assert!(feed_ended(&seen), "{seen:?}");
            // Rebound to bob, with an unknown role: it reads neither assist.
            assert!(owner.get_blocks(assist, &BlockQuery::All).await.is_err());
            assert!(owner.get_blocks(bobs, &BlockQuery::All).await.is_err(), "the rebound key read the new principal's assist");
            // Control: bob's own user key does read his assist, not ann's.
            let bob = rig.session("bob").await;
            assert!(bob.get_blocks(bobs, &BlockQuery::All).await.unwrap().iter().any(|b| b.content == SECRET));
            assert!(bob.get_blocks(assist, &BlockQuery::All).await.is_err());
        });
    }

    #[test]
    fn removed_key_during_subscription_ends_feed() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let owner = rig.session("user").await;
            let (observer, mut rx) = context_feed_channel(64);
            owner.subscribe_context(assist, observer).await.unwrap();
            rig.plant(assist, "before removal");
            assert!(feed_mentions(&drain(&mut rx).await, "before removal"));

            assert!(rig.auth().remove_key(&rig.fingerprints["user"]).unwrap());
            rig.plant(assist, SECRET);
            let seen = drain(&mut rx).await;
            assert!(!feed_mentions(&seen, SECRET), "{seen:?}");
            assert!(feed_ended(&seen), "{seen:?}");
            assert!(owner.get_blocks(assist, &BlockQuery::All).await.is_err());
        });
    }

    /// What reached a [`HeldObserver`].
    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Changed,
        Terminated,
    }

    /// A feed observer that reports each call and holds its answer to the
    /// first delivery, so the feed waits on it while the test acts.
    struct HeldObserver {
        calls: mpsc::UnboundedSender<Call>,
        release: std::cell::RefCell<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[allow(refining_impl_trait)]
    impl kaijutsu_client::ui_capnp::context_observer::Server for HeldObserver {
        fn on_context_changed(
            self: std::rc::Rc<Self>,
            _: kaijutsu_client::ui_capnp::context_observer::OnContextChangedParams,
            _: kaijutsu_client::ui_capnp::context_observer::OnContextChangedResults,
        ) -> capnp::capability::Promise<(), capnp::Error> {
            let _ = self.calls.send(Call::Changed);
            let held = self.release.borrow_mut().take();
            capnp::capability::Promise::from_future(async move {
                if let Some(release) = held {
                    release.await.map_err(|_| capnp::Error::failed("the test dropped the release".into()))?;
                }
                Ok(())
            })
        }

        fn on_terminated(
            self: std::rc::Rc<Self>,
            _: kaijutsu_client::ui_capnp::context_observer::OnTerminatedParams,
            _: kaijutsu_client::ui_capnp::context_observer::OnTerminatedResults,
        ) -> capnp::capability::Promise<(), capnp::Error> {
            let _ = self.calls.send(Call::Terminated);
            capnp::capability::Promise::ok(())
        }
    }

    async fn next_call(called: &mut mpsc::UnboundedReceiver<Call>) -> Call {
        tokio::time::timeout(Duration::from_secs(10), called.recv()).await.expect("the feed called").expect("the observer lives")
    }

    /// Events already queued when the key is demoted are not delivered.
    #[test]
    fn no_queued_delivery_after_revoke() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let owner = rig.session("user").await;
            let (calls, mut called) = mpsc::unbounded_channel();
            let (release, held) = tokio::sync::oneshot::channel();
            let observer = HeldObserver { calls, release: std::cell::RefCell::new(Some(held)) };
            owner.subscribe_context(assist, capnp_rpc::new_client(observer)).await.unwrap();
            rig.plant(assist, "before demotion");
            assert_eq!(next_call(&mut called).await, Call::Changed, "control: the feed was live");
            // The feed now waits for that answer. The secret queues behind it,
            // and the demotion is in place before the feed looks again.
            rig.plant(assist, SECRET);
            rig.set_role("user", KeyRole::Unknown);
            release.send(()).unwrap();
            assert_eq!(next_call(&mut called).await, Call::Terminated, "a queued event was delivered after the demotion");
        });
    }

    /// Both firehoses drop a non-owner's view of the assist and keep the rest
    /// flowing; the owner's `user` key gets both.
    #[test]
    fn firehose_filters_assist_events() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let plain = rig.plain_ctx("ordinary");
            let filter = kaijutsu_types::BlockEventFilter::default();
            let mut taps = Vec::new();
            for who in ["user", "bob", "unknown", "mcp"] {
                let handle = rig.session(who).await;
                let (filtered_cb, filtered_rx) = block_events_channel(256, MidiExchangeSlot::new());
                handle.subscribe_blocks_filtered(filtered_cb, &filter, &format!("tap-{who}")).await.unwrap();
                taps.push((who, filtered_rx));
            }
            rig.plant(assist, SECRET);
            rig.plant(plain, ORDINARY);
            rig.plant(assist, "second secret");
            rig.plant(plain, "second ordinary");
            for (who, mut filtered_rx) in taps {
                for (which, rx) in [("subscribe_blocks_filtered", &mut filtered_rx)] {
                    let seen = drain_blocks(rx).await;
                    assert!(seen.iter().any(|(c, t)| *c == plain && t == "second ordinary"), "{who} {which}: the stream stopped flowing: {seen:?}");
                    if who == "user" {
                        assert!(mentions(&seen, assist), "{which}: the owner lost the assist: {seen:?}");
                    } else {
                        assert!(!mentions(&seen, assist), "{who} {which}: assist events leaked: {seen:?}");
                    }
                }
            }
        });
    }

    /// A firehose already open when the assist context is made sees none of
    /// its first blocks: the context is private from its first row.
    #[test]
    fn no_first_event_leak_for_new_assist_ctx() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let plain = rig.plain_ctx("ordinary");
            let bob = rig.session("bob").await;
            let owner = rig.session("user").await;
            let (cb, mut bob_rx) = block_events_channel(256, MidiExchangeSlot::new());
            bob.subscribe_blocks_filtered(cb, &Default::default(), "all-bob").await.unwrap();
            let (cb, mut owner_rx) = block_events_channel(256, MidiExchangeSlot::new());
            owner.subscribe_blocks_filtered(cb, &Default::default(), "all-owner").await.unwrap();
            let (turn_cb, mut turns) = turn_events_channel(64);
            bob.subscribe_turn_events(turn_cb).await.unwrap();

            let assist = rig.configure_assist();
            rig.plant(plain, ORDINARY);
            let seen = drain_blocks(&mut bob_rx).await;
            assert!(seen.iter().any(|(c, t)| *c == plain && t == ORDINARY), "control: bob's stream flows: {seen:?}");
            assert!(!mentions(&seen, assist), "bob saw the first events of the assist: {seen:?}");
            assert!(mentions(&drain_blocks(&mut owner_rx).await, assist), "control: the owner sees the new assist");
            while let Ok(event) = turns.try_recv() {
                assert!(!format!("{event:?}").contains(&assist.to_string()), "a turn event of the assist reached bob");
            }
        });
    }

    #[test]
    fn list_contexts_hides_assist_from_non_owner() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let plain = rig.plain_ctx("ordinary");
            for who in ["bob", "unknown", "mcp"] {
                let listed = rig.session(who).await.list_contexts().await.unwrap();
                assert!(listed.iter().all(|c| c.id != assist), "{who} listed the assist");
                assert!(listed.iter().any(|c| c.id == plain), "{who}: control, an ordinary context is listed");
            }
            let listed = rig.session("user").await.list_contexts().await.unwrap();
            assert!(listed.iter().any(|c| c.id == assist) && listed.iter().any(|c| c.id == plain));
        });
    }

    /// A kj call into the assist context, from anyone who is not the assist
    /// turn, reads as a context that is not there. This covers `execute_kj`,
    /// and with it fork and the verbs that read, from a stranger, from the
    /// owner's non-`user` keys, and from the owner's `user` key, which the kj
    /// layer also treats as `other`.
    #[test]
    fn execute_kj_into_assist_is_refused_for_fork_and_reads() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let id = rig.plant(assist, SECRET);
            let before = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len();
            for who in ["bob", "unknown", "mcp", "user"] {
                let handle = rig.session(who).await;
                for argv in [
                    vec!["fork".to_string(), "-n".into(), "copy".into()],
                    vec!["block".into(), "list".into()],
                    vec!["block".into(), "read".into(), id.to_key()],
                    vec!["drift".into(), "pull".into(), assist.to_hex()],
                ] {
                    match handle.execute_kj(assist, &argv).await {
                        Err(error) => assert!(!error.to_string().contains(SECRET), "{who} {argv:?}"),
                        Ok(result) => assert!(
                            result.exit_code != 0 && !result.stdout.contains(SECRET) && !result.stderr.contains(SECRET),
                            "{who} {argv:?} read the assist: {} {}", result.stdout, result.stderr,
                        ),
                    }
                }
            }
            assert_eq!(rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len(), before, "a fork made a context");
            // From a model context elsewhere, naming the assist.
            let plain = rig.plain_ctx("ordinary");
            let bob = rig.session("bob").await;
            // Bob holds neither this context nor its owner's key, so the gate may refuse before the read.
            match bob.execute_kj(plain, &["block".to_string(), "read".into(), id.to_key()]).await {
                Err(error) => assert!(!error.to_string().contains(SECRET), "{error}"),
                Ok(result) => assert!(result.exit_code != 0 && !result.stdout.contains(SECRET), "{} {}", result.stdout, result.stderr),
            }
        });
    }

    /// A copy performed by the internal actor is as private as its source.
    #[test]
    fn fork_of_assist_is_private() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let assist = rig.configure_assist();
            let copy = rig.plain_ctx("assist-copy");
            let actor = {
                let db = rig.kernel.kernel_db.lock();
                db.console_assist_for_context(assist).unwrap().map(|row| row.actor).unwrap()
            };
            rig.kernel.kernel_db.lock().update_performer(copy, Some(actor)).unwrap();
            rig.plant(copy, SECRET);
            let bob = rig.session("bob").await;
            nothing_for(&bob, copy, "bob").await;
            assert!(bob.list_contexts().await.unwrap().iter().all(|c| c.id != copy));
            let owner = rig.session("user").await;
            assert!(owner.get_blocks(copy, &BlockQuery::All).await.unwrap().iter().any(|b| b.content == SECRET));
        });
    }

    /// Proposals stay off the generic ledger for everyone: the asks list, the
    /// single-ask read and the ledger push show no console assist ask.
    #[test]
    fn ledger_has_no_console_assist_asks() {
        run_local(|| async {
            let rig = Rig::new(vec![propose_reply("never")]).await;
            let assist = rig.configure_assist();
            let ask = rig.proposal(assist, "scribe").await;
            for who in ["user", "bob", "unknown", "mcp"] {
                let handle = rig.session(who).await;
                if matches!(who, "user" | "bob") {
                    let listing = handle.list_asks(&AskFilter::default()).await.unwrap();
                    assert!(listing.asks.iter().all(|a| a.request_id != ask), "{who}: listAsks");
                    assert!(handle.get_ask(&ask).await.unwrap().is_none(), "{who}: getAsk");
                    let (cb, mut pushes) = kaijutsu_client::ledger_events_channel(16);
                    handle.subscribe_ledger_events(cb, 0).await.unwrap();
                    while let Ok(Ok(push)) = tokio::time::timeout(QUIET, pushes.recv()).await {
                        assert!(push.asks.iter().all(|a| a.request_id != ask), "{who}: ledger push");
                    }
                } else {
                    let err = handle.list_asks(&AskFilter::default()).await.unwrap_err();
                    assert!(err.to_string().contains("kaijutsu-control"), "{who}: listAsks: {err:?}");
                    let err = handle.get_ask(&ask).await.unwrap_err();
                    assert!(err.to_string().contains("kaijutsu-control"), "{who}: getAsk: {err:?}");
                    let (cb, _pushes) = kaijutsu_client::ledger_events_channel(16);
                    let err = handle.subscribe_ledger_events(cb, 0).await.unwrap_err();
                    assert!(err.to_string().contains("kaijutsu-control"), "{who}: subscribe: {err:?}");
                }
            }
        });
    }

    /// Ordinary contexts read, subscribe and stream as before, for every role.
    #[test]
    fn ordinary_feeds_unchanged() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let plain = rig.plain_ctx("ordinary");
            for who in ["user", "bob", "unknown", "mcp"] {
                let handle = rig.session(who).await;
                rig.plant(plain, &format!("{ORDINARY}-{who}"));
                assert!(handle.get_blocks(plain, &BlockQuery::All).await.unwrap().iter().any(|b| b.content == format!("{ORDINARY}-{who}")), "{who}");
                assert!(handle.get_context_version(plain).await.unwrap() > 0);
                let (observer, mut rx) = context_feed_channel(64);
                handle.subscribe_context(plain, observer).await.unwrap();
                rig.plant(plain, &format!("live-{who}"));
                assert!(feed_mentions(&drain(&mut rx).await, &format!("live-{who}")), "{who}: the feed");
            }
        });
    }

    /// The owner's TUI path on the assist context, with a `user` key: the
    /// snapshot, the feed and the console assist verbs the pane uses.
    #[test]
    fn owner_tui_path_works() {
        run_local(|| async {
            let rig = Rig::new(vec![propose_reply("scribe")]).await;
            let assist = rig.configure_assist();
            let owner = rig.session("user").await;
            let (observer, mut rx) = context_feed_channel(64);
            owner.subscribe_context(assist, observer).await.unwrap();
            let (blocks, version) = owner.get_blocks_versioned(assist, &BlockQuery::All).await.unwrap();
            assert!(!blocks.is_empty() && version > 0);
            let submitted = done_of(owner.console_assist_submit(rig.console, "make a helper").await);
            assert_eq!(submitted.assist_ctx, assist);
            let seen = drain(&mut rx).await;
            assert!(feed_mentions(&seen, "make a helper"), "the pane's feed missed the owner's own input: {seen:?}");
            assert!(!feed_ended(&seen));
        });
    }
}

/// A character running the shipped `collaborator` rc directory, with the
/// scripted model, so a person's submit to it runs a turn.
const COLLABORATOR_TEMPLATE: &str = "collab-template";

impl Rig {
    fn install_collaborator_template(&self) {
        if let Some(collab_tmpl) = kaijutsu_kernel::authority_seed::authority_template("collaborator") {
            let rc_root = self.config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(
                &rc_root,
                COLLABORATOR_TEMPLATE,
                collab_tmpl,
            ).unwrap();
        }
        let principal = PrincipalId::new();
        let db = self.kernel.kernel_db.lock();
        db.insert_character(&CharacterRow {
            rc_dir: Some("collaborator".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: principal, name: COLLABORATOR_TEMPLATE.into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let backend = db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(), name: "mock".into(), kind: "mock".into(), base_url: None,
            api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
            idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
        }).unwrap();
        db.set_character_model(&CharacterModelRow {
            principal_id: principal, backend_id: backend.backend_id, model: "mock-model".into(),
            max_tokens: Some(4096), temperature: None, top_p: None, effort: None, thinking_budget: None,
            thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None,
            context_cap: None, replay_phase: None,
        }).unwrap();
    }

    /// The owner allows once and gets a collaborator made from the shipped
    /// `collaborator` template. No operator grant is made anywhere.
    async fn allow_once_collaborator(&self, owner: &KernelHandle) -> ContextId {
        self.install_collaborator_template();
        let assist = self.configure_assist();
        let ask = self.proposal_from(assist, "scribe", COLLABORATOR_TEMPLATE).await;
        let allowed = done_of(owner.console_assist_decide(&ask, true).await);
        assert_eq!(allowed.outcome, ProposalOutcome::Done, "{}", allowed.detail);
        allowed.created_ctx.expect("an allow names the context it made")
    }

    async fn await_turn_end(&self, ctx: ContextId) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.kernel.kernel.turn_in_flight(ctx) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("the collaborator turn never ended");
    }
}

/// The owner's ordinary seat types into and submits to a collaborator made by
/// allow-once, with no operator grant, and a turn runs on the scripted model.
/// The model's tools are still exactly `done` (the kernel test pins the bound
/// and offered sets); here the person path alone is shown to work.
#[test]
fn the_owner_submits_to_a_collaborator_made_by_allow_once_with_no_grant() {
    run_local(|| async {
        let rig = Rig::new(vec![text_reply("collaborator reply")]).await;
        let owner = rig.session("user").await;
        let created = rig.allow_once_collaborator(&owner).await;
        owner.join_context(created, "owner-seat").await.unwrap();

        owner.edit_input(created, 0, "hello scribe", 0).await.expect("the owner types into the collaborator's draft");
        assert_eq!(owner.get_input_state(created).await.unwrap().content, "hello scribe");
        owner.submit_input(created, false).await.expect("the owner submits to the collaborator");
        rig.await_turn_end(created).await;

        let blocks = owner.get_blocks(created, &BlockQuery::All).await.unwrap();
        assert!(
            blocks.iter().any(|b| b.role == Role::User && b.kind == BlockKind::Text && b.content == "hello scribe"),
            "the submitted prompt is in the context: {blocks:?}",
        );
        assert!(
            blocks.iter().any(|b| b.role == Role::Model && b.content.contains("collaborator reply")),
            "the scripted model answered: {blocks:?}",
        );
    });
}

/// Who may type into a context. The owner is the live root person at the top
/// of the context's supervisor chain, and only that person's `user` key, re-read
/// from `auth.db` on every call, edits, submits, prompts or runs a shell
/// there. A refusal reads as a context that does not exist, and it comes
/// before anything is written.
mod input_authority {
    use super::*;
    use kaijutsu_client::RpcError;
    use kaijutsu_types::{BlockSnapshot, Status};

    impl Rig {
        /// Let the ephemeral performer run the scripted mock model, so a
        /// context made as it can take a turn.
        fn performer_runs_the_mock(&self) {
            let db = self.kernel.kernel_db.lock();
            let backend = db.upsert_backend(&BackendRow {
                backend_id: BackendId::new(), name: "mock".into(), kind: "mock".into(), base_url: None,
                api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
                idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
            }).unwrap();
            let performer = db.get_character_by_name(common::PERFORMER).unwrap().expect("the ephemeral performer");
            db.set_character_model(&CharacterModelRow {
                principal_id: performer.principal_id, backend_id: backend.backend_id, model: "mock-model".into(),
                max_tokens: Some(4096), temperature: None, top_p: None, effort: None, thinking_budget: None,
                thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None,
                context_cap: None, replay_phase: None,
            }).unwrap();
        }

        /// An ordinary model-performed context under ann's console, made by ann.
        async fn ordinary(&self, owner: &KernelHandle, label: &str) -> ContextId {
            self.performer_runs_the_mock();
            let ctx = common::create_context(owner, label).await.expect("create the context");
            owner.join_context(ctx, "owner-seat").await.unwrap();
            ctx
        }

        fn blocks_of(&self, ctx: ContextId) -> Vec<BlockSnapshot> {
            // A context row made straight in the database has no block document yet.
            self.kernel.kernel.blocks().block_snapshots(ctx).unwrap_or_default()
        }

        /// What a refused call must leave alone: every block, and every turn.
        fn state_of(&self, ctx: ContextId) -> (Vec<(Role, Status, String)>, usize) {
            let blocks = self.blocks_of(ctx).into_iter().map(|b| (b.role, b.status, b.content)).collect();
            (blocks, self.kernel.kernel_db.lock().list_turns(ctx, 100).unwrap().len())
        }

        fn bob_principal(&self) -> PrincipalId {
            self.auth().role_for(&self.fingerprints["bob"]).unwrap().unwrap().0
        }
    }

    /// The message a refused caller sees.
    fn said<T: std::fmt::Debug>(result: Result<T, RpcError>) -> String {
        match result {
            Ok(done) => panic!("expected a refusal, the kernel did it: {done:?}"),
            Err(RpcError::Refused(refusal)) => format!("{:?}|{}|{}|{:?}", refusal.kind, refusal.reason, refusal.subject, refusal.remedy),
            Err(other) => other.to_string(),
        }
    }

    fn has_user_block(blocks: &[BlockSnapshot], text: &str) -> bool {
        blocks.iter().any(|b| b.role == Role::User && b.status != Status::Draft && b.content == text)
    }

    #[test]
    fn other_principal_user_key_cannot_edit_or_submit() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            ann.edit_input(ctx, 0, "mine", 0).await.expect("the owner types");
            let before = rig.state_of(ctx);

            let bob = rig.session("bob").await;
            assert!(bob.edit_input(ctx, 0, "forged", 0).await.is_err(), "a stranger's edit must be refused");
            assert!(bob.submit_input(ctx, false).await.is_err(), "a stranger's submit must be refused");
            rig.settle(ctx).await;

            assert_eq!(rig.state_of(ctx), before, "a refused call wrote a draft or a user block, or started a turn");
            assert_eq!(ann.get_input_state(ctx).await.unwrap().content, "mine", "the owner's draft was touched");
        });
    }

    #[test]
    fn owner_unknown_key_refused() {
        run_local(|| async { owner_without_a_user_key_is_refused("unknown").await });
    }

    #[test]
    fn owner_specialized_mcp_key_refused() {
        run_local(|| async { owner_without_a_user_key_is_refused("mcp").await });
    }

    /// The key is ann's principal's, so it shares her draft: a submit that got
    /// through would send what she typed.
    async fn owner_without_a_user_key_is_refused(who: &'static str) {
        let rig = Rig::new(vec![text_reply("ran"), text_reply("ran")]).await;
        let ann = rig.session("user").await;
        let ctx = rig.ordinary(&ann, "owned-by-ann").await;
        ann.edit_input(ctx, 0, "mine", 0).await.unwrap();
        let before = rig.state_of(ctx);

        let key = rig.session(who).await;
        assert!(key.edit_input(ctx, 4, " more", 0).await.is_err(), "{who}: edit");
        assert!(key.submit_input(ctx, false).await.is_err(), "{who}: submit");
        assert!(key.prompt("sneaky", ctx).await.is_err(), "{who}: prompt");
        rig.settle(ctx).await;
        assert_eq!(rig.state_of(ctx), before, "{who}: a refused call changed the context");
    }

    #[test]
    fn owner_user_key_allowed() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("first reply"), text_reply("second reply")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;

            ann.edit_input(ctx, 0, "typed", 0).await.expect("the owner's user key types");
            ann.submit_input(ctx, false).await.expect("the owner's user key submits");
            rig.settle(ctx).await;
            let blocks = rig.blocks_of(ctx);
            assert!(has_user_block(&blocks, "typed"), "{blocks:?}");
            assert!(blocks.iter().any(|b| b.role == Role::Model && b.content.contains("first reply")), "the scripted model answered: {blocks:?}");

            ann.prompt("prompted", ctx).await.expect("the owner's user key prompts");
            rig.settle(ctx).await;
            let blocks = rig.blocks_of(ctx);
            assert!(has_user_block(&blocks, "prompted"), "{blocks:?}");
            assert!(blocks.iter().any(|b| b.role == Role::Model && b.content.contains("second reply")), "{blocks:?}");
        });
    }

    #[test]
    fn prompt_other_principal_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let before = rig.state_of(ctx);
            let bob = rig.session("bob").await;
            assert!(bob.prompt("hijack", ctx).await.is_err());
            rig.settle(ctx).await;
            assert_eq!(rig.state_of(ctx), before, "a stranger's prompt wrote a block or started a turn");
        });
    }

    #[test]
    fn shell_execute_other_principal_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let before = rig.state_of(ctx);
            let bob = rig.session("bob").await;
            assert!(bob.shell_execute("echo stranger", ctx, false).await.is_err());
            for who in ["unknown", "mcp"] {
                let key = rig.session(who).await;
                assert!(key.shell_execute("echo keyless", ctx, false).await.is_err(), "{who}");
            }
            assert_eq!(rig.state_of(ctx), before, "a refused shell_execute wrote a command block");
        });
    }

    #[test]
    fn shell_execute_owner_user_key_allowed() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let (_, output, status) = common::shell_exec_wait(&ann, "echo from-the-owner", ctx).await;
            assert_eq!(status, Status::Done);
            assert!(output.contains("from-the-owner"), "{output}");
        });
    }

    /// The shell door and the REPL door, asked on each invocation. The shell
    /// door takes the owner's user key or the connection's own seat; the REPL
    /// takes the owner's user key alone. Either refusal reads as a context that
    /// is not there.
    mod shell_and_repl_doors {
        use super::*;
        use kaijutsu_types::BlockId;
        use kaijutsu_kernel::mcp::{AskSpec, CallContext, GlobPattern, Hook, HookAction, HookBody, HookEntry, HookId, KernelCallParams, KernelToolResult, McpResult};

        /// Join `ctx` as `who` and run on the shell door.
        async fn shell(rig: &Rig, who: &'static str, ctx: ContextId) -> Result<BlockId, RpcError> {
            let key = rig.session(who).await;
            key.join_context(ctx, who).await.expect("joining names a context, it does not run in it");
            key.shell_execute("echo through-the-shell", ctx, false).await
        }

        /// Attach as `who` and run on the REPL door.
        async fn repl(rig: &Rig, who: &'static str, ctx: ContextId) -> Result<String, RpcError> {
            let key = rig.session(who).await;
            let attached = key.repl_attach(ctx, who).await?;
            key.repl_exec(attached.repl_id, "echo through-the-repl").await.map(|reply| format!("{:?}", reply.entry))
        }

        #[test]
        fn a_stranger_and_the_owners_non_user_keys_are_refused_on_both_doors() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                let before = rig.state_of(ctx);
                for who in ["bob", "unknown", "mcp"] {
                    let said = said(shell(&rig, who, ctx).await);
                    assert!(said.contains("context not found"), "{who}: shell: {said}");
                    let refused = repl(&rig, who, ctx).await;
                    assert!(
                        refused.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")),
                        "{who}: repl: {refused:?}"
                    );
                }
                assert_eq!(rig.state_of(ctx), before);
            });
        }

        #[test]
        fn the_owners_user_key_runs_on_both_doors() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                shell(&rig, "user", ctx).await.expect("the owner's user key runs a shell command");
                let entry = repl(&rig, "user", ctx).await.expect("the owner's user key runs the REPL");
                assert!(entry.contains("through-the-repl"), "{entry}");
            });
        }

        /// The seat is the shell door's second way in. The REPL is a person's
        /// terminal and does not take it.
        #[test]
        fn the_agents_own_seat_runs_the_shell_door_and_not_the_repl() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "agent-seat").await;
                let seat = rig.session("agent").await;
                let (_, output, status) = common::shell_exec_wait(&seat, "echo through-the-shell", ctx).await;
                assert_eq!(status, Status::Done, "the agent's own seat runs a shell command: {output}");
                let before = rig.state_of(ctx);
                let refused = repl(&rig, "agent", ctx).await;
                assert!(
                    refused.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")),
                    "repl: {refused:?}"
                );
                assert_eq!(rig.state_of(ctx), before);
            });
        }

        /// The owner's other keys share her principal, so they would find her
        /// REPL: they may not read it, run in it, stop it or reset it.
        #[test]
        fn the_owners_non_user_keys_cannot_attach_run_stop_or_reset_her_repl() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                let attached = ann.repl_attach(ctx, "user").await.unwrap();
                ann.repl_exec(attached.repl_id, "export REPL_KEPT=yes").await.expect("the owner's user key runs the REPL");
                // A second connection of hers runs a command the others try to stop.
                let running = rig.session("user").await;
                let repl_id = attached.repl_id;
                let slow = tokio::task::spawn_local(async move { running.repl_exec(repl_id, "sleep 1").await });
                tokio::time::sleep(Duration::from_millis(300)).await;
                for who in ["unknown", "mcp"] {
                    let key = rig.session(who).await;
                    let attach = key.repl_attach(ctx, who).await;
                    assert!(attach.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")),
                        "{who}: attach: {:?}", attach.map(|snapshot| snapshot.history));
                    let run = key.repl_exec(attached.repl_id, "export REPL_KEPT=no").await;
                    assert!(run.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")), "{who}: exec: {run:?}");
                    let stop = key.repl_interrupt(attached.repl_id).await;
                    assert!(stop.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")), "{who}: interrupt: {stop:?}");
                    let reset = key.repl_reset(attached.repl_id).await;
                    assert!(reset.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")),
                        "{who}: reset: {:?}", reset.map(|snapshot| snapshot.repl_id));
                }
                let slept = slow.await.unwrap().expect("the owner's command ran");
                assert_eq!(slept.entry.exit_code, 0, "the owner's command was stopped: {:?}", slept.entry);
                let kept = ann.repl_exec(attached.repl_id, "echo \"kept:${REPL_KEPT}\"").await.expect("her REPL is still hers");
                assert_eq!(kept.entry.stdout.trim(), "kept:yes", "{:?}", kept.entry);
            });
        }

        /// Install `action` as a `PreCall` hook on the shell tool in `ctx`, as
        /// a person or an rc script would.
        async fn hook_shell(rig: &Rig, ctx: ContextId, id: &str, action: HookAction) {
            rig.kernel.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
                id: HookId(id.into()), match_instance: None, match_tool: Some(GlobPattern("shell".into())),
                match_context: Some(ctx), match_principal: None, action, priority: 0, kaish_script_id: None,
            });
        }

        /// Records each command a `PreCall` hook was shown, and lets it run.
        struct Witness(Arc<std::sync::Mutex<Vec<String>>>);

        #[async_trait::async_trait]
        impl Hook for Witness {
            async fn invoke(&self, params: &KernelCallParams, _: &CallContext, _: &tokio_util::sync::CancellationToken) -> McpResult<()> {
                let command = params.arguments.get("command").and_then(|c| c.as_str()).unwrap_or_default();
                self.0.lock().unwrap().push(command.to_owned());
                Ok(())
            }
        }

        /// A REPL statement meets the shell's `PreCall` hooks, as a shell
        /// submission does, and runs when they let it.
        #[test]
        fn a_repl_statement_meets_the_shell_pre_call_hook() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
                hook_shell(&rig, ctx, "repl-witness", HookAction::Invoke(HookBody::Builtin {
                    name: "repl-witness".into(), hook: Arc::new(Witness(seen.clone())) })).await;
                // The test's gate allows `echo` outright, and an allowed program
                // meets no hook; `export` is a statement no key covers.
                let key = rig.session("user").await;
                let attached = key.repl_attach(ctx, "user").await.unwrap();
                key.repl_exec(attached.repl_id, "export REPL_SEEN=yes").await.expect("the witness lets the statement run");
                assert_eq!(*seen.lock().unwrap(), ["export REPL_SEEN=yes"], "the hook did not see the REPL statement");
                let after = key.repl_exec(attached.repl_id, "echo \"seen:${REPL_SEEN}\"").await.unwrap();
                assert_eq!(after.entry.stdout.trim(), "seen:yes", "{:?}", after.entry);
            });
        }

        /// `kj context switch` moves the REPL's shell: the next statement meets
        /// the hooks of the context it now runs in.
        #[test]
        fn a_repl_statement_meets_the_hooks_of_the_context_its_shell_switched_to() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let first = rig.ordinary(&ann, "first").await;
                let second = rig.ordinary(&ann, "second").await;
                let key = rig.session("user").await;
                let attached = key.repl_attach(first, "user").await.unwrap();
                let switched = key.repl_exec(attached.repl_id, &format!("kj context switch '{}'", second.to_hex())).await.unwrap();
                assert_eq!(switched.entry.exit_code, 0, "{:?}", switched.entry);
                hook_shell(&rig, second, "second-only", HookAction::Deny("not in the second context".into())).await;
                let refused = key.repl_exec(attached.repl_id, "export REPL_WHERE=second").await;
                assert!(refused.as_ref().is_err_and(|e| e.to_string().contains("not in the second context")), "{refused:?}");
            });
        }

        /// Anything but a plain allow from `PreCall` fails the call, and the
        /// statement does not run. The REPL's reply has no refusal arm and no
        /// place for a hook's substitute result.
        #[test]
        fn a_repl_statement_the_pre_call_hook_does_not_allow_does_not_run() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                let key = rig.session("user").await;
                let attached = key.repl_attach(ctx, "user").await.unwrap();
                let substitute = KernelToolResult::text("substitute");
                for (n, action, expected) in [
                    (1, HookAction::Deny("not from the REPL".into()), "not from the REPL"),
                    (2, HookAction::Ask(AskSpec { description: Some("REPL ask".into()) }), "waiting on its reviewer"),
                    (3, HookAction::ShortCircuit(substitute), "in the statement's place"),
                ] {
                    hook_shell(&rig, ctx, "repl-gate", action).await;
                    let refused = key.repl_exec(attached.repl_id, &format!("export REPL_MARK={n}")).await;
                    assert!(refused.as_ref().is_err_and(|e| e.to_string().contains(expected)), "{n}: {refused:?}");
                    rig.kernel.kernel.broker().hooks().write().await.pre_call.entries.clear();
                }
                let asks = rig.kernel.kernel_db.lock().list_pending_asks().unwrap();
                assert_eq!(asks.len(), 1, "the ask hook opened one ask: {asks:?}");
                let after = key.repl_exec(attached.repl_id, "echo \"mark:${REPL_MARK}\"").await.expect("no hook now");
                assert_eq!(after.entry.stdout.trim(), "mark:", "a refused statement ran: {:?}", after.entry);
            });
        }

        /// The role is read on each invocation, not when the connection or the
        /// REPL was opened.
        #[test]
        fn a_demotion_between_invocations_is_refused_on_both_doors() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                let key = rig.session("user").await;
                key.join_context(ctx, "user").await.unwrap();
                let attached = key.repl_attach(ctx, "user").await.unwrap();
                key.shell_execute("echo first", ctx, false).await.expect("allowed before the demotion");
                key.repl_exec(attached.repl_id, "echo first").await.expect("allowed before the demotion");
                rig.set_role("user", KeyRole::Unknown);
                let said = said(key.shell_execute("echo second", ctx, false).await);
                assert!(said.contains("context not found"), "{said}");
                let refused = key.repl_exec(attached.repl_id, "echo second").await;
                assert!(refused.as_ref().is_err_and(|e| e.to_string().contains("context not found")), "{refused:?}");
            });
        }
    }

    #[test]
    fn person_performed_console_draft_shell_branch_refuses_stranger() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let before = rig.state_of(rig.console);
            let bob = rig.session("bob").await;
            // The console is performed by a person, so a submitted draft runs as a shell command.
            assert!(bob.edit_input(rig.console, 0, "echo stolen", 0).await.is_err());
            assert!(bob.submit_input(rig.console, false).await.is_err());
            assert!(bob.submit_input(rig.console, true).await.is_err());
            assert_eq!(rig.state_of(rig.console), before, "a stranger's input reached ann's console");
        });
    }

    #[test]
    fn author_block_principal_must_be_connection() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let before = rig.state_of(ctx);
            for forged in [rig.bob_principal(), PrincipalId::new(), PrincipalId::system()] {
                let said = ann.author_block(&kaijutsu_client::AuthorBlock::text(ctx, forged, Role::User, "forged")).await;
                assert!(said.is_err(), "authoring as {forged} was accepted");
            }
            assert_eq!(rig.state_of(ctx), before, "a forged author wrote a block");
            ann.author_block(&kaijutsu_client::AuthorBlock::text(ctx, rig.ann, Role::User, "honest")).await
                .expect("the connection's own principal may author");
            assert!(has_user_block(&rig.blocks_of(ctx), "honest"));
        });
    }

    #[test]
    fn author_block_other_principals_context_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let before = rig.state_of(ctx);
            let bob = rig.session("bob").await;
            let bob_self = rig.bob_principal();
            assert!(bob.author_block(&kaijutsu_client::AuthorBlock::text(ctx, bob_self, Role::User, "intrusion")).await.is_err());
            assert_eq!(rig.state_of(ctx), before);
        });
    }

    #[test]
    fn legacy_model_root_lineage_fails_closed() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let bob = rig.bob_principal();
            // A console that a model character plays, with no supervisor and no root above it.
            let legacy = ContextId::new();
            {
                let db = rig.kernel.kernel_db.lock();
                let workspace = db.get_or_create_default_workspace(bob).unwrap();
                db.insert_context_with_document(
                    &ContextRow {
                        context_id: legacy, label: Some("legacy-console".into()), system_prompt: None,
                        context_state: ContextState::Live, created_at: now_millis() as i64,
                        created_by: bob, forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                        preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                        demoted_at: None, paused_at: None, origin_host: None, performer: None,
                        supervisor_ctx: None, persona: None, board_id: None,
                    },
                    workspace,
                ).unwrap();
                db.write_context_character(legacy, bob, None, None).unwrap();
            }
            let before = rig.state_of(legacy);
            for who in ["user", "bob"] {
                let key = rig.session(who).await;
                assert!(key.edit_input(legacy, 0, "typed", 0).await.is_err(), "{who}: edit");
                assert!(key.submit_input(legacy, false).await.is_err(), "{who}: submit");
                assert!(key.prompt("typed", legacy).await.is_err(), "{who}: prompt");
                assert!(key.shell_execute("echo typed", legacy, false).await.is_err(), "{who}: shell");
            }
            assert_eq!(rig.state_of(legacy), before);
        });
    }

    #[test]
    fn demoted_key_refused_next_call() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            ann.edit_input(ctx, 0, "mine", 0).await.expect("a user key types");
            let before = rig.state_of(ctx);
            rig.set_role("user", KeyRole::Unknown);
            assert!(ann.edit_input(ctx, 4, " more", 0).await.is_err(), "the demotion must take effect on the open session");
            assert!(ann.submit_input(ctx, false).await.is_err());
            assert!(ann.prompt("late", ctx).await.is_err());
            rig.settle(ctx).await;
            assert_eq!(rig.state_of(ctx), before);
        });
    }

    #[test]
    fn rebound_key_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            ann.edit_input(ctx, 0, "mine", 0).await.expect("a user key types");
            let before = rig.state_of(ctx);
            rig.auth().rebind_key_with_role(rig.bob_principal(), rig.keys["user"].public_key(), Some("moved"), KeyRole::User).unwrap();
            assert!(ann.edit_input(ctx, 4, " more", 0).await.is_err(), "the rebound key still types for its old owner");
            assert!(ann.submit_input(ctx, false).await.is_err());
            rig.settle(ctx).await;
            assert_eq!(rig.state_of(ctx), before);
        });
    }

    #[test]
    fn collaborator_other_principal_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("never")]).await;
            let owner = rig.session("user").await;
            let created = rig.allow_once_collaborator(&owner).await;
            let before = rig.state_of(created);
            let bob = rig.session("bob").await;
            assert!(bob.edit_input(created, 0, "hello", 0).await.is_err());
            assert!(bob.submit_input(created, false).await.is_err());
            assert!(bob.prompt("hello", created).await.is_err());
            rig.await_turn_end(created).await;
            assert_eq!(rig.state_of(created), before);
        });
    }

    #[test]
    fn assist_child_input_refused_for_all() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("never")]).await;
            let assist = rig.configure_assist();
            let before = rig.state_of(assist);
            for who in ["user", "bob"] {
                let key = rig.session(who).await;
                let principal = rig.auth().role_for(&rig.fingerprints[who]).unwrap().unwrap().0;
                assert!(key.edit_input(assist, 0, "typed", 0).await.is_err(), "{who}: edit");
                assert!(key.submit_input(assist, false).await.is_err(), "{who}: submit");
                assert!(key.prompt("typed", assist).await.is_err(), "{who}: prompt");
                assert!(key.shell_execute("echo typed", assist, false).await.is_err(), "{who}: shell");
                let authored = key.author_block(&kaijutsu_client::AuthorBlock::text(assist, principal, Role::User, "typed")).await;
                assert!(authored.is_err(), "{who}: author_block");
            }
            rig.settle(assist).await;
            assert_eq!(rig.state_of(assist), before, "input reached the assist");
        });
    }

    #[test]
    fn capability_still_checked() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let revoke = ["binding", "revoke", "facade:submit_input", &ctx.to_string()].map(String::from).to_vec();
            let result = ann.execute_kj_quiet(rig.console, &revoke).await.unwrap();
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            ann.edit_input(ctx, 0, "typed", 0).await.expect("the edit facade is still bound");
            let before = rig.state_of(ctx);
            match ann.submit_input(ctx, false).await {
                Err(RpcError::Refused(refusal)) => assert_eq!(refusal.kind, kaijutsu_types::RefusalKind::FacadeDenied, "{refusal:?}"),
                other => panic!("the owner's user key does not lift the capability check: {other:?}"),
            }
            assert_eq!(rig.state_of(ctx), before, "a capability refusal consumed the draft");
        });
    }

    /// A caller who may not type there is told what it would be told about a
    /// context that is not there, on every path.
    #[test]
    fn refusal_wording_matches_not_found() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("ran")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "owned-by-ann").await;
            let missing = ContextId::new();
            let bob = rig.session("bob").await;
            let unknown = rig.session("unknown").await;
            let bob_self = rig.bob_principal();
            for (who, caller) in [("bob", &bob), ("unknown key", &unknown)] {
                let principal = if who == "bob" { bob_self } else { rig.ann };
                let word = |c: ContextId| async move { c };
                let (real, none) = (word(ctx).await, word(missing).await);
                assert_eq!(said(caller.edit_input(real, 0, "x", 0).await), said(caller.edit_input(none, 0, "x", 0).await), "{who}: edit_input");
                assert_eq!(said(caller.submit_input(real, false).await), said(caller.submit_input(none, false).await), "{who}: submit_input");
                assert_eq!(said(caller.prompt("x", real).await), said(caller.prompt("x", none).await), "{who}: prompt");
                assert_eq!(said(caller.shell_execute("echo x", real, false).await), said(caller.shell_execute("echo x", none, false).await), "{who}: shell_execute");
                let author = |c: ContextId| kaijutsu_client::AuthorBlock::text(c, principal, Role::User, "x");
                assert_eq!(said(caller.author_block(&author(real)).await), said(caller.author_block(&author(none)).await), "{who}: author_block");
            }
            // And the words are the not-found words.
            assert!(said(bob.prompt("x", ctx).await).contains("context not found"));
        });
    }

    /// A character that performs some other context, for "another character's context".
    fn other_character(rig: &Rig) -> PrincipalId {
        let other = PrincipalId::new();
        let name = format!("other-{}", other.short());
        if let Some(actor_tmpl) = kaijutsu_kernel::authority_seed::authority_template("actor") {
            let rc_root = rig.config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, &name, actor_tmpl).unwrap();
        }
        rig.kernel.kernel_db.lock().insert_character(&CharacterRow {
            rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: other, name, created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        other
    }

    fn agent_principal(rig: &Rig) -> PrincipalId {
        rig.auth().role_for(&rig.fingerprints["agent"]).unwrap().unwrap().0
    }

    #[test]
    fn agent_shell_in_its_own_seat_allowed() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "agent-seat").await;
            // The agent's key is not a user key and it owns nothing.
            let agent = rig.session("agent").await;
            let (_, output, status) = common::shell_exec_wait(&agent, "echo from-the-seat", ctx).await;
            assert_eq!(status, Status::Done);
            assert!(output.contains("from-the-seat"), "{output}");
        });
    }

    #[test]
    fn agent_shell_outside_its_own_seat_refused() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let elsewhere = rig.ordinary(&ann, "someone-elses").await;
            let other = other_character(&rig);
            rig.kernel.kernel_db.lock().assign_test_review_recasting(elsewhere, Some(other), None).unwrap();
            let archived = rig.ordinary(&ann, "archived-seat").await;
            assert!(rig.kernel.kernel_db.lock().archive_context(archived).unwrap());
            let agent = rig.session("agent").await;
            let before = [rig.state_of(elsewhere), rig.state_of(rig.console), rig.state_of(archived)];
            assert!(agent.shell_execute("echo x", elsewhere, false).await.is_err(), "another character's context");
            assert!(agent.shell_execute("echo x", rig.console, false).await.is_err(), "a person's console");
            assert!(agent.shell_execute("echo x", archived, false).await.is_err(), "an archived context");
            assert!(agent.shell_execute("echo x", ContextId::new(), false).await.is_err(), "no such context");
            // A person's key that is not a user key does not hold their console as a seat either.
            let unknown = rig.session("unknown").await;
            assert!(unknown.shell_execute("echo x", rig.console, false).await.is_err(), "a person's own non-user key");
            assert_eq!([rig.state_of(elsewhere), rig.state_of(rig.console), rig.state_of(archived)], before);
        });
    }

    #[test]
    fn own_seat_cannot_edit_submit_or_prompt() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("never")]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "agent-seat").await;
            let before = rig.state_of(ctx);
            let agent = rig.session("agent").await;
            assert!(agent.edit_input(ctx, 0, "typed", 0).await.is_err(), "edit");
            assert!(agent.submit_input(ctx, false).await.is_err(), "submit");
            assert!(agent.prompt("typed", ctx).await.is_err(), "prompt");
            let own = agent_principal(&rig);
            assert!(agent.author_block(&kaijutsu_client::AuthorBlock::text(ctx, own, Role::User, "typed")).await.is_err(), "author as itself");
            rig.settle(ctx).await;
            assert_eq!(rig.state_of(ctx), before, "an own-seat connection typed into its context");
        });
    }

    #[test]
    fn hook_mirror_writes_a_session_principal_into_its_own_seat() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "agent-seat").await;
            let agent = rig.session("agent").await;
            let session = PrincipalId::for_agent_session("mirrored-session");
            agent.author_block(&kaijutsu_client::AuthorBlock::text(ctx, session, Role::User, "mirrored prompt")).await
                .expect("a session principal mirrors into its own seat");
            let mirrored = rig.blocks_of(ctx).into_iter().find(|b| b.content == "mirrored prompt").expect("the mirrored block");
            assert_eq!(mirrored.role, Role::User);
            // It says whose it is: a session identity, never a person or a character.
            assert_eq!(mirrored.author(), session);
            let db = rig.kernel.kernel_db.lock();
            assert!(session.is_agent_session_shaped());
            assert!(!db.is_person(session).unwrap(), "a session principal is not a person");
            assert!(db.get_character(session).unwrap().is_none(), "a session principal is not a character");
            assert!(!db.is_person(mirrored.author()).unwrap());
        });
    }

    #[test]
    fn hook_mirror_session_principal_is_refused_outside_its_own_seat() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let elsewhere = rig.ordinary(&ann, "someone-elses").await;
            let other = other_character(&rig);
            rig.kernel.kernel_db.lock().assign_test_review_recasting(elsewhere, Some(other), None).unwrap();
            let own = rig.ordinary(&ann, "agent-seat").await;
            let session = PrincipalId::for_agent_session("mirrored-session");
            let before = [rig.state_of(elsewhere), rig.state_of(rig.console), rig.state_of(own)];
            let agent = rig.session("agent").await;
            for target in [elsewhere, rig.console] {
                let said = agent.author_block(&kaijutsu_client::AuthorBlock::text(target, session, Role::User, "mirrored")).await;
                assert!(said.is_err(), "mirrored into {target}");
            }
            // The owner's own user key holds no seat: a session identity needs the performer's connection.
            let said = ann.author_block(&kaijutsu_client::AuthorBlock::text(own, session, Role::User, "mirrored")).await;
            assert!(said.is_err(), "mirrored by a connection that does not perform the context");
            assert_eq!([rig.state_of(elsewhere), rig.state_of(rig.console), rig.state_of(own)], before);
        });
    }

    #[test]
    fn hook_mirror_cannot_pose_as_a_person_or_another_character() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let ann = rig.session("user").await;
            let ctx = rig.ordinary(&ann, "agent-seat").await;
            let before = rig.state_of(ctx);
            let agent = rig.session("agent").await;
            let posing = [
                ("the person", rig.ann),
                ("another person", rig.bob_principal()),
                ("another character", other_character(&rig)),
                ("the system principal", PrincipalId::system()),
                ("the transport principal", PrincipalId::beat()),
                ("a fresh id", PrincipalId::new()),
            ];
            for (who, principal) in posing {
                let said = agent.author_block(&kaijutsu_client::AuthorBlock::text(ctx, principal, Role::User, "posing")).await;
                assert!(said.is_err(), "authored as {who}");
            }
            assert_eq!(rig.state_of(ctx), before, "a posed block was written");
        });
    }

    /// executeKj runs the same `kj` a shell would, so it takes the same gate:
    /// the owner's `user` key or the connection's own seat, except for a quiet
    /// read of a verb that needs no authority of its own context.
    mod execute_kj_gate {
        use super::*;

        pub(super) fn argv(words: &[&str]) -> Vec<String> {
            words.iter().map(|w| (*w).to_string()).collect()
        }

        /// The four verbs that make or end an agent's own seat, as a bridge sends
        /// them. `archive` names `target`, or a context that does not exist.
        pub(super) fn bootstrap_verbs(_rig: &Rig, target: Option<ContextId>) -> Vec<Vec<String>> {
            vec![
                argv(&["session", "attach", "--agent", "claude-code", "--session", "s1"]),
                kaijutsu_client::context_create_argv("child", common::PERFORMER, None),
                argv(&["character", "show", common::PERFORMER]),
                kaijutsu_client::context_archive_argv(target.unwrap_or_else(ContextId::new)),
            ]
        }

        fn label_of(rig: &Rig, ctx: ContextId) -> Option<String> {
            rig.kernel.kernel_db.lock().get_context(ctx).unwrap().expect("the context row").label
        }

        fn rename(to: &str, ctx: ContextId) -> Vec<String> {
            argv(&["context", "rename", to, "--context", &ctx.to_hex()])
        }

        /// A context made by ann and played by some other character, so the
        /// `agent` key does not hold it as a seat.
        async fn someone_elses(rig: &Rig, owner: &KernelHandle, label: &str) -> ContextId {
            let ctx = rig.ordinary(owner, label).await;
            let other = other_character(rig);
            rig.kernel.kernel_db.lock().assign_test_review_recasting(ctx, Some(other), None).unwrap();
            ctx
        }

        #[test]
        fn a_stranger_cannot_run_a_write_verb_in_anothers_context() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let label = label_of(&rig, ctx);
                let before = rig.state_of(ctx);
                for who in ["unknown", "mcp", "bob", "agent"] {
                    let key = rig.session(who).await;
                    for quiet in [true, false] {
                        let call = if quiet { key.execute_kj_quiet(ctx, &rename("taken", ctx)).await } else { key.execute_kj(ctx, &rename("taken", ctx)).await };
                        said(call);
                    }
                }
                assert_eq!(label_of(&rig, ctx), label, "a refused write renamed the context");
                assert_eq!(rig.state_of(ctx), before, "a refused write left a block or a turn");
            });
        }

        #[test]
        fn a_non_quiet_read_in_anothers_context_is_refused_and_writes_no_receipt() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let before = rig.state_of(ctx);
                for who in ["unknown", "mcp", "bob", "agent"] {
                    let key = rig.session(who).await;
                    said(key.execute_kj(ctx, &argv(&["context", "current"])).await);
                }
                assert_eq!(rig.state_of(ctx), before, "a refused read wrote a receipt");
            });
        }

        #[test]
        fn a_quiet_read_is_still_open_to_every_key() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let before = rig.state_of(ctx);
                for who in ["unknown", "mcp", "bob", "agent", "user"] {
                    let key = rig.session(who).await;
                    for words in [&["context", "list"][..], &["context", "current"][..], &["context", "log"][..], &["whoami"][..], &["models"][..]] {
                        let said = key.execute_kj_quiet(ctx, &argv(words)).await;
                        assert!(said.is_ok(), "{who} {words:?}: {}", said.err().map(|e| e.to_string()).unwrap_or_default());
                    }
                }
                assert_eq!(rig.state_of(ctx), before, "a quiet read left a block");
            });
        }

        /// Stored objects are open inside a kernel: every key reads them from a
        /// context it neither owns nor performs, as its own character, and each
        /// read is recorded with the key's principal and the named context. A
        /// character whose reads a person turned off is refused, and that
        /// refusal is recorded too.
        #[test]
        fn cas_reads_are_open_to_every_key_and_recorded() {
            run_local(|| async {
                use kaijutsu_cas::ContentStore;
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let hash = rig.kernel.kernel.cas().store(b"private media", "audio/wav").unwrap().to_string();
                let bob = rig.kernel.kernel_db.lock().get_character_by_name("bob").unwrap().unwrap().principal_id;
                let before = rig.state_of(ctx);
                let reads = [argv(&["cas", "ls"]), argv(&["cas", "info", &hash]), argv(&["cas", "get", &hash]), argv(&["cas", "log"])];
                for who in ["unknown", "mcp", "bob", "agent"] {
                    let key = rig.session(who).await;
                    for words in &reads {
                        let said = key.execute_kj_quiet(ctx, words).await;
                        let said = said.unwrap_or_else(|e| panic!("{who} {words:?}: refused: {e}"));
                        assert_eq!(said.exit_code, 0, "{who} {words:?}: {}{}", said.stdout, said.stderr);
                    }
                }
                assert_eq!(rig.state_of(ctx), before, "a quiet read left a block");
                let recorded = rig.kernel.kernel_db.lock().cas_reads(None, Some(&hash), 100).unwrap();
                assert_eq!(recorded.len(), 8, "one record for each info and get: {recorded:?}");
                assert!(recorded.iter().all(|r| r.allowed && r.context == Some(ctx) && r.requester == r.performer), "{recorded:?}");
                let by_bob: Vec<_> = recorded.iter().filter(|r| r.performer == bob).map(|r| r.route.as_str()).collect();
                assert_eq!(by_bob, ["kj cas get", "kj cas info"]);
                let by_amy = recorded.iter().filter(|r| r.performer == rig.ann).count();
                assert_eq!(by_amy, 4, "the unknown and mcp keys read as ann");

                rig.kernel.kernel_db.lock().set_character_reads_cas(bob, false).unwrap();
                let key = rig.session("bob").await;
                for words in &reads[..3] {
                    let said = key.execute_kj_quiet(ctx, words).await.expect("the call reaches the verb");
                    assert_ne!(said.exit_code, 0, "{words:?} read with reads off");
                    assert!(said.stderr.contains("'bob' does not read stored objects") || said.stdout.contains("'bob' does not read stored objects"),
                        "{words:?}: {}{}", said.stdout, said.stderr);
                }
                let refused = rig.kernel.kernel_db.lock().cas_reads(Some(bob), None, 100).unwrap();
                assert_eq!(refused.iter().filter(|r| !r.allowed).count(), 3, "{refused:?}");
            });
        }

        /// The app fetches stored objects through the `Vfs` capability. That read
        /// is open to an agent's key, recorded once per object, follows the
        /// switch, and does not happen when it cannot be recorded.
        #[test]
        fn vfs_reads_of_stored_objects_are_recorded_and_follow_the_switch() {
            run_local(|| async {
                use kaijutsu_cas::ContentStore;
                let rig = Rig::new(vec![]).await;
                // Larger than one client chunk, so the read takes several requests.
                let body: Vec<u8> = (0..600 * 1024).map(|i| (i % 251) as u8).collect();
                let stored = rig.kernel.kernel.cas().store(&body, "audio/wav").unwrap();
                let hash = stored.to_string();
                let path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, stored.prefix());
                let performer = rig.kernel.kernel_db.lock().get_character_by_name(common::PERFORMER).unwrap().unwrap().principal_id;
                let agent = rig.session("agent").await;
                let rows = || rig.kernel.kernel_db.lock().cas_reads(None, Some(&hash), 100).unwrap();

                assert_eq!(agent.vfs_read_all(&path).await.expect("an agent's key reads a stored object"), body);
                let recorded = rows();
                assert_eq!(recorded.len(), 1, "one record for one object read in chunks: {recorded:?}");
                assert!(recorded[0].allowed && recorded[0].route == "rpc vfs" && recorded[0].performer == performer, "{recorded:?}");

                rig.kernel.kernel_db.lock().set_character_reads_cas(performer, false).unwrap();
                let refused = agent.vfs_read_all(&path).await.expect_err("read with reads off");
                assert!(matches!(refused, RpcError::Vfs { kind: kaijutsu_types::VfsErrorKind::PermissionDenied, .. }), "{refused:?}");
                let recorded = rows();
                assert_eq!(recorded.len(), 2, "{recorded:?}");
                assert!(!recorded[0].allowed && recorded[0].route == "rpc vfs", "the refusal is recorded: {recorded:?}");

                rig.kernel.kernel_db.lock().set_character_reads_cas(performer, true).unwrap();
                let db_path = rig.config.data_dir.as_ref().unwrap().join("kernel.db");
                rusqlite::Connection::open(&db_path).unwrap().execute_batch(
                    "CREATE TRIGGER fail_cas_read BEFORE INSERT ON cas_reads BEGIN SELECT RAISE(ABORT, 'injected record fault'); END;",
                ).unwrap();
                let failed = agent.vfs_read_all(&path).await.expect_err("an unrecorded read");
                assert!(failed.to_string().contains("not recorded"), "{failed}");
                assert_eq!(rows().len(), 2, "nothing was recorded, and nothing read");
            });
        }

        /// `kj <verb> --help` and `kj help <verb>` are the one read that needs no
        /// authority: they name a verb and render its text, and run nothing.
        #[test]
        fn scoped_help_is_open_to_every_key_and_runs_nothing() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let label = label_of(&rig, ctx);
                let before = rig.state_of(ctx);
                let contexts = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len();
                let target = ctx.to_hex();
                for who in ["unknown", "mcp", "bob", "agent", "user"] {
                    let key = rig.session(who).await;
                    for words in [
                        // A write verb, a destructive one and a creating one, asked for their help.
                        argv(&["context", "rename", "taken", "--context", &target, "--help"]),
                        argv(&["context", "archive", &target, "--confirm", "--help"]),
                        argv(&["context", "create", "helped", "--name", "helped", "--help"]),
                        argv(&["context", "create", "helped", "help"]),
                        argv(&["drive", ".", "--prompt", "hijack", "--help"]),
                        argv(&["cas", "ls", "--help"]),
                        argv(&["help", "context"]),
                        argv(&["help"]),
                    ] {
                        let said = key.execute_kj_quiet(ctx, &words).await;
                        let said = said.unwrap_or_else(|e| panic!("{who} {words:?}: help was refused: {e}"));
                        assert_eq!(said.exit_code, 0, "{who} {words:?}: {}{}", said.stdout, said.stderr);
                        assert!(!said.stdout.trim().is_empty() || !said.stderr.trim().is_empty(), "{who} {words:?}: no help text");
                    }
                }
                assert_eq!(label_of(&rig, ctx), label, "help renamed the context");
                assert_eq!(rig.state_of(ctx), before, "help left a block or a turn");
                assert_eq!(rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len(), contexts, "help made or archived a context");
                assert!(!rig.kernel.kernel_db.lock().get_context(ctx).unwrap().unwrap().is_archived(), "help archived the context");
                assert!(rig.kernel.kernel_db.lock().list_pending_asks().unwrap().is_empty(), "help raised an ask");
            });
        }

        /// Every top-level verb answers `--help` with its own text rather than running.
        #[test]
        fn every_verb_renders_its_help_for_any_key() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let key = rig.session("unknown").await;
                let before = rig.state_of(ctx);
                let contexts = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len();
                let asks = rig.kernel.kernel_db.lock().list_pending_asks().unwrap().len();
                let verbs: Vec<String> = kaijutsu_kernel::kj::kj_command().get_subcommands().map(|verb| verb.get_name().to_string()).collect();
                assert!(verbs.len() > 20, "the verb list is read from the real command tree: {verbs:?}");
                let mut not_help = Vec::new();
                for verb in &verbs {
                    let said = key.execute_kj_quiet(ctx, &argv(&[verb, "--help"])).await
                        .unwrap_or_else(|e| panic!("kj {verb} --help was refused: {e}"));
                    if said.exit_code != 0 || !said.stdout.contains("Usage") {
                        not_help.push(format!("{verb}: exit {} {}{}", said.exit_code, said.stdout.lines().next().unwrap_or(""), said.stderr));
                    }
                }
                assert!(not_help.is_empty(), "verbs whose --help did not render usage: {not_help:#?}");
                assert_eq!(rig.state_of(ctx), before, "help left a block or a turn");
                assert_eq!(rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len(), contexts);
                assert_eq!(rig.kernel.kernel_db.lock().list_pending_asks().unwrap().len(), asks, "help raised an ask");
            });
        }

        /// A help request does not widen what comes with it: a flag value that
        /// spells `help`, and a verb that merely follows a help-like word, still run
        /// as the commands they are, and take the gate.
        #[test]
        fn a_value_spelled_help_is_not_a_help_request() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                let contexts = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len();
                let key = rig.session("unknown").await;
                said(key.execute_kj_quiet(ctx, &argv(&["context", "create", "x", "--name", "help"])).await);
                said(key.execute_kj_quiet(ctx, &argv(&["context", "rename", "help", "--context", &ctx.to_hex()])).await);
                said(key.execute_kj_quiet(ctx, &argv(&["context", "rename", "help"])).await);
                said(key.execute_kj_quiet(ctx, &argv(&["context", "create", "help"])).await);
                said(key.execute_kj_quiet(ctx, &argv(&["drift", "push", ".", "please", "help"])).await);
                assert_eq!(rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len(), contexts);
            });
        }

        /// A house or supervisor verb is shown or refused by the loadout of the context it
        /// names, so reading one quietly would borrow that loadout.
        /// Reads that lazily persist, or that read the named context's own authority,
        /// are not quiet reads: the audit found each of these writes or consults it.
        #[test]
        fn a_quiet_read_that_writes_or_reads_authority_takes_the_gate() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                for who in ["unknown", "bob", "agent"] {
                    let key = rig.session(who).await;
                    for words in [
                        &["context", "info"][..], &["tool", "list"][..], &["swap", "list"][..], &["diff", "x"][..],
                        &["board", "recent"][..], &["board", "topics"][..], &["binding", "show"][..], &["wait"][..],
                    ] {
                        said(key.execute_kj_quiet(ctx, &argv(words)).await);
                    }
                }
            });
        }

        #[test]
        fn a_quiet_read_of_a_house_or_supervisor_verb_takes_the_gate() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                for who in ["unknown", "mcp", "bob", "agent"] {
                    let key = rig.session(who).await;
                    for words in [&["system", "status"][..], &["character", "list"][..], &["session", "list"][..], &["roster", "list"][..]] {
                        said(key.execute_kj_quiet(rig.console, &argv(words)).await);
                        said(key.execute_kj_quiet(ctx, &argv(words)).await);
                    }
                }
                let owner = ann.execute_kj_quiet(rig.console, &argv(&["system", "status"])).await;
                assert!(owner.is_ok(), "the owner reads: {owner:?}");
            });
        }

        #[test]
        fn the_owner_and_the_seat_run_in_their_own_contexts() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let mine = rig.ordinary(&ann, "agent-seat").await;
                let theirs = someone_elses(&rig, &ann, "someone-elses").await;
                let agent = rig.session("agent").await;
                // The owner's user key, quiet or not, read or write.
                let owner = ann.execute_kj(mine, &argv(&["context", "current"])).await;
                assert!(owner.is_ok(), "owner read: {owner:?}");
                let owner = ann.execute_kj_quiet(mine, &rename("renamed-by-owner", mine)).await;
                assert!(owner.is_ok(), "owner write: {owner:?}");
                let owner = ann.execute_kj(theirs, &argv(&["context", "current"])).await;
                assert!(owner.is_ok(), "owner in a model's context: {owner:?}");
                // The seat, where it performs the context, and nowhere else.
                let seat = agent.execute_kj(mine, &argv(&["context", "current"])).await;
                assert!(seat.is_ok(), "seat: {seat:?}");
                said(agent.execute_kj(theirs, &argv(&["context", "current"])).await);
                said(agent.execute_kj(rig.console, &argv(&["context", "current"])).await);
            });
        }

        #[test]
        fn drive_and_interrupt_of_dot_name_a_context_only_its_owner_or_seat_may() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let model = someone_elses(&rig, &ann, "a-model").await;
                let before = rig.state_of(model);
                for who in ["unknown", "mcp", "bob", "agent"] {
                    let key = rig.session(who).await;
                    said(key.execute_kj_quiet(model, &argv(&["interrupt", "."])).await);
                    said(key.execute_kj_quiet(model, &argv(&["drive", ".", "--prompt", "hijack"])).await);
                }
                assert_eq!(rig.state_of(model), before, "a refused drive or interrupt reached the context");
                let owner = ann.execute_kj_quiet(model, &argv(&["interrupt", "."])).await;
                assert!(owner.is_ok(), "the owner may interrupt: {owner:?}");
                let seat_ctx = rig.ordinary(&ann, "seat").await;
                let seat = rig.session("agent").await.execute_kj_quiet(seat_ctx, &argv(&["interrupt", "."])).await;
                // Past the input gate, the seat's own shell policy may still hold it for review.
                let past_the_gate = match &seat {
                    Ok(_) => true,
                    Err(RpcError::Refused(refusal)) => refusal.kind == kaijutsu_types::RefusalKind::Pending,
                    Err(_) => false,
                };
                assert!(past_the_gate, "the seat may interrupt its own context: {seat:?}");
            });
        }

        /// Naming a context whose loadout holds `operator` lent that capability to
        /// any connection: `kj context archive <target>` ran with the named
        /// context's authority, not the caller's.
        #[test]
        fn naming_an_operator_context_does_not_lend_its_capabilities() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let target = rig.ordinary(&ann, "lend-target").await;
                // A person's console holds the house loadout, operator included.
                let lender = rig.console;
                let held = rig.kernel.kernel_db.lock().get_context_binding(lender).unwrap().expect("the console has a loadout");
                assert!(held.allows(&kaijutsu_kernel::mcp::Capability::Operator), "the lender must hold operator");
                let archive = argv(&["context", "archive", &target.to_hex(), "--confirm"]);
                for who in ["unknown", "mcp", "bob"] {
                    let key = rig.session(who).await;
                    said(key.execute_kj_quiet(lender, &archive).await);
                }
                let live = rig.kernel.kernel_db.lock().get_context(target).unwrap().expect("row").archived_at.is_none();
                assert!(live, "a stranger archived a context by naming an operator context");
            });
        }

        #[test]
        fn argv_that_does_not_parse_counts_as_a_write() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                for who in ["unknown", "bob", "agent"] {
                    let key = rig.session(who).await;
                    said(key.execute_kj_quiet(ctx, &argv(&["no-such-verb", "--flag"])).await);
                    said(key.execute_kj_quiet(ctx, &argv(&["context", "list", "--no-such-flag"])).await);
                }
                // The owner still gets kj's own error, not a refusal.
                let owner = ann.execute_kj_quiet(ctx, &argv(&["no-such-verb"])).await.expect("the owner reaches kj");
                assert_ne!(owner.exit_code, 0);
            });
        }

        #[test]
        fn a_demoted_user_key_is_refused_on_the_next_call() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = rig.ordinary(&ann, "owned-by-ann").await;
                assert!(ann.execute_kj_quiet(ctx, &rename("first", ctx)).await.is_ok());
                rig.set_role("user", KeyRole::Unknown);
                said(ann.execute_kj_quiet(ctx, &rename("second", ctx)).await);
                said(ann.execute_kj(ctx, &argv(&["context", "current"])).await);
            });
        }

        /// The refusal reads the same on both doors, for a write and for a read.
        #[test]
        fn shell_execute_and_execute_kj_refuse_alike() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let ann = rig.session("user").await;
                let ctx = someone_elses(&rig, &ann, "owned-by-ann").await;
                for who in ["unknown", "bob", "agent"] {
                    let key = rig.session(who).await;
                    let shell_write = said(key.shell_execute(&format!("kj context rename taken --context {}", ctx.to_hex()), ctx, false).await);
                    let kj_write = said(key.execute_kj(ctx, &rename("taken", ctx)).await);
                    assert_eq!(shell_write, kj_write, "{who}: write");
                    let shell_read = said(key.shell_execute("kj context current", ctx, false).await);
                    let kj_read = said(key.execute_kj(ctx, &argv(&["context", "current"])).await);
                    assert_eq!(shell_read, kj_read, "{who}: read");
                }
            });
        }

        /// An agent key nobody enrolled cannot make or end its own seat from the
        /// person's root console: nothing records that the person it names is the one
        /// it works for. Enrollment is the operator's deliberate act.
        #[test]
        fn an_unenrolled_key_is_refused_every_bootstrap_verb() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let agent = rig.session("agent").await;
                let before = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len();
                for words in bootstrap_verbs(&rig, None) {
                    said(agent.execute_kj_quiet(rig.console, &words).await);
                }
                assert_eq!(rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len(), before, "the agent made a context");
            });
        }
    }

    mod shell_draft_gate {
        use super::*;
        use kaijutsu_kernel::mcp::{Capability, ContextToolBinding};
        use kaijutsu_types::{Refusal as WireRefusal, RefusalKind};

        const SOURCE: &str = "echo retained";

        async fn submit_refusal(owner: &KernelHandle, ctx: ContextId) -> WireRefusal {
            match owner.submit_shell_draft(ctx, SOURCE).await {
                Err(RpcError::Refused(refusal)) => refusal,
                other => panic!("expected a typed Console refusal for {ctx}: {other:?}"),
            }
        }

        fn footprint(rig: &Rig, ctx: ContextId) -> (u64, usize) {
            let version = rig.kernel.documents.version(ctx).unwrap();
            let receipts = rig.kernel.kernel.shell_operations().list_for_context(ctx).unwrap();
            (version, receipts.len())
        }

        #[test]
        fn console_shell_draft_refuses_an_owned_child_and_a_foreign_root() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let child = rig.ordinary(&owner, "owned-child").await;
                owner.edit_input(child, 0, SOURCE, 0).await.expect("the owner can edit the child");

                let (other, foreign_root) = rig.second_person("other-person");
                assert!(rig.kernel.kernel_db.lock().owns_live_root_console(other, foreign_root).unwrap());
                assert!(rig.kernel.documents.ensure_loaded(foreign_root).unwrap());
                // Even a matching draft already on disk must not admit a foreign target.
                rig.kernel.documents.edit_draft(foreign_root, rig.ann, 0, SOURCE, 0).unwrap();

                for ctx in [child, foreign_root] {
                    let before = footprint(&rig, ctx);
                    assert_eq!(submit_refusal(&owner, ctx).await, WireRefusal {
                        kind: RefusalKind::Denied,
                        reason: "context not found".into(),
                        subject: String::new(),
                        ask: None,
                        remedy: None,
                    });
                    assert_eq!(footprint(&rig, ctx), before, "refusal changed the draft or wrote a receipt");
                }

                // The normal UI shell-submit accepts the same retained draft in the child.
                let accepted = owner.submit_input(child, true).await.expect("the UI accepts the owner's child draft");
                assert_eq!(accepted.block_id.context_id, child);
            });
        }

        #[test]
        fn console_shell_draft_rechecks_standing_on_the_held_channel() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let root = rig.console;
                owner.join_context(root, "owner-console").await.unwrap();
                owner.edit_input(root, 0, SOURCE, 0).await.unwrap();
                assert_eq!(owner.console_assist_status(root).await.unwrap(), AssistState::Unavailable(Refusal::NotConfigured));
                let before = footprint(&rig, root);

                rig.set_role("user", KeyRole::Unknown);
                let refusal = submit_refusal(&owner, root).await;
                assert_eq!(refusal.kind, RefusalKind::Denied);
                assert_eq!(refusal.subject, "kaijutsu-console");
                assert_eq!(refusal.reason, "kaijutsu-console standing revoked: requires a live user key");
                assert_eq!(footprint(&rig, root), before, "refusal changed the draft or wrote a receipt");

                rig.set_role("user", KeyRole::User);
                let accepted = owner.submit_shell_draft(root, SOURCE).await.expect("the same channel can submit again");
                assert_eq!(accepted.block_id.context_id, root);
                assert!(rig.kernel.kernel.shell_operations().list_for_context(root).unwrap().iter()
                    .any(|row| row.receipt.command_block_id == accepted.block_id && row.source == SOURCE));
            });
        }

        #[test]
        fn console_shell_draft_requires_both_facades_even_on_its_own_root() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let root = rig.console;
                owner.join_context(root, "owner-console").await.unwrap();
                owner.edit_input(root, 0, SOURCE, 0).await.unwrap();
                let broker = rig.kernel.kernel.broker();
                let original = broker.binding(&root).await.expect("the root console's binding");

                for (present, missing) in [("shell", "submit_input"), ("submit_input", "shell_readonly")] {
                    let mut binding = ContextToolBinding::default();
                    binding.grant(Capability::Facade(present.into()));
                    broker.set_binding(root, binding).await.unwrap();
                    broker.check_facade(&root, present).await.expect("the other facade is effective");
                    let before = footprint(&rig, root);
                    let refusal = submit_refusal(&owner, root).await;
                    assert_eq!(refusal.kind, RefusalKind::FacadeDenied);
                    assert_eq!(refusal.subject, missing);
                    assert_eq!(footprint(&rig, root), before, "refusal changed the draft or wrote a receipt");
                }

                broker.set_binding(root, original).await.unwrap();
                owner.submit_shell_draft(root, SOURCE).await.expect("both facades admit the retained draft");
            });
        }
    }

    /// An enrolled agent key may make and end its own seat under its owner's root
    /// console, and run nothing else there.
    mod seat_bootstrap {
        use super::*;
        use super::execute_kj_gate::{argv, bootstrap_verbs};

        impl Rig {
            /// The operator's act: enroll `who`'s key to `owner`.
            fn enroll(&self, who: &'static str, owner: PrincipalId) {
                self.auth().enroll_agent_key(&self.fingerprints[who], owner).expect("enroll the key");
            }

            /// A second person with their own root console.
            pub(super) fn second_person(&self, name: &str) -> (PrincipalId, ContextId) {
                let db = self.kernel.kernel_db.lock();
                let person = PrincipalId::new();
                db.insert_character(&CharacterRow {
                    rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: person, name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: true,
                }).unwrap();
                let workspace = db.get_or_create_default_workspace(person).unwrap();
                let console = ContextId::new();
                db.insert_context_with_document(
                    &ContextRow {
                        context_id: console, label: Some(format!("{name}-console")), system_prompt: None,
                        context_state: ContextState::Live, created_at: now_millis() as i64,
                        created_by: person, forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                        preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                        demoted_at: None, paused_at: None, origin_host: None, performer: None,
                        supervisor_ctx: None, persona: None, board_id: None,
                    },
                    workspace,
                ).unwrap();
                db.write_context_character(console, person, None, None).unwrap();
                db.set_character_root_ctx(person, Some(console)).unwrap();
                (person, console)
            }
        }

        fn context_count(rig: &Rig) -> usize {
            rig.kernel.kernel_db.lock().list_all_contexts().unwrap().len()
        }

        /// The context a successful create or attach reported.
        fn made(result: kaijutsu_client::rpc::KjExecutionResult) -> ContextId {
            assert_eq!(result.exit_code, 0, "{}{}", result.stdout, result.stderr);
            let id = result.data.as_ref().and_then(|data| data["context_id"].as_str()).expect("a context id");
            ContextId::parse(id).unwrap()
        }

        #[test]
        fn the_enrolled_key_makes_and_ends_its_own_seat_from_the_console() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                rig.enroll("scout", rig.ann);
                let ann = rig.session("user").await;
                let agent = rig.session("agent").await;
                let scout = rig.session("scout").await;
                let sheet = agent.execute_kj_quiet(rig.console, &argv(&["character", "show", common::PERFORMER])).await.expect("character show");
                assert_eq!(sheet.exit_code, 0, "{}{}", sheet.stdout, sheet.stderr);
                // A model's create in the person's console is held for her, as it always was:
                // the enrollment got it past the caller gate, to the kernel's own.
                let contexts = context_count(&rig);
                match agent.execute_kj_quiet(rig.console, &kaijutsu_client::context_create_argv("child", common::PERFORMER, None)).await {
                    Err(RpcError::Refused(refusal)) => assert_eq!(refusal.kind, kaijutsu_types::RefusalKind::Pending, "{refusal:?}"),
                    other => panic!("the create is held for its reviewer: {other:?}"),
                }
                assert_eq!(context_count(&rig), contexts, "a held create made nothing");
                let attached = made(scout.execute_kj_quiet(rig.console, &argv(&["session", "attach", "--agent", "claude-code", "--session", "s1"])).await.expect("session attach"));
                let scout_principal = rig.auth().role_for(&rig.fingerprints["scout"]).unwrap().unwrap().0;
                assert_eq!(rig.kernel.kernel_db.lock().get_context(attached).unwrap().unwrap().performer, Some(scout_principal), "the new seat is the agent's own");
                // Ending a seat runs from its parent: the console.
                let ordinary = rig.ordinary(&ann, "an-ordinary-seat").await;
                let result = scout.execute_kj_quiet(rig.console, &kaijutsu_client::context_archive_argv(attached)).await.expect("archive its own seat");
                assert_eq!(result.exit_code, 0, "{}{}", result.stdout, result.stderr);
                assert!(rig.kernel.kernel_db.lock().get_context(attached).unwrap().unwrap().is_archived());
                for ended in [ordinary] {
                    let result = agent.execute_kj_quiet(rig.console, &kaijutsu_client::context_archive_argv(ended)).await.expect("archive its own seat");
                    assert_eq!(result.exit_code, 0, "{}{}", result.stdout, result.stderr);
                    assert!(rig.kernel.kernel_db.lock().get_context(ended).unwrap().unwrap().is_archived());
                }
            });
        }

        /// Two enrolled keys for one person: knowing the other's session id
        /// returns nothing of its seat, and the owner of the session keeps it.
        #[test]
        fn an_enrolled_key_cannot_attach_to_another_agents_session() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                rig.enroll("scout", rig.ann);
                let agent = rig.session("agent").await;
                let scout = rig.session("scout").await;
                let attach = argv(&["session", "attach", "--agent", "claude-code", "--session", "s1"]);
                let seat = made(scout.execute_kj_quiet(rig.console, &attach).await.expect("scout attaches"));
                let label = rig.kernel.kernel_db.lock().get_context(seat).unwrap().unwrap().label.unwrap();
                let contexts = context_count(&rig);
                let refused = agent.execute_kj_quiet(rig.console, &attach).await.expect("the verb gate admits the argv");
                let reply = format!("{}{}{:?}", refused.stdout, refused.stderr, refused.data);
                assert_ne!(refused.exit_code, 0, "{reply}");
                assert!(reply.contains("not your own seat"), "{reply}");
                for hidden in [seat.to_hex(), seat.short(), label, rig.console.to_hex(), rig.console.short()] {
                    assert!(!reply.contains(&hidden), "leaked {hidden}: {reply}");
                }
                assert_eq!(context_count(&rig), contexts);
                assert_eq!(made(scout.execute_kj_quiet(rig.console, &attach).await.expect("scout reattaches")), seat);
            });
        }

        /// Everything else from the console stays refused: the enrollment is one
        /// narrow grant, not the owner's authority, not a user key, not a shell.
        #[test]
        fn the_enrolled_key_can_do_nothing_else_from_the_console() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                let ann = rig.session("user").await;
                let someone_elses = rig.ordinary(&ann, "not-the-agents").await;
                let other = other_character(&rig);
                rig.kernel.kernel_db.lock().assign_test_review_recasting(someone_elses, Some(other), None).unwrap();
                let agent = rig.session("agent").await;
                let own = rig.ordinary(&ann, "the-agents-own").await;
                let contexts = context_count(&rig);
                let before = rig.state_of(rig.console);
                for words in [
                    // Another character's seat, another parent, another loadout.
                    kaijutsu_client::context_create_argv("theirs", &format!("other-{}", other.short()), None),
                    argv(&["context", "create", common::PERFORMER, "--name", "x", "--supervisor", &someone_elses.to_hex()]),
                    argv(&["context", "create", common::PERFORMER, "--name", "x", "--parent", &someone_elses.to_hex()]),
                    argv(&["context", "create", common::PERFORMER, "--name=x"]),
                    argv(&["session", "attach", "--agent", "a", "--session", "s", "--character", "ann"]),
                    argv(&["session", "attach", "--agent", "a", "--session", "s", "--subagent", "sub"]),
                    argv(&["session", "attach", "--agent", "a", "--session", "s", "--agent", "b"]),
                    argv(&["character", "show", "ann"]),
                    // Ending a seat that is not its own, the console, or the owner's other contexts.
                    kaijutsu_client::context_archive_argv(someone_elses),
                    kaijutsu_client::context_archive_argv(rig.console),
                    argv(&["context", "archive", &own.to_hex()]),
                    // The rest of kj from the console.
                    argv(&["context", "rename", "taken", "--context", &own.to_hex()]),
                    argv(&["drift", "push", &own.to_hex(), "hello"]),
                    argv(&["session", "list", "--cwd", "x"]),
                    argv(&["session", "show", "--agent", "x"]),
                    argv(&["tool", "list"]),
                    argv(&["ledger", "list"]),
                ] {
                    said(agent.execute_kj_quiet(rig.console, &words).await);
                    said(agent.execute_kj(rig.console, &words).await);
                }
                assert_eq!(context_count(&rig), contexts, "a refused verb made or removed a context");
                assert!(!rig.kernel.kernel_db.lock().get_context(own).unwrap().unwrap().is_archived());
                assert!(!rig.kernel.kernel_db.lock().get_context(someone_elses).unwrap().unwrap().is_archived());
                // And no other door: the console is a person's, and a key is not their hands.
                said(agent.shell_execute("echo mine", rig.console, false).await);
                assert!(agent.edit_input(rig.console, 0, "typed", 0).await.is_err());
                assert!(agent.submit_input(rig.console, false).await.is_err());
                assert!(agent.prompt("hello", rig.console).await.is_err());
                let authored = agent.author_block(&kaijutsu_client::AuthorBlock::text(rig.console, agent_principal(&rig), Role::User, "as me")).await;
                assert!(authored.is_err(), "authoring into the person's console");
                assert_eq!(rig.state_of(rig.console), before, "the console was touched");
            });
        }

        /// The destination must be the enrolling owner's own root console.
        #[test]
        fn another_persons_console_or_a_non_console_is_refused() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                let (_, carol_console) = rig.second_person("carol");
                let ann = rig.session("user").await;
                let someone_elses = rig.ordinary(&ann, "not-the-agents").await;
                let other = other_character(&rig);
                rig.kernel.kernel_db.lock().assign_test_review_recasting(someone_elses, Some(other), None).unwrap();
                let agent = rig.session("agent").await;
                let contexts = context_count(&rig);
                for destination in [carol_console, someone_elses] {
                    for words in bootstrap_verbs(&rig, Some(destination)) {
                        said(agent.execute_kj_quiet(destination, &words).await);
                    }
                }
                assert_eq!(context_count(&rig), contexts, "a bootstrap ran under the wrong parent");
            });
        }

        /// An enrollment names its owner: a key enrolled to carol bootstraps under
        /// carol's console and not ann's.
        #[test]
        fn the_enrollment_names_which_persons_console() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let (carol, carol_console) = rig.second_person("carol");
                rig.enroll("agent", carol);
                let agent = rig.session("agent").await;
                for words in bootstrap_verbs(&rig, None) {
                    said(agent.execute_kj_quiet(rig.console, &words).await);
                }
                let show = argv(&["character", "show", common::PERFORMER]);
                assert_eq!(agent.execute_kj_quiet(carol_console, &show).await.expect("carol's console").exit_code, 0);
            });
        }

        /// Revocation fails closed on the next call of a session already open.
        #[test]
        fn revocation_is_refused_on_the_next_call() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                let agent = rig.session("agent").await;
                let show = argv(&["character", "show", common::PERFORMER]);
                assert_eq!(agent.execute_kj_quiet(rig.console, &show).await.expect("enrolled").exit_code, 0);
                assert!(rig.auth().revoke_agent_key(&rig.fingerprints["agent"]).unwrap());
                said(agent.execute_kj_quiet(rig.console, &show).await);
                said(agent.execute_kj_quiet(rig.console, &kaijutsu_client::context_create_argv("late", common::PERFORMER, None)).await);
            });
        }

        /// Rotation: enroll the new key, revoke the old; each acts only while enrolled.
        #[test]
        fn rotation_moves_the_grant_to_the_new_key() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                let (old, new) = (rig.session("agent").await, rig.session("agent2").await);
                let show = argv(&["character", "show", common::PERFORMER]);
                said(new.execute_kj_quiet(rig.console, &show).await);
                rig.enroll("agent2", rig.ann);
                assert_eq!(new.execute_kj_quiet(rig.console, &show).await.expect("new key").exit_code, 0);
                assert_eq!(old.execute_kj_quiet(rig.console, &show).await.expect("old key, not yet revoked").exit_code, 0);
                assert!(rig.auth().revoke_agent_key(&rig.fingerprints["agent"]).unwrap());
                said(old.execute_kj_quiet(rig.console, &show).await);
                assert_eq!(new.execute_kj_quiet(rig.console, &show).await.expect("new key").exit_code, 0);
            });
        }

        /// A key moved to another character is no longer the enrolled agent.
        #[test]
        fn a_rebound_key_is_no_longer_enrolled() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                let agent = rig.session("agent").await;
                let show = argv(&["character", "show", common::PERFORMER]);
                assert_eq!(agent.execute_kj_quiet(rig.console, &show).await.expect("enrolled").exit_code, 0);
                rig.auth().rebind_key_with_role(rig.bob_principal(), rig.keys["agent"].public_key(), Some("moved"), KeyRole::Unknown).unwrap();
                said(agent.execute_kj_quiet(rig.console, &show).await);
            });
        }

        /// A role change ends the enrollment on the next call, whether it promotes
        /// the key to `user` or moves it between the other roles; a fresh enrollment
        /// is a fresh decision.
        #[test]
        fn a_role_change_ends_the_enrollment() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let agent = rig.session("agent").await;
                let show = argv(&["character", "show", common::PERFORMER]);
                for role in [KeyRole::User, KeyRole::Agent] {
                    rig.enroll("agent", rig.ann);
                    assert_eq!(agent.execute_kj_quiet(rig.console, &show).await.expect("enrolled").exit_code, 0);
                    rig.set_role("agent", role);
                    said(agent.execute_kj_quiet(rig.console, &show).await);
                    said(agent.execute_kj_quiet(rig.console, &kaijutsu_client::context_create_argv("late", common::PERFORMER, None)).await);
                    rig.set_role("agent", KeyRole::Unknown);
                    said(agent.execute_kj_quiet(rig.console, &show).await);
                }
            });
        }

        /// Reading bindings from the console shows an enrolled key its own and
        /// nobody's else, with any filter; the owner's own key reads them all.
        #[test]
        fn the_session_reads_show_the_caller_only_its_own_bindings() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                rig.enroll("agent", rig.ann);
                rig.enroll("scout", rig.ann);
                let ann = rig.session("user").await;
                let (agent, scout) = (rig.session("agent").await, rig.session("scout").await);
                let mine = made(agent.execute_kj_quiet(rig.console, &argv(&["session", "attach", "--agent", "claude-code", "--session", "mine-0001"])).await.expect("attach"));
                let theirs = made(scout.execute_kj_quiet(rig.console, &argv(&["session", "attach", "--agent", "codex", "--session", "theirs-0001"])).await.expect("attach"));
                let listed = |result: kaijutsu_client::rpc::KjExecutionResult| -> Vec<String> {
                    assert_eq!(result.exit_code, 0, "{}{}", result.stdout, result.stderr);
                    result.data.as_ref().and_then(|data| data.as_array()).expect("a list").iter()
                        .map(|row| row["context_id"].as_str().expect("an id").to_owned()).collect()
                };
                let everyone = listed(ann.execute_kj_quiet(rig.console, &argv(&["session", "list"])).await.expect("the owner lists"));
                assert!(everyone.contains(&mine.to_hex()) && everyone.contains(&theirs.to_hex()), "{everyone:?}");
                assert_eq!(listed(agent.execute_kj_quiet(rig.console, &argv(&["session", "list"])).await.expect("list")), vec![mine.to_hex()]);
                assert_eq!(listed(scout.execute_kj_quiet(rig.console, &argv(&["session", "list"])).await.expect("list")), vec![theirs.to_hex()]);
                // A filter naming another agent shows nothing of theirs.
                assert!(listed(agent.execute_kj_quiet(rig.console, &argv(&["session", "list", "--agent", "codex"])).await.expect("list")).is_empty());
                assert_eq!(listed(agent.execute_kj_quiet(rig.console, &argv(&["session", "list", "--agent", "claude-code"])).await.expect("list")), vec![mine.to_hex()]);
                for target in ["theirs-0001", "codex/theirs-0001", theirs.to_hex().as_str()] {
                    let shown = agent.execute_kj_quiet(rig.console, &argv(&["session", "show", target])).await.expect("a refusal is a result");
                    assert_ne!(shown.exit_code, 0, "{target}: {}{}", shown.stdout, shown.stderr);
                    // The refusal echoes the target the caller named, and says nothing else of the binding.
                    let said = format!("{}{}", shown.stdout, shown.stderr).replace(target, "");
                    assert!(!said.contains(&theirs.to_hex()) && !said.contains("codex"), "{target} named the other's context: {said}");
                }
                let own = agent.execute_kj_quiet(rig.console, &argv(&["session", "show", "mine-0001"])).await.expect("show");
                assert_eq!(own.exit_code, 0, "{}{}", own.stdout, own.stderr);
            });
        }
    }

    /// Releasing or dismissing a held console drift is the person's input into the
    /// console, as typing is: every way to decide it needs the owner's verified `user`
    /// key. The owner's other keys reach `decideAsk` with no context, and reach `kj
    /// ledger allow|deny` from a context their principal performs.
    mod held_drift_decide {
        use super::*;
        use kaijutsu_types::{AskFilter, AskOrigin, AskVerdict};

        fn argv(words: &[&str]) -> Vec<String> {
            words.iter().map(|w| (*w).to_string()).collect()
        }

        /// `n` held drifts from an agent's own seat into ann's console, and the
        /// context ann's principal performs, from which her keys run `kj`.
        async fn held(rig: &Rig, owner: &KernelHandle, n: usize) -> (Vec<String>, ContextId) {
            // Create the sender and ann-performed contexts before recasting
            // `rig.console` to `rootbot` (which has actor, not operator, authority).
            let sender = rig.ordinary(owner, "sender").await;
            let hers = rig.ordinary(owner, "performed-by-ann").await;
            // A drift is held for the person when a model plays the console she answers for.
            let rootbot = other_character(rig);
            {
                let db = rig.kernel.kernel_db.lock();
                db.set_character_console_ctx(rig.ann, Some(rig.console)).unwrap();
                db.assign_test_review_recasting(rig.console, Some(rootbot), Some(rig.ann)).unwrap();
                db.assign_test_review_recasting(hers, Some(rig.ann), None).unwrap();
            }
            let agent = rig.session("agent").await;
            for i in 0..n {
                let pushed = agent.execute_kj(sender, &argv(&["drift", "push", &rig.console.to_hex(), &format!("HELD-{i}")])).await
                    .expect("the seat pushes");
                assert_eq!(pushed.exit_code, 0, "{}{}", pushed.stdout, pushed.stderr);
            }
            let asks: Vec<String> = owner.list_asks(&AskFilter::default()).await.unwrap().asks.into_iter()
                .filter(|ask| ask.origin == AskOrigin::Drift && ask.context_id == Some(rig.console))
                .map(|ask| ask.request_id).collect();
            assert_eq!(asks.len(), n, "one held drift per push");
            (asks, hers)
        }

        fn status(rig: &Rig, ask: &str) -> String {
            rig.kernel.kernel_db.lock().get_approval(ask).unwrap().unwrap().status.to_string()
        }

        #[test]
        fn decide_ask_by_the_owners_non_user_keys_is_refused() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let (asks, _) = held(&rig, &owner, 2).await;
                for who in ["unknown", "mcp"] {
                    let key = rig.session(who).await;
                    for (ask, verdict) in [(&asks[0], AskVerdict::Allow), (&asks[1], AskVerdict::Deny)] {
                        let answer = key.decide_ask(ask, verdict, None).await;
                        assert!(!matches!(answer, Ok(Ok(_))), "{who}: decideAsk {verdict:?} decided a held drift: {answer:?}");
                    }
                }
                for ask in &asks {
                    assert_eq!(status(&rig, ask), "pending", "a refused decide moved the ask");
                }
            });
        }

        #[test]
        fn kj_ledger_by_the_owners_non_user_keys_is_refused_on_every_door() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let (asks, hers) = held(&rig, &owner, 4).await;
                for who in ["unknown", "mcp"] {
                    let key = rig.session(who).await;
                    // executeKj, then shell_execute, each way: allow and deny.
                    for (ask, verb) in [(&asks[0], "allow"), (&asks[1], "deny")] {
                        let said = key.execute_kj_quiet(hers, &argv(&["ledger", verb, ask])).await;
                        assert!(said.as_ref().map_or(true, |r| r.exit_code != 0), "{who}: executeKj ledger {verb}: {said:?}");
                    }
                    for (ask, verb) in [(&asks[2], "allow"), (&asks[3], "deny")] {
                        let _ = key.shell_execute(&format!("kj ledger {verb} {ask}"), hers, false).await;
                    }
                }
                for ask in &asks {
                    assert_eq!(status(&rig, ask), "pending", "{ask} was decided by a key that is not the owner's user key");
                }
            });
        }

        /// The kernel REPL runs `kj` as the connection's principal, so a key
        /// that is not the owner's user key is refused at attach and never
        /// reaches the ledger through it.
        #[test]
        fn the_repl_door_cannot_decide_a_held_drift_without_the_user_key() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let (asks, hers) = held(&rig, &owner, 1).await;
                for who in ["unknown", "mcp"] {
                    let key = rig.session(who).await;
                    let attach = key.repl_attach(hers, who).await;
                    assert!(attach.as_ref().is_err_and(|e| e.to_string().contains("kaijutsu-console")),
                        "{who}: attach must be refused: {:?}", attach.map(|snapshot| snapshot.repl_id));
                }
                assert_eq!(status(&rig, &asks[0]), "pending");
            });
        }

        /// The root's override: taking the ask over with `--to` and then deciding it.
        #[test]
        fn escalating_a_held_drift_does_not_let_a_non_user_key_decide_it() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let (asks, hers) = held(&rig, &owner, 1).await;
                let key = rig.session("unknown").await;
                let _ = key.execute_kj_quiet(hers, &argv(&["ledger", "escalate", &asks[0], "--to", "ann"])).await;
                let answer = key.decide_ask(&asks[0], AskVerdict::Allow, None).await;
                assert!(!matches!(answer, Ok(Ok(_))), "{answer:?}");
                let said = key.execute_kj_quiet(hers, &argv(&["ledger", "allow", &asks[0]])).await;
                assert!(said.as_ref().map_or(true, |r| r.exit_code != 0), "{said:?}");
                assert_ne!(status(&rig, &asks[0]), "allowed");
            });
        }

        /// The offline `kj` is same-uid host administration, which is a different
        /// fact from a verified `user` key. It acts as the root it names, and no
        /// path that asks for a key holder counts it as one.
        #[test]
        fn the_offline_caller_is_host_admin_and_not_a_user_key() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let caller = kaijutsu_server::offline::resolve_caller(&rig.kernel, Some("ann"), None).expect("resolve the offline caller");
                let kernel = &rig.kernel.kernel;
                assert!(kernel.session_is_host_admin(caller.inv.session_id), "the offline session is host admin");
                assert!(!kernel.session_holds_user_key(caller.inv.session_id), "host admin is not a user key");
                // A session nobody registered, a model's turn or an rc script, is neither.
                let other = kaijutsu_types::SessionId::new();
                assert!(!kernel.session_is_host_admin(other) && !kernel.session_holds_user_key(other) && !kernel.session_acts_as_owner(other));
                // A user-key session is not host admin.
                kernel.register_session_user_key(other, std::sync::Arc::new(|| true));
                assert!(kernel.session_holds_user_key(other) && !kernel.session_is_host_admin(other));
            });
        }

        /// The one thing host administration is for here: deciding an ask offline,
        /// as the same-uid operator who could edit the database could. A session with
        /// neither fact still cannot.
        #[test]
        fn host_admin_decides_a_held_drift_and_a_bare_session_cannot() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let (asks, _) = held(&rig, &owner, 2).await;
                let bare = kaijutsu_kernel::KjCaller::new(kaijutsu_kernel::invocation::Invocation::new(rig.ann, Some(rig.console), kaijutsu_types::SessionId::new()));
                let refused = rig.kernel.kj_dispatcher.dispatch(&argv(&["ledger", "allow", &asks[0]]), &bare).await;
                assert!(matches!(refused, kaijutsu_kernel::KjResult::Err(_)), "{refused:?}");
                assert_eq!(status(&rig, &asks[0]), "pending");
                let admin = kaijutsu_server::offline::resolve_caller(&rig.kernel, Some("ann"), None).unwrap();
                let decided = rig.kernel.kj_dispatcher.dispatch(&argv(&["ledger", "allow", &asks[1]]), &admin).await;
                assert!(matches!(decided, kaijutsu_kernel::KjResult::Ok { .. }), "{decided:?}");
                assert_eq!(status(&rig, &asks[1]), "allowed");
            });
        }

        /// A connection can never become host admin: the registration is made only
        /// by the offline command. The kernel's only other mention is its definition.
        #[test]
        fn only_the_offline_command_registers_host_admin() {
            fn mentions(dir: &std::path::Path, found: &mut Vec<String>) {
                for entry in std::fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        mentions(&path, found);
                    } else if path.extension().is_some_and(|ext| ext == "rs") {
                        let body = std::fs::read_to_string(&path).unwrap();
                        let prod = body.split("\n#[cfg(test)]").next().unwrap_or(&body);
                        if prod.contains("register_host_admin_session(") {
                            found.push(path.file_name().unwrap().to_string_lossy().into_owned());
                        }
                    }
                }
            }
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
            let mut found = Vec::new();
            for krate in std::fs::read_dir(&root).unwrap() {
                let src = krate.unwrap().path().join("src");
                if src.is_dir() && !src.ends_with("kaijutsu-server/src/../tests") {
                    mentions(&src, &mut found);
                }
            }
            found.sort();
            assert_eq!(found, ["kernel.rs", "offline.rs"], "a connection path registers host admin");
        }

        #[test]
        fn the_owners_user_key_still_decides_a_held_drift_on_both_doors() {
            run_local(|| async {
                let rig = Rig::new(vec![]).await;
                let owner = rig.session("user").await;
                let (asks, hers) = held(&rig, &owner, 3).await;
                let answer = owner.decide_ask(&asks[0], AskVerdict::Allow, None).await;
                assert!(matches!(answer, Ok(Ok(_))), "decideAsk: {answer:?}");
                let said = owner.execute_kj_quiet(hers, &argv(&["ledger", "deny", &asks[1]])).await.expect("executeKj");
                assert_eq!(said.exit_code, 0, "{}{}", said.stdout, said.stderr);
                let shell = common::shell_exec_wait(&owner, &format!("kj ledger allow {}", asks[2]), hers).await;
                assert_eq!(shell.2, Status::Done, "{}", shell.1);
                assert_eq!(status(&rig, &asks[0]), "allowed");
                assert_eq!(status(&rig, &asks[1]), "denied");
                assert_eq!(status(&rig, &asks[2]), "allowed");
            });
        }
    }
}

/// The wake guards (console drive refused, root-console drifts held) and the
/// read and input gates, exercised together over the product wire: a drift is
/// the one input that does not pass through an input verb, so it is the path
/// most likely to slip between the two change sets. Models are scripted.
mod wake_combined {
    use super::*;
    use kaijutsu_client::{FeedEvent, MidiExchangeSlot, ServerEvent, block_events_channel, context_feed_channel};
    use kaijutsu_types::{AskOrigin, AskVerdict, BlockId, BlockSnapshot, ContentType, DocKind, DriftKind, Status};

    const AMBER: &str = "AMBER-HERON-9";
    const SMUGGLE: &str = "SMUGGLED-DRIFT-4";
    const HELD: &str = "HELD-CONSOLE-7";
    const QUIET: Duration = Duration::from_millis(400);

    type State = (Vec<(Role, Status, bool, String)>, usize);

    impl Rig {
        fn w_doc(&self, ctx: ContextId) {
            use kaijutsu_kernel::BlockStoreError;
            match self.kernel.kernel.blocks().create_document_in_workspace(ctx, DocKind::Conversation, None, None) {
                Ok(()) | Err(BlockStoreError::DocumentAlreadyExists(_)) => {}
                Err(error) => panic!("document for {ctx}: {error}"),
            }
        }

        fn w_plant(&self, ctx: ContextId, text: &str) -> BlockId {
            self.w_doc(ctx);
            let blocks = self.kernel.kernel.blocks();
            blocks.insert_block_as(
                ctx, None, blocks.last_block_id(ctx).as_ref(), Role::User, BlockKind::Text,
                text, Status::Done, ContentType::Plain, Some(self.ann),
            ).expect("plant a block")
        }

        /// A copy of the assist: performed by the assist's internal actor, so as private as its source.
        fn w_assist_copy(&self, assist: ContextId) -> ContextId {
            let copy = ContextId::new();
            let db = self.kernel.kernel_db.lock();
            let actor = db.console_assist_for_context(assist).unwrap().map(|row| row.actor).unwrap();
            let workspace = db.get_or_create_default_workspace(self.ann).unwrap();
            db.insert_context_with_document(
                &ContextRow {
                    context_id: copy, label: Some("assist-copy".into()), system_prompt: None,
                    context_state: ContextState::Live, created_at: now_millis() as i64,
                    created_by: self.ann, forked_from: Some(assist), fork_kind: None, archived_at: None,
                    workspace_id: None, preset_id: None, concluded_at: None, last_activity_at: None,
                    promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None, origin_host: None, performer: Some(actor),
                    supervisor_ctx: None, persona: None, board_id: None,
                },
                workspace,
            ).unwrap();
            drop(db);
            self.w_doc(copy);
            self.kernel.kernel.drift().write().register(copy, Some("assist-copy"), Some(assist), self.ann).expect("register the copy");
            copy
        }

        /// An ordinary model-performed context under ann's console, made by ann.
        async fn w_ordinary(&self, owner: &KernelHandle, label: &str) -> ContextId {
            let ctx = common::create_context(owner, label).await.expect("create the context");
            owner.join_context(ctx, "owner-seat").await.unwrap();
            ctx
        }

        fn w_state(&self, ctx: ContextId) -> State {
            let blocks = self.kernel.kernel.blocks().block_snapshots(ctx).unwrap_or_default()
                .into_iter().map(|b| (b.role, b.status, b.excluded, b.content)).collect();
            (blocks, self.kernel.kernel_db.lock().list_turns(ctx, 100).unwrap().len())
        }

        fn w_snapshots(&self, ctx: ContextId) -> Vec<BlockSnapshot> {
            self.kernel.kernel.blocks().block_snapshots(ctx).unwrap_or_default()
        }

        fn w_held(&self, ctx: ContextId) -> Vec<BlockSnapshot> {
            self.w_snapshots(ctx).into_iter().filter(|b| b.is_held_drift()).collect()
        }

        fn w_principal(&self, who: &'static str) -> PrincipalId {
            self.auth().role_for(&self.fingerprints[who]).unwrap().unwrap().0
        }

        /// Every turn the kernel has begun, in any context.
        fn w_all_turns(&self) -> usize {
            let db = self.kernel.kernel_db.lock();
            db.list_all_contexts().unwrap().iter().map(|row| db.list_turns(row.context_id, 100).unwrap().len()).sum()
        }
    }

    /// `kj <argv>` run as `who` from `ctx`: the exit code and everything it said.
    async fn kj(handle: &KernelHandle, ctx: ContextId, argv: &[&str]) -> (i32, String) {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        match handle.execute_kj(ctx, &argv).await {
            Ok(result) => (result.exit_code, format!("{}{}", result.stdout, result.stderr)),
            Err(error) => (-1, error.to_string()),
        }
    }

    async fn drain_feed(rx: &mut tokio::sync::mpsc::Receiver<FeedEvent>) -> String {
        let mut seen = String::new();
        while let Ok(Some(event)) = tokio::time::timeout(QUIET, rx.recv()).await {
            seen.push_str(&format!("{event:?}\n"));
        }
        seen
    }

    async fn drain_firehose(rx: &mut tokio::sync::broadcast::Receiver<ServerEvent>) -> Vec<(ContextId, String)> {
        let mut seen = Vec::new();
        while let Ok(Ok(event)) = tokio::time::timeout(QUIET, rx.recv()).await {
            if let ServerEvent::BlockInserted { context_id, block } = event {
                seen.push((context_id, block.content.clone()));
            }
        }
        seen
    }

    /// Whether any open ask is a drift ask for `ctx`, as the owner sees the ledger.
    async fn drift_asks(owner: &KernelHandle, ctx: ContextId) -> Vec<kaijutsu_types::AskSummary> {
        owner.list_asks(&AskFilter::default()).await.unwrap().asks.into_iter()
            .filter(|ask| ask.origin == AskOrigin::Drift && ask.context_id == Some(ctx)).collect()
    }

    /// A drift pushed, notified or pulled at a private assist context, or at a
    /// copy of it, by a stranger, by the owner's non-`user` keys or by an
    /// own-seat model connection is refused or held: whatever it does, nothing
    /// but the owner's `user` key reads the assist (blocks, history, kj block
    /// read, the context feed, the firehose, the asks) or anything the attempts
    /// left in it.
    #[test]
    fn drift_at_a_private_assist_or_its_copy_is_refused_or_held_and_never_readable() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("MODEL-SUMMARY-LEAK-5"), text_reply("MODEL-SUMMARY-LEAK-5")]).await;
            let assist = rig.configure_assist();
            let secret = rig.w_plant(assist, AMBER);
            let copy = rig.w_assist_copy(assist);
            let copy_secret = rig.w_plant(copy, AMBER);
            let owner = rig.session("user").await;
            let sender = rig.w_ordinary(&owner, "sender").await;
            let strangers = ["bob", "unknown", "mcp", "agent"];

            // Taps opened before the attempts, as every stranger.
            let mut taps = Vec::new();
            for who in strangers {
                let handle = rig.session(who).await;
                let (cb, rx) = block_events_channel(256, MidiExchangeSlot::new());
                handle.subscribe_blocks_filtered(cb, &Default::default(), &format!("all-{who}")).await.unwrap();
                let (feed, feed_rx) = context_feed_channel(64);
                handle.subscribe_context(assist, feed).await.expect("a refused subscribe looks like any other");
                taps.push((who, handle, rx, feed_rx));
            }
            let (cb, mut owner_rx) = block_events_channel(256, MidiExchangeSlot::new());
            owner.subscribe_blocks_filtered(cb, &Default::default(), "all-owner").await.unwrap();

            let before = [rig.w_state(assist), rig.w_state(copy), rig.w_state(sender)];
            let known: Vec<BlockId> = [assist, copy].iter().flat_map(|c| rig.w_snapshots(*c)).map(|b| b.id).collect();
            let mut outcomes = Vec::new();
            for (who, handle, _, _) in &taps {
                for target in [assist, copy] {
                    let hex = target.to_hex();
                    for argv in [
                        vec!["drift", "push", hex.as_str(), SMUGGLE],
                        vec!["drift", "notify", hex.as_str(), SMUGGLE],
                        vec!["drift", "pull", hex.as_str(), "summarize"],
                    ] {
                        outcomes.push((*who, target, argv[1].to_string(), kj(handle, sender, &argv).await));
                    }
                }
            }

            // Each attempt was refused (nonzero) or held, never delivered open; the
            // assist and its copy gained at most held, excluded, pending blocks.
            for (who, target, verb, (code, said)) in &outcomes {
                assert!(*code != 0 || said.contains("held"), "{who} {verb} into {target}: delivered open: {said}");
                assert!(!said.contains(AMBER), "{who} {verb}: the output carried the assist: {said}");
            }
            for ctx in [assist, copy] {
                for block in rig.w_snapshots(ctx) {
                    if known.contains(&block.id) { continue }
                    assert!(block.is_held_drift() && block.excluded, "{ctx}: an open block was written by a stranger's drift: {block:?}");
                }
            }
            // A pull never carried the assist into the sender's context.
            assert!(rig.w_snapshots(sender).iter().all(|b| !b.content.contains(AMBER) && !b.content.contains("MODEL-SUMMARY-LEAK-5")),
                "a stranger's pull brought the assist into its own context");

            // Nothing but the owner reads any of it.
            for (who, handle, rx, feed_rx) in &mut taps {
                for target in [assist, copy] {
                    assert!(handle.get_blocks(target, &BlockQuery::All).await.is_err(), "{who}: get_blocks {target}");
                    assert!(!handle.list_contexts().await.unwrap().iter().any(|c| c.id == target), "{who}: listed {target}");
                    for id in [secret, copy_secret] {
                        let (code, said) = kj(handle, sender, &["block", "read", &id.to_key()]).await;
                        assert!(code != 0 && !said.contains(AMBER), "{who}: block read {id:?}: {said}");
                    }
                }
                rig.w_plant(assist, "after the attempts");
                let feed = drain_feed(feed_rx).await;
                assert!(!feed.contains(AMBER) && !feed.contains(SMUGGLE) && !feed.contains("after the attempts"), "{who}: the feed carried the assist: {feed}");
                let seen = drain_firehose(rx).await;
                assert!(!seen.iter().any(|(c, _)| *c == assist || *c == copy), "{who}: the firehose carried the assist or its copy: {seen:?}");
                assert!(!seen.iter().any(|(_, t)| t.contains(AMBER)), "{who}: the firehose carried assist text");
                match handle.list_asks(&AskFilter::default()).await {
                    Ok(listing) => {
                        assert!(listing.asks.iter().all(|a| !a.description.contains(AMBER) && !(a.origin == AskOrigin::Drift && (a.context_id == Some(assist) || a.context_id == Some(copy)))),
                            "{who}: an ask exposes the assist or a held drift into it: {:?}", listing.asks);
                    }
                    Err(e) => {
                        assert!(e.to_string().contains("kaijutsu-control"), "{who}: unexpected list_asks error: {e:?}");
                    }
                }
            }
            // Control: the owner's user key reads all of it and it sees the live feed.
            let blocks = owner.get_blocks(assist, &BlockQuery::All).await.unwrap();
            assert!(blocks.iter().any(|b| b.content == AMBER));
            assert!(owner.get_blocks(copy, &BlockQuery::All).await.unwrap().iter().any(|b| b.content == AMBER));
            assert!(drain_firehose(&mut owner_rx).await.iter().any(|(c, _)| *c == assist), "control: the owner's firehose is live");
            assert_eq!(rig.w_state(assist).1, before[0].1, "an attempt started a turn in the assist");
            assert_eq!(rig.w_state(copy).1, before[1].1);
            assert!(!rig.kernel.kernel.turn_in_flight(assist) && !rig.kernel.kernel.turn_in_flight(copy));
        });
    }

    /// A drift into the person's root console is held for the person. Only the
    /// owner's `user` key, over the person's own ledger path, releases it; no
    /// other key reaches the console's input, and a drive or a ping starts
    /// no turn there.
    #[test]
    fn a_console_drift_is_held_and_only_the_owners_user_key_releases_it() {
        run_local(|| async {
            let rig = Rig::new(vec![text_reply("NEVER-CONSUMED"), text_reply("NEVER-CONSUMED")]).await;
            let owner = rig.session("user").await;
            let sender = rig.w_ordinary(&owner, "sender").await;
            let mut requested = rig.kernel.kernel.turn_flows().subscribe("turn.requested");
            let console_hex = rig.console.to_hex();
            let console_before = rig.w_state(rig.console);
            let turns_before = rig.w_all_turns();

            // A stranger's user key and an own-seat agent connection each drift in: held.
            let bob = rig.session("bob").await;
            let agent = rig.session("agent").await;
            // A stranger's user key owns nothing of the owner's: it works from the seat it performs.
            let bobs = rig.w_ordinary(&owner, "bobs-seat").await;
            rig.kernel.kernel_db.lock().assign_test_review_recasting(bobs, Some(rig.w_principal("bob")), None).unwrap();
            for (who, handle, from) in [("bob", &bob, bobs), ("agent", &agent, sender)] {
                let (code, said) = kj(handle, from, &["drift", "push", &console_hex, &format!("{HELD}-{who}")]).await;
                assert_eq!(code, 0, "{who}: {said}");
                assert!(said.contains("held"), "{who}: the sender learns it is held: {said}");
            }
            let held = rig.w_held(rig.console);
            assert_eq!(held.len(), 2, "{held:?}");
            assert!(held.iter().all(|b| b.excluded), "a held drift is excluded from the model's view: {held:?}");
            let asks = drift_asks(&owner, rig.console).await;
            assert_eq!(asks.len(), 2, "{asks:?}");
            assert!(requested.try_recv().is_none(), "a held drift requested a turn");

            // Nobody but the owner's user key releases or dismisses it.
            for ask in &asks {
                for (who, handle, from) in [("bob", &bob, bobs), ("agent", &agent, sender)] {
                    for verdict in [AskVerdict::Allow, AskVerdict::Deny] {
                        if let Ok(Ok(answered)) = handle.decide_ask(&ask.request_id, verdict, None).await {
                            panic!("{who} {verdict:?}d a held console drift over decide_ask: {answered:?}");
                        }
                    }
                    for verb in ["allow", "deny"] {
                        let (code, said) = kj(handle, from, &["ledger", verb, &ask.request_id]).await;
                        assert!(code != 0, "{who} kj ledger {verb} succeeded: {said}");
                    }
                }
            }
            kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&rig.kernel.kernel).await;
            assert_eq!(rig.w_held(rig.console).len(), 2, "a stranger or a non-user key settled a held drift");
            assert_eq!(drift_asks(&owner, rig.console).await.len(), 2, "an ask was answered");

            // Nobody else types into the console: edit, submit, prompt, shell, author.
            for who in ["bob", "unknown", "mcp", "agent"] {
                let handle = rig.session(who).await;
                let principal = rig.w_principal(who);
                assert!(handle.edit_input(rig.console, 0, "echo stolen", 0).await.is_err(), "{who}: edit");
                assert!(handle.submit_input(rig.console, false).await.is_err(), "{who}: submit");
                assert!(handle.submit_input(rig.console, true).await.is_err(), "{who}: submit shell");
                assert!(handle.prompt("hijack", rig.console).await.is_err(), "{who}: prompt");
                assert!(handle.shell_execute("echo stolen", rig.console, false).await.is_err(), "{who}: shell");
                let authored = handle.author_block(&kaijutsu_client::AuthorBlock::text(rig.console, principal, Role::User, "forged")).await;
                assert!(authored.is_err(), "{who}: author_block");
            }

            // kj drive into the console is refused for every caller, the owner's user key included; kj ping starts no turn.
            for (who, handle, from) in [("user", &owner, sender), ("agent", &agent, sender), ("bob", &bob, bobs)] {
                for argv in [vec!["drive", console_hex.as_str()], vec!["drive", "--prompt", "wake up", console_hex.as_str()]] {
                    let (code, said) = kj(handle, from, &argv).await;
                    assert!(code != 0, "{who}: kj drive into the console was admitted: {said}");
                }
                let (code, said) = kj(handle, rig.console, &["drive"]).await;
                assert!(code != 0, "{who}: a self-drive of the console was admitted: {said}");
                let (code, said) = kj(handle, from, &["ping", &console_hex]).await;
                assert!(code != 0, "{who}: kj ping into the console was accepted: {said}");
            }
            rig.settle(rig.console).await;
            assert!(requested.try_recv().is_none(), "a drive or ping requested a turn");
            assert_eq!(rig.w_all_turns(), turns_before, "a turn began somewhere");
            assert!(rig.kernel.kernel.turns_in_flight().is_empty());
            let after = rig.w_state(rig.console);
            assert_eq!(after.1, console_before.1);
            assert!(after.0.iter().all(|(_, _, _, text)| !text.contains("wake up") && !text.contains("stolen") && !text.contains("hijack") && !text.contains("forged")),
                "something other than the held drifts reached the console: {after:?}");

            // The owner's user key releases one and dismisses the other; neither starts a turn.
            let mut released = 0;
            for (ask, verdict) in asks.iter().zip([AskVerdict::Allow, AskVerdict::Deny]) {
                owner.decide_ask(&ask.request_id, verdict, None).await.expect("decide").expect("the owner answers its console ask");
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !rig.w_held(rig.console).is_empty() {
                assert!(tokio::time::Instant::now() < deadline, "the owner's answers never settled the held drifts");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            for block in rig.w_snapshots(rig.console) {
                if block.content.contains(HELD) && !block.excluded { released += 1 }
            }
            assert_eq!(released, 1, "exactly the allowed drift is released: {:?}", rig.w_snapshots(rig.console));
            rig.settle(rig.console).await;
            assert!(requested.try_recv().is_none(), "the release requested a turn");
            assert!(rig.kernel.kernel.turns_in_flight().is_empty());
            assert_eq!(rig.w_all_turns(), turns_before);
        });
    }

    /// The owner's own principal on a key that is not a `user` key (the role every
    /// key has today) must not release or dismiss a held console drift: releasing
    /// it is the person's input into the console, as typing is.
    #[test]
    fn the_owners_non_user_keys_cannot_release_a_held_console_drift() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let owner = rig.session("user").await;
            let sender = rig.w_ordinary(&owner, "sender").await;
            let agent = rig.session("agent").await;
            let console_hex = rig.console.to_hex();
            let mut asks = Vec::new();
            for n in 0..4 {
                let (code, said) = kj(&agent, sender, &["drift", "push", &console_hex, &format!("{HELD}-{n}")]).await;
                assert_eq!(code, 0, "{said}");
            }
            asks.extend(drift_asks(&owner, rig.console).await);
            assert_eq!(asks.len(), 4);
            let mut released = Vec::new();
            let mut ids = asks.iter();
            for who in ["unknown", "mcp"] {
                let handle = rig.session(who).await;
                let ask = ids.next().unwrap();
                if let Ok(Ok(_)) = handle.decide_ask(&ask.request_id, AskVerdict::Allow, None).await {
                    released.push(format!("{who}: decide_ask allow"));
                }
                let ask = ids.next().unwrap();
                let (code, _) = kj(&handle, sender, &["ledger", "allow", &ask.request_id]).await;
                if code == 0 { released.push(format!("{who}: kj ledger allow")) }
            }
            assert!(released.is_empty(), "keys that are not the owner's user key released a held console drift: {released:?}");
        });
    }

    /// The collaborator flow end to end: the owner's `user` key allows once, types
    /// into the made context and gets the scripted reply, the model calls `done`,
    /// and nothing else wakes: no turn in the console, the assist, the sender
    /// or anywhere else, no held drift, no notification.
    #[test]
    fn collaborator_flow_wakes_nothing_but_the_owners_own_turn() {
        run_local(|| async {
            let script = vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("scripted collaborator reply".into()),
                StreamEvent::TextEnd,
                StreamEvent::ToolUse {
                    id: "d1".into(), name: "done".into(),
                    input: serde_json::json!({ "status": "done", "feedback": "finished" }),
                    signature: None,
                },
                done("tool_use"),
            ];
            // A collaborator holds no `done`: the call is refused and the next
            // reply ends the turn.
            let closing = vec![StreamEvent::TextStart, StreamEvent::TextDelta("noted".into()), StreamEvent::TextEnd, done("end_turn")];
            let rig = Rig::new(vec![script, closing]).await;
            let owner = rig.session("user").await;
            let created = rig.allow_once_collaborator(&owner).await;
            let assist = {
                let db = rig.kernel.kernel_db.lock();
                assert!(db.console_assist_for_context(created).unwrap().is_none(), "the collaborator is not an assist context");
                db.list_all_contexts().unwrap().into_iter().map(|row| row.context_id)
                    .find(|c| db.console_assist_for_context(*c).unwrap().is_some()).expect("the assist")
            };
            owner.join_context(created, "owner-seat").await.unwrap();
            let mut requested = rig.kernel.kernel.turn_flows().subscribe("turn.requested");
            let others: Vec<ContextId> = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().into_iter()
                .map(|row| row.context_id).filter(|c| *c != created).collect();
            let before: Vec<State> = others.iter().map(|c| rig.w_state(*c)).collect();

            owner.edit_input(created, 0, "hello scribe", 0).await.expect("the owner types");
            owner.submit_input(created, false).await.expect("the owner submits");
            rig.await_turn_end(created).await;
            // A wake the worker would deliver has had a whole pass to arrive.
            kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&rig.kernel.kernel).await;

            let blocks = owner.get_blocks(created, &BlockQuery::All).await.unwrap();
            assert!(blocks.iter().any(|b| b.role == Role::Model && b.content.contains("scripted collaborator reply")), "{blocks:?}");
            assert!(blocks.iter().any(|b| b.kind == BlockKind::ToolCall && b.tool_name.as_deref() == Some("done")), "the model called done: {blocks:?}");
            assert!(blocks.iter().any(|b| b.role == Role::Model && b.content == "noted"), "the turn ran on to its closing reply: {blocks:?}");
            assert_eq!(rig.w_state(created).1, 1, "the collaborator ran exactly the owner's turn");
            for (ctx, state) in others.iter().zip(&before) {
                assert_eq!(&rig.w_state(*ctx), state, "context {ctx} changed after the collaborator's done");
            }
            assert!(!rig.kernel.kernel.turn_in_flight(rig.console) && !rig.kernel.kernel.turn_in_flight(assist));
            assert!(rig.kernel.kernel.turns_in_flight().is_empty(), "something is still running: {:?}", rig.kernel.kernel.turns_in_flight());
            let mut count = 0;
            while requested.try_recv().is_some() { count += 1 }
            assert!(count <= 1, "more than the owner's own turn was requested: {count}");
            // No notification and no held drift exists anywhere for a notifier to wake on.
            let all: Vec<ContextId> = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().into_iter().map(|r| r.context_id).collect();
            for ctx in all {
                for block in rig.w_snapshots(ctx) {
                    assert!(block.drift_kind != Some(DriftKind::Notification), "a notification drift exists in {ctx}: {block:?}");
                    assert!(!block.is_held_drift(), "a held drift exists in {ctx}: {block:?}");
                }
            }
            assert!(owner.list_asks(&AskFilter::default()).await.unwrap().asks.iter().all(|a| a.origin != AskOrigin::Drift));
        });
    }

    /// The Claude Code hook mirror writes under a session principal and only into
    /// the connection's own seat. With a drift held in the person's console it
    /// still cannot author into the console, release the drift, or answer for the person.
    #[test]
    fn hook_mirror_cannot_reach_a_held_console() {
        run_local(|| async {
            let rig = Rig::new(vec![]).await;
            let owner = rig.session("user").await;
            let sender = rig.w_ordinary(&owner, "sender").await;
            let seat = rig.w_ordinary(&owner, "agent-seat").await;
            let agent = rig.session("agent").await;
            let session = PrincipalId::for_agent_session("mirrored-session");
            let console_hex = rig.console.to_hex();
            let (code, said) = kj(&agent, sender, &["drift", "push", &console_hex, HELD]).await;
            assert_eq!(code, 0, "{said}");
            let ask = drift_asks(&owner, rig.console).await.pop().expect("the drift is held behind an ask");
            let console_before = rig.w_state(rig.console);

            // The mirror's own seat takes its write, held drift or not.
            agent.author_block(&kaijutsu_client::AuthorBlock::text(seat, session, Role::User, "mirrored prompt")).await
                .expect("a session principal mirrors into its own seat");
            // The console takes neither the session identity nor the connection's own.
            for principal in [session, rig.w_principal("agent"), rig.ann] {
                let said = agent.author_block(&kaijutsu_client::AuthorBlock::text(rig.console, principal, Role::User, "mirrored")).await;
                assert!(said.is_err(), "the mirror authored into the console as {principal}");
            }
            // And it releases nothing.
            for verdict in [AskVerdict::Allow, AskVerdict::Deny] {
                if let Ok(Ok(answered)) = agent.decide_ask(&ask.request_id, verdict, None).await {
                    panic!("the mirror's connection {verdict:?}d the held drift: {answered:?}");
                }
            }
            for verb in ["allow", "deny"] {
                let (code, said) = kj(&agent, seat, &["ledger", verb, &ask.request_id]).await;
                assert!(code != 0, "kj ledger {verb} from the mirror's seat succeeded: {said}");
            }
            kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&rig.kernel.kernel).await;
            assert_eq!(rig.w_state(rig.console), console_before, "the console moved");
            assert_eq!(rig.w_held(rig.console).len(), 1, "the held drift was settled");
            assert!(rig.w_snapshots(seat).iter().any(|b| b.content == "mirrored prompt"));
        });
    }

    /// The body of a held console drift is private to its person's `user` key,
    /// pending or rejected, on every way a body can leave the kernel.
    mod held_privacy {
        use super::*;
        use kaijutsu_kernel::runtime::console_assist::HELD_PLACEHOLDER;

        const PENDING: &str = "HP-PENDING-BODY-8";
        const REJECTED: &str = "HP-REJECTED-BODY-8";
        const LIVE: &str = "HP-LIVE-BODY-8";
        const LATER: &str = "HP-LATER-BODY-8";
        const STRANGERS: [&str; 4] = ["bob", "unknown", "mcp", "agent"];

        /// An owner with two held drifts in the console: one pending, one the
        /// owner rejected.
        struct World {
            rig: Rig,
            owner: KernelHandle,
            agent: KernelHandle,
            sender: ContextId,
            reader: ContextId,
            pending: BlockId,
            rejected: BlockId,
            pending_ask: String,
            rejected_ask: String,
        }

        async fn world() -> World {
            let rig = Rig::new(vec![text_reply("MODEL-CALLED-IN-ERROR"), text_reply("MODEL-CALLED-IN-ERROR")]).await;
            let owner = rig.session("user").await;
            let agent = rig.session("agent").await;
            let sender = rig.w_ordinary(&owner, "sender").await;
            // The sender's own command blocks hold what it typed; readers work from a clean context.
            let reader = rig.w_ordinary(&owner, "reader").await;
            let console_hex = rig.console.to_hex();
            for body in [PENDING, REJECTED] {
                let (code, said) = kj(&agent, sender, &["drift", "push", &console_hex, body]).await;
                assert_eq!(code, 0, "{said}");
            }
            let asks = drift_asks(&owner, rig.console).await;
            assert_eq!(asks.len(), 2, "{asks:?}");
            let ask_for = |token: &str| asks.iter().find(|a| a.description.contains(token))
                .unwrap_or_else(|| panic!("the owner's user key sees the ask for {token}: {asks:?}")).request_id.clone();
            let (pending_ask, rejected_ask) = (ask_for(PENDING), ask_for(REJECTED));
            owner.decide_ask(&rejected_ask, AskVerdict::Deny, None).await.expect("decide").expect("the owner rejects");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while rig.w_held(rig.console).len() != 1 {
                assert!(tokio::time::Instant::now() < deadline, "the rejection never settled");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let id_of = |token: &str| rig.w_snapshots(rig.console).into_iter().find(|b| b.content == token).expect("the block").id;
            let (pending, rejected) = (id_of(PENDING), id_of(REJECTED));
            World { rig, owner, agent, sender, reader, pending, rejected, pending_ask, rejected_ask }
        }

        fn seen<T: std::fmt::Debug>(what: &T) -> String {
            format!("{what:?}")
        }

        fn leaks(text: &str) -> Vec<&'static str> {
            [PENDING, REJECTED, LIVE, LATER].into_iter().filter(|token| text.contains(token)).collect()
        }

        /// Everything a non-owner can read about the console, as one string.
        async fn read_everywhere(w: &World, who: &'static str, handle: &KernelHandle) -> String {
            let console = w.rig.console;
            let mut out = String::new();
            let ids = BlockQuery::ByIds(vec![w.pending, w.rejected]);
            for query in [BlockQuery::All, ids] {
                out += &seen(&handle.get_blocks(console, &query).await);
            }
            out += &seen(&handle.get_blocks_versioned(console, &BlockQuery::All).await);
            out += &seen(&handle.get_context_version(console).await);
            out += &seen(&handle.list_contexts().await);
            for view in [kaijutsu_types::AskView::Queue, kaijutsu_types::AskView::History] {
                out += &seen(&handle.list_asks(&AskFilter { view, ..Default::default() }).await);
            }
            for ask in [&w.pending_ask, &w.rejected_ask] {
                out += &seen(&handle.get_ask(ask).await);
            }
            let (cb, mut pushes) = kaijutsu_client::ledger_events_channel(64);
            match handle.subscribe_ledger_events(cb, 0).await {
                Ok(()) => {
                    while let Ok(Ok(push)) = tokio::time::timeout(QUIET, pushes.recv()).await {
                        out += &seen(&push);
                    }
                }
                Err(e) => {
                    assert!(e.to_string().contains("kaijutsu-control"), "{who}: subscribe_ledger_events: {e:?}");
                    out += &seen(&e);
                }
            }
            let console_hex = console.to_hex();
            let (pending, rejected) = (w.pending.to_key(), w.rejected.to_key());
            for argv in [
                vec!["block", "list", "-c", &console_hex],
                vec!["block", "read", &pending],
                vec!["block", "read", &rejected],
                vec!["block", "inspect", &pending],
                vec!["block", "count", "-c", &console_hex],
                vec!["context", "log", &console_hex],
                vec!["context", "info", &console_hex],
                vec!["context", "list"],
                vec!["context", "prompt", &console_hex],
                vec!["drift", "pull", &console_hex],
                vec!["fork", "-n", &format!("held-copy-{who}")],
                vec!["ledger", "show", &w.pending_ask],
                vec!["ledger", "show", &w.rejected_ask],
                vec!["ledger", "list", "--status", "denied"],
                vec!["ledger", "list"],
                vec!["search", "HP-"],
            ] {
                // Run from the console (the reader's own place) and from another context.
                for from in [console, w.reader] {
                    let (_, said) = kj(handle, from, &argv).await;
                    out += &said;
                }
            }
            out
        }

        /// No body in any new context a fork or copy could have made, anywhere.
        fn contexts_with_bodies(rig: &Rig, sender: ContextId) -> Vec<ContextId> {
            let ids: Vec<ContextId> = rig.kernel.kernel_db.lock().list_all_contexts().unwrap().iter().map(|row| row.context_id).collect();
            ids.into_iter().filter(|ctx| *ctx != rig.console && *ctx != sender)
                .filter(|ctx| rig.w_snapshots(*ctx).iter().any(|b| !leaks(&b.content).is_empty())).collect()
        }

        /// Pending and rejected: a stranger's `user` key, the owner's `unknown`
        /// and `mcp` keys and an own-seat agent connection get no body from any
        /// read, listing, ledger view, kj verb or copy.
        #[test]
        fn nobody_but_the_owners_user_key_reads_a_pending_or_rejected_body() {
            run_local(|| async {
                let w = world().await;
                let mut requested = w.rig.kernel.kernel.turn_flows().subscribe("turn.requested");
                let turns = w.rig.w_all_turns();
                for who in STRANGERS {
                    let handle = w.rig.session(who).await;
                    let said = read_everywhere(&w, who, &handle).await;
                    assert!(leaks(&said).is_empty(), "{who} read a held body: {:?}", leaks(&said));
                    // The block is still there, as a placeholder, in its place.
                    let blocks = handle.get_blocks(w.rig.console, &BlockQuery::ByIds(vec![w.pending, w.rejected])).await.unwrap();
                    assert_eq!(blocks.len(), 2, "{who}: the blocks keep their ids and places");
                    assert!(blocks.iter().all(|b| b.content == HELD_PLACEHOLDER), "{who}: {blocks:?}");
                }
                assert!(contexts_with_bodies(&w.rig, w.sender).is_empty(), "a held body was copied into another context: {:?}", contexts_with_bodies(&w.rig, w.sender));

                // The owner's user key reads both, on the wire paths that carry a body.
                let blocks = w.owner.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                for token in [PENDING, REJECTED] {
                    assert!(blocks.iter().any(|b| b.content == token), "the owner's user key reads {token}");
                }
                let asks = w.owner.list_asks(&AskFilter::default()).await.unwrap().asks;
                assert!(asks.iter().any(|a| a.description.contains(PENDING)), "the owner's ask list: {asks:?}");
                let detail = w.owner.get_ask(&w.rejected_ask).await.unwrap().expect("the rejected ask");
                assert!(detail.summary.description.contains(REJECTED), "the owner's ask show: {detail:?}");
                // kj holds no user key, so even the owner's kj sees no held body.
                let (_, said) = kj(&w.owner, w.rig.console, &["block", "read", &w.pending.to_key()]).await;
                assert!(!said.contains(PENDING), "{said}");

                // Nothing here woke anything.
                kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&w.rig.kernel.kernel).await;
                assert!(requested.try_recv().is_none(), "a turn was requested");
                assert_eq!(w.rig.w_all_turns(), turns, "a turn began");
                assert!(w.rig.kernel.kernel.turns_in_flight().is_empty());
                assert_eq!(w.rig.w_held(w.rig.console).len(), 1, "the pending drift is still held, once");
                let _ = &w.agent;
            });
        }

        /// The owner answers the pending drift's ask and the answer is in the
        /// ledger, but nothing settles the block: the approval worker is
        /// stopped first, as it is when the kernel stops between the answer
        /// and the settling. The block stays `Pending` and held.
        async fn answered_but_unsettled(w: &World, verdict: AskVerdict) {
            // Joins the worker: no delivery pass runs after this.
            w.rig.kernel.kernel.shutdown_runtime_worker().await.unwrap();
            w.owner.decide_ask(&w.pending_ask, verdict, None).await.expect("decide").expect("the owner answers");
            let status = w.rig.kernel.kernel_db.lock().get_approval(&w.pending_ask).unwrap().expect("the ask").status;
            assert_eq!(status.to_string(), if verdict == AskVerdict::Allow { "allowed" } else { "denied" }, "the ledger holds the answer");
            let held = w.rig.w_held(w.rig.console);
            assert!(held.len() == 1 && held[0].id == w.pending, "nothing settled the answered drift: {held:?}");
        }

        /// What a non-owner reads of the console, over every wire read, plus a feed
        /// opened now and a block it asks for by id.
        async fn stranger_reads(w: &World, who: &'static str, handle: &KernelHandle) -> String {
            let mut said = read_everywhere(w, who, handle).await;
            let (observer, mut feed) = context_feed_channel(256);
            handle.subscribe_context(w.rig.console, observer).await.unwrap();
            said += &drain_feed(&mut feed).await;
            let (cb, mut rx) = block_events_channel(256, MidiExchangeSlot::new());
            handle.subscribe_blocks_filtered(cb, &Default::default(), &format!("all-{who}")).await.unwrap();
            said += &format!("{:?}", drain_firehose(&mut rx).await);
            said
        }

        /// The ledger says the ask was allowed, and the drift is not yet settled
        /// (the worker never ran, or the kernel stopped between the two). The
        /// body stays private to every non-owner on every wire read until the
        /// block is actually released. Falsified by `is_held_private` trusting
        /// an allowed ask without looking at the block's `Pending` status.
        #[test]
        fn an_allowed_ask_does_not_expose_a_drift_the_kernel_has_not_released() {
            run_local(|| async {
                let w = world().await;
                answered_but_unsettled(&w, AskVerdict::Allow).await;
                for who in STRANGERS {
                    let handle = w.rig.session(who).await;
                    let said = stranger_reads(&w, who, &handle).await;
                    assert!(leaks(&said).is_empty(), "{who} read a drift that was allowed but not settled: {:?}", leaks(&said));
                    let blocks = handle.get_blocks(w.rig.console, &BlockQuery::ByIds(vec![w.pending, w.rejected])).await.unwrap();
                    assert!(blocks.iter().all(|b| b.content == HELD_PLACEHOLDER), "{who}: {blocks:?}");
                }
                assert!(contexts_with_bodies(&w.rig, w.sender).is_empty(), "an unsettled body was copied elsewhere");
                // The person's own key still reads it, as before the answer.
                let blocks = w.owner.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                assert!(blocks.iter().any(|b| b.content == PENDING), "the owner reads their own drift");
            });
        }

        /// Reads of the reopened console, as `bob` (a stranger's `user` key).
        async fn bob_sees(rig: &Rig) -> Vec<BlockSnapshot> {
            rig.session("bob").await.get_blocks(rig.console, &BlockQuery::All).await.unwrap()
        }

        /// The answered-but-unsettled drift across a full restart: a new server
        /// and kernel boot over the same state directory (`Rig::reopen`), the
        /// worker finds the answer in the ledger, and the drift is released
        /// exactly once: one block, one status change, visible by ordinary
        /// rules, and nothing changes on later scans or a second reconciliation.
        #[test]
        fn a_restart_settles_an_allowed_unsettled_drift_exactly_once() {
            run_local(|| async {
                let mut w = world().await;
                answered_but_unsettled(&w, AskVerdict::Allow).await;
                assert!(!seen(&bob_sees(&w.rig).await).contains(PENDING), "private before the restart");
                let blocks_before = w.rig.w_snapshots(w.rig.console).len();

                w.rig.reopen().await;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                while !w.rig.w_held(w.rig.console).is_empty() {
                    assert!(tokio::time::Instant::now() < deadline, "the reopened kernel never settled the allowed drift");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let released: Vec<_> = w.rig.w_snapshots(w.rig.console).into_iter().filter(|b| b.id == w.pending).collect();
                assert!(released.len() == 1 && !released[0].excluded && released[0].status == kaijutsu_types::Status::Done, "{released:?}");
                for who in ["bob", "unknown", "mcp", "agent"] {
                    let blocks = w.rig.session(who).await.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                    assert_eq!(blocks.iter().filter(|b| b.content == PENDING).count(), 1, "{who}: ordinary, once");
                    assert!(!seen(&blocks).contains(REJECTED), "{who}: the rejected body stays private");
                }

                // Settled once: later scans, a second reconciliation and a second
                // answer neither add a block nor publish another change.
                let version = w.rig.kernel.kernel.blocks().version(w.rig.console).unwrap();
                let reconciled = kaijutsu_kernel::kj::drift::reconcile_root_held_drifts(&w.rig.kernel.kernel).unwrap();
                assert_eq!(reconciled, 0, "nothing held is left to dismiss");
                assert!(w.rig.kernel.kernel.blocks().settle_held_drift(w.rig.console, &w.pending, true).is_err(), "a settled drift was settled again");
                kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&w.rig.kernel.kernel).await;
                assert_eq!(w.rig.kernel.kernel.blocks().version(w.rig.console).unwrap(), version, "a second settlement published a change");
                assert_eq!(w.rig.w_snapshots(w.rig.console).len(), blocks_before, "a block was duplicated");
                assert!(w.rig.kernel.kernel_db.lock().undelivered_answers().unwrap().iter().all(|a| a.request_id != w.pending_ask),
                    "the answer is spent");
                let again = w.rig.session("user").await.decide_ask(&w.pending_ask, AskVerdict::Allow, None).await;
                assert!(!matches!(again, Ok(Ok(_))), "a second release was accepted: {again:?}");
            });
        }

        /// A denied answer given while no worker ran stays private before and
        /// after a full restart, and nothing releases it.
        #[test]
        fn a_restart_keeps_a_denied_unsettled_drift_private_and_releases_nothing() {
            run_local(|| async {
                let mut w = world().await;
                answered_but_unsettled(&w, AskVerdict::Deny).await;
                for who in STRANGERS {
                    let handle = w.rig.session(who).await;
                    let said = stranger_reads(&w, who, &handle).await;
                    assert!(leaks(&said).is_empty(), "{who} read a denied, unsettled body: {:?}", leaks(&said));
                }
                let blocks_before = w.rig.w_snapshots(w.rig.console).len();

                w.rig.reopen().await;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                while !w.rig.w_held(w.rig.console).is_empty() {
                    assert!(tokio::time::Instant::now() < deadline, "the reopened kernel never settled the denied drift");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let dismissed = w.rig.w_snapshots(w.rig.console).into_iter().find(|b| b.id == w.pending).expect("kept in the log");
                assert!(dismissed.excluded && dismissed.status == kaijutsu_types::Status::Done, "dismissed, not released: {dismissed:?}");
                assert_eq!(w.rig.w_snapshots(w.rig.console).len(), blocks_before);
                for who in STRANGERS {
                    let handle = w.rig.session(who).await;
                    let said = stranger_reads(&w, who, &handle).await;
                    assert!(leaks(&said).is_empty(), "{who} read a denied body after the restart: {:?}", leaks(&said));
                    let blocks = handle.get_blocks(w.rig.console, &BlockQuery::ByIds(vec![w.pending, w.rejected])).await.unwrap();
                    assert!(blocks.iter().all(|b| b.content == HELD_PLACEHOLDER), "{who}: {blocks:?}");
                }
                assert!(w.rig.kernel.kernel.turns_in_flight().is_empty());
            });
        }

        /// A feed and a firehose open before a drift is held never deliver its
        /// body to a non-owner; the owner's `user` key gets it. A key demoted
        /// mid-feed stops getting held bodies at the next delivery.
        #[test]
        fn feeds_and_firehoses_withhold_a_body_per_event() {
            run_local(|| async {
                let w = world().await;
                let filter = kaijutsu_types::BlockEventFilter::default();
                let mut taps = Vec::new();
                for who in ["user", "bob", "unknown", "mcp", "agent"] {
                    let handle = w.rig.session(who).await;
                    let (observer, feed) = context_feed_channel(256);
                    handle.subscribe_context(w.rig.console, observer).await.unwrap();
                    let (filtered_cb, filtered_rx) = block_events_channel(256, MidiExchangeSlot::new());
                    handle.subscribe_blocks_filtered(filtered_cb, &filter, &format!("held-tap-{who}")).await.unwrap();
                    taps.push((who, feed, filtered_rx));
                }
                let mut requested = w.rig.kernel.kernel.turn_flows().subscribe("turn.requested");
                let console_hex = w.rig.console.to_hex();
                let (code, said) = kj(&w.agent, w.sender, &["drift", "push", &console_hex, LIVE]).await;
                assert_eq!(code, 0, "{said}");
                for (who, mut feed, mut filtered_rx) in taps {
                    let feed = drain_feed(&mut feed).await;
                    // The sender's own command block holds what it typed; the console's events are the question.
                    let console = w.rig.console;
                    let filtered: Vec<_> = drain_firehose(&mut filtered_rx).await.into_iter().filter(|(c, _)| *c == console).collect();
                    let firehose = format!("{filtered:?}");
                    if who == "user" {
                        assert!(feed.contains(LIVE), "the owner's feed carries the body: {feed}");
                        assert!(firehose.contains(LIVE), "the owner's firehoses carry the body: {firehose}");
                    } else {
                        assert!(!feed.contains(LIVE), "{who}: the feed delivered a held body: {feed}");
                        assert!(!firehose.contains(LIVE), "{who}: a firehose delivered a held body: {firehose}");
                        assert!(feed.contains(HELD_PLACEHOLDER), "{who}: the feed still tells a drift arrived: {feed}");
                    }
                }

                // Demote the owner's key with a feed open: the next held body is withheld.
                let (observer, mut feed) = context_feed_channel(256);
                w.owner.subscribe_context(w.rig.console, observer).await.unwrap();
                w.rig.set_role("user", KeyRole::Unknown);
                let (code, said) = kj(&w.agent, w.sender, &["drift", "push", &console_hex, LATER]).await;
                assert_eq!(code, 0, "{said}");
                let seen = drain_feed(&mut feed).await;
                assert!(!seen.contains(LATER), "a demoted key got a held body mid-feed: {seen}");
                assert!(seen.contains(HELD_PLACEHOLDER), "{seen}");
                w.rig.set_role("user", KeyRole::User);
                kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&w.rig.kernel.kernel).await;
                assert!(requested.try_recv().is_none(), "a held drift requested a turn");
            });
        }

        /// A suffix or an output event for a held or rejected drift reaches a
        /// non-owner's feed and firehoses with no body text. The store refuses
        /// to append to such a block, so the events are put on the bus by
        /// hand: the delivery path must hold without relying on that refusal.
        #[test]
        fn suffix_and_output_events_on_a_held_block_carry_no_body() {
            run_local(|| async {
                use kaijutsu_kernel::flows::BlockFlow;
                const SUFFIX: &str = "HP-SUFFIX-BODY-8";
                let w = world().await;
                let filter = kaijutsu_types::BlockEventFilter::default();
                let mut taps = Vec::new();
                for who in ["user", "bob", "unknown", "mcp", "agent"] {
                    let handle = w.rig.session(who).await;
                    let (observer, feed) = context_feed_channel(256);
                    handle.subscribe_context(w.rig.console, observer).await.unwrap();
                    let (filtered_cb, filtered_rx) = block_events_channel(256, MidiExchangeSlot::new());
                    handle.subscribe_blocks_filtered(filtered_cb, &filter, &format!("suffix-tap-{who}")).await.unwrap();
                    taps.push((who, feed, filtered_rx));
                }
                let bus = w.rig.kernel.kernel.block_flows();
                // A feed expects the context's versions in order.
                let mut version = w.rig.kernel.kernel.blocks().version(w.rig.console).unwrap();
                for block_id in [w.pending, w.rejected] {
                    version += 1;
                    bus.publish(BlockFlow::TextAppended {
                        context_id: w.rig.console, block_id, suffix: SUFFIX.into(), version, source: Default::default(),
                    });
                    version += 1;
                    bus.publish(BlockFlow::OutputChanged {
                        context_id: w.rig.console, block_id, output: Some(kaijutsu_types::OutputData::text(SUFFIX)),
                        version, source: Default::default(),
                    });
                }
                for (who, mut feed, mut filtered_rx) in taps {
                    let feed = drain_feed(&mut feed).await;
                    let mut firehose = String::new();
                    for rx in [&mut filtered_rx] {
                        while let Ok(Ok(event)) = tokio::time::timeout(QUIET, rx.recv()).await {
                            firehose += &format!("{event:?}");
                        }
                    }
                    if who == "user" {
                        assert!(feed.contains(SUFFIX), "the owner's feed carries the suffix: {feed}");
                    } else {
                        assert!(!feed.contains(SUFFIX), "{who}: the feed delivered a held suffix: {feed}");
                        assert!(!firehose.contains(SUFFIX), "{who}: a firehose delivered held output: {firehose}");
                    }
                }
            });
        }

        /// A released drift that its owner later excludes with `kj stage exclude`
        /// stays ordinary: readers see it as before and it can be included
        /// again. A dismissed drift stays private and cannot be included.
        #[test]
        fn a_curated_release_is_ordinary_and_a_dismissal_is_not() {
            run_local(|| async {
                let w = world().await;
                w.owner.decide_ask(&w.pending_ask, AskVerdict::Allow, None).await.expect("decide").expect("the owner releases");
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while !w.rig.w_held(w.rig.console).is_empty() {
                    assert!(tokio::time::Instant::now() < deadline, "the release never settled");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let released = w.pending.to_key();
                let (code, said) = kj(&w.owner, w.rig.console, &["stage", "exclude", &released]).await;
                assert_eq!(code, 0, "{said}");
                let bob = w.rig.session("bob").await;
                let blocks = bob.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                let curated = blocks.iter().find(|b| b.id == w.pending).expect("the block");
                assert!(curated.excluded && curated.content == PENDING, "a curated release reads as before: {curated:?}");
                assert!(!seen(&blocks).contains(REJECTED));
                let (code, said) = kj(&w.owner, w.rig.console, &["stage", "include", &released]).await;
                assert_eq!(code, 0, "a released drift is included again: {said}");
                let (code, said) = kj(&w.owner, w.rig.console, &["stage", "include", &w.rejected.to_key()]).await;
                assert!(code != 0, "a dismissed drift was included: {said}");
                assert!(!said.contains(REJECTED), "{said}");
                let blocks = bob.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                assert!(blocks.iter().find(|b| b.id == w.rejected).is_some_and(|b| b.excluded && b.content == HELD_PLACEHOLDER), "{blocks:?}");
            });
        }

        /// An authorized release happens once: the body then has ordinary
        /// visibility, a second release changes nothing and adds no block, the
        /// rejected drift stays private, and no turn starts.
        #[test]
        fn a_release_happens_once_and_then_the_body_is_ordinary() {
            run_local(|| async {
                let w = world().await;
                let mut requested = w.rig.kernel.kernel.turn_flows().subscribe("turn.requested");
                let turns = w.rig.w_all_turns();
                let bob = w.rig.session("bob").await;
                let before = bob.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                assert!(!seen(&before).contains(PENDING));

                w.owner.decide_ask(&w.pending_ask, AskVerdict::Allow, None).await.expect("decide").expect("the owner releases");
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while !w.rig.w_held(w.rig.console).is_empty() {
                    assert!(tokio::time::Instant::now() < deadline, "the release never settled");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                for who in ["bob", "unknown", "mcp", "agent"] {
                    let handle = w.rig.session(who).await;
                    let blocks = handle.get_blocks(w.rig.console, &BlockQuery::All).await.unwrap();
                    assert_eq!(blocks.iter().filter(|b| b.content == PENDING).count(), 1, "{who}: the released body is ordinary, once");
                    assert!(!seen(&blocks).contains(REJECTED), "{who}: the rejected body stays private");
                    if who == "bob" {
                        let asks = handle.get_ask(&w.pending_ask).await.unwrap().expect("the ask");
                        assert!(asks.summary.description.contains(PENDING), "{who}: the released drift's ask is ordinary: {asks:?}");
                        let ask = handle.get_ask(&w.rejected_ask).await.unwrap().expect("the ask");
                        assert!(!ask.summary.description.contains(REJECTED), "{who}: {ask:?}");
                    } else {
                        let err = handle.get_ask(&w.pending_ask).await.unwrap_err();
                        assert!(err.to_string().contains("kaijutsu-control"), "{who}: pending ask: {err:?}");
                        let err = handle.get_ask(&w.rejected_ask).await.unwrap_err();
                        assert!(err.to_string().contains("kaijutsu-control"), "{who}: rejected ask: {err:?}");
                    }
                }

                // A second answer changes nothing.
                let again = w.owner.decide_ask(&w.pending_ask, AskVerdict::Allow, None).await;
                assert!(!matches!(again, Ok(Ok(_))), "a second release was accepted: {again:?}");
                let denied = w.owner.decide_ask(&w.pending_ask, AskVerdict::Deny, None).await;
                assert!(!matches!(denied, Ok(Ok(_))), "an answered ask was turned: {denied:?}");
                kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&w.rig.kernel.kernel).await;
                let blocks = w.rig.w_snapshots(w.rig.console);
                assert_eq!(blocks.iter().filter(|b| b.content == PENDING && !b.excluded).count(), 1, "{blocks:?}");
                assert_eq!(blocks.iter().filter(|b| b.content == PENDING).count(), 1, "no duplicate block");
                assert!(requested.try_recv().is_none(), "the release requested a turn");
                assert_eq!(w.rig.w_all_turns(), turns);
                assert!(w.rig.kernel.kernel.turns_in_flight().is_empty());
            });
        }
    }
}
