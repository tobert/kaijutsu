//! The larger arms of the event loop: what one input event, server event,
//! ledger change, ask landing, refresh round, hydrate landing or tick does.

use std::io::{self, Stdout};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::style::Print;
use crossterm::event::Event;
use kaijutsu_client::ServerEvent;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::app::App;
use crate::asks;
use crate::inflight;
use crate::bridge::KernelBridge;
use crate::refresh;
use crate::render;

use crate::editor;

use super::{Frame, LoopState};
use super::act::{Acted, act, handle_boards_key, handle_diagnostics_key, handle_picker_key, handle_stage_key, paste_text, refresh_boards_after_editor};
use super::overlay_io::{OverlayLanded, land_overlay};
use super::asks_io::{AskLanded, AskReadFor, raise_card, spawn_ask_read, spawn_ask_work};
use super::draw::{observe_beat_sync, present, rearm_beat_wake};
use super::feeds::{Feeds, note_hydrate_failure, HydrateOutcome, Hydrated, abandon_rehydrate, adopt, land_rehydrate, rerun_if_stale, mark_activity, mark_turn_liveness, release_cold, start_hydrate};
use super::probe::ProbePanic;
use super::seat::hydrating_notice;
use super::suspend_client;
use super::surfaces::observe_editor_event;
use super::terminal::TermLock;

