//! What one key, one paste or one picker key does.

use std::time::Instant;

use anyhow::Result;

use crate::app::{App, Overlay};
use crate::asks;
use crate::boards::{BoardsModel, BoardsOutcome};
use crate::overlay_work::{OverlayWork, topic_verb_done};
use crate::bridge::KernelBridge;
use crate::interrupt;
use crate::keys::{Intent, Keys};
use crate::picker::Outcome as PickerOutcome;
use crate::render;

use crossterm::event::KeyEvent;

use crate::copy;
use crate::diff::{self, DiffKey};
use crate::editor::{self, ScreenMode};

use super::feeds::{Feeds, start_hydrate};
use super::seat::{apply_kj_completion, close_and_demote, handle_colon_line, interrupt_ctrl_c, mirror_ops, switch_seat};
use super::surfaces::act_open_diff;
use super::terminal::{TermLock, write_osc52};

/// Route one key to the open picker, then act on its [`PickerOutcome`].
/// Placement verbs run quiet: they are UI gestures, not tool calls in the
/// row's transcript. One that ran marks the roster changed (`App::roster_changed`)
/// so the loop starts a refresh round now rather than on the next tick;
/// the round's `apply` rebuilds the open picker. `armed` is the `Ctrl+A`
/// prefix's state, for the key trace.
pub(super) async fn handle_picker_key(
    bridge: &KernelBridge,
    app: &mut App,
    key: crossterm::event::KeyEvent,
    armed: bool,
    feeds: &mut Feeds,
) -> Result<()> {
    if app.overlay.picker().is_none() {
        return Ok(());
    }
    // A notice from the last key (a placement result) would otherwise sit
    // over the key hints for as long as the picker stays up.
    if key.kind != crossterm::event::KeyEventKind::Release {
        app.clear_notice();
    }
    let Some(picker) = app.overlay.picker_mut() else {
        return Ok(());
    };
    let outcome = picker.handle_key(key);
    // `act`'s key line, for the keys the picker reads before `act` would
    // see them; `outcome` says what the key resolved to. Opt-in in the same
    // way (`RUST_LOG=kaijutsu_tui::keys=trace`).
    tracing::trace!(target: "kaijutsu_tui::keys", code = ?key.code, modifiers = ?key.modifiers,
        kind = ?key.kind, armed, surface = "picker", ?outcome, "key");
    match outcome {
        PickerOutcome::None => app.queue_picker_preview(),
        PickerOutcome::Dismiss => app.overlay.close(),
        PickerOutcome::OpenTopic(id) => open_dashboard_topic(app, id),
        PickerOutcome::Switch(id) => {
            // The picker comes down first, so the switch's own notice is
            // the one on screen and the band shrinks on the same frame.
            app.overlay.close();
            switch_seat(bridge, app, id, feeds).await;
        }
        PickerOutcome::Placement { context_id, argv } => match bridge.execute_kj_quiet(app.current.unwrap_or(context_id), argv).await {
            // A latch exits 2; its message is the command that confirms it.
            Ok(result) if result.latch.is_some() => {
                let message = result.latch.map(|l| l.message).unwrap_or_default();
                if let Some(picker) = app.overlay.picker_mut() {
                    picker.latched();
                }
                app.note(format!("the same key again confirms: {message}"));
            }
            Ok(result) if result.exit_code != 0 => {
                let why = result.stderr.lines().next().unwrap_or("").trim().to_string();
                app.note(format!("placement failed (exit {}): {why}", result.exit_code));
            }
            Ok(result) => {
                app.note(result.stdout.lines().next().unwrap_or("done").to_string());
                app.roster_changed = true;
            }
            Err(e) => app.note(format!("placement failed: {e}")),
        },
    }
    Ok(())
}

/// Route one key to the open full-screen message board browser and record
/// any `kj board` verb it requests ([`App::overlay_work`]); the loop runs it
/// off the key path.
pub(super) fn handle_boards_key(app: &mut App, key: crossterm::event::KeyEvent, armed: bool) {
    let Some(boards) = app.overlay.boards_mut() else {
        return;
    };
    let outcome = boards.handle_key(key);
    tracing::trace!(target: "kaijutsu_tui::keys", code = ?key.code, modifiers = ?key.modifiers,
        kind = ?key.kind, armed, surface = "boards", ?outcome, "key");
    apply_boards_outcome(app, outcome);
}

/// Open the full-screen message board browser; the boards, topics and posts
/// load in the background.
fn open_boards(app: &mut App) {
    app.overlay = Overlay::Boards(BoardsModel::new());
    apply_boards_outcome(app, BoardsOutcome::LoadBoards);
}

/// Open the full-screen Context Diagnostics / trace log (`Ctrl+A t`).
fn open_diagnostics(app: &mut App) {
    app.overlay = Overlay::Diagnostics(crate::diagnostics::DiagnosticsModel::new());
}

/// Handle one keystroke on the full-screen Context Diagnostics surface (`Ctrl+A t`).
pub(super) fn handle_diagnostics_key(app: &mut App, key: crossterm::event::KeyEvent, armed: bool) {
    let Some(diagnostics) = app.overlay.diagnostics_mut() else {
        return;
    };
    let outcome = diagnostics.handle_key(key);
    tracing::trace!(target: "kaijutsu_tui::keys", code = ?key.code, modifiers = ?key.modifiers,
        kind = ?key.kind, armed, surface = "diagnostics", ?outcome, "key");
    if outcome == crate::diagnostics::DiagnosticsOutcome::Dismiss {
        app.overlay.close();
    }
}

fn open_dashboard_topic(app: &mut App, topic_id: String) {
    let Some(picker) = app.overlay.picker() else { return };
    let mut boards = BoardsModel::new();
    boards.set_boards(crate::boards::board_entries(&[]));
    boards.set_topics(crate::boards::topic_entries(picker.topics(), true));
    let Some(index) = boards.topics.iter().position(|t| t.id == topic_id) else { return };
    boards.topic_idx = index;
    boards.focus = crate::boards::Focus::Posts;
    app.overlay = Overlay::Boards(boards);
    app.overlay_work.push(OverlayWork::LoadBoards { preserve_topics: true });
    apply_boards_outcome(app, BoardsOutcome::LoadPosts { topic_id });
}

