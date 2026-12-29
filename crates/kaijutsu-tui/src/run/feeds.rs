//! The context feeds and the mirrors they fill: watching, hydrating and
//! releasing contexts, and applying a delivery to a view.

use anyhow::Result;
use kaijutsu_client::{ActorHandle, FeedEvent, ServerEvent};
use kaijutsu_types::ContextId;
use tokio::sync::{mpsc, oneshot};

use crate::app::{App, ContextView};
use crate::bridge::KernelBridge;

use super::seat::hydrating_notice;

/// One feed delivery, tagged with the context it belongs to — several
/// contexts are watched at once and they share one loop.
pub(super) type TaggedFeed = (ContextId, FeedEvent);

/// The context feeds this client is pumping: one forwarder task per watched
/// context, and the one channel they all forward into.
///
/// Releasing a context aborts its forwarder here and tells the actor to stop
/// re-issuing `subscribeContext` for it (`ActorHandle::unsubscribe_context`).
/// That ends the actor's pump, which drops the observer capability, which is
/// what actually ends the feed on the wire (`kaijutsu_client::rpc`). Held by
/// the loop rather than by [`App`], which stays free of tasks and
/// connections.
pub(super) struct Feeds {
    tx: mpsc::Sender<TaggedFeed>,
    tasks: std::collections::HashMap<ContextId, tokio::task::JoinHandle<()>>,
    /// Where a hydrated context is delivered — cloned into each round's
    /// task, received by the loop's own arm.
    hydrated_tx: mpsc::Sender<Hydrated>,
    /// The actor whose `context_feeds` map a release must also clear — see
    /// [`Self::stop`].
    actor: ActorHandle,
    /// The contexts a background hydrate is in flight for, each with the
    /// [`Round`] that owes its answer. The round owns the task; the ids live
    /// here because every watch path already carries `Feeds` and every one of
    /// them has to check them.
    ///
    /// The actor keeps one feed sender per context and a second
    /// `subscribe_context` replaces it, so two hydrates of one context race:
    /// whichever subscribed second owns the reconnect, and the receiver the
    /// client kept may be the other one — a transcript that silently stops
    /// updating after a reconnect. One hydrate per context at a time closes
    /// it; a switch to a context already being hydrated waits for that one
    /// rather than starting a second.
    pub(super) hydrating: std::collections::HashMap<ContextId, Round>,
    /// The number the last [`Round`] took.
    rounds: u64,
    /// Contexts whose running rehydrate round needs another: the mirror
    /// asked for a snapshot again (a buffer overflow dropped deliveries, or
    /// a second resubscribe) while a round was already in flight, and that
    /// round's snapshot may predate what was lost. [`rerun_if_stale`] starts
    /// the next round when the running one lands.
    pub(super) stale: std::collections::HashSet<ContextId>,
    /// Consecutive reruns [`rerun_if_stale`] has started per context. A
    /// context that overflows its mirror during every round would otherwise
    /// rerun on every landing and never settle.
    reruns: std::collections::HashMap<ContextId, u8>,
    /// Per-context pull-based `readText` streaming cursors.
    text_states: std::collections::HashMap<ContextId, kaijutsu_client::context_feed::TextPollState>,
    /// Absolute deadline for the next `readText` poll (survives `select!`
    /// cancellation on the 80 ms UI tick).
    text_poll_after: std::collections::HashMap<ContextId, tokio::time::Instant>,
}

/// One context's place in a hydrate round in flight.
pub(super) struct Round {
    /// Tells this round's answer from one that a stopped round had already
    /// sent.
    pub(super) number: u64,
    /// Dropping this ends the round for this context ([`Feeds::stop`]).
    _cancel: oneshot::Sender<()>,
}

/// Reruns in a row before the view gives up and says it may be stale.
const MAX_RERUNS: u8 = 3;

impl Feeds {
    pub(super) fn new(tx: mpsc::Sender<TaggedFeed>, hydrated_tx: mpsc::Sender<Hydrated>, actor: ActorHandle) -> Self {
        Self {
            tx,
            tasks: std::collections::HashMap::new(),
            hydrated_tx,
            hydrating: std::collections::HashMap::new(),
            rounds: 0,
            stale: std::collections::HashSet::new(),
            reruns: std::collections::HashMap::new(),
            text_states: std::collections::HashMap::new(),
            text_poll_after: std::collections::HashMap::new(),
            actor,
        }
    }

    /// Build `readText` requests for open model blocks in `context_id`.
    pub(super) fn text_requests(&self, app: &App, context_id: ContextId) -> Vec<kaijutsu_types::TextReadRequest> {
        let Some(view) = app.views.get(&context_id) else {
            return Vec::new();
        };
        self.text_states
            .get(&context_id)
            .map(|s| s.requests_for(&view.mirror))
            .unwrap_or_else(|| {
                kaijutsu_client::context_feed::TextPollState::default().requests_for(&view.mirror)
            })
    }

    /// Absolute deadline for the next `readText` poll for `context_id`.
    pub(super) fn text_poll_deadline(&self, context_id: ContextId) -> tokio::time::Instant {
        self.text_poll_after
            .get(&context_id)
            .copied()
            .unwrap_or_else(tokio::time::Instant::now)
    }

    /// Schedule the next `readText` poll `wait_ms` from now.
    pub(super) fn set_text_backoff_ms(&mut self, context_id: ContextId, wait_ms: u64) {
        self.text_poll_after.insert(
            context_id,
            tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms),
        );
    }

    /// Apply a `readText` response to `context_id`'s mirror without bumping version.
    /// Returns `true` if any block changed on screen.
    pub(super) fn apply_text_response(
        &mut self,
        app: &mut App,
        context_id: ContextId,
        response: &kaijutsu_types::TextReadResponse,
    ) -> bool {
        let Some(view) = app.views.get_mut(&context_id) else {
            return false;
        };
        let state = self.text_states.entry(context_id).or_default();
        let (changed, needs_refetch) = state.apply_response(&mut view.mirror, response);
        let backoff = if needs_refetch { 0 } else { response.next_poll_ms };
        self.set_text_backoff_ms(context_id, backoff);
        !changed.is_empty()
    }

    /// Forward `rx`'s deliveries into the loop's channel, tagged with the
    /// context they belong to, until the feed ends or [`Self::stop`] aborts
    /// it. A second call for the same context replaces the first task.
    fn pump(&mut self, context_id: ContextId, mut rx: mpsc::Receiver<FeedEvent>) {
        let tx = self.tx.clone();
        // `tokio::spawn`: both channels are `Send`, so feed forwarding runs on
        // the worker pool without contending with `Terminal::draw` on the
        // main thread's `LocalSet`.
        let task = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if tx.send((context_id, event)).await.is_err() {
                    break;
                }
            }
        });
        if let Some(previous) = self.tasks.insert(context_id, task) {
            previous.abort();
        }
    }

    /// Record a round in flight for `context_id`. Returns its number, and the
    /// receiver that resolves when the round is no longer wanted.
    fn begin_round(&mut self, context_id: ContextId) -> (u64, oneshot::Receiver<()>) {
        self.rounds += 1;
        let number = self.rounds;
        let (cancel, cancelled) = oneshot::channel();
        self.hydrating.insert(context_id, Round { number, _cancel: cancel });
        (number, cancelled)
    }

    /// Take `context_id`'s round out of flight when `number` is its number.
    /// `false` is an answer from a round that was stopped.
    pub(super) fn finish_round(&mut self, context_id: ContextId, number: u64) -> bool {
        let current = self.hydrating.get(&context_id).is_some_and(|round| round.number == number);
        if current {
            self.hydrating.remove(&context_id);
        }
        current
    }

    /// Stop forwarding `context_id`'s feed and let the subscription go.
    ///
    /// Non-blocking: `unsubscribe_context` only touches the actor's own
    /// in-memory map, no wire round trip, so this stays safe to call from
    /// inside `event_loop` without awaiting anything.
    ///
    /// A hydrate in flight for the context ends too, so it cannot subscribe
    /// or unsubscribe behind the next one.
    fn stop(&mut self, context_id: ContextId) {
        self.stale.remove(&context_id);
        self.hydrating.remove(&context_id);
        self.reruns.remove(&context_id);
        self.text_states.remove(&context_id);
        self.text_poll_after.remove(&context_id);
        if let Some(task) = self.tasks.remove(&context_id) {
            task.abort();
        }
        self.actor.unsubscribe_context(context_id);
    }
}

