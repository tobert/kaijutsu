//! A [`ConsoleAdapter`] over the kernel's console-assist calls, reached through
//! the client's [`ActorHandle`].
//!
//! The kernel decides everything here: whether the assist is usable, what a
//! proposal's effect is, whether a decision is allowed. This adapter carries
//! the person's intent out and the kernel's answers back, as typed values. It
//! never infers a capability, never retries, never submits or allows on its
//! own, and an unavailable assist stays unavailable: nothing falls back to a
//! shell.
//!
//! # Not blocking the UI
//!
//! [`ConsoleAdapter`] is synchronous and returns [`ConsoleEvent`]s from the
//! call. A network answer cannot be returned from a call that must not wait,
//! so every method that needs the kernel does three things: it records the
//! intent, spawns one task on the runtime that awaits the client call, and
//! returns an empty event list at once. The task puts its answer on a channel.
//! The caller's loop calls [`LiveConsoleAdapter::poll_events`] (or
//! [`pump`]) on its redraw tick; that call only drains the channel with
//! `try_recv`, and sends at most one status request, and only while a turn the
//! person submitted is still running. Nothing on the render or input path
//! awaits.
//!
//! # Handoff
//!
//! A handoff is offered only for the context a decision just made
//! (`created_ctx`), and only after the client reads that context back and finds
//! the label and performer the person was shown, and that it is neither the
//! console nor the assist. The trait's `enter_regular_context` is synchronous,
//! so it cannot read anything: it admits only an id that already passed that
//! check. Time passes between the offer and the person pressing `g`, so the
//! host calls [`LiveConsoleAdapter::verify_handoff`] immediately before it
//! leaves the console, which reads the context back again against the same
//! table. The first message in the collaborator is the ordinary seat's, not
//! this adapter's.
//!
//! # Submits
//!
//! Each [`ConsoleAdapter::submit_assisted`] call takes the next number from a
//! counter the session keeps in step (it counts the same calls). The number
//! rides the spawned call and comes back on a refusal
//! ([`ConsoleEvent::SubmitRefused`]). An answer whose number is not the latest
//! submit's is dropped here and again in the session: a stale answer must not
//! change the assist's capability or restore text.
//!
//! # Assistant text
//!
//! After a submit the kernel accepts, the adapter subscribes to the assist
//! context and emits [`ConsoleEvent::AssistantText`] for model text only; see
//! [`finished_model_text`] for exactly which blocks count. The subscription is
//! dropped when the person stops or submits again (a new epoch).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

use kaijutsu_client::console_assist::{
    Answer, AssistState, Decided, Proposal, ProposalOp as WireOp, ProposalOutcome, Refusal, Stopped, Submitted,
    Unavailable,
};
use kaijutsu_client::{ActorHandle, CallError, ContextInfo, FeedEvent};
use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContextId, Role, Status};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, BootstrapAction, ConsoleAdapter,
    ConsoleEvent, ConsolePhase, DecideError, DeliveryKind, GuidanceReason, HandoffInvite, HomeBootstrapState,
    KernelPinStatus, KeyGuidance, OneShotProposal, OneShotVerdict, ProposalOp, RegularContextView,
    RunOutcome, SetupStepApplied, SetupStepError, ShellSessionState, StoppedReceipt, SubmitFailure, WelcomeAction,
    WelcomeRequest, WelcomeResult, WelcomeSnapshot,
};
use super::state::{ConsoleNotice, ConsoleSession};

/// What the live adapter is told about the console it serves. The labels are
/// display only; the console id scopes every status call and is never a
/// valid handoff destination.
#[derive(Debug, Clone)]
pub struct LiveConsoleConfig {
    pub console: ContextId,
    pub console_label: String,
    pub person_name: String,
    pub kernel_pin: KernelPinStatus,
}

/// How the kernel's refusal reads to the console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalClass {
    /// The assist cannot be used on this connection. The console guides and
    /// stays unassisted.
    Guidance(GuidanceReason),
    /// The call raced the kernel's state (a turn running, an old epoch, an
    /// already decided ask). The assist is still usable; the console re-reads
    /// the kernel's state instead of guessing it.
    Conflict(&'static str),
}

/// Classify a kernel [`Refusal`]. Exhaustive on purpose: a new refusal must
/// be classified here before this crate builds.
pub fn classify_refusal(refusal: Refusal) -> RefusalClass {
    use RefusalClass::{Conflict, Guidance};
    match refusal {
        Refusal::NotUserKey => Guidance(GuidanceReason::NotUserKey { key_role: "not User".to_string() }),
        Refusal::NotOwner => Guidance(GuidanceReason::NotOwner),
        Refusal::NotConfigured => Guidance(GuidanceReason::NotConfigured),
        Refusal::NoModel => Guidance(GuidanceReason::MissingModel),
        Refusal::Busy => Conflict("the assistant is already running a turn"),
        Refusal::Stale => Conflict("the proposal belongs to an earlier request"),
        Refusal::Stopped => Conflict("the assistant was stopped"),
        Refusal::AlreadyDecided => Conflict("the proposal was already decided"),
        Refusal::NotAProposal => Conflict("that is not a pending proposal"),
        Refusal::DigestMismatch => Conflict("the proposal changed since it was shown"),
    }
}