/// One terminal event: a key, a paste, a resize or a focus change.
#[allow(clippy::too_many_arguments)]
pub(super) async fn on_input(
    bridge: &KernelBridge,
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    feeds: &mut Feeds,
    term_lock: &TermLock,
    probe_panic: ProbePanic,
    ls: &mut LoopState,
    event: Event,
) -> Result<()> {
    match event {
        Event::Key(key) => {
            ls.frame.dirty = true;
            ls.frame.answer = true;
            // Input only reaches a focused terminal, whatever
            // the last focus report said (`App::saw_input`).
            app.saw_input();
            if key.code == crossterm::event::KeyCode::F(12) {
                match probe_panic {
                    ProbePanic::OnKey => panic!("KAIJUTSU_TUI_PROBE_PANIC: F12 pressed"),
                    ProbePanic::InFrame => ls.frame.panic_in_frame = true,
                    // Never joined, like `Feeds::pump`'s forwarder
                    // or a hydrate round: the loop must notice
                    // this panic through `TASK_PANIC`, not by
                    // unwinding.
                    ProbePanic::InTask => {
                        tokio::task::spawn_local(async {
                            panic!("KAIJUTSU_TUI_PROBE_PANIC: F12 pressed inside a task");
                        });
                    }
                    ProbePanic::Off => {}
                }
            }
            // The prefix is never the picker's or boards' key
            // ([`Keys::claims`]); `act` runs the chord over them, and a
            // full-screen surface (vi editor or diff) always takes priority.
            if !app.screen.is_full_screen() && app.overlay.picker().is_some() && !ls.key_state.keys.claims(&key) {
                handle_picker_key(bridge, app, key, ls.key_state.keys.armed(), feeds).await?;
            } else if !app.screen.is_full_screen() && app.overlay.boards().is_some() && !ls.key_state.keys.claims(&key) {
                handle_boards_key(app, key, ls.key_state.keys.armed());
            } else if !app.screen.is_full_screen() && app.overlay.stage().is_some() && !ls.key_state.keys.claims(&key) {
                handle_stage_key(bridge, app, key, feeds).await?;
            } else if !app.screen.is_full_screen() && app.overlay.diagnostics().is_some() && !ls.key_state.keys.claims(&key) {
                handle_diagnostics_key(app, key, ls.key_state.keys.armed());
            } else if !app.screen.is_full_screen() && app.repl.is_some() && !ls.key_state.keys.claims(&key) {
                let outcome = app.repl.as_mut().expect("checked").handle_key(key);
                match outcome {
                    crate::repl::ReplKeyOutcome::Handled => {}
                    crate::repl::ReplKeyOutcome::Execute(code) => {
                        if let Some(ref repl) = app.repl {
                            let repl_id = repl.repl_id;
                            let actor = bridge.actor().clone();
                            let tx = ls.repl.tx.clone();
                            tokio::task::spawn_local(async move {
                                let result = actor
                                    .repl_exec(repl_id, code)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(super::ReplLanded::Executed { repl_id, result });
                            });
                        }
                    }
                    crate::repl::ReplKeyOutcome::Interrupt => {
                        if let Some(ref repl) = app.repl {
                            spawn_repl_interrupt(bridge.actor().clone(), repl.repl_id, ls.repl.tx.clone());
                        }
                    }
                    crate::repl::ReplKeyOutcome::ResumeClient => {
                        app.repl = None;
                        app.clear_notice();
                    }
                    crate::repl::ReplKeyOutcome::HostSuspend => {
                        suspend_client(terminal, term_lock, app, &mut ls.frame)?;
                    }
                    crate::repl::ReplKeyOutcome::Notice(msg) => {
                        app.note(msg);
                    }
                }
            } else {
                let width = terminal.size()?.width;
                match act(bridge, app, &mut ls.key_state, key, feeds, term_lock, width).await? {
                    Acted::Continue => {}
                    Acted::OpenRepl => {
                        if app.current.is_some_and(|ctx| ls.repl.opening.contains(&ctx)) {
                            suspend_client(terminal, term_lock, app, &mut ls.frame)?;
                        } else if let Some(ctx) = app.current {
                            ls.repl.opening.insert(ctx);
                            let label = format!("kaijutsu-tui ({})", app.label_for(ctx));
                            let actor = bridge.actor().clone();
                            let tx = ls.repl.tx.clone();
                            tokio::task::spawn_local(async move {
                                let result = actor
                                    .repl_attach(ctx, label.clone())
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(super::ReplLanded::Attached {
                                    context_id: ctx,
                                    client_label: label,
                                    result,
                                });
                            });
                        } else {
                            app.note("no context attached");
                        }
                    }
                }
            }
            // Whatever the key wrote to the vi registers goes to the kernel
            // without the key waiting on it.
            app.send_register_writes();
            spawn_ask_work(bridge, app, &ls.asks.read_tx);
            // A switch, an `Esc`, or an answer may leave room for
            // a card; `raise_card` does nothing while one is up.
            raise_card(bridge, app, &ls.asks.read_tx, &mut ls.asks.card_read);
            if std::mem::take(&mut app.roster_changed) {
                ls.refresh.wanted = true;
                ls.refresh.interval.reset_immediately();
            }
        }
        Event::Paste(text) => {
            ls.frame.dirty = true;
            ls.frame.answer = true;
            app.saw_input();
            if paste_targets_repl(app) {
                if let Some(ref mut repl) = app.repl {
                    repl.paste(&text);
                }
            } else {
                paste_text(app, text);
            }
        }
        // The frame is rebuilt at the new size on the next tick:
        // the transcript re-wraps and the band follows.
        Event::Resize(..) => {
            if app.kitty.enabled {
                let px = crate::kitty::query_cell_pixels();
                if px != app.kitty.cell_px {
                    app.kitty.cell_px = px;
                    app.kitty.clear();
                }
            }
            ls.frame.dirty = true;
        }
        // Focus reporting (DECSET 1004). Refocusing redraws current state;
        // losing focus disarms the beat timer and `render::strip_animating`
        // pauses spinner redraws.
        Event::FocusGained => {
            app.focused = true;
            rearm_beat_wake(app, &mut ls.beat);
            ls.frame.dirty = true;
        }
        // Disarm rather than ignoring wakes: missed onsets drop, and
        // `rearm_beat_wake` re-anchors on the live phasor on focus gain.
        Event::FocusLost => {
            app.focused = false;
            ls.beat.wake = None;
        }
        _ => {}
    }
    Ok(())
}

/// Whether a bracketed paste belongs to the REPL surface. A full-screen
/// overlay over a parked REPL (`Ctrl+A t`) owns its keys and refuses paste
/// rather than leaking text into the REPL's prompt.
fn paste_targets_repl(app: &App) -> bool {
    !app.screen.is_full_screen() && app.repl.is_some() && !app.overlay.is_open()
}

/// Ask the kernel to interrupt the REPL's command without blocking the loop;
/// the answer lands as [`super::ReplLanded::Interrupted`].
fn spawn_repl_interrupt(
    actor: kaijutsu_client::ActorHandle,
    repl_id: u64,
    tx: tokio::sync::mpsc::UnboundedSender<super::ReplLanded>,
) {
    tokio::task::spawn_local(async move {
        let result = actor.repl_interrupt(repl_id).await.map_err(|e| e.to_string());
        let _ = tx.send(super::ReplLanded::Interrupted { repl_id, result });
    });
}

