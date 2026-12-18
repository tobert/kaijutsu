//! The console (lane B) driven by its keys against a real kernel (lane A) and
//! the collaborator template (lane C), offline: a loopback kernel, a scripted
//! model, and no provider. The keys go through `ConsoleSession`; the kernel
//! answers over the product SSH/RPC path through `LiveConsoleAdapter`.
//!
//! This binary owns its process (an ephemeral kernel, an in-process SSH
//! server, an actor thread), as every `tests/*.rs` file of this crate does, so
//! it needs no `[[test]]` entry. The kernel half of the rig is copied from
//! `kaijutsu-server/tests/console_assist_wire.rs`, which is not importable.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use kaijutsu_client::{HostKeyPolicy, KeySource, SshConfig};
use kaijutsu_kernel::kernel_db::{BackendRow, CharacterModelRow, CharacterRow, ContextRow};
use kaijutsu_kernel::llm::{MockClient, Provider, stream::StreamEvent};
use kaijutsu_kernel::runtime::console_assist::{HumanOrigin, ensure_child};
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_tui::bridge::KernelBridge;
use kaijutsu_tui::console::live::{LiveConsoleAdapter, LiveConsoleConfig, pump};
use kaijutsu_tui::console::*;
use kaijutsu_tui::present::Palette;
use kaijutsu_types::{BackendId, ContextId, ContextState, PrincipalId, Role, now_millis};
use ratatui::{Terminal, backend::TestBackend};
use russh::keys::{Algorithm, PrivateKey};
use tokio::task::LocalSet;

const LABEL: &str = "scribe";
const TEMPLATE: &str = "collaborator";
const WIDTH: u16 = 110;
const HEIGHT: u16 = 36;

fn done(reason: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None }
}

/// A reply that proposes a collaborator and so ends the assist's turn.
fn propose_reply() -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUse {
            id: "p1".into(),
            name: "propose".into(),
            input: serde_json::json!({ "op": { "type": "create_collaborator", "label": LABEL, "template": TEMPLATE } }),
            signature: None,
        },
        done("tool_use"),
    ]
}

/// The collaborator's first turn: it calls its one tool, `done`.
fn collaborator_reply() -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUse {
            id: "d1".into(),
            name: "done".into(),
            input: serde_json::json!({ "status": "done", "feedback": "scribe finished" }),
            signature: None,
        },
        done("tool_use"),
    ]
}

fn closing_reply() -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta("finished".into()), done("end_turn")]
}

struct Rig {
    addr: SocketAddr,
    kernel: SharedKernel,
    db_path: std::path::PathBuf,
    amy: PrincipalId,
    console: ContextId,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
}

