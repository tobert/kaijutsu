//! The event loop: crossterm keys, context feeds, kernel events and a redraw
//! tick as `tokio::select!` arms.
//!
//! The loop coalesces: any arm that changes state marks the frame dirty and
//! the tick draws once. A burst of streaming appends therefore costs one
//! redraw, not one per token.

mod act;
mod arms;
mod asks_io;
mod draw;
mod feeds;
mod overlay_io;
mod probe;
mod seat;
mod signals;
mod surfaces;
mod terminal;

pub use terminal::restore_terminal;

use std::io::Stdout;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::Event;
use kaijutsu_client::{ContextInfo, ServerEvent};
use parking_lot::Mutex;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::app::App;
use crate::bridge::KernelBridge;
use crate::compose::Compose;
use kaijutsu_client::draft_outbox::{self, Landed};
use kaijutsu_client::editor_outbox;
use crate::picker;
use crate::refresh;


use self::act::KeyState;
use self::asks_io::AskLanded;
use self::overlay_io::{OverlayLanded, spawn_overlay_work};
use self::arms::{join_refresh, on_ask_landed, on_hydrated, on_input, land_repl_interrupt, on_overlay_landed, on_ledger_changed, on_refresh_joined, on_server_event, on_status_changed, on_tick};
use self::draw::{Beat, Presented, present};
use self::feeds::{Feeds, Hydrated, TaggedFeed, apply_feed, watch_context};
use self::probe::{LOOP_THREAD, ProbePanic, TASK_PANIC, panic_unwinds_the_loop};
use self::seat::{land_draft_edit, remember_view};
use self::signals::StopSignals;
use self::surfaces::{attach_editor_peer, land_editor_answer, open_kj_diff};
use self::terminal::{KITTY_GRAPHICS_ACTIVE, KITTY_REQUESTED};
/// The terminal handling the console host shares, so it takes and gives back
/// the screen exactly as the ordinary seat does.
pub(crate) use self::terminal::{TermLock, enter_terminal, leave_terminal, spawn_key_reader};

/// Refresh cadence for rank, cache figures, and pending ask count.
const REFRESH: Duration = Duration::from_secs(5);

/// Redraw tick. Fast enough that streaming looks live, slow enough not to bottleneck SSH.
const TICK: Duration = Duration::from_millis(80);

/// The loop's wake sources, bundled so the event loop takes one handle
/// instead of a parameter per channel.
struct Wires {
    term_lock: TermLock,
    /// What `F12` does, so the terminal-fit probes can see what the panic
    /// hook leaves behind.
    probe_panic: ProbePanic,
    key_rx: mpsc::Receiver<Event>,
    feed_rx: mpsc::Receiver<TaggedFeed>,
    /// Kept alongside the receiver: a context switch watches a new context,
    /// which needs a forwarder task of its own, and a release stops one.
    feeds: Feeds,
    /// Hot contexts the background round has hydrated, one delivery each as
    /// it lands ([`start_hydrate`]).
    hydrated_rx: mpsc::Receiver<Hydrated>,
    server_events: tokio::sync::broadcast::Receiver<ServerEvent>,
    /// Acks for our own draft edits ([`kaijutsu_client::draft_outbox`]).
    draft_landed: mpsc::UnboundedReceiver<Landed>,
    /// Answers to our own editor keys and pastes ([`kaijutsu_client::editor_outbox`]).
    editor_landed: mpsc::UnboundedReceiver<editor_outbox::Landed>,
    /// What the register writer has to tell ([`crate::register_outbox`]).
    register_failed: mpsc::UnboundedReceiver<crate::register_outbox::Report>,
}

