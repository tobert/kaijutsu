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

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use kaijutsu_client::draft_outbox::{self, Landed};
use kaijutsu_client::{DraftEdit, FeedEvent, HostKeyPolicy, KeySource, SshConfig};
use kaijutsu_kernel::kernel_db::{BackendRow, CharacterModelRow, CharacterRow, ContextRow};
use kaijutsu_kernel::llm::{MockClient, Provider, stream::StreamEvent};
use kaijutsu_kernel::runtime::console_assist::{HumanOrigin, ensure_child};
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_tui::app::{App, ContextView};
use kaijutsu_tui::bridge::KernelBridge;
use kaijutsu_tui::compose::Compose;
use kaijutsu_tui::console::host::{HostExit, drive};
use kaijutsu_tui::console::live::{LiveConsoleAdapter, LiveConsoleConfig, pump};
use kaijutsu_tui::console::*;
use kaijutsu_tui::present::Palette;
use kaijutsu_types::{BackendId, ContextId, ContextState, PrincipalId, Role, now_millis};
use ratatui::{Terminal, backend::TestBackend};
use russh::keys::{Algorithm, PrivateKey};
use tokio::sync::mpsc;
use tokio::task::LocalSet;

const LABEL: &str = "scribe";
const TEMPLATE: &str = "collaborator";
const WIDTH: u16 = 110;
const HEIGHT: u16 = 36;

fn done(reason: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None }
}

/// The propose call's input is strict JSON the kernel parses (no extra
/// fields), so its marker is the call's own serialization: it appears in the
/// stored tool call and in no text the console is meant to draw. If it reaches
/// the console's screen, the console rendered a tool call. (The kernel
/// pretty-prints it, hence the space after the colon.)
const TOOL_INPUT_MARKER: &str = r#""type": "create_collaborator""#;

/// A reply that says something and then proposes a collaborator, which ends
/// the assist's turn. `said` is model text; the marker rides in the call.
fn propose_reply(said: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta(said.into()),
        StreamEvent::TextEnd,
        StreamEvent::ToolUse {
            id: "p1".into(),
            name: "propose".into(),
            input: serde_json::json!({
                "op": { "type": "create_collaborator", "label": LABEL, "template": TEMPLATE },
            }),
            signature: None,
        },
        done("tool_use"),
    ]
}

const FIRST_SAID: &str = "ASSISTSAIDONE I will set up a scribe for you.";
const SECOND_SAID: &str = "ASSISTSAIDTWO Here is the scribe again.";
const SCRIBE_SAID: &str = "SCRIBEREPLYVISIBLE all finished";