/// Subscribe to a context's feed, hydrate its mirror, and forward its
/// deliveries into the shared loop channel.
///
/// The key path's way in: a switch to a cold context hydrates it here and
/// then shows it. A context already watched is a no-op, and so is one the
/// hot set is already hydrating in the background ([`Feeds::hydrating`]) —
/// that round lands through the loop's own arm a moment later and the
/// transcript fills then, which is the same wait a hydrate here would have
/// cost.
pub(super) async fn watch_context(
    bridge: &KernelBridge,
    app: &mut App,
    context_id: ContextId,
    feeds: &mut Feeds,
) -> Result<()> {
    if app.views.contains_key(&context_id) || feeds.hydrating.contains_key(&context_id) {
        return Ok(());
    }
    let (mirror, rx) = bridge.hydrate_context(context_id).await?;
    adopt(app, feeds, context_id, mirror, rx);
    Ok(())
}

/// Take a hydrated context into the client: its mirror becomes a view and
/// its feed starts forwarding.
///
/// The one place a context becomes resident, whether a switch hydrated it on
/// the key path or the hot set hydrated it in the background. The log line
/// is one per context made resident, which is what a probe counts to tell a
/// hydrate from a redraw.
pub(super) fn adopt(
    app: &mut App,
    feeds: &mut Feeds,
    context_id: ContextId,
    mirror: kaijutsu_client::ContextMirror,
    rx: mpsc::Receiver<FeedEvent>,
) {
    app.views.insert(context_id, ContextView::new(mirror));
    feeds.pump(context_id, rx);
    tracing::debug!(context = %context_id.short(), "watching context feed");
}

/// What one hydrate round answers for a context: a context newly watched
/// carries a fresh feed receiver along with its mirror
/// ([`KernelBridge::hydrate_context`], [`start_hydrate`]); a context already
/// watched, rebuilt after `FeedEvent::Resubscribed`, keeps the receiver it
/// already has and carries only a snapshot ([`KernelBridge::rehydrate_context`],
/// [`start_rehydrate`]) — the landing arm applies it to the SAME mirror
/// ([`land_rehydrate`]) rather than building a new one, since that mirror
/// switched to buffering before the round started and must filter what it
/// buffered against this exact snapshot. Each carries its own `Result`, so a
/// failure says which kind of request it was.
pub(super) enum HydrateOutcome {
    Fresh(Result<(kaijutsu_client::ContextMirror, mpsc::Receiver<FeedEvent>)>),
    Rebuilt(Result<(Vec<kaijutsu_types::BlockSnapshot>, u64)>),
}

/// One hydrate or rehydrate answered in the background: the id asked for, the
/// [`Round::number`] it was asked under, and what the kernel answered.
pub(super) type Hydrated = (ContextId, u64, HydrateOutcome);

/// The contexts a round hydrates: every hot context this client is not
/// watching and is not already hydrating. Pure, so a test can ask what a
/// round would take on without a kernel.
fn hydrate_round(app: &App, in_flight: &std::collections::HashMap<ContextId, Round>) -> Vec<ContextId> {
    app.unwatched_hot()
        .into_iter()
        .filter(|id| !in_flight.contains_key(id))
        .collect()
}

/// Hydrate all missing hot-set contexts sequentially in one background task
/// so key handling doesn't queue behind kernel round trips.
pub(super) fn start_hydrate(bridge: &KernelBridge, app: &App, feeds: &mut Feeds) {
    let round: Vec<_> = hydrate_round(app, &feeds.hydrating)
        .into_iter()
        .map(|context_id| {
            let (number, cancelled) = feeds.begin_round(context_id);
            (context_id, number, cancelled)
        })
        .collect();
    if round.is_empty() {
        return;
    }
    let bridge = bridge.clone();
    let tx = feeds.hydrated_tx.clone();
    tokio::spawn(async move {
        let remaining = round.iter().map(|(id, number, _)| (*id, *number)).collect();
        let mut guard = HydrateGuard { remaining, tx: tx.clone(), wrap: fresh_failed };
        for (context_id, number, cancelled) in round {
            // `biased`, so a context stopped before its turn is never asked
            // for: a late subscribe would replace the next round's.
            let hydrated = tokio::select! {
                biased;
                _ = cancelled => None,
                hydrated = bridge.hydrate_context(context_id) => Some(hydrated),
            };
            if let Some(hydrated) = hydrated
                && tx.send((context_id, number, HydrateOutcome::Fresh(hydrated))).await.is_err()
            {
                break;
            }
            guard.remaining.retain(|(id, _)| *id != context_id);
        }
    });
}

/// Ask for one watched context's mirror to be rebuilt after
/// `FeedEvent::Resubscribed`, off the loop — [`start_hydrate`]'s twin for a
/// context that is already resident rather than one the hot set is missing.
/// `rehydrate_context` does not re-subscribe (the actor already
/// re-subscribed on the reconnect and this client keeps the same receiver,
/// `KernelBridge::hydrate_context`'s doc comment) and does not build a
/// mirror either: only a snapshot comes back — [`HydrateOutcome::Rebuilt`]
/// carries that — for the landing arm to apply to the SAME mirror the
/// caller already put into buffering mode
/// ([`ContextMirror::begin_rehydrate`]) before calling this.
///
/// Guarded by the same [`Feeds::hydrating`] set `start_hydrate` uses: a
/// second `Resubscribed` for a context already being rebuilt waits for that
/// round instead of racing it.
fn start_rehydrate(bridge: &KernelBridge, context_id: ContextId, feeds: &mut Feeds) {
    if feeds.hydrating.contains_key(&context_id) {
        return;
    }
    let (number, cancelled) = feeds.begin_round(context_id);
    let bridge = bridge.clone();
    let tx = feeds.hydrated_tx.clone();
    // `tokio::spawn`, not `spawn_local` like `Feeds::pump`: this task only
    // touches the `Send` `KernelBridge`/`ActorHandle` and plain data, no
    // Cap'n Proto types, so it does not need the caller's `LocalSet`.
    tokio::spawn(async move {
        let mut guard = HydrateGuard { remaining: vec![(context_id, number)], tx: tx.clone(), wrap: rebuilt_failed };
        let rehydrated = tokio::select! {
            biased;
            _ = cancelled => None,
            rehydrated = bridge.rehydrate_context(context_id) => Some(rehydrated),
        };
        match rehydrated {
            Some(rehydrated) => {
                if tx.send((context_id, number, HydrateOutcome::Rebuilt(rehydrated))).await.is_ok() {
                    guard.remaining.clear();
                }
            }
            None => guard.remaining.clear(),
        }
    });
}

/// Answers the loop for every id a round did not reach.
///
/// A round that panics, or is dropped because the runtime is going away,
/// would otherwise leave its ids in [`Feeds::hydrating`] for the life of the
/// session, and those contexts could never go resident again — a switch to
/// one would wait forever on a round that ended. The guard sends an `Err`
/// for each id still outstanding as it drops, which the loop's own error arm
/// clears.
struct HydrateGuard {
    /// The round's ids and round numbers, each removed once its own answer
    /// has been sent or it was stopped.
    remaining: Vec<(ContextId, u64)>,
    tx: mpsc::Sender<Hydrated>,
    /// How a stranded id's error is wrapped for the landing arm:
    /// [`fresh_failed`] for [`start_hydrate`]'s round, [`rebuilt_failed`] for
    /// [`start_rehydrate`]'s single id — the two ask the kernel for
    /// different things and the landing arm's `Err` handling differs
    /// accordingly.
    wrap: fn(anyhow::Error) -> HydrateOutcome,
}