/// Run the client until it quits, restoring the terminal on exit.
/// `kitty_keyboard` enables the kitty keyboard protocol on request without probing (`CSI ? u`).
pub async fn run(
    bridge: KernelBridge,
    start: ContextInfo,
    identity: String,
    diff: Option<Vec<String>>,
    kitty_keyboard: bool,
    kitty_graphics: Option<bool>,
) -> Result<()> {
    KITTY_REQUESTED.store(kitty_keyboard, Ordering::SeqCst);
    let kitty_enabled = crate::kitty::detect_kitty_graphics(kitty_graphics);
    KITTY_GRAPHICS_ACTIVE.store(kitty_enabled, Ordering::SeqCst);
    let mut app = App::new(identity);
    if kitty_enabled {
        app.kitty = crate::kitty::KittyStore::enabled(crate::kitty::query_cell_pixels());
    }
    // Subscribe before the first listing so a reconnect during startup can
    // invalidate that snapshot. The bus also drops hydrate events without a receiver.
    let server_events = bridge.actor().subscribe_events();
    let (contexts, own_root_console_id) = bridge.list_contexts_with_root().await?;
    app.set_context_listing(contexts, own_root_console_id);
    // Best-effort: slash completion starts empty until a later poll fills it in.
    app.kj_catalog = bridge.kj_command_catalog(start.id).await.unwrap_or_default();
    match bridge.actor().get_config("theme.toml".to_string()).await {
        Ok(theme_toml) => match crate::present::Palette::try_from_theme_toml(&theme_toml) {
            Ok(palette) => app.palette = palette,
            Err(err) => tracing::warn!(%err, "unparseable theme.toml from kernel; using default palette"),
        },
        Err(err) => tracing::debug!(%err, "theme.toml unavailable on startup; using default palette"),
    }

    let (feed_tx, feed_rx) = mpsc::channel::<TaggedFeed>(256);
    // Comfortably more than a round has answers to give — the ACTIVE ring
    // is kernel-capped at ten seats — so a round never blocks on the loop
    // reading them, and [`feeds::HydrateGuard`]'s `try_send` always has a slot
    // while the loop is still draining.
    let (hydrated_tx, hydrated_rx) = mpsc::channel::<Hydrated>(64);
    let mut feeds = Feeds::new(feed_tx, hydrated_tx, bridge.actor().clone());
    watch_context(&bridge, &mut app, start.id, &mut feeds).await?;
    app.switch_to(start.id);
    remember_view(&bridge, start.id).await;

    // Before raw mode: a `--diff` that cannot run says so on a plain line
    // rather than under a viewport.
    if let Some(args) = &diff
        && let Err(e) = open_kj_diff(&bridge, &mut app, start.id, args).await
    {
        eprintln!("kaijutsu-tui: {e}");
    }

    // Attached before the terminal is touched: a failure here is a plain
    // message rather than one written over a raw-mode screen.
    if let Err(e) = attach_editor_peer(&bridge).await {
        tracing::warn!(error = %e, "not on the roster");
    }

    // The draft block is per (context, principal), so compose needs to know
    // which principal is ours before it can pick its own draft out of the
    // mirror. A draft this or another client left behind is picked up rather
    // than overwritten.
    let identity = bridge.identity().await?;
    app.identity = identity.display_name;
    app.principal = Some(identity.principal_id);
    app.compose = Compose::over(&bridge.read_input(start.id).await.unwrap_or_default());
    let (drafts, draft_landed) = draft_outbox::spawn(bridge.actor().clone());
    app.drafts = drafts;
    let (editor_keys, editor_landed) = editor_outbox::spawn(bridge.actor().clone());
    app.editor_keys = editor_keys;
    let (register_puts, register_failed) = crate::register_outbox::spawn(bridge.actor().clone());
    app.register_puts = register_puts;

    // Unhandled panics on this thread unwind through the alternate screen, so
    // restore_terminal runs in the panic hook (without taking term_lock, which
    // may be held). Panics in detached tasks or background threads record into
    // TASK_PANIC so event_loop can exit cleanly via leave_terminal.
    *LOOP_THREAD.lock() = Some(std::thread::current().id());
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if panic_unwinds_the_loop(std::thread::current().id(), *LOOP_THREAD.lock(), tokio::task::try_id()) {
            restore_terminal();
        } else {
            *TASK_PANIC.lock() = Some(info.to_string());
        }
        default_panic(info);
    }));

    // The screen is taken after the connection is up, so a failure to
    // connect is a plain line on the shell's own screen.
    let mut terminal = match enter_terminal() {
        Ok(terminal) => terminal,
        Err(e) => {
            // `enter_terminal` can fail after it has taken the screen, raw
            // mode, the title and the kitty frame (`Terminal::new` is its
            // last step). Every one of those is given back before the
            // error reaches the shell, or the shell inherits them — a
            // pushed kitty frame in particular would keep encoding its
            // keys.
            restore_terminal();
            return Err(anyhow::Error::from(e).context("take the alternate screen"));
        }
    };
    let term_lock: TermLock = Arc::new(Mutex::new(()));
    let (key_tx, key_rx) = mpsc::channel::<Event>(64);
    // Stopped on the way out, before raw mode goes, so keys typed at the
    // shell prompt while the connection tears down reach the shell.
    let reader_stop = spawn_key_reader(term_lock.clone(), key_tx);

    let mut wires = Wires {
        term_lock: term_lock.clone(),
        probe_panic: ProbePanic::from_env(),
        key_rx,
        feed_rx,
        feeds,
        hydrated_rx,
        server_events,
        draft_landed,
        editor_landed,
        register_failed,
    };
    let result = event_loop(&bridge, &mut app, &mut terminal, &mut wires).await;
    leave_terminal(&mut terminal, &term_lock, &reader_stop);
    result
}

