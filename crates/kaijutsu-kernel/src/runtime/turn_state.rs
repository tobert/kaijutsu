//! Context turn locks, cached conversations, and turn-scoped interrupts.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use kaijutsu_types::{BlockId, ContextId, PrincipalId, SessionId, TurnId};
use crate::ConversationMailbox;
use crate::kj::yield_intent::YieldIntent;
use super::interrupt::ContextInterruptState;

struct ActiveTurn {
    began: std::time::Instant,
    interrupt: Arc<ContextInterruptState>,
    /// Who asked for the turn; `None` until startup is queued
    /// (`TurnLease::set_origin`).
    origin: Option<crate::flows::TurnOrigin>,
    /// Only the lease that closed the mailbox may collect completions until
    /// it unregisters. A queued turn has no such claim.
    closing: Option<Vec<LiveInput>>,
}

type ActiveTurns = HashMap<ContextId, std::collections::BTreeMap<TurnId, ActiveTurn>>;

/// A rotation the running turn defers to the turn's end.
///
/// `kj context rotate` inside a context's own turn creates the successor and
/// leaves the predecessor live: the turn gets one signoff inference, and its
/// end runs the predecessor's `archive` lifecycle, archives it, and moves its
/// label, ring seat, and handoff pointer to the successor
/// (`docs/contexts.md`, "Rotation, handoffs, and archive"). The lease owns
/// the record, so a turn that ends without settling one reports it to the
/// kernel to abandon instead of refusing a later rotation.
#[derive(Clone, Debug)]
pub(crate) struct PendingRotation {
    pub predecessor: ContextId,
    pub successor: ContextId,
    /// The predecessor's display name, for messages.
    pub name: String,
    /// Who asked for the rotation; the archive lifecycle runs as this caller.
    pub principal: PrincipalId,
    pub actor: PrincipalId,
    pub reviewer: Option<PrincipalId>,
    pub session: SessionId,
    /// When true, start one autonomous turn on the successor right after
    /// the rotation commits (`kj context rotate --continue`).
    pub continue_successor: bool,
}

/// A rotation's claim on its predecessor before anything is created or
/// detached.
///
/// `kj context rotate` takes it after authority and before its first side
/// effect, so a second rotation is refused while the first still prepares and
/// every early return releases the slot. The immediate path holds it through
/// the commit; a deferred rotation hands it to the turn whose end settles it
/// ([`Self::defer_to`]).
#[must_use = "a rotation reservation releases its slot when dropped"]
pub(crate) struct RotationReservation {
    rotations: Arc<parking_lot::Mutex<Rotations>>,
    context: ContextId,
    held: bool,
}

impl RotationReservation {
    /// Record the rotation the turn at the context's conversation lock will
    /// settle, handing the slot to that turn.
    ///
    /// The reservation is the only holder of the context's slot, so replacing
    /// it is atomic under the registry lock.
    pub(crate) fn defer_to(mut self, turn: TurnId, rotation: PendingRotation) {
        let mut rotations = self.rotations.lock();
        rotations.insert(self.context, (Some(turn), RotationState::Pending(rotation)));
        self.held = false;
    }
}

impl Drop for RotationReservation {
    fn drop(&mut self) {
        if self.held {
            self.rotations.lock().remove(&self.context);
        }
    }
}

type Rotations = HashMap<ContextId, (Option<TurnId>, RotationState)>;

/// What the registry holds for a context with a rotation under way.
///
/// `Reserved` is a rotation that has not yet created its successor; `Pending`
/// is one a turn's end settles; `Settling` keeps the entry while that end
/// archives, so a second rotation started in any window refuses instead of
/// creating a successor nobody takes over from.
enum RotationState {
    Reserved,
    Pending(PendingRotation),
    Settling(Vec<LiveInput>),
}

/// Keeps a settlement's slot in the registry until the settlement ends, so a
/// second rotation refuses while the first archives and commits — including
/// through a panic, which an unowned entry would otherwise leave behind
/// forever.
pub(crate) struct RotationSettlement {
    rotations: Arc<parking_lot::Mutex<Rotations>>,
    context: ContextId,
    held: bool,
}

impl RotationSettlement {
    /// A completion either joins this queue or finds the fence gone and
    /// checks idle admission itself. Never run admission under the registry lock.
    pub(super) fn release(mut self) -> Vec<LiveInput> {
        self.held = false;
        let Some((_, RotationState::Settling(inputs))) = self.rotations.lock().remove(&self.context) else {
            unreachable!("the settlement owns its rotation slot")
        };
        inputs
    }
}

impl Drop for RotationSettlement {
    fn drop(&mut self) {
        if self.held { self.rotations.lock().remove(&self.context); }
    }
}

/// How a running turn answered a rotation's request for a signoff call.
pub(crate) enum SignoffAsk {
    /// The turn holding the context's conversation lock took the request: it
    /// takes one more inference, offering only `done`, and its end settles
    /// the rotation.
    Taken,
    /// No turn holds the lock, so the caller takes the immediate path under
    /// the reservation it still holds.
    Idle(RotationReservation),
    /// A yield already won the turn. Do not archive under its pending settlement.
    Finishing(RotationReservation),
}

/// Retaining an assignment must not synthesize an autonomous `ended` report.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Disposition {
    #[default]
    Ordinary,
    Retained,
    Wake,
    Report(crate::rc::DoneReport),
}

/// Input that arrived while a turn runs, which that turn has not yet
/// delivered to its model. The block is already durable; `wake` says what
/// the input asks of the turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveInput {
    pub block: BlockId,
    pub wake: Wake,
}

/// Whether live input earns the turn another inference when it arrives
/// during the final one, and what starts after the turn if it was never
/// delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    /// A player's submit continues the turn, and starts the next turn.
    Submit { principal: PrincipalId, session: SessionId },
    /// A completion notice continues the turn when its notice allows an
    /// automatic resume; after the turn, its continuation policy decides.
    Completion { source: super::completion_notice::Source, resume_allowed: bool },
    /// A drift arrival rides any delivery but never extends or starts a
    /// turn, just as a drift into an idle context starts none.
    Drift,
    /// An image a tool attached during the turn (`ImageStore::attach`). It
    /// joins the request after the tool's round, behind the round's results,
    /// and like a drift never extends or starts a turn.
    Attachment,
    /// A ping from another context (`kj ping`). Continues a running turn, or
    /// starts one follow-up turn if undelivered when the turn finishes.
    Ping { principal: PrincipalId },
}

impl Wake {
    pub(crate) fn continues_turn(&self) -> bool {
        match self {
            Self::Submit { .. } | Self::Ping { .. } => true,
            Self::Completion { resume_allowed, .. } => *resume_allowed,
            Self::Drift | Self::Attachment => false,
        }
    }
}