/// The collaborator's first turn: it calls its one tool, `done`.
fn collaborator_reply() -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta(SCRIBE_SAID.into()),
        StreamEvent::TextEnd,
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
    vec![StreamEvent::TextStart, StreamEvent::TextDelta(SCRIBE_SAID.into()), StreamEvent::TextEnd, done("end_turn")]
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

    /// How many submits the kernel has taken into `context`: its user blocks.
    fn user_blocks(&self, context: ContextId) -> usize {
        self.kernel.kernel.blocks().block_snapshots(context).unwrap().iter().filter(|b| b.role == Role::User).count()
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
        let rig = Rig::new(vec![propose_reply(FIRST_SAID)]).await;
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

/// One person at the ordinary seat the console hands off to: the same `App`,
/// compose line, draft outbox, mirror and renderer `run::run` builds, driven
/// without a terminal. `run::run` owns the real terminal and its event loop
/// and cannot run headless, so this reproduces its setup (`run::run`'s attach)
/// and its compose path (`run/act.rs` `compose_key`: vi keys, one `edit_input`
/// per op, `Enter` in normal mode submits the kernel's copy of the draft) over
/// the public pieces, and draws with `render::draw_screen`.
struct Ordinary {
    app: App,
    ctx: ContextId,
    feed: mpsc::Receiver<FeedEvent>,
    landed: mpsc::UnboundedReceiver<Landed>,
    terminal: Terminal<TestBackend>,
    /// What the kernel answered the last submit, as `compose_key` would see it.
    last_submit: Option<Result<(), String>>,
}

impl Ordinary {
    async fn attach(bridge: &KernelBridge, ctx: ContextId) -> Ordinary {
        let mut app = App::new("amy");
        app.set_contexts(bridge.list_contexts().await.unwrap());
        let (mirror, feed) = bridge.hydrate_context(ctx).await.unwrap();
        app.views.insert(ctx, ContextView::new(mirror));
        app.switch_to(ctx);
        let identity = bridge.identity().await.unwrap();
        app.identity = identity.display_name;
        app.principal = Some(identity.principal_id);
        app.compose = Compose::over(&bridge.read_input(ctx).await.unwrap_or_default());
        let (drafts, landed) = draft_outbox::spawn(bridge.actor().clone());
        app.drafts = drafts;
        Ordinary { app, ctx, feed, landed, terminal: Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap(), last_submit: None }
    }

    /// Fold in what the kernel has sent: feed deliveries into the mirror and
    /// the acks of our own draft edits into the compose line.
    fn pump(&mut self) {
        while let Ok(event) = self.feed.try_recv() {
            if let FeedEvent::Changed(delivery) = event {
                let view = self.app.views.get_mut(&self.ctx).unwrap();
                view.mirror.receive(delivery).expect("the mirror takes the delivery");
                view.auto_fold();
            }
        }
        while let Ok(landed) = self.landed.try_recv() {
            self.app.compose.landed(landed.generation, landed.result.ok());
        }
    }

    fn draw(&mut self) -> String {
        self.pump();
        kaijutsu_tui::render::draw_screen(&mut self.terminal, &mut self.app, now_millis(), true).unwrap();
        self.terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect()
    }

    async fn press(&mut self, key: KeyEvent) {
        let action = self.app.compose.press(key);
        for op in &action.ops {
            let generation = self.app.compose.sent();
            self.app
                .drafts
                .edit(self.ctx, generation, DraftEdit { offset: op.offset as u64, insert: op.insert.clone(), delete: op.delete as u64 })
                .expect("queue the draft edit");
        }
        if action.submit && !self.app.compose.text().trim().is_empty() {
            self.draw(); // the edge the submit carries is the last frame's tail
            let edge = self.app.views.get(&self.ctx).and_then(|view| view.edge());
            match self.app.drafts.submit(self.ctx, edge).await {
                Ok(block) => {
                    self.app.mark_submitted(block);
                    self.app.compose.reset();
                    self.app.mark_turn_running(self.ctx);
                    self.last_submit = Some(Ok(()));
                }
                Err(e) => self.last_submit = Some(Err(format!("{e:#}"))),
            }
        }
    }

    /// vi: `i`, the text, `Esc` back to normal mode, then `Enter` submits.
    async fn type_and_submit(&mut self, text: &str) {
        self.press(key(KeyCode::Char('i'))).await;
        for c in text.chars() {
            self.press(key(KeyCode::Char(c))).await;
        }
        self.press(key(KeyCode::Esc)).await;
        self.press(key(KeyCode::Enter)).await;
    }
}

/// Keys fed to the console host loop as a terminal would, then closed.
async fn host_keys(keys: &[KeyEvent]) -> mpsc::Receiver<Event> {
    let (tx, rx) = mpsc::channel(32);
    for k in keys {
        tx.send(Event::Key(*k)).await.unwrap();
    }
    rx
}

fn ctrl(c: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL) }

