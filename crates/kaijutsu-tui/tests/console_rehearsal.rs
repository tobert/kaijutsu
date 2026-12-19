//! Offline composition only. Use the launcher's real parser, but never its binary
//! or the legacy direct entry. Neither local readiness nor Enter authenticates a user.
#[allow(dead_code)]
#[path = "../../kaijutsu-launcher/src/lib.rs"]
mod launcher;
#[allow(dead_code)]
#[path = "../../kaijutsu-server/src/console_bootstrap.rs"]
mod setup;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use kaijutsu_tui::{console::*, entry::*, present::Palette};
use kaijutsu_types::ContextId;
use ratatui::{Terminal, backend::TestBackend};

#[derive(Default)]
struct LocalOnly {
    revision: u64,
    reviewed: Option<setup::Action>,
    state: setup::MockState,
}

impl LocalOnly {
    fn plan(&self) -> setup::Plan {
        setup::plan(&self.state.profile, &setup::fixture::request_no_model(), &self.state.facts)
    }

    fn status(&self) -> BootstrapStatus {
        let status = self.plan().status;
        let binding = self.state.facts.keys.iter().find(|k| Some(&k.fingerprint) == status.identity.as_ref());
        assert_eq!(status.model, setup::ModelStatus::NoModel);
        BootstrapStatus {
            plan_revision: self.revision,
            host_pin: status.host_pin,
            identity_fingerprint: status.identity,
            identity_principal: binding.map(|k| k.principal.clone()),
            identity_role: match binding.map(|k| k.role) {
                Some(setup::KeyRole::User) => KeyRole::User,
                Some(setup::KeyRole::SpecializedMcp) => KeyRole::SpecializedMcp,
                _ => KeyRole::Unknown,
            },
            root: status.root.map(|(name, _)| name),
            roster: status.roster,
            model: None,
            steps: status.steps.into_iter().map(|(step, state)| {
                use setup::{Step, StepState};
                let step = match step {
                    Step::Pin => BootstrapStep::Pin,
                    Step::Identity => BootstrapStep::Identity,
                    Step::Root => BootstrapStep::Root,
                    Step::Model => BootstrapStep::Model,
                    Step::Roster => BootstrapStep::Roster,
                };
                let state = match state {
                    StepState::Pending => BootstrapStepState::Pending,
                    StepState::Complete => BootstrapStepState::Complete,
                    StepState::NoModel => BootstrapStepState::NoModel,
                    StepState::Blocked => BootstrapStepState::Blocked("blocked".into()),
                };
                (step, state)
            }).collect(),
            blockers: status.blockers.iter().map(|b| format!("{b:?}")).collect(),
            readiness: match status.readiness {
                setup::Readiness::NeedsSetup => BootstrapReadiness::NeedsSetup,
                setup::Readiness::ReadyNoModel => BootstrapReadiness::ReadyNoModel,
                setup::Readiness::Ready => panic!("unexpected model"),
            },
        }
    }

    fn review(&mut self) -> LocalSetupPlan {
        let plan = self.plan();
        assert!(plan.refusal.is_none());
        self.reviewed = plan.actions.first().cloned();
        let steps = plan.actions.iter().enumerate().map(|(i, item)| {
            use setup::ActionKind::*;
            assert!(item.requires_review);
            let (step, action) = match item.kind {
                PinHost { .. } => (BootstrapStep::Pin, BootstrapAction::PinHost),
                RecordIdentity { .. } => (BootstrapStep::Identity, BootstrapAction::RecordIdentity),
                EnsureRoot { .. } => (BootstrapStep::Root, BootstrapAction::EnsureRoot),
                EnsureMinimumRoster { .. } => (BootstrapStep::Roster, BootstrapAction::EnsureMinimumRoster),
                ConfigureBackend { .. } => panic!("no model must skip configuration"),
            };
            LocalSetupStepProposal {
                step, action, plan_revision: self.revision,
                target: format!("127.0.0.1:2222 / {}", item.target.root),
                proposed_effect: item.preview.join("; "),
                step_index: self.state.mutations.len() + i + 1,
                total_steps: self.state.mutations.len() + plan.actions.len(),
            }
        }).collect();
        LocalSetupPlan { plan_revision: self.revision, status: self.status(), steps }
    }
}

