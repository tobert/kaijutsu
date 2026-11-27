//! Client state: which contexts are watched and how each is shown, the
//! rank, the open asks, and what the status line says.
//!
//! Pure. Nothing here opens a connection, reads a clock, or draws a cell —
//! every value a decision needs is handed in, so the whole module is
//! unit-testable without a kernel and without a terminal.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use kaijutsu_client::{
    ConnectionStatus, ContextChange, ContextInfo, ContextMirror, RankedSeat, ranked_seats,
};
use kaijutsu_types::{
    AskSummary, BlockId, BlockKind, BlockSnapshot, ContextId, InputEdge, PrincipalId, Role,
};
use kaijutsu_viz::layout::Band;

use crate::compose::Compose;
use kaijutsu_client::{DraftOutbox, EditorOutbox};
use crate::register_outbox::RegisterOutbox;
use kaijutsu_client::draft_ledger::draft_of;
use crate::present::{Palette, WrapCache};
use kaijutsu_present::fold::{AutoFold, collapses_by_default};
use crate::status::{CacheHealth, SeatCell, StatusModel, cache_health};

/// The double-tap window, shared by `Ctrl+C Ctrl+C` and the prefix's
/// `Ctrl+A Ctrl+A` (`docs/input.md`, the app's `Esc Esc` pattern).
pub const DOUBLE_TAP: Duration = Duration::from_millis(500);

/// What a display shows for a context with no performer (the handoff log,
/// an MCP hub) where it shows the performer.
pub const NO_PERFORMER: &str = "-";

/// Where one context's transcript view sits over its blocks.
///
/// One per context, held on its [`ContextView`], so switching seats switches
/// buffers: a context left scrolled is still scrolled on return and a context
/// at its tail is still at its tail (`docs/tui.md`, "The buffer").
///
/// Following is the live tail: new blocks and streaming text move the view.
/// Scrolling stops it, and scrolling *is* copy mode — off the tail the
/// transcript owns vi motions, `v`, `y` and a search, and every other key
/// snaps it back (`docs/tui.md`, "Scrolling is copy mode"). Off the tail the
/// place is kept by block and line rather than by row, so a block streaming
/// above or below the reader does not move what they are reading.
#[derive(Default)]
pub struct TranscriptView {
    /// Where the reader is, while they are off the tail.
    pub scrolled: Option<crate::copy::Scrolled>,
}

impl TranscriptView {
    /// Whether the view is on the live tail, where new blocks move it.
    pub fn follow(&self) -> bool {
        self.scrolled.is_none()
    }

    /// Back to the live tail — `q`, `Esc`, `G`, a yank, or any key the
    /// scrolled view does not claim. Not a context switch: the place is this
    /// context's own and waits here for the reader's return.
    pub fn snap(&mut self) {
        self.scrolled = None;
    }
}

/// One watched context: its mirror, and how this client is showing it.
pub struct ContextView {
    pub mirror: ContextMirror,
    /// Per-block fold, this viewer's own: seeded from the block's `collapsed`
    /// field and [`collapses_by_default`] on first arrival, closed by
    /// [`Self::auto_fold`], and moved by `Ctrl+O` ([`Self::toggle_fold`]) or
    /// a sibling's `CollapsedChanged`. Carried forward per block, so a
    /// later change is not wiped by the next redraw.
    pub collapsed: HashMap<BlockId, bool>,
    /// Which blocks have had their fold decided (`kaijutsu_present::fold`).
    folds: AutoFold,
    /// Activity since this context was last on screen — screen's `@` flag.
    pub activity: bool,
    /// The block that ended the last transcript frame, and how many of its
    /// characters that frame drew — the inner `None` when the window cropped
    /// its tail (`render::transcript_window`). It is the player's edge
    /// on submit (`docs/prompts.md`, "The submit verb"); the outer `None`
    /// means this context has shown nothing at all.
    pub shown_tail: Option<(BlockId, Option<u64>)>,
    /// Where this context's transcript is: its live tail, or the place the
    /// reader scrolled to. It is the context's, not the screen's, so it
    /// survives a switch away and back for as long as the context stays
    /// resident (`App::hot_set`).
    pub transcript: TranscriptView,
}

impl ContextView {
    pub fn new(mirror: ContextMirror) -> Self {
        let mut view = Self {
            mirror,
            collapsed: HashMap::new(),
            folds: AutoFold::default(),
            activity: false,
            shown_tail: None,
            transcript: TranscriptView::default(),
        };
        view.auto_fold();
        view
    }

    /// Bring the folds up to date with the mirror. Run after every change
    /// to it: a delivery, a rehydrate landing, a new view.
    ///
    /// A block seen for the first time takes its first-arrival fold. Then
    /// each block that [`folds_when_followed`](kaijutsu_present::fold::folds_when_followed)
    /// and now has a block after it folds, once (`AutoFold::sweep`) — except
    /// the block a scrolled reader is reading, which is decided and left
    /// open, so a fold never moves the text under the reader
    /// (`docs/tui.md`, "Folds").
    pub fn auto_fold(&mut self) {
        for block in self.mirror.blocks() {
            self.collapsed
                .entry(block.id)
                .or_insert_with(|| block.collapsed || collapses_by_default(block.kind));
        }
        let held = self.transcript.scrolled.as_ref().and_then(crate::copy::Scrolled::reader_block);
        let fold = self.folds.sweep(self.mirror.blocks(), held);
        if !fold.is_empty() {
            for id in fold {
                self.collapsed.insert(id, true);
            }
            if let Some(scrolled) = self.transcript.scrolled.as_mut() {
                scrolled.refolded();
            }
        }
        let live: HashSet<BlockId> = self.mirror.blocks().iter().map(|b| b.id).collect();
        self.folds.retain(&live);
    }

    /// Open `block` if it is folded and fold it if it is open — `Ctrl+O`.
    /// The fold is this viewer's: nothing is sent to the kernel. `false`
    /// when the mirror does not hold the block. The viewer's move settles
    /// the block's fold: the rule never folds it again (`AutoFold::decide`).
    pub fn toggle_fold(&mut self, block: BlockId) -> bool {
        let Some(folded) = self.mirror.block(&block).map(|b| self.is_collapsed(b)) else {
            return false;
        };
        self.collapsed.insert(block, !folded);
        self.folds.decide(block);
        if let Some(scrolled) = self.transcript.scrolled.as_mut() {
            scrolled.refolded();
        }
        true
    }

    /// Whether a block renders collapsed right now.
    pub fn is_collapsed(&self, block: &BlockSnapshot) -> bool {
        self.collapsed
            .get(&block.id)
            .copied()
            .unwrap_or_else(|| block.collapsed || collapses_by_default(block.kind))
    }

    /// The player's edge of context, as of the last frame this view drew:
    /// the newest block it had shown, and how much of it. `None` when this
    /// context has shown nothing at all, so the caller sends no edge rather
    /// than guess (`docs/prompts.md`, "The submit verb").
    pub fn edge(&self) -> Option<InputEdge> {
        self.shown_tail.map(|(block, shown)| InputEdge { block, shown })
    }
}

/// The surface laid over the transcript. One at a time: opening one
/// replaces whatever was up, so two can never be alive together.
#[derive(Default)]
pub enum Overlay {
    #[default]
    None,
    Picker(crate::picker::PickerModel),
    Ledger(crate::asks::LedgerViewState),
    Boards(crate::boards::BoardsModel),
    Stage(crate::stage::StageModel),
}

impl Overlay {
    pub fn picker(&self) -> Option<&crate::picker::PickerModel> {
        match self {
            Overlay::Picker(m) => Some(m),
            _ => None,
        }
    }

    pub fn picker_mut(&mut self) -> Option<&mut crate::picker::PickerModel> {
        match self {
            Overlay::Picker(m) => Some(m),
            _ => None,
        }
    }

    pub fn ledger(&self) -> Option<&crate::asks::LedgerViewState> {
        match self {
            Overlay::Ledger(m) => Some(m),
            _ => None,
        }
    }

    pub fn ledger_mut(&mut self) -> Option<&mut crate::asks::LedgerViewState> {
        match self {
            Overlay::Ledger(m) => Some(m),
            _ => None,
        }
    }

    pub fn boards(&self) -> Option<&crate::boards::BoardsModel> {
        match self {
            Overlay::Boards(m) => Some(m),
            _ => None,
        }
    }

    pub fn boards_mut(&mut self) -> Option<&mut crate::boards::BoardsModel> {
        match self {
            Overlay::Boards(m) => Some(m),
            _ => None,
        }
    }

    pub fn stage(&self) -> Option<&crate::stage::StageModel> {
        match self {
            Overlay::Stage(m) => Some(m),
            _ => None,
        }
    }

    pub fn stage_mut(&mut self) -> Option<&mut crate::stage::StageModel> {
        match self {
            Overlay::Stage(m) => Some(m),
            _ => None,
        }
    }

    pub fn is_open(&self) -> bool {
        !matches!(self, Overlay::None)
    }

