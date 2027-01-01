//! The `Ctrl+A "` roster and recent-board dashboard.
//!
//! The model folds roster snapshots and events without making kernel calls.
//! [`PickerTails`] keeps the newest visible block per context. The run loop
//! uses [`next_onset`] and [`rearm`] for beat-timer scheduling.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use kaijutsu_client::{ContextInfo, ServerEvent, TrackInfo};
use kaijutsu_client::rpc::ContextCost;
use kaijutsu_present::board::{TopicRead, TopicRow};
use kaijutsu_types::{BlockKind, BlockSnapshot, ContextId, Role, Status};
use kaijutsu_viz::layout::Band;
use crate::width::ellipsize;

mod view;
pub use view::draw_fullscreen;

/// Beats per bar, for the `bar.beat` figure and the pulse glyph's dot count.
/// The wire carries no time signature (`TrackInfo` has no such field), so
/// this is a presentation-only assumption — 4/4, the common case — not a
/// value read from the kernel. A track actually running in another meter
/// renders a `bar.beat` that free-runs against the wrong bar length; fixing
/// that needs a wire field, not a client-side guess.
pub const BEATS_PER_BAR: u64 = 4;

/// How long a context's tail must have moved to count as `●` chatter-now,
/// vs. `@` (activity since you last looked, which never expires on its own).
const CHATTER_WINDOW_MS: u64 = 4_000;

/// Longest tail text kept per context (matches the app's `TAIL_LINE_CHARS`
/// intent at a terminal-row scale).
const TAIL_CHARS: usize = 90;

// Rows

/// One context in the roster or horizon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub context_id: ContextId,
    /// Exact `Ctrl+A` digit. `None` for overflow Recent rows and the horizon.
    pub digit: Option<usize>,
    pub pinned: bool,
    own_root_console: bool,
    session: bool,
    held: bool,
    model: Option<String>,
    gate: Option<String>,
    gate_badge: Option<String>,
    pub label: String,
    pub performer: String,
    /// `●` — a tail line landed within [`CHATTER_WINDOW_MS`].
    pub chatter: bool,
    /// `@` — activity since this context was last on screen (the same flag
    /// the status line's rank carries).
    pub activity: bool,
    /// `!` — an approval ask is open on this context.
    pub ask: bool,
    /// The kernel reports the context running, or this client saw its turn
    /// start and not yet end.
    pub running: bool,
    pub errored: bool,
    pub paused: bool,
    pub demoted: bool,
    pub concluded: bool,
    /// Age of `last_activity_at` (or `created_at` if never touched), in
    /// milliseconds.
    pub age_ms: u64,
    /// Persistent session-intent summary (user prompt gloss or synthesis gist).
    pub intent: Option<String>,
    /// Live open-ask headline (`⏳ [git, rm] …`) when `ask` is true.
    pub ask_headline: Option<String>,
    ask_details: Vec<String>,
    /// Synthesis keywords for `/` filtering and detail tags.
    pub keywords: Vec<String>,
    /// The context's own last live line, from [`PickerTails`]. `None` before any
    /// kernel-wide event has landed for it this session.
    pub tail: Option<String>,
    tail_body: Option<Arc<str>>,
}

/// One TRACKS row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRow {
    pub id: String,
    pub score_context_id: ContextId,
    pub playing: bool,
    /// `None` when the kernel reports no period.
    pub bpm: Option<u64>,
    /// 1-indexed bar and beat, derived from `playhead_tick` and
    /// [`BEATS_PER_BAR`] — see that constant's doc for the assumption this
    /// rests on.
    pub bar: u64,
    pub beat: u64,
}

impl TrackRow {
    /// Beats per second, for the beat timer's `next_onset`/`rearm` — derived
    /// from `bpm` rather than carrying `period_us` separately, since the two
    /// are the same tempo in different units.
    pub fn tempo_bps(&self) -> f64 {
        self.bpm.map_or(0.0, |bpm| bpm as f64 / 60.0)
    }
}

/// Beats per minute for a tick period, or `None` when the period is unknown
/// (zero). The one place a period becomes a tempo, for the picker and the stage.
pub fn bpm_from_period(period_us: u64) -> Option<u64> {
    60_000_000u64.checked_div(period_us).map(|bpm| bpm.max(1))
}

fn bar_beat(playhead_tick: i64, beats_per_bar: u64) -> (u64, u64) {
    let tick = playhead_tick.max(0) as u64;
    (tick / beats_per_bar + 1, tick % beats_per_bar + 1)
}

/// One `listTracks` row as a [`TrackRow`] — the single place `period_us` /
/// `playhead_tick` become `bpm` / `bar.beat`, shared by [`PickerModel::build`]
/// and `run.rs`'s periodic `App::tracks` refresh (the status line's `bar.beat`
/// figure reads the latter) so the two never disagree.
pub fn track_row_from(info: &TrackInfo) -> TrackRow {
    let bpm = bpm_from_period(info.period_us);
    let (bar, beat) = bar_beat(info.playhead_tick, BEATS_PER_BAR);
    TrackRow { id: info.id.clone(), score_context_id: info.score_context_id, playing: info.playing, bpm, bar, beat }
}

fn context_label(info: &ContextInfo) -> String {
    if info.label.is_empty() { info.id.short() } else { info.label.clone() }
}

fn row_from(info: &ContextInfo, digit: Option<usize>, inputs: &PickerInputs<'_>) -> Row {
    let gate_badge = info.hud.gate_label.as_ref().map(|name| {
        let state = if info.hud.judging_tool.is_some() { "·judging" } else { "" };
        let vibe = info.hud.vibe.as_ref().map_or_else(String::new, |g| format!(" {g}"));
        format!("⚖ {name}{state}{vibe}")
    });
    Row {
        context_id: info.id,
        own_root_console: false,
        digit,
        pinned: digit.is_some_and(|n| info.pinned_slot.map(usize::from) == Some(n)),
        session: info.is_mcp_session || info.label.starts_with("handoff/") || info.label.starts_with("score-"),
        held: info.hud.held_refusal,
        model: view::context_model(info),
        gate: info.hud.gate_label.clone(),
        gate_badge,
        label: context_label(info),
        performer: info.performer.clone().unwrap_or_else(|| crate::app::NO_PERFORMER.to_string()),
        chatter: inputs.tails.chatter(info.id, inputs.now_millis, CHATTER_WINDOW_MS),
        activity: inputs.activity.contains(&info.id),
        ask: inputs.asks.contains(&info.id),
        running: kaijutsu_present::context::active(info.live_status, &info.hud),
        errored: info.live_status == Status::Error,
        paused: info.paused_at.is_some(),
        demoted: info.demoted_at.is_some(),
        concluded: info.concluded_at.is_some(),
        age_ms: inputs.now_millis.saturating_sub(info.last_activity_at.unwrap_or(info.created_at)),
        intent: inputs
            .tails
            .intent(info.id)
            .map(str::to_string)
            .or_else(|| info.top_block_preview.clone().filter(|s| !s.trim().is_empty())),
        ask_headline: None,
        ask_details: Vec::new(),
        keywords: info.keywords.clone(),
        tail: inputs.tails.last(info.id).map(str::to_string),
        tail_body: inputs.tails.lines.get(&info.id).and_then(|entry| entry.body.clone()),
    }
}

// Tails

#[derive(Debug)]
struct TailEntry {
    line: String,
    body: Option<Arc<str>>,
    at: u64,
}

/// Latest tail and live user-intent per context, fed from the
/// kernel-wide `ServerEvent` stream.
#[derive(Debug, Default)]
pub struct PickerTails {
    lines: HashMap<ContextId, TailEntry>,
    intents: HashMap<ContextId, String>,
}

impl PickerTails {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one kernel-wide event. Returns whether a tail changed (the
    /// caller's redraw signal) — `BlockInserted` updates the live tail and,
    /// for `Role::User` prompts, the live session intent.
    pub fn observe(&mut self, event: &ServerEvent, now_millis: u64) -> bool {
        let ServerEvent::BlockInserted { context_id, block } = event else {
            return false;
        };
        if block.role == Role::User
            && block.kind == BlockKind::Text
            && !block.ephemeral
            && block.status != Status::Draft
        {
            if let Some(gloss) = block
                .summary
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| kaijutsu_present::kaish::tier0_prompt_gloss(&block.content, TAIL_CHARS))
            {
                self.intents.insert(*context_id, gloss);
            }
        }
        let Some(text) = tail_text(block) else {
            return false;
        };
        let body = match block.kind {
            BlockKind::Text | BlockKind::ToolResult | BlockKind::Error | BlockKind::Notification => {
                // Keep a bounded suffix for the expanded preview; the list
                // still uses the short first line for a stable row height.
                let start = block.content.char_indices().rev().nth(4095).map_or(0, |(i, _)| i);
                Some(Arc::from(block.content[start..].trim()))
            }
            _ => Some(Arc::from(text.as_str())),
        };
        self.lines.insert(*context_id, TailEntry { line: text, body, at: now_millis });
        true
    }

    pub fn last(&self, context_id: ContextId) -> Option<&str> {
        self.lines.get(&context_id).map(|entry| entry.line.as_str())
    }

    pub fn intent(&self, context_id: ContextId) -> Option<&str> {
        self.intents.get(&context_id).map(String::as_str)
    }

    /// Whether `context_id`'s tail moved within `window_ms` of `now_millis`.
    pub fn chatter(&self, context_id: ContextId, now_millis: u64, window_ms: u64) -> bool {
        self.lines
            .get(&context_id)
            .is_some_and(|entry| now_millis.saturating_sub(entry.at) <= window_ms)
    }
}

/// Head of the first non-empty line, truncated. `None` for nothing visible.
fn head_line(content: &str) -> Option<String> {
    let line = content.lines().find(|l| !l.trim().is_empty())?;
    Some(ellipsize(line.trim(), TAIL_CHARS))
}

/// Map one inserted block to a tail line, or `None` for a block with no
/// glanceable signal.
fn tail_text(block: &BlockSnapshot) -> Option<String> {
    match block.kind {
        BlockKind::Text => {
            let head = head_line(&block.content)?;
            let glyph = if block.role == Role::User { "❯" } else { "✦" };
            Some(format!("{glyph} {head}"))
        }
        BlockKind::ToolCall => {
            let raw_name = block.tool_name.as_deref().unwrap_or("tool");
            let leaf = raw_name.rsplit('.').next().unwrap_or(raw_name);
            let gloss = kaijutsu_present::kaish::split_tool_summary(block.summary.as_deref())
                .0
                .map(str::to_string)
                .unwrap_or_else(|| {
                    kaijutsu_present::kaish::tier0_tool_gloss(
                        block.tool_name.as_deref(),
                        block.tool_input.as_deref(),
                        56,
                    )
                    .text
                });
            if gloss.is_empty() {
                Some(format!("▸ {leaf}"))
            } else {
                Some(ellipsize(&format!("▸ {leaf} {gloss}"), TAIL_CHARS))
            }
        }
        BlockKind::ToolResult => {
            let head = head_line(&block.content)?;
            let glyph = if block.is_error { "✕" } else { "◂" };
            Some(format!("{glyph} {head}"))
        }
        BlockKind::Error => {
            Some(format!("✕ {}", head_line(&block.content).unwrap_or_else(|| "error".to_string())))
        }
        BlockKind::Notification => Some(format!("◆ {}", head_line(&block.content)?)),
        _ => None,
    }
}

// Beat timer re-arm arithmetic

/// Predicted next onset from current beat `position` and `tempo_bps` at `now`.
pub fn next_onset(position: f64, tempo_bps: f64, now: Instant) -> Instant {
    if tempo_bps <= 0.0 {
        return now;
    }
    let beats_to_next = (position.floor() + 1.0 - position).max(0.0);
    now + Duration::from_secs_f64(beats_to_next / tempo_bps)
}

/// Re-arm from `scheduled + period` (not `actual_wake + period`) so late wakes
/// do not drift and missed onsets drop cleanly.
pub fn rearm(scheduled: Instant, tempo_bps: f64) -> Instant {
    if tempo_bps <= 0.0 {
        return scheduled;
    }
    scheduled + Duration::from_secs_f64(1.0 / tempo_bps)
}

// Model

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Focus {
    #[default]
    Roster,
    Boards,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Sort {
    #[default]
    Sticky,
    Activity,
    Running,
    Name,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Self::Sticky => Self::Activity,
            Self::Activity => Self::Running,
            Self::Running => Self::Name,
            Self::Name => Self::Sticky,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Sticky => "sticky",
            Self::Activity => "activity",
            Self::Running => "running",
            Self::Name => "name",
        }
    }
}

/// What a key asks the caller to do. The model never touches the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    None,
    Dismiss,
    Switch(ContextId),
    SwitchConsole(ContextId),
    ConsoleUnavailable,
    OpenTopic(String),
    /// Run on the attachment, but target the selected row by full id.
    Placement { context_id: ContextId, argv: Vec<String> },
}

pub struct PickerInputs<'a> {
    pub contexts: &'a [ContextInfo],
    pub own_root_console_id: Option<ContextId>,
    pub tracks: &'a [TrackRow],
    pub activity: &'a HashSet<ContextId>,
    pub asks: &'a HashSet<ContextId>,
    pub headlines: &'a HashMap<ContextId, Vec<AskPreview>>,
    pub tails: &'a PickerTails,
    pub current: Option<ContextId>,
    pub now_millis: u64,
}

pub struct AskPreview {
    pub headline: String,
    pub detail: String,
}