fn apply_boards_outcome(app: &mut App, outcome: BoardsOutcome) {
    let selected_board = || app.overlay.boards().and_then(|m| m.selected_board()).map(|b| b.handle.clone());
    let work = match outcome {
        BoardsOutcome::None => return,
        BoardsOutcome::Dismiss => {
            app.overlay.close();
            return;
        }
        BoardsOutcome::LoadBoards => OverlayWork::LoadBoards { preserve_topics: false },
        BoardsOutcome::LoadTopics { board } => OverlayWork::LoadTopics { board },
        BoardsOutcome::LoadPosts { topic_id } => OverlayWork::LoadPosts { topic_id },
        BoardsOutcome::EditPostInVi { topic_id, post_number } => OverlayWork::OpenInVi {
            argv: vec!["board".into(), "edit".into(), format!("{topic_id}#{post_number}"), "--vi".into()],
            verb: "edit",
        },
        BoardsOutcome::ReplyInVi { topic_id, to } => {
            let mut argv = vec!["board".into(), "reply".into(), topic_id, "--vi".into()];
            if let Some(n) = to {
                argv.push("--to".into());
                argv.push(n.to_string());
            }
            OverlayWork::OpenInVi { argv, verb: "reply" }
        }
        BoardsOutcome::NewTopicInVi { board, title } => OverlayWork::OpenInVi {
            argv: vec!["board".into(), "post".into(), board, "--title".into(), title, "--vi".into()],
            verb: "post",
        },
        BoardsOutcome::ToggleResolve { topic_id, currently_resolved } => {
            let verb = if currently_resolved { "reopen" } else { "resolve" };
            OverlayWork::TopicVerb {
                argv: vec!["board".into(), verb.into(), topic_id],
                verb: verb.to_string(),
                done: topic_verb_done(verb),
                reload_board: selected_board(),
            }
        }
        BoardsOutcome::TogglePin { topic_id, currently_pinned } => {
            let verb = if currently_pinned { "unpin" } else { "pin" };
            OverlayWork::TopicVerb {
                argv: vec!["board".into(), verb.into(), topic_id],
                verb: verb.to_string(),
                done: topic_verb_done(verb),
                reload_board: selected_board(),
            }
        }
    };
    app.overlay_work.push(work);
}

/// Reload the active board's topics and selected topic's posts when a kernel
/// vi session closes back to the board browser.
pub(super) fn refresh_boards_after_editor(app: &mut App) {
    let board = app.overlay.boards().and_then(|m| m.selected_board()).map(|b| b.handle.clone());
    if let Some(board) = board {
        app.overlay_work.push(OverlayWork::LoadTopics { board });
    }
}

/// Whether a key asked the loop to open the REPL asynchronously.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Acted {
    Continue,
    OpenRepl,
}

/// What the key path remembers from one key to the next: the `Ctrl+A`
/// prefix and the `Ctrl+C` ladder.
pub(super) struct KeyState {
    pub(super) keys: Keys,
    interrupt_ladder: interrupt::Ladder,
}

impl KeyState {
    pub(super) fn new() -> Self {
        Self {
            keys: Keys::new(),
            interrupt_ladder: interrupt::Ladder::new(),
        }
    }
}

/// Act on one key.
pub(super) async fn act(
    bridge: &KernelBridge,
    app: &mut App,
    key_state: &mut KeyState,
    key: crossterm::event::KeyEvent,
    feeds: &mut Feeds,
    term_lock: &TermLock,
    width: u16,
) -> Result<Acted> {
    let KeyState { keys, interrupt_ladder } = key_state;
    // Full-screen vi surfaces own all raw keys except `Ctrl+A` prefix chords (`docs/input.md`).
    if editor::route_key(app, keys.claims(&key)) == editor::KeyRoute::FullScreen {
        act_full_screen(app, key, term_lock);
        return Ok(Acted::Continue);
    }
    // The ledger view captures its own keys while open — j/k/Esc are never
    // compose text. The `Ctrl+A` prefix pops over it, as it does over the
    // picker and the ask card (`docs/input.md`, "Keys").
    if app.overlay.ledger().is_some() && !keys.claims(&key) {
        asks::ledger_key(app, key);
        return Ok(Acted::Continue);
    }
    // An ask card owns keys once armed; until then keys go to the underlying surface
    // and defer arming. Release events don't arm or extend the timer.
    let card_owns_key = if key.kind == crossterm::event::KeyEventKind::Release {
        app.ask_card_armed()
    } else {
        app.ask_card_takes_key(Instant::now())
    };
    // An armed ask card keeps its own a/A/d/v/Esc; the scrolled view waits under it.
    if scrolled_takes_key(app, card_owns_key, keys, &key) {
        if scrolled_key(app, &key, term_lock, width) == ScrolledKey::Handled {
            return Ok(Acted::Continue);
        }
        app.snap_transcript();
    }

    // Armed ask card holds compose text while letting `Ctrl+A`/`Ctrl+C`/`Ctrl+Z` through.
    let intent = if card_owns_key {
        match asks::route_under_card(key, keys) {
            asks::CardRoute::Card(card_key) => {
                asks::card_key(app, card_key);
                return Ok(Acted::Continue);
            }
            asks::CardRoute::Held => return Ok(Acted::Continue),
            asks::CardRoute::Chord(intent) => intent,
        }
    } else {
        keys.interpret(key)
    };

    // Over a full-screen surface the prefix moves between seats and hands
    // vim its own `Ctrl+A`; the surface stays with its context
    // (`App::switch_to`). Nothing else is drawn there to act on.
    if app.screen.is_full_screen() {
        match chord_over_full_screen(&intent) {
            OverFullScreen::Run => {}
            OverFullScreen::ToSurface(key) => {
                act_full_screen(app, key, term_lock);
                return Ok(Acted::Continue);
            }
            OverFullScreen::Hold => {
                app.note("only seat chords and Ctrl+A a work over a full-screen surface");
                return Ok(Acted::Continue);
            }
        }
    }

    // Opt-in (`RUST_LOG=kaijutsu_tui::keys=trace`): it records every
    // keystroke, draft text included, so it never rides a broader filter.
    tracing::trace!(target: "kaijutsu_tui::keys", code = ?key.code, modifiers = ?key.modifiers,
        kind = ?key.kind, armed = keys.armed(), ?intent, "key");

    if app.overlay.is_open() {
        match chord_over_overlay(&intent, &app.overlay) {
            OverOverlay::Keep => {}
            OverOverlay::Hold => return Ok(Acted::Continue),
            OverOverlay::Close => {
                app.overlay.close();
                return Ok(Acted::Continue);
            }
            OverOverlay::CloseAndRun => {
                app.overlay.close();
            }
        }
    }

    if !matches!(intent, Intent::Tab | Intent::Ignored | Intent::LegendChanged) {
        app.completion = None;
    }

    match intent {
        Intent::Ignored | Intent::LegendChanged => {}
        Intent::Interrupt => {
            interrupt_ctrl_c(bridge, app, interrupt_ladder).await;
        }
        Intent::InputKey(key) => match tail_key(app, &key, width) {
            TailKey::Draft => compose_key(bridge, app, key, feeds, term_lock).await?,
            // The tail is already on screen; there is nothing below it.
            TailKey::Nothing => {}
            TailKey::LeaveTail(step) => leave_tail(app, width, step),
        },
        // `Ctrl+Z` opens the active context's kernel kaish REPL asynchronously
        // (swapping conversation for REPL while keeping the status bar and Ctrl+A chords).
        Intent::CtrlZ => {
            return Ok(Acted::OpenRepl);
        }
        Intent::SwitchSeat(n) => match app.seat_context(n) {
            Some(id) => switch_seat(bridge, app, id, feeds).await,
            None => app.note(format!("no context on seat {n}")),
        },
        Intent::StepSeat(step) => match app.seat_neighbor(step) {
            Some(id) => switch_seat(bridge, app, id, feeds).await,
            None => app.note("no seats"),
        },
        // `Ctrl+A ]` is `p`: one register holds the draft's yanks and
        // deletes and copy mode's yank.
        Intent::Paste => match app.current {
            Some(ctx) => match app.compose.put() {
                Some(ops) if ops.is_empty() => app.note("nothing to put — yank in the draft, or scroll up, then v and y"),
                Some(ops) => mirror_ops(app, ctx, &ops),
                None => app.note("close the ':' line before putting"),
            },
            None => app.note("no context attached"),
        },
        // `switch_seat` re-watches, which is what makes the toggle work
        // after a feed ended and dropped the context's view: a context with
        // no view renders nothing at all.
        Intent::LastContext => match app.previous {
            Some(id) => switch_seat(bridge, app, id, feeds).await,
            None => app.note("no previous context"),
        },
        Intent::OpenDiff => act_open_diff(app, width),
        Intent::OpenScore => super::surfaces::act_open_score(app, width),
        Intent::CopyMode => match app.current {
            // Already off the tail: the chord is where the reader is, not a
            // second entry that would re-anchor them at the live tail.
            Some(_) if !app.following() => app.clear_notice(),
            Some(_) => {
                leave_tail(app, width, Step::Still);
                app.clear_notice();
            }
            None => app.note("no context to read"),
        },
        Intent::PrefillKj(body) => match app.current {
            Some(ctx) => {
                let ops = app.compose.open_command(body);
                mirror_ops(app, ctx, &ops);
            }
            None => app.note("no context attached"),
        },
        Intent::NotYet(message) => app.note(message),
        Intent::Unbound(code) => {
            app.note(format!("Ctrl+A {} is not bound", crate::keys::key_label(code)))
        }
        Intent::CloseAndDemote => match app.current {
            Some(ctx) => close_and_demote(bridge, app, ctx, feeds).await,
            None => app.note("no context attached"),
        },
        Intent::OpenLedger => asks::request_ledger(app),
        Intent::Tab => {
            if app.completion.is_some() || app.compose.kj_typed().is_some() {
                apply_kj_completion(app);
            } else {
                // The key as it arrived, modifiers and all, not a
                // synthesized bare `Tab`: `keys.rs` only routes an
                // unmodified `Tab` here today, and a future modifier should
                // reach compose rather than be dropped on the floor.
                compose_key(bridge, app, key, feeds, term_lock).await?;
            }
        }
        Intent::TogglePicker => open_picker_now(app),
        Intent::ToggleBoards => open_boards(app),
        Intent::ToggleStage => open_stage(bridge, app, feeds),
        Intent::ToggleDiagnostics => open_diagnostics(app),
        // A local view change: no RPC, and a scrolled view stays where the
        // reader is (`docs/input.md`, "Folds").
        Intent::ToggleFold => match render::toggle_fold(app, width) {
            Ok(_) => app.clear_notice(),
            Err(why) => app.note(why),
        },
    }
    Ok(Acted::Continue)
}