impl Drop for HydrateGuard {
    fn drop(&mut self) {
        for (context_id, number) in self.remaining.drain(..) {
            // `try_send`, because a `Drop` cannot await. The channel holds
            // more slots than a round has answers to give, so a full channel
            // means the loop has stopped draining it — it is shutting down,
            // and a stranded id no longer matters. It is said out loud
            // rather than swallowed either way.
            let answer = (self.wrap)(anyhow::anyhow!(
                "the hydrate round ended before {} was answered",
                context_id.short()
            ));
            if self.tx.try_send((context_id, number, answer)).is_err() {
                tracing::warn!(
                    context = %context_id.short(),
                    "a hydrate answer was dropped; the context stays marked in flight"
                );
            }
        }
    }
}

fn fresh_failed(e: anyhow::Error) -> HydrateOutcome {
    HydrateOutcome::Fresh(Err(e))
}

fn rebuilt_failed(e: anyhow::Error) -> HydrateOutcome {
    HydrateOutcome::Rebuilt(Err(e))
}

/// Tell the player a hot context would not hydrate: on the status row when
/// it is the one on screen, and on the stage when it is a track's score.
/// Returns whether anything on screen changed.
pub(super) fn note_hydrate_failure(app: &mut App, context_id: ContextId, error: &anyhow::Error) -> bool {
    let mut changed = false;
    if app.current == Some(context_id) {
        app.note(format!("cannot watch {}: {error}", app.label_for(context_id)));
        changed = true;
    }
    if app.track_infos.iter().any(|t| t.score_context_id == context_id)
        && let Some(stage) = app.overlay.stage_mut()
    {
        stage.hydrate_failed(context_id, error.to_string());
        changed = true;
    }
    changed
}

/// Drop every watched context that has left the hot set, and stop its feed.
/// No kernel call, so a key path may run it.
///
/// The forwarder goes first and the view second: a delivery that reached the
/// loop before the abort finds no view and is discarded ([`apply_feed`]), and
/// nothing can start forwarding into a view that is on its way out.
pub(super) fn release_cold(app: &mut App, feeds: &mut Feeds) {
    for context_id in app.cold_contexts() {
        feeds.stop(context_id);
        // A stopped round answers nothing, so its notice comes down here.
        if app.notice() == Some(hydrating_notice(app, context_id).as_str()) {
            app.clear_notice();
        }
        app.release(context_id);
        tracing::debug!(context = %context_id.short(), "released a cold context");
    }
}

pub(super) fn mark_turn_liveness(app: &mut App, event: &ServerEvent) -> bool {
    app.turns.observe(event, &mut app.contexts)
}

/// Apply one feed event to its mirror.
///
/// `Resubscribed` switches the existing mirror into buffering mode before
/// starting a background rehydrate so mid-flight deliveries wait for the snapshot.
pub(super) fn apply_feed(
    bridge: &KernelBridge,
    app: &mut App,
    context_id: ContextId,
    event: FeedEvent,
    feeds: &mut Feeds,
) {
    if apply_delivery(app, feeds, context_id, event) == Rehydrate::Needed
        && let Some(view) = app.views.get_mut(&context_id)
    {
        view.mirror.begin_rehydrate();
        // A round already in flight read its snapshot before this
        // request; `start_rehydrate` would drop the request, so remember
        // it for when that round lands.
        if feeds.hydrating.contains_key(&context_id) {
            feeds.stale.insert(context_id);
        }
        start_rehydrate(bridge, context_id, feeds);
    }
}

/// Run the rehydrate a landed round left owing ([`Feeds::stale`]): the
/// mirror asked again mid-round, so the snapshot just applied may predate
/// deliveries it dropped. A released context has nothing to refresh.
pub(super) fn rerun_if_stale(bridge: &KernelBridge, app: &mut App, context_id: ContextId, feeds: &mut Feeds) {
    if !feeds.stale.remove(&context_id) {
        return;
    }
    if !app.views.contains_key(&context_id) {
        return;
    }
    let reruns = feeds.reruns.entry(context_id).or_insert(0);
    if *reruns >= MAX_RERUNS {
        feeds.reruns.remove(&context_id);
        app.note(format!(
            "{} keeps changing faster than it can refresh; the view may be stale. Ctrl+A <digit> reattaches",
            app.label_for(context_id)
        ));
        return;
    }
    *reruns += 1;
    if let Some(view) = app.views.get_mut(&context_id) {
        view.mirror.begin_rehydrate();
        start_rehydrate(bridge, context_id, feeds);
    }
}

/// Whether a delivery left a rehydrate for the caller — the one thing in a
/// feed event that needs the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rehydrate {
    No,
    Needed,
}

/// Delivery handling that needs no kernel call; drops deliveries for released
/// contexts (picker activity rides the kernel-wide `ServerEvent` stream).
fn apply_delivery(
    app: &mut App,
    feeds: &mut Feeds,
    context_id: ContextId,
    event: FeedEvent,
) -> Rehydrate {
    if !app.views.contains_key(&context_id) {
        tracing::debug!(
            context = %context_id.short(),
            "a delivery for a context with no view; dropped"
        );
        return Rehydrate::No;
    }
    match event {
        FeedEvent::Changed(delivery) => {
            for change in delivery.changes() {
                // A block the kernel dropped will never render again, so its
                // wrapped lines go with it.
                match change {
                    kaijutsu_client::ContextChange::BlockDeleted { block_id } => {
                        app.wrap.forget(block_id);
                        if let Some(state) = feeds.text_states.get_mut(&context_id) {
                            state.note_block_deleted(block_id);
                        }
                    }
                    kaijutsu_client::ContextChange::TextReplaced { block_id, .. } => {
                        if let Some(state) = feeds.text_states.get_mut(&context_id) {
                            state.note_text_replaced(block_id);
                        }
                    }
                    kaijutsu_client::ContextChange::BlockInserted { block, .. } => {
                        feeds.text_states.entry(context_id).or_default().note_block_inserted(block);
                    }
                    _ => {}
                }
                app.apply_collapse_change(context_id, change);
            }
            let mut hydrated = false;
            let mut rejected = false;
            if let Some(view) = app.views.get_mut(&context_id) {
                if let Err(e) = view.mirror.receive(delivery) {
                    // A mirror that rejected a delivery refuses every later
                    // one until a snapshot lands, so the transcript would
                    // freeze: ask for the snapshot.
                    tracing::warn!(context = %context_id.short(), error = %e, "mirror rejected a delivery; rehydrating");
                    rejected = true;
                }
                view.auto_fold();
                hydrated = view.mirror.is_hydrated();
            }
            // While buffering (`ContextMirror::begin_rehydrate`), the
            // mirror's draft text and version are frozen at the
            // pre-reconnect state. That is harmless for the context already
            // on screen — `Compose::reconcile` refuses a version older than
            // its own `acked` — but `switch_seat`'s `read_input` resets
            // `acked` to 0 when the player switches onto this context
            // mid-round (`compose::Compose::load_draft`), so a stale
            // reconcile here is no longer refused and would overwrite the
            // freshly loaded draft with the frozen one. `land_rehydrate`
            // reconciles again once the snapshot applies.
            if hydrated {
                reconcile_draft(app, context_id);
            }
            if rejected {
                return Rehydrate::Needed;
            }
        }
        FeedEvent::Resubscribed => return Rehydrate::Needed,
        FeedEvent::Terminated { reason, .. } => {
            // The subscriber fell behind and this receiver is dead. Stop the
            // forwarder and drop the view so the next switch re-subscribes
            // from scratch, and the wraps with it.
            feeds.stop(context_id);
            app.release(context_id);
            // A context with no view renders nothing — no transcript, no
            // stream — so name the gesture that re-subscribes rather than
            // the prefix alone. Any switch does it, including a switch to
            // the seat already on screen.
            app.note(format!(
                "{} feed ended ({reason:?}); Ctrl+A <digit> reattaches",
                app.label_for(context_id)
            ));
        }
    }
    Rehydrate::No
}

