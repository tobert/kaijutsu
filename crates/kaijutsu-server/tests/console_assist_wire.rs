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
    amy: PrincipalId,
    console: ContextId,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
    fingerprints: HashMap<&'static str, String>,
    _clients: std::cell::RefCell<Vec<RpcClient>>,
}

impl Rig {
    /// A server whose root character `amy` owns a console and holds three
    /// keys (`user`, `unknown`, `mcp`), plus `bob`, a character with a
    /// `user` key and no console. `script` is what the assist model says.
    async fn new(script: Vec<Vec<StreamEvent>>) -> Rig {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // A collaborator is made only from the shipped, reviewed create scripts. The
        // ephemeral rc tree strips the exec grant from `kohai/create/S10-binding.kai`,
        // so without this the pin check refuses it. Nothing here runs a subprocess.
        let config = SshServerConfig::ephemeral_with_root(addr.port(), "amy").with_host_exec();
        let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
        let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
        let amy = kaijutsu_kernel::KernelDb::open(&db_path)
            .unwrap().get_character_by_name("amy").unwrap().expect("amy is root").principal_id;
        let bob = PrincipalId::new();

        let mut keys: HashMap<&'static str, Arc<PrivateKey>> = HashMap::new();
        let mut fingerprints = HashMap::new();
        let auth = AuthDb::open(&auth_path).unwrap();
        for (name, principal, role) in [
            ("user", amy, KeyRole::User),
            ("unknown", amy, KeyRole::Unknown),
            ("mcp", amy, KeyRole::SpecializedMcp),
            ("bob", bob, KeyRole::User),
        ] {
            let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
            let fingerprint = auth.add_key(principal, key.public_key(), Some(name)).unwrap();
            auth.set_key_role(&fingerprint, role).unwrap();
            fingerprints.insert(name, fingerprint);
            keys.insert(name, key);
        }
        drop(auth);

        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let kernel = rx.await.unwrap();

        let console = {
            let db = kernel.kernel_db.lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: bob, name: "bob".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.insert_character(&CharacterRow {
                rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(), name: TEMPLATE.into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            match db.root_console(amy).unwrap() {
                Some(console) => console,
                None => {
                    // The same shape `seed_test_root_console` gives its fixture person.
                    let workspace = db.get_or_create_default_workspace(amy).unwrap();
                    let console = ContextId::new();
                    db.insert_context_with_document(
                        &ContextRow {
                            context_id: console, label: Some("amy-console".into()), system_prompt: None,
                            context_state: ContextState::Live, created_at: now_millis() as i64,
                            created_by: amy, forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
                            demoted_at: None, paused_at: None, origin_host: None, performer: None,
                            senpai_ctx: None, persona: None, board_id: None,
                        },
                        workspace,
                    ).unwrap();
                    db.write_context_character(console, amy, None, None).unwrap();
                    db.set_character_root_ctx(amy, Some(console)).unwrap();
                    console
                }
            }
        };
        let mock = MockClient::new("").with_scripted_stream(script);
        kernel.kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
        Rig { addr, kernel, auth_path, amy, console, keys, fingerprints, _clients: Default::default() }
    }

    /// Make amy's assist child with the scripted model, as the bootstrap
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
            replay_phase: None,
        };
        // Test setup stands in for the RPC layer's role check.
        let origin = HumanOrigin::from_verified_user_key(self.amy);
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

/// An Unknown key and a SpecializedMcp key on amy's own principal reach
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
            let state = handle.console_assist_status(rig.console).await.unwrap();
            assert_eq!(state, AssistState::Unavailable(Refusal::NotUserKey), "{who}: status");
            assert_eq!(refused(handle.console_assist_submit(rig.console, "make a helper").await), Refusal::NotUserKey, "{who}: submit");
            assert_eq!(refused(handle.console_assist_decide(&ask, true).await), Refusal::NotUserKey, "{who}: decide");
            assert_eq!(refused(handle.console_assist_stop(rig.console).await), Refusal::NotUserKey, "{who}: stop");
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
        assert_eq!(bob.console_assist_status(rig.console).await.unwrap(), AssistState::Unavailable(Refusal::NotOwner));
        assert_eq!(refused(bob.console_assist_submit(rig.console, "hi").await), Refusal::NotOwner);
        assert_eq!(refused(bob.console_assist_decide(&ask, true).await), Refusal::NotOwner);
        assert_eq!(refused(bob.console_assist_stop(rig.console).await), Refusal::NotOwner);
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
/// open session is refused, whether the key stays on amy or moves.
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

            let target = if to_other_principal { PrincipalId::new() } else { rig.amy };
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

/// What an older client sees: an assist proposal is not in the ledger it
/// lists, its existing calls work, and the handshake is the same wire version.
#[test]
fn an_older_client_sees_no_assist_ask_and_the_wire_version_is_unchanged() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply("never")]).await;
        let assist = rig.configure_assist();
        let ask = rig.proposal(assist, "scribe").await;
        let owner = rig.session("user").await;

        let listing = owner.list_asks(&AskFilter::default()).await.unwrap();
        assert!(listing.asks.iter().all(|summary| summary.request_id != ask), "listAsks shows an assist proposal: {:?}", listing.asks);
        assert!(owner.get_ask(&ask).await.unwrap().is_none(), "getAsk shows an assist proposal");
        let info = owner.get_info().await.unwrap();
        assert!(!info.name.is_empty());
        // The handshake is checked by `bind_kernel` inside `handle`; the
        // number is pinned here so an additive change that bumps it is noticed.
        assert_eq!(kaijutsu_types::WIRE_VERSION, 5, "console assist is additive; a bump needs its own change");
    });
}

/// A character running the shipped `collaborator` rc directory, with the
/// scripted model, so a person's submit to it runs a turn.
const COLLABORATOR_TEMPLATE: &str = "collab-template";

impl Rig {
    fn install_collaborator_template(&self) {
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
            replay_phase: None,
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
