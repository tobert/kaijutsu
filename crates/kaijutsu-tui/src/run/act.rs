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

const CONSOLE_UNAVAILABLE: &str = "your root console is unavailable";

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
        PickerOutcome::SwitchConsole(id) => switch_console(bridge, app, Some(id), feeds).await,
        PickerOutcome::ConsoleUnavailable => app.note(CONSOLE_UNAVAILABLE),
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

async fn switch_console(bridge: &KernelBridge, app: &mut App, expected: Option<kaijutsu_types::ContextId>, feeds: &mut Feeds) {
    // A picker outcome may come from rows built before a listing changed.
    let target = crate::picker::live_own_root_console(&app.contexts, app.own_root_console_id);
    let Some(id) = target.filter(|id| expected.is_none_or(|expected| expected == *id)) else {
        app.note(CONSOLE_UNAVAILABLE);
        return;
    };
    app.overlay.close();
    if app.current != Some(id) {
        switch_seat(bridge, app, id, feeds).await;
    }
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
    // Once the held edit ends, a later chord opening a command bar must not
    // give the old anchor back to compose. Keep it in copy mode.
    if app.scroll_focus() == Some(copy::Focus::Copy) {
        app.focus_transcript_copy();
    }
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
        Intent::InputKey(key) => match draft_key(app, &key) {
            DraftKey::Edit => compose_key(bridge, app, key, feeds, term_lock).await?,
            DraftKey::Escape => {
                if app.scroll_focus() == Some(copy::Focus::Compose) {
                    app.snap_transcript();
                }
                compose_key(bridge, app, key, feeds, term_lock).await?;
            }
            DraftKey::Up(step) if app.following() => leave_tail(app, width, step),
            DraftKey::Up(step) => scroll_while_editing(app, width, step, -1),
            DraftKey::Down(step) if !app.following() => scroll_while_editing(app, width, step, 1),
            // The live tail is already on screen; there is nothing below it.
            DraftKey::Down(_) => {}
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
        Intent::SwitchConsole => switch_console(bridge, app, None, feeds).await,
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
            Some(_) => {
                if !app.focus_transcript_copy() {
                    leave_tail(app, width, Step::Still);
                }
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
    app.scroll_focus() == Some(copy::Focus::Copy)
        && !card_owns_key && !keys.claims(key) && !Keys::toggles_fold(key)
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

/// How far a transcript gesture moves the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// `Ctrl+A [`: the same rows, now under copy mode's keys.
    Still,
    Line,
    Page,
}

impl Step {
    fn rows(self, page: usize) -> isize {
        match self {
            Self::Still => 0,
            Self::Line => 1,
            Self::Page => page as isize,
        }
    }
}

/// What a key means when the draft, not copy mode, owns input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftKey {
    Edit,
    Escape,
    Up(Step),
    Down(Step),
}

fn draft_key(app: &mut App, key: &KeyEvent) -> DraftKey {
    use crossterm::event::{KeyCode, KeyModifiers};
    // The command bar keeps its keys, including arrows for `:` history.
    if app.compose.command_line().is_some() {
        return DraftKey::Edit;
    }
    match key.code {
        // Alternate scroll sends ordinary arrows. Let vi move between real
        // draft lines; a soft wrap is paint only and vi cannot move across it.
        KeyCode::Up if app.compose.cursor_line_edges().0 => DraftKey::Up(Step::Line),
        KeyCode::Down if app.compose.cursor_line_edges().1 => DraftKey::Down(Step::Line),
        KeyCode::PageUp => DraftKey::Up(Step::Page),
        KeyCode::PageDown => DraftKey::Down(Step::Page),
        KeyCode::Esc if key.modifiers == KeyModifiers::NONE => DraftKey::Escape,
        _ => DraftKey::Edit,
    }
}

/// Leave the live tail: the view is anchored where it already sits, so the
/// screen does not move, and then it scrolls by `step`. The reader lands on
/// the view's last row, the way tmux enters copy mode at the current screen.
fn leave_tail(app: &mut App, width: u16, step: Step) {
    let page = render::transcript_height(app, width);
    let mut view = copy::Scrolled::entering(page);
    let index = render::row_index(app, width);
    if step != Step::Still && app.compose.is_inserting() {
        // If the whole transcript fits, there is no older viewport to hold.
        // Keep following so the next message remains visible.
        if index.total() <= page && app.transcript().is_some() {
            return;
        }
        view.focus = copy::Focus::Compose;
    }
    view.scroll(-step.rows(page));
    // Settle before another key can act on the anchor, even before a frame.
    view.settle(&index, page);
    // The place belongs to the context on screen. A context whose feed
    // ended has no transcript to place a reader in and renders nothing at
    // all, so say so rather than drop the gesture.
    if !app.set_scrolled(view) {
        app.note("no transcript here; Ctrl+A <digit> reattaches");
    }
}

/// Scroll the held view without moving the draft cursor or entering copy mode.
fn scroll_while_editing(app: &mut App, width: u16, step: Step, direction: isize) {
    if app.scroll_focus() != Some(copy::Focus::Compose) {
        return;
    }
    let page = render::transcript_height(app, width);
    let index = render::row_index(app, width);
    let Some(view) = app.scrolled_mut() else { return };
    view.scroll(direction * step.rows(page));
    let top = view.settle(&index, page);
    if direction > 0 && top == index.total().saturating_sub(page) {
        app.snap_transcript();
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
        let text = app.compose.text();
        if text.trim().is_empty() {
            return Ok(());
        }
        tracing::debug!(context = %ctx.short(), "submitting the draft");
        let own_root = crate::picker::live_own_root_console(&app.contexts, app.own_root_console_id) == Some(ctx);
        // A person's context runs its draft as shell and starts no turn.
        let info = app.current_info();
        let is_shell = own_root || info.is_some_and(|info| info.performed_by_person);
        // Read liveness before this submit can mark its own turn running.
        let was_running_model = info.is_some_and(|info| !info.archived && info.performer.is_some() && !is_shell)
            && app.context_running(ctx);
        // Both routes queue behind edits. On Console the kernel compares its
        // retained draft with the text the person saw when pressing Enter.
        let result = if own_root {
            app.drafts.submit_shell_draft(ctx, text).await
        } else {
            let edge = app.views.get(&ctx).and_then(|view| view.edge());
            app.drafts.submit(ctx, edge).await
        };
        match result {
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
        | Intent::LastContext | Intent::SwitchConsole => OverFullScreen::Run,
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

    #[tokio::test]
    async fn compose_enter_uses_only_the_validated_own_root_console_route() {
        use kaijutsu_client::{DraftEdit, DraftSink, draft_outbox};
        use kaijutsu_types::{BlockId, InputEdge, PrincipalId};

        const TEXT: &str = "  echo 'café' | cat ";
        struct Route {
            block: BlockId,
            console: bool,
            refuse: bool,
        }
        impl DraftSink for Route {
            async fn edit(&self, _: ContextId, _: &DraftEdit) -> Result<u64, String> {
                panic!("Enter must not rewrite the draft");
            }

            async fn submit(&self, ctx: ContextId, _: Option<InputEdge>) -> Result<BlockId, String> {
                assert!(!self.console, "console submit must not fall back to UI");
                assert_eq!(ctx, self.block.context_id);
                Ok(self.block)
            }

            async fn submit_shell_draft(&self, ctx: ContextId, expected_text: String) -> Result<BlockId, String> {
                assert!(self.console, "only the caller's own root may use the console route");
                assert_eq!(ctx, self.block.context_id);
                assert_eq!(expected_text, TEXT);
                if self.refuse { Err("Draft changed; nothing was run".into()) } else { Ok(self.block) }
            }

            async fn read(&self, _: ContextId) -> Result<String, String> {
                panic!("Enter must compare against the displayed draft, not read it back");
            }
        }

        let mut context = crate::picker::tests::ctx("console");
        context.is_root_console = true;
        context.performed_by_person = true;
        let id = context.id;
        let block = BlockId::new(id, PrincipalId::new(), 1);
        let mut archived = context.clone();
        archived.archived = true;
        let mut not_root = context.clone();
        not_root.is_root_console = false;
        for (row, own_root, console, refuse) in [
            (Some(&context), Some(id), true, false),
            (Some(&context), Some(id), true, true),
            (Some(&context), Some(ContextId::new()), false, false),
            (Some(&context), None, false, false),
            (None, Some(id), false, false),
            (Some(&archived), Some(id), false, false),
            (Some(&not_root), Some(id), false, false),
        ] {
            let mut app = App::new("player");
            app.current = Some(id);
            app.own_root_console_id = own_root;
            app.contexts.extend(row.cloned());
            app.compose = crate::compose::Compose::over(TEXT);
            let (drafts, writer, _landed) = draft_outbox::channel(Route { block, console, refuse });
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
            if row.is_some() {
                assert!(!app.turn_running(id), "a shell draft does not start a model turn");
            }
            assert_eq!(app.compose.text(), if refuse { TEXT } else { "" });
            assert_eq!(app.notice(), refuse.then_some("submit failed: Draft changed; nothing was run"));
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
        assert_eq!(chord_over_full_screen(&Intent::SwitchConsole), OverFullScreen::Run);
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

    #[test]
    fn arrows_scroll_only_at_the_drafts_logical_edges() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let mut app = App::new("ann");

        assert_eq!(draft_key(&mut app, &up), DraftKey::Up(Step::Line));
        assert_eq!(draft_key(&mut app, &down), DraftKey::Down(Step::Line));

        app.compose.load_draft("one\ntwo");
        assert_eq!(draft_key(&mut app, &up), DraftKey::Edit);
        assert_eq!(draft_key(&mut app, &down), DraftKey::Down(Step::Line));
        app.compose.press(up);
        assert!(app.compose.cursor_on_first_row(80), "the draft's own cursor moved up");
        assert_eq!(draft_key(&mut app, &up), DraftKey::Up(Step::Line));
        assert_eq!(draft_key(&mut app, &down), DraftKey::Edit, "there is a draft line below");
    }

    #[test]
    fn a_wrapped_one_line_draft_has_no_vertical_vi_motion() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let mut app = App::new("ann");
        app.compose.load_draft(&"x".repeat(50));
        assert_eq!(app.compose.cursor_visual_row(20), (2, 3), "at the end of three drawn rows");
        assert_eq!(draft_key(&mut app, &up), DraftKey::Up(Step::Line));

        app.compose.press(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        assert!(app.compose.cursor_on_first_row(20), "on the first drawn row now");
        assert_eq!(draft_key(&mut app, &down), DraftKey::Down(Step::Line));
    }

    #[test]
    fn the_page_keys_scroll_the_transcript_by_a_page() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("ann");
        let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        let page_down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(draft_key(&mut app, &page_up), DraftKey::Up(Step::Page));
        assert_eq!(draft_key(&mut app, &page_down), DraftKey::Down(Step::Page));
    }

    /// The `:` bar keeps `Up` and `Down` for its own history.
    #[test]
    fn the_colon_bar_keeps_the_arrow_keys() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("ann");
        app.compose.press(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        assert_eq!(draft_key(&mut app, &KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)), DraftKey::Edit);
        assert_eq!(draft_key(&mut app, &KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)), DraftKey::Edit);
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

    fn scrolling_app(history: u64) -> App {
        use kaijutsu_types::{BlockId, BlockSnapshot, PrincipalId, Role};
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.screen_rows = 24;
        watched(&mut app, id);
        let principal = PrincipalId::new();
        let blocks = (1..=history).map(|seq| {
            let role = if seq % 2 == 0 { Role::User } else { Role::Model };
            BlockSnapshot::text(BlockId::new(id, principal, seq), None, role, format!("transcript line {seq}"))
        }).collect();
        let view = app.views.get_mut(&id).expect("watched context");
        view.mirror.apply_snapshot(blocks, 1).expect("snapshot applies");
        view.auto_fold();
        app.switch_to(id);
        app
    }

    /// `Up` (and the wheel, which alternate scroll turns into `Up` presses) in
    /// INSERT at the end of one long soft-wrapped draft line scrolls the
    /// transcript and leaves the draft cursor alone. Checking the visual row
    /// catches the logical-line mistake, where modalkit's `Up` either moves
    /// the draft cursor or does nothing and the transcript stays on the tail.
    #[tokio::test]
    async fn up_from_insert_at_the_end_of_a_long_wrapped_line_scrolls_without_moving_the_draft_cursor() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let width = 40;
        let mut app = scrolling_app(80);

        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let term_lock = TermLock::default();
        let mut key_state = KeyState::new();
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // One logical line that soft-wraps across several drawn rows; `a`
        // enters INSERT with the cursor after the last character.
        app.compose.load_draft(&"x".repeat(160));
        act(&bridge, &mut app, &mut key_state, press(KeyCode::Char('a')), &mut feeds, &term_lock, width)
            .await
            .expect("enter INSERT");
        assert_eq!(app.compose.mode_banner(), "-- INSERT --");
        let (cursor_row, draft_rows) = app.compose.cursor_visual_row(width);
        assert!(draft_rows > 1, "the draft line soft-wraps: {draft_rows} drawn rows");
        assert_eq!(cursor_row + 1, draft_rows, "the insert cursor is on the last drawn row");
        let draft_before = app.compose.text();
        let cursor_before = app.compose.cursor();
        let cell_before = app.compose.cursor_cell(width);
        let total = render::row_index(&mut app, width).total();
        let height = render::transcript_height(&mut app, width);
        assert!(total > height + 1, "enough transcript rows to scroll: {total} rows in {height}");
        assert!(app.following(), "the reader begins on the live tail");

        act(&bridge, &mut app, &mut key_state, press(KeyCode::Up), &mut feeds, &term_lock, width)
            .await
            .expect("Up is handled");

        assert!(!app.following(), "Up from INSERT really scrolls off the tail");
        {
            let view = app.scrolled().expect("the transcript is scrolled");
            assert_eq!(view.reader_row(), total - 2, "one Up scrolls one row off the live tail");
        }
        assert_eq!(app.compose.text(), draft_before, "Up does not edit the draft");
        assert_eq!(app.compose.cursor(), cursor_before, "Up does not move the draft cursor");
        assert_eq!(app.compose.cursor_cell(width), cell_before, "the draft cursor stays at the same cell");
        assert_eq!(app.compose.mode_banner(), "-- INSERT --", "the draft stays in INSERT");
    }

    /// `PageUp` from INSERT scrolls the transcript but leaves typing with the
    /// draft: the draft cursor stays visible, `j` (a copy-mode motion) is an
    /// edit at that point, and ordinary text edits there too without snapping
    /// the transcript. `Ctrl+A [` then gives the same anchor to copy mode,
    /// hiding the draft cursor and routing motions to the reader instead.
    #[tokio::test]
    async fn page_up_from_insert_keeps_editing_then_ctrl_a_bracket_enters_copy_mode_at_the_same_anchor() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let width = 80;
        let mut app = scrolling_app(80);

        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let term_lock = TermLock::default();
        let mut key_state = KeyState::new();
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

        app.compose.load_draft("draft line one\ndraft line two");
        act(&bridge, &mut app, &mut key_state, press(KeyCode::Char('a')), &mut feeds, &term_lock, width)
            .await
            .expect("enter INSERT");
        assert_eq!(app.compose.mode_banner(), "-- INSERT --");
        assert_eq!(app.compose.text().lines().count(), 2, "a multiline draft");
        let draft_before = app.compose.text();
        let cursor_before = app.compose.cursor();
        let cursor_on_screen = render::band_frame(&mut app, width, 0, false).cursor;
        assert!(cursor_on_screen.is_some(), "the draft cursor is visible on the live tail");
        let total = render::row_index(&mut app, width).total();
        let height = render::transcript_height(&mut app, width);
        assert!(total > 2 * height, "more than two screens of transcript: {total} rows in {height}");
        assert!(app.following());

        act(&bridge, &mut app, &mut key_state, press(KeyCode::PageUp), &mut feeds, &term_lock, width)
            .await
            .expect("PageUp is handled");

        assert!(!app.following(), "PageUp leaves the live tail");
        let (anchor_row, anchor_block) = {
            let view = app.scrolled().expect("the transcript is scrolled");
            (view.reader_row(), view.reader_block())
        };
        assert_eq!(app.compose.text(), draft_before, "PageUp does not touch the draft");
        assert_eq!(app.compose.cursor(), cursor_before, "PageUp leaves the draft cursor in place");
        assert_eq!(app.compose.mode_banner(), "-- INSERT --", "INSERT stays active");
        assert_eq!(
            render::band_frame(&mut app, width, 0, false).cursor,
            cursor_on_screen,
            "PageUp leaves the visible draft cursor on screen"
        );

        act(&bridge, &mut app, &mut key_state, press(KeyCode::Char('j')), &mut feeds, &term_lock, width)
            .await
            .expect("typing j is handled");
        assert_eq!(
            app.compose.text(),
            "draft line one\ndraft line twoj",
            "j edits the draft instead of moving copy mode's reader"
        );
        assert_eq!(app.compose.cursor(), cursor_before + 1, "the edit lands at the draft cursor");
        assert!(!app.following(), "editing does not snap the transcript to the tail");
        {
            let view = app.scrolled().expect("still scrolled");
            assert_eq!(view.reader_row(), anchor_row, "the scrolled anchor stays put while editing");
            assert_eq!(view.reader_block(), anchor_block, "same reader block while editing");
        }

        for ch in ['o', 'k'] {
            act(&bridge, &mut app, &mut key_state, press(KeyCode::Char(ch)), &mut feeds, &term_lock, width)
                .await
                .expect("typing text is handled");
        }
        assert_eq!(
            app.compose.text(),
            "draft line one\ndraft line twojok",
            "ordinary text edits at the same point"
        );
        assert_eq!(app.compose.cursor(), cursor_before + 3, "ordinary text advances the draft cursor");
        assert!(!app.following(), "ordinary editing does not snap the transcript");
        {
            let view = app.scrolled().expect("still scrolled");
            assert_eq!(view.reader_row(), anchor_row, "the anchor is unchanged after ordinary text");
            assert_eq!(view.reader_block(), anchor_block, "same reader block after ordinary text");
        }

        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        act(&bridge, &mut app, &mut key_state, ctrl_a, &mut feeds, &term_lock, width)
            .await
            .expect("arm Ctrl+A");
        act(&bridge, &mut app, &mut key_state, press(KeyCode::Char('[')), &mut feeds, &term_lock, width)
            .await
            .expect("Ctrl+A [ enters copy mode");

        assert!(!app.following(), "copy mode starts at the same off-tail anchor");
        {
            let view = app.scrolled().expect("copy mode stays scrolled");
            assert_eq!(view.reader_row(), anchor_row, "the reader did not move entering copy mode");
            assert_eq!(view.reader_block(), anchor_block, "same reader block entering copy mode");
        }
        assert!(
            render::band_frame(&mut app, width, 0, false).cursor.is_none(),
            "copy mode hides the draft cursor"
        );

        let draft_before_copy = app.compose.text();
        let cursor_before_copy = app.compose.cursor();
        act(&bridge, &mut app, &mut key_state, press(KeyCode::Char('k')), &mut feeds, &term_lock, width)
            .await
            .expect("k is handled by copy mode");
        assert_eq!(app.compose.text(), draft_before_copy, "copy mode draft keys are inactive");
        assert_eq!(app.compose.cursor(), cursor_before_copy, "copy mode does not move the draft cursor");
        let view = app.scrolled().expect("copy mode still scrolled");
        assert_eq!(view.reader_row(), anchor_row.saturating_sub(1), "k moves the copy-mode reader up one row");
    }

    #[tokio::test]
    async fn insert_scroll_keeps_following_when_the_transcript_fits() {
        use crossterm::event::{KeyCode, KeyModifiers};
        use kaijutsu_types::{BlockId, BlockSnapshot, PrincipalId, Role};
        let width = 80;
        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let term_lock = TermLock::default();
        for code in [KeyCode::Up, KeyCode::PageUp] {
            let mut app = scrolling_app(1);
            let mut keys = KeyState::new();
            app.compose.load_draft("draft");
            app.compose.press(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
            let height = render::transcript_height(&mut app, width);
            assert!(render::row_index(&mut app, width).total() < height);
            act(&bridge, &mut app, &mut keys, KeyEvent::new(code, KeyModifiers::NONE), &mut feeds, &term_lock, width)
                .await.expect("scroll key handled");
            assert!(app.following(), "{code:?} must not hold a view that cannot scroll");
            assert_eq!(app.compose.mode_banner(), "-- INSERT --");

            let id = app.current.expect("selected context");
            let view = app.views.get_mut(&id).expect("watched context");
            let mut blocks = view.mirror.blocks().to_vec();
            let text = format!("{}newest line", "another line\n\n".repeat(height));
            blocks.push(BlockSnapshot::text(BlockId::new(id, PrincipalId::new(), 2), None, Role::Model, text));
            view.mirror.apply_snapshot(blocks, 2).expect("new block arrives");
            let rows = render::transcript_window(&mut app, width, height as u16);
            assert!(rows.iter().any(|row| copy::line_text(row).contains("newest line")), "the new tail is visible");
        }
    }

    #[tokio::test]
    async fn switching_back_to_a_held_draft_restores_copy_focus_at_its_anchor() {
        use crossterm::event::{KeyCode, KeyModifiers};
        use kaijutsu_client::{DraftEdit, DraftSink, draft_outbox};
        use kaijutsu_types::{BlockId, InputEdge};

        struct ReadDraft(ContextId);
        impl DraftSink for ReadDraft {
            async fn edit(&self, _: ContextId, _: &DraftEdit) -> Result<u64, String> {
                panic!("switching contexts does not edit the draft");
            }

            async fn submit(&self, _: ContextId, _: Option<InputEdge>) -> Result<BlockId, String> {
                panic!("a reader's Enter must not submit the draft");
            }

            async fn read(&self, id: ContextId) -> Result<String, String> {
                Ok((if id == self.0 { "draft" } else { "other draft" }).into())
            }
        }

        let width = 80;
        let mut app = scrolling_app(80);
        let a = app.current.expect("selected context");
        let b = ContextId::new();
        watched(&mut app, b);
        let mut console = crate::picker::tests::ctx("home");
        console.id = b;
        console.is_root_console = true;
        let mut ordinary = crate::picker::tests::ctx("draft");
        ordinary.id = a;
        app.set_context_listing(vec![ordinary, console], Some(b));
        let bridge = KernelBridge::never_answers_for_test();
        let (mut feeds, _hydrated) = feeds_for_test();
        let term_lock = TermLock::default();
        let mut keys = KeyState::new();
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let prefix = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        let c = press(KeyCode::Char('c'));
        app.compose.load_draft("draft");
        app.compose.press(press(KeyCode::Char('a')));
        act(&bridge, &mut app, &mut keys, press(KeyCode::PageUp), &mut feeds, &term_lock, width)
            .await.expect("scroll key handled");
        let view = app.scrolled().expect("held view");
        let anchor = (view.reader_row(), view.reader_block());
        assert!(render::band_frame(&mut app, width, 0, false).cursor.is_some(), "compose owns keys before switching");

        let (drafts, writer, _landed) = draft_outbox::channel(ReadDraft(a));
        app.drafts = drafts;
        tokio::select! {
            () = async {
                app.invalidate_own_root_console();
                for key in [prefix, c] {
                    act(&bridge, &mut app, &mut keys, key, &mut feeds, &term_lock, width).await.unwrap();
                }
                assert_eq!(app.current, Some(a));
                let unavailable = app.notice().expect("the direct chord explains the missing console").to_owned();
                assert_eq!(unavailable, "your root console is unavailable");

                act(&bridge, &mut app, &mut keys, prefix, &mut feeds, &term_lock, width).await.unwrap();
                act(&bridge, &mut app, &mut keys, press(KeyCode::Char('"')), &mut feeds, &term_lock, width).await.unwrap();
                assert!(app.overlay.picker().is_some());
                handle_picker_key(&bridge, &mut app, c, false, &mut feeds).await.unwrap();
                assert_eq!(app.current, Some(a));
                assert!(app.overlay.picker().is_some());
                assert_eq!(app.notice(), Some(unavailable.as_str()), "a picker with no console row explains why c did not switch");

                app.own_root_console_id = Some(b);
                app.refresh_picker(0);
                app.own_root_console_id = None;
                handle_picker_key(&bridge, &mut app, c, false, &mut feeds).await.unwrap();
                assert_eq!(app.current, Some(a), "a stale picker cannot switch after root invalidation");
                assert!(app.overlay.picker().is_some());
                app.own_root_console_id = Some(b);
                handle_picker_key(&bridge, &mut app, c, false, &mut feeds).await.unwrap();
                assert_eq!(app.current, Some(b));
                assert!(!app.overlay.is_open());
                assert!(app.following(), "the other context stays on its tail");
                assert_eq!(app.compose.text(), "other draft");

                app.compose.press(press(KeyCode::Char('a')));
                for key in [prefix, c] {
                    act(&bridge, &mut app, &mut keys, key, &mut feeds, &term_lock, width).await.unwrap();
                }
                assert_eq!(app.compose.mode_banner(), "-- INSERT --", "an already-current console does not reload the draft");
                assert_eq!(app.previous, Some(a));
                for key in [prefix, prefix] {
                    act(&bridge, &mut app, &mut keys, key, &mut feeds, &term_lock, width).await.unwrap();
                }
                for key in [prefix, c] {
                    act(&bridge, &mut app, &mut keys, key, &mut feeds, &term_lock, width).await.unwrap();
                }
                assert_eq!(app.current, Some(b), "the direct chord switches from another context");
                for key in [prefix, prefix] {
                    act(&bridge, &mut app, &mut keys, key, &mut feeds, &term_lock, width).await.unwrap();
                }
            } => {}
            () = writer => panic!("draft writer stopped before switching back"),
        }

        assert_eq!(app.compose.text(), "draft");
        assert_eq!(app.compose.mode_banner(), "-- NORMAL --", "switching reloaded the draft");
        let view = app.scrolled().expect("the hot context kept its anchor");
        assert_eq!((view.reader_row(), view.reader_block()), anchor);
        assert!(render::band_frame(&mut app, width, 0, false).cursor.is_none(), "copy mode owns keys after switching back");
        let enter = press(KeyCode::Enter);
        // Check the route and the copy action without writing to the clipboard.
        assert!(scrolled_takes_key(&app, false, &keys.keys, &enter), "Enter goes to the reader, not submit");
        let mut view = app.scrolled().expect("copy view").clone();
        assert!(matches!(copy::handle_key(&mut view, &enter), copy::Outcome::Yank(..)));
    }
}