/// What the loop remembers from one turn of its `select!` to the next.
struct LoopState {
    key_state: KeyState,
    /// The connection status the actor reports; a change lands through
    /// [`on_status_changed`].
    status: tokio::sync::watch::Receiver<kaijutsu_client::ConnectionStatus>,
    /// The open asks arrive on the actor's ledger watch, which the kernel's
    /// push keeps current; nothing polls. Marked changed so the state the
    /// actor already holds is folded in on the first turn of the loop.
    ledger: tokio::sync::watch::Receiver<kaijutsu_client::LedgerState>,
    asks: AskPlumbing,
    overlay: OverlayPlumbing,
    repl: ReplPlumbing,
    stop_signals: StopSignals,
    refresh: Refresh,
    frame: Frame,
    beat: Beat,
}

/// The records a fold asks for (the card candidate's, an answered card's
/// decision) and the work a key asks for (the ledger view, an answer)
/// run on their own tasks and land here (`spawn_ask_read`,
/// `spawn_ask_work`).
struct AskPlumbing {
    read_tx: mpsc::UnboundedSender<AskLanded>,
    landed: mpsc::UnboundedReceiver<AskLanded>,
    /// The card candidate whose record is being read, so it is read once.
    card_read: Option<String>,
}

/// The boards browser's and the stage's kernel calls run on their own tasks
/// and land here (`spawn_overlay_work`).
struct OverlayPlumbing {
    tx: mpsc::UnboundedSender<OverlayLanded>,
    landed: mpsc::UnboundedReceiver<OverlayLanded>,
}

/// Asynchronous kernel REPL calls land here so attaches and commands never block the loop.
pub(super) enum ReplLanded {
    Attached {
        context_id: kaijutsu_types::ContextId,
        client_label: String,
        result: std::result::Result<kaijutsu_client::ReplSnapshot, String>,
    },
    Executed {
        repl_id: u64,
        result: std::result::Result<kaijutsu_client::ReplExecReply, String>,
    },
    Interrupted {
        repl_id: u64,
        result: std::result::Result<bool, String>,
    },
}

struct ReplPlumbing {
    /// A second Ctrl+Z suspends even while the attach RPC is pending.
    opening: std::collections::HashSet<kaijutsu_types::ContextId>,
    tx: mpsc::UnboundedSender<ReplLanded>,
    landed: mpsc::UnboundedReceiver<ReplLanded>,
}

fn suspend_client(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    term_lock: &TermLock,
    app: &mut App,
    frame: &mut Frame,
) -> Result<()> {
    signals::suspend(terminal, term_lock)?;
    frame.presented.cursor_shape = None;
    frame.presented.title = None;
    if app.kitty.enabled {
        app.kitty.cell_px = crate::kitty::query_cell_pixels();
        app.kitty.clear();
    }
    app.saw_input();
    Ok(())
}

/// The background refresh round: the cadence, the round in flight and
/// whether another was asked for.
struct Refresh {
    interval: tokio::time::Interval,
    /// The round in flight, if one is. Its result lands through the join arm
    /// below; the loop itself never awaits the kernel for a refresh.
    task: Option<tokio::task::JoinHandle<refresh::Refreshed>>,
    /// A round was asked for out of turn (`App::roster_changed`). Stays set
    /// while a round is in flight, because that round started before the
    /// change and its answer is already stale.
    wanted: bool,
}