/// The keyboard rehearsal against a live kernel, both sides: in the console,
/// type and press Enter, read the assistant's model text (labelled unverified,
/// its propose call never drawn), deny, ask again, allow once, be offered the
/// collaborator; the host verifies it again and hands off on `g`; at the
/// ordinary seat type and press Enter for a real first turn on the scripted
/// model, and see both the message and the reply drawn.
#[test]
fn a_person_denies_then_allows_and_enters_the_collaborator_it_made() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply(FIRST_SAID), propose_reply(SECOND_SAID), collaborator_reply(), closing_reply()]).await;
        let assist = rig.configure();
        let (session, bridge) = rig.adapter("user").await;
        let mut seat = Seat::new(session);
        assert!(matches!(seat.session.capability, AssistCapability::Ready { .. }), "{:?}", seat.session.capability);
        assert_eq!(seat.session.phase, ConsolePhase::AssistedIdle);

        // (b) Typed text plus Enter submits. Enter returns at once with the
        // turn only started: the kernel's answer arrives through the pump.
        seat.type_text("please make me a scribe");
        seat.press(key(KeyCode::Enter));
        assert_eq!(seat.session.phase, ConsolePhase::Responding);
        assert!(seat.session.pending_proposal.is_none(), "nothing came back synchronously");
        seat.until("a proposal", |s| s.phase == ConsolePhase::WaitingForOneDecision).await;
        let first = seat.session.pending_proposal.clone().expect("a proposal");
        assert_eq!(first.op, ProposalOp::CreateCollaborator { label: LABEL.into(), template: TEMPLATE.into() });
        seat.until("the assistant's text", |s| s.transcript.iter().any(|e| matches!(e, TranscriptEntry::Assistant(t) if t.contains("ASSISTSAIDONE")))).await;
        let screen = seat.draw();
        assert!(screen.contains("unverified") && screen.contains("ASSISTSAIDONE"), "the model's text is drawn, labelled:\n{screen}");
        assert!(screen.contains("you: please make me a scribe"), "the person's own line is drawn");
        assert!(!screen.contains(TOOL_INPUT_MARKER), "the propose call's input is never drawn:\n{screen}");
        assert!(
            !seat.session.transcript.iter().any(|e| format!("{e:?}").contains(TOOL_INPUT_MARKER)),
            "nor does it reach the transcript",
        );
        assert_eq!(rig.user_blocks(assist), 1, "one submit reached the kernel");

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
        seat.until("the second answer's text", |s| s.transcript.iter().any(|e| matches!(e, TranscriptEntry::Assistant(t) if t.contains("ASSISTSAIDTWO")))).await;
        let after_second = seat.draw();
        assert!(after_second.contains("ASSISTSAIDTWO") && !after_second.contains(TOOL_INPUT_MARKER));
        let said_one = seat.session.transcript.iter().filter(|e| matches!(e, TranscriptEntry::Assistant(t) if t.contains("ASSISTSAIDONE"))).count();
        assert_eq!(said_one, 1, "the first turn's text was not shown again for the second");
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
        assert_eq!(rig.turns(created), 0, "nothing ran in the collaborator");

        // (f) The host verifies the destination again immediately before it
        // leaves. A relabel between the offer and `g` keeps the person in the
        // console with a notice, and nothing ran. Ctrl-D then ends the console.
        let palette = Palette::tokyo_midnight();
        rig.kernel.kernel.drift().write().rename(created, Some("renamed")).unwrap();
        let mut keys = host_keys(&[key(KeyCode::Char('g')), ctrl('d')]).await;
        let exit = drive(&mut seat.session, &mut seat.terminal, &mut keys, &palette).await.unwrap();
        assert!(matches!(exit, HostExit::Quit), "a changed destination is not entered: {exit:?}");
        assert_eq!(seat.session.surface, ActiveSurface::Console);
        assert!(
            seat.session.notice.as_ref().is_some_and(|n| n.text.contains("Not entering") && n.text.contains("still in the console")),
            "{:?}", seat.session.notice,
        );
        assert_eq!(rig.turns(created), 0, "a changed destination got no turn");
        rig.kernel.kernel.drift().write().rename(created, Some(LABEL)).unwrap();

        // Restored, the same `g` hands off: the console ends and the host
        // returns the verified context for the ordinary seat.
        seat.session.quit = false;
        seat.session.apply_event(ConsoleEvent::HandoffOffered(invite.clone()));
        let mut keys = host_keys(&[key(KeyCode::Char('g'))]).await;
        let exit = drive(&mut seat.session, &mut seat.terminal, &mut keys, &palette).await.unwrap();
        let HostExit::Handoff(info) = exit else { panic!("g did not hand off: {exit:?}; {:?}", seat.session.notice) };
        assert_eq!((info.id, info.label.as_str(), info.performer.as_deref()), (created, LABEL, Some(TEMPLATE)));
        assert_eq!(rig.turns(created), 0, "entering ran no turn");
        let senpai = rig.kernel.kernel_db.lock().get_context(created).unwrap().unwrap().senpai_ctx;
        assert_eq!(senpai, Some(rig.console), "the collaborator answers to the console");

        // (g) The ordinary seat on the collaborator: typed text plus Enter is a
        // real first turn on the scripted model, and the transcript shows both
        // sides. Nothing the console drew is here.
        let mut ordinary = Ordinary::attach(&bridge, created).await;
        let before = ordinary.draw();
        assert!(!before.contains("unverified") && !before.contains("ONE-SHOT"), "the console is not the ordinary seat:\n{before}");

        // FINDING, pinned: a collaborator is made with a done-only capability
        // binding (`rc/collaborator/create/S10-binding.kai`), and the kernel
        // gates the ordinary seat's `edit_input` and `submit_input` on that
        // binding. So the person's first message is refused at the seat the
        // console hands them to. If this stops being refused, the binding
        // changed: delete this block and the grant below. Typing to the
        // collaborator needs the facades granted; that is the kernel lane's
        // decision (a person's facades are not the model's tools).
        ordinary.type_and_submit("refused before the grant").await;
        let refused = ordinary.last_submit.take().expect("a submit was tried").expect_err("the done-only binding refuses the person's submit");
        assert!(refused.contains("allow-set"), "{refused}");
        assert_eq!(rig.turns(created), 0, "a refused submit ran no turn");
        for facade in ["facade:edit_input", "facade:submit_input"] {
            let granted = bridge.execute_kj(rig.console, vec!["binding".into(), "allow".into(), facade.into(), created.to_string()]).await;
            let granted = granted.expect("the grant reached the kernel");
            assert_eq!(granted.exit_code, 0, "the test operator could not grant {facade}: {} {}", granted.stdout, granted.stderr);
        }
        // The grant ran `kj` in the console, which is why the baseline is taken here.
        let quiet_before = rig.quiet(assist, created);
        let rc_before = rig.rc_verbs();
        let mut ordinary = Ordinary::attach(&bridge, created).await;
        ordinary.type_and_submit("hello scribe, please finish").await;
        assert!(matches!(ordinary.last_submit, Some(Ok(()))), "{:?}", ordinary.last_submit);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            ordinary.pump();
            if rig.turns(created) == 1 && !rig.kernel.kernel.turn_in_flight(created) && ordinary.draw().contains("SCRIBEREPLYVISIBLE") { break; }
            assert!(tokio::time::Instant::now() < deadline, "the collaborator never finished a turn:\n{}", ordinary.draw());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let screen = ordinary.draw();
        assert!(screen.contains("hello scribe, please finish"), "the person's message is drawn:\n{screen}");
        assert!(screen.contains("SCRIBEREPLYVISIBLE"), "the model's reply is drawn:\n{screen}");
        let blocks = rig.kernel.kernel.blocks().block_snapshots(created).unwrap();
        assert!(
            blocks.iter().any(|b| b.role == Role::User && b.content.contains("please finish")),
            "the first message is in the collaborator: {blocks:?}",
        );
        assert!(
            blocks.iter().any(|b| b.role == Role::Model && b.tool_name.as_deref() == Some("done")),
            "the scripted model ran in the collaborator and called done: {blocks:?}",
        );

        // (h) `done` woke nothing. Give a woken turn time to appear, then compare.
        for _ in 0..15 {
            ordinary.pump();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!rig.any_turn_in_flight(), "a turn is running: {:?}", rig.kernel.kernel.turns_in_flight());
        // The ordinary seat's submit is the collaborator's own `submit`
        // lifecycle (the old `prompt` path skipped it): one run, and no more.
        let rc_after = rig.rc_verbs();
        assert_eq!(rc_after.len(), rc_before.len() + 1, "rc runs before {rc_before:?} after {rc_after:?}");
        assert_eq!(rc_after.iter().filter(|verb| *verb == "submit").count(), 1, "{rc_after:?}");
        let expected = Quiet { rc_runs: quiet_before.rc_runs + 1, ..quiet_before };
        assert_eq!(rig.quiet(assist, created), expected, "done moved a supervisor");
        assert!(!rig.rc_verbs().iter().any(|verb| verb == "done"), "a done lifecycle ran: {:?}", rig.rc_verbs());
        assert_eq!(rig.labeled(LABEL), vec![created], "nothing made another collaborator");
    });
}