/// The guidance for an assist this client cannot use at all. Fail closed.
pub fn guidance_for_unavailable(unavailable: Unavailable) -> GuidanceReason {
    match unavailable {
        Unavailable::OldKernel => GuidanceReason::OldKernel { detected: None },
        Unavailable::Unknown => GuidanceReason::UnknownProtocol {
            detail: "the kernel's console-assist answer did not decode".to_string(),
        },
    }
}

fn guidance_for_call_error(error: &CallError) -> GuidanceReason {
    GuidanceReason::UnknownProtocol { detail: format!("console-assist call failed: {error}") }
}

pub fn map_outcome(outcome: ProposalOutcome) -> RunOutcome {
    match outcome {
        ProposalOutcome::Done => RunOutcome::Done,
        ProposalOutcome::Failed => RunOutcome::Failed,
        ProposalOutcome::Unknown => RunOutcome::Unknown,
        ProposalOutcome::Denied => RunOutcome::Denied,
    }
}

pub fn map_proposal(proposal: &Proposal) -> OneShotProposal {
    let op = match &proposal.op {
        WireOp::CreateCollaborator { label, template } => {
            ProposalOp::CreateCollaborator { label: label.clone(), template: template.clone() }
        }
    };
    OneShotProposal {
        ask_id: proposal.ask_id.clone(),
        epoch: proposal.epoch,
        op,
        effect: proposal.effect.clone(),
        undo_hint: proposal.undo_hint.clone(),
    }
}

/// What the person was shown about a destination; all the handoff may bind to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Expected {
    context: ContextId,
    label: String,
    template: String,
}

/// Check what the client reads back about `expected.context` against what the
/// person was shown and what a destination must never be.
pub fn check_destination(
    contexts: &[ContextInfo],
    context: ContextId,
    label: &str,
    template: &str,
    console: ContextId,
    assist: Option<ContextId>,
) -> Result<RegularContextView, String> {
    if context == console {
        return Err("the destination is the console itself".to_string());
    }
    if assist == Some(context) {
        return Err("the destination is the console's assistant".to_string());
    }
    let info = contexts
        .iter()
        .find(|info| info.id == context)
        .ok_or_else(|| format!("the kernel does not list context {}", context.short()))?;
    if info.is_console || info.is_root_console {
        return Err("the destination is a console".to_string());
    }
    if info.is_mcp_session {
        return Err("the destination is an MCP session".to_string());
    }
    if info.performed_by_person {
        return Err("the destination is performed by a person, not the collaborator".to_string());
    }
    if info.archived {
        return Err("the destination is archived".to_string());
    }
    if info.label != label {
        return Err(format!("the destination is labeled '{}', not '{label}'", info.label));
    }
    if info.performer.as_deref() != Some(template) {
        return Err(format!(
            "the destination is performed by {:?}, not by '{template}'",
            info.performer
        ));
    }
    Ok(RegularContextView {
        context_id: context,
        label: info.label.clone(),
        performer: template.to_string(),
        is_console: false,
        lines: Vec::new(),
    })
}

/// An answer a spawned task put on the channel.
enum Reply {
    Status(Result<Result<AssistState, Unavailable>, CallError>),
    Submit { seq: u64, result: Result<Result<Answer<Submitted>, Unavailable>, CallError> },
    Decide { ask_id: String, result: Result<Result<Answer<Decided>, Unavailable>, CallError> },
    Stop(Result<Result<Answer<Stopped>, Unavailable>, CallError>),
    Destination { expected: Expected, result: Result<RegularContextView, String> },
    /// Finished model text the assist feed found, by feed generation.
    AssistText { generation: u64, blocks: Vec<String> },
    /// The assist feed gave up, by feed generation.
    AssistFeedEnded { generation: u64, why: String },
}

/// The most characters of one model block this console carries.
const ASSIST_TEXT_MAX_CHARS: usize = 4000;

/// The model text of the assist's current turn that is safe to show, in
/// document order, as `(id, text)`.
///
/// The current turn is everything after the LAST `Role::User` block in the
/// assist context (the submit writes the person's text as one); with no user
/// block nothing counts, so a context read before the submit landed shows
/// nothing rather than an earlier turn. After that block only a block that is
/// all of these counts: `Role::Model`, `BlockKind::Text`, `Status::Done` (not
/// still streaming), not `excluded`, not `ephemeral`, no `tool_name` or
/// `tool_call_id`, and non-blank. A tool call (which carries the proposal's
/// input), a tool result, thinking, drift, and every user, system and tool
/// block are dropped.
pub fn finished_model_text(blocks: &[BlockSnapshot]) -> Vec<(BlockId, String)> {
    let Some(turn_start) = blocks.iter().rposition(|b| b.role == Role::User) else {
        return Vec::new();
    };
    blocks[turn_start + 1..]
        .iter()
        .filter(|b| {
            b.role == Role::Model
                && b.kind == BlockKind::Text
                && b.status == Status::Done
                && !b.excluded
                && !b.ephemeral
                && b.tool_name.is_none()
                && b.tool_call_id.is_none()
                && !b.content.trim().is_empty()
        })
        .map(|b| (b.id, b.content.chars().take(ASSIST_TEXT_MAX_CHARS).collect()))
        .collect()
}