/// When the frame is drawn and what the last one told the terminal.
struct Frame {
    tick: tokio::time::Interval,
    dirty: bool,
    /// Something the player is waiting to see: drawn now, not on the tick.
    answer: bool,
    last_strip_frame: Instant,
    presented: Presented,
    /// `KAIJUTSU_TUI_PROBE_PANIC=frame` armed by `F12`: the next frame panics
    /// with a synchronized update open.
    panic_in_frame: bool,
}

impl LoopState {
    fn new(bridge: &KernelBridge) -> Result<Self> {
        let status = bridge.actor().watch_status();
        let mut ledger = bridge.actor().ledger();
        ledger.mark_changed();
        let (read_tx, landed) = mpsc::unbounded_channel::<AskLanded>();
        let (overlay_tx, overlay_landed) = mpsc::unbounded_channel::<OverlayLanded>();
        let (repl_tx, repl_landed) = mpsc::unbounded_channel::<ReplLanded>();
        Ok(Self {
            key_state: KeyState::new(),
            status,
            ledger,
            asks: AskPlumbing { read_tx, landed, card_read: None },
            overlay: OverlayPlumbing { tx: overlay_tx, landed: overlay_landed },
            repl: ReplPlumbing { opening: Default::default(), tx: repl_tx, landed: repl_landed },
            stop_signals: StopSignals::listen().context("listen for SIGTERM and SIGHUP")?,
            refresh: Refresh { interval: tokio::time::interval(REFRESH), task: None, wanted: false },
            frame: Frame {
                tick: tokio::time::interval(TICK),
                dirty: true,
                answer: false,
                last_strip_frame: Instant::now(),
                presented: Presented::default(),
                panic_in_frame: false,
            },
            beat: Beat { wake: None, tempo_bps: 0.0 },
        })
    }
}