/// The running turn's door for new input. The turn holding a context's
/// conversation lock opens it and closes it before releasing the lock.
struct Ingress {
    turn: TurnId,
    yielded: bool,
    opening: Option<BlockId>,
    interrupt: Arc<ContextInterruptState>,
    /// Undelivered input, oldest first. Each keeps its own wake.
    pending: Vec<LiveInput>,
    /// A level for waits on this turn, not another queue or a delivery receipt.
    pending_submit: Option<tokio::sync::watch::Sender<bool>>,
    /// Blocks carried by an inference that completed. Delivery reads the
    /// log, so input can reach the model before it is offered.
    delivered: std::collections::HashSet<BlockId>,
}

impl Ingress {
    fn can_wake_wait(&self) -> bool {
        !self.yielded && !self.interrupt.signoff_requested()
            && !self.interrupt.cancel.is_cancelled()
            && !self.interrupt.stop_after_turn.load(Ordering::Relaxed)
    }

    fn has_pending_submit(&self) -> bool {
        self.pending.iter().any(|input| matches!(input.wake, Wake::Submit { .. }))
    }
}

/// Owns one admitted turn's liveness and interrupt registration.
/// Dropping one lease cannot clear another turn in the same context.
#[must_use]
pub struct TurnLease {
    active: Arc<parking_lot::Mutex<ActiveTurns>>,
    context: ContextId,
    id: TurnId,
    delivery: Option<crate::hyoushigi::model::OutputDelivery>,
    blocks: std::cell::RefCell<Vec<kaijutsu_types::BlockId>>,
    interrupt: Arc<ContextInterruptState>,
    disposition: parking_lot::Mutex<Disposition>,
    /// Whether the provider refused this turn's request on policy grounds.
    refused: std::sync::atomic::AtomicBool,
    /// The rotations this turn deferred to its end, shared with the state.
    rotations: Arc<parking_lot::Mutex<Rotations>>,
    /// Where a rotation this turn never settled goes when the lease ends.
    unsettled: tokio::sync::mpsc::UnboundedSender<PendingRotation>,
}

impl TurnLease {
    pub fn id(&self) -> TurnId { self.id }
    pub(super) fn track_block(&self, block: kaijutsu_types::BlockId) {
        assert_eq!(block.context_id, self.context, "a turn owns blocks in its context");
        self.blocks.borrow_mut().push(block);
    }
    pub(super) fn settle_blocks(&self, documents: &crate::SharedBlockStore) -> Result<usize, String> {
        documents.fail_running_blocks(self.context, &self.blocks.borrow()).map_err(|error| error.to_string())
    }

    pub(crate) fn deliver_to(&mut self, delivery: crate::hyoushigi::model::OutputDelivery) {
        assert!(self.delivery.is_none(), "one score delivery per admitted turn");
        self.delivery = Some(delivery);
    }
    /// Whether a timed delivery waits on this turn. Work a beat is waiting for
    /// takes no inference its caller did not budget for.
    pub(crate) fn owes_timed_delivery(&self) -> bool { self.delivery.is_some() }
    pub(super) async fn finish(mut self, event: &crate::flows::TurnFlow) -> Vec<LiveInput> {
        assert_eq!(self.id, event.turn_id(), "terminal outcome belongs to its lease");
        if let Some(delivery) = self.delivery.take() {
            // A dropped receiver means the score has already cancelled or settled.
            delivery.finish(event, self.interrupt.clone()).await;
        }
        let late = self.unregister().unwrap_or_default();
        if self.interrupt.cancel.is_cancelled() || self.interrupt.stop_after_turn.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if self.interrupt.signoff_requested() {
            // Include arrivals between close_ingress and take_rotation. Only
            // a failed handover may still need them on this predecessor.
            if let Some((_, RotationState::Settling(deferred))) = self.rotations.lock().get_mut(&self.context) {
                deferred.extend(late);
            }
            return Vec::new();
        }
        late
    }