impl Rig {
    /// A server whose root character `amy` owns a console and holds a `user`
    /// key and an `unknown` key, and a `collaborator` sheet running the
    /// shipped `collaborator` rc directory with a model on the mock backend.
    async fn new(script: Vec<Vec<StreamEvent>>) -> Rig {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // No host exec: the collaborator's create bucket runs no subprocess.
        let config = SshServerConfig::ephemeral_with_root(addr.port(), "amy");
        let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
        let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
        let amy = kaijutsu_kernel::KernelDb::open(&db_path)
            .unwrap().get_character_by_name("amy").unwrap().expect("amy is root").principal_id;

        let mut keys: HashMap<&'static str, Arc<PrivateKey>> = HashMap::new();
        let auth = AuthDb::open(&auth_path).unwrap();
        for (name, role) in [("user", KeyRole::User), ("unknown", KeyRole::Unknown)] {
            let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
            let fingerprint = auth.add_key(amy, key.public_key(), Some(name)).unwrap();
            auth.set_key_role(&fingerprint, role).unwrap();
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
            match db.root_console(amy).unwrap() {
                Some(console) => console,
                None => {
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
        Rig { addr, kernel, db_path, amy, console, keys }
    }

    /// The assist child, and the collaborator sheet with its model row, both on
    /// the mock backend.
    fn configure(&self) -> ContextId {
        let db = self.kernel.kernel_db.lock();
        let backend = db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(), name: "mock".into(), kind: "mock".into(), base_url: None,
            api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
            idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
        }).unwrap();
        let model = |principal_id| CharacterModelRow {
            principal_id, backend_id: backend.backend_id, model: "mock-model".into(),
            max_tokens: Some(4096), temperature: None, top_p: None, effort: None, thinking_budget: None,
            thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None,
            replay_phase: None,
        };
        let sheet = PrincipalId::new();
        db.insert_character(&CharacterRow {
            rc_dir: Some("collaborator".into()), console_ctx: None, mcp_hub_ctx: None, principal_id: sheet,
            name: TEMPLATE.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        db.set_character_model(&model(sheet)).unwrap();
        drop(db);
        let origin = HumanOrigin::from_verified_user_key(self.amy);
        ensure_child(&self.kernel.kernel, &origin, self.console, model(PrincipalId::new())).expect("make the assist child")
    }

    async fn bridge(&self, who: &'static str) -> KernelBridge {
        let config = SshConfig {
            host: self.addr.ip().to_string(), port: self.addr.port(), username: who.to_string(),
            key_source: KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: HostKeyPolicy::AcceptAny,
        };
        KernelBridge::connect(config, None, None, Duration::from_secs(10)).await.expect("connect the bridge")
    }

    async fn adapter(&self, who: &'static str) -> (ConsoleSession<LiveConsoleAdapter>, KernelBridge) {
        let bridge = self.bridge(who).await;
        let mut adapter = LiveConsoleAdapter::new(
            bridge.actor().clone(),
            tokio::runtime::Handle::current(),
            LiveConsoleConfig {
                console: self.console,
                console_label: "amy-console".into(),
                person_name: "amy".into(),
                kernel_pin: KernelPinStatus::UnpinnedLocal,
            },
        );
        let state = adapter.authenticate().await;
        (ConsoleSession::from_authenticated(adapter, state), bridge)
    }

    fn labeled(&self, label: &str) -> Vec<ContextId> {
        self.kernel.kernel_db.lock().list_all_contexts().unwrap().into_iter()
            .filter(|row| row.label.as_deref() == Some(label) && row.archived_at.is_none())
            .map(|row| row.context_id).collect()
    }

    fn turns(&self, context: ContextId) -> usize {
        self.kernel.kernel_db.lock().list_turns(context, 100).unwrap().len()
    }

    fn blocks(&self, context: ContextId) -> usize {
        self.kernel.kernel.blocks().block_snapshots(context).unwrap().len()
    }

    /// The rc runs the kernel recorded, read from the throwaway database.
    fn rc_verbs(&self) -> Vec<String> {
        let conn = rusqlite::Connection::open_with_flags(&self.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open the throwaway kernel.db read-only");
        approval_ledger::rc_runs::list_runs(&conn).unwrap().into_iter().map(|run| run.verb).collect()
    }

    fn any_turn_in_flight(&self) -> bool {
        !self.kernel.kernel.turns_in_flight().is_empty()
    }
}

/// What a supervisor of the collaborator would see move: the turns and blocks
/// of every context that is not the collaborator.
#[derive(Debug, PartialEq, Eq)]
struct Quiet {
    console: (usize, usize),
    assist: (usize, usize),
    senpai: (usize, usize),
    rc_runs: usize,
}

impl Rig {
    fn quiet(&self, assist: ContextId, collaborator: ContextId) -> Quiet {
        let senpai = self.kernel.kernel_db.lock().get_context(collaborator).unwrap().unwrap().senpai_ctx
            .expect("a collaborator answers to a senpai");
        let at = |context| (self.turns(context), self.blocks(context));
        Quiet { console: at(self.console), assist: at(assist), senpai: at(senpai), rc_runs: self.rc_verbs().len() }
    }
}

fn key(code: KeyCode) -> KeyEvent { KeyEvent::new(code, KeyModifiers::NONE) }

/// One person at one terminal: a fake monotonic clock, drawn frames, the
/// session's pump.
struct Seat {
    session: ConsoleSession<LiveConsoleAdapter>,
    terminal: Terminal<TestBackend>,
    now_ms: u64,
}

impl Seat {
    fn new(session: ConsoleSession<LiveConsoleAdapter>) -> Seat {
        Seat { session, terminal: Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap(), now_ms: 1_000 }
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(key(KeyCode::Char(c)));
        }
    }

    fn press(&mut self, key: KeyEvent) {
        self.session.handle_key_at(key, self.now_ms);
    }

    /// Draw one frame and tell the session, as the event loop's redraw does.
    fn draw(&mut self) -> String {
        self.now_ms += 60;
        self.terminal.draw(|frame| {
            let area = frame.area();
            render_session(&self.session, area, frame.buffer_mut(), &Palette::tokyo_midnight());
        }).unwrap();
        self.session.on_frame_drawn(self.now_ms, WIDTH, HEIGHT);
        self.terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect()
    }

    /// Pump and draw until `until` holds. The wait is the test's, never the
    /// session's: every call here returns at once.
    async fn until(&mut self, what: &str, until: impl Fn(&ConsoleSession<LiveConsoleAdapter>) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            pump(&mut self.session);
            self.draw();
            if until(&self.session) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never reached: {what}; phase {:?}, notice {:?}, transcript {:?}",
                self.session.phase, self.session.notice, self.session.transcript,
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Draw frames, with no key between them, until the proposal is armed.
    async fn arm(&mut self) {
        self.until("the proposal is armed", |s| s.proposal_is_armed()).await;
    }
}

fn run_local<F: std::future::Future<Output = ()>>(body: impl FnOnce() -> F + Send + 'static) {
    kaijutsu_kernel::run_test_on_kaish_thread(move || {
        let f = body();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _entered = rt.enter();
        let local = LocalSet::new();
        rt.block_on(local.run_until(f));
    });
}

/// A key that is not a `User` key gets guidance from the kernel's own refusal,
/// and nothing the person types is submitted or run.
#[test]
fn a_non_user_key_is_guided_and_submits_nothing() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply()]).await;
        let assist = rig.configure();
        let (session, _bridge) = rig.adapter("unknown").await;
        let mut seat = Seat::new(session);
        assert_eq!(
            seat.session.capability,
            AssistCapability::Unavailable(GuidanceReason::NotUserKey { key_role: "not User".into() }),
        );
        let before = (rig.turns(assist), rig.blocks(assist));
        seat.type_text("make a helper");
        seat.press(key(KeyCode::Enter));
        let text = seat.draw();
        assert!(text.contains("NOT USER KEY"), "the refusal's guidance is shown");
        assert_eq!(seat.session.phase, ConsolePhase::ConnectedUnassisted);
        tokio::time::sleep(Duration::from_millis(200)).await;
        pump(&mut seat.session);
        assert_eq!((rig.turns(assist), rig.blocks(assist)), before, "nothing reached the assist");
        assert!(rig.labeled(LABEL).is_empty());
    });
}