/// Whether the scrolled transcript claims `key` for copy mode.
/// Yields to armed ask cards, `Ctrl+A` prefix/chords, and `Ctrl+O` fold toggle.
fn scrolled_takes_key(app: &App, card_owns_key: bool, keys: &Keys, key: &crossterm::event::KeyEvent) -> bool {
    app.scrolled().is_some() && !card_owns_key && !keys.claims(key) && !Keys::toggles_fold(key)
}

/// Whether the scrolled transcript handled a key or snapped back to the tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrolledKey {
    Handled,
    Snap,
}

/// Act on one key while the transcript is off the live tail.
/// Search and OSC 52 / register yanks run here because they need full rendered lines.
fn scrolled_key(
    app: &mut App,
    key: &crossterm::event::KeyEvent,
    term_lock: &TermLock,
    width: u16,
) -> ScrolledKey {
    // Release events arrive only where the terminal negotiated the enhanced
    // keyboard protocol; acting on both edges would scroll twice a press,
    // the same reason `Keys::interpret` drops them.
    if key.kind == crossterm::event::KeyEventKind::Release {
        return ScrolledKey::Handled;
    }
    // Keys arrive faster than frames — a wheel tick is three of them, and a
    // committed search is followed straight away by `v` — so the view is
    // settled against the current row counts before it reads one. Without
    // this a key would act on the rows the last frame drew.
    let index = render::row_index(app, width);
    let height = render::transcript_height(app, width);
    let outcome = {
        let Some(view) = app.scrolled_mut() else {
            return ScrolledKey::Snap;
        };
        view.settle(&index, height);
        copy::handle_key(view, key)
    };
    match outcome {
        copy::Outcome::Snap => ScrolledKey::Snap,
        copy::Outcome::Moved => ScrolledKey::Handled,
        copy::Outcome::Leave => {
            app.snap_transcript();
            ScrolledKey::Handled
        }
        copy::Outcome::Find { needle, from, forward, skip_current } => {
            let rows: Vec<String> = render::transcript_all_lines(app, width)
                .iter()
                .map(copy::line_text)
                .collect();
            if let Some(target) = copy::find(&rows, &needle, from, forward, skip_current)
                && let Some(view) = app.scrolled_mut()
            {
                view.jump_to(target);
            }
            ScrolledKey::Handled
        }
        copy::Outcome::Yank(start, end) => {
            let text = render::transcript_rows_text(app, width, start, end);
            app.snap_transcript();
            match write_osc52(term_lock, &text) {
                Ok(()) => app.note(format!("yanked {} lines — p or Ctrl+A ] puts", text.lines().count())),
                Err(e) => app.note(format!("clipboard write failed: {e}")),
            }
            app.compose.yank_lines(&text);
            ScrolledKey::Handled
        }
    }
}

/// How far leaving the live tail scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// `Ctrl+A [`: the same rows, now under copy mode's keys.
    Still,
    /// `Up`, which is also one third of a wheel tick.
    Line,
    /// `PageUp`.
    Page,
}

/// What a key means while the transcript is on the live tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailKey {
    /// The draft's, as ever.
    Draft,
    /// Nothing to do: the tail is already what is on screen.
    Nothing,
    /// Leave the tail and scroll.
    LeaveTail(Step),
}