/// How the note for an interrupt that did not reach the kernel begins.
const INTERRUPT_FAILED: &str = "repl interrupt failed";

/// Show an interrupt that did not reach the kernel, on the REPL that sent it,
/// and take the note down once a later one arrives.
pub(super) fn land_repl_interrupt(app: &mut App, repl_id: u64, result: std::result::Result<bool, String>) {
    if app.repl.as_ref().is_none_or(|repl| repl.repl_id != repl_id) {
        if let Err(err) = result {
            tracing::warn!(repl_id, "{INTERRUPT_FAILED}, after that REPL was left: {err}");
        }
        return;
    }
    match result {
        Err(err) => app.note(format!("{INTERRUPT_FAILED}: {err}")),
        Ok(_) if app.notice().is_some_and(|n| n.starts_with(INTERRUPT_FAILED)) => app.clear_notice(),
        Ok(_) => {}
    }
}

/// One kernel event off the actor's broadcast, or the lag or close that
/// stands in for it.
pub(super) async fn on_server_event(
    bridge: &KernelBridge,
    app: &mut App,
    frame: &mut Frame,
    refresh: &mut super::Refresh,
    received: Result<ServerEvent, tokio::sync::broadcast::error::RecvError>,
) {
    let event = match received {
        Ok(event) => event,
        // A lag drops events unseen, and among them may be the
        // `TurnCompleted` that would have cleared a turn flag.
        // The client no longer knows what is running; say so and
        // forget rather than carry a flag nothing will clear.
        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
            app.forget_turn_liveness();
            app.invalidate_own_root_console();
            app.refresh_picker(kaijutsu_types::now_millis());
            refresh.wanted = true;
            refresh.interval.reset_immediately();
            // The register writer reads the kernel's copy once queued writes
            // have landed; `register_outbox::land` says how it went.
            app.send_register_writes();
            app.note(match app.register_puts.refresh_after_lost_events(n) {
                Ok(()) => format!("{n} kernel events lost; refreshing turn activity and registers"),
                Err(err) => format!(
                    "{n} kernel events lost; refreshing turn activity; registers not refreshed: {err}"
                ),
            });
            frame.dirty = true;
            return;
        }
        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
    };
    // Whether anything the open picker's rows read just moved: the `@`
    // flag, a turn's liveness, a tail line.
    let mut picker_stale = false;
    if mark_activity(app, &event) {
        frame.dirty = true;
        picker_stale = true;
    }
    let turn_changed = mark_turn_liveness(app, &event);
    if turn_changed {
        frame.dirty = true;
        picker_stale = true;
    }
    if matches!(event, ServerEvent::Reconnected) {
        app.invalidate_own_root_console();
        picker_stale = true;
        frame.dirty = true;
    }
    if matches!(event, ServerEvent::Reconnected)
        || (turn_changed && matches!(event, ServerEvent::TurnCompleted { .. } | ServerEvent::TurnFailed { .. }))
    {
        refresh.wanted = true;
        refresh.interval.reset_immediately();
    }
    // Another client's yank or delete, between keys: the registers take it,
    // the clipboard does not.
    if let ServerEvent::RegisterWrite { write, .. } = &event {
        app.apply_register_push(write);
        frame.dirty = true;
    }
    if observe_editor_event(bridge, app, &event).await {
        frame.dirty = true;
        // An editor push is the answer to a key, ours or a peer's.
        frame.answer = true;
        if matches!(event, ServerEvent::EditorClosed { .. }) && app.overlay.boards().is_some() {
            refresh_boards_after_editor(app);
        }
    }
    // Picker tail buffer observes every context, not only watched ones.
    if app.tails.observe(&event, kaijutsu_types::now_millis()) {
        frame.dirty = true;
        picker_stale = true;
    }
    if picker_stale && app.overlay.picker().is_some() {
        app.refresh_picker(kaijutsu_types::now_millis());
    }
    if let ServerEvent::BeatSync { context_id, beat_ref } = &event {
        observe_beat_sync(app, *context_id, *beat_ref, bridge.actor().kernel_now_ns());
        frame.dirty = true;
    }
}