fn refusal_reason(refusal: Refusal) -> String {
    match classify_refusal(refusal) {
        RefusalClass::Guidance(reason) => reason.guidance_line(),
        RefusalClass::Conflict(why) => why.to_string(),
    }
}

/// The assist subscription of one submit: read the assist context, then send
/// the model text that has finished, once per block, as the feed changes.
async fn follow_assist(actor: ActorHandle, assist: ContextId, generation: u64, reply_to: Sender<Reply>) {
    let end = |why: String| {
        let _ = reply_to.send(Reply::AssistFeedEnded { generation, why });
    };
    let (mut mirror, mut feed) = match actor.hydrate_context(assist).await {
        Ok(pair) => pair,
        Err(error) => return end(format!("could not read the assistant's context: {error}")),
    };
    let mut sent: HashSet<BlockId> = HashSet::new();
    let mut flush = |mirror: &kaijutsu_client::ContextMirror| {
        let fresh: Vec<String> = finished_model_text(mirror.blocks())
            .into_iter()
            .filter(|(id, _)| sent.insert(*id))
            .map(|(_, text)| text)
            .collect();
        if !fresh.is_empty() {
            let _ = reply_to.send(Reply::AssistText { generation, blocks: fresh });
        }
    };
    flush(&mirror);
    while let Some(event) = feed.recv().await {
        let needs_snapshot = match event {
            FeedEvent::Changed(delivery) => mirror.receive(delivery).is_err(),
            FeedEvent::Resubscribed => {
                mirror.begin_rehydrate();
                true
            }
            FeedEvent::Terminated { .. } => return end("the assistant's feed ended".to_string()),
        };
        if needs_snapshot {
            match actor.fetch_context_snapshot(assist).await {
                Ok((blocks, version)) => {
                    if let Err(error) = mirror.apply_snapshot(blocks, version) {
                        return end(format!("could not refresh the assistant's context: {error}"));
                    }
                }
                Err(error) => return end(format!("could not refresh the assistant's context: {error}")),
            }
        }
        flush(&mirror);
    }
}

/// What one [`LiveConsoleAdapter::poll_events`] call produced.
#[derive(Debug, Default)]
pub struct Polled {
    pub events: Vec<ConsoleEvent>,
    /// Refusals and failures the person should read; the session has no
    /// event for them.
    pub notices: Vec<ConsoleNotice>,
}

pub struct LiveConsoleAdapter {
    actor: ActorHandle,
    runtime: Handle,
    config: LiveConsoleConfig,
    replies: Receiver<Reply>,
    reply_to: Sender<Reply>,
    /// The model the kernel last named, for the capability of a later resync.
    model: String,
    /// A turn the person submitted may still be running: poll the status.
    status_armed: bool,
    status_in_flight: bool,
    /// A decision for this ask is on its way; a second key press is refused.
    decide_in_flight: HashSet<String>,
    /// Proposals already raised or settled, so a repeated status read adds no event.
    raised: HashSet<String>,
    settled: HashSet<String>,
    stopped_epochs: HashSet<u64>,
    /// Lowest epoch whose proposals this console accepts: the last submit's.
    min_epoch: u64,
    assist: Option<ContextId>,
    /// What each raised proposal asked for, by ask id.
    shown: HashMap<String, (String, String)>,
    /// Destinations a decision made and the client then read back correctly.
    verified: HashMap<ContextId, RegularContextView>,
    active: Option<ContextId>,
    /// Submits accepted so far; the session counts the same calls.
    submit_seq: u64,
    /// The assist subscription of the latest submit and its generation. A
    /// reply from an older generation is ignored.
    feed_generation: u64,
    feed: Option<JoinHandle<()>>,
}

impl LiveConsoleAdapter {
    pub fn new(actor: ActorHandle, runtime: Handle, config: LiveConsoleConfig) -> Self {
        let (reply_to, replies) = channel();
        Self {
            actor,
            runtime,
            config,
            replies,
            reply_to,
            model: String::new(),
            status_armed: false,
            status_in_flight: false,
            decide_in_flight: HashSet::new(),
            raised: HashSet::new(),
            settled: HashSet::new(),
            stopped_epochs: HashSet::new(),
            min_epoch: 0,
            assist: None,
            shown: HashMap::new(),
            verified: HashMap::new(),
            active: None,
            submit_seq: 0,
            feed_generation: 0,
            feed: None,
        }
    }