/// Land a rebuilt snapshot once [`start_rehydrate`]'s answer comes back
/// through `hydrated_rx` — applied to the SAME mirror the actor already
/// re-subscribed for this client ([`FeedEvent::Resubscribed`]) put into
/// buffering mode before the round started
/// ([`kaijutsu_client::ContextMirror::begin_rehydrate`]), so whatever
/// buffered mid-round is filtered against this exact snapshot rather than
/// applied to — and lost with — a wholesale replacement mirror.
///
/// Returns whether anything changed on screen. The context can have been
/// released while the round was in flight; a snapshot with no view to land
/// on is dropped the same way an ordinary feed delivery is when its view is
/// gone ([`apply_delivery`]) — every other exit from this function posts its
/// own notice (below, and [`abandon_rehydrate`]), which is what stands in
/// for clearing a stale `hydrating_notice`; this one posts nothing, so it
/// takes that notice down itself if it is the one still showing, rather
/// than leave the status row claiming a round is running that has already
/// answered with nowhere to land. A snapshot that fails to apply —
/// `MirrorError`, from something buffered during the round that the
/// snapshot's version does not cover — would otherwise leave the mirror
/// buffering forever with no round ever coming to finish it, so this
/// releases the view instead, the same recovery `FeedEvent::Terminated`
/// already gives a feed that cannot continue: the next switch re-subscribes
/// and hydrates from scratch.
pub(super) fn land_rehydrate(
    app: &mut App,
    feeds: &mut Feeds,
    context_id: ContextId,
    blocks: Vec<kaijutsu_types::BlockSnapshot>,
    version: u64,
) -> bool {
    let Some(view) = app.views.get_mut(&context_id) else {
        // The switch that waited for this round may have posted
        // `hydrating_notice` before the release; nothing else is ever
        // coming to answer it, so it comes down here the same way a
        // successful adopt already takes it down for a fresh hydrate.
        if app.notice() == Some(hydrating_notice(app, context_id).as_str()) {
            app.clear_notice();
            return true;
        }
        return false;
    };
    let applied = view.mirror.apply_snapshot(blocks, version);
    if applied.is_ok() {
        view.auto_fold();
    }
    match applied {
        Ok(()) => {
            reconcile_draft(app, context_id);
            // A rerun is owed: the recovery is not over, and
            // `rerun_if_stale` speaks for it.
            if !feeds.stale.contains(&context_id) {
                feeds.reruns.remove(&context_id);
                app.note("context rehydrated");
            }
        }
        Err(e) => abandon_rehydrate(app, feeds, context_id, e),
    }
    true
}

/// Give up on a context's rehydrate: a failed round trip
/// ([`HydrateOutcome::Rebuilt`]'s own `Err`) or a snapshot that landed but
/// would not apply ([`land_rehydrate`]'s `MirrorError`). Either way the
/// mirror is stuck in the buffering mode `ContextMirror::begin_rehydrate`
/// put it in with no round left in flight to end it, so retrying is not
/// bounded (nothing here caps how many times a persistent failure would be
/// retried) and waiting is not recoverable on its own — releasing is. The
/// same recovery `FeedEvent::Terminated` already gives a feed that cannot
/// continue: the next switch re-subscribes and hydrates from scratch.
pub(super) fn abandon_rehydrate(app: &mut App, feeds: &mut Feeds, context_id: ContextId, error: impl std::fmt::Display) {
    feeds.stop(context_id);
    app.release(context_id);
    app.note(format!(
        "{} could not finish reconnecting: {error}; Ctrl+A <digit> reattaches",
        app.label_for(context_id)
    ));
}

/// Draw the compose line from kernel state rather than from the local buffer
/// alone. The draft is an ordinary block on the same change feed, so a
/// sibling typing into it — or submitting it, leaving no draft block for this
/// principal — arrives here with every other block edit.
fn reconcile_draft(app: &mut App, context_id: ContextId) {
    if app.current != Some(context_id) || app.principal.is_none() {
        return;
    }
    let Some(view) = app.views.get(&context_id) else {
        return;
    };
    let version = view.mirror.version();
    match app.current_draft() {
        Some((text, v)) => {
            app.compose.reconcile(&text, v);
        }
        None => {
            app.compose.reconcile("", version);
        }
    }
}

