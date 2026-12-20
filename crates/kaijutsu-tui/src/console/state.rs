//! Pure state machine and key router for the person-owned console surface.
//!
//! No I/O, no terminal control sequences, no wallclock. Every external effect
//! routes through [`ConsoleAdapter`], and arming/viewport checks take caller-
//! supplied monotonic milliseconds and dimensions so every transition is
//! deterministic in offline tests.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use kaijutsu_types::ContextId;

use crate::terminal_safe::terminal_safe;

use super::contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, BootstrapReadiness,
    BootstrapStatus, ConsoleAdapter, ConsoleEvent, ConsolePhase, DecideError, DeliveryKind,
    GuidanceReason, SubmitFailure,
    HandoffInvite, IdentityOption, KernelPinStatus, LocalSetupStepProposal, ModelOption,
    OneShotProposal, OneShotVerdict, RegularContextView, SetupStepError, ShellSessionState,
    WelcomeAction, WelcomeRequest, WelcomeResult, WelcomeSnapshot,
};

/// Minimum quiet hold (ms) after a one-shot proposal is first drawn before
/// `[a]` or `[d]` can act, preventing queued keystrokes typed right before a
/// phase transition from approving blindly.
pub const PROPOSAL_ARM_HOLD_MS: u64 = 150;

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

/// Explicit choice focus on one offline local setup step review.
///
/// Every newly presented step starts [`StepReviewChoice::Unselected`] so an
/// `Enter` keystroke can never carry through from Welcome or from a prior step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StepReviewChoice {
    #[default]
    Unselected,
    CancelBack,
    ApplyStep,
}

/// Offline C2 local setup step-review state.
///
/// Stays strictly inside [`ConsolePhase::LocalWelcome`] and is completely
/// separate from authenticated kernel [`OneShotProposal`] reviews.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSetupReviewState {
    pub status: BootstrapStatus,
    pub current: LocalSetupStepProposal,
    pub choice: StepReviewChoice,
    pub drawn_at_ms: Option<u64>,
    pub last_key_ms: Option<u64>,
    pub armed: bool,
    pub last_applied_summary: Option<String>,
}

/// Which top-level surface the session currently shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveSurface {
    Welcome,
    LocalSetupReview(LocalSetupReviewState),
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

/// The one submit whose answer the session still waits on, keyed by the
/// session's own sequence number. The adapter echoes the number back in
/// [`ConsoleEvent::SubmitRefused`]; an answer for any other number is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSubmit {
    pub seq: u64,
    pub text: String,
}