async fn event_loop(
    bridge: &KernelBridge,
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    wires: &mut Wires,
) -> Result<()> {
    let mut ls = LoopState::new(bridge)?;

    let connection = bridge.actor().current_status();
    if !matches!(connection, kaijutsu_client::ConnectionStatus::Connected { .. }) {
        app.invalidate_own_root_console();
    }
    app.connection = Some(connection);

    while !app.quit {
        // A task the loop never joins panicked (`TASK_PANIC`, set by the
        // hook installed in `run`); the hook did not restore the terminal
        // for it, so this is the loop's own chance to end normally and
        // reach `leave_terminal` — checked once an iteration, which bounds
        // the delay by whatever else is ready to wake the loop and, absent
        // that, by `TICK`.
        if let Some(message) = TASK_PANIC.lock().take() {
            return Err(anyhow::anyhow!(message));
        }
        ls.frame.answer = false;
        tokio::select! {
            Some(event) = wires.key_rx.recv() => {
                on_input(bridge, app, terminal, &mut wires.feeds, &wires.term_lock, wires.probe_panic, &mut ls, event).await?;
            }
            Some(landed) = wires.editor_landed.recv() => {
                if land_editor_answer(app, landed, &wires.term_lock) {
                    ls.frame.dirty = true;
                    ls.frame.answer = true;
                }
            }
            Some(failed) = wires.register_failed.recv() => {
                crate::register_outbox::land(app, failed);
                ls.frame.dirty = true;
            }
            Some(landed) = wires.draft_landed.recv() => {
                if land_draft_edit(app, landed) {
                    ls.frame.dirty = true;
                }
            }
            Some((context_id, event)) = wires.feed_rx.recv() => {
                ls.frame.dirty = true;
                apply_feed(bridge, app, context_id, event, &mut wires.feeds);
            }
            Some((context_id, response)) = async {
                let Some(ctx) = app.current else {
                    return std::future::pending().await;
                };
                let requests = wires.feeds.text_requests(app, ctx);
                if requests.is_empty() {
                    return std::future::pending().await;
                }
                let deadline = wires.feeds.text_poll_deadline(ctx);
                tokio::time::sleep_until(deadline).await;
                match bridge.actor().read_text(ctx, requests, 250).await {
                    Ok(resp) => Some((ctx, resp)),
                    Err(e) => {
                        tracing::debug!(context = %ctx.short(), error = %e, "readText poll failed");
                        wires.feeds.set_text_backoff_ms(ctx, 400);
                        None
                    }
                }
            } => {
                if wires.feeds.apply_text_response(app, context_id, &response) {
                    ls.frame.dirty = true;
                }
            }
            received = wires.server_events.recv() => {
                on_server_event(bridge, app, &mut ls.frame, &mut ls.refresh, received).await;
            }
            Some(landed) = ls.repl.landed.recv() => {
                match landed {
                    ReplLanded::Attached { context_id, client_label, result } => {
                        ls.repl.opening.remove(&context_id);
                        if app.current == Some(context_id) {
                            match result {
                                Ok(snap) => {
                                    app.repl = Some(crate::repl::ReplState::from_snapshot(snap, client_label));
                                    app.clear_notice();
                                }
                                Err(err) => app.note(format!("cannot open kaish REPL: {err}")),
                            }
                            ls.frame.dirty = true;
                            ls.frame.answer = true;
                        }
                    }
                    ReplLanded::Interrupted { repl_id, result } => {
                        land_repl_interrupt(app, repl_id, result);
                        ls.frame.dirty = true;
                        ls.frame.answer = true;
                    }
                    ReplLanded::Executed { repl_id, result } => {
                        let matches_active = app.repl.as_ref().is_some_and(|r| r.repl_id == repl_id);
                        if matches_active {
                            match result {
                                Ok(reply) => {
                                    let resume = reply.resume_client;
                                    let host_suspend = reply.host_suspend;
                                    if let Some(ref mut repl) = app.repl {
                                        repl.apply_exec(reply);
                                    }
                                    if resume {
                                        app.repl = None;
                                        app.clear_notice();
                                    }
                                    if host_suspend {
                                        suspend_client(terminal, &wires.term_lock, app, &mut ls.frame)?;
                                    }
                                }
                                Err(err) => {
                                    if let Some(ref mut repl) = app.repl {
                                        repl.running = None;
                                    }
                                    app.note(format!("repl exec failed: {err}"));
                                }
                            }
                            ls.frame.dirty = true;
                            ls.frame.answer = true;
                        }
                    }
                }
            }
            Ok(()) = ls.status.changed() => {
                on_status_changed(app, &mut ls);
            }
            Ok(()) = ls.ledger.changed() => {
                on_ledger_changed(bridge, app, &wires.term_lock, &mut ls)?;
            }
            Some(landed) = ls.asks.landed.recv() => {
                on_ask_landed(bridge, app, &mut ls, landed);
            }
            Some(landed) = ls.overlay.landed.recv() => {
                on_overlay_landed(app, &mut ls.frame, landed);
            }
            signal = ls.stop_signals.recv() => {
                // The loop ends as `:q` ends it, so the terminal is
                // restored on the way out instead of dying in raw mode.
                tracing::info!(signal, "stopping on signal");
                app.quit = true;
            }
            _ = ls.refresh.interval.tick() => {
                // Single-flight: a round still running is left to finish,
                // and the next tick starts the next one.
                if ls.refresh.task.is_none() {
                    ls.refresh.wanted = false;
                    ls.refresh.task = Some(tokio::spawn(refresh::fetch(bridge.clone(), app.listing_epoch())));
                }
            }
            joined = join_refresh(&mut ls.refresh.task), if ls.refresh.task.is_some() => {
                on_refresh_joined(bridge, app, &mut wires.feeds, &mut ls, joined)?;
            }
            Some(landed) = wires.hydrated_rx.recv() => {
                on_hydrated(bridge, app, &mut wires.feeds, &mut ls.frame, landed);
            }
            // Beat-driven redraw: re-armed from scheduled onset + period (not
            // actual_wake + period) so late wakes don't drift; skipped when idle.
            _ = tokio::time::sleep(ls.beat.wake.map(|t| t.saturating_duration_since(Instant::now())).unwrap_or_default()), if ls.beat.wake.is_some() => {
                if let Some(scheduled) = ls.beat.wake {
                    ls.beat.wake = Some(picker::rearm(scheduled, ls.beat.tempo_bps));
                }
                ls.frame.dirty = true;
            }
            _ = ls.frame.tick.tick() => {
                on_tick(terminal, app, &wires.term_lock, &mut ls)?;
            }
        }
        // Whatever the arm above asked of the boards browser or the stage
        // goes to the kernel on its own task.
        spawn_overlay_work(bridge, app, &ls.overlay.tx);
        // Input, and the editor states answering it, are drawn now rather
        // than at the next tick. A burst of keys draws once, after the last
        // key already read.
        if ls.frame.dirty && ls.frame.answer && wires.key_rx.is_empty() {
            ls.frame.dirty = false;
            present(terminal, &wires.term_lock, app, ls.key_state.keys.armed(), ls.frame.panic_in_frame, &mut ls.frame.presented)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The code of every file in the `run` module, tests left out, so a
    /// source-scanning test sees the loop and the helpers it calls wherever
    /// they live.
    fn module_source() -> String {
        [
            include_str!("run.rs"),
            include_str!("run/act.rs"),
            include_str!("run/arms.rs"),
            include_str!("run/asks_io.rs"),
            include_str!("run/draw.rs"),
            include_str!("run/feeds.rs"),
            include_str!("run/overlay_io.rs"),
            include_str!("run/probe.rs"),
            include_str!("run/seat.rs"),
            include_str!("run/signals.rs"),
            include_str!("run/surfaces.rs"),
            include_str!("run/terminal.rs"),
        ]
        .iter()
        .map(|file| file.split_once("\n#[cfg(test)]").map_or(*file, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
    }

    /// The context on screen changes in one place. `switch_seat` watches
    /// the new context, switches to it, and loads its draft; a path that
    /// calls `App::switch_to` itself gets the switch without one of those
    /// three, and the miss is invisible on the frame it happens — the
    /// picker's own switch kept the previous context's draft on the compose
    /// line, and the draft ledger's ack floor then refused the feed's correction.
    ///
    /// `run()`'s startup attach is the one sanctioned direct call: there is
    /// no seat to switch from, and it loads its own draft.
    #[test]
    fn every_context_switch_goes_through_switch_seat() {
        // The module's own code, not its tests — the assertion below names
        // the pattern it is looking for.
        let source = module_source();
        let mut current = "<file scope>";
        for line in source.lines() {
            if let Some(name) = top_level_fn_name(line) {
                current = name;
            }
            if line.contains("app.switch_to(") && !line.trim_start().starts_with("//") {
                assert!(
                    matches!(current, "run" | "switch_seat"),
                    "`{current}` switches the context on its own; call `switch_seat`, \
                     which watches the new context and loads its draft too"
                );
            }
        }
    }

    /// `Ctrl+A Ctrl+A` re-watches like every other switch. A feed that ends
    /// drops the context's view (`apply_feed`'s `Terminated`), and a
    /// context with no view renders nothing at all — no transcript, no
    /// stream — so a toggle that only set `current` left a blank band under
    /// the context we came from.
    #[test]
    fn the_last_context_toggle_goes_through_switch_seat() {
        let source = module_source();
        let arm = source
            .split_once("Intent::LastContext =>")
            .expect("the run module has a LastContext arm")
            .1;
        let arm = &arm[..arm.find("Intent::OpenDiff").expect("the next arm follows")];
        assert!(
            arm.contains("switch_seat("),
            "the LastContext arm does not route through `switch_seat`: {arm}"
        );
    }

    /// Input implies focus, at every arm input arrives on. A terminal that
    /// reports `FocusLost` and never reports again would otherwise leave the
    /// client believing nobody is looking for the rest of the session
    /// (`App::saw_input`).
    #[test]
    fn every_input_arm_says_the_terminal_is_focused() {
        let source = module_source();
        for arm in ["Event::Key(key) => {", "Event::Paste(text) => {"] {
            let body = source.split_once(arm).unwrap_or_else(|| panic!("the run module has a `{arm}` arm")).1;
            let body = &body[..body.find("\n        }").expect("the arm ends")];
            assert!(
                body.contains("saw_input()"),
                "the `{arm}` arm does not say the terminal is focused: {body}"
            );
        }
    }

    /// The name of a `fn` declared at the top level of a module — the
    /// enclosing function for every line until the next one.
    fn top_level_fn_name(line: &str) -> Option<&str> {
        let rest = line
            .strip_prefix("fn ")
            .or_else(|| line.strip_prefix("pub fn "))
            .or_else(|| line.strip_prefix("async fn "))
            .or_else(|| line.strip_prefix("pub async fn "))
            .or_else(|| line.strip_prefix("pub(super) fn "))
            .or_else(|| line.strip_prefix("pub(super) async fn "))?;
        Some(&rest[..rest.find('(')?])
    }

    /// Background kernel calls belong on spawned tasks, never awaited on the
    /// event loop or feed-apply path (`HELPERS` covers synchronous hops).
    /// `start_rehydrate` and `start_hydrate` are omitted because they spawn via
    /// `tokio::spawn`.
    #[test]
    fn the_event_loop_never_awaits_the_kernel_for_background_work() {
        const HELPERS: &[&str] = &[
            "apply_feed",
            "apply_delivery",
            "land_rehydrate",
            "act",
            "on_input",
            "on_server_event",
            "on_status_changed",
            "on_ledger_changed",
            "on_ask_landed",
            "on_overlay_landed",
            "join_refresh",
            "on_refresh_joined",
            "on_hydrated",
            "on_tick",
        ];

        let source = module_source();
        let start = source.find("async fn event_loop(").expect("event_loop is in the run module");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("event_loop ends");
        let mut scanned = body[..end].to_string();
        for helper in HELPERS {
            scanned.push('\n');
            scanned.push_str(function_body(&source, helper));
        }
        for call in [
            "list_contexts(",
            "list_contexts_with_root(",
            "list_tracks(",
            "get_ask(",
            "list_asks(",
            "decide_ask(",
            "escalate_ask(",
            "rehydrate_context(",
            "hydrate_context(",
        ] {
            assert!(
                !scanned.contains(call),
                "`{call}` is awaited on the loop's feed-apply path; run it on its own task and \
                 land the result through a join arm, so keys never queue behind the kernel"
            );
        }
    }

    /// The boards browser and the stage record their kernel calls
    /// ([`crate::app::App::overlay_work`]) and `spawn_overlay_work` runs them;
    /// a key handler that awaited one would hold every key behind a busy
    /// kernel. Browsing is a read, so `kj board` calls are quiet.
    #[test]
    fn the_boards_and_stage_keys_never_call_the_kernel() {
        const KEY_PATH: &[&str] = &[
            "handle_boards_key",
            "open_boards",
            "apply_boards_outcome",
            "refresh_boards_after_editor",
            "handle_stage_key",
            "open_stage",
        ];
        let source = module_source();
        for name in KEY_PATH {
            let body = function_body(&source, name);
            for call in ["execute_kj(", "execute_kj_quiet(", "list_tracks(", "watch_context(", "hydrate_context("] {
                assert!(!body.contains(call), "`{name}` calls `{call}` on the key path; record overlay work instead");
            }
        }
        let overlay = include_str!("run/overlay_io.rs");
        let loud = overlay.split("#[cfg(test)]").next().unwrap().matches("bridge.execute_kj(").count();
        assert_eq!(loud, 1, "only the stage's transport verb is a player's command; every board call is quiet");
    }

    /// The literal source of a top-level `fn name(` or `async fn name(` in
    /// the `run` module: from the `fn` keyword to its closing brace at column zero —
    /// the same heuristic [`the_event_loop_never_awaits_the_kernel_for_background_work`]
    /// has always used for `event_loop` itself, which holds because this
    /// module's inner blocks stay indented.
    ///
    /// Panics when `name` is not found. A watched helper is named because it
    /// sits on the loop's feed-apply path; a silent `None` for a renamed or
    /// removed one would drop it out of the scan without saying so, which is
    /// exactly the failure mode `HELPERS` exists to prevent one level up —
    /// the whole point is that this test cannot go quiet on its own.
    fn function_body<'a>(source: &'a str, name: &str) -> &'a str {
        let start = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("`{name}` is in HELPERS but no `fn {name}(` exists in the run module any more"));
        let body = &source[start..];
        let end = body.find("\n}\n").unwrap_or_else(|| panic!("`{name}`'s body never closes at column zero"));
        &body[..end]
    }
}