#[derive(Default)]
struct Guardian {
    name: String,
    watched: Vec<(ContextId, String)>,
    judging: Option<(String, String, Option<u64>)>,
    bump: (u32, u32),
    asks: Vec<(String, String)>,
    cost: Option<ContextCost>,
}

impl Guardian {
    fn summarize(contexts: &[ContextInfo]) -> Vec<Self> {
        let mut grouped = BTreeMap::<&str, Self>::new();
        for c in contexts.iter().filter(|c| !c.archived) {
            let Some(name) = c.hud.gate_label.as_deref().filter(|s| !s.is_empty()) else { continue };
            let g = grouped.entry(name).or_insert_with(|| Self { name: name.into(), ..Self::default() });
            let label = context_label(c);
            if let Some(tool) = &c.hud.judging_tool {
                let started = c.hud.judging_started_at;
                let candidate = (label.clone(), tool.clone(), started);
                if g.judging.as_ref().is_none_or(|old| {
                    (started.unwrap_or(u64::MAX), &candidate.0, tool) < (old.2.unwrap_or(u64::MAX), &old.0, &old.1)
                }) {
                    g.judging = Some(candidate);
                }
            }
            g.watched.push((c.id, label));
            g.bump = g.bump.max((c.hud.bump_streak, c.hud.bump_limit));
            for (role, cost) in &c.side_costs {
                if matches!(role.as_str(), "guardian" | "judge") {
                    let total = g.cost.get_or_insert(ContextCost { micros: 0, priced_calls: 0, unpriced_calls: 0 });
                    total.micros = total.micros.saturating_add(cost.micros);
                    total.priced_calls = total.priced_calls.saturating_add(cost.priced_calls);
                    total.unpriced_calls = total.unpriced_calls.saturating_add(cost.unpriced_calls);
                }
            }
        }
        let mut guardians: Vec<_> = grouped.into_values().collect();
        for g in &mut guardians {
            g.watched.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        }
        guardians.sort_by_key(|g| g.judging.is_none());
        guardians
    }

    fn state(&self, now: u64) -> String {
        match &self.judging {
            Some((label, tool, Some(start))) => format!("judging {label} ({tool} · {}s)", now.saturating_sub(*start) / 1000),
            Some((label, tool, None)) => format!("judging {label} ({tool})"),
            None => "watching".into(),
        }
    }

    fn metrics(&self) -> String {
        let bumps = match self.bump {
            (0, _) => String::new(),
            (n, 0) => format!(" · bump {n}"),
            (n, limit) => format!(" · bump {n}/{limit}"),
        };
        let cost = self.cost.as_ref().and_then(crate::status::cost_figure)
            .map_or_else(String::new, |f| format!(" · {}", f.text));
        format!("{} watched · {} open asks{bumps}{cost}", self.watched.len(), self.asks.len())
    }
}