/// Text a submit took out of the draft that the person may want back. Held
/// text is never restored on its own and never resent: only the person's
/// explicit reclaim key moves it, and only into an empty draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldDraft {
    pub text: String,
    /// `Refused`: the kernel did not run it, the person typed since.
    /// `Unknown`: it may have been delivered.
    pub kind: DeliveryKind,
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
    pub active_epoch: u64,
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
    /// The submit awaiting an answer, if any. Set when [`Self::submit_compose`]
    /// hands the draft to the adapter; cleared by the first event that shows
    /// the turn went past submission (a proposal, a settled or stopped action,
    /// a completed turn, a fresh kernel snapshot), by a stop, or by its own
    /// [`ConsoleEvent::SubmitRefused`].
    pub pending_submit: Option<PendingSubmit>,
    /// Draft text a failed submit could not put back, newest last.
    pub held: Vec<HeldDraft>,
    /// Submits the adapter accepted so far; the next one is `submit_seq + 1`.
    pub(crate) submit_seq: u64,
    /// Phase-transition arming state for the active one-shot proposal.
    pub(crate) proposal_drawn_at_ms: Option<u64>,
    pub(crate) proposal_last_key_ms: Option<u64>,
    pub(crate) proposal_armed: bool,
    /// Scroll offset and truncation tracking for long kernel-built proposals in
    /// compact/tiny terminals.
    pub proposal_scroll: usize,
    pub(crate) proposal_saw_end: bool,
    pub(crate) proposal_truncated_unseen: bool,
    pub(crate) proposal_total_detail_lines: usize,
    pub(crate) proposal_visible_detail_lines: usize,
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
            active_epoch: 0,
            pending_proposal: None,
            last_outcome: None,
            handoff: None,
            transcript: Vec::new(),
            draft: String::new(),
            shell_input: String::new(),
            notice: None,
            quit: false,
            pending_submit: None,
            held: Vec::new(),
            submit_seq: 0,
            proposal_drawn_at_ms: None,
            proposal_last_key_ms: None,
            proposal_armed: false,
            proposal_scroll: 0,
            proposal_saw_end: false,
            proposal_truncated_unseen: false,
            proposal_total_detail_lines: 0,
            proposal_visible_detail_lines: 0,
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

    pub fn proposal_is_armed(&self) -> bool {
        self.proposal_armed
    }

    pub fn proposal_has_unseen_truncation(&self) -> bool {
        self.proposal_truncated_unseen
    }

    /// Record that a frame containing the current state was drawn at `now_ms`
    /// with viewport `(width, height)`.
    ///
    /// Updates both phase-transition arming (quiet hold after first draw and
    /// after any queued keystroke) and tiny-terminal truncation visibility.
    pub fn on_frame_drawn(&mut self, now_ms: u64, width: u16, height: u16) {
        if let ActiveSurface::LocalSetupReview(review) = &mut self.surface {
            let first_drawn = *review.drawn_at_ms.get_or_insert(now_ms);
            let quiet_anchor = first_drawn.max(review.last_key_ms.unwrap_or(0));
            if !review.armed && now_ms.saturating_sub(quiet_anchor) >= PROPOSAL_ARM_HOLD_MS {
                review.armed = true;
            }
            return;
        }
        if self.surface != ActiveSurface::Console
            || self.phase != ConsolePhase::WaitingForOneDecision
        {
            return;
        }
        let Some(proposal) = self.pending_proposal.as_ref() else {
            return;
        };

        let (total, visible) = super::render::proposal_detail_layout(proposal, width, height);
        self.proposal_total_detail_lines = total;
        self.proposal_visible_detail_lines = visible;
        let max_scroll = total.saturating_sub(visible);
        self.proposal_scroll = self.proposal_scroll.min(max_scroll);

        if self.proposal_scroll + visible >= total {
            self.proposal_saw_end = true;
            self.proposal_truncated_unseen = false;
        } else {
            self.proposal_truncated_unseen = !self.proposal_saw_end;
        }

        let first_drawn = *self.proposal_drawn_at_ms.get_or_insert(now_ms);
        let quiet_anchor = first_drawn.max(self.proposal_last_key_ms.unwrap_or(0));
        if !self.proposal_armed && now_ms.saturating_sub(quiet_anchor) >= PROPOSAL_ARM_HOLD_MS {
            self.proposal_armed = true;
        }
    }

    /// Handle bracketed paste input.
    ///
    /// Paste NEVER approves or denies a one-shot proposal (even after arming),
    /// NEVER confirms local welcome actions, and NEVER implicitly submits
    /// compose or shell commands on embedded newlines.
    pub fn handle_paste(&mut self, text: &str) {
        match self.surface {
            ActiveSurface::Welcome => {
                self.note("Paste is ignored on local welcome.", false);
            }
            ActiveSurface::LocalSetupReview(_) => {
                self.note(
                    "Pasted text cannot apply a local setup step; review target and effect, then select [Apply step] explicitly.",
                    true,
                );
            }
            ActiveSurface::Console => {
                if self.phase == ConsolePhase::WaitingForOneDecision {
                    self.note(
                        "Pasted text cannot approve or deny a console proposal; press [a] or [d] directly.",
                        true,
                    );
                    return;
                }
                let cleaned = terminal_safe(&text.replace(['\r', '\n'], " "));
                if !cleaned.is_empty() {
                    self.draft.push_str(&cleaned);
                    self.notice = None;
                }
            }
            ActiveSurface::HumanShell(_) => {
                let cleaned = terminal_safe(&text.replace(['\r', '\n'], " "));
                if !cleaned.is_empty() {
                    self.shell_input.push_str(&cleaned);
                }
            }
            ActiveSurface::RegularContext(_) => {}
        }
    }

    /// Directly submit a decision for `(ask_id, epoch)` (for exercising stale
    /// ask IDs and superseded epochs through the session).
    pub fn decide_by_id(
        &mut self,
        ask_id: &str,
        epoch: u64,
        verdict: OneShotVerdict,
    ) -> Result<(), DecideError> {
        match self.adapter.decide_one_shot(ask_id, epoch, verdict) {
            Ok(events) => {
                self.notice = None;
                for ev in events {
                    self.apply_event(ev);
                }
                Ok(())
            }
            Err(err) => {
                self.note(err.to_string(), true);
                Err(err)
            }
        }
    }

    fn note(&mut self, text: impl Into<String>, is_warning: bool) {
        self.notice = Some(ConsoleNotice {
            text: text.into(),
            is_warning,
        });
    }

    fn reset_proposal_view_state(&mut self) {
        self.proposal_drawn_at_ms = None;
        self.proposal_last_key_ms = None;
        self.proposal_armed = false;
        self.proposal_scroll = 0;
        self.proposal_saw_end = false;
        self.proposal_truncated_unseen = false;
        self.proposal_total_detail_lines = 0;
        self.proposal_visible_detail_lines = 0;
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
        self.active_epoch = state.epoch;
        self.last_outcome = state.last_outcome;
        self.handoff = state.handoff;
        self.pending_submit = None;
        self.surface = ActiveSurface::Console;

        match self.capability.clone() {
            AssistCapability::Unavailable(reason) => {
                self.phase = ConsolePhase::ConnectedUnassisted;
                self.pending_proposal = None;
                self.reset_proposal_view_state();
                if let Some(greeting) = state.greeting {
                    self.transcript.push(TranscriptEntry::System(greeting));
                }
                self.push_guidance_once(reason);
            }
            AssistCapability::Ready { .. } => {
                self.pending_proposal = state.pending_proposal;
                self.reset_proposal_view_state();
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
    /// appears in the review pane, never changes phase, never approves an
    /// action, never executes shell, and never switches context.
    pub fn apply_event(&mut self, event: ConsoleEvent) {
        match event {
            ConsoleEvent::KernelState(auth) => self.apply_authenticated_state(auth),
            ConsoleEvent::AssistantText(text) => {
                self.transcript.push(TranscriptEntry::Assistant(text));
            }
            ConsoleEvent::SubmitRefused(failure) => self.fold_submit_failure(failure),
            ConsoleEvent::ProposalRaised(proposal) => {
                self.pending_submit = None;
                if matches!(self.capability, AssistCapability::Ready { .. }) {
                    self.active_epoch = proposal.epoch;
                    self.pending_proposal = Some(proposal);
                    self.reset_proposal_view_state();
                    self.phase = ConsolePhase::WaitingForOneDecision;
                    self.note(
                        "One-shot proposal ready: review kernel effect, then [a] allow once or [d] deny",
                        false,
                    );
                }
            }
            ConsoleEvent::ActionSettled(outcome) => {
                self.pending_submit = None;
                self.pending_proposal = None;
                self.reset_proposal_view_state();
                self.last_outcome = Some(outcome.clone());
                self.transcript.push(TranscriptEntry::Outcome(outcome));
                self.phase = match self.capability {
                    AssistCapability::Ready { .. } => ConsolePhase::AssistedIdle,
                    AssistCapability::Unavailable(_) => ConsolePhase::ConnectedUnassisted,
                };
            }
            ConsoleEvent::TurnCompleted => {
                self.pending_submit = None;
                if self.pending_proposal.is_none() {
                    self.phase = match self.capability {
                        AssistCapability::Ready { .. } => ConsolePhase::AssistedIdle,
                        AssistCapability::Unavailable(_) => ConsolePhase::ConnectedUnassisted,
                    };
                }
            }
            ConsoleEvent::TurnStopped(outcome) => {
                self.pending_submit = None;
                if let ActionOutcome::Stopped { ref receipt, .. } = outcome {
                    self.active_epoch = receipt.epoch.saturating_add(1);
                }
                self.pending_proposal = None;
                self.reset_proposal_view_state();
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

    /// A submit did not complete. Only the session's one pending submit may
    /// act on this; a delayed answer for an older submit, or one that arrives
    /// after a stop or a fresh snapshot, changes nothing.
    ///
    /// Nothing here resends. A refusal (the kernel answered, the text did not
    /// run) goes back into an empty draft; if the person typed since, their
    /// newer text stays and the old text is held for an explicit reclaim. A
    /// delivery of unknown outcome is always held, never restored as if it had
    /// not been sent.
    fn fold_submit_failure(&mut self, failure: SubmitFailure) {
        let Some(pending) = self.pending_submit.take_if(|p| p.seq == failure.seq) else {
            return;
        };
        let reason = terminal_safe(&failure.reason);
        match failure.kind {
            DeliveryKind::Refused => {
                self.transcript.push(TranscriptEntry::System(format!(
                    "The kernel did not run your message: {reason}"
                )));
                if self.draft.is_empty() {
                    self.draft = pending.text;
                    self.note(
                        format!("Not sent: {reason}. Your message is back in the draft; Enter sends it again."),
                        true,
                    );
                } else {
                    self.held.push(HeldDraft { text: pending.text, kind: DeliveryKind::Refused });
                    self.note(
                        format!(
                            "Not sent: {reason}. You typed since, so your earlier message is held, not appended: \
                             empty the draft and press Ctrl-R to bring it back."
                        ),
                        true,
                    );
                }
            }
            DeliveryKind::Unknown => {
                self.transcript.push(TranscriptEntry::System(format!(
                    "Delivery unknown ({reason}): your message may have been delivered."
                )));
                self.held.push(HeldDraft { text: pending.text, kind: DeliveryKind::Unknown });
                self.note(
                    format!(
                        "Delivery unknown: {reason}. Your message MAY HAVE BEEN DELIVERED, so it was not put back in the \
                         draft and was not resent. Ctrl-R brings it back into an empty draft; check the assistant first."
                    ),
                    true,
                );
            }
        }
    }

    /// Bring the newest held message back, only into an empty draft.
    fn reclaim_held(&mut self) {
        if self.held.is_empty() {
            self.note("Nothing is held.", false);
            return;
        }
        if !self.draft.is_empty() {
            self.note("The draft is not empty; empty it first. Held text is never appended.", true);
            return;
        }
        let held = self.held.pop().expect("checked non-empty");
        self.draft = held.text;
        let note = match held.kind {
            DeliveryKind::Refused => "Held message restored to the draft.",
            DeliveryKind::Unknown => {
                "Held message restored to the draft. It may already have been delivered; sending it again may repeat it."
            }
        };
        self.note(note, matches!(held.kind, DeliveryKind::Unknown));
    }

    /// Take the context a handoff entered, and only from the surface the
    /// adapter admitted it onto. The surface goes back to the console, so a
    /// handoff the caller then refuses leaves the person where they were; a
    /// caller that proceeds ends the console.
    pub fn take_handoff(&mut self) -> Option<ContextId> {
        let ActiveSurface::RegularContext(view) = &self.surface else {
            return None;
        };
        let id = view.context_id;
        self.surface = ActiveSurface::Console;
        Some(id)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.handle_key_at(key, 0);
    }

    pub fn handle_key_at(&mut self, key: KeyEvent, now_ms: u64) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        match self.surface {
            ActiveSurface::Welcome => self.handle_welcome_key(key),
            ActiveSurface::LocalSetupReview(_) => self.handle_setup_review_key(key, now_ms),
            ActiveSurface::Console => self.handle_console_key(key, now_ms),
            ActiveSurface::HumanShell(_) => self.handle_shell_key(key),
            // The ordinary seat owns input after a handoff; the host takes the
            // handoff before it reads another key (`take_handoff`).
            ActiveSurface::RegularContext(_) => {}
        }
    }

    fn handle_welcome_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        // Before connection: keep setup usable, explain shell requires
        // connection, and NEVER spawn or open a local shell.
        if ctrl && key.code == KeyCode::Char('z') {
            self.note(
                "Human shell requires a kernel connection — complete setup or connect first (no local shell is spawned).",
                true,
            );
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

        // When C2 bootstrap reports NeedsSetup on StartHere, open the explicit
        // offline per-step review channel instead of applying silently or
        // inventing kernel trust.
        if action == WelcomeAction::StartHere
            && self
                .welcome
                .bootstrap
                .as_ref()
                .is_some_and(|bs| bs.readiness == BootstrapReadiness::NeedsSetup)
        {
            match self.adapter.plan_local_setup(&request) {
                Ok(plan) => {
                    if let Some(first_step) = plan.steps.into_iter().next() {
                        self.phase = ConsolePhase::LocalWelcome;
                        self.surface = ActiveSurface::LocalSetupReview(LocalSetupReviewState {
                            status: plan.status,
                            current: first_step,
                            choice: StepReviewChoice::Unselected,
                            drawn_at_ms: None,
                            last_key_ms: None,
                            armed: false,
                            last_applied_summary: None,
                        });
                        self.note(
                            "Offline local setup step review: press Tab/Right to select [Apply step] then Enter, or Esc/b to cancel.",
                            false,
                        );
                    } else {
                        self.welcome = self.adapter.welcome_snapshot();
                        self.note("No pending local setup steps remain.", false);
                    }
                }
                Err(err) => {
                    self.note(err.to_string(), true);
                }
            }
            return;
        }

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

    fn handle_setup_review_key(&mut self, key: KeyEvent, now_ms: u64) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        // Before connection: never open or spawn a local host shell.
        if ctrl && key.code == KeyCode::Char('z') {
            self.note(
                "Human shell requires a kernel connection — complete setup and connect first (no local shell is spawned).",
                true,
            );
            return;
        }
        if ctrl || alt {
            return;
        }

        // Cancel / back is always available immediately without applying.
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('b')) {
            self.welcome = self.adapter.welcome_snapshot();
            self.kernel_pin = self.welcome.kernel_pin.clone();
            self.surface = ActiveSurface::Welcome;
            self.phase = ConsolePhase::LocalWelcome;
            self.note("Returned to local welcome without applying this step.", false);
            return;
        }

        let (armed, choice, plan_revision, action) = match &mut self.surface {
            ActiveSurface::LocalSetupReview(review) => {
                if !review.armed {
                    review.last_key_ms = Some(now_ms);
                    self.note(
                        "Local setup step arming… queued keystroke ignored; review target and effect first.",
                        true,
                    );
                    return;
                }
                (
                    review.armed,
                    review.choice,
                    review.current.plan_revision,
                    review.current.action,
                )
            }
            _ => return,
        };
        let _ = armed;

        match key.code {
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                if let ActiveSurface::LocalSetupReview(review) = &mut self.surface {
                    review.choice = StepReviewChoice::ApplyStep;
                }
                self.notice = None;
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                if let ActiveSurface::LocalSetupReview(review) = &mut self.surface {
                    review.choice = StepReviewChoice::CancelBack;
                }
                self.notice = None;
            }
            KeyCode::Enter => match choice {
                StepReviewChoice::Unselected => {
                    self.note(
                        "No Enter carry-through: select [Apply step] with Tab/Right first, or press Esc/b to cancel.",
                        true,
                    );
                }
                StepReviewChoice::CancelBack => {
                    self.welcome = self.adapter.welcome_snapshot();
                    self.kernel_pin = self.welcome.kernel_pin.clone();
                    self.surface = ActiveSurface::Welcome;
                    self.phase = ConsolePhase::LocalWelcome;
                    self.note("Cancelled local setup step without applying.", false);
                }
                StepReviewChoice::ApplyStep => {
                    match self.adapter.apply_local_setup_step(plan_revision, action) {
                        Ok(applied) => {
                            self.welcome = applied.updated_welcome;
                            self.kernel_pin = self.welcome.kernel_pin.clone();
                            self.phase = ConsolePhase::LocalWelcome;
                            if let Some(next_step) = applied.next_step {
                                self.surface = ActiveSurface::LocalSetupReview(
                                    LocalSetupReviewState {
                                        status: applied.updated_status,
                                        current: next_step,
                                        choice: StepReviewChoice::Unselected,
                                        drawn_at_ms: None,
                                        last_key_ms: None,
                                        armed: false,
                                        last_applied_summary: Some(applied.summary),
                                    },
                                );
                                self.notice = None;
                            } else {
                                self.selected_action = WelcomeAction::ALL
                                    .iter()
                                    .position(|a| *a == self.welcome.default_action)
                                    .unwrap_or(0);
                                self.surface = ActiveSurface::Welcome;
                                self.note(
                                    format!(
                                        "Local setup complete ({}). No kernel trust invented; choose Resume or Connect when ready.",
                                        applied.updated_status.readiness.badge()
                                    ),
                                    false,
                                );
                            }
                        }
                        Err(err) => {
                            let is_stale = matches!(err, SetupStepError::Stale { .. });
                            self.welcome = self.adapter.welcome_snapshot();
                            self.kernel_pin = self.welcome.kernel_pin.clone();
                            if let ActiveSurface::LocalSetupReview(review) = &mut self.surface {
                                if let Some(bs) = self.welcome.bootstrap.clone() {
                                    review.status = bs;
                                }
                                review.choice = StepReviewChoice::Unselected;
                                review.armed = false;
                                review.drawn_at_ms = None;
                                review.last_key_ms = Some(now_ms);
                            }
                            if is_stale {
                                self.note(
                                    format!(
                                        "{err} — press [b]/Esc to return to welcome and re-plan."
                                    ),
                                    true,
                                );
                            } else {
                                self.note(err.to_string(), true);
                            }
                        }
                    }
                }
            },
            _ => {
                self.note(
                    "Offline local setup review (distinct from kernel assist [a]): Tab/Right to select [Apply step] + Enter, or Esc/b to cancel.",
                    false,
                );
            }
        }
    }

    fn handle_console_key(&mut self, key: KeyEvent, now_ms: u64) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if ctrl && key.code == KeyCode::Char('z') {
            self.open_human_shell();
            return;
        }

        if ctrl && key.code == KeyCode::Char('c') {
            self.handle_stop();
            return;
        }

        // Quit is Ctrl-D on an empty draft, as in a shell. It decides nothing:
        // a pending proposal stays pending in the kernel.
        if ctrl && key.code == KeyCode::Char('d') {
            if self.draft.is_empty() {
                self.quit = true;
            } else {
                self.note("Ctrl-D quits only when the draft is empty.", false);
            }
            return;
        }

        if ctrl && key.code == KeyCode::Char('r') {
            self.reclaim_held();
            return;
        }

        if self.phase == ConsolePhase::WaitingForOneDecision {
            self.handle_one_shot_key(key, ctrl, alt, now_ms);
            return;
        }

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

    fn handle_one_shot_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool, now_ms: u64) {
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

        // Allow scrolling a long kernel-built action in tiny terminals even while arming.
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let max_scroll = self
                    .proposal_total_detail_lines
                    .saturating_sub(self.proposal_visible_detail_lines);
                self.proposal_scroll = (self.proposal_scroll + 1).min(max_scroll);
                if self.proposal_scroll + self.proposal_visible_detail_lines
                    >= self.proposal_total_detail_lines
                {
                    self.proposal_saw_end = true;
                    self.proposal_truncated_unseen = false;
                }
                return;
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.proposal_scroll = self.proposal_scroll.saturating_sub(1);
                return;
            }
            _ => {}
        }

        // Phase-transition arming guard: keystrokes queued before the proposal
        // was drawn and held quiet never approve or deny, and defer arming.
        if !self.proposal_armed {
            self.proposal_last_key_ms = Some(now_ms);
            self.note(
                "Review arming… queued keystroke ignored; wait a moment then press [a] allow once or [d] deny.",
                true,
            );
            return;
        }

        match key.code {
            KeyCode::Char('a') => {
                if self.proposal_truncated_unseen {
                    self.note(
                        "Action is truncated on this screen — scroll with j/k to inspect the full action before allowing once ([d] deny is always available).",
                        true,
                    );
                    return;
                }
                let _ = self.decide_by_id(&proposal.ask_id, proposal.epoch, OneShotVerdict::AllowOnce);
            }
            KeyCode::Char('d') => {
                let _ = self.decide_by_id(&proposal.ask_id, proposal.epoch, OneShotVerdict::Deny);
            }
            KeyCode::Char('A') | KeyCode::Char('c') | KeyCode::Char('C') => {
                self.note(
                    "Console review is one-shot only ([a] allow once or [d] deny); remember/always options are disabled.",
                    true,
                );
            }
            _ => {
                self.note(
                    "Proposal waiting for decision: [a] allow once, [d] deny, [j/k] scroll, [Ctrl-Z] shell, [Ctrl-C] stop.",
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
                        self.pending_submit = None;
                        self.pending_proposal = None;
                        self.reset_proposal_view_state();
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

        // The adapter has taken the text as soon as it returns `Ok`; a
        // refusal after that point arrives as `SubmitRefused` for this number.
        // The pending submit is recorded before the returned events apply so
        // that an event which shows the turn went on can clear it.
        let seq = self.submit_seq + 1;
        match self.adapter.submit_assisted(&prompt) {
            Ok(events) => {
                self.submit_seq = seq;
                self.pending_submit = Some(PendingSubmit { seq, text: prompt });
                for ev in events {
                    self.apply_event(ev);
                }
            }
            Err(reason) => {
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
