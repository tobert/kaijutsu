//! Client state: which contexts are watched and how each is shown, the
//! rank, the open asks, and what the status line says.
//!
//! Nothing here opens a connection or draws a cell —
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
use crate::status::{BounceCell, CacheHealth, HereCell, StatusModel, cache_health};

/// Whether a block folds by default in a transcript view. Ordinary `Trace`
/// diagnostics fold to a stub; a typed workbench diff authored as a `Trace`
/// stays open so live diffs remain readable inline (`Ctrl+A v` opens it too).
fn collapses_by_default_block(block: &BlockSnapshot) -> bool {
    collapses_by_default(block.kind)
        && !(block.kind == BlockKind::Trace && block.content_type == kaijutsu_types::ContentType::Diff)
}

/// The double-tap window, shared by `Ctrl+C Ctrl+C` and the prefix's
/// `Ctrl+A Ctrl+A` (`docs/input.md`, the app's `Esc Esc` pattern).
pub const DOUBLE_TAP: Duration = Duration::from_millis(500);

/// What a display shows for a context with no performer (the handoff log,
/// an MCP hub) where it shows the performer.
pub const NO_PERFORMER: &str = "-";

/// Where one context's transcript view sits over its blocks (one per [`ContextView`]).
///
/// `None` follows the live tail; `Some` holds an anchor by block and line,
/// with either compose or copy-mode focus.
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
    /// Last drawn tail block and shown char count (`None` if cropped or empty); sent as edge on submit.
    pub shown_tail: Option<(BlockId, Option<u64>)>,
    /// Per-context scroll position; survives seat switches while in `App::hot_set`.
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

    /// Bring folds up to date with the mirror after a delivery or rehydrate.
    /// Leaves any block a scrolled reader is currently reading open.
    pub fn auto_fold(&mut self) {
        for block in self.mirror.blocks() {
            self.collapsed
                .entry(block.id)
                .or_insert_with(|| block.collapsed || collapses_by_default_block(block));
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
            .unwrap_or_else(|| block.collapsed || collapses_by_default_block(block))
    }

    /// Player's edge of context as of the last drawn frame (`None` if nothing shown yet).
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
    Ledger(Box<crate::asks::LedgerViewState>),
    Boards(crate::boards::BoardsModel),
    Stage(crate::stage::StageModel),
    Diagnostics(crate::diagnostics::DiagnosticsModel),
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

    pub fn diagnostics(&self) -> Option<&crate::diagnostics::DiagnosticsModel> {
        match self {
            Overlay::Diagnostics(m) => Some(m),
            _ => None,
        }
    }

    pub fn diagnostics_mut(&mut self) -> Option<&mut crate::diagnostics::DiagnosticsModel> {
        match self {
            Overlay::Diagnostics(m) => Some(m),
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
    /// The authenticated person's live root console from the current listing.
    pub own_root_console_id: Option<ContextId>,
    /// Changes when a listing is replaced or invalidated, so an older
    /// refresh round cannot restore it.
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
    /// Observed starts arm the `:q` warning. A listing alone can light
    /// the picker for a turn that began before this client connected.
    pub turns: kaijutsu_client::turn_liveness::TurnLiveness,
    /// Last submitted block per context, so late `Draft` echoes don't refill compose.
    submitted: HashMap<ContextId, BlockId>,
    /// Active screen mode; full-screen modes claim raw keys.
    pub screen: crate::editor::ScreenMode,
    /// Active kernel-hosted kaish REPL (`Ctrl+Z`), swapping the conversation
    /// transcript + compose while keeping the status bar and `Ctrl+A` chords.
    pub repl: Option<crate::repl::ReplState>,
    /// Full-screen surfaces parked per context across seat switches.
    pub parked_screens: HashMap<ContextId, crate::editor::ScreenMode>,
    /// Open asks across all contexts, folded from [`kaijutsu_client::LedgerState`].
    pub open_asks: BTreeMap<String, AskSummary>,
    /// Open asks dismissed/answered locally while waiting for ledger close; pruned on fold.
    pub asks_set_aside: HashSet<String>,
    /// Whether the baseline ledger state has been folded in yet.
    pub ledger_folded: bool,
    /// Asks whose card read failed/missed; skipped until next fold.
    pub card_reads_missed: HashSet<String>,
    /// Queued kernel work for asks; drained asynchronously by the event loop.
    pub ask_work: Vec<crate::asks::AskWork>,
    /// Kernel work the boards browser and the stage asked for, run the same
    /// way as [`Self::ask_work`].
    pub overlay_work: Vec<crate::overlay_work::OverlayWork>,
    /// The ask card showing in the live region, when one is — never more
    /// than one at a time (`docs/input.md`, "Asks": it draws as an overlay, it
    /// is not a queue of modals).
    pub ask_card: Option<crate::asks::AskCardState>,
    ask_arming: Option<crate::asks::CardArming>,
    /// The `kj` command catalog (`get_kj_command_catalog`), fetched once at
    /// connect and cached for `:kj ` completion (`completion.rs`).
    pub kj_catalog: Vec<kaijutsu_client::rpc::KjCommandInfo>,
    pub completion: Option<crate::completion::KjCompletion>,
    /// Track summaries from `listTracks` for picker and status line `bar.beat`.
    pub tracks: Vec<crate::picker::TrackRow>,
    /// Full `TrackInfo` list from `listTracks` for the Stage surface (`Ctrl+A m`).
    pub track_infos: Vec<kaijutsu_client::TrackInfo>,
    /// Per-track beat phasors fed from `ServerEvent::BeatSync`.
    pub beats: kaijutsu_present::beats::WellBeats,
    /// Latest context tails fed from the kernel-wide event stream.
    pub tails: crate::picker::PickerTails,
    /// Frozen fluid order reused by opens within the original dwell window.
    picker_dwell: Option<(u64, Vec<ContextId>)>,
    picker_generation: u64,
    /// Active transcript overlay. See the overlay chords in `docs/input.md`.
    pub overlay: Overlay,
    /// A kj verb this client ran may have changed the roster: a placement
    /// from the picker or any `:kj` line. The loop takes it and starts a
    /// refresh round now.
    pub roster_changed: bool,
    /// Terminal focus state (DECSET 1004). Defaults to `true` for terminals without focus reporting.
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

/// The block's parent and grandparent from its context's mirror — the two hops
/// an error's provenance line walks (`present::BlockView::lineage`). Stops at
/// the first hop the mirror does not hold.
///
/// Borrowed, and taking the views rather than the [`App`], so a frame copies no
/// parent body while it holds the render caches mutably.
pub fn lineage_in<'a>(
    views: &'a HashMap<ContextId, ContextView>,
    block: &BlockSnapshot,
) -> Vec<&'a BlockSnapshot> {
    let Some(view) = views.get(&block.id.context_id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut next = block.parent_id;
    while let Some(id) = next
        && out.len() < 2
        && let Some(parent) = view.mirror.block(&id)
    {
        next = parent.parent_id;
        out.push(parent);
    }
    out
}

/// [`App::revision_for`] over the views alone, for a caller that holds other
/// fields of the app mutably.
pub(crate) fn revision_in(views: &HashMap<ContextId, ContextView>, block: &BlockSnapshot) -> u64 {
    let Some(view) = views.get(&block.id.context_id) else {
        return 0;
    };
    lineage_in(views, block)
        .iter()
        .fold(view.mirror.revision(&block.id), |acc, parent| {
            acc.wrapping_mul(31).wrapping_add(view.mirror.revision(&parent.id))
        })
}

impl App {
    pub fn new(identity: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
            contexts: Vec::new(),
            own_root_console_id: None,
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
            turns: Default::default(),
            submitted: HashMap::new(),
            screen: crate::editor::ScreenMode::Conversation,
            repl: None,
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
            picker_dwell: None,
            picker_generation: 0,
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
        self.invalidate_own_root_console();
    }

    pub(crate) fn set_context_listing(&mut self, contexts: Vec<ContextInfo>, own_root_console_id: Option<ContextId>) {
        self.set_contexts(contexts);
        self.own_root_console_id = own_root_console_id;
    }

    /// Discard the routing hint without losing the last displayed rank.
    pub(crate) fn invalidate_own_root_console(&mut self) {
        self.own_root_console_id = None;
        self.listing_epoch += 1;
    }

    /// Which listing generation the app accepts.
    pub fn listing_epoch(&self) -> u64 {
        self.listing_epoch
    }

    /// The contexts carrying the `@` activity flag — the set the picker's
    /// rows and the status line's rank both read.
    pub fn activity_set(&self) -> std::collections::HashSet<ContextId> {
        self.views.iter().filter(|(_, v)| v.activity).map(|(id, _)| *id).collect()
    }

    /// The contexts with an open approval ask — the picker's `!` flag.
    pub fn pending_ask_contexts(&self) -> std::collections::HashSet<ContextId> {
        self.open_asks.values().filter_map(|ask| ask.context_id).collect()
    }

    /// All open asks per context; the first headline goes on the roster row.
    fn open_ask_headlines(&self) -> HashMap<ContextId, Vec<crate::picker::AskPreview>> {
        let mut out = HashMap::<_, Vec<_>>::new();
        for ask in self.open_asks.values() {
            let Some(ctx) = ask.context_id else {
                continue;
            };
            let stmt = ask
                .statements
                .first()
                .map(String::as_str)
                .unwrap_or_else(|| ask.description.lines().next().unwrap_or(""));
            let verbs = kaijutsu_present::kaish::planned_verbs(stmt);
            let badge = if verbs.is_empty() {
                String::new()
            } else {
                format!("[{}] ", verbs.join(", "))
            };
            let watched_gloss = ask.tool_call_block_id.and_then(|bid| {
                self.views
                    .get(&ctx)?
                    .mirror
                    .block(&bid)
                    .and_then(|b| kaijutsu_present::kaish::split_tool_summary(b.summary.as_deref()).0)
                    .map(str::to_string)
            });
            let gloss = watched_gloss
                .unwrap_or_else(|| kaijutsu_present::kaish::tier0_shell_command_gloss(stmt, 48).text);
            let headline = format!("⏳ {badge}{gloss}");
            let detail = if ask.statements.is_empty() { ask.description.clone() } else { ask.statements.join("\n") };
            out.entry(ctx).or_default().push(crate::picker::AskPreview { headline, detail });
        }
        out
    }

    /// The picker over what the app holds now.
    fn picker_over(&self, previous: Option<&crate::picker::PickerModel>, now_millis: u64) -> crate::picker::PickerModel {
        let activity = self.activity_set();
        let asks = self.pending_ask_contexts();
        let headlines = self.open_ask_headlines();
        let inputs = crate::picker::PickerInputs {
            contexts: &self.contexts,
            own_root_console_id: self.own_root_console_id,
            tracks: &self.tracks,
            activity: &activity,
            asks: &asks,
            headlines: &headlines,
            tails: &self.tails,
            current: self.current,
            now_millis,
        };
        match previous {
            Some(picker) => picker.refreshed(&inputs),
            None => crate::picker::PickerModel::build(&inputs),
        }
    }

    /// Open the picker over what the app holds now.
    pub fn open_picker(&mut self, now_millis: u64) {
        const DWELL: std::time::Duration = std::time::Duration::from_secs(300);
        let mut picker = self.picker_over(None, now_millis);
        let mut since = now_millis;
        if let Some((at, order)) = &self.picker_dwell
            && u128::from(now_millis.saturating_sub(*at)) < DWELL.as_millis()
        {
            picker.seed_fluid_order(order);
            since = *at;
        }
        self.picker_dwell = Some((since, picker.sticky_order().to_vec()));
        self.picker_generation += 1;
        picker.generation = self.picker_generation;
        self.overlay = Overlay::Picker(picker);
        self.overlay_work.push(crate::overlay_work::OverlayWork::DashboardRecent { generation: self.picker_generation });
    }

    pub(crate) fn queue_picker_preview(&mut self) {
        if let Some(picker) = self.overlay.picker_mut()
            && let Some(topic_id) = picker.request_topic_preview()
        {
            self.overlay_work.push(crate::overlay_work::OverlayWork::DashboardPreview { generation: picker.generation, topic_id });
        }
    }

    /// Rebuild an open picker over what the app holds now, keeping its
    /// cursor and filter (`PickerModel::refreshed`). No-op when it is
    /// closed. The refresh calls this after every round so a promote,
    /// a demote, or an archive from any seat shows without reopening; the
    /// event loop calls it on live activity, turn, and tail changes.
    pub fn refresh_picker(&mut self, now_millis: u64) {
        if let Some(picker) = self.overlay.picker() {
            let refreshed = self.picker_over(Some(picker), now_millis);
            if let Some((_, order)) = &mut self.picker_dwell {
                order.clear();
                order.extend_from_slice(refreshed.sticky_order());
            }
            self.overlay = Overlay::Picker(refreshed);
            self.queue_picker_preview();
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

    /// Roster digits can have gaps; the rank itself is dense for stepping.
    pub fn seat_context(&self, digit: usize) -> Option<ContextId> {
        self.seats.iter().find(|s| s.digit == Some(digit)).map(|s| s.context_id)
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
        Some(self.seats[next].context_id)
    }

    /// Switch to a context, remembering where we came from. Switching to the
    /// context already on screen is a no-op, so `Ctrl+A Ctrl+A` never
    /// collapses onto itself.
    ///
    /// Each context keeps its transcript position. A held view comes back
    /// in copy mode because switching reloads the draft in Normal mode.
    pub fn switch_to(&mut self, id: ContextId) {
        if self.current == Some(id) {
            return;
        }
        self.focus_transcript_copy();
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
        // Leaving a seat parks its REPL on the kernel and shows the new seat's conversation.
        self.repl = None;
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

    /// While anchored, the draft owns input only during an active edit or its command bar.
    pub(crate) fn scroll_focus(&self) -> Option<crate::copy::Focus> {
        use crate::copy::Focus;
        let view = self.scrolled()?;
        if view.focus == Focus::Compose && (self.compose.is_inserting() || self.compose.command_line().is_some()) {
            Some(Focus::Compose)
        } else {
            Some(Focus::Copy)
        }
    }

    /// Give copy mode the existing anchor. Returns false at the live tail.
    pub(crate) fn focus_transcript_copy(&mut self) -> bool {
        let Some(view) = self.scrolled_mut() else { return false };
        view.focus = crate::copy::Focus::Copy;
        true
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

    /// Contexts kept resident (active ring + current + previous) so switching is a redraw.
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

    /// Who a block's divider names on the left: the local user for their own
    /// text, the context's performer for a model reply (its model leaf sits on
    /// the right), otherwise the role.
    pub fn speaker_for(&self, block: &BlockSnapshot, info: Option<&ContextInfo>) -> String {
        match block.role {
            Role::User => self.identity.clone(),
            Role::Model => info
                .and_then(|c| c.performer.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "model".to_string()),
            Role::System => match block.kind {
                BlockKind::Text => "prompt".to_string(),
                BlockKind::Trace => "local".to_string(),
                BlockKind::Error => "diag".to_string(),
                _ => "system".to_string(),
            },
            Role::Tool => block
                .tool_name
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(|name| name.rsplit('.').next().unwrap_or(name).to_string())
                .unwrap_or_else(|| "tool".to_string()),
            Role::Asset => "asset".to_string(),
        }
    }

    /// The context's chat model leaf (`"deepseek/deepseek-v4"` → `"deepseek-v4"`),
    /// or `None` when unconfigured.
    pub fn model_for<'a>(&self, info: Option<&'a ContextInfo>) -> Option<&'a str> {
        info.map(|c| model_leaf(&c.model)).filter(|s| !s.is_empty())
    }

    /// The mirror revisions of the block and of everything [`lineage_in`]
    /// finds for it, folded into one number for the render caches.
    pub fn revision_for(&self, block: &BlockSnapshot) -> u64 {
        revision_in(&self.views, block)
    }

    /// Post a status-line notice. It stands until something replaces it or
    /// [`Self::clear_notice`] runs.
    pub fn note(&mut self, message: impl Into<String>) {
        self.notice = Some(message.into());
    }

    /// Queue the register writes the compose editor made since the last
    /// call for the kernel. A refused queue is noted rather than dropped; a
    /// refusal by the kernel resets the local registers to its copy
    /// ([`crate::register_outbox::land`]).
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
        self.register_puts.note_push();
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    pub fn mark_turn_running(&mut self, context_id: ContextId) -> bool {
        self.turns.submitted(context_id, &mut self.contexts)
    }

    #[cfg(test)]
    pub fn mark_turn_ended(&mut self, context_id: ContextId) -> bool {
        self.turns.observe(&kaijutsu_client::ServerEvent::TurnCompleted {
            context_id, turn_id: kaijutsu_types::TurnId::new(), principal_id: PrincipalId::new(),
            output_block_id: None, stop_reason: kaijutsu_client::TurnCompletedStopReason::EndTurn,
            origin: kaijutsu_client::TurnOrigin::Interactive,
        }, &mut self.contexts)
    }

    pub fn forget_turn_liveness(&mut self) -> bool {
        self.turns.forget(&mut self.contexts)
    }

    pub fn turn_running(&self, context_id: ContextId) -> bool {
        self.turns.observed(context_id)
    }

    pub fn any_turn_running(&self) -> bool {
        self.turns.any_observed()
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

    /// Whether `id` currently has a turn in flight (locally observed or kernel-listed).
    pub fn context_running(&self, id: ContextId) -> bool {
        self.turn_running(id)
            || self.info(id).is_some_and(|c| {
                !c.archived && (c.hud.turn_in_flight || c.live_status == kaijutsu_types::Status::Running)
            })
    }

    /// Everything the status line draws.
    pub fn status_model(&self, now_millis: u64) -> StatusModel {
        let here = self.current.map(|id| HereCell {
            label: self.label_for(id),
            ask: self.has_pending_ask(id),
        });
        let prev_id = self.previous.filter(|&id| Some(id) != self.current);
        let previous = prev_id.map(|id| BounceCell {
            label: self.label_for(id),
            running: self.context_running(id),
            activity: self.views.get(&id).is_some_and(|v| v.activity),
            ask: self.has_pending_ask(id),
        });
        let is_shown = |id: ContextId| self.current == Some(id) || prev_id == Some(id);
        let other_running = self
            .contexts
            .iter()
            .filter(|c| !c.archived && !is_shown(c.id) && self.context_running(c.id))
            .count();
        let other_activity = self
            .views
            .iter()
            .filter(|(id, v)| v.activity && !is_shown(**id))
            .count();
        let info = self.current_info();
        let (mode, repl_status) = match &self.repl {
            Some(repl) => (
                repl.mode.status_label().to_string(),
                Some(crate::status::ReplStatus {
                    exit_code: repl.last_exit_code,
                }),
            ),
            None => (self.compose.mode_banner(), None),
        };
        StatusModel {
            here,
            previous,
            other_running,
            other_activity,
            mode,
            tokens: info.and_then(|c| {
                c.context_used_tokens.map(|used| crate::status::TokenFigure { used, window: c.context_window })
            }),
            cost: info.and_then(|c| c.cost),
            side_cost: info.and_then(|c| crate::status::side_cost_total(&c.side_costs)),
            cache: self.cache_health(now_millis),
            pending_asks: self.open_asks.len(),
            connection: self.connection.clone(),
            notice: self.notice.clone(),
            track: self.track_figure(),
            repl: repl_status,
        }
    }

    /// Mark focus true on input (some terminals emit `FocusLost` without `FocusGained`).
    pub fn saw_input(&mut self) {
        self.focused = true;
    }

    /// Apply a sibling's `CollapsedChanged` to this viewer's fold map.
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

    /// `bar.beat` + pulse for the playing track (current context's track if playing, else first playing).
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

/// A tool call's header tool leaf (`"builtin.shell.shell"` → `"shell"`), or
/// `None` for any other block (`present::BlockView::tool`).
pub fn tool_header(block: &BlockSnapshot) -> Option<&str> {
    if block.kind != BlockKind::ToolCall {
        return None;
    }
    block
        .tool_name
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|name| name.rsplit('.').next().unwrap_or(name))
        .or(Some("call"))
}

/// `"deepseek/deepseek-v4"` → `"deepseek-v4"`.
pub fn model_leaf(model: &str) -> &str {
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
            pinned_slot: None,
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
            side_costs: Vec::new(),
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
        let mut app = App::new("ann");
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
            speaker: "coder",
            performer: "coder",
            stamp: "14:02:11",
            show_divider: false,
            tool: None,
            lineage: Vec::new(),
            revision: 0,
            collapsed: false,
            local_ctx: Some(context),
        };
        let palette = app.palette;
        let _ = app.wrap.lines(&blk, &view, 40, &palette);
    }

    // Hot set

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

        let mut app = App::new("ann");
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
        let mut app = App::new("ann");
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
        let mut app = App::new("ann");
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
        let mut app = App::new("ann");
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
        let mut app = App::new("ann");
        app.set_contexts(vec![entering, seen]);
        watch(&mut app, seen_id);
        app.switch_to(seen_id);

        assert_eq!(app.unwatched_hot(), vec![entering_id], "the ring's new seat");
        watch(&mut app, entering_id);
        assert!(app.unwatched_hot().is_empty(), "watched once, not again");
    }

    #[test]
    fn sparse_pins_preserve_digits_and_neighbors_skip_empty_slots() {
        let (mut app, low, high) = app_with_two();
        let mut contexts = app.contexts.clone();
        contexts[0].pinned_slot = Some(0);
        contexts[1].pinned_slot = Some(7);
        let review = ctx("review");
        let recent = review.id;
        contexts.push(review);
        app.set_contexts(contexts);
        assert_eq!(app.seat_context(7), Some(high));
        assert_eq!(app.seat_context(0), Some(low));
        assert_eq!(app.seat_context(1), Some(recent));
        assert!((2..7).all(|n| app.seat_context(n).is_none()));
        app.switch_to(high);
        assert_eq!(app.seat_neighbor(1), Some(low));
        assert_eq!(app.seat_neighbor(-1), Some(recent));
        app.switch_to(recent);
        assert_eq!(app.seat_neighbor(1), Some(high));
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
    fn a_context_with_no_label_takes_its_short_id_on_the_status_line() {
        let mut a = ctx("");
        a.promoted_at = Some(1_000);
        let id = a.id;
        let mut app = App::new("ann");
        app.set_contexts(vec![a]);
        app.switch_to(id);
        assert_eq!(app.status_model(0).here.unwrap().label, id.short());
    }

    #[test]
    fn a_context_that_has_never_called_a_model_shows_the_cast_alone() {
        let mut a = ctx("fresh");
        a.model = String::new();
        a.promoted_at = Some(1_000);
        let id = a.id;
        let mut app = App::new("ann");
        app.set_contexts(vec![a]);
        app.switch_to(id);
        assert_eq!(app.status_model(0).mode, "-- NORMAL --");
    }

    #[test]
    fn the_status_model_tracks_here_bounce_and_offscreen_rollup() {
        let (mut app, aid, bid) = app_with_two();
        let mut third = ctx("scout");
        third.promoted_at = Some(900);
        let cid = third.id;
        let mut contexts = app.contexts.clone();
        contexts.push(third);
        app.set_contexts(contexts);

        app.switch_to(aid);
        app.switch_to(bid);
        app.mark_turn_running(cid);

        let model = app.status_model(0);
        assert_eq!(model.here.as_ref().map(|h| h.label.as_str()), Some("kaish"));
        assert_eq!(model.previous.as_ref().map(|p| p.label.as_str()), Some("kaijutsu"));
        assert_eq!(model.other_running, 1, "off-screen running context rolled up");
        assert_eq!(model.mode, "-- NORMAL --", "the vi mode is the status line's figure, not the model");
    }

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
        assert_eq!(app.speaker_for(&b, app.info(aid)), "ann");
    }

    #[test]
    fn the_divider_names_the_performer_and_model_for_a_reply() {
        let (mut app, aid, _) = app_with_two();
        let b = block(aid, 1, BlockKind::Text, Role::Model);
        assert_eq!(app.speaker_for(&b, app.info(aid)), "model", "falls back when no performer is set");
        assert_eq!(app.model_for(app.info(aid)), Some("deepseek-v4"));

        let mut info = app.info(aid).unwrap().clone();
        info.performer = Some("senpai".to_string());
        app.set_contexts(vec![info]);
        assert_eq!(app.speaker_for(&b, app.info(aid)), "senpai");
        assert_eq!(app.model_for(app.info(aid)), Some("deepseek-v4"));
    }

    #[test]
    fn the_divider_names_the_tool_for_a_tool_result() {
        let (app, aid, _) = app_with_two();
        let mut b = block(aid, 1, BlockKind::ToolResult, Role::Tool);
        b.tool_name = Some("shell".to_string());
        assert_eq!(app.speaker_for(&b, app.info(aid)), "shell");
    }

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

    // Folds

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

    /// New ask card is disarmed for the first 100ms so typing doesn't accidentally answer it.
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
        let mut app = App::new("ann");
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
    /// and how much of it was rendered (`docs/writing.md`, "The submit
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

    #[test]
    fn pending_ask_contexts_collects_every_context_with_an_open_ask() {
        let (mut app, a, b) = app_with_two();
        assert!(app.pending_ask_contexts().is_empty());
        app.open_asks.insert("r-1".into(), crate::asks::fixtures::summary("r-1", a, "rm"));
        app.open_asks.insert("r-2".into(), crate::asks::fixtures::summary("r-2", a, "ls"));
        let asks = app.pending_ask_contexts();
        assert_eq!(asks.len(), 1);
        assert!(asks.contains(&a) && !asks.contains(&b));
        assert_eq!(asks.contains(&a), app.has_pending_ask(a), "the same fact the status line's seat reads");
    }

    /// The picker opens on the context on screen and reads this client's live
    /// turn set and open asks, not only the roster.
    #[test]
    fn the_picker_opens_with_the_apps_cursor_turns_and_asks() {
        let (mut app, a, b) = app_with_two();
        app.current = Some(b);
        app.mark_turn_running(a);
        app.open_asks.insert("r-1".into(), crate::asks::fixtures::summary("r-1", b, "rm"));
        app.open_picker(5_000);
        let picker = app.overlay.picker().expect("open");
        assert_eq!(picker.selected_context(), Some(b), "the cursor starts on the attached context");
        let row = |id| picker.roster.iter().find(|r| r.context_id == id).expect("row");
        assert!(row(a).running && !row(b).running);
        assert!(row(b).ask && !row(a).ask);

        // A refresh sees the turn end and keeps the cursor on `b`.
        app.mark_turn_ended(a);
        app.refresh_picker(6_000);
        let picker = app.overlay.picker().expect("still open");
        assert!(!picker.roster.iter().any(|r| r.running));
        assert_eq!(picker.selected_context(), Some(b));
    }

    #[test]
    fn reopening_the_picker_keeps_fluid_order_only_until_the_dwell_expires() {
        let mut app = App::new("writer");
        let mut a = ctx("older");
        let mut b = ctx("newer");
        a.last_activity_at = Some(100);
        b.last_activity_at = Some(200);
        app.set_contexts(vec![a.clone(), b.clone()]);
        app.open_picker(1_000);
        let order = |app: &App| app.overlay.picker().unwrap().sticky_order().to_vec();
        assert_eq!(order(&app), [b.id, a.id]);
        app.overlay.close();
        a.last_activity_at = Some(2_000);
        app.set_contexts(vec![a.clone(), b.clone()]);
        app.open_picker(299_000);
        assert_eq!(order(&app), [b.id, a.id]);
        app.overlay.close();
        app.open_picker(301_000);
        assert_eq!(order(&app), [a.id, b.id]);
    }

    #[test]
    fn the_picker_digits_match_the_ranked_seat_digits() {
        let (mut app, a, b) = app_with_two();
        let mut r = ctx("recent");
        r.created_at = 500;
        let rid = r.id;
        let mut contexts = app.contexts.clone();
        contexts.push(r);
        app.set_contexts(contexts);
        app.open_picker(5_000);
        let picker = app.overlay.picker().expect("open");
        for seat in &app.seats {
            let row = picker.roster.iter()
                .find(|r| r.context_id == seat.context_id).expect("a row per seat");
            assert_eq!(row.digit, seat.digit);
        }
        assert!([a, b, rid].iter().all(|id| picker.roster.iter().any(|r| r.context_id == *id)));
    }
}