impl ConsoleAdapter for LocalOnly {
    fn welcome_snapshot(&self) -> WelcomeSnapshot {
        let request = setup::fixture::request_no_model();
        let status = setup::inspect(&self.state.profile, &request, &self.state.facts);
        let ready = status.readiness == setup::Readiness::ReadyNoModel;
        let mut models = vec![ModelOption::NoModel];
        if !ready {
            models.insert(0, ModelOption::DetectedProviderRef {
                id: "mock".into(), label: "Scripted test model".into(), reference: "fixture:scripted".into(),
            });
        }
        WelcomeSnapshot {
            home_state: if ready {
                HomeBootstrapState::Resumable { saved_label: "local".into(), last_context_label: request.root }
            } else if !self.state.mutations.is_empty() {
                HomeBootstrapState::Incomplete { missing_steps: self.plan().actions.into_iter().map(|a| a.id).collect() }
            } else {
                HomeBootstrapState::Empty
            },
            default_action: if ready { WelcomeAction::Resume } else { WelcomeAction::StartHere },
            can_resume: ready,
            connect_host: "127.0.0.1".into(),
            connect_port: 2222,
            identities: vec![IdentityOption::DedicatedLocal { key_path_hint: "synthetic".into(), recommended: true }],
            key_guidance: KeyGuidance::default(),
            kernel_pin: match status.host_pin {
                Some(pin) => KernelPinStatus::Pinned { host: "127.0.0.1:2222".into(), fingerprint_short: pin },
                None => KernelPinStatus::UnpinnedLocal,
            },
            models,
            warnings: vec![],
            bootstrap: Some(self.status()),
        }
    }

    fn apply_welcome(&mut self, _: WelcomeRequest) -> WelcomeResult { panic!("no connection") }

    fn plan_local_setup(&mut self, choice: &WelcomeRequest) -> Result<LocalSetupPlan, SetupStepError> {
        assert_eq!(choice.action, WelcomeAction::StartHere);
        assert!(matches!(choice.identity, IdentityOption::DedicatedLocal { .. }));
        assert_eq!(choice.host, "127.0.0.1");
        assert_eq!(choice.port, 2222);
        assert_eq!(choice.model, ModelOption::NoModel);
        Ok(self.review())
    }

    fn apply_local_setup_step(&mut self, revision: u64, action: BootstrapAction) -> Result<SetupStepApplied, SetupStepError> {
        let reviewed = self.reviewed.take();
        if revision != self.revision || reviewed.is_none() || self.plan().actions.first() != reviewed.as_ref() {
            return Err(SetupStepError::Stale {
                expected_revision: revision, actual_revision: self.revision, reason: "fixture changed".into(),
            });
        }
        let reviewed = reviewed.unwrap();
        assert_eq!(self.review().steps[0].action, action);
        setup::apply_selected(&mut self.state, &setup::fixture::request_no_model(), &reviewed).unwrap();
        self.revision += 1;
        let next = self.review();
        Ok(SetupStepApplied {
            applied_action: action, summary: reviewed.id,
            updated_status: next.status, updated_welcome: self.welcome_snapshot(),
            next_step: next.steps.into_iter().next(),
        })
    }

    fn submit_assisted(&mut self, _: &str) -> Result<Vec<ConsoleEvent>, GuidanceReason> { panic!("assist") }
    fn decide_one_shot(&mut self, _: &str, _: u64, _: OneShotVerdict) -> Result<Vec<ConsoleEvent>, DecideError> { panic!("decision") }
    fn stop_assisted(&mut self) -> Result<Vec<ConsoleEvent>, String> { panic!("stop") }
    fn open_human_shell(&mut self) -> Result<ShellSessionState, String> { panic!("shell") }
    fn run_human_shell(&mut self, _: &str) -> Result<ShellSessionState, String> { panic!("shell") }
    fn close_human_shell(&mut self) { panic!("shell") }
    fn enter_regular_context(&mut self, _: ContextId) -> Result<RegularContextView, String> { panic!("switch") }
}

fn default_entry() -> ConsoleSession<LocalOnly> {
    let launcher::Action::Welcome = launcher::parse([]).unwrap() else { panic!("default must be welcome") };
    let opts = TuiLaunchOptions::default();
    assert_eq!(opts.mode, TuiEntryMode::ConsoleEntry);
    assert!(matches!(resolve_initial_surface(&opts),
        InitialSurface::LocalWelcome { intent: ConsoleEntryIntent::Welcome }));
    open_console_session(LocalOnly::default())
}

#[test]
fn default_welcome_does_not_submit_or_dial() {
    let mut session = default_entry();
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| {
        let area = frame.area();
        render_session(&session, area, frame.buffer_mut(), &Palette::tokyo_midnight());
    }).unwrap();
    let text: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
    for label in ["Start here", "Connect", "Resume", "No model"] {
        assert!(text.contains(label), "missing {label}");
    }
    session.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(session.phase, ConsolePhase::LocalWelcome);
    assert!(session.adapter.reviewed.is_none());
    assert!(session.adapter.state.mutations.is_empty());
}