/// The connection status changed.
pub(super) fn on_status_changed(app: &mut App, ls: &mut LoopState) {
    let connection = ls.status.borrow().clone();
    editor::leave_on_disconnect(app, &connection);
    // Leaving `Connected` means the event stream is broken: any
    // turn end that happens before the next subscribe is never
    // seen, so what this client believed is forgotten with it.
    if !matches!(connection, kaijutsu_client::ConnectionStatus::Connected { .. }) {
        app.invalidate_own_root_console();
        if app.forget_turn_liveness() {
            app.note("kernel connection lost; turn liveness reset");
        }
        app.refresh_picker(kaijutsu_types::now_millis());
    }
    app.connection = Some(connection);
    // The actor reads the ledger before it reports `Connected`,
    // so an unsynced ledger here is a listing or subscription
    // that failed: the asks on screen stop moving, and the
    // player is told rather than left to trust them.
    if matches!(app.connection, Some(kaijutsu_client::ConnectionStatus::Connected { .. }))
        && !ls.ledger.borrow().synced
    {
        app.note("cannot follow the approval ledger; asks on screen may be stale");
    }
    ls.frame.dirty = true;
}

/// The approval ledger changed.
pub(super) fn on_ledger_changed(bridge: &KernelBridge, app: &mut App, term_lock: &TermLock, ls: &mut LoopState) -> Result<()> {
    let folded = {
        let state = ls.ledger.borrow_and_update();
        asks::fold_ledger(app, &state)
    };
    if let Some(fold) = folded {
        if let Some(request_id) = fold.answered {
            spawn_ask_read(bridge, &ls.asks.read_tx, request_id, AskReadFor::Answered);
        }
        raise_card(bridge, app, &ls.asks.read_tx, &mut ls.asks.card_read);
        // Notify desktop only when unfocused; focused players get the card.
        let seen = asks::NotifySeen {
            focused: app.focused,
            baseline: fold.baseline,
            raised_in: fold.raised_in,
            current: app.current,
        };
        if let Some(context_id) = asks::notify_target(seen)
            && let Some(notification) = asks::ask_notification(app.focused, &app.label_for(context_id))
        {
            let _guard = term_lock.lock();
            crossterm::execute!(io::stdout(), Print(notification))
                .context("raise a desktop notification")?;
        }
        ls.refresh.wanted = true;
        ls.refresh.interval.reset_immediately();
        ls.frame.dirty = true;
    }
    Ok(())
}

/// An ask's read or answer landed from its own task.
pub(super) fn on_ask_landed(bridge: &KernelBridge, app: &mut App, ls: &mut LoopState, landed: AskLanded) {
    match landed {
        AskLanded::Read { request_id, purpose: AskReadFor::Card, result } => {
            if ls.asks.card_read.as_deref() == Some(request_id.as_str()) {
                ls.asks.card_read = None;
            }
            asks::land_card_read(app, &request_id, result);
        }
        AskLanded::Read { request_id, purpose: AskReadFor::Answered, result } => {
            let detail = result.ok().flatten();
            app.note(asks::answered_notice(app.principal, &request_id, detail.as_ref()));
        }
        AskLanded::Ledger(reads) => asks::land_ledger(app, reads, kaijutsu_types::now_millis()),
        AskLanded::Shown { request_id, result } => asks::land_show(app, &request_id, result),
        AskLanded::Decided { request_id, answer } => asks::land_decision(app, &request_id, answer),
        AskLanded::Escalated { request_id, answer, took } => asks::land_escalation(app, &request_id, answer, took),
    }
    // The candidate may have moved on, or a failed answer put
    // its ask back; this reads the one to show now.
    raise_card(bridge, app, &ls.asks.read_tx, &mut ls.asks.card_read);
    ls.frame.dirty = true;
}

/// Waits for the refresh round in flight. Only polled while one is
/// ([`Refresh::task`]).
pub(super) async fn join_refresh(
    task: &mut Option<tokio::task::JoinHandle<refresh::Refreshed>>,
) -> Result<refresh::Refreshed, tokio::task::JoinError> {
    task.as_mut().expect("guarded by is_some").await
}

/// The refresh round in flight finished.
pub(super) fn on_refresh_joined(
    bridge: &KernelBridge,
    app: &mut App,
    feeds: &mut Feeds,
    ls: &mut LoopState,
    joined: Result<refresh::Refreshed, tokio::task::JoinError>,
) -> Result<()> {
    ls.refresh.task = None;
    let refreshed = joined.context("background refresh round")?;
    refresh::apply(app, refreshed);
    // The rank the hot set reads was just recomputed, so this is
    // where a promote makes a context resident and a demote lets
    // one go. Releasing is local; the hydrate rides its own task.
    release_cold(app, feeds);
    start_hydrate(bridge, app, feeds);
    if ls.refresh.wanted {
        ls.refresh.interval.reset_immediately();
    }
    rearm_beat_wake(app, &mut ls.beat);
    ls.frame.dirty = true;
    Ok(())
}