/// A seat on `who`'s key whose session was told, locally, that the assist is
/// ready. The kernel still decides: a key that is not a `User` key is refused
/// on every submit, which gives the session real asynchronous refusals.
async fn seat_told_ready(rig: &Rig, who: &'static str) -> (Seat, KernelBridge) {
    let bridge = rig.bridge(who).await;
    let mut adapter = LiveConsoleAdapter::new(
        bridge.actor().clone(),
        tokio::runtime::Handle::current(),
        LiveConsoleConfig {
            console: rig.console, console_label: "amy-console".into(), person_name: "amy".into(),
            kernel_pin: KernelPinStatus::UnpinnedLocal,
        },
    );
    let mut state = adapter.authenticate().await;
    state.capability = AssistCapability::Ready {
        stance_label: "console assist".into(), provider: "kernel".into(), model: "mock-model".into(), effort: None,
    };
    state.phase = ConsolePhase::AssistedIdle;
    (Seat::new(ConsoleSession::from_authenticated(adapter, state)), bridge)
}

/// The kernel refuses a submit after the key press returned. With nothing
/// typed since, the text goes back into the draft; the kernel never ran it and
/// nothing was resent.
#[test]
fn a_refused_submit_is_restored_into_an_empty_draft_and_never_resent() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply(FIRST_SAID)]).await;
        let assist = rig.configure();
        let (mut seat, _bridge) = seat_told_ready(&rig, "unknown").await;
        seat.type_text("make a helper");
        seat.press(key(KeyCode::Enter));
        assert!(seat.session.draft.is_empty(), "Enter took the draft before the kernel answered");
        assert_eq!(seat.session.pending_submit.as_ref().map(|p| p.seq), Some(1));
        seat.until("the refusal restores the draft", |s| s.draft == "make a helper").await;
        assert!(seat.session.pending_submit.is_none() && seat.session.held.is_empty());
        assert!(matches!(seat.session.capability, AssistCapability::Unavailable(GuidanceReason::NotUserKey { .. })));
        tokio::time::sleep(Duration::from_millis(200)).await;
        pump(&mut seat.session);
        assert_eq!(seat.session.draft, "make a helper", "nothing changed it again");
        assert_eq!((rig.user_blocks(assist), rig.turns(assist)), (0, 0), "the kernel ran nothing and nothing was resent");
    });
}