#[derive(Clone, Copy)]
enum RosterItem<'a> {
    Context(&'a Row),
    Guardian(&'a Guardian),
    Track(&'a TrackRow),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKey {
    Context(ContextId),
    Guardian(String),
    Track(String),
}

impl RosterItem<'_> {
    fn key(self) -> RowKey {
        match self {
            Self::Context(row) => RowKey::Context(row.context_id),
            Self::Guardian(row) => RowKey::Guardian(row.name.clone()),
            Self::Track(row) => RowKey::Track(row.id.clone()),
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Context(row) => &row.label,
            Self::Guardian(row) => &row.name,
            Self::Track(row) => &row.id,
        }
    }

    fn marker(self) -> String {
        match self {
            Self::Context(r) => {
                let digit = r.digit.map(|n| if r.pinned { format!("{n}◆") } else { format!("{n} ") });
                if r.own_root_console { format!("c {}", digit.as_deref().unwrap_or("")) }
                else { digit.unwrap_or_else(|| "· ".into()) }
            }
            Self::Guardian(_) => "⚖ ".into(),
            Self::Track(r) if r.playing => "▮ ".into(),
            Self::Track(_) => "▯ ".into(),
        }
    }
}

#[derive(Clone, Default)]
struct DashboardBoards {
    topics: Vec<TopicRow>,
    status: Option<String>,
    loaded: bool,
    /// Missing = not requested; None = in flight. Keep answers for the whole open.
    posts: HashMap<String, Option<Result<Option<Arc<str>>, String>>>,
}

const PAGE: usize = 10;

pub struct PickerModel {
    pub roster: Vec<Row>,
    pub horizon: Vec<Row>,
    pub tracks: Vec<TrackRow>,
    guardians: Vec<Guardian>,
    pub(crate) fluid_order: Vec<ContextId>,
    initial_order: Vec<ContextId>,
    sort: Sort,
    show_sessions: bool,
    pub filter: String,
    guardian_filter: Option<String>,
    filter_editing: bool,
    focus: Focus,
    index: usize,
    board_index: usize,
    pub horizon_open: bool,
    main_cursor: (Option<RowKey>, usize, Focus),
    zoomed: bool,
    preview_hidden: bool,
    preview_expanded: bool,
    board: DashboardBoards,
    pub(crate) generation: u64,
    now: u64,
    pin_target: Option<(ContextId, String)>,
    /// Only the same verb on the same row may confirm a latched placement.
    pending_confirm: Option<(char, ContextId)>,
    last_placement: Option<(char, ContextId)>,
}

/// Keep surviving ids in their frozen order and append arrivals in input order.
fn retain_order(order: &mut Vec<ContextId>, current: &[ContextId]) {
    let survivors: HashSet<_> = current.iter().copied().collect();
    order.retain(|id| survivors.contains(id));
    let existing: HashSet<_> = order.iter().copied().collect();
    order.extend(current.iter().copied().filter(|id| !existing.contains(id)));
}

pub(crate) fn live_own_root_console(contexts: &[ContextInfo], projected: Option<ContextId>) -> Option<ContextId> {
    projected.filter(|id| contexts.iter().any(|c| c.id == *id && c.is_root_console && !c.archived && c.concluded_at.is_none()))
}

impl PickerModel {
    pub fn build(inputs: &PickerInputs<'_>) -> Self {
        let placement = kaijutsu_client::rank::assign_placement(inputs.contexts);
        let by_id: HashMap<_, _> = inputs.contexts.iter().map(|c| (c.id, c)).collect();
        let mut roster: Vec<_> = placement.rings[Band::Active.index()].iter()
            .chain(&placement.rings[Band::Recent.index()])
            .map(|id| row_from(by_id[id], placement.digit(id), inputs))
            .collect();
        let own_root = live_own_root_console(inputs.contexts, inputs.own_root_console_id);
        let mut horizon: Vec<_> = placement.horizon.iter().map(|id| row_from(by_id[id], None, inputs)).collect();
        // Keep the shared rank's digits. A live console beyond its browsing
        // cutoff belongs in the main picker too, but gains no numeric alias.
        if let Some(id) = own_root {
            if let Some(row) = roster.iter_mut().find(|r| r.context_id == id) {
                row.own_root_console = true;
            } else if let Some(index) = horizon.iter().position(|r| r.context_id == id) {
                let mut row = horizon.remove(index);
                row.own_root_console = true;
                roster.push(row);
            }
        }
        roster.sort_by_key(|r| r.digit.unwrap_or(usize::MAX));
        let fluid_order: Vec<_> = roster.iter().filter(|r| !r.pinned && !r.own_root_console).map(|r| r.context_id).collect();
        let mut model = Self {
            roster,
            horizon,
            tracks: inputs.tracks.to_vec(),
            guardians: Guardian::summarize(inputs.contexts),
            initial_order: fluid_order.clone(),
            fluid_order,
            sort: Sort::Sticky,
            show_sessions: false,
            filter: String::new(),
            guardian_filter: None,
            filter_editing: false,
            focus: Focus::Roster,
            index: 0,
            board_index: 0,
            horizon_open: false,
            main_cursor: (None, 0, Focus::Roster),
            zoomed: false,
            preview_hidden: false,
            preview_expanded: false,
            board: DashboardBoards::default(),
            generation: 0,
            now: inputs.now_millis,
            pin_target: None,
            pending_confirm: None,
            last_placement: None,
        };
        model.order_roster();
        model.set_asks(inputs.headlines);
        model.follow(inputs.current.map(RowKey::Context));
        model
    }

    pub(crate) fn seed_fluid_order(&mut self, order: &[ContextId]) {
        let selected = self.selected_item().map(RosterItem::key);
        self.retain_fluid_rows(order);
        let mut sticky = order.to_vec();
        retain_order(&mut sticky, &self.fluid_order);
        self.initial_order = sticky.clone();
        self.fluid_order = sticky;
        self.order_roster();
        self.follow(selected);
    }

    /// An activity change can push a recent context past the shared rank's
    /// browsing cutoff. Keep those rows as overflow until dwell expires;
    /// explicit demotion, conclusion or archive still takes effect at once.
    fn retain_fluid_rows(&mut self, order: &[ContextId]) {
        let keep: HashSet<_> = order.iter().copied().collect();
        let (retained, horizon): (Vec<_>, Vec<_>) = std::mem::take(&mut self.horizon).into_iter()
            .partition(|r| !r.concluded && !r.demoted && keep.contains(&r.context_id));
        self.fluid_order.extend(retained.iter().map(|r| r.context_id));
        self.roster.extend(retained);
        self.horizon = horizon;
    }

    pub(crate) fn sticky_order(&self) -> &[ContextId] {
        &self.initial_order
    }

    fn order_roster(&mut self) {
        let place: HashMap<_, _> = self.fluid_order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        self.roster.sort_by_key(|r| {
            if r.own_root_console { (0, 0) }
            else if r.pinned { (1, r.digit.unwrap_or(usize::MAX)) }
            else { (2, place[&r.context_id]) }
        });
    }

    pub fn refreshed(&self, inputs: &PickerInputs<'_>) -> Self {
        let selected = self.selected_item().map(RosterItem::key);
        let mut next = Self::build(inputs);
        next.retain_fluid_rows(&self.initial_order);
        let mut initial = self.initial_order.clone();
        retain_order(&mut initial, &next.fluid_order);
        next.initial_order = initial;
        let mut frozen = self.fluid_order.clone();
        retain_order(&mut frozen, &next.fluid_order);
        next.fluid_order = frozen;
        next.order_roster();
        next.sort = self.sort;
        next.show_sessions = self.show_sessions;
        next.filter.clone_from(&self.filter);
        next.guardian_filter.clone_from(&self.guardian_filter);
        next.filter_editing = self.filter_editing;
        next.focus = self.focus;
        next.index = self.index;
        next.board_index = self.board_index;
        next.horizon_open = self.horizon_open;
        next.main_cursor.clone_from(&self.main_cursor);
        next.zoomed = self.zoomed;
        next.preview_hidden = self.preview_hidden;
        next.preview_expanded = self.preview_expanded;
        next.board.clone_from(&self.board);
        next.generation = self.generation;
        next.pin_target = self.pin_target.clone().filter(|(id, _)| inputs.contexts.iter().any(|c| c.id == *id && !c.archived));
        next.pending_confirm = self.pending_confirm;
        next.last_placement = self.last_placement;
        next.follow(selected);
        next
    }

    pub fn filter_editing(&self) -> bool {
        self.filter_editing
    }

    pub(crate) fn selected_context(&self) -> Option<ContextId> {
        if self.focus != Focus::Roster {
            return None;
        }
        match self.selected_item()? {
            RosterItem::Context(r) => Some(r.context_id),
            RosterItem::Track(r) => Some(r.score_context_id),
            RosterItem::Guardian(_) => None,
        }
    }

    fn selected_item(&self) -> Option<RosterItem<'_>> {
        self.visible_roster().get(self.index).copied()
    }

    fn selected_topic(&self) -> Option<&TopicRow> {
        self.visible_topics().get(self.board_index).copied()
    }

    fn follow(&mut self, target: Option<RowKey>) {
        let rows = self.visible_roster();
        self.index = target.and_then(|key| rows.iter().position(|r| r.key() == key))
            .unwrap_or(self.index.min(rows.len().saturating_sub(1)));
        self.board_index = self.board_index.min(self.visible_topics().len().saturating_sub(1));
    }

    /// The first headline goes on the context row; the guardian includes all asks.
    fn set_asks(&mut self, headlines: &HashMap<ContextId, Vec<AskPreview>>) {
        let selected = self.selected_item().map(RosterItem::key);
        for row in self.roster.iter_mut().chain(&mut self.horizon) {
            row.ask_headline = headlines.get(&row.context_id).and_then(|lines| lines.first().map(|a| a.headline.clone()));
            row.ask_details = headlines.get(&row.context_id).into_iter().flatten().map(|a| a.detail.clone()).collect();
        }
        for g in &mut self.guardians {
            g.asks = g.watched.iter().flat_map(|(id, label)| {
                headlines.get(id).into_iter().flatten().map(|h| (label.clone(), h.headline.clone()))
            }).collect();
        }
        self.guardians.sort_by(|a, b| a.judging.is_none().cmp(&b.judging.is_none())
            .then(b.asks.len().cmp(&a.asks.len())).then(a.name.cmp(&b.name)));
        self.follow(selected);
    }

    pub(crate) fn set_topics(&mut self, result: Result<Vec<TopicRow>, String>) {
        self.board.loaded = true;
        match result {
            Ok(rows) => self.board.topics = rows,
            Err(why) => self.board.status = Some(why),
        }
        self.follow(None);
    }

    pub(crate) fn topics(&self) -> &[TopicRow] {
        &self.board.topics
    }

    pub(crate) fn request_topic_preview(&mut self) -> Option<String> {
        if self.focus != Focus::Boards || self.zoomed || self.preview_hidden {
            return None;
        }
        let id = self.selected_topic()?.id.clone();
        if self.board.posts.contains_key(&id) {
            return None;
        }
        self.board.posts.insert(id.clone(), None);
        Some(id)
    }

    pub(crate) fn set_topic_preview(&mut self, id: &str, result: Result<TopicRead, String>) -> bool {
        let Some(slot) = self.board.posts.get_mut(id) else { return false };
        *slot = Some(result.map(|read| read.posts.into_iter().last().map(|p| Arc::from(p.text))));
        true
    }

    fn folded(&self, row: &Row) -> bool {
        row.session && !row.own_root_console && !row.pinned && !row.running && !row.ask
    }

    fn matches_row(&self, row: &Row) -> bool {
        if let Some(name) = &self.guardian_filter {
            return row.gate.as_ref() == Some(name);
        }
        self.matches_any([row.label.as_str(), &row.performer, &row.context_id.short()]
            .into_iter().chain(row.gate.as_deref()).chain(row.intent.as_deref())
            .chain(row.tail.as_deref()).chain(row.ask_headline.as_deref())
            .chain(row.keywords.iter().map(String::as_str)))
    }

    fn matches_any<'a>(&self, fields: impl IntoIterator<Item = &'a str>) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let needle = self.filter.to_lowercase();
        fields.into_iter().any(|field| field.to_lowercase().contains(&needle))
    }

    fn visible_roster(&self) -> Vec<RosterItem<'_>> {
        if self.horizon_open {
            return self.horizon.iter().filter(|r| self.matches_row(r)).map(RosterItem::Context).collect();
        }
        let unfold = self.show_sessions || !self.filter.is_empty();
        self.roster.iter().filter(|r| (unfold || !self.folded(r)) && self.matches_row(r)).map(RosterItem::Context)
            .chain(self.guardians.iter().filter(|g| {
                self.guardian_filter.as_ref().map_or_else(|| self.matches_any([g.name.as_str()]), |name| *name == g.name)
            }).map(RosterItem::Guardian))
            .chain(self.tracks.iter().filter(|t| self.guardian_filter.is_none() && self.matches_any([t.id.as_str()])).map(RosterItem::Track))
            .collect()
    }

    fn visible_topics(&self) -> Vec<&TopicRow> {
        self.board.topics.iter().filter(|t| {
            self.matches_any([t.title.as_str(), &t.path, &t.id, &t.status].into_iter().chain(t.tags.iter().map(String::as_str)))
        }).collect()
    }

    fn active_index(&mut self) -> (&mut usize, usize) {
        match self.focus {
            Focus::Roster => {
                let total = self.visible_roster().len();
                (&mut self.index, total)
            }
            Focus::Boards => {
                let total = self.visible_topics().len();
                (&mut self.board_index, total)
            }
        }
    }

    fn step(&mut self, delta: isize, wrap: bool) {
        let (at, total) = self.active_index();
        if total > 0 {
            let to = *at as isize + delta;
            *at = if wrap { to.rem_euclid(total as isize) } else { to.clamp(0, total as isize - 1) } as usize;
        }
    }

    fn activate_selection(&mut self) -> Outcome {
        if self.focus == Focus::Boards {
            return self.selected_topic().map_or(Outcome::None, |t| Outcome::OpenTopic(t.id.clone()));
        }
        match self.selected_item() {
            Some(RosterItem::Context(r)) if r.own_root_console => Outcome::SwitchConsole(r.context_id),
            Some(RosterItem::Context(r)) => Outcome::Switch(r.context_id),
            Some(RosterItem::Track(t)) => Outcome::Switch(t.score_context_id),
            Some(RosterItem::Guardian(g)) => {
                // Narrow to the exact gate, not an unrelated substring match.
                self.filter = g.name.clone();
                self.guardian_filter = Some(self.filter.clone());
                self.index = 0;
                self.follow(None);
                Outcome::None
            }
            None => Outcome::None,
        }
    }

    pub fn latched(&mut self) {
        self.pending_confirm = self.last_placement.take();
    }

    fn selected_row(&self) -> Option<&Row> {
        if self.focus != Focus::Roster {
            return None;
        }
        match self.selected_item()? {
            RosterItem::Context(row) => Some(row),
            _ => None,
        }
    }

    fn placement(&mut self, verb: char) -> Outcome {
        let pending = self.pending_confirm.take();
        let Some(row) = self.selected_row() else { return Outcome::None };
        let target = row.context_id;
        let sub = match verb {
            'p' if !row.pinned => "promote",
            'd' => "demote",
            'a' => "archive",
            'Z' if row.paused => "resume",
            'Z' => "pause",
            _ => return Outcome::None,
        };
        let mut argv = vec!["context".into(), sub.into(), target.to_hex()];
        if pending == Some((verb, target)) {
            argv.push("--confirm".into());
            self.last_placement = None;
        } else {
            self.last_placement = Some((verb, target));
        }
        Outcome::Placement { context_id: target, argv }
    }

    fn select_best_filter_match(&mut self, roster: Option<RowKey>, topic: Option<&str>) {
        self.follow(roster);
        if let Some(i) = topic.and_then(|id| self.visible_topics().iter().position(|t| t.id == id)) {
            self.board_index = i;
        }
        if self.filter.is_empty() {
            return;
        }
        let needle = self.filter.to_lowercase();
        let best = |ranked: Vec<u8>| ranked.into_iter().enumerate()
            .filter(|(_, rank)| *rank != 0)
            .max_by_key(|(i, rank)| (*rank, std::cmp::Reverse(*i)))
            .map(|(i, _)| i);
        if let Some(i) = best(self.visible_roster().iter().map(|r| label_match_rank(r.label(), &needle)).collect()) {
            self.index = i;
        }
        if let Some(i) = best(self.visible_topics().iter().map(|t| label_match_rank(&t.title, &needle)).collect()) {
            self.board_index = i;
        }
    }

    fn clear_filter(&mut self) {
        let roster = self.selected_item().map(RosterItem::key);
        let topic = self.selected_topic().map(|t| t.id.clone());
        self.filter.clear();
        self.guardian_filter = None;
        self.select_best_filter_match(roster, topic.as_deref());
    }

    fn handle_filter_key(&mut self, key: KeyEvent) {
        let roster = self.selected_item().map(RosterItem::key);
        let topic = self.selected_topic().map(|t| t.id.clone());
        let chord = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.filter_editing = false;
                self.clear_filter();
            }
            KeyCode::Enter => self.filter_editing = false,
            KeyCode::Backspace if !chord => { self.filter.pop(); }
            KeyCode::Char('u') if ctrl_only => self.filter.clear(),
            KeyCode::Char('w') if ctrl_only => {
                let trimmed = self.filter.trim_end();
                let kept = trimmed.rfind(char::is_whitespace)
                    .map_or(0, |i| i + trimmed[i..].chars().next().map_or(0, char::len_utf8));
                self.filter.truncate(kept);
            }
            KeyCode::Char(c) if !chord => self.filter.push(c),
            _ => return,
        }
        self.select_best_filter_match(roster, topic.as_deref());
    }

    fn sort_next(&mut self) {
        use std::cmp::Reverse;
        let selected = self.selected_item().map(RosterItem::key);
        self.sort = self.sort.next();
        let mut rows: Vec<_> = self.roster.iter().filter(|r| !r.pinned && !r.own_root_console).collect();
        match self.sort {
            Sort::Sticky => self.fluid_order.clone_from(&self.initial_order),
            sort => {
                match sort {
                    Sort::Activity => rows.sort_by_key(|r| r.age_ms),
                    Sort::Running => rows.sort_by_key(|r| (Reverse(r.running), r.age_ms)),
                    Sort::Name => rows.sort_by_cached_key(|r| r.label.to_lowercase()),
                    Sort::Sticky => unreachable!(),
                }
                self.fluid_order = rows.into_iter().map(|r| r.context_id).collect();
            }
        }
        self.order_roster();
        self.follow(selected);
    }

    fn toggle_horizon(&mut self) {
        if self.horizon_open {
            self.horizon_open = false;
            let (id, index, focus) = std::mem::replace(&mut self.main_cursor, (None, 0, Focus::Roster));
            self.index = index;
            self.focus = focus;
            self.follow(id);
        } else {
            self.main_cursor = (self.selected_item().map(RosterItem::key), self.index, self.focus);
            self.horizon_open = true;
            self.focus = Focus::Roster;
            self.index = 0;
            self.follow(None);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::None;
        }
        let chord = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if let Some((target, _)) = self.pin_target.take() {
            if let KeyCode::Char(digit) = key.code
                && digit.is_ascii_digit() && !chord
            {
                self.last_placement = None;
                return Outcome::Placement { context_id: target, argv: vec![
                    "context".into(), "promote".into(), target.to_hex(), "--slot".into(), digit.to_string(),
                ] };
            }
            return Outcome::None;
        }
        if !chord && !self.filter_editing {
            if let KeyCode::Char(v @ ('p' | 'd' | 'Z' | 'a')) = key.code {
                return self.placement(v);
            }
        }
        self.pending_confirm = None;
        if key.code == KeyCode::Esc && self.zoomed {
            self.zoomed = false;
        } else if self.filter_editing {
            self.handle_filter_key(key);
        } else if !chord {
            match key.code {
                KeyCode::Char('q') => return Outcome::Dismiss,
                KeyCode::Esc if !self.filter.is_empty() => self.clear_filter(),
                KeyCode::Esc if self.horizon_open => self.toggle_horizon(),
                KeyCode::Esc => return Outcome::Dismiss,
                KeyCode::Char('/') => {
                    self.clear_filter();
                    self.filter_editing = true;
                }
                KeyCode::Char('h') => self.toggle_horizon(),
                KeyCode::Char('j') | KeyCode::Down => self.step(1, true),
                KeyCode::Char('k') | KeyCode::Up => self.step(-1, true),
                KeyCode::PageDown => self.step(PAGE as isize, false),
                KeyCode::PageUp => self.step(-(PAGE as isize), false),
                KeyCode::Home | KeyCode::Char('g') => *self.active_index().0 = 0,
                KeyCode::End | KeyCode::Char('G') => {
                    let (index, total) = self.active_index();
                    *index = total.saturating_sub(1);
                }
                KeyCode::Tab | KeyCode::BackTab if !self.horizon_open => {
                    self.focus = if self.focus == Focus::Roster { Focus::Boards } else { Focus::Roster };
                }
                KeyCode::Char('z') => self.zoomed = !self.zoomed,
                KeyCode::Char(' ') => {
                    self.preview_expanded = !self.preview_expanded || self.preview_hidden;
                    self.preview_hidden = false;
                }
                KeyCode::Char('v') => self.preview_hidden = !self.preview_hidden,
                KeyCode::Char('s') if !self.horizon_open => self.sort_next(),
                KeyCode::Char('m') if !self.horizon_open => {
                    let selected = self.selected_item().map(RosterItem::key);
                    self.show_sessions = !self.show_sessions;
                    self.follow(selected);
                }
                KeyCode::Char('P') => self.pin_target = self.selected_row().map(|r| (r.context_id, r.label.clone())),
                KeyCode::Char('c') if !self.horizon_open && self.focus == Focus::Roster => {
                    return self.roster.iter().find(|r| r.own_root_console)
                        .map_or(Outcome::ConsoleUnavailable, |r| Outcome::SwitchConsole(r.context_id));
                }
                KeyCode::Char(c) if c.is_ascii_digit() && !self.horizon_open && self.focus == Focus::Roster => {
                    // Keep the prefix and the dashboard on the same digit mapping,
                    // even when a filter or a fold hides the row.
                    let n = c as usize - '0' as usize;
                    if let Some(row) = self.roster.iter().find(|r| r.digit == Some(n)) {
                        return Outcome::Switch(row.context_id);
                    }
                }
                KeyCode::Enter => return self.activate_selection(),
                _ => {}
            }
        }
        Outcome::None
    }
}

fn label_match_rank(label: &str, needle_lower: &str) -> u8 {
    let lower = label.to_lowercase();
    if lower == needle_lower {
        3
    } else if lower.starts_with(needle_lower) {
        2
    } else if lower.contains(needle_lower) {
        1
    } else {
        0
    }
}