    // Removing the registration also takes its queue. An offer that loses
    // this lock race sees no closing turn and uses normal idle admission.
    fn unregister(&self) -> Option<Vec<LiveInput>> {
        let mut active = self.active.lock();
        let turns = active.get_mut(&self.context)?;
        let turn = turns.remove(&self.id)?;
        if turns.is_empty() { active.remove(&self.context); }
        turn.closing
    }
    pub(crate) fn interrupt(&self) -> Arc<ContextInterruptState> { self.interrupt.clone() }
    pub(crate) fn context(&self) -> ContextId { self.context }
    /// Note that the provider refused this turn's request.
    pub(super) fn record_refusal(&self) {
        self.refused.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether [`Self::record_refusal`] was called.
    pub(super) fn refused(&self) -> bool {
        self.refused.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Keep the report of the `done` call that ended this turn, for the
    /// `done` rc verb.
    pub(super) fn record_done(&self, report: crate::rc::DoneReport) {
        *self.disposition.lock() = Disposition::Report(report);
    }

    pub(super) fn take_disposition(&self) -> Disposition {
        std::mem::take(&mut *self.disposition.lock())
    }

    /// The rotation this turn must settle at its end, if one is pending, and
    /// the reservation that keeps a second rotation out until the settlement
    /// ends. Taking it hands the slot to the returned guard, so the lease's own
    /// drop no longer owns it.
    pub(crate) fn take_rotation(&self) -> Option<(PendingRotation, RotationSettlement)> {
        let mut rotations = self.rotations.lock();
        let (owner, state) = rotations.get_mut(&self.context)?;
        if *owner != Some(self.id) {
            return None;
        }
        *owner = None;
        match std::mem::replace(state, RotationState::Settling(Vec::new())) {
            RotationState::Pending(rotation) => Some((rotation, RotationSettlement {
                rotations: self.rotations.clone(),
                context: self.context, held: true,
            })),
            // A reservation has no turn yet and a settlement belongs to a
            // previous turn, so neither is this lease's to take.
            RotationState::Reserved | RotationState::Settling(_) => None,
        }
    }

    /// The rotation this turn will settle, for what the signoff call tells the
    /// model. Reading it leaves it in place; only [`Self::take_rotation`]
    /// takes it.
    pub(crate) fn pending_rotation(&self) -> Option<PendingRotation> {
        let rotations = self.rotations.lock();
        match rotations.get(&self.context) {
            Some((Some(turn), RotationState::Pending(rotation))) if *turn == self.id => Some(rotation.clone()),
            _ => None,
        }
    }

    /// Record who asked for this turn, so [`TurnState::any_autonomous`] can
    /// answer for it while it is accepted.
    pub(crate) fn set_origin(&self, origin: crate::flows::TurnOrigin) {
        if let Some(turn) = self.active.lock().get_mut(&self.context).and_then(|turns| turns.get_mut(&self.id)) {
            turn.origin = Some(origin);
        }
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        // A dropped or aborted lease discards any follow-up, never runs it.
        drop(self.unregister());
        // A deferred rotation is settled before its lease ends, and the
        // settlement's guard clears its own slot. One still pending here died
        // with the turn: say so, and let a later rotation start.
        let mut rotations = self.rotations.lock();
        if rotations.get(&self.context).is_some_and(|(owner, _)| *owner == Some(self.id))
            && let Some((_, RotationState::Pending(rotation))) = rotations.remove(&self.context)
        {
            tracing::error!(
                context = %self.context,
                predecessor = %rotation.predecessor,
                successor = %rotation.successor,
                "a turn ended without settling its rotation; {} stays live, and successor {} is handed to the kernel's abandon task (failing that, the next rotation or the next start abandons it)",
                rotation.name,
                rotation.successor.short(),
            );
            // Never block here: the kernel's abandon task does the work.
            let _ = self.unsettled.send(rotation);
        }
    }
}

/// Runtime state shared by interactive and headless model turns.
pub struct TurnState {
    conversations: Arc<ConversationCache>,
    active: Arc<parking_lot::Mutex<ActiveTurns>>,
    ingress: parking_lot::Mutex<Ingresses>,
    /// Rotations deferred to a turn's end, keyed by the predecessor.
    rotations: Arc<parking_lot::Mutex<Rotations>>,
    reply_delivery: parking_lot::Mutex<HashMap<ContextId, usize>>,
    /// Rotations whose turn ended without settling them, for the kernel to abandon.
    unsettled: Unsettled,
}

/// The channel [`TurnLease::drop`] reports an unsettled rotation on.
struct Unsettled {
    tx: tokio::sync::mpsc::UnboundedSender<PendingRotation>,
    rx: parking_lot::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<PendingRotation>>>,
}

#[derive(Default)]
struct Ingresses {
    open: HashMap<ContextId, Ingress>,
    /// Blocks the context's last finished turn delivered. A submit's offer
    /// can arrive after the turn that delivered its block has closed.
    answered: HashMap<ContextId, std::collections::HashSet<BlockId>>,
}

impl Default for TurnState {
    fn default() -> Self {
        Self {
            conversations: Arc::new(ConversationCache::new(64)),
            active: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            ingress: parking_lot::Mutex::new(Ingresses::default()),
            rotations: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            reply_delivery: Default::default(),
            unsettled: {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                Unsettled { tx, rx: parking_lot::Mutex::new(Some(rx)) }
            },
        }
    }
}

impl TurnState {
    /// A journaled reply can match immediately, but let its drift lifecycle
    /// offer it to a running turn first. On restart only the journal survives.
    pub(crate) fn settling_reply(&self, context: ContextId) -> impl Drop + '_ {
        struct Delivery<'a>(&'a TurnState, ContextId);
        impl Drop for Delivery<'_> {
            fn drop(&mut self) {
                let mut counts = self.0.reply_delivery.lock();
                let count = counts.get_mut(&self.1).expect("reply delivery count");
                *count -= 1;
                if *count == 0 { counts.remove(&self.1); }
            }
        }
        *self.reply_delivery.lock().entry(context).or_default() += 1;
        Delivery(self, context)
    }

    pub(super) fn reply_settling(&self, context: ContextId) -> bool {
        self.reply_delivery.lock().contains_key(&context)
    }

    /// The stream of rotations whose turn ended without settling them. One
    /// consumer takes it, once, and abandons each.
    pub(crate) fn take_unsettled_rotations(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<PendingRotation>> {
        self.unsettled.rx.lock().take()
    }

    /// Whether a rotation's settlement is running for `context`: its turn is
    /// over and the archive lifecycle and commit have not finished.
    pub(crate) fn rotation_settling(&self, context: ContextId) -> bool {
        matches!(self.rotations.lock().get(&context), Some((_, RotationState::Settling(_))))
    }

    pub fn conversations(&self) -> &Arc<ConversationCache> { &self.conversations }

    pub fn begin(&self, context: ContextId) -> TurnLease {
        self.begin_with_interrupt(context, ContextInterruptState::new())
    }

    /// Automatic continuation may reserve an idle context, never queue behind
    /// another request that already owns that context's next turn.
    pub(super) fn begin_if_idle(&self, context: ContextId) -> Option<TurnLease> {
        self.register(context, ContextInterruptState::new(), true)
    }

    pub(super) fn begin_with_interrupt(&self, context: ContextId, interrupt: Arc<ContextInterruptState>) -> TurnLease {
        self.register(context, interrupt, false).expect("unconditional turn admission")
    }

    fn register(&self, context: ContextId, interrupt: Arc<ContextInterruptState>, idle_only: bool) -> Option<TurnLease> {
        let mut active = self.active.lock();
        if idle_only && active.contains_key(&context) { return None; }
        let id = TurnId::new();
        active.entry(context).or_default().insert(id, ActiveTurn {
            began: std::time::Instant::now(), interrupt: interrupt.clone(), origin: None, closing: None,
        });
        Some(TurnLease { active: self.active.clone(), context, id, delivery: None, blocks: Default::default(), interrupt, disposition: Default::default(), refused: Default::default(), rotations: self.rotations.clone(), unsettled: self.unsettled.tx.clone() })
    }

    pub fn active_count(&self, context: ContextId) -> usize {
        self.active.lock().get(&context).map_or(0, |turns| turns.len())
    }

    /// Claim `context` for a rotation that is about to create its successor.
    ///
    /// The check and the claim are one act: a context already reserved,
    /// pending, or settling has no free slot, so a second rotation is refused
    /// before it changes anything. The reservation releases the slot on every
    /// exit.
    pub(crate) fn try_reserve_rotation(&self, context: ContextId) -> Option<RotationReservation> {
        let mut rotations = self.rotations.lock();
        if rotations.contains_key(&context) { return None; }
        rotations.insert(context, (None, RotationState::Reserved));
        Some(RotationReservation { rotations: self.rotations.clone(), context, held: true })
    }

    /// Ask the turn that holds `context`'s conversation lock for one signoff
    /// inference and hand it the rotation its end settles.
    ///
    /// `kj context rotate` asks this when it runs in a context's own shell
    /// while a turn holds that context's lock; the turn then offers only
    /// `done` for one more inference and ends, and its end archives the
    /// predecessor. Idle, the reservation comes back and the caller takes the
    /// immediate path, so this matters only while a turn is running. A shell
    /// in the context that is not the turn's own tool call asks the same way:
    /// the alternative is archiving under the running turn, which the turn
    /// cannot see.
    pub(crate) fn begin_rotation_signoff(
        &self,
        context: ContextId,
        reservation: RotationReservation,
        rotation: PendingRotation,
    ) -> SignoffAsk {
        // The ingress lock keeps the turn that owns it from closing between
        // the check and the handoff.
        let ingress = self.ingress.lock();
        let Some(open) = ingress.open.get(&context) else {
            return SignoffAsk::Idle(reservation);
        };
        if open.yielded { return SignoffAsk::Finishing(reservation); }
        reservation.defer_to(open.turn, rotation);
        open.interrupt.request_signoff();
        SignoffAsk::Taken
    }

    /// Order the batch's final decision against `begin_rotation_signoff` under
    /// the same lock. Leave ingress open for the normal undelivered-input drain.
    pub(super) fn commit_yield(&self, lease: &TurnLease, intent: YieldIntent) -> bool {
        let disposition = match intent {
            YieldIntent::Inert { .. } => Disposition::Retained,
            YieldIntent::Report { status, feedback } => Disposition::Report(crate::rc::DoneReport {
                status: status.as_str().to_string(), feedback,
            }),
            YieldIntent::Wake { .. } | YieldIntent::PreparedWake(_) => return false,
        };
        self.commit_yield_with(lease, disposition, |_| Ok(())).expect("no durable write")
    }

    pub(super) fn commit_yield_with(&self, lease: &TurnLease, disposition: Disposition,
        persist: impl FnOnce(&std::collections::HashSet<BlockId>) -> crate::kernel_db::KernelDbResult<()>,
    ) -> crate::kernel_db::KernelDbResult<bool> {
        let mut ingress = self.ingress.lock();
        let Some(open) = ingress.open.get_mut(&lease.context) else { return Ok(false) };
        if open.turn != lease.id || open.yielded || open.interrupt.signoff_requested()
            || open.interrupt.cancel.is_cancelled() || open.interrupt.stop_after_turn.load(Ordering::Relaxed)
        {
            return Ok(false);
        }
        persist(&open.delivered)?;
        *lease.disposition.lock() = disposition;
        open.yielded = true;
        Ok(true)
    }

    /// Whether any accepted turn in `context` was driven by the kernel
    /// (`TurnOrigin::Autonomous`). A turn whose startup is not queued yet
    /// has no origin and does not count.
    pub fn any_autonomous(&self, context: ContextId) -> bool {
        self.active.lock().get(&context).is_some_and(|turns| {
            turns.values().any(|turn| turn.origin == Some(crate::flows::TurnOrigin::Autonomous))
        })
    }

    /// Interrupt every accepted turn, including work waiting for the context lock.
    pub fn interrupt(&self, context: ContextId, immediate: bool) -> bool {
        self.interrupt_with(context, |interrupt| if immediate { interrupt.hard() } else { interrupt.soft() })
    }

    /// Softly interrupt every accepted turn, leaving the asks their calls
    /// hold pending for the approval worker
    /// ([`ContextInterruptState::soft_keeping_asks`]).
    pub(crate) fn interrupt_keeping_asks(&self, context: ContextId) -> bool {
        self.interrupt_with(context, ContextInterruptState::soft_keeping_asks)
    }

    fn interrupt_with(&self, context: ContextId, signal: impl Fn(&ContextInterruptState)) -> bool {
        let active = self.active.lock();
        let Some(turns) = active.get(&context) else { return false; };
        for turn in turns.values() {
            signal(turn.interrupt.as_ref());
        }
        true
    }

    /// Open `context`'s ingress for the turn that holds its conversation lock.
    #[cfg(test)]
    pub(crate) fn open_ingress(&self, context: ContextId, turn: TurnId, interrupt: Arc<ContextInterruptState>) {
        self.open_ingress_at(context, turn, interrupt, None);
    }

    pub(crate) fn open_ingress_at(&self, context: ContextId, turn: TurnId, interrupt: Arc<ContextInterruptState>, opening: Option<BlockId>) {
        let mut ingress = self.ingress.lock();
        assert!(!ingress.open.contains_key(&context), "one turn at a time holds a context's conversation lock");
        // This turn's hydration folds whatever the last turn answered.
        ingress.answered.remove(&context);
        ingress.open.insert(context, Ingress { turn, yielded: false, opening, interrupt, pending: Vec::new(), pending_submit: None, delivered: Default::default() });
    }

    /// The running turn's original anchor, before hydration advances it.
    pub(crate) fn opening_block(&self, context: ContextId) -> Option<BlockId> {
        self.ingress.lock().open.get(&context)?.opening
    }

    /// Hand input to the context's running turn. Refused when no turn is
    /// running or the running turn is stopping; the caller then handles the
    /// input as it would for an idle context. Input the last finished turn
    /// already delivered is accepted, since that turn answered it.
    pub(crate) fn offer_input(&self, context: ContextId, input: LiveInput) -> bool {
        let mut ingress = self.ingress.lock();
        let Some(open) = ingress.open.get_mut(&context) else {
            if ingress.answered.get(&context).is_some_and(|answered| answered.contains(&input.block)) {
                return true;
            }
            if !matches!(input.wake, Wake::Completion { resume_allowed: true, .. }) {
                return false;
            }
            // Hold active through the settlement check so unregister cannot
            // move ownership from the closing queue between the two reads.
            let mut active = self.active.lock();
            if let Some((_, RotationState::Settling(deferred))) = self.rotations.lock().get_mut(&context) {
                if !deferred.iter().any(|prior| prior.block == input.block) { deferred.push(input); }
                return true;
            }
            let Some(turn) = active.get_mut(&context).and_then(|turns| turns.values_mut().find(|turn| turn.closing.is_some())) else {
                return false;
            };
            if turn.interrupt.cancel.is_cancelled() || turn.interrupt.stop_after_turn.load(Ordering::Relaxed) {
                // Absorb the notice without racing idle admission after stop.
                return true;
            }
            let late = turn.closing.as_mut().expect("selected a closing turn");
            if !late.iter().any(|pending| pending.block == input.block) {
                late.push(input);
            }
            return true;
        };
        if open.interrupt.cancel.is_cancelled() || open.interrupt.stop_after_turn.load(Ordering::Relaxed) {
            return false;
        }
        if !open.delivered.contains(&input.block) && !open.pending.iter().any(|p| p.block == input.block) {
            let is_submit = matches!(input.wake, Wake::Submit { .. });
            open.pending.push(input);
            if is_submit && open.can_wake_wait() && let Some(signal) = &open.pending_submit {
                signal.send_if_modified(|pending| !std::mem::replace(pending, true));
            }
        }
        true
    }

    /// Watch the pending-submit level of this exact running turn. The initial
    /// snapshot and subscription share the lock used by offers and settlement.
    /// Read the initial level before awaiting changes; a wait does not consume
    /// input. Recheck eligibility before acting on a wake that could race a stop.
    pub(crate) fn watch_pending_submit(&self, context: ContextId, turn: TurnId) -> Option<tokio::sync::watch::Receiver<bool>> {
        let mut ingress = self.ingress.lock();
        let open = ingress.open.get_mut(&context)?;
        if open.turn != turn || !open.can_wake_wait() { return None; }
        if let Some(signal) = &open.pending_submit {
            return Some(signal.subscribe());
        }
        let (signal, receiver) = tokio::sync::watch::channel(open.has_pending_submit());
        open.pending_submit = Some(signal);
        Some(receiver)
    }

    pub(super) fn pending_inputs(&self, context: ContextId, turn: TurnId) -> Vec<LiveInput> {
        let ingress = self.ingress.lock();
        let open = ingress.open.get(&context).expect("a delivering turn holds its ingress open");
        assert_eq!(open.turn, turn, "ingress belongs to the turn that opened it");
        open.pending.clone()
    }

    /// Record that an inference carrying `blocks` completed. Input offered
    /// after them stays pending.
    pub(super) fn settle_input(&self, context: ContextId, turn: TurnId, blocks: &[BlockId]) {
        let mut ingress = self.ingress.lock();
        let open = ingress.open.get_mut(&context).expect("a delivering turn holds its ingress open");
        assert_eq!(open.turn, turn, "ingress belongs to the turn that opened it");
        open.delivered.extend(blocks.iter().copied());
        let delivered = &open.delivered;
        open.pending.retain(|input| !delivered.contains(&input.block));
        if let Some(signal) = &open.pending_submit {
            let queued = open.can_wake_wait() && open.has_pending_submit();
            signal.send_if_modified(|pending| std::mem::replace(pending, queued) != queued);
        }
    }

    /// Close the ingress and return input the turn accepted but never delivered.
    pub(crate) fn close_ingress(&self, context: ContextId, turn: TurnId) -> Vec<LiveInput> {
        let mut ingress = self.ingress.lock();
        let open = ingress.open.remove(&context).expect("the turn that opened an ingress closes it");
        assert_eq!(open.turn, turn, "ingress belongs to the turn that opened it");
        if let Some(signal) = open.pending_submit {
            signal.send_replace(false);
        }
        ingress.answered.insert(context, open.delivered);
        // Publish the closing slot before an offer can observe the closed door.
        if let Some(owner) = self.active.lock().get_mut(&context).and_then(|turns| turns.get_mut(&turn)) {
            owner.closing = Some(Vec::new());
        }
        open.pending
    }

    pub fn in_flight(&self) -> Vec<(ContextId, std::time::Duration)> {
        let now = std::time::Instant::now();
        let mut rows: Vec<_> = self.active.lock().iter().map(|(context, turns)| {
            let began = turns.values().map(|turn| turn.began).min().expect("registered context has a turn");
            (*context, now.saturating_duration_since(began))
        }).collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        rows
    }
}