    /// Read the kernel's console-assist state once, at startup, as the session's
    /// first authenticated snapshot. An unavailable assist is a snapshot with an
    /// [`AssistCapability::Unavailable`], never an error to retry around.
    pub async fn authenticate(&mut self) -> AuthenticatedConsoleState {
        let answer = self.actor.console_assist_status(self.config.console).await;
        let state = match answer {
            Ok(Ok(state)) => state,
            Ok(Err(unavailable)) => return self.unavailable_state(guidance_for_unavailable(unavailable)),
            Err(error) => return self.unavailable_state(guidance_for_call_error(&error)),
        };
        self.snapshot(state)
    }

    fn unavailable_state(&self, reason: GuidanceReason) -> AuthenticatedConsoleState {
        AuthenticatedConsoleState {
            console_label: self.config.console_label.clone(),
            person_name: self.config.person_name.clone(),
            kernel_pin: self.config.kernel_pin.clone(),
            capability: AssistCapability::Unavailable(reason),
            phase: ConsolePhase::ConnectedUnassisted,
            epoch: 0,
            pending_proposal: None,
            last_outcome: None,
            handoff: None,
            greeting: None,
        }
    }

    /// A full snapshot from one kernel state.
    fn snapshot(&mut self, state: AssistState) -> AuthenticatedConsoleState {
        let mut pending_proposal = None;
        let mut last_outcome = None;
        let mut epoch = 0;
        let phase = match &state {
            AssistState::Unavailable(refusal) => {
                let reason = match classify_refusal(*refusal) {
                    RefusalClass::Guidance(reason) => reason,
                    RefusalClass::Conflict(why) => GuidanceReason::UnknownProtocol {
                        detail: format!("the kernel reported {why} as the assist state"),
                    },
                };
                return self.unavailable_state(reason);
            }
            AssistState::Idle { model } => {
                self.model = model.clone();
                ConsolePhase::AssistedIdle
            }
            AssistState::Responding { model, epoch: e } => {
                self.model = model.clone();
                epoch = *e;
                ConsolePhase::Responding
            }
            AssistState::AwaitingDecision(proposal) => {
                epoch = proposal.epoch;
                self.remember(proposal);
                pending_proposal = Some(map_proposal(proposal));
                ConsolePhase::WaitingForOneDecision
            }
            AssistState::Result(result) => {
                self.settled.insert(result.ask_id.clone());
                last_outcome = Some(result_outcome(&result.ask_id, result.outcome, &result.detail));
                ConsolePhase::AssistedIdle
            }
            AssistState::Stopped { epoch: e } => {
                epoch = *e;
                ConsolePhase::Stopped
            }
        };
        AuthenticatedConsoleState {
            console_label: self.config.console_label.clone(),
            person_name: self.config.person_name.clone(),
            kernel_pin: self.config.kernel_pin.clone(),
            capability: AssistCapability::Ready {
                stance_label: "console assist".to_string(),
                provider: "kernel".to_string(),
                model: self.model.clone(),
                effort: None,
            },
            phase,
            epoch,
            pending_proposal,
            last_outcome,
            handoff: None,
            greeting: None,
        }
    }

    fn remember(&mut self, proposal: &Proposal) {
        let WireOp::CreateCollaborator { label, template } = &proposal.op;
        self.shown.insert(proposal.ask_id.clone(), (label.clone(), template.clone()));
    }

    /// Drain finished calls into events. Never awaits and never blocks. Sends
    /// at most one status request, and only while a submitted turn is running.
    pub fn poll_events(&mut self) -> Polled {
        let mut out = Polled::default();
        loop {
            match self.replies.try_recv() {
                Ok(reply) => self.fold(reply, &mut out),
                Err(TryRecvError::Empty) => break,
                // The adapter owns a sender, so the channel cannot disconnect.
                Err(TryRecvError::Disconnected) => unreachable!("the adapter holds the sender"),
            }
        }
        if self.status_armed && !self.status_in_flight {
            self.status_in_flight = true;
            let actor = self.actor.clone();
            let console = self.config.console;
            let reply_to = self.reply_to.clone();
            self.runtime.spawn(async move {
                let _ = reply_to.send(Reply::Status(actor.console_assist_status(console).await));
            });
        }
        out
    }

    fn warn(out: &mut Polled, text: impl Into<String>) {
        out.notices.push(ConsoleNotice { text: text.into(), is_warning: true });
    }

    /// Re-read the kernel's state instead of guessing it after a refusal.
    fn resync(&mut self) {
        self.status_armed = true;
    }

