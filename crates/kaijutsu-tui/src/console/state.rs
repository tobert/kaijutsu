//! Pure state machine and key router for the person-owned console surface.
//!
//! No I/O, no terminal control sequences, no clock. Every external effect
//! routes through [`ConsoleAdapter`].

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, ConsoleAdapter, ConsoleEvent,
    ConsolePhase, GuidanceReason, HandoffInvite, IdentityOption, KernelPinStatus, ModelOption,
    OneShotProposal, OneShotVerdict, RegularContextView, ShellSessionState, WelcomeAction,
    WelcomeRequest, WelcomeResult, WelcomeSnapshot,
};

/// Which section has keyboard focus on the local welcome screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WelcomeFocus {
    Action,
    Identity,
    Model,
}

impl WelcomeFocus {
    fn next(self) -> Self {
        match self {
            Self::Action => Self::Identity,
            Self::Identity => Self::Model,
            Self::Model => Self::Action,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Action => Self::Model,
            Self::Identity => Self::Action,
            Self::Model => Self::Identity,
        }
    }
}

/// Which top-level surface the session currently shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveSurface {
    Welcome,
    Console,
    HumanShell(ShellSessionState),
    RegularContext(RegularContextView),
}

/// One visible entry in the console transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    System(String),
    Person(String),
    Assistant(String),
    Outcome(ActionOutcome),
    Guidance(GuidanceReason),
}

/// Transient notice shown in the console footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleNotice {
    pub text: String,
    pub is_warning: bool,
}

/// Pure testable session wrapping a [`ConsoleAdapter`].
pub struct ConsoleSession<A: ConsoleAdapter> {
    pub adapter: A,
    pub welcome: WelcomeSnapshot,
    pub welcome_focus: WelcomeFocus,
    pub selected_action: usize,
    pub selected_identity: usize,
    pub selected_model: usize,
    pub surface: ActiveSurface,
    pub phase: ConsolePhase,
    pub console_label: String,
    pub person_name: String,
    pub kernel_pin: KernelPinStatus,
    pub capability: AssistCapability,
    pub pending_proposal: Option<OneShotProposal>,
    pub last_outcome: Option<ActionOutcome>,
    pub handoff: Option<HandoffInvite>,
    pub transcript: Vec<TranscriptEntry>,
    /// Person's compose draft on the console. Preserved across `Ctrl+Z` human
    /// shell entry and exit, including during a one-shot hold.
    pub draft: String,
    /// Input line inside the explicit `Ctrl+Z` human shell.
    pub shell_input: String,
    pub notice: Option<ConsoleNotice>,
    pub quit: bool,
}

impl<A: ConsoleAdapter> ConsoleSession<A> {
    pub fn new(adapter: A) -> Self {
        let welcome = adapter.welcome_snapshot();
        let selected_action = WelcomeAction::ALL
            .iter()
            .position(|a| *a == welcome.default_action)
            .unwrap_or(0);
        Self {
            adapter,
            kernel_pin: welcome.kernel_pin.clone(),
            welcome,
            welcome_focus: WelcomeFocus::Action,
            selected_action,
            selected_identity: 0,
            selected_model: 0,
            surface: ActiveSurface::Welcome,
            phase: ConsolePhase::LocalWelcome,
            console_label: "console".to_string(),
            person_name: "person".to_string(),
            capability: AssistCapability::Unavailable(GuidanceReason::NotConnected),
            pending_proposal: None,
            last_outcome: None,
            handoff: None,
            transcript: Vec::new(),
            draft: String::new(),
            shell_input: String::new(),
            notice: None,
            quit: false,
        }
    }

    pub fn from_authenticated(adapter: A, state: AuthenticatedConsoleState) -> Self {
        let mut session = Self::new(adapter);
        session.apply_authenticated_state(state);
        session
    }

    pub fn selected_welcome_action(&self) -> WelcomeAction {
        WelcomeAction::ALL[self.selected_action.min(WelcomeAction::ALL.len() - 1)]
    }