/// Mark a context as having moved since it was last on screen — screen's `@`
/// flag. Returns whether anything changed.
pub(super) fn mark_activity(app: &mut App, event: &ServerEvent) -> bool {
    let context_id = match event {
        ServerEvent::BlockInserted { context_id, .. }
        | ServerEvent::BlockStatusChanged { context_id, .. }
        | ServerEvent::BlockOutputChanged { context_id, .. }
        | ServerEvent::BlockMetadataChanged { context_id, .. } => *context_id,
        _ => return false,
    };
    if app.current == Some(context_id) {
        return false;
    }
    match app.views.get_mut(&context_id) {
        Some(view) if !view.activity => {
            view.activity = true;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::compose::Compose;
    use crate::run::seat::hydrating_notice;
    use kaijutsu_client::{
        ContextChange, ContextDelivery, ContextMirror, TurnCompletedStopReason, TurnOrigin, VersionedChange,
    };
    use kaijutsu_types::{BlockId, BlockSnapshot, PrincipalId, Role};

    /// Watch a context with an empty mirror — what `watch_context` leaves
    /// behind, without a kernel to hydrate from.
    pub(in crate::run) fn watched(app: &mut App, id: ContextId) {
        app.views.insert(id, ContextView::new(ContextMirror::new(id)));
    }

    // Turn liveness

    #[test]
    fn turn_liveness_finishing_one_admission_preserves_the_next() {
        let context_id = ContextId::new();
        let principal_id = PrincipalId::new();
        let mut app = App::new("player");
        let first = kaijutsu_types::TurnId::new();
        let second = kaijutsu_types::TurnId::new();
        for turn_id in [first, second] {
            mark_turn_liveness(&mut app, &ServerEvent::TurnStarted { turn_id, context_id, principal_id });
        }
        for turn_id in [first, second] {
            mark_turn_liveness(&mut app, &ServerEvent::TurnFailed {
                turn_id, context_id, principal_id, error: "stream ended".into(), origin: TurnOrigin::Interactive,
            });
            assert_eq!(app.any_turn_running(), turn_id == first);
        }
    }

    #[test]
    fn turn_liveness_resets_on_reconnect_and_survives_later_document_repair() {
        let mut app = App::new("player");
        let id = ContextId::new();
        watched(&mut app, id);
        let (mut feeds, _rx) = feeds_for_test();
        app.mark_turn_running(id);
        assert!(mark_turn_liveness(&mut app, &ServerEvent::Reconnected));
        assert!(!app.any_turn_running());
        let other = ContextId::new();
        app.mark_turn_running(other);
        app.views.get_mut(&id).unwrap().mirror.begin_rehydrate();
        assert!(land_rehydrate(&mut app, &mut feeds, id, vec![], 7));
        assert!(app.turn_running(other));
    }

    #[test]
    fn turn_started_marks_the_context_running() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        let event = ServerEvent::TurnStarted { turn_id: kaijutsu_types::TurnId::new(), context_id: id, principal_id: PrincipalId::new() };
        assert!(mark_turn_liveness(&mut app, &event));
        assert!(app.turn_running(id));
    }

    #[test]
    fn turn_completed_clears_a_running_context() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.mark_turn_running(id);
        let event = ServerEvent::TurnCompleted {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: id,
            principal_id: PrincipalId::new(),
            output_block_id: None,
            stop_reason: TurnCompletedStopReason::EndTurn,
            origin: TurnOrigin::Interactive,
        };
        assert!(mark_turn_liveness(&mut app, &event));
        assert!(!app.turn_running(id));
    }

    #[test]
    fn turn_failed_also_clears_a_running_context() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.mark_turn_running(id);
        let event = ServerEvent::TurnFailed {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: id,
            principal_id: PrincipalId::new(),
            error: "provider stream error".to_string(),
            origin: TurnOrigin::Autonomous,
        };
        assert!(mark_turn_liveness(&mut app, &event));
        assert!(!app.turn_running(id));
    }

    /// A completion for a context nobody marked running is not a bug — the
    /// set just has nothing to remove.
    #[test]
    fn turn_completed_for_a_context_with_no_known_running_turn_is_a_no_op() {
        let mut app = App::new("ann");
        let event = ServerEvent::TurnCompleted {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            output_block_id: None,
            stop_reason: TurnCompletedStopReason::EndTurn,
            origin: TurnOrigin::Interactive,
        };
        assert!(!mark_turn_liveness(&mut app, &event));
    }

    /// A `Feeds` with no tasks and nowhere to deliver but the test's own
    /// channels — enough for the paths that only read `hydrating` or stop a
    /// forwarder that was never started.
    pub(in crate::run) fn feeds_for_test() -> (Feeds, mpsc::Receiver<Hydrated>) {
        let (tx, _feed_rx) = mpsc::channel::<TaggedFeed>(4);
        let (hydrated_tx, hydrated_rx) = mpsc::channel::<Hydrated>(8);
        // Never answers and nobody reads it: `stop`'s unsubscribe is
        // fire-and-forget, so these tests never wait on it either.
        let (actor, _cmds) = ActorHandle::never_answers_for_test();
        (Feeds::new(tx, hydrated_tx, actor), hydrated_rx)
    }

    // Deliveries for a context that is gone

    /// A release stops the forwarder before dropping the view, so in-flight
    /// deliveries find no view and trigger no notice or rehydrate.
    #[test]
    fn a_delivery_for_a_context_with_no_view_changes_nothing() {
        let gone = ContextId::new();
        let mut app = App::new("ann");
        let (mut feeds, _hydrated) = feeds_for_test();

        let terminated = FeedEvent::Terminated {
            reason: kaijutsu_client::subscriptions::SubscriptionEndReason::SlowSubscriber,
            delivered_version: 7,
        };
        assert_eq!(apply_delivery(&mut app, &mut feeds, gone, terminated), Rehydrate::No);
        assert_eq!(app.notice(), None, "a context that is gone is not named again");
        assert!(app.views.is_empty());

        assert_eq!(
            apply_delivery(&mut app, &mut feeds, gone, FeedEvent::Resubscribed),
            Rehydrate::No,
            "no kernel call for a context with no view"
        );
        assert_eq!(app.notice(), None);
    }

    /// A watched context still takes both: its feed ending says so, and a
    /// resubscribe still asks for the fresh snapshot.
    #[test]
    fn a_delivery_for_a_watched_context_still_lands() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        watched(&mut app, id);
        let (mut feeds, _hydrated) = feeds_for_test();

        assert_eq!(
            apply_delivery(&mut app, &mut feeds, id, FeedEvent::Resubscribed),
            Rehydrate::Needed
        );

        let terminated = FeedEvent::Terminated {
            reason: kaijutsu_client::subscriptions::SubscriptionEndReason::SlowSubscriber,
            delivered_version: 7,
        };
        assert_eq!(apply_delivery(&mut app, &mut feeds, id, terminated), Rehydrate::No);
        assert!(app.views.is_empty(), "the feed ended, so the view went");
        assert!(
            app.notice().is_some_and(|n| n.contains("feed ended")),
            "the player is told how to reattach: {:?}",
            app.notice()
        );
    }

    /// `apply_feed` on `Resubscribed` only asks for a rehydrate
    /// ([`start_rehydrate`]) — it never awaits one. Entering a runtime
    /// without driving it (no `block_on`, no `#[tokio::test]`) proves the
    /// point: `tokio::spawn` inside `apply_feed` needs a runtime context to
    /// register the task, but nothing here ever polls it, so a bridge that
    /// never answers is never asked to.
    #[test]
    fn a_resubscribed_delivery_requests_a_rehydrate_without_awaiting_one() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let _entered = runtime.enter();

        let id = ContextId::new();
        let mut app = App::new("ann");
        watched(&mut app, id);
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();

        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);

        assert!(feeds.hydrating.contains_key(&id), "a rehydrate round was requested");
    }

    /// A `BlockSnapshot` for a mirror this test hydrates by hand — content
    /// and a distinct id, nothing else the mirror looks at.
    fn text_block(context_id: ContextId, seq: u64, content: &str) -> BlockSnapshot {
        BlockSnapshot::text(BlockId::new(context_id, PrincipalId::new(), seq), None, Role::User, content)
    }

    /// The hole a wholesale mirror swap left: the loop keeps draining
    /// `feed_rx` while a rehydrate round is in flight, and a delivery that
    /// lands between the kernel taking its snapshot and this client landing
    /// it must not be applied to — and then thrown away with — the mirror
    /// the round is about to replace. `apply_feed`'s `Resubscribed` handling
    /// puts the SAME mirror into buffering mode first
    /// (`ContextMirror::begin_rehydrate`), so a delivery the eventual
    /// snapshot does not cover waits for it instead of being lost.
    #[test]
    fn a_delivery_mid_rehydrate_survives_a_snapshot_that_predates_it() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let _entered = runtime.enter();

        let id = ContextId::new();
        let a = text_block(id, 1, "a");
        let mut app = App::new("ann");
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![a.clone()], 5).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();

        // The reconnect: puts the existing mirror into buffering mode and
        // requests a rehydrate round (never driven here — see the test
        // above).
        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);

        // A delivery lands mid-round, at a version past what the snapshot
        // below was read at.
        let x = text_block(id, 2, "x");
        let changed = FeedEvent::Changed(ContextDelivery {
            context_id: id,
            events: vec![VersionedChange {
                version: 8,
                change: ContextChange::BlockInserted { block: Box::new(x.clone()), after_id: Some(a.id) },
            }],
            version: 8,
        });
        apply_feed(&bridge, &mut app, id, changed, &mut feeds);

        // The round's own answer: the kernel's state as read at version 7 —
        // before the version-8 insert above.
        assert!(land_rehydrate(&mut app, &mut feeds, id, vec![a.clone()], 7));

        let ids: Vec<_> =
            app.views.get(&id).expect("the view survives a successful rehydrate").mirror.blocks().iter().map(|b| b.id).collect();
        assert!(ids.contains(&x.id), "the version-8 delivery must not be lost: {ids:?}");
    }

    /// A `BufferOverflow` mid-round drops the mirror's buffer, and the
    /// running round's snapshot was read before those deliveries: landing it
    /// alone would leave the transcript short. The round must be re-run.
    #[test]
    fn an_overflow_during_a_rehydrate_reruns_it_when_the_round_lands() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let _entered = runtime.enter();

        let id = ContextId::new();
        let a = text_block(id, 1, "a");
        let mut app = App::new("ann");
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![a.clone()], 5).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();

        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);
        assert!(feeds.hydrating.contains_key(&id));

        let change = |version| {
            FeedEvent::Changed(ContextDelivery {
                context_id: id,
                events: vec![VersionedChange {
                    version,
                    change: ContextChange::TextReplaced { block_id: a.id, content: "x".into() },
                }],
                version,
            })
        };
        for version in 6..=(5 + kaijutsu_client::MAX_BUFFERED_DELIVERIES as u64 + 1) {
            apply_feed(&bridge, &mut app, id, change(version), &mut feeds);
        }
        assert!(feeds.stale.contains(&id), "the overflow must mark the running round stale");

        // The round lands and is answered; the loop clears `hydrating` first.
        feeds.hydrating.remove(&id);
        assert!(land_rehydrate(&mut app, &mut feeds, id, vec![a.clone()], 7));
        rerun_if_stale(&bridge, &mut app, id, &mut feeds);

        assert!(feeds.hydrating.contains_key(&id), "a second round must be in flight");
        assert!(!feeds.stale.contains(&id));
        assert!(!app.views[&id].mirror.is_hydrated(), "the mirror buffers again until the second snapshot");
    }

    /// A context that overflows during every round must settle: after
    /// `MAX_RERUNS` reruns the view says it may be stale and stops, and only
    /// the round that ends a recovery posts "context rehydrated".
    #[test]
    fn a_rehydrate_that_always_overflows_stops_after_a_few_reruns() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let _entered = runtime.enter();
        let id = ContextId::new();
        let a = text_block(id, 1, "a");
        let mut app = App::new("ann");
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![a.clone()], 5).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();
        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);

        let mut reruns = 0;
        loop {
            feeds.stale.insert(id);
            feeds.hydrating.remove(&id);
            assert!(land_rehydrate(&mut app, &mut feeds, id, vec![a.clone()], 7));
            assert!(
                app.notice() != Some("context rehydrated"),
                "an incomplete repair must not announce success"
            );
            rerun_if_stale(&bridge, &mut app, id, &mut feeds);
            if !feeds.hydrating.contains_key(&id) {
                break;
            }
            reruns += 1;
            assert!(reruns <= MAX_RERUNS, "the reruns must be bounded");
        }
        assert_eq!(reruns, MAX_RERUNS);
        let notice = app.notice().expect("the player is told");
        assert!(notice.contains("may be stale") && notice.contains("Ctrl+A"), "{notice}");

        // A later clean landing is a fresh recovery with a fresh budget.
        feeds.hydrating.remove(&id);
        assert!(land_rehydrate(&mut app, &mut feeds, id, vec![a.clone()], 8));
        assert_eq!(app.notice(), Some("context rehydrated"));
    }

    /// A round with no overflow behind it leaves nothing owing.
    #[test]
    fn a_clean_round_is_not_rerun() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let _entered = runtime.enter();
        let id = ContextId::new();
        let mut app = App::new("ann");
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![], 5).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();
        rerun_if_stale(&bridge, &mut app, id, &mut feeds);
        assert!(!feeds.hydrating.contains_key(&id));
    }

    /// Another hole the same buffering window opens: `apply_delivery`'s
    /// `Changed` arm reconciles the compose line against the mirror on every
    /// delivery, even while `ContextMirror::begin_rehydrate` has it frozen at
    /// the pre-reconnect draft and version. For the context already on
    /// screen that freeze is harmless — `Compose::reconcile` refuses a
    /// version older than its own `acked` — but `switch_seat`'s
    /// `read_input` + `Compose::load_draft` resets `acked` to 0 when the
    /// player switches onto a context mid-rehydrate, so the stale reconcile
    /// is no longer refused and overwrites the freshly loaded draft with the
    /// frozen one.
    #[test]
    fn a_changed_delivery_does_not_reconcile_a_buffering_mirrors_frozen_draft() {
        let id = ContextId::new();
        let principal = PrincipalId::new();
        let mut app = App::new("ann");
        app.principal = Some(principal);
        app.current = Some(id);

        let draft_id = BlockId::new(id, principal, 1);
        let mut draft = BlockSnapshot::text(draft_id, None, Role::User, "old");
        draft.status = kaijutsu_types::Status::Draft;
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![draft], 5).unwrap();
        app.views.insert(id, ContextView::new(mirror));

        // The reconnect: freezes the mirror's draft at "old"/version 5.
        app.views.get_mut(&id).unwrap().mirror.begin_rehydrate();

        // The switch onto this context mid-round: `read_input` loads the
        // kernel's fresh draft the way `switch_seat` does, which resets
        // `Compose`'s `acked` to 0 (`compose::Compose::load_draft`).
        app.compose = Compose::over("new");

        // Some other block changes while the round is still in flight.
        let other = BlockId::new(id, PrincipalId::new(), 2);
        let (mut feeds, _hydrated) = feeds_for_test();
        let changed = FeedEvent::Changed(ContextDelivery {
            context_id: id,
            events: vec![VersionedChange {
                version: 9,
                change: ContextChange::TextReplaced { block_id: other, content: "x".into() },
            }],
            version: 9,
        });
        apply_delivery(&mut app, &mut feeds, id, changed);

        assert_eq!(
            app.compose.text(),
            "new",
            "a delivery against a still-buffering mirror must not overwrite the fresh draft"
        );
    }

    /// A mirror rejects further deliveries until a fresh snapshot lands.
    #[test]
    fn a_mirror_that_rejects_a_delivery_asks_for_a_fresh_snapshot() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(Vec::new(), 1).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        let (mut feeds, _hydrated) = feeds_for_test();

        let unknown = BlockId::new(id, PrincipalId::new(), 99);
        let bad = |version| {
            FeedEvent::Changed(ContextDelivery {
                context_id: id,
                events: vec![VersionedChange {
                    version,
                    change: ContextChange::TextReplaced { block_id: unknown, content: "x".into() },
                }],
                version,
            })
        };
        assert_eq!(
            apply_delivery(&mut app, &mut feeds, id, bad(2)),
            Rehydrate::Needed,
            "the delivery the mirror rejected"
        );
        assert_eq!(
            apply_delivery(&mut app, &mut feeds, id, bad(3)),
            Rehydrate::Needed,
            "a poisoned mirror refuses the next delivery too"
        );
    }

    // ────────────────────────────────────────────────────────────────────
    // The draft after a submit (docs/input.md, "Compose")
    // ────────────────────────────────────────────────────────────────────

    /// One change delivered to `id`'s feed at `version`.
    fn deliver(app: &mut App, feeds: &mut Feeds, id: ContextId, version: u64, change: ContextChange) {
        let delivery = ContextDelivery { context_id: id, events: vec![VersionedChange { version, change }], version };
        apply_delivery(app, feeds, id, FeedEvent::Changed(delivery));
    }

    /// `principal`'s draft block in `id` with sequence number `seq`.
    fn draft_block(id: ContextId, principal: PrincipalId, seq: u64, text: &str) -> BlockSnapshot {
        let mut draft = BlockSnapshot::text(BlockId::new(id, principal, seq), None, Role::User, text);
        draft.status = kaijutsu_types::Status::Draft;
        draft
    }

    /// An app on `id` whose mirror is hydrated at version 3 with no draft
    /// in it, as it is when Enter lands before the first keystroke echoes.
    fn app_on_an_unechoed_draft(id: ContextId, principal: PrincipalId) -> App {
        let mut app = App::new("ann");
        app.principal = Some(principal);
        app.current = Some(id);
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![], 3).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        app.compose = Compose::over("");
        app
    }

    /// A shell submit answers with its command block, which the kernel
    /// numbers after the draft it ran, so the draft's late echo is skipped
    /// even though the mirror never showed it before the submit.
    #[test]
    fn a_draft_the_mirror_had_not_seen_at_submit_is_not_restored() {
        let id = ContextId::new();
        let principal = PrincipalId::new();
        let mut app = app_on_an_unechoed_draft(id, principal);
        app.mark_submitted(BlockId::new(id, principal, 9)); // the shell submit's command block
        app.compose.reset();
        let draft = draft_block(id, principal, 1, "echo hi");
        let (mut feeds, _h) = feeds_for_test();
        deliver(&mut app, &mut feeds, id, 10, ContextChange::BlockInserted { block: Box::new(draft.clone()), after_id: None });
        let after_insert = app.compose.text();
        deliver(&mut app, &mut feeds, id, 11, ContextChange::BlockDeleted { block_id: draft.id });
        assert_eq!((after_insert.as_str(), app.compose.text().as_str()), ("", ""));
    }

    /// The player starts the next draft before the submitted one's insert
    /// and delete have arrived. The old text never replaces theirs, and the
    /// new draft, numbered after the submit, is read again once it echoes.
    #[test]
    fn a_draft_typed_right_after_a_submit_keeps_its_text() {
        let id = ContextId::new();
        let principal = PrincipalId::new();
        let mut app = app_on_an_unechoed_draft(id, principal);
        app.mark_submitted(BlockId::new(id, principal, 9));
        app.compose = Compose::over("x");
        let generation = app.compose.sent();
        let (mut feeds, _h) = feeds_for_test();
        let old = draft_block(id, principal, 1, "echo hi");
        deliver(&mut app, &mut feeds, id, 10, ContextChange::BlockInserted { block: Box::new(old.clone()), after_id: None });
        assert_eq!(app.compose.text(), "x", "the submitted draft's echo");
        deliver(&mut app, &mut feeds, id, 11, ContextChange::BlockDeleted { block_id: old.id });
        assert_eq!(app.compose.text(), "x", "the submitted draft's delete");
        app.compose.landed(generation, Some(13));
        let next = draft_block(id, principal, 10, "x");
        deliver(&mut app, &mut feeds, id, 13, ContextChange::BlockInserted { block: Box::new(next.clone()), after_id: None });
        assert_eq!(app.current_draft().map(|(text, _)| text).as_deref(), Some("x"), "the new draft is ours to read");
        deliver(&mut app, &mut feeds, id, 14, ContextChange::TextReplaced { block_id: next.id, content: "xy".into() });
        assert_eq!(app.compose.text(), "xy", "a sibling's newer edit to the new draft still lands");
    }

    /// After our submit, a sibling of the same principal starts the next
    /// draft. It is numbered after the submit, so it is the draft, and its
    /// text is newer than anything we sent.
    #[test]
    fn a_siblings_draft_started_after_our_submit_shows() {
        let id = ContextId::new();
        let principal = PrincipalId::new();
        let mut app = app_on_an_unechoed_draft(id, principal);
        app.mark_submitted(BlockId::new(id, principal, 9));
        app.compose.reset();
        let (mut feeds, _h) = feeds_for_test();
        let next = draft_block(id, principal, 10, "from the app");
        deliver(&mut app, &mut feeds, id, 20, ContextChange::BlockInserted { block: Box::new(next), after_id: None });
        assert_eq!(app.compose.text(), "from the app");
    }

    /// A reconnect lands a snapshot instead of the deltas. One taken before
    /// the submitted draft was consumed still holds it; one taken after holds
    /// whatever draft came next.
    #[test]
    fn a_rehydrate_snapshot_does_not_restore_the_submitted_draft() {
        let id = ContextId::new();
        let principal = PrincipalId::new();
        let mut app = app_on_an_unechoed_draft(id, principal);
        app.mark_submitted(BlockId::new(id, principal, 9));
        app.compose.reset();
        let (mut feeds, _h) = feeds_for_test();
        app.views.get_mut(&id).unwrap().mirror.begin_rehydrate();
        assert!(land_rehydrate(&mut app, &mut feeds, id, vec![draft_block(id, principal, 1, "echo hi")], 10));
        assert_eq!(app.compose.text(), "", "a snapshot from before the consume");
        app.views.get_mut(&id).unwrap().mirror.begin_rehydrate();
        assert!(land_rehydrate(&mut app, &mut feeds, id, vec![draft_block(id, principal, 10, "next")], 30));
        assert_eq!(app.compose.text(), "next", "a snapshot from after it");
    }

    /// Each context keeps its own submit: a submit in another context while
    /// this one's echo is still on the way does not let the echo back in.
    #[test]
    fn a_submit_elsewhere_does_not_forget_this_contexts_submit() {
        let (a, b) = (ContextId::new(), ContextId::new());
        let principal = PrincipalId::new();
        let mut app = app_on_an_unechoed_draft(a, principal);
        app.mark_submitted(BlockId::new(a, principal, 9));
        app.compose.reset();
        watched(&mut app, b);
        app.current = Some(b);
        app.mark_submitted(BlockId::new(b, principal, 4));
        app.current = Some(a);
        app.compose = Compose::over("");
        let (mut feeds, _h) = feeds_for_test();
        let old = draft_block(a, principal, 1, "echo hi");
        deliver(&mut app, &mut feeds, a, 10, ContextChange::BlockInserted { block: Box::new(old), after_id: None });
        assert_eq!(app.compose.text(), "");
    }

    /// `X` was released (`Terminated` or `release_cold`) while its rehydrate
    /// round was still in flight, and the player switched to it before the
    /// round landed — `switch_seat` posts `hydrating_notice` for exactly
    /// this case. When the round lands there is no view to apply the
    /// snapshot to, so nothing else would ever take that notice down: the
    /// success path a `Fresh` adopt clears it on (`hydrated_rx`'s landing
    /// arm) does not run for a missing view either.
    #[test]
    fn a_landed_rehydrate_with_no_view_clears_a_stale_hydrating_notice() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.note(hydrating_notice(&app, id));
        let (mut feeds, _hydrated) = feeds_for_test();

        assert!(
            land_rehydrate(&mut app, &mut feeds, id, vec![], 5),
            "taking the stale notice down is itself a change worth a redraw"
        );
        assert_eq!(
            app.notice(),
            None,
            "a round with nowhere to land must not leave the status row claiming one is still running"
        );
    }

    /// A round that never answers — a panic, or a runtime going away —
    /// would otherwise strand its ids in `Feeds::hydrating` for the session,
    /// and a switch to one would wait on a round that ended. The guard
    /// answers for every id it did not reach, which the loop's error arm
    /// clears.
    #[test]
    fn a_dropped_hydrate_round_answers_every_id_it_did_not_reach() {
        let (a, b) = (ContextId::new(), ContextId::new());
        let (tx, mut rx) = mpsc::channel::<Hydrated>(8);
        drop(HydrateGuard { remaining: vec![(a, 1), (b, 2)], tx, wrap: fresh_failed });

        let mut answered = Vec::new();
        while let Ok((context_id, _, hydrated)) = rx.try_recv() {
            assert!(
                matches!(hydrated, HydrateOutcome::Fresh(Err(_))),
                "an id the round did not reach is an error, not a mirror"
            );
            answered.push(context_id);
        }
        assert_eq!(answered, vec![a, b], "every outstanding id is answered");
    }

    /// An id whose own answer was already sent is not answered twice: the
    /// round takes it off the guard as it goes.
    #[test]
    fn a_hydrate_round_never_answers_an_id_twice() {
        let (a, b) = (ContextId::new(), ContextId::new());
        let (tx, mut rx) = mpsc::channel::<Hydrated>(8);
        let mut guard = HydrateGuard { remaining: vec![(a, 1), (b, 2)], tx, wrap: fresh_failed };
        guard.remaining.retain(|(id, _)| *id != a);
        drop(guard);

        let mut answered = Vec::new();
        while let Ok((context_id, ..)) = rx.try_recv() {
            answered.push(context_id);
        }
        assert_eq!(answered, vec![b]);
    }

    /// One round takes on every missing hot-set context rather than one per tick.
    #[test]
    fn one_round_hydrates_every_missing_hot_context() {
        let (seen, a, b) = (ContextId::new(), ContextId::new(), ContextId::new());
        let mut app = App::new("ann");
        watched(&mut app, seen);
        app.switch_to(seen);
        app.seats = vec![
            kaijutsu_client::RankedSeat { context_id: a, band: kaijutsu_viz::layout::Band::Active, digit: Some(0) },
            kaijutsu_client::RankedSeat { context_id: b, band: kaijutsu_viz::layout::Band::Active, digit: Some(7) },
        ];

        let (mut feeds, _hydrated) = feeds_for_test();
        let round = hydrate_round(&app, &feeds.hydrating);
        assert_eq!(round, vec![a, b], "both new seats ride the same round");

        // A context already in flight is never asked for twice: the actor
        // keeps one feed sender per context and the second subscribe would
        // orphan the receiver this client kept.
        feeds.begin_round(a);
        assert_eq!(hydrate_round(&app, &feeds.hydrating), vec![b]);
        feeds.begin_round(b);
        assert!(
            hydrate_round(&app, &feeds.hydrating).is_empty(),
            "nothing is asked for while the whole round is in flight"
        );
    }

    #[test]
    fn an_unrelated_event_carries_no_turn_liveness_either() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        let event = ServerEvent::ContextSwitched { context_id: id };
        assert!(!mark_turn_liveness(&mut app, &event));
    }

    /// When a sibling client submits our shared draft (promoting the draft
    /// block out of `Status::Draft` or deleting it), the mirror has no draft
    /// block for our principal anymore; reconciling against that version must
    /// clear our idle compose buffer instead of leaving the submitted text.
    #[test]
    fn a_siblings_submit_clears_our_compose_text() {
        let id = ContextId::new();
        let me = PrincipalId::new();
        let draft_id = BlockId::new(id, me, 1);

        let mut app = App::new("ann");
        app.principal = Some(me);
        let mut draft = BlockSnapshot::text(draft_id, None, Role::User, "hello from sibling");
        draft.status = kaijutsu_types::Status::Draft;
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![draft], 1).unwrap();
        app.views.insert(id, ContextView::new(mirror));
        app.switch_to(id);
        app.compose = Compose::over("hello from sibling");
        app.compose.reconcile("hello from sibling", 1);
        assert_eq!(app.compose.text(), "hello from sibling");

        // Sibling submits the draft: its status transitions to Done at version 2.
        let (actor, _cmds) = ActorHandle::never_answers_for_test();
        let mut feeds = Feeds::new(mpsc::channel(4).0, mpsc::channel(4).0, actor);
        let delivery = ContextDelivery {
            context_id: id,
            events: vec![VersionedChange {
                version: 2,
                change: ContextChange::StatusChanged {
                    block_id: draft_id,
                    status: kaijutsu_types::Status::Done,
                },
            }],
            version: 2,
        };
        apply_delivery(&mut app, &mut feeds, id, FeedEvent::Changed(delivery));
        assert_eq!(
            app.compose.text(),
            "",
            "a sibling's submit must clear our idle compose buffer"
        );
    }

    /// Releasing a context mid-round ends the round, so the context can be
    /// hydrated again at once.
    #[test]
    fn a_context_released_mid_round_can_be_hydrated_again() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let _entered = runtime.enter();
        let id = ContextId::new();
        let mut app = App::new("ann");
        watched(&mut app, id);
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();
        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);
        assert!(feeds.hydrating.contains_key(&id));

        release_cold(&mut app, &mut feeds);

        assert!(app.views.is_empty(), "the context was cold");
        assert!(!feeds.hydrating.contains_key(&id), "no round is owed for a released context");
    }

    /// A stopped round answers nothing, so the release takes down the line
    /// that said the round was running.
    #[test]
    fn releasing_a_context_takes_down_its_hydrating_notice() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        watched(&mut app, id);
        let (mut feeds, _hydrated) = feeds_for_test();
        app.note(hydrating_notice(&app, id));
        release_cold(&mut app, &mut feeds);
        assert_eq!(app.notice(), None);
    }

    /// The answer of a round that a release ended is not the next round's:
    /// it must neither end that round nor land on its mirror.
    #[test]
    fn a_late_answer_from_an_ended_round_is_dropped() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("build a runtime");
        let _entered = runtime.enter();
        let id = ContextId::new();
        let mut app = App::new("ann");
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();
        let mut frame = test_frame();
        watched(&mut app, id);
        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);
        let ended = feeds.hydrating[&id].number;
        release_cold(&mut app, &mut feeds);
        watched(&mut app, id);
        app.views.get_mut(&id).unwrap().mirror.begin_rehydrate();
        apply_feed(&bridge, &mut app, id, FeedEvent::Resubscribed, &mut feeds);

        let old = HydrateOutcome::Rebuilt(Ok((vec![text_block(id, 1, "old")], 3)));
        super::super::arms::on_hydrated(&bridge, &mut app, &mut feeds, &mut frame, (id, ended, old));

        assert!(feeds.hydrating.contains_key(&id), "the new round is still owed");
        assert!(app.views[&id].mirror.blocks().is_empty(), "the old snapshot was not applied");
    }

    /// A round stopped before it reaches a context never subscribes to it: a
    /// late subscribe would take the feed from the round that replaced it.
    #[tokio::test]
    async fn a_round_stopped_before_its_turn_never_subscribes() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.seats = vec![kaijutsu_client::RankedSeat {
            context_id: id,
            band: kaijutsu_viz::layout::Band::Active,
            digit: Some(0),
        }];
        let (actor, mut commands) = ActorHandle::never_answers_for_test();
        let (tx, _feed_rx) = mpsc::channel::<TaggedFeed>(4);
        let (hydrated_tx, mut hydrated_rx) = mpsc::channel::<Hydrated>(8);
        let mut feeds = Feeds::new(tx, hydrated_tx, actor.clone());
        let bridge = KernelBridge::with_actor_for_test(actor);
        start_hydrate(&bridge, &app, &mut feeds);

        feeds.stop(id);

        let wait = std::time::Duration::from_millis(100);
        assert!(commands.recv().await.is_some(), "the unsubscribe");
        assert!(tokio::time::timeout(wait, commands.recv()).await.is_err(), "no subscribe follows it");
        assert!(hydrated_rx.try_recv().is_err(), "a stopped round answers nothing");
    }

    fn test_frame() -> super::super::Frame {
        super::super::Frame {
            tick: tokio::time::interval(std::time::Duration::from_secs(1)),
            dirty: false,
            answer: false,
            last_strip_frame: std::time::Instant::now(),
            presented: Default::default(),
            panic_in_frame: false,
        }
    }

    /// A failed hydrate of the open stage's score context reaches the stage,
    /// where the pane would otherwise say "hydrating" forever.
    #[test]
    fn a_failed_hydrate_of_the_stages_score_context_reaches_the_stage() {
        let score = ContextId::new();
        let mut app = App::new("ann");
        app.track_infos = vec![kaijutsu_client::TrackInfo {
            id: "jam".into(),
            score_context_id: score,
            playing: false,
            playhead_tick: 0,
            period_us: 500_000,
            beats_per_phrase: 16,
            beat_count: 0,
            last_epoch_ns: 0,
            clock_kind: "system".into(),
            attached: vec![score],
        }];
        app.overlay = crate::app::Overlay::Stage(crate::stage::StageModel::new());

        assert!(note_hydrate_failure(&mut app, score, &anyhow::anyhow!("boom")), "the stage needs a redraw");
        assert!(app.overlay.stage().unwrap().hydrate_error_for(score).is_some_and(|e| e.contains("boom")));

        let elsewhere = ContextId::new();
        assert!(!note_hydrate_failure(&mut app, elsewhere, &anyhow::anyhow!("boom")), "not current, not a score");
    }

    /// The hydrate answered after the context left the hot set: nothing
    /// adopts it, but the failure the stage showed is over.
    #[test]
    fn a_hydrate_that_lands_unwanted_still_clears_the_stages_error() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("build a runtime");
        let _entered = runtime.enter();
        let score = ContextId::new();
        let mut app = App::new("ann");
        app.overlay = crate::app::Overlay::Stage(crate::stage::StageModel::new());
        app.overlay.stage_mut().unwrap().hydrate_failed(score, "boom".into());
        assert!(!app.hot_set().contains(&score), "the score context is not hot");
        let (mut feeds, _hydrated) = feeds_for_test();
        let bridge = KernelBridge::never_answers_for_test();
        let mut frame = super::super::Frame {
            tick: tokio::time::interval(std::time::Duration::from_secs(1)),
            dirty: false,
            answer: false,
            last_strip_frame: std::time::Instant::now(),
            presented: Default::default(),
            panic_in_frame: false,
        };
        let (_tx, rx) = mpsc::channel::<FeedEvent>(1);
        let outcome = HydrateOutcome::Fresh(Ok((ContextMirror::new(score), rx)));
        let (round, _cancelled) = feeds.begin_round(score);
        super::super::arms::on_hydrated(&bridge, &mut app, &mut feeds, &mut frame, (score, round, outcome));
        assert_eq!(app.overlay.stage().unwrap().hydrate_error_for(score), None);
    }
}