/// `Up` at the top edge of the draft scrolls the transcript; `Down` at the
/// live tail does nothing (handles both typed arrows and wheel-as-arrows uniformly).
fn tail_key(app: &mut App, key: &crossterm::event::KeyEvent, width: u16) -> TailKey {
    use crossterm::event::KeyCode;
    // The `:` bar keeps `Up` and `Down` for its own history.
    if app.compose.command_line().is_some() {
        return TailKey::Draft;
    }
    match key.code {
        // Measured in the draft's *drawn* rows, not its logical lines: a
        // one-line draft wider than the screen has rows above and below the
        // cursor, and an `Up` from one of them belongs to the draft. A
        // one-row draft is the common case, so every `Up` scrolls.
        KeyCode::Up if app.compose.cursor_on_first_row(width) => TailKey::LeaveTail(Step::Line),
        KeyCode::PageUp => TailKey::LeaveTail(Step::Page),
        KeyCode::Down if app.compose.cursor_on_last_row(width) => TailKey::Nothing,
        KeyCode::PageDown => TailKey::Nothing,
        _ => TailKey::Draft,
    }
}

/// Leave the live tail: the view is anchored where it already sits, so the
/// screen does not move, and then it scrolls by `step`. The reader lands on
/// the view's last row, the way tmux enters copy mode at the current screen.
fn leave_tail(app: &mut App, width: u16, step: Step) {
    let page = render::transcript_height(app, width);
    let mut view = copy::Scrolled::entering(page);
    match step {
        Step::Still => {}
        Step::Line => view.scroll(-1),
        Step::Page => view.scroll(-(page as isize)),
    }
    // Settled here rather than on the first frame, so the readout the band
    // draws next says where the reader is instead of `line 0/0`.
    let index = render::row_index(app, width);
    view.settle(&index, page);
    // The place belongs to the context on screen. A context whose feed
    // ended has no transcript to place a reader in and renders nothing at
    // all, so say so rather than drop the gesture.
    if !app.set_scrolled(view) {
        app.note("no transcript here; Ctrl+A <digit> reattaches");
    }
}