    pub fn selected_identity(&self) -> Option<&IdentityOption> {
        self.welcome.identities.get(self.selected_identity)
    }

    pub fn selected_model(&self) -> Option<&ModelOption> {
        self.welcome.models.get(self.selected_model)
    }

    fn note(&mut self, text: impl Into<String>, is_warning: bool) {
        self.notice = Some(ConsoleNotice {
            text: text.into(),
            is_warning,
        });
    }

    /// Apply an authoritative kernel-originated snapshot.
    ///
    /// Fails closed: if `state.capability` is [`AssistCapability::Unavailable`],
    /// assisted phases are never entered even if the snapshot's phase field
    /// disagrees.
    pub fn apply_authenticated_state(&mut self, state: AuthenticatedConsoleState) {
        self.console_label = state.console_label;
        self.person_name = state.person_name;
        self.kernel_pin = state.kernel_pin;
        self.capability = state.capability;
        self.last_outcome = state.last_outcome;
        self.handoff = state.handoff;
        self.surface = ActiveSurface::Console;

        match &self.capability {
            AssistCapability::Unavailable(reason) => {
                self.phase = ConsolePhase::ConnectedUnassisted;
                self.pending_proposal = None;
                let reason = reason.clone();
                if let Some(greeting) = state.greeting {
                    self.transcript.push(TranscriptEntry::System(greeting));
                }
                self.push_guidance_once(reason);
            }
            AssistCapability::Ready { .. } => {
                self.pending_proposal = state.pending_proposal;
                self.phase = if self.pending_proposal.is_some() {
                    ConsolePhase::WaitingForOneDecision
                } else {
                    match state.phase {
                        ConsolePhase::LocalWelcome => ConsolePhase::AssistedIdle,
                        other => other,
                    }
                };
                if let Some(greeting) = state.greeting {
                    self.transcript.push(TranscriptEntry::System(greeting));
                }
            }
        }
    }

    /// Fold one kernel-originated event into the console state.
    ///
    /// [`ConsoleEvent::AssistantText`] is strictly display-only: it never
    /// changes phase, approves an action, executes shell, or switches context.
    pub fn apply_event(&mut self, event: ConsoleEvent) {
        match event {
            ConsoleEvent::KernelState(auth) => self.apply_authenticated_state(auth),
            ConsoleEvent::AssistantText(text) => {
                self.transcript.push(TranscriptEntry::Assistant(text));
            }
            ConsoleEvent::ProposalRaised(proposal) => {
                // Only an authenticated assisted console can enter one-shot review.
                if matches!(self.capability, AssistCapability::Ready { .. }) {
                    self.pending_proposal = Some(proposal);
                    self.phase = ConsolePhase::WaitingForOneDecision;
                    self.note(
                        "One-shot proposal ready: [a] allow once, [d] deny, [Ctrl-Z] shell, [Ctrl-C] stop",
                        false,
                    );
                }
            }
            ConsoleEvent::ActionSettled(outcome) => {
                self.pending_proposal = None;
                self.last_outcome = Some(outcome.clone());
                self.transcript.push(TranscriptEntry::Outcome(outcome));
                self.phase = match self.capability {
                    AssistCapability::Ready { .. } => ConsolePhase::AssistedIdle,
                    AssistCapability::Unavailable(_) => ConsolePhase::ConnectedUnassisted,
                };
            }
            ConsoleEvent::TurnCompleted => {
                if self.pending_proposal.is_none() {
                    self.phase = match self.capability {
                        AssistCapability::Ready { .. } => ConsolePhase::AssistedIdle,
                        AssistCapability::Unavailable(_) => ConsolePhase::ConnectedUnassisted,
                    };
                }
            }
            ConsoleEvent::TurnStopped(outcome) => {
                self.pending_proposal = None;
                self.last_outcome = Some(outcome.clone());
                self.transcript.push(TranscriptEntry::Outcome(outcome));
                self.phase = ConsolePhase::Stopped;
            }
            ConsoleEvent::HandoffOffered(invite) => {
                self.note(
                    format!(
                        "Collaborator '{}' ready — press [g] to enter or Esc to stay in console",
                        invite.context_label
                    ),
                    false,
                );
                self.handoff = Some(invite);
            }
        }
    }