    fn fold(&mut self, reply: Reply, out: &mut Polled) {
        match reply {
            Reply::Status(answer) => {
                self.status_in_flight = false;
                match answer {
                    Ok(Ok(state)) => self.fold_status(state, out),
                    Ok(Err(unavailable)) => {
                        self.status_armed = false;
                        let state = self.unavailable_state(guidance_for_unavailable(unavailable));
                        out.events.push(ConsoleEvent::KernelState(state));
                    }
                    Err(error) => {
                        self.status_armed = false;
                        let state = self.unavailable_state(guidance_for_call_error(&error));
                        out.events.push(ConsoleEvent::KernelState(state));
                    }
                }
            }
            Reply::Submit { seq, result } => {
                // An answer for an older submit (the person stopped and asked
                // again) must change nothing: not the epoch, not the capability.
                if seq != self.submit_seq {
                    return;
                }
                let refuse = |kind, reason: String| ConsoleEvent::SubmitRefused(SubmitFailure { seq, kind, reason });
                match result {
                    Ok(Ok(Answer::Done(Submitted { assist_ctx, epoch }))) => {
                        self.assist = Some(assist_ctx);
                        self.min_epoch = epoch;
                        self.status_armed = true;
                        self.start_assist_feed(assist_ctx);
                    }
                    Ok(Ok(Answer::Refused(refusal))) => {
                        out.events.push(refuse(DeliveryKind::Refused, refusal_reason(refusal)));
                        match classify_refusal(refusal) {
                            RefusalClass::Guidance(reason) => {
                                let state = self.unavailable_state(reason);
                                out.events.push(ConsoleEvent::KernelState(state));
                            }
                            // The kernel's state moved; read it instead of guessing.
                            RefusalClass::Conflict(_) => self.resync(),
                        }
                    }
                    Ok(Err(unavailable)) => {
                        out.events.push(refuse(DeliveryKind::Refused, "this kernel cannot run console assist".to_string()));
                        let state = self.unavailable_state(guidance_for_unavailable(unavailable));
                        out.events.push(ConsoleEvent::KernelState(state));
                    }
                    Err(error) => {
                        // Transport failed: the kernel may have taken it. Read
                        // its state; do not treat the text as unsent.
                        out.events.push(refuse(DeliveryKind::Unknown, error.to_string()));
                        self.resync();
                    }
                }
            }
            Reply::Decide { ask_id, result } => {
                self.decide_in_flight.remove(&ask_id);
                match result {
                    Ok(Ok(Answer::Done(decided))) => self.fold_decided(decided, out),
                    Ok(Ok(Answer::Refused(refusal))) => self.fold_refusal(refusal, "decision", out),
                    Ok(Err(unavailable)) => {
                        let state = self.unavailable_state(guidance_for_unavailable(unavailable));
                        out.events.push(ConsoleEvent::KernelState(state));
                    }
                    Err(error) => {
                        Self::warn(out, format!("The decision may not have reached the kernel ({error}); nothing was assumed. Read the state again."));
                        self.resync();
                    }
                }
            }
            Reply::Stop(answer) => match answer {
                Ok(Ok(Answer::Done(stopped))) => {
                    self.stopped_epochs.insert(stopped.epoch);
                    let summary = if stopped.turn_cancelled {
                        "Assistant stopped; its running turn was cancelled."
                    } else {
                        "Assistant stopped."
                    };
                    out.events.push(ConsoleEvent::TurnStopped(ActionOutcome::Stopped {
                        receipt: StoppedReceipt {
                            epoch: stopped.epoch,
                            abandoned_ask_ids: stopped.abandoned_ask_ids,
                            turn_cancelled: stopped.turn_cancelled,
                        },
                        summary: summary.to_string(),
                    }));
                    self.status_armed = false;
                }
                Ok(Ok(Answer::Refused(refusal))) => self.fold_refusal(refusal, "stop", out),
                Ok(Err(unavailable)) => {
                    let state = self.unavailable_state(guidance_for_unavailable(unavailable));
                    out.events.push(ConsoleEvent::KernelState(state));
                }
                Err(error) => Self::warn(out, format!("Stop may not have reached the kernel ({error}).")),
            },
            Reply::Destination { expected, result } => match result {
                Ok(view) => {
                    let invite = HandoffInvite {
                        context_id: expected.context,
                        context_label: expected.label.clone(),
                        character_name: expected.template.clone(),
                        summary: format!("'{}' performed by '{}' is ready", expected.label, expected.template),
                    };
                    self.verified.insert(expected.context, view);
                    out.events.push(ConsoleEvent::HandoffOffered(invite));
                }
                Err(why) => Self::warn(
                    out,
                    format!("Not offering '{}': the kernel's context did not match what was proposed ({why}).", expected.label),
                ),
            },
            Reply::AssistText { generation, blocks } => {
                if generation == self.feed_generation {
                    out.events.extend(blocks.into_iter().map(ConsoleEvent::AssistantText));
                }
            }
            Reply::AssistFeedEnded { generation, why } => {
                if generation == self.feed_generation {
                    Self::warn(out, format!("The assistant's text feed ended ({why}); model text may be missing."));
                }
            }
        }
    }

    fn fold_refusal(&mut self, refusal: Refusal, what: &str, out: &mut Polled) {
        match classify_refusal(refusal) {
            RefusalClass::Guidance(reason) => {
                let state = self.unavailable_state(reason);
                out.events.push(ConsoleEvent::KernelState(state));
            }
            RefusalClass::Conflict(why) => {
                Self::warn(out, format!("Kernel refused the {what}: {why}."));
                self.resync();
            }
        }
    }