    pub fn close(&mut self) {
        *self = Overlay::None;
    }
}

/// The whole client's state.
pub struct App {
    /// The local principal's display name, for the role divider.
    pub identity: String,
    /// The last `list_contexts` answer.
    pub contexts: Vec<ContextInfo>,
    /// Counts the listings [`Self::set_contexts`] has stored, so a refresh
    /// round read before a newer one can be told apart from it.
    listing_epoch: u64,
    /// The rank, recomputed from `contexts` — the same seats the app and an
    /// ACP session list, in the same order.
    pub seats: Vec<RankedSeat>,
    pub current: Option<ContextId>,
    /// Where `Ctrl+A Ctrl+A` goes.
    pub previous: Option<ContextId>,
    /// The context whose `Ctrl+A q` came back latched, and when: the same
    /// chord on it within `run::seat::CLOSE_CONFIRM_WINDOW` confirms the step.
    pub close_armed: Option<(ContextId, std::time::Instant)>,
    pub views: HashMap<ContextId, ContextView>,
    pub connection: Option<ConnectionStatus>,
    /// The compose surface — a modalkit `VimMachine` over the context's
    /// kernel-owned draft block, and the `:` bar (`compose.rs`).
    pub compose: Compose,
    /// Where compose edits go to reach the kernel's draft, in order.
    pub drafts: DraftOutbox,
    /// Where keys and pastes for a full-screen editor session go, in order.
    pub editor_keys: EditorOutbox,
    /// Where the vi register writes a key made go to reach the kernel, in
    /// order.
    pub register_puts: RegisterOutbox,
    pub palette: Palette,
    /// The terminal's row count, from the last size the event loop read.
    /// Sizes what may grow with the screen (the compose cap).
    pub screen_rows: u16,
    pub wrap: WrapCache,
    pub quit: bool,
    /// This client's own principal, from `whoami`. It selects which draft
    /// block in the mirror is ours — there is at most one per
    /// (context, principal).
    pub principal: Option<PrincipalId>,
    notice: Option<String>,
    /// Contexts this client currently believes have a turn running: set on
    /// this client's own submit (`compose_key`) and on
    /// `ServerEvent::TurnStarted`, cleared on `TurnCompleted`/`TurnFailed`
    /// for that context, and forgotten wholesale when events are known lost
    /// (`forget_turn_liveness`). **Partial**: an interactive submit from
    /// another client or peer names no start this client observes unless it
    /// is already watching that context (`docs/tui.md`, "Ctrl+C reclaimed")
    /// — it is what `Ctrl+C`'s ladder and `:q`'s warning read, not an
    /// authoritative turn registry.
    pub turns_running: HashSet<ContextId>,
    /// The block each context's last submit from this client answered with.
    /// The feed can still show the submitted draft as a draft after the
    /// answer, holding the sent text; read again, it would refill the compose
    /// line the reset just cleared. [`Self::current_draft`] skips every draft
    /// that submit took (`kaijutsu_client::draft_ledger::draft_of`). Kept per
    /// context, so a submit elsewhere does not let this one's echo back in.
    submitted: HashMap<ContextId, BlockId>,
    /// What the owned screen is showing. A full-screen surface — the
    /// editor, the diff viewer — takes the whole screen
    /// (`docs/tui.md`, "The owned screen"), and the key path early-returns
    /// on it, which is what makes
    /// the editor the sanctioned raw key reader.
    pub screen: crate::editor::ScreenMode,
    /// The full-screen surface each other context was left in. A seat switch
    /// parks [`Self::screen`] under the context it belongs to and restores
    /// whatever the target was left in ([`Self::switch_to`]).
    pub parked_screens: HashMap<ContextId, crate::editor::ScreenMode>,
    /// The open asks across every context, keyed by request id: the last
    /// synced [`kaijutsu_client::LedgerState`] folded in by
    /// [`crate::asks::fold_ledger`]. A seat's `!` and the status line's `!n`
    /// read it.
    pub open_asks: BTreeMap<String, AskSummary>,
    /// Open asks whose card must not come up again on its own: put aside
    /// with `Esc`, answered from the card and waiting for the ledger to
    /// close it, or left for the ledger view with `v`. Pruned to
    /// [`Self::open_asks`] on every fold.
    pub asks_set_aside: HashSet<String>,
    /// Whether a synced ledger state has been folded in yet. The first fold
    /// is the baseline: the asks it brings were open before this client
    /// looked, so they are not news ([`crate::asks::NotifySeen::baseline`]).
    pub ledger_folded: bool,
    /// Asks whose card read found nothing or failed. Not read again until
    /// the next fold, so a stale open set cannot make the card read spin.
    pub card_reads_missed: HashSet<String>,
    /// Kernel work about asks that keys asked for. The key path only
    /// records it; the event loop drains it and runs each item on its own
    /// task (`crate::run`), so no key waits on the kernel for an ask.
    pub ask_work: Vec<crate::asks::AskWork>,
    /// Kernel work the boards browser and the stage asked for, run the same
    /// way as [`Self::ask_work`].
    pub overlay_work: Vec<crate::overlay_work::OverlayWork>,
    /// The ask card showing in the live region, when one is — never more
    /// than one at a time (`docs/tui.md`, "Asks": it draws as an overlay, it
    /// is not a queue of modals).
    pub ask_card: Option<crate::asks::AskCardState>,
    /// The ask card's arming: whether its answer keys act yet
    /// ([`Self::tick_ask_arming`]).
    ask_arming: Option<crate::asks::CardArming>,
    /// The `kj` command catalog (`get_kj_command_catalog`), fetched once at
    /// connect and cached for `:kj ` completion (`completion.rs`).
    pub kj_catalog: Vec<kaijutsu_client::rpc::KjCommandInfo>,
    /// The `:kj ` completion candidates, when `Tab` has opened them.
    pub completion: Option<crate::completion::KjCompletion>,
    /// The last `listTracks` answer, refreshed on [`crate::run`]'s
    /// [`REFRESH`](crate::run) cadence — feeds the picker's TRACKS section
    /// and the status line's `bar.beat` figure (`docs/tui.md`, "TRACKS +
    /// beat"). Kept as [`crate::picker::TrackRow`] so both readers agree
    /// on `bar`/`beat`.
    pub tracks: Vec<crate::picker::TrackRow>,
    /// Full `TrackInfo` list from the last `listTracks` poll — feeds the Stage
    /// surface (`Ctrl+A m`) with `attached` chairs, `beats_per_phrase`, and
    /// `clock_kind`.
    pub track_infos: Vec<kaijutsu_client::TrackInfo>,
    /// Per-track beat phasors, fed from `ServerEvent::BeatSync` on the
    /// kernel-wide event stream (`docs/tui.md`, "Timing to music").
    pub beats: kaijutsu_present::beats::WellBeats,
    /// The picker's single-line tail buffer, fed from the same kernel-wide
    /// stream, independent of which context is watched.
    pub tails: crate::picker::PickerTails,
    /// The one surface laid over the transcript, if any: the context
    /// browser (`Ctrl+A "` / `Ctrl+A w`), the ledger view (`Ctrl+A l`), the
    /// message board browser (`Ctrl+A b`) or the stage (`Ctrl+A m`).
    pub overlay: Overlay,
    /// A kj verb this client ran may have changed the roster: a placement
    /// from the picker or any `:kj` line. The loop takes it and starts a
    /// refresh round now.
    pub roster_changed: bool,
    /// Whether the terminal reports itself focused (DECSET 1004,
    /// `Event::FocusGained`/`FocusLost`). `true` until told otherwise: a
    /// terminal that never reports focus never sends `FocusLost`, and a
    /// client that assumed the worst would stop animating everywhere it is
    /// not supported (`docs/tui.md`, "What owning the screen lets us use").
    pub focused: bool,
    /// Contexts whose rotation successor we already primed `:kj context switch`
    /// for, so dismissing the prompt with `Esc` does not re-prime on later ticks.
    pub rotation_primed: HashSet<ContextId>,
    /// The playing track's beat envelope, sampled against `Instant::now()`
    /// once per redraw tick in [`crate::run`] — the only place this module
    /// reads a live clock. [`Self::track_figure`] projects it; nothing here
    /// samples `beats` directly.
    pub track_pulse: bool,
    /// Kitty graphics protocol cache and pending wire-command queue.
    /// Disabled by default (`KittyStore::disabled()`) for tests and non-Kitty
    /// terminals; enabled in [`crate::run::run`] when detected or requested.
    pub kitty: crate::kitty::KittyStore,
    /// Cached inline ABC score measurements so `plan_rows` and key paths never
    /// re-engrave or upload off-screen blocks.
    pub inline_scores: crate::score::InlineScoreCache,
}