/// A hot context's hydrate round answered.
pub(super) fn on_hydrated(bridge: &KernelBridge, app: &mut App, feeds: &mut Feeds, frame: &mut Frame, landed: Hydrated) {
    let (context_id, round, hydrated) = landed;
    // A stopped round's answer is dropped whole: it must not end or answer
    // the round that replaced it.
    if !feeds.finish_round(context_id, round) {
        return;
    }
    // A hydrate that worked ends the stage's error whether or not it is adopted.
    if let (HydrateOutcome::Fresh(Ok(_)), Some(stage)) = (&hydrated, app.overlay.stage_mut()) {
        stage.hydrate_succeeded(context_id);
    }
    match hydrated {
        // The hot set can move while a hydrate is in flight, and
        // a switch can have hydrated the same context first. A
        // mirror nobody wants is dropped, and the feed receiver
        // with it, which ends the subscription.
        HydrateOutcome::Fresh(Ok((mirror, rx)))
            if app.hot_set().contains(&context_id)
                && !app.views.contains_key(&context_id) =>
        {
            adopt(app, feeds, context_id, mirror, rx);
            // The switch that waited for this round said so on
            // the status row; the transcript answers now. Only
            // that exact line comes down, so a notice posted
            // since stands.
            if app.notice() == Some(hydrating_notice(app, context_id).as_str()) {
                app.clear_notice();
            }
            frame.dirty = true;
        }
        HydrateOutcome::Fresh(Ok(_)) => {}
        // Not resident, so the next round asks again. A context
        // on screen with no view renders nothing at all, so it
        // says so rather than look like an empty conversation.
        HydrateOutcome::Fresh(Err(e)) => {
            tracing::warn!(
                context = %context_id.short(),
                error = %e,
                "cannot watch a hot context"
            );
            if note_hydrate_failure(app, context_id, &e) {
                frame.dirty = true;
            }
        }
        // A rebuilt snapshot lands on the view it belongs to, or
        // nowhere if the context was released while the round
        // was in flight — the same drop `apply_delivery` already
        // gives an ordinary feed delivery with no view to land
        // on.
        HydrateOutcome::Rebuilt(Ok((blocks, version))) => {
            if land_rehydrate(app, feeds, context_id, blocks, version) {
                frame.dirty = true;
            }
            rerun_if_stale(bridge, app, context_id, feeds);
        }
        // The round trip itself failed — never reached a
        // snapshot at all, so there is nothing to apply. See
        // `abandon_rehydrate` for why this releases rather than
        // retries or waits.
        HydrateOutcome::Rebuilt(Err(e)) => {
            abandon_rehydrate(app, feeds, context_id, e);
            frame.dirty = true;
        }
    }
}

/// The redraw tick.
pub(super) fn on_tick(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App, term_lock: &TermLock, ls: &mut LoopState) -> Result<()> {
    // The strip's spinner and breath: a redraw every phase step
    // while a tool call is running, and none otherwise.
    if !ls.frame.dirty
        && ls.frame.last_strip_frame.elapsed() >= Duration::from_millis(inflight::PHASE_MILLIS)
        && render::strip_animating(app)
    {
        ls.frame.last_strip_frame = Instant::now();
        ls.frame.dirty = true;
    }
    app.screen_rows = terminal.size()?.height;
    // A new ask card is drawn disarmed, and arms on the first
    // frame after its hold (`App::tick_ask_arming`).
    if app.tick_ask_arming(Instant::now()) {
        ls.frame.dirty = true;
    }
    if ls.frame.dirty {
        ls.frame.dirty = false;
        present(terminal, term_lock, app, ls.key_state.keys.armed(), ls.frame.panic_in_frame, &mut ls.frame.presented)?;
    }
    Ok(())
}