/// `4s`, `2m`, `41m`, `3h`, `1d` — the picker's compact idle-age column.
fn format_age(age_ms: u64) -> String {
    let secs = age_ms / 1000;
    let (d, h, m, s) = (secs / 86_400, (secs % 86_400) / 3_600, (secs % 3_600) / 60, secs % 60);
    if d > 0 {
        format!("{d}d")
    } else if h > 0 {
        format!("{h}h")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// A 4-dot pulse glyph (`●○○○` at beat 1, `○●○○` at beat 2).
fn pulse_glyph(beat: u64, beats_per_bar: u64) -> String {
    let lit = (beat.saturating_sub(1)) % beats_per_bar.max(1);
    (0..beats_per_bar).map(|i| if i == lit { '●' } else { '○' }).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use crate::present::Palette;
    use kaijutsu_types::{BlockId, BlockSnapshotBuilder, PrincipalId};

    fn console_roster() -> [ContextInfo; 3] {
        let mut own = promoted("home", 1_000);
        own.is_root_console = true;
        own.performed_by_person = true;
        own.pinned_slot = Some(7);
        let mut other = ctx("neighbor");
        other.is_root_console = true;
        other.performed_by_person = true;
        let mut namesake = promoted("console", 1_000);
        namesake.pinned_slot = Some(0);
        [own, other, namesake]
    }

    fn with_root_inputs(rows: &[ContextInfo; 3], root: Option<ContextId>, build: impl FnOnce(&PickerInputs<'_>) -> PickerModel) -> PickerModel {
        build(&PickerInputs {
            contexts: rows,
            own_root_console_id: root,
            tracks: &[],
            activity: &HashSet::new(),
            asks: &HashSet::new(),
            headlines: &HashMap::new(),
            tails: &PickerTails::new(),
            current: Some(rows[2].id),
            now_millis: 5_000,
        })
    }

    fn built_with_root(rows: &[ContextInfo; 3], root: Option<ContextId>) -> PickerModel {
        with_root_inputs(rows, root, PickerModel::build)
    }

    #[test]
    fn picker_c_reaches_the_own_root_without_changing_numbered_aliases() {
        let rows = console_roster();
        let mut model = built_with_root(&rows, Some(rows[0].id));
        assert_eq!(model.selected_context(), Some(rows[2].id));
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::Switch(rows[2].id));
        assert_eq!(key(&mut model, KeyCode::Char('0')), Outcome::Switch(rows[2].id));
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "console");
        key(&mut model, KeyCode::Enter);
        assert_eq!(model.selected_context(), Some(rows[2].id));
        assert_eq!(key(&mut model, KeyCode::Char('7')), Outcome::Switch(rows[0].id));
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::SwitchConsole(rows[0].id));
    }

    #[test]
    fn picker_c_never_targets_a_namesake_or_other_root_when_own_root_is_unavailable() {
        let rows = console_roster();
        for root in [None, Some(ContextId::new()), Some(rows[2].id)] {
            let mut model = built_with_root(&rows, root);
            assert_eq!(model.selected_context(), Some(rows[2].id));
            assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::ConsoleUnavailable);
            assert_eq!(key(&mut model, KeyCode::Enter), Outcome::Switch(rows[2].id));
        }
    }

    #[test]
    fn refreshed_picker_moves_c_to_the_new_root_without_losing_the_selected_id() {
        let rows = console_roster();
        let mut model = built_with_root(&rows, Some(rows[0].id));
        key(&mut model, KeyCode::Home);
        assert_eq!(model.selected_context(), Some(rows[0].id));
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::SwitchConsole(rows[0].id));

        let mut rotated = rows.clone();
        rotated[0].is_root_console = false;
        let mut model = with_root_inputs(&rotated, Some(rotated[1].id), |inputs| model.refreshed(inputs));
        assert_eq!(model.selected_context(), Some(rows[0].id));
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::Switch(rows[0].id));
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::SwitchConsole(rows[1].id));
        let mut model = with_root_inputs(&rotated, None, |inputs| model.refreshed(inputs));
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::ConsoleUnavailable);
    }

    #[test]
    fn a_live_root_beyond_the_main_rank_has_only_the_console_address() {
        let mut rows = console_roster();
        rows[0].pinned_slot = None;
        rows[0].promoted_at = None;
        rows[0].demoted_at = Some(2_000);
        let mut model = built_with_root(&rows, Some(rows[0].id));
        let root = model.roster.iter().find(|r| r.context_id == rows[0].id).expect("own root row");
        assert_eq!(root.digit, None);
        assert!(!model.horizon.iter().any(|r| r.context_id == rows[0].id));
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::SwitchConsole(rows[0].id));

        let model = with_root_inputs(&rows, None, |inputs| model.refreshed(inputs));
        assert!(!model.roster.iter().any(|r| r.context_id == rows[0].id));
        assert!(model.horizon.iter().any(|r| r.context_id == rows[0].id));
    }

    #[test]
    fn picker_c_is_text_in_filter_and_inactive_in_pin_prompt_or_boards() {
        let rows = console_roster();
        let mut model = built_with_root(&rows, Some(rows[0].id));
        key(&mut model, KeyCode::Char('/'));
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::None);
        assert_eq!(model.filter, "c");
        key(&mut model, KeyCode::Esc);
        key(&mut model, KeyCode::Char('P'));
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::None);
        key(&mut model, KeyCode::Tab);
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::None);
        key(&mut model, KeyCode::BackTab);
        assert_eq!(model.selected_context(), Some(rows[2].id));
    }

    #[test]
    fn picker_draws_only_the_own_root_with_c_and_its_pin() {
        let rows = console_roster();
        let model = built_with_root(&rows, Some(rows[0].id));
        let screen = drawn(&model, Some(rows[2].id), None, 60, 16);
        let roster: Vec<_> = screen.iter().skip(1).take_while(|line| !line.starts_with('─')).collect();
        let row = |label: &str| {
            let matches: Vec<_> = roster.iter().filter_map(|line| line.split_once(label)).collect();
            assert_eq!(matches.len(), 1, "expected one row for {label}: {screen:?}");
            matches[0].0
        };
        let has_c = |marker: &str| marker.split(|c: char| !c.is_alphanumeric()).any(|key| key == "c");
        let own_marker = row("home");
        assert!(own_marker.contains("7◆"), "the explicit pin stays visible: {screen:?}");
        assert!(has_c(own_marker), "the console address stays visible at narrow widths: {screen:?}");
        let other_marker = row("neighbor");
        let ordinary_marker = row("console");
        assert!(!has_c(other_marker), "the other root does not have the console address: {screen:?}");
        assert!(!has_c(ordinary_marker), "the label does not give a row the console address: {screen:?}");
        let col = crate::width::display_width(own_marker);
        assert_eq!(col, crate::width::display_width(ordinary_marker), "the c and numbered aliases share the same body column as the adjacent pin: {screen:?}");
        assert_eq!(col, crate::width::display_width(other_marker), "the unpinned row body aligns too: {screen:?}");
    }

    #[test]
    fn capital_p_captures_a_digit_instead_of_switching_contexts() {
        let context = ctx("draft");
        let target = context.id;
        let mut model = built(&[context], &[], 5_000);
        assert_eq!(key(&mut model, KeyCode::Char('P')), Outcome::None);
        assert_eq!(
            key(&mut model, KeyCode::Char('7')),
            Outcome::Placement {
                context_id: target,
                argv: vec!["context".into(), "promote".into(), target.to_hex(), "--slot".into(), "7".into()],
            },
        );
        key(&mut model, KeyCode::Char('P'));
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert_eq!(key(&mut model, KeyCode::Char('0')), Outcome::Switch(target));
    }

    #[test]
    fn roster_places_pins_before_fluid_then_guardians_then_tracks() {
        let mut zero = promoted("zero", 2_000);
        zero.pinned_slot = Some(0);
        let mut high = promoted("high", 1_000);
        high.pinned_slot = Some(7);
        high.hud.gate_label = Some("luna".into());
        let mut rows = vec![high, zero];
        rows.extend((0..10).map(|i| {
            let mut c = ctx(&format!("fluid-{i}"));
            c.last_activity_at = Some(5_000 - i);
            c
        }));
        let mut playing = track("loop", rows[0].id);
        playing.playing = true;
        let stopped = track("rest", rows[1].id);
        let model = built(&rows, &[playing, stopped], 5_000);
        let markers = |m: &PickerModel| m.visible_roster().into_iter().map(RosterItem::marker).collect::<Vec<_>>();
        assert_eq!(markers(&model), ["0◆", "7◆", "1 ", "2 ", "3 ", "4 ", "5 ", "6 ", "8 ", "9 ", "· ", "· ", "⚖ ", "▮ ", "▯ "]);
        let screen = drawn(&model, None, None, 96, 42).join("\n");
        for marker in ["0◆", "3 ", "· ", "⚖ ", "▮ "] {
            assert!(screen.contains(marker), "{marker}: {screen}");
        }
        let without = built(&rows, &[], 5_000);
        assert_eq!(markers(&without).last().unwrap(), "⚖ ");
        assert!(!drawn(&without, None, None, 96, 42).join("\n").contains("▮ "));
        let mut model = model;
        assert_eq!(key(&mut model, KeyCode::Char('p')), Outcome::None, "p does not move a pin");
    }

    #[test]
    fn guardian_rollup_sorts_and_renders_live_state_spend_and_all_asks() {
        let mut writer = ctx("writer");
        writer.hud.gate_label = Some("luna".into());
        writer.hud.judging_tool = Some("shell".into());
        writer.hud.judging_started_at = Some(2_000);
        writer.hud.bump_streak = 2;
        writer.hud.bump_limit = 3;
        writer.side_costs = vec![("judge".into(), priced(20_000)), ("other".into(), priced(1_000_000))];
        let mut second = ctx("second");
        second.hud.gate_label = Some("luna".into());
        second.side_costs = vec![("guardian".into(), priced(30_000))];
        let mut waiting = ctx("worker");
        waiting.hud.gate_label = Some("reviewer".into());
        let mut quiet = ctx("quiet");
        quiet.hud.gate_label = Some("alpha".into());
        let unrelated = ctx("luna-not-watched");
        let mut model = built(&[writer.clone(), second, waiting.clone(), quiet, unrelated], &[], 5_000);
        let ask = |headline: &str| AskPreview { headline: headline.into(), detail: headline.into() };
        model.set_asks(&HashMap::from([
            (writer.id, vec![ask("approve export"), ask("approve write")]),
            (waiting.id, vec![ask("approve publish")]),
        ]));
        assert_eq!(model.guardians.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["luna", "reviewer", "alpha"]);
        assert_eq!(model.guardians[0].cost.unwrap().micros, 50_000);
        assert_eq!(model.guardians[1].state(5_000), "watching");
        key(&mut model, KeyCode::End);
        key(&mut model, KeyCode::Up);
        key(&mut model, KeyCode::Up);
        key(&mut model, KeyCode::Char(' '));
        let screen = drawn(&model, None, None, 120, 30).join("\n");
        for text in ["judging writer (shell · 3s)", "2 watched · 2 open asks · bump 2/3 · $0.05", "contexts: second, writer", "writer: approve export", "writer: approve write"] {
            assert!(screen.contains(text), "{text}: {screen}");
        }
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::None);
        assert_eq!(model.filter, "luna");
        assert_eq!(model.visible_roster().iter().filter(|r| matches!(r, RosterItem::Context(_))).count(), 2);
        assert!(!model.visible_roster().iter().any(|r| r.label() == "luna-not-watched"));
    }

    #[test]
    fn a_refresh_updates_contexts_without_reordering_and_only_s_sorts() {
        let mut a = ctx("zulu");
        let mut b = ctx("beta");
        let mut c = ctx("alpha");
        a.last_activity_at = Some(3_000);
        b.last_activity_at = Some(2_000);
        let mut model = built(&[a.clone(), b.clone()], &[], 5_000);
        let labels = |m: &PickerModel| m.roster.iter().map(|r| r.label.clone()).collect::<Vec<_>>();
        key(&mut model, KeyCode::Down);
        a.hud.turn_in_flight = true;
        b.last_activity_at = Some(4_900);
        c.last_activity_at = Some(4_800);
        model = refresh(&model, &[a, b.clone(), c], &[], 5_000);
        assert_eq!(labels(&model), ["zulu", "beta", "alpha"]);
        assert!(model.roster[0].running);
        assert_eq!(model.roster[1].age_ms, 100);
        assert_eq!(model.index, 1);
        for (sort, order) in [
            (Sort::Activity, ["beta", "alpha", "zulu"]), (Sort::Running, ["zulu", "beta", "alpha"]),
            (Sort::Name, ["alpha", "beta", "zulu"]), (Sort::Sticky, ["zulu", "beta", "alpha"]),
        ] {
            key(&mut model, KeyCode::Char('s'));
            assert_eq!(model.sort, sort);
            assert_eq!(labels(&model), order);
            assert_eq!(model.selected_context(), Some(b.id));
            assert!(drawn(&model, None, None, 96, 16)[0].contains(sort.label()));
        }
    }

    #[test]
    fn activity_cutoff_does_not_evict_a_fluid_row_while_open() {
        let contexts: Vec<_> = (0..10).map(|n| ctx(&format!("fluid-{n}"))).collect();
        let model = built(&contexts, &[], 5_000);
        let mut arrival = ctx("arrival");
        arrival.last_activity_at = Some(4_000);
        let id = arrival.id;
        let old = model.fluid_order.clone();
        let next = refresh(&model, &contexts.into_iter().chain([arrival]).collect::<Vec<_>>(), &[], 5_000);
        assert_eq!(&next.fluid_order[..10], old);
        assert_eq!(next.fluid_order[10], id);
        assert_eq!(next.roster.iter().filter(|r| r.digit.is_none()).count(), 1);
    }

    #[test]
    fn mirror_folding_keeps_pinned_asking_and_running_sessions_and_unfolds_for_search() {
        let mut mcp = ctx("mirror");
        mcp.is_mcp_session = true;
        let hidden = ctx("handoff/hidden");
        let mut pinned = promoted("score-pinned", 1_000);
        pinned.pinned_slot = Some(2);
        let asking = ctx("handoff/asking");
        let mut running = ctx("score-running");
        running.hud.turn_in_flight = true;
        let asks = HashSet::from([asking.id]);
        let mut model = built_with(&[mcp, hidden, pinned, asking, running], &[], None, &asks, 5_000);
        let labels = |m: &PickerModel| m.visible_roster().iter().map(|r| r.label().to_string()).collect::<Vec<_>>();
        let visible = labels(&model);
        assert_eq!(visible.len(), 3);
        for label in ["score-pinned", "handoff/asking", "score-running"] {
            assert!(visible.iter().any(|s| s == label));
        }
        assert!(drawn(&model, None, None, 85, 16)[0].contains("m +2 sessions"));
        key(&mut model, KeyCode::Char('m'));
        assert_eq!(labels(&model).len(), 5);
        key(&mut model, KeyCode::Char('m'));
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "hidden");
        assert_eq!(labels(&model), ["handoff/hidden"]);
    }

    #[test]
    fn board_focus_and_filter_are_independent_of_the_roster_cursor() {
        let mut model = built(&[promoted("desk", 1_000), ctx("review roster")], &[], 5_000);
        let mut resolved = topic("roster-notes", "Roster proposal");
        resolved.status = "resolved".into();
        model.set_topics(Ok(vec![topic("plan", "Next plan"), resolved]));
        key(&mut model, KeyCode::Tab);
        assert_eq!(model.focus, Focus::Boards);
        key(&mut model, KeyCode::Down);
        assert_eq!(model.selected_topic().unwrap().id, "roster-notes");
        key(&mut model, KeyCode::BackTab);
        assert_eq!(model.selected_row().unwrap().label, "desk");
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "roster");
        key(&mut model, KeyCode::Enter);
        assert_eq!(model.selected_row().unwrap().label, "review roster");
        let screen = drawn(&model, None, None, 96, 18).join("\n");
        assert!(screen.contains("Boards · 1 recent (0 open)"), "{screen}");
        assert!(screen.contains("✓") && !screen.contains("Next plan"), "{screen}");
        key(&mut model, KeyCode::Tab);
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::OpenTopic("roster-notes".into()));
    }

    #[test]
    fn the_zoomed_filter_footer_only_offers_escape_to_restore() {
        let mut model = built(&[], &[], 0);
        key(&mut model, KeyCode::Char('z'));
        key(&mut model, KeyCode::Char('/'));
        let screen = drawn(&model, None, None, 96, 16);
        assert!(screen[15].contains("Esc restore"), "{screen:?}");
        assert!(!screen[15].contains("z restore"), "{screen:?}");
        key(&mut model, KeyCode::Char('z'));
        assert_eq!(model.filter, "z");
        assert!(model.zoomed);
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(!model.zoomed && model.filter_editing() && model.filter == "z");
    }

    #[test]
    fn zoom_restores_before_filter_or_horizon_and_preview_can_expand_or_hide() {
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "go");
        key(&mut model, KeyCode::Enter);
        key(&mut model, KeyCode::Char('z'));
        assert!(drawn(&model, None, None, 96, 18)[0].contains("Horizon · zoomed"));
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(!model.zoomed && model.horizon_open && model.filter == "go");
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(model.horizon_open && model.filter.is_empty());
        key(&mut model, KeyCode::Esc);
        key(&mut model, KeyCode::Tab);
        key(&mut model, KeyCode::Char('z'));
        let screen = drawn(&model, None, None, 96, 20);
        assert!(screen[0].starts_with("Boards · zoomed"));
        assert!(!screen.iter().any(|l| l.starts_with("Roster") || l.starts_with('─')));
        assert!(screen[19].contains("z restore · Esc restore"));
        key(&mut model, KeyCode::Char('z'));
        let count_rules = |m: &PickerModel| drawn(m, None, None, 96, 24).iter().filter(|l| l.starts_with('─')).count();
        assert_eq!(count_rules(&model), 2);
        key(&mut model, KeyCode::Char('v'));
        assert_eq!(count_rules(&model), 1);
        key(&mut model, KeyCode::Char(' '));
        assert!(model.preview_expanded);
        assert_eq!(count_rules(&model), 2);
        key(&mut model, KeyCode::Char(' '));
        assert!(!model.preview_expanded);
    }

    #[test]
    fn the_preview_reads_context_metadata_and_multiline_tail_then_track_coordinates() {
        let mut ctx = ctx("draft");
        ctx.model = "router/model-one".into();
        ctx.hud.model_effort = Some("high".into());
        ctx.hud.gate_label = Some("luna".into());
        ctx.hud.vibe = Some("🌊".into());
        ctx.hud.held_refusal = true;
        ctx.paused_at = Some(1_000);
        ctx.cwd = Some("/work/draft".into());
        ctx.keywords = vec!["review".into()];
        ctx.context_used_tokens = Some(1_000);
        ctx.context_window = Some(5_000);
        ctx.cost = Some(priced(40_000));
        ctx.side_costs = vec![("guardian".into(), priced(10_000))];
        ctx.top_block_preview = Some("check the draft".into());
        let mut tails = PickerTails::new();
        tails.observe(&ServerEvent::BlockInserted { context_id: ctx.id, block: Box::new(block(
            BlockKind::Text, Role::Model, "first\nsecond\nthird",
        )) }, 5_000);
        let tracks = [track("loop", ctx.id)];
        let mut model = PickerModel::build(&PickerInputs {
            contexts: std::slice::from_ref(&ctx), own_root_console_id: None, tracks: &tracks, activity: &HashSet::new(), asks: &HashSet::new(),
            headlines: &HashMap::new(), tails: &tails, current: Some(ctx.id), now_millis: 5_000,
        });
        let screen = |m: &PickerModel| drawn_with_detail(m, Some(ctx.id), Some(&ctx), None, 120, 24).join("\n");
        let compact = screen(&model);
        for text in ["paused · held · model-one (hi)", "⚖ luna", "1.0/5.0k", "$0.040 · guardian $0.010", "intent: check the draft", "cwd: /work/draft · tags: review", "latest: ✦ first"] {
            assert!(compact.contains(text), "{text}: {compact}");
        }
        assert!(!compact.contains("third"));
        key(&mut model, KeyCode::Char(' '));
        let expanded = screen(&model);
        assert!(expanded.contains("latest: first\n  second\n  third"), "{expanded}");
        key(&mut model, KeyCode::End);
        let track = screen(&model);
        assert!(track.contains("Track loop · stopped · 120 bpm · 1.1 ●○○○"), "{track}");
        assert!(track.contains("score: draft"), "{track}");
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::Switch(ctx.id));
    }

    #[test]
    fn a_board_preview_is_cached_when_the_cursor_moves_and_survives_refresh() {
        let mut model = built(&[], &[], 5_000);
        let id = "1234abcd";
        model.set_topics(Ok(vec![topic(id, "Draft review"), topic("1234efab", "Other review")]));
        key(&mut model, KeyCode::Tab);
        assert_eq!(model.request_topic_preview().as_deref(), Some(id));
        assert_eq!(model.request_topic_preview(), None, "the read is already in flight");
        assert!(drawn(&model, None, None, 90, 20).join("\n").contains("loading…"));
        key(&mut model, KeyCode::Down);
        assert_eq!(model.request_topic_preview().as_deref(), Some("1234efab"));
        assert!(model.set_topic_preview(id, Ok(TopicRead {
            document_id: id.into(), short_id: id.into(), board_id: "notes".into(), slug: "draft".into(),
            title: "Draft review".into(), status: "open".into(), locked: false, tags: vec![], post_count: 1,
            posts: vec![kaijutsu_present::board::PostRow {
                number: 1, block_id: "post-1".into(), author: "writer".into(), author_id: "writer-id".into(),
                created_at: 1, status: "done".into(), excluded: false, parent_number: None,
                text: "First line\nSecond line".into(),
            }],
        })));
        let mut model = refresh(&model, &[], &[], 5_500);
        key(&mut model, KeyCode::Up);
        assert_eq!(model.request_topic_preview(), None, "return to an already read topic");
        let screen = drawn(&model, None, None, 96, 20).join("\n");
        for text in ["writer/notes · 1234abcd · open · 1p · 2m ago", "tags: review", "First line\n  Second line", "Topic 1/2:"] {
            assert!(screen.contains(text), "{text}: {screen}");
        }
    }

    fn priced(micros: u64) -> ContextCost {
        ContextCost { micros, priced_calls: 1, unpriced_calls: 0 }
    }

    fn topic(id: &str, title: &str) -> TopicRow {
        TopicRow {
            id: id.into(), document_id: id.into(), board_id: "notes".into(), board: "writer/notes".into(),
            slug: id.into(), path: format!("writer/notes/{id}"), title: title.into(), status: "open".into(),
            locked: false, tags: vec!["review".into()], post_count: 1, last_post_at: 1, age: "2m".into(),
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A live, never-promoted context row for tests across the crate.
    pub(crate) fn ctx(label: &str) -> ContextInfo {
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
            last_activity_at: Some(1_000),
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

    /// A picker over `contexts` and `tracks` with nothing running, asked, or
    /// active, and no context on screen.
    fn built(contexts: &[ContextInfo], tracks: &[TrackRow], now_millis: u64) -> PickerModel {
        built_with(contexts, tracks, None, &HashSet::new(), now_millis)
    }

    fn built_with(
        contexts: &[ContextInfo],
        tracks: &[TrackRow],
        current: Option<ContextId>,
        asks: &HashSet<ContextId>,
        now_millis: u64,
    ) -> PickerModel {
        PickerModel::build(&PickerInputs {
            contexts,
            own_root_console_id: None,
            tracks,
            activity: &HashSet::new(),
            asks,
            headlines: &HashMap::new(),
            tails: &PickerTails::new(),
            current,
            now_millis,
        })
    }

    fn refresh(model: &PickerModel, contexts: &[ContextInfo], tracks: &[TrackRow], now_millis: u64) -> PickerModel {
        model.refreshed(&PickerInputs {
            contexts,
            own_root_console_id: None,
            tracks,
            activity: &HashSet::new(),
            asks: &HashSet::new(),
            headlines: &HashMap::new(),
            tails: &PickerTails::new(),
            current: None,
            now_millis,
        })
    }

    fn promoted(label: &str, at: u64) -> ContextInfo {
        let mut c = ctx(label);
        c.promoted_at = Some(at);
        c
    }

    fn key(model: &mut PickerModel, code: KeyCode) -> Outcome {
        model.handle_key(press(code))
    }

    fn typed(model: &mut PickerModel, text: &str) {
        for c in text.chars() {
            key(model, KeyCode::Char(c));
        }
    }

    fn track(id: &str, score: ContextId) -> TrackRow {
        TrackRow { id: id.into(), score_context_id: score, playing: false, bpm: Some(120), bar: 1, beat: 1 }
    }

    /// The model drawn full-screen onto a `width` × `height` test terminal,
    /// one trimmed string per row.
    fn drawn(model: &PickerModel, current: Option<ContextId>, notice: Option<&str>, width: u16, height: u16) -> Vec<String> {
        drawn_with_detail(model, current, None, notice, width, height)
    }

    fn drawn_with_detail(model: &PickerModel, current: Option<ContextId>, detail: Option<&ContextInfo>, notice: Option<&str>, width: u16, height: u16) -> Vec<String> {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let palette = Palette::builtin();
        terminal.draw(|f| draw_fullscreen(f, model, current, detail, notice, false, &palette)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn legacy_promoted_and_recent_contexts_share_the_roster_above_the_horizon() {
        let mut promoted = ctx("kaijutsu");
        promoted.promoted_at = Some(1_000);
        let auto = ctx("kaish");
        let mut overflow: Vec<ContextInfo> = (0..11)
            .map(|i| {
                let mut c = ctx(&format!("auto-{i}"));
                c.last_activity_at = Some(2_000 + i as u64);
                c
            })
            .collect();
        let contexts: Vec<ContextInfo> =
            std::iter::once(promoted.clone()).chain(std::iter::once(auto.clone())).chain(overflow.drain(..)).collect();

        let model = built(&contexts, &[], 5_000);
        assert_eq!(model.roster.len(), 11);
        assert_eq!(model.roster[0].context_id, promoted.id);
        assert_eq!(model.roster[0].digit, Some(0));
        assert!(!model.roster[0].pinned, "a legacy promotion is not an explicit pin");
        assert_eq!(model.horizon.len(), 2, "auto (11+1) minus RECENT's 10 seats spills 2 to the horizon");
    }

    #[test]
    fn fluid_digits_stop_at_ten() {
        let mut contexts = vec![promoted("a0", 2_000), promoted("a1", 1_000)];
        contexts.extend((0..9).map(|i| {
            let mut c = ctx(&format!("r{i}"));
            c.last_activity_at = Some(3_000 + i as u64);
            c
        }));
        let model = built(&contexts, &[], 5_000);
        let digits: Vec<Option<usize>> = model.roster.iter().map(|r| r.digit).collect();
        let want: Vec<Option<usize>> = (0..10).map(Some).chain(std::iter::once(None)).collect();
        assert_eq!(digits, want, "0-9 over ACTIVE then RECENT; the eleventh row has none");
        assert!(model.horizon.iter().all(|r| r.digit.is_none()));
    }

    #[test]
    fn sparse_pins_and_recent_rows_use_their_actual_digits() {
        let mut pin = promoted("pinned", 1_000);
        pin.pinned_slot = Some(7);
        let recent = ctx("review");
        let mut model = built(&[pin.clone(), recent.clone()], &[], 5_000);
        assert_eq!(model.roster[0].digit, Some(7));
        assert_eq!(model.roster[1].digit, Some(0));
        assert_eq!(key(&mut model, KeyCode::Char('7')), Outcome::Switch(pin.id));
        assert_eq!(key(&mut model, KeyCode::Char('0')), Outcome::Switch(recent.id));
        assert_eq!(key(&mut model, KeyCode::Char('1')), Outcome::None);
    }

    #[test]
    fn a_digit_in_recent_switches_to_that_seat() {
        let a = promoted("a", 1_000);
        let r = ctx("r");
        let mut model = built(&[a.clone(), r.clone()], &[], 5_000);
        assert_eq!(model.roster[1].digit, Some(1));
        assert_eq!(key(&mut model, KeyCode::Char('0')), Outcome::Switch(a.id));
        assert_eq!(key(&mut model, KeyCode::Char('1')), Outcome::Switch(r.id));
        assert_eq!(key(&mut model, KeyCode::Char('2')), Outcome::None, "an empty seat resolves to nothing");
    }

    #[test]
    fn a_digit_in_recent_addresses_the_seat_even_when_the_filter_hides_it() {
        let a = promoted("alpha", 1_000);
        let r = ctx("beta");
        let mut model = built(&[a.clone(), r.clone()], &[], 5_000);
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "alpha");
        key(&mut model, KeyCode::Enter);
        assert_eq!(model.visible_roster().len(), 1);
        assert_eq!(key(&mut model, KeyCode::Char('1')), Outcome::Switch(r.id));
    }

    #[test]
    fn digits_do_nothing_in_the_horizon() {
        let mut c = ctx("gone");
        c.demoted_at = Some(9_000);
        let mut model = built(&[promoted("a", 1_000), c], &[], 5_000);
        key(&mut model, KeyCode::Char('h'));
        assert_eq!(key(&mut model, KeyCode::Char('0')), Outcome::None);
    }

    #[test]
    fn the_filter_narrows_visible_rows_without_touching_digit_addressing() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut b = ctx("kaish");
        b.promoted_at = Some(2_000);
        let contexts = vec![a.clone(), b.clone()];
        let mut model = built(&contexts, &[], 0);

        model.filter = "kai".to_string();
        assert_eq!(model.visible_roster().len(), 2, "both labels contain 'kai'");
        model.filter = "kaish".to_string();
        assert_eq!(model.visible_roster().len(), 1);
        assert!(matches!(model.visible_roster()[0], RosterItem::Context(r) if r.context_id == b.id));

        // A digit still resolves the original seat even though the filter
        // would hide it — digits address seats, not the filtered view.
        assert_eq!(model.handle_key(press(KeyCode::Char('0'))), Outcome::Switch(a.id));
    }



    /// Three contexts and their track in one list.
    fn four_rows() -> (PickerModel, [ContextId; 3]) {
        let a = promoted("a", 2_000);
        let b = promoted("b", 1_000);
        let r = ctx("r");
        let t = track("t", r.id);
        let ids = [a.id, b.id, r.id];
        (built(&[a, b, r], &[t], 5_000), ids)
    }

    #[test]
    fn j_and_k_walk_one_list_and_wrap_between_contexts_and_tracks() {
        let (mut model, _) = four_rows();
        let walk: Vec<_> = (0..4).map(|_| {
            let label = model.selected_item().unwrap().label().to_string();
            key(&mut model, KeyCode::Char('j'));
            label
        }).collect();
        assert_eq!(walk, ["b", "a", "r", "t"]);
        assert_eq!(model.index, 0);
        key(&mut model, KeyCode::Up);
        assert!(matches!(model.selected_item(), Some(RosterItem::Track(t)) if t.id == "t"));
        key(&mut model, KeyCode::Char('k'));
        assert_eq!(model.selected_item().unwrap().label(), "r");
        key(&mut model, KeyCode::Down);
        assert_eq!(model.selected_item().unwrap().label(), "t");
    }

    #[test]
    fn paging_moves_ten_rows_and_clamps() {
        let mut contexts: Vec<ContextInfo> = (0..10).map(|i| promoted(&format!("p{i}"), 1_000 + i)).collect();
        contexts.extend((0..5).map(|i| ctx(&format!("r{i}"))));
        let mut model = built(&contexts, &[track("t", contexts[0].id)], 5_000);
        let total = model.visible_roster().len();
        assert_eq!(total, 10 + 5 + 1);
        key(&mut model, KeyCode::PageDown);
        assert_eq!(model.index, 10);
        key(&mut model, KeyCode::PageDown);
        assert_eq!(model.index, total - 1, "PageDown clamps at the end");
        key(&mut model, KeyCode::PageUp);
        assert_eq!(model.index, total - 11);
        key(&mut model, KeyCode::PageUp);
        key(&mut model, KeyCode::PageUp);
        assert_eq!(model.index, 0, "PageUp clamps at the start");
    }

    #[test]
    fn home_g_and_end_capital_g_jump_across_sections() {
        let (mut model, _) = four_rows();
        key(&mut model, KeyCode::End);
        assert_eq!(model.index, 3);
        key(&mut model, KeyCode::Home);
        assert_eq!(model.index, 0);
        key(&mut model, KeyCode::Char('G'));
        assert_eq!(model.index, 3);
        key(&mut model, KeyCode::Char('g'));
        assert_eq!(model.index, 0);
    }

    #[test]
    fn navigation_skips_empty_sections() {
        let a = promoted("a", 1_000);
        let t = track("t", a.id);
        let mut model = built(&[a], &[t], 5_000);
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(model.index, 1, "the track follows the only context");
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(model.index, 0);
    }

    #[test]
    fn the_horizon_wraps_within_itself_and_pages_and_jumps() {
        let mut contexts: Vec<ContextInfo> = (0..24).map(|i| ctx(&format!("old-{i}"))).collect();
        for (i, c) in contexts.iter_mut().enumerate() {
            c.created_at = 10 + i as u64;
            c.last_activity_at = Some(10 + i as u64);
        }
        let mut model = built(&contexts, &[], 5_000);
        let n = model.horizon.len();
        assert!(n > 11, "fixture must overflow RECENT by enough to page: {n}");
        key(&mut model, KeyCode::Char('h'));
        key(&mut model, KeyCode::Char('k'));
        assert_eq!(model.index, n - 1, "k from the top wraps to the bottom");
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(model.index, 0);
        key(&mut model, KeyCode::PageDown);
        assert_eq!(model.index, 10);
        key(&mut model, KeyCode::PageDown);
        key(&mut model, KeyCode::PageDown);
        assert_eq!(model.index, n - 1, "PageDown clamps");
        key(&mut model, KeyCode::Home);
        assert_eq!(model.index, 0);
        key(&mut model, KeyCode::PageUp);
        assert_eq!(model.index, 0, "PageUp clamps");
        key(&mut model, KeyCode::Char('G'));
        assert_eq!(model.index, n - 1);
        key(&mut model, KeyCode::Char('g'));
        assert_eq!(model.index, 0);
        assert!(model.horizon_open);
    }

    #[test]
    fn a_fresh_picker_puts_the_cursor_on_the_context_on_screen() {
        let a = promoted("a", 2_000);
        let r = ctx("r");
        let model = built_with(&[a.clone(), r.clone()], &[], Some(r.id), &HashSet::new(), 5_000);
        assert_eq!(model.selected_context(), Some(r.id));
        let on_a = built_with(&[a.clone(), r], &[], Some(a.id), &HashSet::new(), 5_000);
        assert_eq!(on_a.selected_context(), Some(a.id));
    }

    #[test]
    fn a_fresh_picker_never_strands_the_cursor_on_an_empty_section() {
        let r = ctx("r");
        let model = built(std::slice::from_ref(&r), &[], 5_000);
        assert_eq!(model.index, 0);
        assert_eq!(model.selected_context(), Some(r.id));

        let t = track("t", ContextId::new());
        let tracks_only = built(&[], &[t], 0);
        assert_eq!(tracks_only.index, 0);
        assert!(tracks_only.selected_context().is_some());

        let mut gone = ctx("gone");
        gone.demoted_at = Some(9_000);
        let off_screen = built_with(std::slice::from_ref(&r), &[], Some(gone.id), &HashSet::new(), 5_000);
        assert_eq!(off_screen.selected_context(), Some(r.id), "a current context outside ACTIVE/RECENT falls back");
    }

    #[test]
    fn esc_dismisses_at_the_top_level() {
        let mut model = built(&[], &[], 0);
        assert_eq!(model.handle_key(press(KeyCode::Esc)), Outcome::Dismiss);
    }

    #[test]
    fn slash_enters_filter_editing_and_esc_there_only_clears_the_filter() {
        let mut model = built(&[], &[], 0);
        model.handle_key(press(KeyCode::Char('/')));
        model.handle_key(press(KeyCode::Char('x')));
        assert_eq!(model.filter, "x");
        assert_eq!(model.handle_key(press(KeyCode::Esc)), Outcome::None);
        assert_eq!(model.filter, "", "filter-editing Esc clears rather than dismissing");
    }

    #[test]
    fn h_opens_the_horizon_as_a_filtered_list() {
        let mut c = ctx("gone");
        c.demoted_at = Some(9_000);
        let mut model = built(&[c.clone()], &[], 0);
        assert_eq!(model.horizon.len(), 1);
        model.handle_key(press(KeyCode::Char('h')));
        assert!(model.horizon_open);
        assert_eq!(model.handle_key(press(KeyCode::Enter)), Outcome::Switch(c.id));
    }

    #[test]
    fn promote_targets_the_row_not_the_attached_context() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = None;
        let mut model = built(std::slice::from_ref(&a), &[], 0);
        // A never-promoted context lives in RECENT, where the cursor starts
        // with ACTIVE empty.
        let outcome = model.handle_key(press(KeyCode::Char('p')));
        assert_eq!(
            outcome,
            Outcome::Placement { context_id: a.id, argv: vec!["context".into(), "promote".into(), a.id.to_hex()] }
        );
    }

    /// `Ctrl+A` reaches the open picker as `a` with CONTROL held. It is not
    /// the archive verb, and `Ctrl+A Ctrl+A` must never confirm the latch.
    #[test]
    fn a_ctrl_chord_is_never_a_placement_verb() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 0);
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), crossterm::event::KeyModifiers::CONTROL);
        assert_eq!(model.handle_key(ctrl_a), Outcome::None);
        assert_eq!(model.handle_key(ctrl_a), Outcome::None);
        // A pending latch does not survive one either.
        assert!(matches!(model.handle_key(press(KeyCode::Char('a'))), Outcome::Placement { .. }));
        model.latched();
        assert_eq!(model.pending_confirm, Some(('a', a.id)));
        assert_eq!(model.handle_key(ctrl_a), Outcome::None);
        assert_eq!(model.pending_confirm, None);
    }

    #[test]
    fn a_second_press_of_the_same_verb_on_the_same_row_confirms_a_latch() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 0);
        let first = model.handle_key(press(KeyCode::Char('a')));
        assert_eq!(first, Outcome::Placement { context_id: a.id, argv: vec!["context".into(), "archive".into(), a.id.to_hex()] });
        model.latched();
        let second = model.handle_key(press(KeyCode::Char('a')));
        assert_eq!(
            second,
            Outcome::Placement {
                context_id: a.id,
                argv: vec!["context".into(), "archive".into(), a.id.to_hex(), "--confirm".into()]
            }
        );
    }

    /// `d` on a promoted row runs a demote step, and so does the next one:
    /// only a press that came back latched waits for a confirm. A repeat
    /// after a step that ran must not confirm the step that archives.
    #[test]
    fn a_repeat_after_a_step_that_ran_does_not_confirm() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 0);
        let demote = Outcome::Placement { context_id: a.id, argv: vec!["context".into(), "demote".into(), a.id.to_hex()] };
        assert_eq!(model.handle_key(press(KeyCode::Char('d'))), demote);
        assert_eq!(model.handle_key(press(KeyCode::Char('d'))), demote);
        assert_eq!(model.pending_confirm, None);
    }

    #[test]
    fn moving_the_selection_clears_a_pending_confirm() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut b = ctx("kaish");
        b.promoted_at = Some(2_000);
        let mut model = built(&[a.clone(), b.clone()], &[], 0);
        model.handle_key(press(KeyCode::Char('d')));
        model.latched(); // pending confirm on a (index 0)
        model.handle_key(press(KeyCode::Char('j'))); // moves to b (index 1), clears it
        let outcome = model.handle_key(press(KeyCode::Char('d')));
        assert_eq!(
            outcome,
            Outcome::Placement { context_id: b.id, argv: vec!["context".into(), "demote".into(), b.id.to_hex()] },
            "a fresh first press on the NEW selection never carries --confirm"
        );
    }

    #[test]
    fn capital_z_toggles_pause_by_the_rows_own_flag() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        a.paused_at = Some(1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 0);
        let outcome = model.handle_key(press(KeyCode::Char('Z')));
        assert_eq!(
            outcome,
            Outcome::Placement { context_id: a.id, argv: vec!["context".into(), "resume".into(), a.id.to_hex()] },
            "an already-paused row resumes"
        );
    }

    fn block(kind: BlockKind, role: Role, content: &str) -> BlockSnapshot {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        BlockSnapshotBuilder::new(id, kind).role(role).content(content).build()
    }

    #[test]
    fn the_tail_buffer_keeps_only_the_newest_line() {
        let mut tails = PickerTails::new();
        let ctx_id = ContextId::new();
        let b1 = block(BlockKind::Text, Role::User, "first");
        let b2 = block(BlockKind::ToolCall, Role::Model, "second");
        tails.observe(&ServerEvent::BlockInserted { context_id: ctx_id, block: Box::new(b1) }, 0);
        assert_eq!(tails.last(ctx_id), Some("❯ first"));
        tails.observe(&ServerEvent::BlockInserted { context_id: ctx_id, block: Box::new(b2) }, 100);
        assert!(tails.last(ctx_id).unwrap().starts_with('▸'), "got {:?}", tails.last(ctx_id));
    }

    #[test]
    fn chatter_expires_after_the_window_but_the_line_survives() {
        let mut tails = PickerTails::new();
        let ctx_id = ContextId::new();
        tails.observe(&ServerEvent::BlockInserted { context_id: ctx_id, block: Box::new(block(BlockKind::Text, Role::User, "hi")) }, 1_000);
        assert!(tails.chatter(ctx_id, 1_000, CHATTER_WINDOW_MS));
        assert!(tails.chatter(ctx_id, 1_000 + CHATTER_WINDOW_MS, CHATTER_WINDOW_MS));
        assert!(!tails.chatter(ctx_id, 1_000 + CHATTER_WINDOW_MS + 1, CHATTER_WINDOW_MS));
        assert_eq!(tails.last(ctx_id), Some("❯ hi"), "the line itself never expires");
    }

    #[test]
    fn bar_beat_derives_from_the_tick_and_beats_per_bar() {
        assert_eq!(bar_beat(0, 4), (1, 1));
        assert_eq!(bar_beat(66, 4), (17, 3));
        assert_eq!(bar_beat(-5, 4), (1, 1), "a negative tick clamps rather than panicking");
    }

    #[test]
    fn the_pulse_glyph_lights_the_current_beats_dot() {
        assert_eq!(pulse_glyph(1, 4), "●○○○");
        assert_eq!(pulse_glyph(3, 4), "○○●○");
    }

    #[test]
    fn next_onset_is_the_fractional_beat_away_scaled_by_tempo() {
        let t0 = Instant::now();
        // 2 beats/sec (500ms/beat), halfway through the current beat: the
        // next onset is 0.5 beats away = 250ms.
        let onset = next_onset(0.5, 2.0, t0);
        assert_eq!(onset.duration_since(t0), Duration::from_millis(250));
    }

    #[test]
    fn next_onset_from_exactly_on_the_beat_is_a_full_period_away() {
        let t0 = Instant::now();
        let onset = next_onset(4.0, 2.0, t0);
        assert_eq!(onset.duration_since(t0), Duration::from_millis(500));
    }

    #[test]
    fn rearm_advances_from_the_scheduled_instant_never_the_wake_instant() {
        let t0 = Instant::now();
        let scheduled = t0 + Duration::from_millis(250);
        // The caller "wakes late" at scheduled + 80ms of jitter; rearm must
        // still land at scheduled + period, not late_wake + period.
        let late_wake = scheduled + Duration::from_millis(80);
        let next = rearm(scheduled, 2.0);
        assert_eq!(next, scheduled + Duration::from_millis(500));
        assert!(next < late_wake + Duration::from_millis(500), "sanity: rearm did not anchor on the late wake");
    }


    #[test]
    fn the_screen_has_no_border_glyphs_and_ends_with_the_key_line() {
        let model = built(&[promoted("kaijutsu", 1_000)], &[], 0);
        let screen = drawn(&model, None, None, 150, 14);
        for text in &screen {
            for glyph in ['│', '╭', '╮', '╰', '╯', '┌', '└'] {
                assert!(!text.contains(glyph), "{text:?} carries {glyph}");
            }
        }
        let last = screen.last().unwrap();
        assert!(last.contains("q/Esc close"), "got {last:?}");
        assert!(screen[12].starts_with("Row 1/1:"), "{screen:?}");
    }

    #[test]
    fn the_screen_shows_a_fluid_row_directly_after_the_heading() {
        let mut a = promoted("kaijutsu", 1_000);
        a.live_status = Status::Running;
        let model = built(&[a], &[], 1_004_000);
        let screen = drawn(&model, None, None, 60, 14);
        assert!(screen[0].starts_with("Roster"), "{screen:?}");
        assert!(screen[1].starts_with("› 0 ") && screen[1].contains("kaijutsu"), "{screen:?}");
        assert!(screen[1].contains("running"), "{screen:?}");
    }



    #[test]
    fn context_state_precedence_survives_overlapping_lifecycle_flags() {
        let mut model = built(&[ctx("work")], &[], 0);
        for state in ["idle", "demoted", "concluded", "paused", "running", "error"] {
            let row = &mut model.roster[0];
            match state {
                "demoted" => row.demoted = true,
                "concluded" => row.concluded = true,
                "paused" => row.paused = true,
                "running" => row.running = true,
                "error" => row.errored = true,
                _ => {}
            }
            assert!(drawn(&model, None, None, 40, 8)[1].contains(state));
        }
    }

    #[test]
    fn rows_show_concluded_and_demoted_state_in_the_list() {
        let mut done = ctx("done");
        done.concluded_at = Some(2_000);
        let mut away = ctx("away");
        away.demoted_at = Some(2_000);
        // Both leave the rings, so they read from the horizon list.
        let mut model = built(&[done, away], &[], 5_000);
        key(&mut model, KeyCode::Char('h'));
        let screen = drawn(&model, None, None, 100, 16);
        let row = |label: &str| screen.iter().find(|r| r.contains(label)).unwrap_or_else(|| panic!("{label}: {screen:?}")).clone();
        assert!(row("done").contains("concluded"), "{screen:?}");
        assert!(row("away").contains("demoted"), "{screen:?}");
    }

    #[test]
    fn turn_liveness_picker_sees_an_admission_before_the_first_block() {
        let mut row = promoted("busy", 1_000);
        row.hud.turn_in_flight = true;
        assert!(built(&[row], &[], 5_000).roster[0].running);
    }

    #[test]
    fn running_comes_from_the_kernel_status_or_admission() {
        let kernel = {
            let mut c = promoted("kernel", 1_000);
            c.live_status = Status::Running;
            c
        };
        let mut local = promoted("local", 2_000);
        local.hud.turn_in_flight = true;
        let idle = promoted("idle", 3_000);
        let model = built_with(&[kernel.clone(), local.clone(), idle.clone()], &[], None, &HashSet::new(), 5_000);
        let of = |id| model.roster.iter().find(|r| r.context_id == id).unwrap().running;
        assert!(of(kernel.id));
        assert!(of(local.id));
        assert!(!of(idle.id));
    }

    #[test]
    fn an_open_ask_shows_a_bang_beside_the_activity_flag() {
        let a = promoted("asker", 1_000);
        let b = promoted("quiet", 2_000);
        let asks: HashSet<ContextId> = [a.id].into();
        let model = built_with(&[a.clone(), b], &[], None, &asks, 5_000);
        assert!(model.roster.iter().find(|r| r.context_id == a.id).unwrap().ask);
        assert_eq!(model.roster.iter().filter(|r| r.ask).count(), 1);
        let screen = drawn(&model, None, None, 100, 16);
        let line = screen.iter().find(|r| r.contains("asker")).unwrap();
        assert!(line.contains(" ! "), "the ask flag shows: {line:?}");
        let other = screen.iter().find(|r| r.contains("quiet")).unwrap();
        assert!(!other.contains('!'), "{other:?}");
    }

    #[test]
    fn the_flag_cell_keeps_chatter_and_ask_both_visible() {
        let mut tails = PickerTails::new();
        let a = promoted("both", 1_000);
        tails.observe(
            &ServerEvent::BlockInserted { context_id: a.id, block: Box::new(block(BlockKind::Text, Role::Model, "hi")) },
            5_000,
        );
        let asks: HashSet<ContextId> = [a.id].into();
        let model = PickerModel::build(&PickerInputs {
            contexts: std::slice::from_ref(&a),
            own_root_console_id: None,
            tracks: &[],
            activity: &HashSet::new(),
            asks: &asks,
            headlines: &HashMap::new(),
            tails: &tails,
            current: None,
            now_millis: 5_000,
        });
        let text = &drawn(&model, None, None, 80, 14)[1];
        assert!(text.contains("●!"), "{text:?}");
    }

    /// A demoted context is in the horizon, not the roster.
    fn with_one_in_the_horizon() -> (PickerModel, ContextId, ContextId) {
        let a = promoted("alpha", 1_000);
        let mut gone = ctx("gone");
        gone.demoted_at = Some(9_000);
        let ids = (a.id, gone.id);
        (built(&[a, gone], &[], 5_000), ids.0, ids.1)
    }

    #[test]
    fn h_toggles_the_horizon_on_and_off_and_restores_the_main_cursor() {
        let a = promoted("a", 1_000);
        let b = promoted("b", 2_000);
        let mut gone = ctx("gone");
        gone.demoted_at = Some(9_000);
        let mut model = built(&[a, b.clone(), gone], &[], 5_000);
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(model.selected_context(), Some(b.id));
        key(&mut model, KeyCode::Char('h'));
        assert!(model.horizon_open);
        assert_eq!(model.index, 0);
        key(&mut model, KeyCode::Char('h'));
        assert!(!model.horizon_open, "h closes the horizon it opened");
        assert_eq!(model.selected_context(), Some(b.id), "the main cursor came back");
        key(&mut model, KeyCode::Char('h'));
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(!model.horizon_open, "Esc leaves the horizon too");
        assert_eq!(model.selected_context(), Some(b.id));
    }

    #[test]
    fn q_dismisses_from_the_horizon_and_from_a_filter() {
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        assert_eq!(key(&mut model, KeyCode::Char('q')), Outcome::Dismiss);
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "al");
        key(&mut model, KeyCode::Enter);
        assert_eq!(key(&mut model, KeyCode::Char('q')), Outcome::Dismiss);
    }

    #[test]
    fn picker_has_no_conclude_key_and_archive_confirms_the_same_id() {
        let rows = console_roster();
        let id = rows[2].id;
        let mut model = built_with_root(&rows, Some(rows[0].id));
        assert_eq!(key(&mut model, KeyCode::Char('C')), Outcome::None);
        let mut argv = vec!["context".into(), "archive".into(), id.to_hex()];
        assert_eq!(key(&mut model, KeyCode::Char('a')), Outcome::Placement { context_id: id, argv: argv.clone() });
        model.latched();
        argv.push("--confirm".into());
        assert_eq!(key(&mut model, KeyCode::Char('a')), Outcome::Placement { context_id: id, argv });
    }

    #[test]
    fn placement_verbs_work_on_the_horizon_row() {
        let (mut model, _, gone) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        for (verb, sub) in [('p', "promote"), ('d', "demote"), ('Z', "pause"), ('a', "archive")] {
            assert_eq!(
                key(&mut model, KeyCode::Char(verb)),
                Outcome::Placement { context_id: gone, argv: vec!["context".into(), sub.into(), gone.to_hex()] },
                "{verb}"
            );
        }
        assert_eq!(key(&mut model, KeyCode::Char('c')), Outcome::None);
        assert_eq!(key(&mut model, KeyCode::Char('C')), Outcome::None);
    }

    #[test]
    fn a_paused_horizon_row_resumes_and_a_latch_confirms_in_the_horizon() {
        let mut gone = ctx("gone");
        gone.demoted_at = Some(9_000);
        gone.paused_at = Some(9_000);
        let mut model = built(std::slice::from_ref(&gone), &[], 5_000);
        key(&mut model, KeyCode::Char('h'));
        assert_eq!(
            key(&mut model, KeyCode::Char('Z')),
            Outcome::Placement { context_id: gone.id, argv: vec!["context".into(), "resume".into(), gone.id.to_hex()] }
        );
        key(&mut model, KeyCode::Char('a'));
        model.latched();
        match key(&mut model, KeyCode::Char('a')) {
            Outcome::Placement { argv, .. } => assert_eq!(argv.last().map(String::as_str), Some("--confirm")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_placement_verb_on_a_filtered_out_or_empty_list_does_nothing() {
        let mut model = built(&[], &[], 0);
        assert_eq!(key(&mut model, KeyCode::Char('p')), Outcome::None);
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "zzz");
        key(&mut model, KeyCode::Enter);
        assert_eq!(key(&mut model, KeyCode::Char('d')), Outcome::None);
    }

    #[test]
    fn the_filter_matches_label_performer_and_short_id_ignoring_case() {
        let mut a = promoted("Alpha", 1_000);
        a.performer = Some("Claude".to_string());
        let b = promoted("beta", 2_000);
        let mut model = built(&[a.clone(), b.clone()], &[], 5_000);
        let visible = |m: &PickerModel| m.visible_roster().into_iter().map(|r| r.key()).collect::<Vec<_>>();
        model.filter = "ALPH".into();
        assert_eq!(visible(&model), [RowKey::Context(a.id)], "label, any case");
        model.filter = "claud".into();
        assert_eq!(visible(&model), [RowKey::Context(a.id)], "performer");
        model.filter = b.id.short().to_uppercase();
        assert_eq!(visible(&model), [RowKey::Context(b.id)], "short id");
        model.filter = "nope".into();
        assert!(visible(&model).is_empty());
    }

    #[test]
    fn the_filter_narrows_tracks_by_id_everywhere_they_are_used() {
        let a = promoted("a", 1_000);
        let bass = track("bass", a.id);
        let lead = track("lead", ContextId::new());
        let mut model = built(&[a], &[bass.clone(), lead.clone()], 5_000);
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "LEA");
        key(&mut model, KeyCode::Enter);
        assert_eq!(model.visible_roster().len(), 1);
        assert!(matches!(model.selected_item(), Some(RosterItem::Track(t)) if t == &lead));
        assert_eq!(model.selected_context(), Some(lead.score_context_id));
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::Switch(lead.score_context_id));
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[0].contains("Roster · 1"), "{:?}", screen[0]);
        assert!(screen.iter().any(|r| r.contains("lead")) && !screen.iter().any(|r| r.contains("bass")), "{screen:?}");
    }

    #[test]
    fn editing_the_filter_snaps_the_cursor_onto_a_section_with_matches() {
        let a = promoted("alpha", 1_000);
        let r = ctx("recent-one");
        let mut model = built(&[a, r.clone()], &[], 5_000);
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "recent");
        assert_eq!(model.index, 0);
        assert_eq!(model.selected_context(), Some(r.id));
        // Backspacing widens the match; the cursor stays valid on the row it had.
        for _ in 0..6 {
            key(&mut model, KeyCode::Backspace);
        }
        assert_eq!(model.filter, "");
        assert_eq!(model.selected_context(), Some(r.id));
    }

    #[test]
    fn ctrl_u_clears_and_ctrl_w_deletes_the_last_word_while_editing() {
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "foo bar");
        model.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(model.filter, "foo ");
        model.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(model.filter, "");
        typed(&mut model, "abc");
        model.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(model.filter, "");
        assert!(model.filter_editing(), "still editing");
        // Other chords are ignored, not typed.
        model.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        model.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        assert_eq!(model.filter, "");
    }

    #[test]
    fn filter_editing_swallows_navigation_and_verb_keys_as_text() {
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('/'));
        assert_eq!(key(&mut model, KeyCode::Char('d')), Outcome::None);
        assert_eq!(key(&mut model, KeyCode::Char('q')), Outcome::None);
        assert_eq!(model.filter, "dq");
    }

    #[test]
    fn esc_clears_an_applied_filter_before_it_leaves_or_dismisses() {
        let (mut model, a, _) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "alp");
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::None);
        assert!(!model.filter_editing());
        assert_eq!(model.filter, "alp", "Enter keeps the filter applied");
        assert_eq!(model.selected_context(), Some(a));
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert_eq!(model.filter, "");
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::Dismiss, "a second Esc dismisses at the top level");

        // In the horizon: first Esc clears the filter, the second leaves, the third dismisses.
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "go");
        key(&mut model, KeyCode::Enter);
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(model.horizon_open && model.filter.is_empty());
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(!model.horizon_open);
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::Dismiss);
    }

    #[test]
    fn esc_while_editing_clears_the_filter_and_keeps_a_valid_cursor() {
        let a = promoted("alpha", 1_000);
        let r = ctx("beta");
        let mut model = built(&[a, r], &[], 5_000);
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "beta");
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(!model.filter_editing() && model.filter.is_empty());
        assert!(model.selected_context().is_some());
    }


    #[test]
    fn the_horizon_title_counts_the_filtered_rows_of_the_whole() {
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[0].contains("Horizon · 1 of 1"), "{:?}", screen[0]);
        model.filter = "zzz".into();
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[0].contains("Horizon · 0 of 1"), "{:?}", screen[0]);
    }

    /// Any key but the confirming verb drops a pending latch.
    #[test]
    fn every_other_key_clears_a_pending_confirm() {
        let a = promoted("alpha", 1_000);
        let keys = [
            KeyCode::Char('x'),   // unbound
            KeyCode::Char('5'),   // empty seat
            KeyCode::Enter,       // would switch — but the latch is gone either way
            KeyCode::Char('/'),   // filter
            KeyCode::Char('h'),   // horizon
            KeyCode::Home,
            KeyCode::PageDown,
            KeyCode::Tab,
            KeyCode::Esc,
            KeyCode::Char('g'),
        ];
        for code in keys {
            let mut model = built(std::slice::from_ref(&a), &[], 5_000);
            key(&mut model, KeyCode::Char('a'));
            model.latched();
            assert!(model.pending_confirm.is_some(), "{code:?}: setup");
            model.handle_key(press(code));
            assert_eq!(model.pending_confirm, None, "{code:?} left a stale latch");
        }
    }

    #[test]
    fn an_empty_list_enter_or_digit_never_leaks_a_latch() {
        let a = promoted("alpha", 1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 5_000);
        key(&mut model, KeyCode::Char('a'));
        model.latched();
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "zzz");
        key(&mut model, KeyCode::Enter);
        assert_eq!(model.pending_confirm, None);
        // The row is hidden, so `a` finds nothing; and no later `a` confirms.
        key(&mut model, KeyCode::Esc);
        match key(&mut model, KeyCode::Char('a')) {
            Outcome::Placement { argv, .. } => assert!(!argv.contains(&"--confirm".to_string()), "{argv:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_confirming_verb_keeps_the_latch_through_to_placement() {
        let a = promoted("alpha", 1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 5_000);
        key(&mut model, KeyCode::Char('a'));
        model.latched();
        // A different verb is another press; it does not confirm and does not keep the latch.
        assert!(matches!(key(&mut model, KeyCode::Char('d')), Outcome::Placement { ref argv, .. } if !argv.contains(&"--confirm".to_string())));
        assert_eq!(model.pending_confirm, None);
    }


    #[test]
    fn a_notice_replaces_the_readout_but_keeps_the_hints() {
        let (model, ..) = with_one_in_the_horizon();
        let screen = drawn(&model, None, Some("placement failed"), 100, 16);
        assert_eq!(screen[14], "placement failed");
        assert!(screen[15].contains("q/Esc close"));
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[14].starts_with("Row 1/1:"));
    }

    #[test]
    fn a_refresh_moves_the_cursor_to_a_non_empty_section_when_its_row_leaves() {
        let a = promoted("a", 1_000);
        let r = ctx("r");
        let mut model = built(&[a.clone(), r.clone()], &[], 5_000);
        assert_eq!(model.selected_context(), Some(a.id));
        // `a` is archived elsewhere; ACTIVE empties.
        let mut gone = a.clone();
        gone.archived = true;
        model = refresh(&model, &[gone, r.clone()], &[], 5_000);
        assert_eq!(model.index, 0);
        assert_eq!(model.selected_context(), Some(r.id));
    }

    #[test]
    fn a_refresh_keeps_the_cursor_valid_after_the_filter_hides_its_section() {
        let a = promoted("alpha", 1_000);
        let r = ctx("beta");
        let mut model = built(&[a.clone(), r.clone()], &[], 5_000);
        model.filter = "beta".into();
        let model = refresh(&model, &[a, r.clone()], &[], 5_000);
        assert_eq!(model.selected_context(), Some(r.id));
    }

    #[test]
    fn a_refresh_in_the_horizon_keeps_the_main_cursor_for_when_it_closes() {
        let a = promoted("alpha", 1_000);
        let mut gone = ctx("gone");
        gone.demoted_at = Some(9_000);
        let contexts = [a.clone(), gone.clone()];
        let mut model = built(&contexts, &[], 5_000);
        key(&mut model, KeyCode::Char('h'));
        let mut model = refresh(&model, &contexts, &[], 5_000);
        assert!(model.horizon_open);
        assert_eq!(model.selected_context(), Some(gone.id));
        key(&mut model, KeyCode::Char('h'));
        assert_eq!(model.selected_context(), Some(a.id), "the main cursor survived the refresh");
    }

    // A roster refresh while the picker is up (`refresh::apply`) rebuilds
    // the rows and keeps the picker's own state: the cursor follows the
    // context it was on, wherever the new roster seats it.

    #[test]
    fn a_refresh_follows_the_selected_row_to_its_pin_after_promote() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = None;
        let b = ctx("kaish");
        let mut model = built(&[a.clone(), b.clone()], &[], 0);
        model.handle_key(press(KeyCode::Char('j')));
        assert_eq!(model.selected_context(), Some(b.id), "cursor on b");

        // The kernel pinned b: it moves to the front at slot 0.
        let mut promoted = b.clone();
        promoted.promoted_at = Some(1_000);
        promoted.pinned_slot = Some(0);
        let model = refresh(&model, &[a.clone(), promoted], &[], 0);
        assert_eq!(model.selected_context(), Some(b.id), "cursor followed b");
        assert!(model.roster[model.index].pinned);
        assert_eq!(model.roster[model.index].digit, Some(0));
    }

    #[test]
    fn a_refresh_keeps_the_filter_and_the_confirm_latch() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let b = ctx("kaish");
        let mut model = built(&[a.clone(), b.clone()], &[], 0);
        model.handle_key(press(KeyCode::Char('/')));
        model.handle_key(press(KeyCode::Char('k')));
        model.handle_key(press(KeyCode::Enter));
        // First `a` latches; the refresh must not clear it, or the second
        // press starts over instead of confirming.
        assert!(matches!(model.handle_key(press(KeyCode::Char('a'))), Outcome::Placement { .. }));
        model.latched();

        let model = refresh(&model, &[a.clone(), b.clone()], &[], 0);
        assert_eq!(model.filter, "k");
        assert_eq!(model.pending_confirm, Some(('a', a.id)));
        let mut model = model;
        match model.handle_key(press(KeyCode::Char('a'))) {
            Outcome::Placement { argv, .. } => assert!(argv.contains(&"--confirm".to_string()), "got {argv:?}"),
            other => panic!("expected a confirmed placement, got {other:?}"),
        }
    }

    #[test]
    fn a_refresh_clamps_the_cursor_when_its_row_is_gone() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        let mut b = ctx("kaish");
        b.promoted_at = Some(2_000);
        let mut model = built(&[a.clone(), b.clone()], &[], 0);
        model.handle_key(press(KeyCode::Char('j')));
        assert_eq!(model.index, 1);

        // b was archived elsewhere: it leaves the roster.
        let mut archived = b.clone();
        archived.archived = true;
        let model = refresh(&model, &[a.clone(), archived], &[], 0);
        assert_eq!(model.index, 0, "clamped into the rows that remain");
        assert_eq!(model.selected_context(), Some(a.id));
    }

    #[test]
    fn a_refresh_keeps_the_horizon_open_on_its_row() {
        let mut overflow: Vec<ContextInfo> = (0..12).map(|i| ctx(&format!("old-{i}"))).collect();
        for (i, c) in overflow.iter_mut().enumerate() {
            c.created_at = 10 + i as u64;
            c.last_activity_at = Some(10 + i as u64);
        }
        let mut model = built(&overflow, &[], 5_000);
        assert!(!model.horizon.is_empty(), "fixture must overflow into the horizon");
        model.handle_key(press(KeyCode::Char('h')));
        model.handle_key(press(KeyCode::Char('j')));
        let on = model.selected_context().expect("a horizon row");

        let model = refresh(&model, &overflow, &[], 5_000);
        assert!(model.horizon_open);
        assert_eq!(model.selected_context(), Some(on));
    }
    #[test]
    fn a_refresh_keeps_the_cursor_in_tracks_when_the_score_context_is_also_a_row() {
        let mut score = ctx("bass-score");
        score.promoted_at = Some(1_000);
        let track = TrackRow { id: "bass".into(), score_context_id: score.id, playing: true, bpm: Some(120), bar: 1, beat: 1 };
        let mut model = built(std::slice::from_ref(&score), std::slice::from_ref(&track), 0);
        key(&mut model, KeyCode::Char('j'));
        assert!(matches!(model.selected_item(), Some(RosterItem::Track(_))));
        assert_eq!(model.selected_context(), Some(score.id));

        let model = refresh(&model, &[score.clone()], &[track], 0);
        assert!(matches!(model.selected_item(), Some(RosterItem::Track(t)) if t.id == "bass"));
        assert_eq!(model.index, 1);
    }

    #[test]
    fn the_filter_ranks_a_label_match_ahead_of_a_tail_or_intent_match() {
        let mut parent = promoted("kaijutsu", 1_000);
        parent.top_block_preview = Some("fork alt lane for experiment".into());
        let sibling = promoted("alt-notes", 2_000);
        let child = ctx("alt");
        let mut tails = PickerTails::new();
        tails.observe(
            &ServerEvent::BlockInserted {
                context_id: parent.id,
                block: Box::new(BlockSnapshot::tool_call(
                    kaijutsu_types::BlockId::new(
                        parent.id,
                        kaijutsu_types::PrincipalId::system(),
                        1,
                    ),
                    None,
                    kaijutsu_types::ToolKind::Builtin,
                    "shell",
                    serde_json::json!({"command": "kj fork --name alt"}),
                    Role::Model,
                    None,
                )),
            },
            4_000,
        );
        let mut model = PickerModel::build(&PickerInputs {
            contexts: &[parent.clone(), sibling.clone(), child.clone()],
            own_root_console_id: None,
            tracks: &[],
            activity: &HashSet::new(),
            asks: &HashSet::new(),
            headlines: &HashMap::new(),
            tails: &tails,
            current: Some(parent.id),
            now_millis: 5_000,
        });
        assert_eq!(model.selected_context(), Some(parent.id));

        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "alt");
        // All three still match the filter, so the parent remains visible,
        // while the exact label match ("alt" in RECENT) beats both the
        // parent's tail/intent match and the prefix label match ("alt-notes").
        assert_eq!(model.visible_roster().len(), 3);
        assert_eq!(model.selected_context(), Some(child.id));

        // Backspacing to "alt-" shifts priority to the prefix label match.
        typed(&mut model, "-");
        assert_eq!(model.selected_context(), Some(sibling.id));

        // Applying the filter and stepping with `j`/`k` still moves freely
        // onto non-label matches without snapping back.
        key(&mut model, KeyCode::Backspace);
        assert_eq!(model.selected_context(), Some(child.id));
        key(&mut model, KeyCode::Enter);
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(model.selected_context(), Some(parent.id));
    }
}