    /// Route one key event according to the active surface and console phase.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        match self.surface {
            ActiveSurface::Welcome => self.handle_welcome_key(key),
            ActiveSurface::Console => self.handle_console_key(key),
            ActiveSurface::HumanShell(_) => self.handle_shell_key(key),
            ActiveSurface::RegularContext(_) => self.handle_regular_context_key(key),
        }
    }

    fn handle_welcome_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        match key.code {
            KeyCode::Tab => {
                self.welcome_focus = self.welcome_focus.next();
                self.notice = None;
            }
            KeyCode::BackTab => {
                self.welcome_focus = self.welcome_focus.prev();
                self.notice = None;
            }
            KeyCode::Char('1') => {
                self.welcome_focus = WelcomeFocus::Action;
                self.selected_action = 0;
                self.notice = None;
            }
            KeyCode::Char('2') => {
                self.welcome_focus = WelcomeFocus::Action;
                self.selected_action = 1;
                self.notice = None;
            }
            KeyCode::Char('3') => {
                self.welcome_focus = WelcomeFocus::Action;
                self.selected_action = 2;
                if !self.welcome.can_resume {
                    self.note("No saved local state to resume yet; choose Start here or Connect.", true);
                } else {
                    self.notice = None;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.step_welcome(1),
            KeyCode::Up | KeyCode::Char('k') => self.step_welcome(-1),
            KeyCode::Enter => self.confirm_welcome(),
            KeyCode::Char('q') | KeyCode::Esc => {
                self.quit = true;
            }
            _ => {}
        }
    }

    fn step_welcome(&mut self, delta: isize) {
        match self.welcome_focus {
            WelcomeFocus::Action => {
                self.selected_action = step_index(self.selected_action, WelcomeAction::ALL.len(), delta);
            }
            WelcomeFocus::Identity => {
                self.selected_identity =
                    step_index(self.selected_identity, self.welcome.identities.len(), delta);
            }
            WelcomeFocus::Model => {
                self.selected_model =
                    step_index(self.selected_model, self.welcome.models.len(), delta);
            }
        }
        self.notice = None;
    }

    fn confirm_welcome(&mut self) {
        let action = self.selected_welcome_action();
        if action == WelcomeAction::Resume && !self.welcome.can_resume {
            self.note(
                "No saved local state to resume yet; choose Start here or Connect.",
                true,
            );
            return;
        }
        let Some(identity) = self.selected_identity().cloned() else {
            self.note("No identity option available; cannot connect.", true);
            return;
        };
        let model = self
            .selected_model()
            .cloned()
            .unwrap_or(ModelOption::NoModel);
        let request = WelcomeRequest {
            action,
            identity,
            model,
            host: self.welcome.connect_host.clone(),
            port: self.welcome.connect_port,
        };
        match self.adapter.apply_welcome(request) {
            WelcomeResult::Connected(auth) => {
                self.notice = None;
                self.apply_authenticated_state(auth);
            }
            WelcomeResult::StayLocal { reason, updated } => {
                self.welcome = updated;
                self.kernel_pin = self.welcome.kernel_pin.clone();
                self.phase = ConsolePhase::LocalWelcome;
                self.surface = ActiveSurface::Welcome;
                self.note(
                    format!("{}: {}", reason.badge(), reason.guidance_line()),
                    true,
                );
            }
        }
    }

    fn handle_console_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // `Ctrl+Z` opens the explicit human shell from any connected console
        // state, including unassisted/no-model and during a one-shot hold,
        // without touching the compose draft.
        if ctrl && key.code == KeyCode::Char('z') {
            self.open_human_shell();
            return;
        }

        // `Ctrl+C` stops an active turn or invalidates a pending proposal.
        if ctrl && key.code == KeyCode::Char('c') {
            self.handle_stop();
            return;
        }

        // One-shot decision review holds compose keys so decision keys and
        // draft typing cannot collide, and structurally rejects remember keys.
        if self.phase == ConsolePhase::WaitingForOneDecision {
            self.handle_one_shot_key(key, ctrl, alt);
            return;
        }

        // Explicit handoff shortcut only acts when idle with an empty draft.
        if !ctrl && !alt && self.draft.is_empty() && self.phase == ConsolePhase::AssistedIdle {
            if let Some(invite) = self.handoff.clone() {
                match key.code {
                    KeyCode::Char('g') => {
                        match self.adapter.enter_regular_context(invite.context_id) {
                            Ok(regular) => {
                                self.handoff = None;
                                self.notice = None;
                                self.surface = ActiveSurface::RegularContext(regular);
                            }
                            Err(err) => self.note(format!("Could not switch context: {err}"), true),
                        }
                        return;
                    }
                    KeyCode::Esc => {
                        self.handoff = None;
                        self.note("Staying in console.", false);
                        return;
                    }
                    _ => {}
                }
            }
        }

        if ctrl || alt {
            return;
        }

        match key.code {
            KeyCode::Char(c) => {
                self.draft.push(c);
                self.notice = None;
            }
            KeyCode::Backspace => {
                self.draft.pop();
            }
            KeyCode::Enter => {
                self.submit_compose();
            }
            KeyCode::Esc => {
                if self.phase == ConsolePhase::Stopped
                    && matches!(self.capability, AssistCapability::Ready { .. })
                {
                    self.phase = ConsolePhase::AssistedIdle;
                    self.note("Returned to assisted idle.", false);
                }
            }
            _ => {}
        }
    }

    fn handle_one_shot_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl || alt {
            return;
        }
        let Some(proposal) = self.pending_proposal.clone() else {
            self.phase = match self.capability {
                AssistCapability::Ready { .. } => ConsolePhase::AssistedIdle,
                AssistCapability::Unavailable(_) => ConsolePhase::ConnectedUnassisted,
            };
            return;
        };

        match key.code {
            KeyCode::Char('a') => {
                match self
                    .adapter
                    .decide_one_shot(&proposal.request_id, OneShotVerdict::AllowOnce)
                {
                    Ok(events) => {
                        self.notice = None;
                        for ev in events {
                            self.apply_event(ev);
                        }
                    }
                    Err(err) => self.note(format!("Allow once failed: {err}"), true),
                }
            }
            KeyCode::Char('d') => {
                match self
                    .adapter
                    .decide_one_shot(&proposal.request_id, OneShotVerdict::Deny)
                {
                    Ok(events) => {
                        self.notice = None;
                        for ev in events {
                            self.apply_event(ev);
                        }
                    }
                    Err(err) => self.note(format!("Deny failed: {err}"), true),
                }
            }
            KeyCode::Char('A') | KeyCode::Char('c') | KeyCode::Char('C') => {
                self.note(
                    "Console review is one-shot only ([a] allow once or [d] deny); remember/always options are disabled.",
                    true,
                );
            }
            _ => {
                self.note(
                    "Proposal waiting for decision: [a] allow once, [d] deny, [Ctrl-Z] human shell, [Ctrl-C] stop.",
                    false,
                );
            }
        }
    }

    fn handle_stop(&mut self) {
        match self.phase {
            ConsolePhase::Responding | ConsolePhase::WaitingForOneDecision => {
                match self.adapter.stop_assisted() {
                    Ok(events) => {
                        self.pending_proposal = None;
                        self.phase = ConsolePhase::Stopped;
                        for ev in events {
                            self.apply_event(ev);
                        }
                        self.note(
                            "Stopped assistant; pending continuation cleared. Press Ctrl-Z for shell or type a fresh request.",
                            false,
                        );
                    }
                    Err(err) => self.note(format!("Stop failed: {err}"), true),
                }
            }
            ConsolePhase::Stopped => {
                self.note("Already stopped.", false);
            }
            ConsolePhase::AssistedIdle | ConsolePhase::ConnectedUnassisted => {
                self.note("No assistant turn running (draft kept).", false);
            }
            ConsolePhase::LocalWelcome => {
                self.quit = true;
            }
        }
    }

    fn submit_compose(&mut self) {
        if self.draft.trim().is_empty() {
            return;
        }
        if self.phase == ConsolePhase::Responding {
            self.note("Assistant is responding — press Ctrl-C to stop first.", true);
            return;
        }

        // Fail closed: ordinary compose NEVER falls back to shell execution.
        if let AssistCapability::Unavailable(reason) = self.capability.clone() {
            self.phase = ConsolePhase::ConnectedUnassisted;
            self.push_guidance_once(reason.clone());
            self.note(
                format!(
                    "{}: text was not run as shell. Press Ctrl-Z for the explicit human shell.",
                    reason.badge()
                ),
                true,
            );
            return;
        }

        let prompt = std::mem::take(&mut self.draft);
        self.transcript.push(TranscriptEntry::Person(prompt.clone()));
        self.last_outcome = None;
        self.phase = ConsolePhase::Responding;
        self.notice = None;

        match self.adapter.submit_assisted(&prompt) {
            Ok(events) => {
                for ev in events {
                    self.apply_event(ev);
                }
            }
            Err(reason) => {
                // Keep the user's text recoverable and guide safely without shell execution.
                self.draft = prompt;
                self.capability = AssistCapability::Unavailable(reason.clone());
                self.phase = ConsolePhase::ConnectedUnassisted;
                self.push_guidance_once(reason.clone());
                self.note(
                    format!(
                        "{}: text was not run as shell. Press Ctrl-Z for human shell.",
                        reason.badge()
                    ),
                    true,
                );
            }
        }
    }

    fn open_human_shell(&mut self) {
        match self.adapter.open_human_shell() {
            Ok(shell) => {
                self.shell_input.clear();
                self.surface = ActiveSurface::HumanShell(shell);
                self.note("Human shell open (Ctrl-D or fg to return; draft preserved).", false);
            }
            Err(err) => self.note(format!("Could not open human shell: {err}"), true),
        }
    }

    fn handle_shell_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if (ctrl && key.code == KeyCode::Char('d')) || key.code == KeyCode::Esc {
            self.leave_human_shell();
            return;
        }
        if ctrl || alt {
            return;
        }

        match key.code {
            KeyCode::Char(c) => {
                self.shell_input.push(c);
            }
            KeyCode::Backspace => {
                self.shell_input.pop();
            }
            KeyCode::Enter => {
                let cmd = std::mem::take(&mut self.shell_input);
                let trimmed = cmd.trim();
                if trimmed.is_empty() {
                    return;
                }
                if trimmed == "fg" || trimmed == "exit" {
                    self.leave_human_shell();
                    return;
                }
                match self.adapter.run_human_shell(trimmed) {
                    Ok(updated) => {
                        self.surface = ActiveSurface::HumanShell(updated);
                    }
                    Err(err) => self.note(format!("Shell command failed: {err}"), true),
                }
            }
            _ => {}
        }
    }

    fn leave_human_shell(&mut self) {
        self.adapter.close_human_shell();
        self.shell_input.clear();
        self.surface = ActiveSurface::Console;
        self.notice = None;
    }

    fn handle_regular_context_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.notice = Some(ConsoleNotice {
                text: "Regular context interrupt".to_string(),
                is_warning: false,
            });
        }
    }

    fn push_guidance_once(&mut self, reason: GuidanceReason) {
        let already_last = matches!(
            self.transcript.last(),
            Some(TranscriptEntry::Guidance(prev)) if prev == &reason
        );
        if !already_last {
            self.transcript.push(TranscriptEntry::Guidance(reason));
        }
    }
}

fn step_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        (current + delta as usize).min(len - 1)
    }
}