    fn fold_status(&mut self, state: AssistState, out: &mut Polled) {
        match state {
            AssistState::Responding { model, .. } => self.model = model,
            AssistState::Idle { ref model } => {
                self.model = model.clone();
                self.status_armed = false;
                out.events.push(ConsoleEvent::TurnCompleted);
            }
            AssistState::AwaitingDecision(proposal) => {
                self.status_armed = false;
                if proposal.epoch >= self.min_epoch && self.raised.insert(proposal.ask_id.clone()) {
                    self.remember(&proposal);
                    out.events.push(ConsoleEvent::ProposalRaised(map_proposal(&proposal)));
                } else if proposal.epoch >= self.min_epoch && !self.settled.contains(&proposal.ask_id) {
                    // Read back after a refusal: the kernel still waits on this
                    // proposal, so show it again with a fresh arming hold.
                    self.remember(&proposal);
                    let snapshot = self.snapshot(AssistState::AwaitingDecision(proposal));
                    out.events.push(ConsoleEvent::KernelState(snapshot));
                }
            }
            AssistState::Result(result) => {
                self.status_armed = false;
                if self.settled.insert(result.ask_id.clone()) {
                    out.events.push(ConsoleEvent::ActionSettled(result_outcome(
                        &result.ask_id,
                        result.outcome,
                        &result.detail,
                    )));
                }
            }
            AssistState::Stopped { epoch } => {
                self.status_armed = false;
                if self.stopped_epochs.insert(epoch) {
                    out.events.push(ConsoleEvent::TurnStopped(ActionOutcome::Stopped {
                        receipt: StoppedReceipt { epoch, abandoned_ask_ids: Vec::new(), turn_cancelled: false },
                        summary: "Assistant was stopped.".to_string(),
                    }));
                }
            }
            AssistState::Unavailable(refusal) => {
                self.status_armed = false;
                self.fold_refusal(refusal, "status read", out);
            }
        }
    }

    fn fold_decided(&mut self, decided: Decided, out: &mut Polled) {
        self.settled.insert(decided.ask_id.clone());
        let outcome = if decided.allowed {
            result_outcome(&decided.ask_id, decided.outcome, &decided.detail)
        } else {
            ActionOutcome::Denied { ask_id: decided.ask_id.clone(), summary: decided.detail.clone() }
        };
        out.events.push(ConsoleEvent::ActionSettled(outcome));
        // A handoff is only ever for the context this allowed decision made.
        let (true, ProposalOutcome::Done, Some(created)) = (decided.allowed, decided.outcome, decided.created_ctx) else {
            return;
        };
        let Some((label, template)) = self.shown.get(&decided.ask_id).cloned() else {
            Self::warn(out, "A context was made for a proposal this console never showed; not offering it.");
            return;
        };
        let expected = Expected { context: created, label, template };
        let actor = self.actor.clone();
        let console = self.config.console;
        let assist = self.assist;
        let reply_to = self.reply_to.clone();
        self.runtime.spawn(async move {
            let result = match actor.list_contexts().await {
                Ok(contexts) => check_destination(&contexts, expected.context, &expected.label, &expected.template, console, assist),
                Err(error) => Err(format!("could not read the context back: {error}")),
            };
            let _ = reply_to.send(Reply::Destination { expected, result });
        });
    }

    /// Drop the assist subscription: the person stopped, or a new epoch begins.
    /// Anything it already queued is ignored by generation.
    fn stop_assist_feed(&mut self) {
        self.feed_generation += 1;
        if let Some(feed) = self.feed.take() {
            feed.abort();
            if let Some(assist) = self.assist {
                self.actor.unsubscribe_context(assist);
            }
        }
    }

    fn start_assist_feed(&mut self, assist: ContextId) {
        self.stop_assist_feed();
        let generation = self.feed_generation;
        let actor = self.actor.clone();
        let reply_to = self.reply_to.clone();
        self.feed = Some(self.runtime.spawn(follow_assist(actor, assist, generation, reply_to)));
    }

    /// Read the destination back once more, immediately before the host leaves
    /// the console for it. It must be a destination a decision made and this
    /// adapter verified (the table, not the id the key press carried), and the
    /// kernel must still list it with the label and performer the person was
    /// shown, not archived and not the console or the assist.
    pub async fn verify_handoff(&self, context: ContextId) -> Result<ContextInfo, String> {
        let view = self
            .verified
            .get(&context)
            .ok_or("that context is not one a decision made and the console verified")?;
        if self.active != Some(context) {
            return Err("that context is not the one the console entered".to_string());
        }
        let contexts = self.actor.list_contexts().await.map_err(|e| format!("could not read the context back: {e}"))?;
        check_destination(&contexts, context, &view.label, &view.performer, self.config.console, self.assist)?;
        contexts.into_iter().find(|info| info.id == context).ok_or_else(|| "the context disappeared".to_string())
    }

    pub fn active_destination(&self) -> Option<ContextId> {
        self.active
    }
}