/// A boards or stage kernel call answered.
pub(super) fn on_overlay_landed(app: &mut App, frame: &mut Frame, landed: OverlayLanded) {
    if land_overlay(app, landed) {
        frame.dirty = true;
        frame.answer = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picker::tests::ctx;
    use crate::run::draw::Presented;
    use kaijutsu_types::PrincipalId;

    fn frame() -> Frame {
        Frame {
            tick: tokio::time::interval(Duration::from_millis(50)),
            dirty: false,
            answer: false,
            last_strip_frame: Instant::now(),
            presented: Presented::default(),
            panic_in_frame: false,
        }
    }

    fn refresh_state() -> super::super::Refresh {
        super::super::Refresh { interval: tokio::time::interval(Duration::from_secs(5)), task: None, wanted: false }
    }

    /// A person who pressed the interrupt key is told when it did not arrive.
    #[test]
    fn a_failed_repl_interrupt_is_shown() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("build a runtime");
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let (actor, commands) = kaijutsu_client::ActorHandle::never_answers_for_test();
            drop(commands);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            spawn_repl_interrupt(actor, 7, tx);
            let Some(super::super::ReplLanded::Interrupted { repl_id, result }) = rx.recv().await else {
                panic!("the interrupt's answer lands");
            };
            let mut app = app_with_repl(repl_id);
            land_repl_interrupt(&mut app, repl_id, result);
            let note = app.notice().unwrap_or_default();
            assert!(note.starts_with("repl interrupt failed"), "{note:?}");
        });
    }

    fn app_with_repl(repl_id: u64) -> App {
        let snapshot = kaijutsu_client::ReplSnapshot {
            repl_id,
            context_id: kaijutsu_types::ContextId::new(),
            cwd: "/work".into(),
            last_exit_code: 0,
            entries: Vec::new(),
            history: Vec::new(),
            jobs: Vec::new(),
        };
        let mut app = App::new("ann");
        app.repl = Some(crate::repl::ReplState::from_snapshot(snapshot, "kaijutsu-tui".into()));
        app
    }

    /// A paste over the Diagnostics overlay is refused rather than leaking
    /// into a parked REPL prompt underneath.
    #[test]
    fn paste_over_diagnostics_never_leaks_into_a_parked_repl() {
        let mut app = app_with_repl(1);
        assert!(paste_targets_repl(&app), "without an overlay paste belongs to the REPL");
        app.overlay = crate::app::Overlay::Diagnostics(crate::diagnostics::DiagnosticsModel::new());
        assert!(!paste_targets_repl(&app), "the diagnostics overlay owns paste");
        paste_text(&mut app, "leak".into());
        let repl = app.repl.as_ref().expect("repl stays parked");
        assert_eq!(repl.input, "", "paste did not leak into the parked REPL");
        assert!(app.notice().is_some(), "the refusal is surfaced");
    }

    #[test]
    fn a_failed_interrupt_from_another_repl_is_not_shown() {
        let mut app = app_with_repl(2);
        land_repl_interrupt(&mut app, 1, Err("gone".into()));
        assert_eq!(app.notice(), None);
        app.repl = None;
        land_repl_interrupt(&mut app, 2, Err("gone".into()));
        assert_eq!(app.notice(), None, "the REPL was left");
    }

    #[test]
    fn an_interrupt_that_arrives_clears_the_failure_note_and_no_other() {
        let mut app = app_with_repl(1);
        land_repl_interrupt(&mut app, 1, Err("gone".into()));
        assert!(app.notice().is_some());
        land_repl_interrupt(&mut app, 1, Ok(true));
        assert_eq!(app.notice(), None);

        app.note("kept");
        land_repl_interrupt(&mut app, 1, Ok(true));
        assert_eq!(app.notice(), Some("kept"));
    }

    #[tokio::test]
    async fn a_failed_register_refresh_after_lost_events_is_shown() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let bridge = KernelBridge::never_answers_for_test();
                let mut app = App::new("player");
                let (outbox, mut reports) = crate::register_outbox::spawn_local(bridge.actor().clone());
                app.register_puts = outbox;
                let (mut frame, mut refresh) = (frame(), refresh_state());
                let lag = Err(tokio::sync::broadcast::error::RecvError::Lagged(3));
                on_server_event(&bridge, &mut app, &mut frame, &mut refresh, lag).await;
                crate::register_outbox::land(&mut app, reports.recv().await.expect("the read is reported"));
                let note = app.notice().unwrap_or_default();
                assert!(
                    note.contains("3 kernel events lost") && note.contains("registers not refreshed"),
                    "{note:?}"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn reconnect_rejects_an_in_flight_root_listing_and_requests_a_fresh_one() {
        let bridge = KernelBridge::never_answers_for_test();
        let mut app = App::new("person");
        let mut row = ctx("console");
        row.is_root_console = true;
        let root = row.id;
        app.set_context_listing(vec![row.clone()], Some(root));
        let epoch = app.listing_epoch();
        let (mut frame, mut refresh) = (frame(), refresh_state());
        on_server_event(&bridge, &mut app, &mut frame, &mut refresh, Ok(ServerEvent::Reconnected)).await;
        assert!(refresh.wanted);
        assert_eq!(app.own_root_console_id, None);
        refresh::apply(&mut app, refresh::Refreshed {
            contexts: Some(vec![row]), own_root_console_id: Some(root), epoch, ..Default::default()
        });
        assert_eq!(app.own_root_console_id, None, "a pre-reconnect round cannot restore the hint");
    }

    /// With the picker up, a kernel event that moves a row's flag redraws
    /// the rows now, not on the 5s round.
    #[test]
    fn a_turn_event_updates_the_open_pickers_rows_live() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("build a runtime");
        runtime.block_on(async {
            let bridge = KernelBridge::never_answers_for_test();
            let mut app = App::new("ann");
            let mut row = ctx("busy");
            row.promoted_at = Some(1_000);
            let id = row.id;
            app.set_contexts(vec![row]);
            app.open_picker(5_000);
            assert!(!app.overlay.picker().unwrap().roster[0].running);

            let (mut frame, mut refresh) = (frame(), refresh_state());
            let turn_id = kaijutsu_types::TurnId::new();
            let started = ServerEvent::TurnStarted { turn_id, context_id: id, principal_id: PrincipalId::new() };
            on_server_event(&bridge, &mut app, &mut frame, &mut refresh, Ok(started)).await;
            assert!(app.overlay.picker().unwrap().roster[0].running, "the `running` flag is live");

            let done = ServerEvent::TurnCompleted {
                turn_id,
                context_id: id,
                principal_id: PrincipalId::new(),
                output_block_id: None,
                stop_reason: kaijutsu_client::TurnCompletedStopReason::EndTurn,
                origin: kaijutsu_client::TurnOrigin::Interactive,
            };
            on_server_event(&bridge, &mut app, &mut frame, &mut refresh, Ok(done)).await;
            assert!(!app.overlay.picker().unwrap().roster[0].running);
        });
    }

    /// A tail line and the `@` flag arrive on the same stream.
    #[test]
    fn a_block_event_updates_the_open_pickers_tail_and_activity() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder, Role};
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("build a runtime");
        runtime.block_on(async {
            let bridge = KernelBridge::never_answers_for_test();
            let mut app = App::new("ann");
            let mut other = ctx("other");
            other.promoted_at = Some(1_000);
            let id = other.id;
            let mut here = ctx("here");
            here.promoted_at = Some(2_000);
            app.set_contexts(vec![here.clone(), other]);
            app.current = Some(here.id);
            super::super::feeds::tests::watched(&mut app, id);
            app.open_picker(5_000);

            let block = BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 1), BlockKind::Text)
                .role(Role::Model)
                .content("hello there")
                .build();
            let (mut frame, mut refresh) = (frame(), refresh_state());
            let event = ServerEvent::BlockInserted { context_id: id, block: Box::new(block) };
            on_server_event(&bridge, &mut app, &mut frame, &mut refresh, Ok(event)).await;
            let row = app.overlay.picker().unwrap().roster.iter().find(|r| r.context_id == id).unwrap().clone();
            assert_eq!(row.tail.as_deref(), Some("✦ hello there"));
            assert!(row.activity, "the `@` flag came with the tail");
            assert!(frame.dirty);
        });
    }

    /// With no picker up, an event does not build one.
    #[test]
    fn events_leave_a_closed_picker_closed() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("build a runtime");
        runtime.block_on(async {
            let bridge = KernelBridge::never_answers_for_test();
            let mut app = App::new("ann");
            let (mut frame, mut refresh) = (frame(), refresh_state());
            let started = ServerEvent::TurnStarted { turn_id: kaijutsu_types::TurnId::new(), context_id: kaijutsu_types::ContextId::new(), principal_id: PrincipalId::new() };
            on_server_event(&bridge, &mut app, &mut frame, &mut refresh, Ok(started)).await;
            assert!(app.overlay.picker().is_none());
        });
    }
}