/// The person typed while the refusal was on its way: their newer text stays,
/// the older text is held, and only the reclaim key (into an empty draft) moves it.
#[test]
fn a_refusal_after_new_typing_keeps_the_new_text_and_holds_the_old() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply(FIRST_SAID)]).await;
        let assist = rig.configure();
        let (mut seat, _bridge) = seat_told_ready(&rig, "unknown").await;
        seat.type_text("make a helper");
        seat.press(key(KeyCode::Enter));
        seat.type_text("newer thought");
        seat.until("the old text is held", |s| !s.held.is_empty()).await;
        assert_eq!(seat.session.draft, "newer thought", "the newer text was neither replaced nor appended to");
        assert_eq!(seat.session.held[0].text, "make a helper");
        assert!(seat.draw().contains("1 held"), "the held text is visible");
        seat.press(ctrl('r'));
        assert_eq!(seat.session.draft, "newer thought", "reclaim never appends");
        for _ in 0.."newer thought".len() {
            seat.press(key(KeyCode::Backspace));
        }
        seat.press(ctrl('r'));
        assert_eq!(seat.session.draft, "make a helper");
        assert!(seat.session.held.is_empty());
        assert_eq!((rig.user_blocks(assist), rig.turns(assist)), (0, 0), "nothing was resent");
    });
}

/// A reply for an older submit, arriving after a newer submit, restores
/// nothing and changes nothing: the adapter drops it by number.
#[test]
fn a_delayed_reply_for_an_older_submit_is_dropped() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply(FIRST_SAID)]).await;
        let assist = rig.configure();
        let (mut seat, _bridge) = seat_told_ready(&rig, "unknown").await;
        seat.type_text("old request");
        seat.press(key(KeyCode::Enter));
        // The person moves on before the answer (as after a stop): a second submit.
        seat.session.phase = ConsolePhase::AssistedIdle;
        seat.type_text("new request");
        seat.press(key(KeyCode::Enter));
        assert_eq!(seat.session.pending_submit.as_ref().map(|p| p.seq), Some(2));
        seat.until("the newer refusal restores the newer text", |s| s.draft == "new request").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        pump(&mut seat.session);
        assert_eq!(seat.session.draft, "new request", "the old request's reply restored nothing");
        assert!(seat.session.held.is_empty(), "and held nothing: {:?}", seat.session.held);
        assert_eq!((rig.user_blocks(assist), rig.turns(assist)), (0, 0), "no resend");
    });
}

/// Ctrl-D quits the console host on an empty draft.
#[test]
fn the_host_quits_on_ctrl_d() {
    run_local(|| async {
        let rig = Rig::new(vec![propose_reply(FIRST_SAID)]).await;
        rig.configure();
        let (session, _bridge) = rig.adapter("user").await;
        let mut seat = Seat::new(session);
        let mut keys = host_keys(&[key(KeyCode::Char('x')), ctrl('d'), key(KeyCode::Backspace), ctrl('d')]).await;
        let exit = drive(&mut seat.session, &mut seat.terminal, &mut keys, &Palette::tokyo_midnight()).await.unwrap();
        assert!(matches!(exit, HostExit::Quit));
        assert!(seat.session.draft.is_empty(), "the second Ctrl-D came after the draft was emptied");
    });
}