fn result_outcome(ask_id: &str, outcome: ProposalOutcome, detail: &str) -> ActionOutcome {
    match outcome {
        ProposalOutcome::Denied => ActionOutcome::Denied { ask_id: ask_id.to_string(), summary: detail.to_string() },
        other => ActionOutcome::Result { ask_id: ask_id.to_string(), outcome: map_outcome(other), detail: detail.to_string() },
    }
}

/// Fold what finished into the session. The driver calls this on its redraw
/// tick; it never waits.
pub fn pump(session: &mut ConsoleSession<LiveConsoleAdapter>) {
    let polled = session.adapter.poll_events();
    for event in polled.events {
        session.apply_event(event);
    }
    if let Some(notice) = polled.notices.into_iter().last() {
        session.notice = Some(notice);
    }
}

impl ConsoleAdapter for LiveConsoleAdapter {
    fn welcome_snapshot(&self) -> WelcomeSnapshot {
        // Already connected: there is no local welcome to show, and this
        // adapter never authenticates from it.
        WelcomeSnapshot {
            home_state: HomeBootstrapState::Empty,
            default_action: WelcomeAction::Connect,
            can_resume: false,
            connect_host: String::new(),
            connect_port: 0,
            identities: Vec::new(),
            key_guidance: KeyGuidance::default(),
            kernel_pin: self.config.kernel_pin.clone(),
            models: Vec::new(),
            warnings: Vec::new(),
            bootstrap: None,
        }
    }

    fn apply_welcome(&mut self, _request: WelcomeRequest) -> WelcomeResult {
        WelcomeResult::StayLocal { reason: GuidanceReason::NotConnected, updated: self.welcome_snapshot() }
    }

    fn apply_local_setup_step(
        &mut self,
        _plan_revision: u64,
        _action: BootstrapAction,
    ) -> Result<SetupStepApplied, SetupStepError> {
        Err(SetupStepError::Other("the live console adapter applies no local setup".to_string()))
    }

    fn submit_assisted(&mut self, text: &str) -> Result<Vec<ConsoleEvent>, GuidanceReason> {
        // The session runs one submit at a time; a new one is a new epoch, so
        // the last turn's text feed ends here.
        self.submit_seq += 1;
        let seq = self.submit_seq;
        self.stop_assist_feed();
        let actor = self.actor.clone();
        let console = self.config.console;
        let reply_to = self.reply_to.clone();
        let text = text.to_string();
        self.runtime.spawn(async move {
            let _ = reply_to.send(Reply::Submit { seq, result: actor.console_assist_submit(console, text).await });
        });
        Ok(Vec::new())
    }

    fn decide_one_shot(
        &mut self,
        ask_id: &str,
        _epoch: u64,
        verdict: OneShotVerdict,
    ) -> Result<Vec<ConsoleEvent>, DecideError> {
        // The wire call carries the ask id; the kernel owns the epoch check.
        if !self.decide_in_flight.insert(ask_id.to_string()) {
            return Err(DecideError::Other("a decision for this proposal is already on its way".to_string()));
        }
        let actor = self.actor.clone();
        let reply_to = self.reply_to.clone();
        let ask = ask_id.to_string();
        let allow = matches!(verdict, OneShotVerdict::AllowOnce);
        self.runtime.spawn(async move {
            let result = actor.console_assist_decide(ask.clone(), allow).await;
            let _ = reply_to.send(Reply::Decide { ask_id: ask, result });
        });
        Ok(Vec::new())
    }

    fn stop_assisted(&mut self) -> Result<Vec<ConsoleEvent>, String> {
        self.stop_assist_feed();
        let actor = self.actor.clone();
        let console = self.config.console;
        let reply_to = self.reply_to.clone();
        self.runtime.spawn(async move {
            let _ = reply_to.send(Reply::Stop(actor.console_assist_stop(console).await));
        });
        Ok(Vec::new())
    }

    fn open_human_shell(&mut self) -> Result<ShellSessionState, String> {
        Err("the live console adapter does not open the human shell".to_string())
    }

    fn run_human_shell(&mut self, _command: &str) -> Result<ShellSessionState, String> {
        Err("the live console adapter does not run shell commands".to_string())
    }

    fn close_human_shell(&mut self) {}