/// A context's turn lock and live conversation. Reset waits for the next
/// lock acquisition; an active turn keeps its mailbox until it finishes.
pub struct ConversationSession {
    mailbox: tokio::sync::Mutex<ConversationMailbox>,
    reset_pending: AtomicBool,
}

impl ConversationSession {
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ConversationMailbox> {
        let mut mailbox = self.mailbox.lock().await;
        if self.reset_pending.swap(false, Ordering::SeqCst) {
            *mailbox = ConversationMailbox::new();
        }
        mailbox
    }

    /// The mailbox, when no turn holds it.
    pub fn try_lock(&self) -> Option<tokio::sync::MutexGuard<'_, ConversationMailbox>> {
        let mut mailbox = self.mailbox.try_lock().ok()?;
        if self.reset_pending.swap(false, Ordering::SeqCst) {
            *mailbox = ConversationMailbox::new();
        }
        Some(mailbox)
    }
}

/// Per-context turn ownership and cached conversations.
///
/// Lookup and eviction share one registry lock. An entry can leave the
/// registry only when no caller holds it, so every active or waiting turn
/// for a context uses the same mutex. Idle LRU eviction still causes cold
/// hydration on next use; see `docs/contexts.md`.
///
/// Also owns the content-hash image cache used by the LLM stream.
pub struct ConversationCache {
    entries: parking_lot::Mutex<HashMap<ContextId, (Arc<ConversationSession>, std::time::Instant)>>,
    max_contexts: usize,
    media_cache: Arc<crate::llm::media_cache::MediaBase64Cache>,
}