/// The keyboard rehearsal against a live kernel: ask, deny, ask again, allow
/// once, be offered the collaborator, enter it only on `g`, send its first
/// message, and watch it call `done` without waking anyone.
#[test]
fn a_person_denies_then_allows_and_enters_the_collaborator_it_made() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply(), propose_reply(), collaborator_reply(), closing_reply()]).await;
        let assist = rig.configure();
        let (session, _bridge) = rig.adapter("user").await;
        let mut seat = Seat::new(session);
        assert!(matches!(seat.session.capability, AssistCapability::Ready { .. }), "{:?}", seat.session.capability);
        assert_eq!(seat.session.phase, ConsolePhase::AssistedIdle);

        // (b) A request proposes a collaborator. Enter returns at once with the
        // turn only started: the kernel's answer arrives through the pump.
        seat.type_text("please make me a scribe");
        seat.press(key(KeyCode::Enter));
        assert_eq!(seat.session.phase, ConsolePhase::Responding);
        assert!(seat.session.pending_proposal.is_none(), "nothing came back synchronously");
        seat.until("a proposal", |s| s.phase == ConsolePhase::WaitingForOneDecision).await;
        let first = seat.session.pending_proposal.clone().expect("a proposal");
        assert_eq!(first.op, ProposalOp::CreateCollaborator { label: LABEL.into(), template: TEMPLATE.into() });

        // (c) Deny. Nothing is made.
        seat.arm().await;
        seat.press(key(KeyCode::Char('d')));
        seat.press(key(KeyCode::Char('d')));
        assert!(
            seat.session.notice.as_ref().is_some_and(|n| n.text.contains("already on its way")),
            "a second press is refused locally while the first is in flight: {:?}", seat.session.notice,
        );
        seat.until("the denial", |s| matches!(s.last_outcome, Some(ActionOutcome::Denied { .. }))).await;
        assert_eq!(seat.session.phase, ConsolePhase::AssistedIdle);
        assert!(rig.labeled(LABEL).is_empty(), "a deny makes nothing");
        assert!(seat.session.handoff.is_none());

        // (d) Ask again: a fresh proposal, then allow once.
        seat.type_text("try once more");
        seat.press(key(KeyCode::Enter));
        seat.until("a second proposal", |s| s.phase == ConsolePhase::WaitingForOneDecision).await;
        let second = seat.session.pending_proposal.clone().expect("a proposal");
        assert_ne!(second.ask_id, first.ask_id, "a fresh ask");
        assert!(second.epoch > first.epoch, "a submit opens a new epoch");
        seat.arm().await;
        let shown = seat.draw();
        assert!(shown.contains(LABEL) && shown.contains(TEMPLATE), "the kernel's effect is on screen");
        seat.press(key(KeyCode::Char('a')));
        seat.until("the allow settles", |s| matches!(s.last_outcome, Some(ActionOutcome::Result { .. }))).await;
        let Some(ActionOutcome::Result { outcome, .. }) = seat.session.last_outcome.clone() else { unreachable!() };
        assert_eq!(outcome, RunOutcome::Done);
        assert!(seat.draw().contains(RunOutcome::Done.badge()), "the TUI shows the result");
        let made = rig.labeled(LABEL);
        assert_eq!(made.len(), 1, "an allow makes exactly one context");
        let created = made[0];

        // (e) The offer comes after the kernel's read-back; nothing switches.
        seat.until("a handoff offer", |s| s.handoff.is_some()).await;
        for _ in 0..5 {
            pump(&mut seat.session);
            seat.draw();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(seat.session.surface, ActiveSurface::Console, "an offer does not switch");
        assert_eq!(seat.session.adapter.active_destination(), None);
        let invite = seat.session.handoff.clone().unwrap();
        assert_eq!(invite.context_id, created);
        assert_eq!((invite.context_label.as_str(), invite.character_name.as_str()), (LABEL, TEMPLATE));

        // A destination that no decision made is refused: the console itself,
        // the assist, and an id the kernel never listed.
        for forged in [rig.console, assist, ContextId::new()] {
            assert!(seat.session.adapter.enter_regular_context(forged).is_err(), "{forged} was admitted");
            let real = seat.session.handoff.clone();
            seat.session.apply_event(ConsoleEvent::HandoffOffered(HandoffInvite {
                context_id: forged, context_label: "forged".into(), character_name: TEMPLATE.into(), summary: String::new(),
            }));
            seat.press(key(KeyCode::Char('g')));
            assert_eq!(seat.session.surface, ActiveSurface::Console, "a forged offer entered {forged}");
            assert!(seat.session.notice.as_ref().is_some_and(|n| n.text.contains("Could not switch")), "{:?}", seat.session.notice);
            seat.session.handoff = real;
        }

        // `g` enters the collaborator the decision made.
        seat.press(key(KeyCode::Char('g')));
        let ActiveSurface::RegularContext(view) = seat.session.surface.clone() else {
            panic!("g did not enter: {:?} / {:?}", seat.session.surface, seat.session.notice)
        };
        assert_eq!((view.context_id, view.label.as_str(), view.performer.as_str(), view.is_console), (created, LABEL, TEMPLATE, false));
        assert_eq!(seat.session.adapter.active_destination(), Some(created));
        assert_eq!(rig.turns(created), 0, "entering ran no turn");

        // (f) The first message. A destination that changed since the offer is
        // refused and writes nothing; restored, the message is the collaborator's first turn.
        let quiet_before = rig.quiet(assist, created);
        let senpai = rig.kernel.kernel_db.lock().get_context(created).unwrap().unwrap().senpai_ctx;
        assert_eq!(senpai, Some(rig.console), "the collaborator answers to the console");
        rig.kernel.kernel.drift().write().rename(created, Some("renamed")).unwrap();
        seat.session.adapter.submit_first_turn("hello scribe").unwrap();
        seat.until("the refusal", |s| s.notice.as_ref().is_some_and(|n| n.text.contains("not sent"))).await;
        assert_eq!(rig.turns(created), 0, "a changed destination got a turn");
        assert!(
            !rig.kernel.kernel.blocks().block_snapshots(created).unwrap().iter().any(|b| b.role == Role::User),
            "a changed destination got a user block",
        );
        rig.kernel.kernel.drift().write().rename(created, Some(LABEL)).unwrap();

        seat.session.adapter.submit_first_turn("hello scribe, please finish").unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            pump(&mut seat.session);
            seat.draw();
            if rig.turns(created) == 1 && !rig.kernel.kernel.turn_in_flight(created) { break; }
            assert!(tokio::time::Instant::now() < deadline, "the collaborator never finished a turn; {:?}", seat.session.notice);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let blocks = rig.kernel.kernel.blocks().block_snapshots(created).unwrap();
        assert!(
            blocks.iter().any(|b| b.role == Role::User && b.content.contains("please finish")),
            "the first message is in the collaborator: {blocks:?}",
        );
        assert!(
            blocks.iter().any(|b| b.role == Role::Model && b.tool_name.as_deref() == Some("done")),
            "the scripted model ran in the collaborator and called done: {blocks:?}",
        );

        // (g) `done` woke nothing. Give a woken turn time to appear, then compare.
        for _ in 0..15 {
            pump(&mut seat.session);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!rig.any_turn_in_flight(), "a turn is running: {:?}", rig.kernel.kernel.turns_in_flight());
        assert_eq!(rig.quiet(assist, created), quiet_before, "done moved a supervisor");
        assert!(!rig.rc_verbs().iter().any(|verb| verb == "done"), "a done lifecycle ran: {:?}", rig.rc_verbs());
        assert_eq!(rig.labeled(LABEL), vec![created], "nothing made another collaborator");
    });
}