impl App {
    pub fn new(identity: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
            contexts: Vec::new(),
            listing_epoch: 0,
            seats: Vec::new(),
            current: None,
            previous: None,
            close_armed: None,
            views: HashMap::new(),
            connection: None,
            compose: Compose::new(),
            drafts: DraftOutbox::default(),
            editor_keys: EditorOutbox::default(),
            register_puts: RegisterOutbox::default(),
            palette: Palette::tokyo_midnight(),
            screen_rows: 24,
            wrap: WrapCache::new(),
            quit: false,
            principal: None,
            notice: None,
            turns_running: HashSet::new(),
            submitted: HashMap::new(),
            screen: crate::editor::ScreenMode::Conversation,
            parked_screens: HashMap::new(),
            open_asks: BTreeMap::new(),
            asks_set_aside: HashSet::new(),
            ledger_folded: false,
            card_reads_missed: HashSet::new(),
            ask_work: Vec::new(),
            overlay_work: Vec::new(),
            ask_card: None,
            ask_arming: None,
            kj_catalog: Vec::new(),
            completion: None,
            tracks: Vec::new(),
            track_infos: Vec::new(),
            beats: kaijutsu_present::beats::WellBeats::default(),
            tails: crate::picker::PickerTails::new(),
            overlay: Overlay::None,
            track_pulse: false,
            focused: true,
            rotation_primed: HashSet::new(),
            roster_changed: false,
            kitty: crate::kitty::KittyStore::disabled(),
            inline_scores: crate::score::InlineScoreCache::new(),
        }
    }

    /// Take a fresh `list_contexts` answer and recompute the rank.
    pub fn set_contexts(&mut self, contexts: Vec<ContextInfo>) {
        self.seats = ranked_seats(&contexts);
        self.contexts = contexts;
        self.listing_epoch += 1;
    }

    /// Which listing the app holds: it changes at every [`Self::set_contexts`].
    pub fn listing_epoch(&self) -> u64 {
        self.listing_epoch
    }

    /// The contexts carrying the `@` activity flag — the set the picker's
    /// rows and the status line's rank both read.
    pub fn activity_set(&self) -> std::collections::HashSet<ContextId> {
        self.views.iter().filter(|(_, v)| v.activity).map(|(id, _)| *id).collect()
    }

    /// Open the picker over what the app holds now.
    pub fn open_picker(&mut self, now_millis: u64) {
        self.overlay = crate::app::Overlay::Picker(crate::picker::PickerModel::build(
            &self.contexts,
            &self.tracks,
            &self.activity_set(),
            &self.tails,
            now_millis,
        ));
    }

    /// Rebuild an open picker over what the app holds now, keeping its
    /// cursor and filter (`PickerModel::refreshed`). No-op when it is
    /// closed. The refresh calls this after every round so a promote,
    /// a demote, or an archive from any seat shows without reopening.
    pub fn refresh_picker(&mut self, now_millis: u64) {
        if let Some(picker) = self.overlay.picker() {
            let refreshed = picker.refreshed(&self.contexts, &self.tracks, &self.activity_set(), &self.tails, now_millis);
            self.overlay = Overlay::Picker(refreshed);
        }
    }

    pub fn info(&self, id: ContextId) -> Option<&ContextInfo> {
        self.contexts.iter().find(|c| c.id == id)
    }

    pub fn current_info(&self) -> Option<&ContextInfo> {
        self.current.and_then(|id| self.info(id))
    }

    pub fn current_view(&self) -> Option<&ContextView> {
        self.current.and_then(|id| self.views.get(&id))
    }

    /// What a status-line notice calls a context: its label, or its short id
    /// when it has none — the same name the status line's seat cells use.
    pub fn label_for(&self, id: ContextId) -> String {
        self.info(id)
            .map(|c| c.label.clone())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| id.short())
    }

    /// The context sitting on seat `digit`, or `None` when the rank is
    /// shorter than that.
    pub fn seat_context(&self, digit: usize) -> Option<ContextId> {
        self.seats.get(digit).map(|s| s.context_id)
    }

    /// The seat one step from the context on screen, wrapping at either end
    /// — `Ctrl+A n` (`+1`) and `Ctrl+A p` (`-1`), screen's next/previous
    /// window. A context not on the rank (nothing on screen, or an
    /// unranked one) steps from the top for `n` and the bottom for `p`.
    /// `None` only when there are no seats at all.
    pub fn seat_neighbor(&self, step: isize) -> Option<ContextId> {
        let len = self.seats.len();
        if len == 0 {
            return None;
        }
        let here = self
            .current
            .and_then(|id| self.seats.iter().position(|s| s.context_id == id));
        let next = match here {
            Some(i) => (i as isize + step).rem_euclid(len as isize) as usize,
            None if step > 0 => 0,
            None => len - 1,
        };
        self.seat_context(next)
    }

    /// Switch to a context, remembering where we came from. Switching to the
    /// context already on screen is a no-op, so `Ctrl+A Ctrl+A` never
    /// collapses onto itself.
    ///
    /// The transcript is not touched: each context carries its own
    /// ([`ContextView::transcript`]), so a context left scrolled comes back
    /// scrolled and one at its tail comes back at its tail.
    pub fn switch_to(&mut self, id: ContextId) {
        if self.current == Some(id) {
            return;
        }
        // The surface belongs to the context it was opened in: it stays
        // there, and the target shows whatever it was left in.
        let leaving = std::mem::take(&mut self.screen);
        if let Some(old) = self.current
            && leaving.is_full_screen()
        {
            self.parked_screens.insert(old, leaving);
        }
        self.screen = self.parked_screens.remove(&id).unwrap_or_default();
        self.previous = self.current;
        self.current = Some(id);
        if let Some(view) = self.views.get_mut(&id) {
            view.activity = false;
        }
        // The card is the current context's ask; leaving that context takes
        // it down. The ask stays open and its card comes up again on return
        // (`crate::asks::card_candidate`).
        self.ask_card = None;
    }

    /// The transcript view of the context on screen. `None` when nothing is
    /// on screen or its feed ended — a context with no [`ContextView`]
    /// renders nothing at all, so there is no transcript to place a reader
    /// in.
    pub fn transcript(&self) -> Option<&TranscriptView> {
        self.current.and_then(|id| self.views.get(&id)).map(|v| &v.transcript)
    }

    pub fn transcript_mut(&mut self) -> Option<&mut TranscriptView> {
        let id = self.current?;
        self.views.get_mut(&id).map(|v| &mut v.transcript)
    }

    /// Where the reader is in the transcript on screen, while they are off
    /// its live tail.
    pub fn scrolled(&self) -> Option<&crate::copy::Scrolled> {
        self.transcript().and_then(|t| t.scrolled.as_ref())
    }

    pub fn scrolled_mut(&mut self) -> Option<&mut crate::copy::Scrolled> {
        self.transcript_mut().and_then(|t| t.scrolled.as_mut())
    }

    /// Whether the transcript on screen is on its live tail. A context with
    /// no view draws nothing, which follows the tail trivially.
    pub fn following(&self) -> bool {
        self.transcript().is_none_or(TranscriptView::follow)
    }

    /// Take the transcript on screen off its live tail. `false` when there is
    /// no transcript to scroll, so the caller says so rather than dropping
    /// the reader's place on the floor.
    pub fn set_scrolled(&mut self, scrolled: crate::copy::Scrolled) -> bool {
        match self.transcript_mut() {
            Some(view) => {
                view.scrolled = Some(scrolled);
                true
            }
            None => false,
        }
    }

    /// Return the transcript on screen to its live tail — `q`, `Esc`, `G`, a
    /// yank, or any key the scrolled view does not claim.
    pub fn snap_transcript(&mut self) {
        if let Some(view) = self.transcript_mut() {
            view.snap();
        }
    }

    /// The hot set: the contexts that stay resident — watched, hydrated, and
    /// holding their wrapped lines — so that reaching one is a redraw rather
    /// than a round trip. It is the context on screen, the one `Ctrl+A
    /// Ctrl+A` goes back to, and every seat on the ACTIVE ring
    /// (`docs/tui.md`, "The buffer").
    ///
    /// Everything else is hydrated on switch and released once it leaves
    /// both the ring and the screen. The current and previous contexts are
    /// members by construction, so a release can never take the transcript
    /// out from under the reader or break `Ctrl+A Ctrl+A`.
    pub fn hot_set(&self) -> HashSet<ContextId> {
        let mut hot: HashSet<ContextId> = self
            .seats
            .iter()
            .filter(|seat| seat.band == Band::Active)
            .map(|seat| seat.context_id)
            .collect();
        hot.extend(self.current);
        hot.extend(self.previous);
        hot.extend(self.stage_score_context());
        hot
    }

    /// The score context of the track the open stage has selected: resident
    /// while the stage shows it, so its ABC renders without switching seats.
    fn stage_score_context(&self) -> Option<ContextId> {
        self.overlay.stage()?.selected_track(&self.track_infos).map(|t| t.score_context_id)
    }

    /// Hot contexts this client is not watching yet, current first and then
    /// in rank order — what the caller hydrates through the same
    /// `watch_context` path a switch takes.
    pub fn unwatched_hot(&self) -> Vec<ContextId> {
        let hot = self.hot_set();
        let mut out: Vec<ContextId> = Vec::new();
        let ordered = self
            .current
            .into_iter()
            .chain(self.previous)
            .chain(self.seats.iter().map(|seat| seat.context_id))
            .chain(self.stage_score_context());
        for id in ordered {
            if hot.contains(&id) && !self.views.contains_key(&id) && !out.contains(&id) {
                out.push(id);
            }
        }
        out
    }

    /// The watched contexts that have left the hot set — what a reconcile
    /// releases. Asking and releasing are separate so the caller can stop a
    /// context's feed before dropping the view it delivers into
    /// (`run::release_cold`).
    pub fn cold_contexts(&self) -> Vec<ContextId> {
        let hot = self.hot_set();
        self.views.keys().copied().filter(|id| !hot.contains(id)).collect()
    }

    /// Drop one context's view — the mirror, the collapse map and the
    /// transcript's own place — and its wrapped lines. The feed that
    /// delivers into it belongs to the caller that started it
    /// (`run::Feeds`), and is stopped first.
    pub fn release(&mut self, id: ContextId) {
        self.views.remove(&id);
        self.submitted.remove(&id);
        self.parked_screens.remove(&id);
        self.wrap.forget_context(id);
    }

    /// Who a block's divider names: the local user for their own text, the
    /// context's model for a reply, otherwise the role.
    pub fn speaker_for(&self, block: &BlockSnapshot, info: Option<&ContextInfo>) -> String {
        match block.role {
            Role::User => self.identity.clone(),
            Role::Model => info
                .map(|c| model_leaf(&c.model).to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "model".to_string()),
            Role::System => match block.kind {
                BlockKind::Text => "prompt".to_string(),
                BlockKind::Trace => "local".to_string(),
                BlockKind::Error => "diag".to_string(),
                _ => "system".to_string(),
            },
            Role::Tool => block.tool_name.clone().unwrap_or_else(|| "tool".to_string()),
            Role::Asset => "asset".to_string(),
        }
    }

    /// The block's parent and grandparent from its context's mirror — the
    /// two hops an error's provenance line walks (`present::BlockView::
    /// lineage`). Stops at the first hop the mirror does not hold.
    pub fn lineage_for(&self, block: &BlockSnapshot) -> Vec<BlockSnapshot> {
        let Some(view) = self.views.get(&block.id.context_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut next = block.parent_id;
        while let Some(id) = next
            && out.len() < 2
            && let Some(parent) = view.mirror.block(&id)
        {
            next = parent.parent_id;
            out.push(parent.clone());
        }
        out
    }

    /// Post a status-line notice. It stands until something replaces it or
    /// [`Self::clear_notice`] runs.
    pub fn note(&mut self, message: impl Into<String>) {
        self.notice = Some(message.into());
    }

    /// Queue the register writes the compose editor made since the last
    /// call for the kernel. The local registers keep the text whatever the
    /// kernel says, and a refused queue is noted rather than dropped.
    pub fn send_register_writes(&mut self) {
        let writes = self.compose.take_register_writes();
        if writes.is_empty() {
            return;
        }
        let count = writes.len();
        if let Err(e) = self.register_puts.send(writes) {
            self.note(format!("{count} register write(s) not shared with other clients: {e}"));
        }
    }

    /// Apply a register write another client of this player pushed. It does
    /// not reach the clipboard and is not sent back.
    pub fn apply_register_push(&mut self, write: &kaijutsu_types::editor::RegisterWrite) {
        if let Err(e) = self.compose.apply_register_write(write) {
            self.note(format!("a register write from another client was refused: {e}"));
        }
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// Mark `context_id` as having a turn running. Returns whether the set
    /// changed, so a caller only redraws when it must.
    pub fn mark_turn_running(&mut self, context_id: ContextId) -> bool {
        self.turns_running.insert(context_id)
    }

    /// Mark `context_id`'s turn as ended. Returns whether the set changed.
    pub fn mark_turn_ended(&mut self, context_id: ContextId) -> bool {
        self.turns_running.remove(&context_id)
    }

    /// Forget every turn this client believed was running. The event stream
    /// is the only thing that clears the set, so once events are known to
    /// be lost (a broadcast lag, a dropped connection) a flag left set would
    /// never clear and `:q` would refuse forever. Returns whether anything
    /// was forgotten.
    pub fn forget_turn_liveness(&mut self) -> bool {
        let had = !self.turns_running.is_empty();
        self.turns_running.clear();
        had
    }

    /// Whether this client believes `context_id` has a turn running right
    /// now — the ladder's own gate for whether a fresh `Ctrl+C` press starts
    /// interrupting or just says there is nothing to interrupt.
    pub fn turn_running(&self, context_id: ContextId) -> bool {
        self.turns_running.contains(&context_id)
    }

    /// Whether any context this client knows about has a turn running —
    /// `:q`'s warning ("still running") is scoped to the whole client, not
    /// just the context on screen, because quitting abandons every one of
    /// them.
    pub fn any_turn_running(&self) -> bool {
        !self.turns_running.is_empty()
    }

    /// The current context's draft block for this client's principal, and the
    /// mirror version it was read at.
    ///
    /// The draft is an ordinary `Status::Draft` block riding the same change
    /// feed as everything else, so a sibling's typing arrives here with no
    /// separate fetch. There is at most one per (context, principal), so the
    /// first match is the only one.
    pub fn current_draft(&self) -> Option<(String, u64)> {
        let view = self.views.get(&self.current?)?;
        let text = self.current_draft_block()?.content.clone();
        Some((text, view.mirror.version()))
    }

    fn current_draft_block(&self) -> Option<&BlockSnapshot> {
        let principal = self.principal?;
        let current = self.current?;
        let view = self.views.get(&current)?;
        draft_of(view.mirror.blocks(), principal, self.submitted.get(&current).copied())
    }

    /// Record the block a submit answered with — the promoted draft for a
    /// prompt, the command block for a shell run — so the draft it took is
    /// never read back, whether or not the mirror had shown it yet.
    pub fn mark_submitted(&mut self, block_id: BlockId) {
        self.submitted.insert(block_id.context_id, block_id);
    }

    /// Cache health for the context on screen.
    pub fn cache_health(&self, now_millis: u64) -> CacheHealth {
        self.current_info()
            .map(|info| cache_health(info, now_millis))
            .unwrap_or_default()
    }

    /// Everything the status line draws.
    pub fn status_model(&self, now_millis: u64) -> StatusModel {
        let seats = self
            .seats
            .iter()
            .enumerate()
            .take(10)
            .map(|(digit, seat)| SeatCell {
                digit,
                label: self
                    .info(seat.context_id)
                    .map(|c| c.label.clone())
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| seat.context_id.short()),
                current: self.current == Some(seat.context_id),
                activity: self
                    .views
                    .get(&seat.context_id)
                    .is_some_and(|v| v.activity),
                ask: self.has_pending_ask(seat.context_id),
            })
            .collect();
        let info = self.current_info();
        StatusModel {
            seats,
            mode: self.compose.mode_banner(),
            tokens: info.and_then(|c| {
                c.context_used_tokens.map(|used| crate::status::TokenFigure { used, window: c.context_window })
            }),
            cost: info.and_then(|c| c.cost),
            cache: self.cache_health(now_millis),
            pending_asks: self.open_asks.len(),
            connection: self.connection.clone(),
            notice: self.notice.clone(),
            track: self.track_figure(),
        }
    }

    /// A key or a paste arrived, so this terminal has focus whatever its
    /// last report said.
    ///
    /// Focus reporting is one-sided on some terminals — a `FocusLost` with
    /// no `FocusGained` after it, or a report at startup and never again —
    /// and a client that believed a stuck `false` would never animate
    /// again. Input is the ground truth nobody can fake: it only reaches a
    /// focused window (`docs/tui.md`, "What owning the screen lets us
    /// use").
    pub fn saw_input(&mut self) {
        self.focused = true;
    }

    /// Sync a still-live block's collapse state from the feed: a sibling that
    /// sets a block's `collapsed` field moves this viewer's fold too
    /// (`docs/tui.md`, "Folds"). This is what makes
    /// `ContextChange::CollapsedChanged` reach [`ContextView::collapsed`];
    /// the transcript redraws from the map on the next frame.
    pub fn apply_collapse_change(&mut self, context_id: ContextId, change: &ContextChange) {
        if let ContextChange::CollapsedChanged { block_id, collapsed } = change
            && let Some(view) = self.views.get_mut(&context_id)
        {
            let was = view.collapsed.insert(*block_id, *collapsed);
            // A fold moved by a sibling changes row counts like any other:
            // the reader's line stays where it is.
            if was != Some(*collapsed)
                && let Some(scrolled) = view.transcript.scrolled.as_mut()
            {
                scrolled.refolded();
            }
        }
    }

    /// Bring the ask card's arming up to `now`, before a frame is drawn.
    /// A card not seen before starts disarmed at `now`; a disarmed card
    /// whose hold has passed arms. True when the key line this frame draws
    /// changed. See [`kaijutsu_client::ask_arming`] for the rule.
    pub fn tick_ask_arming(&mut self, now: std::time::Instant) -> bool {
        let Some(card) = self.ask_card.as_ref() else {
            return self.ask_arming.take().is_some();
        };
        match self.ask_arming.as_mut() {
            Some(arming) if arming.request_id == card.request_id => arming.tick(now),
            _ => {
                self.ask_arming = Some(crate::asks::CardArming::shown(card.request_id.clone(), now));
                true
            }
        }
    }

    /// Whether the ask card on screen owns its keys: it is up and a frame
    /// has drawn it armed. False while no card is up.
    pub fn ask_card_armed(&self) -> bool {
        match (self.ask_card.as_ref(), self.ask_arming.as_ref()) {
            (Some(card), Some(arming)) => arming.request_id == card.request_id && arming.armed(),
            _ => false,
        }
    }

    /// One key pressed at `now` while a card may be up. True when the card
    /// owns it; false when it goes where it would with no card up. A key
    /// that goes past a disarmed card pushes its arming out.
    pub fn ask_card_takes_key(&mut self, now: std::time::Instant) -> bool {
        if self.ask_card.is_none() {
            return false;
        }
        if self.ask_card_armed() {
            return true;
        }
        let stale = self
            .ask_arming
            .as_ref()
            .is_none_or(|arming| Some(&arming.request_id) != self.ask_card.as_ref().map(|card| &card.request_id));
        if stale {
            self.tick_ask_arming(now);
        }
        if let Some(arming) = self.ask_arming.as_mut() {
            arming.keystroke(now);
        }
        false
    }

    /// Whether any open ask belongs to `context_id` — [`SeatCell::ask`]'s
    /// derivation.
    pub fn has_pending_ask(&self, context_id: ContextId) -> bool {
        self.open_asks.values().any(|ask| ask.context_id == Some(context_id))
    }

    /// `bar.beat` + pulse for the playing track: the current context's own
    /// attached track when it is playing, else the first playing track —
    /// "the playing track" the status line names (`docs/tui.md`, "Status
    /// line"). Reads [`Self::track_pulse`] rather than the phasor directly —
    /// [`crate::run`]'s event loop is the one place that reads
    /// `Instant::now()` against `beats`, on every redraw tick, the same way
    /// it already stamps [`Self::connection`]; this stays a pure projection
    /// of state already on `self`, like every other `status_model` field.
    pub fn track_figure(&self) -> Option<crate::status::TrackFigure> {
        let playing = self.playing_track()?;
        Some(crate::status::TrackFigure { bar: playing.bar, beat: playing.beat, pulse: self.track_pulse })
    }

    /// "The playing track" — the current context's own attached track when
    /// it is playing, else the first playing track in the roster. Shared by
    /// [`Self::track_figure`] (the status line) and `run.rs`'s beat-timer
    /// re-arm, so both name the same track.
    pub fn playing_track(&self) -> Option<&crate::picker::TrackRow> {
        self.current_info()
            .and_then(|c| c.track_id.as_deref())
            .and_then(|tid| self.tracks.iter().find(|t| t.id == tid && t.playing))
            .or_else(|| self.tracks.iter().find(|t| t.playing))
    }
}