    fn enter_regular_context(&mut self, context_id: ContextId) -> Result<RegularContextView, String> {
        if context_id == self.config.console || self.assist == Some(context_id) {
            return Err("that is the console or its assistant, not a collaborator".to_string());
        }
        let Some(view) = self.verified.get(&context_id).cloned() else {
            return Err("that context was not made by a decision and read back; refusing to enter it".to_string());
        };
        self.active = Some(context_id);
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kernel refusal, listed here so a new one cannot be added to the
    /// client without a decision about how the console treats it.
    const EVERY_REFUSAL: [Refusal; 10] = [
        Refusal::NotUserKey,
        Refusal::NotOwner,
        Refusal::NotConfigured,
        Refusal::NoModel,
        Refusal::Busy,
        Refusal::Stale,
        Refusal::Stopped,
        Refusal::AlreadyDecided,
        Refusal::NotAProposal,
        Refusal::DigestMismatch,
    ];

    #[test]
    fn capability_refusals_become_their_own_guidance_and_conflicts_do_not() {
        for refusal in EVERY_REFUSAL {
            let class = classify_refusal(refusal);
            let expected = match refusal {
                Refusal::NotUserKey => Some(GuidanceReason::NotUserKey { key_role: "not User".into() }),
                Refusal::NotOwner => Some(GuidanceReason::NotOwner),
                Refusal::NotConfigured => Some(GuidanceReason::NotConfigured),
                Refusal::NoModel => Some(GuidanceReason::MissingModel),
                Refusal::Busy
                | Refusal::Stale
                | Refusal::Stopped
                | Refusal::AlreadyDecided
                | Refusal::NotAProposal
                | Refusal::DigestMismatch => None,
            };
            match (class, expected) {
                (RefusalClass::Guidance(got), Some(want)) => assert_eq!(got, want, "{refusal:?}"),
                (RefusalClass::Conflict(_), None) => {}
                (got, want) => panic!("{refusal:?}: classified {got:?}, expected guidance {want:?}"),
            }
        }
    }

    #[test]
    fn an_unavailable_assist_is_guidance_never_a_shell() {
        assert_eq!(guidance_for_unavailable(Unavailable::OldKernel), GuidanceReason::OldKernel { detected: None });
        assert!(matches!(guidance_for_unavailable(Unavailable::Unknown), GuidanceReason::UnknownProtocol { .. }));
    }

    fn block(seq: u64, kind: BlockKind, role: Role) -> kaijutsu_types::BlockSnapshotBuilder {
        let id = BlockId::new(ContextId::new(), kaijutsu_types::PrincipalId::new(), seq);
        kaijutsu_types::BlockSnapshotBuilder::new(id, kind).role(role).status(Status::Done)
    }

    /// Everything that is not one finished model text block of the current
    /// turn is dropped: the guard each filter line is, named by its block.
    #[test]
    fn only_finished_unexcluded_model_text_after_the_last_user_block_is_shown() {
        let mut ephemeral = block(9, BlockKind::Text, Role::Model).content("EPHEMERAL").build();
        ephemeral.ephemeral = true;
        let blocks = vec![
            block(1, BlockKind::Text, Role::User).content("an earlier request").build(),
            block(2, BlockKind::Text, Role::Model).content("STALE-EARLIER-TURN").build(),
            block(3, BlockKind::Text, Role::User).content("the current request").build(),
            block(4, BlockKind::Text, Role::Model).content("SHOWN-ONE").build(),
            block(5, BlockKind::Text, Role::Model).status(Status::Running).content("PENDING-STREAMING").build(),
            block(6, BlockKind::Text, Role::Model).excluded(true).content("EXCLUDED").build(),
            block(7, BlockKind::ToolCall, Role::Model).tool_name("propose").tool_input("TOOL-INPUT-MARKER").content("TOOL-CALL-CONTENT").build(),
            block(8, BlockKind::ToolResult, Role::Tool).content("TOOL-RESULT").build(),
            ephemeral,
            block(10, BlockKind::Thinking, Role::Model).content("THINKING").build(),
            block(11, BlockKind::Drift, Role::Model).content("DRIFT").build(),
            block(12, BlockKind::Text, Role::System).content("SYSTEM").build(),
            block(13, BlockKind::Text, Role::Tool).content("TOOL-ROLE").build(),
            block(14, BlockKind::Text, Role::Model).tool_name("done").content("TEXT-WITH-TOOL-NAME").build(),
            block(15, BlockKind::Text, Role::Model).content("   \n ").build(),
            block(16, BlockKind::Text, Role::Model).content("SHOWN-TWO").build(),
        ];
        let shown: Vec<String> = finished_model_text(&blocks).into_iter().map(|(_, text)| text).collect();
        assert_eq!(shown, vec!["SHOWN-ONE".to_string(), "SHOWN-TWO".to_string()]);
    }

    #[test]
    fn no_user_block_means_no_turn_and_nothing_is_shown() {
        let blocks = vec![block(1, BlockKind::Text, Role::Model).content("NO-TURN-YET").build()];
        assert!(finished_model_text(&blocks).is_empty());
    }

    #[test]
    fn a_long_block_is_cut_at_the_character_cap() {
        let blocks = vec![
            block(1, BlockKind::Text, Role::User).content("q").build(),
            block(2, BlockKind::Text, Role::Model).content("x".repeat(ASSIST_TEXT_MAX_CHARS + 50)).build(),
        ];
        assert_eq!(finished_model_text(&blocks)[0].1.chars().count(), ASSIST_TEXT_MAX_CHARS);
    }

    #[test]
    fn outcomes_map_one_to_one() {
        assert_eq!(map_outcome(ProposalOutcome::Done), RunOutcome::Done);
        assert_eq!(map_outcome(ProposalOutcome::Failed), RunOutcome::Failed);
        assert_eq!(map_outcome(ProposalOutcome::Unknown), RunOutcome::Unknown);
        assert_eq!(map_outcome(ProposalOutcome::Denied), RunOutcome::Denied);
    }
}