/// A pasted newline as `\n`, whatever the terminal sent: xterm sends
/// `\r`, some send `\r\n`. Order matters — the pair first, or its `\r`
/// becomes a second newline.
fn normalize_paste(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Where a bracketed paste goes.
#[derive(Debug, PartialEq, Eq)]
enum PasteTarget {
    Draft,
    CommandLine,
    /// The alternate screen's editor session, by its kernel handle.
    Editor(u64),
    Refused(&'static str),
}

/// A paste is text for the draft, the `:` bar, or an open editor session.
/// Every other surface refuses it with a notice rather than reading it as
/// keys: a full-screen surface with no editor session (the diff viewer),
/// the picker's and the ledger's filters, and an ask card are not wired for
/// one. The editor's own `:` line refuses too, here rather than in the
/// kernel: the kernel refuses that paste as well (`PASTE_REFUSED_COMMAND_
/// LINE`), but its message rides `EditorState.message`, which the strip
/// draws only while no `:` line is open (`editor::strip_line`), so the
/// player would see nothing happen. A notice says why.
fn paste_target(app: &App) -> PasteTarget {
    if let Some(screen) = app.screen.editor() {
        if screen.state.command_line.is_some() {
            return PasteTarget::Refused("close the ':' line before pasting into the editor");
        }
        return PasteTarget::Editor(screen.session);
    }
    if editor::route_key(app, false) == editor::KeyRoute::FullScreen {
        return PasteTarget::Refused("paste on the alternate screen is not wired; use the draft");
    }
    if app.overlay.is_open() || app.ask_card_armed() {
        return PasteTarget::Refused("paste is not wired into this surface; Esc to the draft first");
    }
    if app.compose.command_line().is_some() { PasteTarget::CommandLine } else { PasteTarget::Draft }
}

/// Act on one `Event::Paste`. Line endings are normalized to `\n`, since
/// terminals differ on what they send for a pasted newline. The draft
/// takes it as one edit at the cursor, like `Ctrl+A ]`; the `:` bar takes
/// it flattened onto one line at its end; an open editor session takes it
/// as one `editorInsert` call, queued on the editor outbox behind the keys
/// before it (`kaijutsu_client::editor_outbox`).
pub(super) fn paste_text(app: &mut App, text: String) {
    let text = normalize_paste(&text);
    // A paste is typing: past a disarmed ask card it lands in the draft and
    // pushes arming out, as a key would.
    app.ask_card_takes_key(Instant::now());
    match paste_target(app) {
        PasteTarget::Refused(why) => app.note(why),
        PasteTarget::CommandLine => {
            let body = app.compose.command_line().map(|line| line[1..].to_string()).unwrap_or_default();
            let flat = text.lines().collect::<Vec<_>>().join(" ");
            app.compose.set_command_body(&format!("{body}{flat}"));
        }
        PasteTarget::Editor(session) => {
            if let Err(e) = app.editor_keys.insert(session, &text) {
                app.note(format!("paste not sent: {e:#}"));
            }
        }
        PasteTarget::Draft => {
            let Some(ctx) = app.current else {
                app.note("no context attached");
                return;
            };
            let ops = app.compose.paste(&text);
            mirror_ops(app, ctx, &ops);
        }
    }
}

/// One keystroke on the compose surface: mirror what the vi engine did onto
/// the context's draft block, and submit when it asks.
async fn compose_key(
    bridge: &KernelBridge,
    app: &mut App,
    key: crossterm::event::KeyEvent,
    feeds: &mut Feeds,
    term_lock: &TermLock,
) -> Result<()> {
    let Some(ctx) = app.current else {
        app.note("no context attached");
        return Ok(());
    };
    let action = app.compose.press(key);
    mirror_ops(app, ctx, &action.ops);
    // A yank in the draft goes to the system clipboard as copy mode's does.
    // The registers already hold it, so a terminal that drops OSC 52 loses
    // only the copy out.
    if let Some(text) = &action.yanked
        && let Err(e) = write_osc52(term_lock, text)
    {
        app.note(format!("clipboard write failed: {e}"));
    }
    if let Some(message) = action.notice {
        app.note(message);
    }
    if let Some(line) = action.command {
        handle_colon_line(bridge, app, ctx, line, feeds).await;
        return Ok(());
    }
    if action.submit {
        if app.compose.text().trim().is_empty() {
            return Ok(());
        }
        tracing::debug!(context = %ctx.short(), "submitting the draft");
        // Capture the edge as it stood before `mark_submitted` / `reset`.
        let edge = app.views.get(&ctx).and_then(|view| view.edge());
        // A person's context runs its draft as shell and starts no turn.
        let info = app.current_info();
        let is_shell = info.is_some_and(|info| info.performed_by_person);
        // Read liveness before this submit can mark its own turn running.
        let was_running_model = info.is_some_and(|info| !info.archived && info.performer.is_some() && !is_shell)
            && app.context_running(ctx);
        // The kernel snapshots its own copy of the draft, so the submit queues
        // behind every keystroke still on the wire.
        match app.drafts.submit(ctx, edge).await {
            Ok(block_id) => {
                app.mark_submitted(block_id);
                app.compose.reset();
                if was_running_model {
                    app.note("Input saved; a later model request can read it.");
                } else {
                    app.clear_notice();
                }
                // Mark running now; `ServerEvent::TurnStarted` or completion events update it.
                if !is_shell {
                    app.mark_turn_running(ctx);
                }
            }
            Err(e) => {
                tracing::warn!(context = %ctx.short(), error = %format!("{e:#}"), "submit failed");
                app.note(format!("submit failed: {e:#}"));
            }
        }
    }
    Ok(())
}

/// What a prefix chord does over the full-screen editor or diff viewer.
#[derive(Debug, PartialEq, Eq)]
enum OverFullScreen {
    /// Arming, and the chords that move between seats.
    Run,
    /// `Ctrl+A a`: the literal `Ctrl+A` belongs to the surface, not the draft.
    ToSurface(crossterm::event::KeyEvent),
    /// A chord for a surface that is not drawn here.
    Hold,
}

fn chord_over_full_screen(intent: &Intent) -> OverFullScreen {
    match intent {
        Intent::Ignored | Intent::LegendChanged | Intent::SwitchSeat(_) | Intent::StepSeat(_)
        | Intent::LastContext => OverFullScreen::Run,
        Intent::InputKey(key) => OverFullScreen::ToSurface(*key),
        _ => OverFullScreen::Hold,
    }
}

/// What a prefix chord does to the picker or ledger it fired over.
#[derive(Debug, PartialEq, Eq)]
enum OverOverlay {
    /// The overlay stays and the intent runs: arming, a notice.
    Keep,
    /// The overlay stays and the intent is dropped: it was draft text.
    Hold,
    /// The chord is the overlay's own toggle: it comes down, nothing else.
    Close,
    /// The chord goes somewhere else: the overlay comes down first.
    CloseAndRun,
}

/// A chord that changes surfaces closes the overlay. Legend changes and
/// notices leave it open.
fn chord_over_overlay(intent: &Intent, overlay: &Overlay) -> OverOverlay {
    match intent {
        Intent::Ignored | Intent::LegendChanged | Intent::NotYet(_) | Intent::Unbound(_)
        | Intent::Interrupt => OverOverlay::Keep,
        Intent::InputKey(_) | Intent::Tab | Intent::Paste => OverOverlay::Hold,
        Intent::TogglePicker if overlay.picker().is_some() => OverOverlay::Close,
        Intent::OpenLedger if overlay.ledger().is_some() => OverOverlay::Close,
        Intent::ToggleBoards if overlay.boards().is_some() => OverOverlay::Close,
        Intent::ToggleStage if overlay.stage().is_some() => OverOverlay::Close,
        Intent::ToggleDiagnostics if overlay.diagnostics().is_some() => OverOverlay::Close,
        _ => OverOverlay::CloseAndRun,
    }
}

/// Open the picker (`Ctrl+A "`) and ask for a roster round now, so its rows
/// are fresh before the next tick, as the stage's are.
fn open_picker_now(app: &mut App) {
    app.open_picker(kaijutsu_types::now_millis());
    app.roster_changed = true;
}

/// Open the full-screen Live Music / Stage surface (`Ctrl+A m`). The tracks
/// refresh and the selected track's score context hydrates in the background,
/// so its ABC score renders as soon as they land.
fn open_stage(bridge: &KernelBridge, app: &mut App, feeds: &mut Feeds) {
    app.overlay = Overlay::Stage(crate::stage::StageModel::new());
    app.roster_changed = true;
    start_hydrate(bridge, app, feeds);
}

/// Handle one keystroke on the full-screen Stage surface (`Ctrl+A m`).
pub(super) async fn handle_stage_key(
    bridge: &KernelBridge,
    app: &mut App,
    key: KeyEvent,
    feeds: &mut Feeds,
) -> Result<()> {
    let tracks = app.track_infos.clone();
    let latest_abc = app
        .overlay
        .stage()
        .and_then(|s| s.selected_track(&tracks))
        .and_then(|t| app.views.get(&t.score_context_id))
        .and_then(|v| crate::stage::latest_abc_in_blocks(v.mirror.blocks()));

    let outcome = match app.overlay.stage_mut() {
        Some(stage) => stage.handle_key(&key, &tracks, latest_abc),
        None => return Ok(()),
    };

    match outcome {
        // A new selection may need its score context; the hydrate rides its
        // own task.
        crate::stage::StageOutcome::None => start_hydrate(bridge, app, feeds),
        crate::stage::StageOutcome::Dismiss => {
            app.overlay.close();
        }
        crate::stage::StageOutcome::TogglePlayPause { track_id, playing } => {
            let sub = if playing { "pause" } else { "play" };
            app.overlay_work.push(OverlayWork::Transport {
                argv: vec!["transport".into(), sub.into(), "--track".into(), track_id],
            });
        }
        crate::stage::StageOutcome::Stop { track_id } => {
            app.overlay_work.push(OverlayWork::Transport {
                argv: vec!["transport".into(), "stop".into(), "--track".into(), track_id],
            });
        }
        crate::stage::StageOutcome::SetTempo { track_id, bpm } => {
            app.overlay_work.push(OverlayWork::Transport {
                argv: vec!["transport".into(), "tempo".into(), bpm.to_string(), "--track".into(), track_id],
            });
        }
        crate::stage::StageOutcome::SwitchContext(ctx) => {
            app.overlay.close();
            switch_seat(bridge, app, ctx, feeds).await;
        }
        crate::stage::StageOutcome::OpenFullScore { title, raw_abc } => {
            app.overlay.close();
            app.screen = ScreenMode::Score(Box::new(crate::score::ScoreScreen::open(title, raw_abc)));
            app.clear_notice();
        }
    }
    Ok(())
}

/// A key while a full-screen surface has the screen.
fn act_full_screen(app: &mut App, key: KeyEvent, term_lock: &TermLock) {
    if let Some(session) = app.screen.editor().map(|s| s.session) {
        // A key with no notation is refused rather than sent: the kernel's
        // `parse_keys` drops an unknown `<...>` token silently, so forwarding
        // one would look like a working key that does nothing.
        let Some(notation) = editor::key_notation(&key) else {
            return;
        };
        // Queued on the editor outbox: one call in flight, keys behind it
        // batched, and the answer lands through `land_editor_answer`.
        if let Err(e) = app.editor_keys.keys(session, &notation) {
            app.note(format!("editor key not sent: {e:#}"));
        }
        return;
    }

    if let ScreenMode::Diff(screen) = &mut app.screen {
        let body_h = screen.body_h();
        match diff::handle_key(screen, &key, body_h) {
            DiffKey::Close => app.screen = ScreenMode::Conversation,
            // The registers take the hunk as whole lines, and the clipboard
            // as copy mode's yank does.
            DiffKey::Yank(Some(text)) => {
                match write_osc52(term_lock, &text) {
                    Ok(()) => app.note(format!("yanked {} lines — p or Ctrl+A ] puts", text.lines().count())),
                    Err(e) => app.note(format!("clipboard write failed: {e}")),
                }
                app.compose.yank_lines(&text);
            }
            DiffKey::Yank(None) => app.note("no hunk to yank"),
            DiffKey::Scrolled | DiffKey::Ignored => {}
        }
        return;
    }

    if let ScreenMode::Score(screen) = &mut app.screen {
        let body_h = screen.body_h();
        match crate::score::handle_key(screen, &key, body_h) {
            crate::score::ScoreKey::Close => app.screen = ScreenMode::Conversation,
            crate::score::ScoreKey::Yank(text) => {
                match write_osc52(term_lock, &text) {
                    Ok(()) => app.note(format!("yanked {} lines of ABC — p or Ctrl+A ] puts", text.lines().count())),
                    Err(e) => app.note(format!("clipboard write failed: {e}")),
                }
                app.compose.yank_lines(&text);
            }
            crate::score::ScoreKey::ToggledRaw | crate::score::ScoreKey::Scrolled | crate::score::ScoreKey::Ignored => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::EditorOpen;
    use kaijutsu_types::ContextId;
    use crate::run::feeds::tests::{feeds_for_test, watched};

    /// A writer the test reads back: what a subscriber logged.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A key the picker reads never reaches `act`'s key line, so the picker
    /// logs its own on the same target, with what the key resolved to. An
    /// Enter on a picker with no rows resolves to nothing, and says so.
    #[test]
    fn a_picker_key_is_on_the_key_trace_with_its_outcome() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let bridge = KernelBridge::never_answers_for_test();
        let mut app = App::new("ann");
        app.open_picker(0);
        let (mut feeds, _hydrated) = feeds_for_test();
        let enter = KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
        tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(handle_picker_key(&bridge, &mut app, enter, false, &mut feeds)).expect("the key is handled");
        });
        let log = String::from_utf8(captured.0.lock().clone()).expect("utf-8");
        let line = log.lines().find(|l| l.contains("kaijutsu_tui::keys")).unwrap_or_else(|| panic!("no key line: {log:?}"));
        for field in ["code=Enter", "armed=false", "surface=\"picker\"", "outcome=None"] {
            assert!(line.contains(field), "{field} missing from {line:?}");
        }
        assert!(app.overlay.picker().is_some(), "an Enter that resolved to nothing leaves the picker up");
    }

    #[tokio::test]
    async fn compose_acknowledges_saved_input_only_for_a_running_model_context() {
        use kaijutsu_client::{DraftEdit, DraftSink, draft_outbox};
        use kaijutsu_types::{BlockId, InputEdge, PrincipalId};

        struct Acknowledge(BlockId);
        impl DraftSink for Acknowledge {
            async fn edit(&self, _: ContextId, _: &DraftEdit) -> Result<u64, String> {
                panic!("submitting an unchanged draft must not send another edit");
            }

            async fn submit(&self, context: ContextId, _: Option<InputEdge>) -> Result<BlockId, String> {
                assert_eq!(context, self.0.context_id);
                Ok(self.0)
            }

            async fn read(&self, _: ContextId) -> Result<String, String> {
                panic!("the submit must not read the draft back");
            }
        }

        for (label, listed, performer, person, running, expected) in [
            ("running model", true, Some("performer"), false, true, true),
            ("idle model", true, Some("performer"), false, false, false),
            ("running person shell", true, Some("performer"), true, true, false),
            ("unknown performer", true, None, false, true, false),
            ("unknown context", false, None, false, true, false),
        ] {
            let mut context = crate::picker::tests::ctx(label);
            context.performer = performer.map(str::to_owned);
            context.performed_by_person = person;
            context.hud.turn_in_flight = running;
            let id = context.id;
            let mut app = App::new("player");
            app.current = Some(id);
            if listed { app.contexts.push(context); }
            else { app.mark_turn_running(id); }
            app.compose = crate::compose::Compose::over("one more detail");
            app.note("previous notice");
            let block = BlockId::new(id, PrincipalId::new(), 1);
            let (drafts, writer, _landed) = draft_outbox::channel(Acknowledge(block));
            app.drafts = drafts;
            let bridge = KernelBridge::never_answers_for_test();
            let (mut feeds, _hydrated) = feeds_for_test();
            let enter = KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
            let term_lock = TermLock::default();
            tokio::pin!(writer);
            tokio::select! {
                result = compose_key(&bridge, &mut app, enter, &mut feeds, &term_lock) => result.unwrap(),
                _ = &mut writer => panic!("the draft writer stopped before acknowledging submit"),
            }
            assert!(app.compose.text().is_empty(), "{label}: accepted draft clears");
            assert_eq!(app.notice(), expected.then_some("Input saved; a later model request can read it."), "{label}");
        }
    }

    /// A refused submit leaves the draft as typed and marks nothing, so the
    /// kernel's copy is still the draft to read.
    #[test]
    fn a_refused_submit_leaves_the_draft_as_typed() {
        use kaijutsu_types::{BlockId, BlockSnapshot, PrincipalId, Role};
        let id = ContextId::new();
        let principal = PrincipalId::new();
        let mut app = App::new("ann");
        app.principal = Some(principal);
        app.current = Some(id);
        let mut context = crate::picker::tests::ctx("running model");
        context.id = id;
        context.performer = Some("performer".into());
        context.hud.turn_in_flight = true;
        app.contexts.push(context);
        let mut draft = BlockSnapshot::text(BlockId::new(id, principal, 1), None, Role::User, "echo hi");
        draft.status = kaijutsu_types::Status::Draft;
        let mut mirror = kaijutsu_client::ContextMirror::new(id);
        mirror.apply_snapshot(vec![draft], 3).unwrap();
        app.views.insert(id, crate::app::ContextView::new(mirror));
        app.compose = crate::compose::Compose::over("echo hi");
        // `App::new`'s outbox has no writer, so the submit is refused.
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let enter = KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
        let term_lock = TermLock::default();
        runtime.block_on(compose_key(&bridge, &mut app, enter, &mut feeds, &term_lock)).expect("the key is handled");
        assert_eq!(app.compose.text(), "echo hi");
        assert!(app.notice().is_some_and(|n| n.starts_with("submit failed")), "{:?}", app.notice());
        assert_eq!(app.current_draft().map(|(text, _)| text).as_deref(), Some("echo hi"));
    }

    #[test]
    fn over_a_full_screen_surface_the_prefix_moves_seats_and_feeds_vim() {
        let literal = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('a'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert_eq!(chord_over_full_screen(&Intent::LegendChanged), OverFullScreen::Run);
        assert_eq!(chord_over_full_screen(&Intent::SwitchSeat(3)), OverFullScreen::Run);
        assert_eq!(chord_over_full_screen(&Intent::LastContext), OverFullScreen::Run);
        assert_eq!(chord_over_full_screen(&Intent::InputKey(literal)), OverFullScreen::ToSurface(literal));
        assert_eq!(chord_over_full_screen(&Intent::TogglePicker), OverFullScreen::Hold);
        assert_eq!(chord_over_full_screen(&Intent::PrefillKj("kj context rotate ")), OverFullScreen::Hold);
    }

    /// Arming keeps the overlay, a seat switch takes it down, and an
    /// overlay's own chord only closes it.
    #[test]
    fn a_chord_over_an_overlay_closes_it_only_when_it_leaves() {
        let picker = || {
            let mut app = App::new("ann");
            app.open_picker(0);
            std::mem::take(&mut app.overlay)
        };
        let ledger = || Overlay::Ledger(Box::default());
        let boards = || Overlay::Boards(BoardsModel::new());
        let stage = || Overlay::Stage(crate::stage::StageModel::new());
        let diagnostics = || Overlay::Diagnostics(crate::diagnostics::DiagnosticsModel::new());

        assert_eq!(chord_over_overlay(&Intent::LegendChanged, &picker()), OverOverlay::Keep);
        assert_eq!(chord_over_overlay(&Intent::SwitchSeat(2), &picker()), OverOverlay::CloseAndRun);
        assert_eq!(chord_over_overlay(&Intent::LastContext, &ledger()), OverOverlay::CloseAndRun);
        assert_eq!(chord_over_overlay(&Intent::TogglePicker, &picker()), OverOverlay::Close);
        assert_eq!(chord_over_overlay(&Intent::TogglePicker, &ledger()), OverOverlay::CloseAndRun);
        assert_eq!(chord_over_overlay(&Intent::OpenLedger, &ledger()), OverOverlay::Close);
        assert_eq!(chord_over_overlay(&Intent::ToggleBoards, &boards()), OverOverlay::Close);
        assert_eq!(chord_over_overlay(&Intent::ToggleBoards, &picker()), OverOverlay::CloseAndRun);
        assert_eq!(chord_over_overlay(&Intent::ToggleStage, &stage()), OverOverlay::Close);
        assert_eq!(chord_over_overlay(&Intent::ToggleStage, &picker()), OverOverlay::CloseAndRun);
        assert_eq!(chord_over_overlay(&Intent::ToggleDiagnostics, &diagnostics()), OverOverlay::Close);
        assert_eq!(chord_over_overlay(&Intent::ToggleDiagnostics, &picker()), OverOverlay::CloseAndRun);
        assert_eq!(chord_over_overlay(&Intent::Paste, &picker()), OverOverlay::Hold);
        assert_eq!(chord_over_overlay(&Intent::Unbound(crossterm::event::KeyCode::Char('x')), &picker()), OverOverlay::Keep);
    }

    /// `Ctrl+O` is never one of copy mode's keys: it folds where the reader
    /// is, so the scrolled view must not take it and snap to the tail. A
    /// motion still belongs to the view.
    #[test]
    fn the_scrolled_transcript_leaves_ctrl_o_to_the_fold_toggle() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let id = ContextId::new();
        let mut app = App::new("ann");
        watched(&mut app, id);
        app.switch_to(id);
        assert!(app.set_scrolled(copy::Scrolled::entering(10)));
        let keys = Keys::new();
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(!scrolled_takes_key(&app, false, &keys, &ctrl_o), "Ctrl+O folds in place");
        let j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(scrolled_takes_key(&app, false, &keys, &j), "a motion is the view's");
    }

    /// `Up` at the top edge of the draft scrolls the transcript; `Down` at the live tail does nothing.
    #[test]
    fn up_scrolls_only_once_the_drafts_cursor_is_on_its_first_line() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let mut app = App::new("ann");

        // A one-row draft is the common case, so every `Up` scrolls.
        assert_eq!(tail_key(&mut app, &up, 80), TailKey::LeaveTail(Step::Line));
        assert_eq!(tail_key(&mut app, &down, 80), TailKey::Nothing, "the tail is already on screen");

        // Inside a taller draft `Up` moves the draft's cursor first, as vim
        // does, and scrolls once it is on the first row.
        app.compose.load_draft("one\ntwo");
        assert_eq!(tail_key(&mut app, &up, 80), TailKey::Draft);
        assert_eq!(tail_key(&mut app, &down, 80), TailKey::Nothing, "the cursor is on the last row");
        app.compose.press(up);
        assert!(app.compose.cursor_on_first_row(80), "the draft's own cursor moved up");
        assert_eq!(tail_key(&mut app, &up, 80), TailKey::LeaveTail(Step::Line));
        assert_eq!(tail_key(&mut app, &down, 80), TailKey::Draft, "there is a draft row below");
    }

    /// The rows are the drawn ones, not the logical lines: one long line
    /// wraps, and an `Up` from a continuation row belongs to the draft.
    #[test]
    fn a_wrapped_one_line_draft_keeps_its_own_arrows() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let mut app = App::new("ann");
        // One logical line, three rows at twenty columns; `load_draft` rests
        // the cursor on the last character.
        app.compose.load_draft(&"x".repeat(50));
        assert_eq!(app.compose.cursor_visual_row(20).1, 3, "three drawn rows");
        assert_eq!(tail_key(&mut app, &up, 20), TailKey::Draft, "a continuation row is the draft's");
        assert_eq!(tail_key(&mut app, &down, 20), TailKey::Nothing, "the last row");

        // `0` reaches the first drawn row (modalkit's `Up` is logical-line).
        app.compose.press(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        assert!(app.compose.cursor_on_first_row(20), "on the first drawn row now");
        assert_eq!(tail_key(&mut app, &up, 20), TailKey::LeaveTail(Step::Line));
        assert_eq!(tail_key(&mut app, &down, 20), TailKey::Draft, "rows below it in the draft");
    }

    #[test]
    fn the_page_keys_leave_the_tail_upward_and_do_nothing_downward() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("ann");
        let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        let page_down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(tail_key(&mut app, &page_up, 80), TailKey::LeaveTail(Step::Page));
        assert_eq!(tail_key(&mut app, &page_down, 80), TailKey::Nothing);
    }

    /// The `:` bar keeps `Up` and `Down` for its own history.
    #[test]
    fn the_colon_bar_keeps_the_arrow_keys() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("ann");
        app.compose.press(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        assert_eq!(tail_key(&mut app, &KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80), TailKey::Draft);
        assert_eq!(tail_key(&mut app, &KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 80), TailKey::Draft);
    }

    /// Leaving the tail anchors the view where it already is, so the screen
    /// does not move, and a page step is the transcript's own height.
    #[test]
    fn leaving_the_tail_takes_the_transcripts_height_for_a_page() {
        let mut app = App::new("ann");
        let id = ContextId::new();
        watched(&mut app, id);
        app.switch_to(id);
        app.screen_rows = 24;
        leave_tail(&mut app, 80, Step::Page);
        let view = app.scrolled().expect("off the tail");
        assert_eq!(view.page(), 21, "24 rows less the band's three");
        assert!(!app.following());
    }

    #[test]
    fn a_paste_goes_to_the_draft_or_the_colon_bar_and_nowhere_else() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("ann");
        assert_eq!(paste_target(&app), PasteTarget::Draft);

        app.compose.press(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        assert_eq!(paste_target(&app), PasteTarget::CommandLine);
        app.compose.press(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.open_picker(0);
        assert!(matches!(paste_target(&app), PasteTarget::Refused(_)), "the picker has no text field");
        app.overlay.close();

        app.screen = ScreenMode::Diff(crate::diff::DiffScreen::unparsed(
            "probe",
            "not a diff",
            "one\ntwo",
            &app.palette,
        ));
        assert!(
            matches!(paste_target(&app), PasteTarget::Refused(_)),
            "the diff viewer has no editor session — still refused"
        );

        editor::enter_editor(
            &mut app,
            EditorOpen {
                state: kaijutsu_client::EditorState {
                    session: 7,
                    text: "hello".to_string(),
                    cursor: 0,
                    mode: None,
                    dirty: false,
                    command_line: None,
                    message: None,
                    selection: None,
                    path: "notes.kai".to_string(),
                    arg_index: 0,
                    arg_count: 1,
                },
            },
        );
        assert_eq!(
            paste_target(&app),
            PasteTarget::Editor(7),
            "an open editor session takes a paste at the cursor"
        );

        // With the editor's `:` line open the strip draws that line, not
        // `EditorState.message`, so the kernel's refusal message would never
        // be seen; the tui refuses first and says so.
        app.screen.editor_mut().expect("editor open").state.command_line = Some(":w".to_string());
        assert!(
            matches!(paste_target(&app), PasteTarget::Refused(_)),
            "a paste while the editor's ':' line is open is refused with a notice"
        );
    }

    #[test]
    fn a_pasted_newline_is_one_newline_whatever_the_terminal_sent() {
        assert_eq!(normalize_paste("a\r\nb\rc\nd"), "a\nb\nc\nd");
    }

    /// `Ctrl+A t` opens Context Diagnostics over the attached context, and
    /// `Esc`, `q`, or the same chord closes it back to the conversation.
    #[tokio::test]
    async fn ctrl_a_t_opens_diagnostics_and_esc_or_q_closes_it() {
        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let term_lock = TermLock::default();
        let id = ContextId::new();
        let mut app = App::new("ann");
        watched(&mut app, id);
        app.switch_to(id);
        let mut key_state = KeyState::new();
        let ctrl_a = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('a'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        let t = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('t'),
            crossterm::event::KeyModifiers::NONE,
        );
        let esc = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        let q = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('q'),
            crossterm::event::KeyModifiers::NONE,
        );

        act(&bridge, &mut app, &mut key_state, ctrl_a, &mut feeds, &term_lock, 80)
            .await
            .expect("arm the prefix");
        act(&bridge, &mut app, &mut key_state, t, &mut feeds, &term_lock, 80)
            .await
            .expect("open diagnostics");
        assert!(app.overlay.diagnostics().is_some(), "Ctrl+A t opens Diagnostics");
        assert!(
            matches!(app.screen, ScreenMode::Conversation),
            "it is an overlay, not a screen mode"
        );
        assert!(app.current.is_some(), "the diagnostics view follows the attached context");

        handle_diagnostics_key(&mut app, esc, false);
        assert!(app.overlay.diagnostics().is_none(), "Esc closes Diagnostics");

        // Open again and close with q.
        open_diagnostics(&mut app);
        assert!(app.overlay.diagnostics().is_some());
        handle_diagnostics_key(&mut app, q, false);
        assert!(app.overlay.diagnostics().is_none(), "q closes Diagnostics");

        // The same chord over an open Diagnostics view closes it.
        open_diagnostics(&mut app);
        let overlay = std::mem::take(&mut app.overlay);
        assert_eq!(chord_over_overlay(&Intent::ToggleDiagnostics, &overlay), OverOverlay::Close);
    }

    #[test]
    fn opening_the_picker_asks_for_a_roster_round() {
        let mut app = App::new("ann");
        assert!(!app.roster_changed);
        open_picker_now(&mut app);
        assert!(app.overlay.picker().is_some());
        assert!(app.roster_changed, "the picker's rows read the roster; a round starts now");
    }

    /// The picker's last placement notice must not sit over the key hints
    /// while the player keeps navigating.
    #[test]
    fn the_next_picker_key_clears_the_last_notice() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("build a runtime");
        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let mut app = App::new("ann");
        app.open_picker(0);
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);

        app.note("the same key again confirms: archive");
        runtime
            .block_on(handle_picker_key(&bridge, &mut app, press(crossterm::event::KeyCode::Char('j')), false, &mut feeds))
            .expect("the key is handled");
        assert_eq!(app.notice(), None, "navigation clears a stale notice");

        app.note("kept");
        let mut release = press(crossterm::event::KeyCode::Char('j'));
        release.kind = crossterm::event::KeyEventKind::Release;
        runtime.block_on(handle_picker_key(&bridge, &mut app, release, false, &mut feeds)).expect("the key is handled");
        assert_eq!(app.notice(), Some("kept"), "a key release is not a keystroke");
    }

    #[tokio::test]
    async fn picker_placement_runs_quiet_on_the_attachment_but_targets_the_row() {
        let mut bridge = KernelBridge::never_answers_for_test();
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        bridge.quiet_calls = Some(tx);
        let (mut feeds, _hydrated) = feeds_for_test();
        let target = crate::picker::tests::ctx("review");
        let mut app = App::new("operator");
        app.set_contexts(vec![target.clone()]);
        for current in [Some(ContextId::new()), None] {
            app.current = current;
            app.open_picker(0);
            let key = KeyEvent::new(crossterm::event::KeyCode::Char('p'), crossterm::event::KeyModifiers::NONE);
            handle_picker_key(&bridge, &mut app, key, false, &mut feeds).await.unwrap();
            let (execution, argv) = calls.try_recv().expect("one quiet placement command");
            assert_eq!(argv, ["context", "promote", &target.id.to_hex()]);
            assert_eq!(execution, current.unwrap_or(target.id));
        }
    }

    /// A placement key is a UI gesture: it runs quiet, so the target's
    /// transcript gets no tool-call pair and its activity stays put. The
    /// real round trip is `terminal_fit`'s; this keeps the loud call out.
    #[test]
    fn placement_keys_run_quiet() {
        let body = |source: &str, name: &str| {
            let start = source.find(&format!("async fn {name}(")).unwrap_or_else(|| panic!("no `{name}`"));
            let rest = &source[start..];
            rest[..rest.find("\n}\n").expect("end of fn")].to_string()
        };
        let act = body(include_str!("act.rs"), "handle_picker_key");
        assert!(act.contains("bridge.execute_kj_quiet("), "{act}");
        assert!(!act.contains("bridge.execute_kj("), "the picker's placement verbs author no blocks");
        let seat = body(include_str!("seat.rs"), "close_and_demote");
        assert!(seat.contains("bridge.execute_kj_quiet("), "{seat}");
        assert!(!seat.contains("bridge.execute_kj("), "`Ctrl+A q` authors no blocks");
    }
}