fn select_no_model() -> ConsoleSession<LocalOnly> {
    let mut session = default_entry();
    let index = session.welcome.models.iter().position(|m| *m == ModelOption::NoModel).unwrap();
    assert_ne!(session.selected_model(), Some(&ModelOption::NoModel));
    for code in [KeyCode::Tab, KeyCode::Tab].into_iter().chain(std::iter::repeat_n(KeyCode::Down, index)) {
        session.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }
    assert_eq!(session.selected_model(), Some(&ModelOption::NoModel));
    assert!(session.adapter.reviewed.is_none());
    session.handle_key(key(KeyCode::Enter));
    session
}

fn key(code: KeyCode) -> KeyEvent { KeyEvent::new(code, KeyModifiers::NONE) }

fn review_frame(session: &mut ConsoleSession<LocalOnly>, now: u64) {
    let mut terminal = Terminal::new(TestBackend::new(110, 28)).unwrap();
    terminal.draw(|frame| {
        let area = frame.area();
        render_session(session, area, frame.buffer_mut(), &Palette::tokyo_midnight());
    }).unwrap();
    let text: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
    assert!(text.contains("LOCAL SETUP STEP") && !text.contains("ONE-SHOT PROPOSAL"));
    assert!(text.contains("127.0.0.1:2222"));
    session.on_frame_drawn(now, 110, 28);
    session.on_frame_drawn(now + 300, 110, 28);
}

#[test]
fn cancelled_and_stale_reviews_apply_nothing() {
    let mut session = select_no_model();
    session.handle_key(key(KeyCode::Esc));
    assert_eq!(session.surface, ActiveSurface::Welcome);
    assert!(session.adapter.state.mutations.is_empty());
    session.handle_key(key(KeyCode::Enter));
    review_frame(&mut session, 1000);
    session.adapter.revision += 1;
    session.handle_key_at(key(KeyCode::Tab), 1310);
    session.handle_key_at(key(KeyCode::Enter), 1320);
    assert!(session.notice.as_ref().unwrap().text.contains("stale"));
    assert!(session.adapter.state.mutations.is_empty());
    assert!(session.adapter.state.profile.host_pin.is_none());
    assert_eq!(session.phase, ConsolePhase::LocalWelcome);
}

#[test]
fn deliberate_no_model_selection_stays_local() {
    use BootstrapAction::*;
    let mut session = select_no_model();
    for (i, expected) in [PinHost, RecordIdentity, EnsureRoot, EnsureMinimumRoster].into_iter().enumerate() {
        let ActiveSurface::LocalSetupReview(review) = &session.surface else { panic!("missing review") };
        assert_eq!(review.current.action, expected);
        assert_eq!(review.choice, StepReviewChoice::Unselected);
        assert_eq!(review.current.proposed_effect, session.adapter.reviewed.as_ref().unwrap().preview.join("; "));
        let now = (i as u64 + 1) * 1000;
        session.handle_key_at(key(KeyCode::Enter), now);
        review_frame(&mut session, now + 10);
        session.handle_key_at(key(KeyCode::Enter), now + 320);
        session.handle_paste("yes\n");
        assert_eq!(session.adapter.state.mutations.len(), i);
        session.handle_key_at(key(KeyCode::Right), now + 330);
        session.handle_key_at(key(KeyCode::Enter), now + 340);
        assert_eq!(session.adapter.state.mutations.len(), i + 1);
        assert_eq!(session.phase, ConsolePhase::LocalWelcome);
        assert!(matches!(session.capability, AssistCapability::Unavailable(GuidanceReason::NotConnected)));
    }
    assert_eq!(session.surface, ActiveSurface::Welcome);
    assert_eq!(session.welcome.bootstrap.as_ref().unwrap().readiness, BootstrapReadiness::ReadyNoModel);
    let resumed = session.adapter.plan();
    let state = &session.adapter.state;
    assert_eq!(resumed.status.readiness, setup::Readiness::ReadyNoModel);
    assert_eq!(resumed.status.host_pin.as_deref(), Some(setup::SYNTHETIC_HOST_PIN));
    assert_eq!(resumed.status.identity.as_deref(), Some(setup::SYNTHETIC_IDENTITY));
    assert!(resumed.actions.is_empty() && resumed.refusal.is_none());
    assert!(state.facts.backends.is_empty());
    assert_eq!(session.phase, ConsolePhase::LocalWelcome);

    // Reopen from the same in-memory facts, never a live connection or disk profile.
    let reopened = open_console_session(session.adapter);
    assert_eq!(reopened.phase, ConsolePhase::LocalWelcome);
    assert_eq!(reopened.selected_welcome_action(), WelcomeAction::Resume);
    assert_eq!(reopened.selected_model(), Some(&ModelOption::NoModel));
    assert!(matches!(reopened.kernel_pin, KernelPinStatus::Pinned { .. }));
    assert!(matches!(reopened.capability, AssistCapability::Unavailable(GuidanceReason::NotConnected)));
}