impl ConversationCache {
    /// Create a cache with the given idle conversation capacity.
    /// Active sessions may temporarily exceed it.
    pub fn new(max_contexts: usize) -> Self {
        let max_images = max_contexts.saturating_mul(4).max(16);
        Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
            max_contexts,
            media_cache: Arc::new(crate::llm::media_cache::MediaBase64Cache::new(
                max_images,
            )),
        }
    }

    /// Borrow the per-hash image cache shared across contexts.
    pub fn media_cache(&self) -> &crate::llm::media_cache::MediaBase64Cache {
        &self.media_cache
    }

    /// Get the context's session. Hold its lock for the entire turn.
    pub fn get_or_create(&self, ctx: ContextId) -> Arc<ConversationSession> {
        let mut entries = self.entries.lock();
        if let Some((session, accessed)) = entries.get_mut(&ctx) {
            *accessed = std::time::Instant::now();
            return session.clone();
        }

        if entries.len() >= self.max_contexts {
            let oldest = entries.iter()
                .filter(|(_, (session, _))| Arc::strong_count(session) == 1)
                .min_by_key(|(_, (_, accessed))| *accessed)
                .map(|(ctx, _)| *ctx);
            if let Some(ctx) = oldest {
                entries.remove(&ctx);
            }
        }

        let session = Arc::new(ConversationSession {
            mailbox: tokio::sync::Mutex::new(ConversationMailbox::new()),
            reset_pending: AtomicBool::new(false),
        });
        entries.insert(ctx, (session.clone(), std::time::Instant::now()));
        session
    }

    /// Make the next turn hydrate cold without replacing an active turn's
    /// lock. Use after filling a previously hydrated block in place:
    /// `ConversationMailbox::catch_up` only sees blocks it has not folded.
    pub fn evict(&self, ctx: ContextId) {
        let mut entries = self.entries.lock();
        if let Some((session, _)) = entries.get(&ctx) {
            if Arc::strong_count(session) == 1 {
                entries.remove(&ctx);
            } else {
                session.reset_pending.store(true, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(test)]
mod turn_lease_tests {
    use super::*;

    #[test]
    fn interruption_reaches_every_accepted_turn_and_ends_with_its_lease() {
        let state = TurnState::default();
        let context = ContextId::new();
        let first = state.begin(context);
        let second = state.begin(context);
        assert!(state.begin_if_idle(context).is_none());
        assert!(state.interrupt(context, false));
        for lease in [&first, &second] {
            assert!(lease.interrupt.stop_after_turn.load(Ordering::Relaxed));
            assert!(!lease.interrupt.cancel.is_cancelled());
        }
        drop(first);
        assert_eq!(state.active_count(context), 1);
        assert!(state.interrupt(context, true));
        assert!(second.interrupt.cancel.is_cancelled());
        drop(second);
        assert!(!state.interrupt(context, true));
        let next = state.begin_if_idle(context).unwrap();
        assert!(!next.interrupt.cancel.is_cancelled());
        assert!(!next.interrupt.stop_after_turn.load(Ordering::Relaxed));
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;
    use crate::flows::TurnOrigin;

    #[test]
    fn a_context_is_autonomous_while_an_accepted_turn_says_so() {
        let state = TurnState::default();
        let context = ContextId::new();
        let interactive = state.begin(context);
        assert!(!state.any_autonomous(context), "no origin recorded yet");
        interactive.set_origin(TurnOrigin::Interactive);
        assert!(!state.any_autonomous(context));
        let driven = state.begin(context);
        driven.set_origin(TurnOrigin::Autonomous);
        assert!(state.any_autonomous(context));
        assert!(!state.any_autonomous(ContextId::new()), "another context");
        drop(driven);
        assert!(!state.any_autonomous(context), "the autonomous turn ended");
        drop(interactive);
    }
}

#[cfg(test)]
mod ingress_tests {
    use super::*;

    fn input(block: BlockId) -> LiveInput {
        LiveInput { block, wake: Wake::Submit { principal: PrincipalId::new(), session: SessionId::new() } }
    }

    #[test]
    fn only_a_running_turn_that_is_not_stopping_accepts_input() {
        let state = TurnState::default();
        let context = ContextId::new();
        let note = input(BlockId::new(context, PrincipalId::new(), 1));
        assert!(!state.offer_input(context, note.clone()), "no turn is running");

        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        assert!(state.offer_input(context, note.clone()));
        assert_eq!(state.pending_inputs(context, lease.id()), vec![note.clone()]);

        lease.interrupt().soft();
        assert!(!state.offer_input(context, note.clone()), "a stopping turn refuses new input");
        let cancelled = state.begin(ContextId::new());
        state.open_ingress(cancelled.context(), cancelled.id(), cancelled.interrupt());
        cancelled.interrupt().hard();
        assert!(!state.offer_input(cancelled.context(), note.clone()), "a cancelled turn refuses new input");
        assert!(state.close_ingress(cancelled.context(), cancelled.id()).is_empty());
        assert_eq!(state.close_ingress(context, lease.id()), vec![note.clone()], "accepted input outlives the refusal");
        assert!(!state.offer_input(context, input(BlockId::new(context, PrincipalId::new(), 2))),
            "a closed ingress refuses input it did not deliver");
    }

    #[test]
    fn pending_submit_watch_keeps_its_level_until_the_last_submit_settles() {
        let state = TurnState::default();
        let context = ContextId::new();
        let principal = PrincipalId::new();
        let first = input(BlockId::new(context, principal, 1));
        let second = input(BlockId::new(context, principal, 2));
        let third = input(BlockId::new(context, principal, 3));
        let lease = state.begin(context);
        let turn = lease.id();
        state.open_ingress(context, turn, lease.interrupt());

        assert!(state.offer_input(context, first.clone()));
        let mut a = state.watch_pending_submit(context, turn).unwrap();
        let mut b = state.watch_pending_submit(context, turn).unwrap();
        assert!(*a.borrow_and_update() && *b.borrow_and_update(), "late subscribers see the pending submit");
        assert!(state.offer_input(context, first.clone()));
        assert!(state.offer_input(context, second.clone()));
        state.settle_input(context, turn, &[first.block]);
        assert_eq!(state.pending_inputs(context, turn), vec![second.clone()]);
        assert!(*a.borrow());
        assert!(!a.has_changed().unwrap(), "duplicates and partial settlement leave the level up");

        state.settle_input(context, turn, &[second.block]);
        assert!(a.has_changed().unwrap() && b.has_changed().unwrap());
        assert!(!*a.borrow_and_update() && !*b.borrow_and_update());
        let ping = LiveInput { block: BlockId::new(context, principal, 4), wake: Wake::Ping { principal } };
        assert!(state.offer_input(context, ping.clone()));
        assert!(state.offer_input(context, first), "accepted but already delivered");
        assert!(!a.has_changed().unwrap() && !b.has_changed().unwrap());
        assert!(state.offer_input(context, third.clone()));
        assert!(a.has_changed().unwrap() && b.has_changed().unwrap());
        assert!(*a.borrow_and_update() && *b.borrow_and_update(), "both listeners see the next submit");
        state.settle_input(context, turn, &[third.block]);
        assert!(!*a.borrow(), "non-submit input does not keep the level up");
        assert_eq!(state.close_ingress(context, turn), vec![ping]);
    }

    #[test]
    fn pending_submit_watch_is_bound_to_an_open_eligible_turn() {
        let state = TurnState::default();
        let context = ContextId::new();
        let lease = state.begin(context);
        let queued = state.begin(context);
        let turn = lease.id();
        assert!(state.watch_pending_submit(context, turn).is_none());
        state.open_ingress(context, turn, lease.interrupt());
        assert!(state.watch_pending_submit(context, queued.id()).is_none());
        assert!(state.watch_pending_submit(ContextId::new(), turn).is_none());
        let listener = state.watch_pending_submit(context, turn).unwrap();
        assert!(!*listener.borrow());
        let note = input(BlockId::new(context, PrincipalId::new(), 1));
        assert!(state.offer_input(context, note.clone()));
        assert!(*listener.borrow());

        lease.interrupt().soft();
        assert!(state.watch_pending_submit(context, turn).is_none(), "a stopping turn cannot claim the wake");
        assert_eq!(state.close_ingress(context, turn), vec![note], "closing the watch does not drain the input");
        assert!(!*listener.borrow());
        assert!(listener.has_changed().is_err(), "closing drops the sender");
        state.open_ingress(context, queued.id(), queued.interrupt());
        assert!(state.watch_pending_submit(context, turn).is_none());
        assert!(!*state.watch_pending_submit(context, queued.id()).unwrap().borrow());
        assert!(state.close_ingress(context, queued.id()).is_empty());
    }

    #[test]
    fn settling_older_input_keeps_newer_input_pending() {
        let state = TurnState::default();
        let context = ContextId::new();
        let principal = PrincipalId::new();
        let (older, newer) = (input(BlockId::new(context, principal, 1)), input(BlockId::new(context, principal, 2)));
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        assert!(state.offer_input(context, older.clone()));
        assert!(state.offer_input(context, newer.clone()));
        state.settle_input(context, lease.id(), &[older.block]);
        assert_eq!(state.pending_inputs(context, lease.id()), vec![newer.clone()]);
        state.settle_input(context, lease.id(), &[newer.block]);
        assert!(state.close_ingress(context, lease.id()).is_empty());
    }

    /// Each pending input keeps its own wake: a drift arriving after a note
    /// must not cost the note its follow-up turn.
    #[test]
    fn a_later_drift_keeps_an_earlier_submit_pending() {
        let state = TurnState::default();
        let context = ContextId::new();
        let principal = PrincipalId::new();
        let note = input(BlockId::new(context, principal, 1));
        let drift = LiveInput { block: BlockId::new(context, principal, 2), wake: Wake::Drift };
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        assert!(state.offer_input(context, note.clone()));
        assert!(state.offer_input(context, drift.clone()));
        assert!(state.offer_input(context, note.clone()), "a repeated offer is accepted once");
        assert_eq!(state.close_ingress(context, lease.id()), vec![note, drift]);
    }

    #[tokio::test]
    async fn closing_completions_belong_only_to_the_finishing_lease() {
        use crate::flows::{TurnFlow, TurnOrigin, TurnStopReason};
        let state = TurnState::default();
        let context = ContextId::new();
        let principal = PrincipalId::new();
        let completion = |n, resume_allowed| LiveInput {
            block: BlockId::new(context, principal, n),
            wake: Wake::Completion { source: super::super::completion_notice::Source::Shell(format!("op-{n}")), resume_allowed },
        };
        for stop in [None, Some(false), Some(true)] {
            let lease = state.begin(context);
            let queued = state.begin(context);
            state.open_ingress(context, lease.id(), lease.interrupt());
            state.settle_input(context, lease.id(), &[completion(1, true).block]);
            assert!(state.close_ingress(context, lease.id()).is_empty());
            assert!(state.offer_input(context, completion(1, true)));
            assert!(!state.offer_input(context, completion(2, false)));
            assert!(!state.offer_input(context, input(completion(3, true).block)));
            for n in [4, 4, 5] {
                assert!(state.offer_input(context, completion(n, true)));
            }
            drop(queued);
            if let Some(immediate) = stop { assert!(state.interrupt(context, immediate)); }
            let event = TurnFlow::Completed { turn_id: lease.id(), context_id: context, principal_id: principal,
                output_block_id: None, reason: TurnStopReason::EndTurn, origin: TurnOrigin::Interactive };
            let late = lease.finish(&event).await;
            assert_eq!(state.active_count(context), 0);
            if stop.is_none() {
                assert_eq!(late, vec![completion(4, true), completion(5, true)]);
            } else {
                assert!(late.is_empty());
            }
            assert!(!state.offer_input(context, completion(6, true)));
        }
        let abandoned = state.begin(context);
        state.open_ingress(context, abandoned.id(), abandoned.interrupt());
        state.close_ingress(context, abandoned.id());
        assert!(state.offer_input(context, completion(7, true)));
        drop(abandoned);
        assert!(!state.offer_input(context, completion(8, true)));

        let signoff = state.begin(context);
        state.open_ingress(context, signoff.id(), signoff.interrupt());
        signoff.interrupt().request_signoff();
        state.close_ingress(context, signoff.id());
        assert!(state.offer_input(context, completion(9, true)));
        let event = TurnFlow::Completed { turn_id: signoff.id(), context_id: context, principal_id: principal,
            output_block_id: None, reason: TurnStopReason::EndTurn, origin: TurnOrigin::Interactive };
        assert!(signoff.finish(&event).await.is_empty());
    }

    #[test]
    fn only_submits_and_resumable_completions_continue_a_turn() {
        let source = super::super::completion_notice::Source::Shell("op".into());
        assert!(input(BlockId::new(ContextId::new(), PrincipalId::new(), 1)).wake.continues_turn());
        assert!(Wake::Completion { source: source.clone(), resume_allowed: true }.continues_turn());
        assert!(!Wake::Completion { source, resume_allowed: false }.continues_turn());
        assert!(!Wake::Drift.continues_turn());
        assert!(!Wake::Attachment.continues_turn());
    }

    #[test]
    fn input_delivered_before_its_offer_is_not_pending() {
        let state = TurnState::default();
        let context = ContextId::new();
        let note = input(BlockId::new(context, PrincipalId::new(), 1));
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        state.settle_input(context, lease.id(), &[note.block]);
        assert!(state.offer_input(context, note), "the running turn still accepts it");
        assert!(state.close_ingress(context, lease.id()).is_empty(), "and owes it no further turn");
    }

    #[test]
    fn input_delivered_by_a_finished_turn_is_not_offered_again() {
        let state = TurnState::default();
        let context = ContextId::new();
        let note = input(BlockId::new(context, PrincipalId::new(), 1));
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        state.settle_input(context, lease.id(), &[note.block]);
        assert!(state.close_ingress(context, lease.id()).is_empty());
        assert!(state.offer_input(context, note),
            "the finished turn answered it, so its submit starts no turn of its own");
        drop(lease);

        let next = state.begin(context);
        state.open_ingress(context, next.id(), next.interrupt());
        let later = input(BlockId::new(context, PrincipalId::new(), 2));
        assert!(state.close_ingress(context, next.id()).is_empty());
        assert!(!state.offer_input(context, later), "only answered input is absorbed after a close");
    }
}

#[cfg(test)]
mod conversation_cache_tests {
    use super::*;

    #[tokio::test]
    async fn reset_waits_for_the_active_turn_without_replacing_its_lock() {
        use futures::FutureExt;

        let cache = ConversationCache::new(4);
        let ctx = ContextId::new();
        let first = cache.get_or_create(ctx);
        let mut active = first.lock().await;
        active.catch_up(&[]);

        cache.evict(ctx);
        let second = cache.get_or_create(ctx);
        assert!(Arc::ptr_eq(&first, &second), "reset must preserve turn exclusion");
        assert!(second.lock().now_or_never().is_none(), "next turn must wait");
        assert!(active.is_materialized(), "reset must not interrupt the active turn");
        drop(active);

        let mut next = second.lock().await;
        assert!(!next.is_materialized(), "next turn must hydrate cold");
        next.catch_up(&[]);
        drop(next);
        assert!(first.lock().await.is_materialized(), "reset is consumed once");
    }

    #[test]
    fn simultaneous_first_lookups_share_one_turn_lock() {
        let cache = ConversationCache::new(4);
        let ctx = ContextId::new();
        let barrier = std::sync::Barrier::new(16);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16).map(|_| scope.spawn(|| {
                barrier.wait();
                cache.get_or_create(ctx)
            })).collect();
            let sessions: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(sessions.iter().all(|session| Arc::ptr_eq(&sessions[0], session)));
        });
    }

    #[tokio::test]
    async fn cache_pressure_preserves_active_turns_and_resets_idle_conversations() {
        let cache = ConversationCache::new(1);
        let ctx = ContextId::new();
        let first = cache.get_or_create(ctx);
        first.lock().await.catch_up(&[]);
        let other_ctx = ContextId::new();
        let other = cache.get_or_create(other_ctx);
        other.lock().await.catch_up(&[]);
        assert!(Arc::ptr_eq(&first, &cache.get_or_create(ctx)));
        assert!(first.lock().await.is_materialized());
        drop(other);
        drop(first);

        let third = cache.get_or_create(ContextId::new());
        let cold = cache.get_or_create(other_ctx);
        assert!(!cold.lock().await.is_materialized());
        drop(third);
    }

}

#[cfg(test)]
mod rotation_tests {
    use super::*;

    fn pending(context: ContextId) -> PendingRotation {
        PendingRotation {
            predecessor: context,
            successor: ContextId::new(),
            name: "seat".into(),
            principal: PrincipalId::new(),
            actor: PrincipalId::new(),
            reviewer: None,
            session: SessionId::new(),
            continue_successor: false,
        }
    }

    #[test]
    fn pending_signoff_wins_over_yield_and_keeps_its_own_report() {
        let state = TurnState::default();
        let context = ContextId::new();
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        let reservation = state.try_reserve_rotation(context).unwrap();
        assert!(matches!(state.begin_rotation_signoff(context, reservation, pending(context)), SignoffAsk::Taken));
        assert!(!state.commit_yield(&lease, YieldIntent::Inert { reason: "waiting".into() }));
        assert_eq!(lease.take_disposition(), Disposition::Ordinary);
        let report = crate::rc::DoneReport { status: "done".into(), feedback: "signed off".into() };
        lease.record_done(report.clone());
        assert_eq!(lease.take_disposition(), Disposition::Report(report));
        state.close_ingress(context, lease.id());
        assert!(lease.take_rotation().is_some());
    }

    #[test]
    fn a_committed_yield_fences_late_signoff_but_preserves_pending_input() {
        let state = TurnState::default();
        let context = ContextId::new();
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        let input = LiveInput { block: BlockId::new(context, PrincipalId::new(), 1), wake: Wake::Drift };
        assert!(state.offer_input(context, input.clone()));
        assert!(state.commit_yield(&lease, YieldIntent::Inert { reason: "waiting".into() }));
        assert!(!state.commit_yield(&lease, YieldIntent::Inert { reason: "duplicate".into() }));
        let reservation = state.try_reserve_rotation(context).unwrap();
        assert!(matches!(state.begin_rotation_signoff(context, reservation, pending(context)), SignoffAsk::Finishing(_)));
        assert!(!lease.interrupt().signoff_requested());
        assert_eq!(state.close_ingress(context, lease.id()), vec![input]);
        assert_eq!(lease.take_disposition(), Disposition::Retained);
        assert_eq!(lease.take_disposition(), Disposition::Ordinary);
    }

    #[test]
    fn yield_report_belongs_only_to_the_current_uninterrupted_turn() {
        let state = TurnState::default();
        let context = ContextId::new();
        let lease = state.begin(context);
        let other = state.begin(context);
        let report = || YieldIntent::Report {
            status: crate::mcp::servers::turn::DoneStatus::GaveUp, feedback: "no path".into(),
        };
        state.open_ingress(context, lease.id(), lease.interrupt());
        assert!(!state.commit_yield(&other, report()));
        assert!(state.commit_yield(&lease, report()));
        assert_eq!(lease.take_disposition(), Disposition::Report(crate::rc::DoneReport {
            status: "gave_up".into(), feedback: "no path".into(),
        }));
        state.close_ingress(context, lease.id());
        state.open_ingress(context, other.id(), other.interrupt());
        other.interrupt().hard();
        assert!(!state.commit_yield(&other, report()));
        state.close_ingress(context, other.id());
    }

    /// A turn that takes the signoff owns the slot until its end; taking the
    /// rotation hands it to the settlement, which returns it.
    #[test]
    fn a_turn_takes_the_reservation_and_its_settlement_returns_the_slot() {
        let state = TurnState::default();
        let context = ContextId::new();
        let reservation = state.try_reserve_rotation(context).expect("reserve");
        assert!(state.try_reserve_rotation(context).is_none(), "the reservation is the check");
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        let rotation = pending(context);
        assert!(matches!(
            state.begin_rotation_signoff(context, reservation, rotation.clone()),
            SignoffAsk::Taken
        ));
        assert_eq!(lease.pending_rotation().map(|r| r.successor), Some(rotation.successor));
        assert!(state.try_reserve_rotation(context).is_none(), "the deferred rotation holds the slot");

        let (taken, settlement) = lease.take_rotation().expect("the turn takes its rotation");
        assert_eq!(taken.successor, rotation.successor);
        assert!(state.try_reserve_rotation(context).is_none(), "settling holds the slot");
        drop(settlement);
        assert!(state.try_reserve_rotation(context).is_some(), "the settlement returns the slot");
        drop(lease);
    }

    /// A lease that ends without settling the rotation it owns releases the
    /// slot, so a later rotation may start.
    #[test]
    fn a_lease_that_ends_without_settling_returns_its_slot() {
        let state = TurnState::default();
        let context = ContextId::new();
        let reservation = state.try_reserve_rotation(context).expect("reserve");
        let lease = state.begin(context);
        state.open_ingress(context, lease.id(), lease.interrupt());
        assert!(matches!(
            state.begin_rotation_signoff(context, reservation, pending(context)),
            SignoffAsk::Taken
        ));
        assert!(state.close_ingress(context, lease.id()).is_empty());
        drop(lease);
        assert!(state.try_reserve_rotation(context).is_some(), "a dropped lease returns its slot");
    }
}