/// A tool call's header parts — its tool name and its one-line argument —
/// or `(None, None)` for any other block (`present::BlockView::tool`).
pub fn tool_header(block: &BlockSnapshot) -> (Option<&str>, Option<String>) {
    if block.kind != BlockKind::ToolCall {
        return (None, None);
    }
    let tool = block.tool_name.as_deref().filter(|t| !t.is_empty()).or(Some("call"));
    let input = block.tool_input.as_deref().unwrap_or(block.content.as_str());
    (tool, crate::inflight::one_line_arg(input))
}

/// `"deepseek/deepseek-v4"` → `"deepseek-v4"`.
fn model_leaf(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, PrincipalId, Status};
    use crate::present::BlockView;

    fn ctx(label: &str) -> ContextInfo {
        ContextInfo {
            id: ContextId::new(),
            label: label.to_string(),
            forked_from: None,
            provider: String::new(),
            model: "deepseek/deepseek-v4".to_string(),
            created_at: 1_000,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: Status::Pending,
            last_activity_at: None,
            track_id: None,
            promoted_at: None,
            demoted_at: None,
            paused_at: None,
            context_window: None,
            context_used_tokens: None,
            context_used_pct: None,
            background_running_count: 0,
            background_oldest_running_started_at: None,
            background_last_finished_at: None,
            background_last_finished_status: None,
            background_last_exit_code: None,
            origin_host: None,
            cwd: None,
            last_call_at: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_ttl_secs: None,
            input_tokens: None,
            cost: None,
            performer: None,
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: Default::default(),
        }
    }

    fn block(context: ContextId, seq: u64, kind: BlockKind, role: Role) -> BlockSnapshot {
        let id = BlockId::new(context, PrincipalId::new(), seq);
        BlockSnapshotBuilder::new(id, kind)
            .role(role)
            .content("body")
            .build()
    }

    fn app_with_two() -> (App, ContextId, ContextId) {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut b = ctx("kaish");
        b.promoted_at = Some(2_000);
        let (aid, bid) = (a.id, b.id);
        let mut app = App::new("amy");
        app.set_contexts(vec![a, b]);
        (app, aid, bid)
    }

    /// Watch a context with an empty mirror, the way `run::watch_context`
    /// leaves one behind.
    fn watch(app: &mut App, id: ContextId) {
        app.views.insert(id, ContextView::new(ContextMirror::new(id)));
    }

    /// One wrapped block in the cache, belonging to `context`.
    fn wrap_one(app: &mut App, context: ContextId) {
        let blk = block(context, 1, BlockKind::Text, Role::Model);
        let view = BlockView {
            speaker: "claude",
            performer: "coder",
            stamp: "14:02:11",
            show_divider: false,
            tool: None,
            arg: None,
            lineage: Vec::new(),
            collapsed: false,
            local_ctx: Some(context),
        };
        let palette = app.palette;
        let _ = app.wrap.lines(&blk, &view, 40, &palette);
    }

    // ────────────────────────────────────────────────────────────────────
    // The hot set (docs/tui.md, "The buffer")
    // ────────────────────────────────────────────────────────────────────

    /// The hot set is the ACTIVE ring plus the two contexts a key can reach
    /// without the rank: the one on screen and the one `Ctrl+A Ctrl+A` goes
    /// back to. A RECENT seat nobody is looking at is not in it.
    #[test]
    fn the_hot_set_is_the_active_ring_plus_the_screen_and_the_toggle() {
        let mut active_a = ctx("kaijutsu");
        active_a.promoted_at = Some(1_000);
        let mut active_b = ctx("kaish");
        active_b.promoted_at = Some(2_000);
        let seen = ctx("onscreen");
        let toggle = ctx("previous");
        let cold = ctx("recent");
        let (a, b, seen_id, toggle_id, cold_id) =
            (active_a.id, active_b.id, seen.id, toggle.id, cold.id);

        let mut app = App::new("amy");
        app.set_contexts(vec![active_a, active_b, seen, toggle, cold]);
        app.switch_to(toggle_id);
        app.switch_to(seen_id);

        assert_eq!(
            app.hot_set(),
            HashSet::from([a, b, seen_id, toggle_id]),
            "the ring, the screen and the toggle — and nothing else"
        );
        assert!(!app.hot_set().contains(&cold_id), "a RECENT seat is not resident");
    }

    /// The open stage shows the selected track's score, so that context is
    /// resident while the stage is up and is hydrated like any hot one.
    #[test]
    fn the_open_stage_keeps_its_score_context_hot() {
        let score = ContextId::new();
        let mut app = App::new("amy");
        app.track_infos = vec![kaijutsu_client::TrackInfo {
            id: "jam".to_string(),
            score_context_id: score,
            playing: false,
            playhead_tick: 0,
            period_us: 500_000,
            beats_per_phrase: 16,
            beat_count: 0,
            last_epoch_ns: 0,
            clock_kind: "system".to_string(),
            attached: vec![score],
        }];
        assert!(!app.hot_set().contains(&score), "no stage, no score context");
        app.overlay = crate::app::Overlay::Stage(crate::stage::StageModel::new());
        assert!(app.hot_set().contains(&score));
        assert_eq!(app.unwatched_hot(), vec![score]);
    }

    /// A context that leaves the ring without being on screen is released:
    /// its view goes and its wrapped lines go with it.
    #[test]
    fn a_context_leaving_the_ring_is_released_with_its_wraps() {
        let mut active = ctx("kaijutsu");
        active.promoted_at = Some(1_000);
        let mut leaving = ctx("demoted");
        leaving.promoted_at = Some(2_000);
        let (active_id, leaving_id) = (active.id, leaving.id);
        let mut app = App::new("amy");
        app.set_contexts(vec![active.clone(), leaving.clone()]);
        watch(&mut app, active_id);
        watch(&mut app, leaving_id);
        wrap_one(&mut app, active_id);
        wrap_one(&mut app, leaving_id);
        app.switch_to(active_id);
        assert!(app.cold_contexts().is_empty(), "both are on the ring");

        // The demote lands on the next round's rank.
        leaving.promoted_at = None;
        leaving.demoted_at = Some(3_000);
        app.set_contexts(vec![active, leaving]);
        let cold = app.cold_contexts();
        assert_eq!(cold, vec![leaving_id]);
        for id in cold {
            app.release(id);
        }
        assert!(!app.views.contains_key(&leaving_id), "its view went");
        assert_eq!(app.wrap.len(), 1, "its wrapped lines went with it");
        assert!(app.views.contains_key(&active_id), "the ring's own seat stayed");
    }

    /// Releasing never touches the context on screen or the one behind it,
    /// however the rank moves — neither is ever on a seat here.
    #[test]
    fn releasing_never_drops_the_screen_or_the_toggle() {
        let seen = ctx("onscreen");
        let toggle = ctx("previous");
        let (seen_id, toggle_id) = (seen.id, toggle.id);
        let mut app = App::new("amy");
        // An empty rank: nothing is on a seat at all.
        app.set_contexts(vec![]);
        watch(&mut app, seen_id);
        watch(&mut app, toggle_id);
        app.switch_to(toggle_id);
        app.switch_to(seen_id);

        assert!(app.cold_contexts().is_empty(), "neither is cold");
        assert!(app.views.contains_key(&seen_id));
        assert!(app.views.contains_key(&toggle_id));
    }

    /// A context promoted into the ring is named for the next watch, once
    /// and not again after it is watched.
    #[test]
    fn a_context_entering_the_ring_is_named_for_a_watch() {
        let mut entering = ctx("promoted");
        entering.promoted_at = Some(1_000);
        let seen = ctx("onscreen");
        let (entering_id, seen_id) = (entering.id, seen.id);
        let mut app = App::new("amy");
        app.set_contexts(vec![entering, seen]);
        watch(&mut app, seen_id);
        app.switch_to(seen_id);

        assert_eq!(app.unwatched_hot(), vec![entering_id], "the ring's new seat");
        watch(&mut app, entering_id);
        assert!(app.unwatched_hot().is_empty(), "watched once, not again");
    }

    #[test]
    fn the_rank_seats_contexts_in_promote_order() {
        let (app, aid, bid) = app_with_two();
        assert_eq!(app.seat_context(0), Some(aid));
        assert_eq!(app.seat_context(1), Some(bid));
        assert_eq!(app.seat_context(9), None);
    }

    #[test]
    fn switching_remembers_where_we_came_from() {
        let (mut app, aid, bid) = app_with_two();
        app.switch_to(aid);
        app.switch_to(bid);
        assert_eq!(app.current, Some(bid));
        // `Ctrl+A Ctrl+A` reads `previous` and switches to it (`run.rs`'s
        // `Intent::LastContext`), so the toggle is `previous` alternating.
        assert_eq!(app.previous, Some(aid));
        app.switch_to(aid);
        assert_eq!(app.current, Some(aid));
        assert_eq!(app.previous, Some(bid));
    }

    #[test]
    fn switching_to_the_context_already_on_screen_is_a_no_op() {
        let (mut app, aid, _) = app_with_two();
        app.switch_to(aid);
        app.switch_to(aid);
        assert_eq!(app.previous, None, "the toggle target was not overwritten");
    }

    #[test]
    fn there_is_nowhere_to_go_back_to_at_startup() {
        let (mut app, aid, _) = app_with_two();
        app.switch_to(aid);
        assert_eq!(app.previous, None);
    }

    #[test]
    fn a_context_with_no_label_takes_its_short_id_in_the_rank() {
        let mut a = ctx("");
        a.promoted_at = Some(1_000);
        let id = a.id;
        let mut app = App::new("amy");
        app.set_contexts(vec![a]);
        assert_eq!(app.status_model(0).seats[0].label, id.short());
    }

    #[test]
    fn a_context_that_has_never_called_a_model_shows_the_cast_alone() {
        let mut a = ctx("fresh");
        a.model = String::new();
        a.promoted_at = Some(1_000);
        let id = a.id;
        let mut app = App::new("amy");
        app.set_contexts(vec![a]);
        app.switch_to(id);
        assert_eq!(app.status_model(0).mode, "-- NORMAL --");
    }

    #[test]
    fn the_status_model_marks_the_current_seat() {
        let (mut app, _, bid) = app_with_two();
        app.switch_to(bid);
        let model = app.status_model(0);
        assert_eq!(model.seats[0].label, "kaijutsu");
        assert!(!model.seats[0].current);
        assert!(model.seats[1].current);
        assert_eq!(model.mode, "-- NORMAL --", "the vi mode is the status line's figure, not the model");
    }

    /// `Ctrl+C`'s own escalation is `interrupt::Ladder`'s job now
    /// (`docs/tui.md`, "Ctrl+C reclaimed"); `App` just tracks which contexts
    /// have a turn known running.
    #[test]
    fn turn_running_tracks_mark_and_clear() {
        let (mut app, aid, _) = app_with_two();
        assert!(!app.turn_running(aid));
        assert!(app.mark_turn_running(aid), "the set changed");
        assert!(!app.mark_turn_running(aid), "marking twice changes nothing");
        assert!(app.turn_running(aid));
        assert!(app.any_turn_running());
        assert!(app.mark_turn_ended(aid), "the set changed");
        assert!(!app.turn_running(aid));
        assert!(!app.any_turn_running());
    }

    /// `Ctrl+A n`/`p` walk the rank and wrap at both ends.
    #[test]
    fn seat_neighbor_steps_the_rank_and_wraps() {
        let (mut app, aid, bid) = app_with_two();
        let first = app.seat_context(0).expect("seat 0");
        let second = app.seat_context(1).expect("seat 1");
        assert!(first != second && [aid, bid].contains(&first));
        app.current = Some(first);
        assert_eq!(app.seat_neighbor(1), Some(second));
        assert_eq!(app.seat_neighbor(-1), Some(second), "wraps backward");
        app.current = Some(second);
        assert_eq!(app.seat_neighbor(1), Some(first), "wraps forward");
        app.current = None;
        assert_eq!(app.seat_neighbor(1), Some(first), "nothing on screen: n starts at the top");
        assert_eq!(app.seat_neighbor(-1), Some(second), "nothing on screen: p starts at the bottom");
    }

    #[test]
    fn any_turn_running_is_true_when_any_context_has_one() {
        let (mut app, aid, bid) = app_with_two();
        assert!(!app.any_turn_running());
        app.mark_turn_running(bid);
        assert!(app.any_turn_running(), "scoped to the whole client, not the context on screen");
        assert!(!app.turn_running(aid));
    }

    /// A lost event stream (a broadcast lag, a dropped connection) leaves
    /// this client with no idea which turns are still running, and a flag
    /// nothing will ever clear would make `:q` refuse forever — so the set
    /// is forgotten, not carried.
    #[test]
    fn forgetting_turn_liveness_clears_every_context() {
        let (mut app, aid, bid) = app_with_two();
        assert!(!app.forget_turn_liveness(), "nothing to forget yet");
        app.mark_turn_running(aid);
        app.mark_turn_running(bid);
        assert!(app.forget_turn_liveness());
        assert!(!app.any_turn_running());
        assert!(!app.turn_running(aid));
    }

    #[test]
    fn tool_blocks_arrive_whole_and_a_collapse_is_carried_forward() {
        let (_, aid, _) = app_with_two();
        let mut mirror = ContextMirror::new(aid);
        let call = block(aid, 1, BlockKind::ToolCall, Role::Model);
        let result = block(aid, 2, BlockKind::ToolResult, Role::Model);
        let error = block(aid, 3, BlockKind::Error, Role::Model);
        mirror
            .apply_snapshot(vec![call.clone(), result.clone(), error.clone()], 1)
            .expect("snapshot applies");
        let mut view = ContextView::new(mirror);
        assert!(!view.is_collapsed(&call), "tool output prints whole");
        assert!(!view.is_collapsed(&result), "tool output prints whole");
        assert!(view.is_collapsed(&error), "an error keeps its stub");

        view.collapsed.insert(call.id, true);
        view.auto_fold();
        assert!(view.is_collapsed(&call), "a collapse is carried forward");
    }

    #[test]
    fn the_divider_names_the_local_user_for_their_own_text() {
        let (app, aid, _) = app_with_two();
        let b = block(aid, 1, BlockKind::Text, Role::User);
        assert_eq!(app.speaker_for(&b, app.info(aid)), "amy");
    }

    #[test]
    fn the_divider_names_the_model_for_a_reply() {
        let (app, aid, _) = app_with_two();
        let b = block(aid, 1, BlockKind::Text, Role::Model);
        assert_eq!(app.speaker_for(&b, app.info(aid)), "deepseek-v4");
    }

    #[test]
    fn the_divider_names_the_tool_for_a_tool_result() {
        let (app, aid, _) = app_with_two();
        let mut b = block(aid, 1, BlockKind::ToolResult, Role::Tool);
        b.tool_name = Some("shell".to_string());
        assert_eq!(app.speaker_for(&b, app.info(aid)), "shell");
    }

    /// Reasoning does not arrive folded: `collapses_by_default` excludes it,
    /// and with nothing after it there is nothing to fold it for
    /// (`docs/tui.md`, "Folds").
    #[test]
    fn reasoning_with_nothing_after_it_arrives_open() {
        let (_, aid, _) = app_with_two();
        let mut mirror = ContextMirror::new(aid);
        let thinking = block(aid, 1, BlockKind::Thinking, Role::Model);
        mirror
            .apply_snapshot(vec![thinking.clone()], 1)
            .expect("snapshot applies");
        let view = ContextView::new(mirror);
        assert!(!view.is_collapsed(&thinking));
    }

    // ────────────────────────────────────────────────────────────────────
    // Folds (docs/tui.md, "Folds")
    // ────────────────────────────────────────────────────────────────────

    fn settled(context: ContextId, seq: u64, kind: BlockKind, role: Role, content: &str) -> BlockSnapshot {
        BlockSnapshotBuilder::new(BlockId::new(context, PrincipalId::new(), seq), kind)
            .role(role)
            .status(Status::Done)
            .content(content)
            .build()
    }

    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n")
    }

    /// Land `blocks` as the view's whole mirror, the way a delivery or a
    /// rehydrate changes it, then run the fold rule.
    fn land(view: &mut ContextView, blocks: Vec<BlockSnapshot>) {
        let mut mirror = ContextMirror::new(view.mirror.context_id());
        mirror.apply_snapshot(blocks, 1).expect("snapshot applies");
        view.mirror = mirror;
        view.auto_fold();
    }

    /// Settled reasoning stays open while it is the newest block — an
    /// interrupted turn leaves it there — and folds the moment the next
    /// block arrives.
    #[test]
    fn reasoning_folds_when_the_next_block_arrives() {
        let aid = ContextId::new();
        let thinking = settled(aid, 1, BlockKind::Thinking, Role::Model, "hmm\nthen what");
        let mut view = ContextView::new(ContextMirror::new(aid));
        land(&mut view, vec![thinking.clone()]);
        assert!(!view.is_collapsed(&thinking), "nothing follows it yet");

        let next = settled(aid, 2, BlockKind::Text, Role::User, "go on");
        land(&mut view, vec![thinking.clone(), next]);
        assert!(view.is_collapsed(&thinking), "the next block folds it");
    }

    /// A context hydrated from history arrives with its reasoning and its
    /// long tool results folded, and everything else whole.
    #[test]
    fn a_hydrated_context_arrives_with_its_history_folded() {
        let aid = ContextId::new();
        let thinking = settled(aid, 1, BlockKind::Thinking, Role::Model, "hmm");
        let long = settled(aid, 2, BlockKind::ToolResult, Role::Tool, &lines(40));
        let short = settled(aid, 3, BlockKind::ToolResult, Role::Tool, &lines(3));
        let answer = settled(aid, 4, BlockKind::Text, Role::Model, &lines(40));
        let mut mirror = ContextMirror::new(aid);
        mirror
            .apply_snapshot(vec![thinking.clone(), long.clone(), short.clone(), answer.clone()], 1)
            .expect("snapshot applies");
        let view = ContextView::new(mirror);
        assert!(view.is_collapsed(&thinking));
        assert!(view.is_collapsed(&long));
        assert!(!view.is_collapsed(&short), "a short result is cheaper to read than to open");
        assert!(!view.is_collapsed(&answer));
    }

    /// The fold is decided once: a fold the viewer opened stays open
    /// through every later delivery.
    #[test]
    fn a_reopened_fold_stays_open_through_later_deliveries() {
        let aid = ContextId::new();
        let thinking = settled(aid, 1, BlockKind::Thinking, Role::Model, "hmm");
        let answer = settled(aid, 2, BlockKind::Text, Role::Model, "ok");
        let mut view = ContextView::new(ContextMirror::new(aid));
        land(&mut view, vec![thinking.clone(), answer.clone()]);
        assert!(view.is_collapsed(&thinking));

        assert!(view.toggle_fold(thinking.id), "the block is in the mirror");
        assert!(!view.is_collapsed(&thinking), "the toggle opened it");
        let more = settled(aid, 3, BlockKind::Text, Role::User, "and then?");
        land(&mut view, vec![thinking.clone(), answer, more]);
        assert!(!view.is_collapsed(&thinking), "a later delivery left it open");
    }

    /// A block the viewer folds and reopens before anything follows it is
    /// the viewer's: the delivery that follows does not fold it again.
    #[test]
    fn a_fold_the_viewer_moved_is_not_folded_again_by_the_rule() {
        let aid = ContextId::new();
        let thinking = settled(aid, 1, BlockKind::Thinking, Role::Model, "hmm");
        let mut view = ContextView::new(ContextMirror::new(aid));
        land(&mut view, vec![thinking.clone()]);
        assert!(!view.is_collapsed(&thinking), "settled reasoning at the tail stays open");

        assert!(view.toggle_fold(thinking.id));
        assert!(view.toggle_fold(thinking.id));
        assert!(!view.is_collapsed(&thinking), "folded and reopened by hand");
        let answer = settled(aid, 2, BlockKind::Text, Role::Model, "ok");
        land(&mut view, vec![thinking.clone(), answer]);
        assert!(!view.is_collapsed(&thinking), "the delivery after it did not fold it");
    }

    /// A fold never moves the text under a reader who has scrolled into the
    /// block: the block they are reading is left open.
    #[test]
    fn the_block_under_the_scrolled_reader_is_left_open() {
        let aid = ContextId::new();
        let thinking = settled(aid, 1, BlockKind::Thinking, Role::Model, "a\nb\nc");
        let mut view = ContextView::new(ContextMirror::new(aid));
        land(&mut view, vec![thinking.clone()]);
        // The reader is on the reasoning's last line.
        let mut scrolled = crate::copy::Scrolled::entering(10);
        scrolled.settle(
            &crate::copy::RowIndex::new(vec![crate::copy::RowBlock { block: thinking.id, leading: 1, rows: 4 }]),
            10,
        );
        view.transcript.scrolled = Some(scrolled);

        let answer = settled(aid, 2, BlockKind::Text, Role::Model, "ok");
        land(&mut view, vec![thinking.clone(), answer]);
        assert!(!view.is_collapsed(&thinking), "the reader's block stayed open");
    }

    /// The toggle names a block the mirror holds, or says it could not.
    #[test]
    fn toggling_a_block_the_mirror_does_not_hold_changes_nothing() {
        let aid = ContextId::new();
        let mut view = ContextView::new(ContextMirror::new(aid));
        assert!(!view.toggle_fold(BlockId::new(aid, PrincipalId::new(), 9)));
        assert!(view.collapsed.is_empty());
    }

    /// `ContextChange::CollapsedChanged` is what makes a sibling's collapse
    /// visible on a still-live block (`docs/tui.md`, "Folds").
    #[test]
    fn a_collapsed_change_updates_a_still_live_blocks_collapse_state() {
        let (mut app, aid, _) = app_with_two();
        let mut mirror = ContextMirror::new(aid);
        let call = block(aid, 1, BlockKind::ToolCall, Role::Model);
        mirror
            .apply_snapshot(vec![call.clone()], 1)
            .expect("snapshot applies");
        let view = ContextView::new(mirror);
        assert!(!view.is_collapsed(&call), "ToolCall arrives whole");
        app.views.insert(aid, view);

        app.apply_collapse_change(
            aid,
            &ContextChange::CollapsedChanged {
                block_id: call.id,
                collapsed: true,
            },
        );
        assert!(app.views[&aid].is_collapsed(&call), "the sibling's collapse landed");
    }

    /// A sibling's fold lands while this viewer is scrolled: the next settle
    /// places the view from the reader's line, as it does for a local fold.
    #[test]
    fn a_siblings_fold_keeps_a_scrolled_readers_place() {
        let (mut app, aid, _) = app_with_two();
        let mut mirror = ContextMirror::new(aid);
        let call = block(aid, 1, BlockKind::ToolCall, Role::Model);
        mirror
            .apply_snapshot(vec![call.clone()], 1)
            .expect("snapshot applies");
        let mut view = ContextView::new(mirror);
        view.transcript.scrolled = Some(crate::copy::Scrolled::entering(10));
        app.views.insert(aid, view);

        let change = ContextChange::CollapsedChanged { block_id: call.id, collapsed: true };
        app.apply_collapse_change(aid, &change);
        let scrolled = app.views.get_mut(&aid).and_then(|v| v.transcript.scrolled.as_mut()).expect("still scrolled");
        assert!(scrolled.take_refold(), "the fold asked the next settle to hold the reader");

        // The same value again changes no rows and asks for nothing.
        app.apply_collapse_change(aid, &change);
        let scrolled = app.views.get_mut(&aid).and_then(|v| v.transcript.scrolled.as_mut()).expect("still scrolled");
        assert!(!scrolled.take_refold());
    }

    /// A `CollapsedChanged` for a context with no watched view is not a bug
    /// — the ledger view, say, can see events for a context nobody has
    /// opened yet.
    #[test]
    fn a_collapsed_change_for_an_unwatched_context_is_a_no_op() {
        let (mut app, aid, _) = app_with_two();
        let block_id = BlockId::new(aid, PrincipalId::new(), 1);
        app.apply_collapse_change(
            aid,
            &ContextChange::CollapsedChanged {
                block_id,
                collapsed: true,
            },
        );
        assert!(!app.views.contains_key(&aid));
    }

    /// A submitted draft is promoted in place, and an echo of it that still
    /// reads `Draft` must not come back as the draft to type into.
    #[test]
    fn a_submitted_draft_is_no_longer_the_current_draft() {
        let (mut app, a, _b) = app_with_two();
        let principal = PrincipalId::new();
        app.principal = Some(principal);
        let id = BlockId::new(a, principal, 7);
        let draft = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::User)
            .status(Status::Draft)
            .content("why is the sky blue")
            .build();
        let mut mirror = ContextMirror::new(a);
        mirror.apply_snapshot(vec![draft], 3).expect("snapshot applies");
        app.views.insert(a, ContextView::new(mirror));
        app.switch_to(a);
        assert_eq!(app.current_draft().map(|(t, _)| t).as_deref(), Some("why is the sky blue"));

        app.mark_submitted(id);
        assert_eq!(app.current_draft(), None, "the promoted block is not a draft to refill from");
    }

    fn ask_card(request_id: &str, context_id: ContextId) -> crate::asks::AskCardState {
        crate::asks::fixtures::card(request_id, context_id, "kj cc send")
    }

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    /// A card that just appeared does not take keys: a keystroke meant for
    /// the draft goes to the draft (`docs/tui.md`, "Asks").
    #[test]
    fn a_new_ask_card_is_disarmed_for_the_first_hundred_ms() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        assert!(app.tick_ask_arming(t0), "a new card is drawn disarmed");
        assert!(!app.ask_card_armed());
        assert!(!app.tick_ask_arming(t0 + ms(99)));
        assert!(!app.ask_card_armed());
        assert!(app.tick_ask_arming(t0 + ms(100)), "arming redraws the key line");
        assert!(app.ask_card_armed());
        assert!(app.ask_card_takes_key(t0 + ms(100)), "an armed card owns its keys");
    }

    #[test]
    fn a_key_inside_the_first_hundred_ms_goes_past_the_card() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        app.tick_ask_arming(t0);
        assert!(!app.ask_card_takes_key(t0 + ms(50)));
        assert!(app.ask_card.is_some(), "the ask is still on screen, still pending");
    }

    /// Typing at 80 ms moves arming to 280 ms: a key at 250 ms still goes
    /// past the card.
    #[test]
    fn typing_pushes_arming_out_and_a_key_inside_the_hold_goes_past() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        app.tick_ask_arming(t0);
        assert!(!app.ask_card_takes_key(t0 + ms(80)));
        assert!(!app.tick_ask_arming(t0 + ms(250)));
        assert!(!app.ask_card_takes_key(t0 + ms(250)));
    }

    /// Typing at 80 ms moves arming to 280 ms: a key at 290 ms answers.
    #[test]
    fn typing_pushes_arming_out_and_a_key_after_the_hold_answers() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        app.tick_ask_arming(t0);
        assert!(!app.ask_card_takes_key(t0 + ms(80)));
        assert!(!app.tick_ask_arming(t0 + ms(279)));
        assert!(app.tick_ask_arming(t0 + ms(290)));
        assert!(app.ask_card_takes_key(t0 + ms(290)));
    }

    /// The card only arms once it has been drawn armed: a key that lands
    /// after the deadline but before the frame that shows the keys still
    /// goes to the draft, because the card on screen still said "arming".
    #[test]
    fn a_card_arms_only_when_the_frame_says_so() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        app.tick_ask_arming(t0);
        assert!(!app.ask_card_takes_key(t0 + ms(150)));
        assert!(app.tick_ask_arming(t0 + ms(160)));
        assert!(app.ask_card_takes_key(t0 + ms(170)));
    }

    /// A key before the first frame stamps the card itself, so arming
    /// never starts later than the first key that saw the card.
    #[test]
    fn a_key_before_the_first_frame_starts_the_hold() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        assert!(!app.ask_card_takes_key(t0));
        assert!(!app.tick_ask_arming(t0 + ms(199)));
        assert!(app.tick_ask_arming(t0 + ms(200)));
    }

    /// A different ask in the card starts disarmed again; the same ask put
    /// back by the key path keeps its arming.
    #[test]
    fn each_new_ask_starts_disarmed() {
        let (mut app, a, _b) = app_with_two();
        let t0 = std::time::Instant::now();
        app.ask_card = Some(ask_card("01a05d22", a));
        app.tick_ask_arming(t0);
        app.tick_ask_arming(t0 + ms(100));
        let card = app.ask_card.take().expect("up");
        app.ask_card = Some(card);
        assert!(app.ask_card_armed(), "the same ask put back keeps its arming");
        app.ask_card = Some(ask_card("01a05d99", a));
        assert!(!app.ask_card_armed(), "another ask is disarmed until drawn and armed");
        assert!(app.tick_ask_arming(t0 + ms(200)));
        assert!(!app.ask_card_takes_key(t0 + ms(250)));
        app.ask_card = None;
        assert!(app.tick_ask_arming(t0 + ms(300)), "the arming goes with the card");
        assert!(!app.ask_card_armed());
    }

    /// A terminal that reports `FocusLost` and never reports again must not
    /// leave the client believing nobody is looking for the rest of the
    /// session: the next key says otherwise.
    #[test]
    fn a_key_says_the_terminal_is_focused_whatever_it_last_reported() {
        let mut app = App::new("amy");
        app.focused = false;
        app.saw_input();
        assert!(app.focused, "input only reaches a focused terminal");
    }

    /// The card is always the current context's ask, so leaving that
    /// context takes it down: the seat on screen never shows another seat's
    /// card, and the ask stays open for its card to come up again on return.
    #[test]
    fn switching_seats_sets_the_ask_card_aside() {
        let (mut app, a, b) = app_with_two();
        app.switch_to(a);
        app.ask_card = Some(ask_card("01a05d22", a));
        app.switch_to(a);
        assert!(app.ask_card.is_some(), "a no-op switch keeps the card");
        app.switch_to(b);
        assert!(app.ask_card.is_none(), "the card belongs to a, not to the seat on screen");
    }

    /// The player's edge on submit: the newest block the transcript showed,
    /// and how much of it was rendered (`docs/prompts.md`, "The submit
    /// verb"). A block whose tail was cut carries the block alone.
    #[test]
    fn the_shown_tail_is_the_edge() {
        let aid = ContextId::new();
        let mut view = ContextView::new(ContextMirror::new(aid));
        let streaming = block(aid, 2, BlockKind::Text, Role::Model);
        view.shown_tail = Some((streaming.id, Some(7)));

        let edge = view.edge().expect("a shown tail gives an edge");
        assert_eq!(edge.block, streaming.id);
        assert_eq!(edge.shown, Some(7));

        view.shown_tail = Some((streaming.id, None));
        assert_eq!(view.edge().expect("still an edge").shown, None, "a cut tail carries no count");
    }

    /// A context that has shown nothing at all sends no edge — the kernel
    /// never guesses one.
    #[test]
    fn a_context_with_nothing_shown_gives_no_edge() {
        let aid = ContextId::new();
        let view = ContextView::new(ContextMirror::new(aid));
        assert_eq!(view.edge(), None);
    }

    #[test]
    fn releasing_a_context_prunes_its_submitted_entry() {
        let (mut app, a, _b) = app_with_two();
        app.mark_submitted(BlockId::new(a, PrincipalId::new(), 7));
        assert!(app.submitted.contains_key(&a));
        app.release(a);
        assert!(!app.submitted.contains_key(&a));
    }

    #[test]
    fn releasing_a_context_prunes_its_parked_screen() {
        let (mut app, a, b) = app_with_two();
        app.switch_to(a);
        let diff = crate::diff::DiffScreen::unparsed("t", "err", "body", &app.palette);
        app.screen = crate::editor::ScreenMode::Diff(diff);
        app.switch_to(b);
        assert!(app.parked_screens.contains_key(&a));
        app.release(a);
        assert!(!app.parked_screens.contains_key(&a));
    }
}
