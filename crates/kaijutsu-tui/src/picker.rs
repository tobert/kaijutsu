//! Context/track picker (`Ctrl+A "`) — ACTIVE / RECENT / TRACKS sections.
//!
//! [`PickerModel`] is pure over `list_contexts`, `listTracks`, activity/tail
//! maps, and `now_millis`. Ring placement uses [`assign_ring_seats`] so seats
//! agree with `kaijutsu_client::rank`. [`PickerTails`] keeps only the newest
//! line per context from `ServerEvent`. `next_onset`/`rearm` handle beat-timer
//! scheduling for `run.rs`.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use kaijutsu_client::{ContextInfo, ServerEvent, TrackInfo};
use kaijutsu_types::{BlockKind, BlockSnapshot, ContextId, Role, Status};
use kaijutsu_viz::layout::{Band, ContextLifecycle, assign_ring_seats};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use crate::width::{display_width, ellipsize, pad};

use crate::present::Palette;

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

/// One ACTIVE or RECENT row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub context_id: ContextId,
    /// The seat digit `0–9`, counted across ACTIVE then RECENT — the same
    /// order as [`kaijutsu_client::rank::ranked_seats`], the status line,
    /// and `Ctrl+A <digit>`. `None` past the tenth seat and in the horizon.
    pub digit: Option<usize>,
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
    /// Synthesis keywords for `/` filtering and detail tags.
    pub keywords: Vec<String>,
    /// The context's own last live line, from [`PickerTails`]. `None` before any
    /// kernel-wide event has landed for it this session.
    pub tail: Option<String>,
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

fn row_from(info: &ContextInfo, digit: Option<usize>, inputs: &PickerInputs<'_>) -> Row {
    Row {
        context_id: info.id,
        digit,
        label: if info.label.is_empty() { info.id.short() } else { info.label.clone() },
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
        keywords: info.keywords.clone(),
        tail: inputs.tails.last(info.id).map(str::to_string),
    }
}

// Tails

/// Single-line latest tail and live user-intent per context, fed from the
/// kernel-wide `ServerEvent` stream.
#[derive(Debug, Default)]
pub struct PickerTails {
    lines: HashMap<ContextId, (String, u64)>,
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
        self.lines.insert(*context_id, (text, now_millis));
        true
    }

    pub fn last(&self, context_id: ContextId) -> Option<&str> {
        self.lines.get(&context_id).map(|(text, _)| text.as_str())
    }

    pub fn intent(&self, context_id: ContextId) -> Option<&str> {
        self.intents.get(&context_id).map(String::as_str)
    }

    /// Whether `context_id`'s tail moved within `window_ms` of `now_millis`.
    pub fn chatter(&self, context_id: ContextId, now_millis: u64, window_ms: u64) -> bool {
        self.lines
            .get(&context_id)
            .is_some_and(|(_, at)| now_millis.saturating_sub(*at) <= window_ms)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Active,
    Recent,
    Tracks,
}

/// The sections in reading order, which is also navigation order.
const SECTIONS: [Section; 3] = [Section::Active, Section::Recent, Section::Tracks];

/// What a keystroke asks the caller to do. The picker never touches the
/// kernel itself — every effect crosses back out through this enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    None,
    /// Dismiss the picker: `q`, or `Esc` at the top level with no filter.
    Dismiss,
    /// Attach to this context and dismiss.
    Switch(ContextId),
    /// Run a placement verb: `execute_kj_quiet(context_id, argv)` — against
    /// the picker's TARGET context (the row acted on), not the attached
    /// context. It is quiet because a placement key is a UI gesture: a loud
    /// `kj` run would author a tool-call pair into that transcript and bump
    /// its `last_activity_at`, tails and activity flag.
    Placement { context_id: ContextId, argv: Vec<String> },
}

/// Everything [`PickerModel::build`] and [`PickerModel::refreshed`] read,
/// borrowed from the app: the roster, the track rows, which contexts carry
/// the `@` activity flag (the same set the status line's rank reads), which
/// have a turn running or an ask open, the tail buffer, the context on
/// screen, and the clock.
pub struct PickerInputs<'a> {
    pub contexts: &'a [ContextInfo],
    pub tracks: &'a [TrackRow],
    pub activity: &'a HashSet<ContextId>,
    pub asks: &'a HashSet<ContextId>,
    pub tails: &'a PickerTails,
    pub current: Option<ContextId>,
    pub now_millis: u64,
}

/// Rows a `PageUp`/`PageDown` moves.
const PAGE: usize = 10;

/// Seats addressable by digit: `0–9`.
const SEAT_DIGITS: usize = 10;

pub struct PickerModel {
    pub active: Vec<Row>,
    pub recent: Vec<Row>,
    /// Full row detail for every horizoned context, built eagerly at
    /// [`Self::build`] time (`h` just toggles whether this renders — there is
    /// no async round trip on dive).
    pub horizon: Vec<Row>,
    pub tracks: Vec<TrackRow>,
    pub filter: String,
    pub section: Section,
    pub index: usize,
    pub horizon_open: bool,
    filter_editing: bool,
    /// Where the main list's cursor was when the horizon opened, put back
    /// when it closes.
    main_cursor: (Section, usize),
    /// A placement verb whose press on this exact (verb, context) pair came
    /// back latched (`kj context archive`, the demote step that archives),
    /// waiting for a repeat to confirm it. A second press of the SAME verb
    /// on the SAME row appends `--confirm`; any other keystroke clears it —
    /// see [`Self::handle_key`] and [`Self::latched`].
    pending_confirm: Option<(char, ContextId)>,
    /// The last placement press, until its result says whether it latched.
    last_placement: Option<(char, ContextId)>,
}

impl PickerModel {
    /// Build a fresh picker from the state a caller already has. The cursor
    /// starts on the context on screen when it is in ACTIVE or RECENT, else
    /// on the first row of the first section that has one.
    pub fn build(inputs: &PickerInputs<'_>) -> Self {
        let live: Vec<&ContextInfo> = inputs.contexts.iter().filter(|c| !c.archived).collect();
        let by_id: HashMap<ContextId, &ContextInfo> = live.iter().map(|c| (c.id, *c)).collect();
        let lifecycles: Vec<ContextLifecycle<ContextId>> = live
            .iter()
            .map(|c| ContextLifecycle {
                id: c.id,
                created_at: c.created_at as i64,
                concluded_at: c.concluded_at.map(|t| t as i64),
                last_activity_at: c.last_activity_at.unwrap_or(c.created_at) as i64,
                promoted_at: c.promoted_at.map(|t| t as i64),
                demoted_at: c.demoted_at.map(|t| t as i64),
            })
            .collect();
        let placement = assign_ring_seats(&lifecycles);

        let row_of = |id: &ContextId, digit: Option<usize>| -> Option<Row> {
            let info = *by_id.get(id)?;
            Some(row_from(info, digit, inputs))
        };

        // Seats count across ACTIVE then RECENT, as `ranked_seats` does.
        let seat = |n: usize| (n < SEAT_DIGITS).then_some(n);
        let active_ids = &placement.rings[Band::Active.index()];
        let active: Vec<Row> = active_ids.iter().enumerate().filter_map(|(i, id)| row_of(id, seat(i))).collect();
        let recent: Vec<Row> = placement.rings[Band::Recent.index()]
            .iter()
            .enumerate()
            .filter_map(|(i, id)| row_of(id, seat(active_ids.len() + i)))
            .collect();
        let horizon: Vec<Row> = placement.horizon.iter().filter_map(|id| row_of(id, None)).collect();

        let mut model = Self {
            active,
            recent,
            horizon,
            tracks: inputs.tracks.to_vec(),
            filter: String::new(),
            section: Section::Active,
            index: 0,
            horizon_open: false,
            filter_editing: false,
            main_cursor: (Section::Active, 0),
            pending_confirm: None,
            last_placement: None,
        };
        let on_screen = inputs.current.and_then(|id| {
            [Section::Active, Section::Recent]
                .into_iter()
                .find_map(|s| model.position_in(s, id).map(|i| (s, i)))
        });
        match on_screen {
            Some((section, index)) => (model.section, model.index) = (section, index),
            None => model.ensure_valid_selection(),
        }
        model
    }

    /// Whether the filter input is currently capturing keystrokes.
    pub fn filter_editing(&self) -> bool {
        self.filter_editing
    }

    /// The context under the cursor: the row's own id in ACTIVE, RECENT and
    /// the horizon, the score context in TRACKS. `None` on an empty list.
    pub fn selected_context(&self) -> Option<ContextId> {
        if self.horizon_open {
            return self.visible_horizon().get(self.index).map(|r| r.context_id);
        }
        match self.section {
            Section::Active => self.visible_active().get(self.index).map(|r| r.context_id),
            Section::Recent => self.visible_recent().get(self.index).map(|r| r.context_id),
            Section::Tracks => self.visible_tracks().get(self.index).map(|t| t.score_context_id),
        }
    }

    /// The same picker over a newer roster. The rows are rebuilt the way
    /// [`Self::build`] builds them; the filter, the open horizon, and the
    /// confirm latch are this picker's and stay. The cursor follows the
    /// context it was on — a promote moves the row from RECENT to ACTIVE
    /// and the cursor goes with it — and clamps into what remains when
    /// that context left the roster.
    pub fn refreshed(&self, inputs: &PickerInputs<'_>) -> Self {
        let selected = self.selected_context();
        let mut next = Self::build(inputs);
        next.filter = self.filter.clone();
        next.section = self.section;
        next.index = self.index;
        next.horizon_open = self.horizon_open;
        next.filter_editing = self.filter_editing;
        next.main_cursor = self.main_cursor;
        next.pending_confirm = self.pending_confirm;
        next.last_placement = self.last_placement;
        next.follow(selected);
        next
    }

    /// Put the cursor on `target` if it is anywhere on the surface that is
    /// open: the horizon list when it is, else the section the cursor was
    /// in first and then the others in order, switching section to reach
    /// it. A score context is both a TRACKS row and a context row, so the
    /// current section wins the tie. Otherwise keep the cursor valid
    /// ([`Self::ensure_valid_selection`]).
    fn follow(&mut self, target: Option<ContextId>) {
        let found = target.and_then(|id| {
            if self.horizon_open {
                return self.visible_horizon().iter().position(|r| r.context_id == id).map(|i| (self.section, i));
            }
            let others = SECTIONS.into_iter().filter(|s| *s != self.section);
            std::iter::once(self.section).chain(others).find_map(|s| self.position_in(s, id).map(|i| (s, i)))
        });
        match found {
            Some((section, index)) => {
                self.section = section;
                self.index = index;
            }
            None => self.ensure_valid_selection(),
        }
    }

    /// Keep the cursor on a row that is on screen: clamp inside the current
    /// list, or — when a section has emptied under a filter or a refresh —
    /// move to the first row of the first section that has one. Never
    /// leaves the cursor on an empty section while another has rows.
    fn ensure_valid_selection(&mut self) {
        if self.horizon_open {
            self.index = self.index.min(self.visible_horizon().len().saturating_sub(1));
            return;
        }
        let len = self.section_len(self.section);
        if len > 0 {
            self.index = self.index.min(len - 1);
        } else if let Some(first) = self.non_empty_sections().first() {
            self.section = *first;
            self.index = 0;
        } else {
            self.index = 0;
        }
    }

    /// Attach live open-ask headlines (`⏳ [git, rm] …`) onto matching rows.
    pub fn set_ask_headlines(&mut self, headlines: &HashMap<ContextId, String>) {
        for row in self
            .active
            .iter_mut()
            .chain(self.recent.iter_mut())
            .chain(self.horizon.iter_mut())
        {
            if let Some(h) = headlines.get(&row.context_id) {
                row.ask_headline = Some(h.clone());
            }
        }
    }

    /// Whether a row matches the filter: case-insensitively against its
    /// label, performer, short id, intent, live tail, ask headline, or keywords.
    fn matches_row(&self, row: &Row) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let mut fields: Vec<&str> = vec![&row.label, &row.performer];
        let short = row.context_id.short();
        fields.push(&short);
        if let Some(intent) = row.intent.as_deref() {
            fields.push(intent);
        }
        if let Some(tail) = row.tail.as_deref() {
            fields.push(tail);
        }
        if let Some(ask_h) = row.ask_headline.as_deref() {
            fields.push(ask_h);
        }
        for kw in &row.keywords {
            fields.push(kw.as_str());
        }
        self.matches_any(&fields)
    }

    fn matches_any(&self, haystacks: &[&str]) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let needle = self.filter.to_lowercase();
        haystacks.iter().any(|h| h.to_lowercase().contains(&needle))
    }

    pub fn visible_active(&self) -> Vec<&Row> {
        self.active.iter().filter(|r| self.matches_row(r)).collect()
    }

    pub fn visible_recent(&self) -> Vec<&Row> {
        self.recent.iter().filter(|r| self.matches_row(r)).collect()
    }

    pub fn visible_horizon(&self) -> Vec<&Row> {
        self.horizon.iter().filter(|r| self.matches_row(r)).collect()
    }

    /// Tracks whose id matches the filter.
    pub fn visible_tracks(&self) -> Vec<&TrackRow> {
        self.tracks.iter().filter(|t| self.matches_any(&[&t.id])).collect()
    }

    /// Visible rows in `section`.
    fn section_len(&self, section: Section) -> usize {
        match section {
            Section::Active => self.visible_active().len(),
            Section::Recent => self.visible_recent().len(),
            Section::Tracks => self.visible_tracks().len(),
        }
    }

    /// Where `id` sits among the visible rows of `section`.
    fn position_in(&self, section: Section, id: ContextId) -> Option<usize> {
        match section {
            Section::Active => self.visible_active().iter().position(|r| r.context_id == id),
            Section::Recent => self.visible_recent().iter().position(|r| r.context_id == id),
            Section::Tracks => self.visible_tracks().iter().position(|t| t.score_context_id == id),
        }
    }

    fn non_empty_sections(&self) -> Vec<Section> {
        SECTIONS.into_iter().filter(|s| self.section_len(*s) > 0).collect()
    }

    /// The cursor's place counted over every visible row, sections in order.
    fn flat_position(&self) -> usize {
        let before: usize = SECTIONS.iter().take_while(|s| **s != self.section).map(|s| self.section_len(*s)).sum();
        before + self.index
    }

    /// Put the cursor on the `n`th visible row over all sections.
    fn set_flat_position(&mut self, n: usize) {
        let mut rest = n;
        for section in SECTIONS {
            let len = self.section_len(section);
            if rest < len {
                self.section = section;
                self.index = rest;
                return;
            }
            rest -= len;
        }
    }

    fn visible_total(&self) -> usize {
        SECTIONS.iter().map(|s| self.section_len(*s)).sum()
    }

    /// Move the cursor over one continuous list — the horizon, or ACTIVE,
    /// RECENT and TRACKS as one. `wrap` turns the ends into a loop; without
    /// it the cursor clamps.
    fn step(&mut self, delta: isize, wrap: bool) {
        self.ensure_valid_selection();
        let (total, at) = if self.horizon_open {
            (self.visible_horizon().len(), self.index)
        } else {
            (self.visible_total(), self.flat_position())
        };
        if total == 0 {
            return;
        }
        let to = if wrap {
            (at as isize + delta).rem_euclid(total as isize) as usize
        } else {
            (at as isize + delta).clamp(0, total as isize - 1) as usize
        };
        self.jump(to);
    }

    /// Put the cursor on visible row `n` of the open list.
    fn jump(&mut self, n: usize) {
        if self.horizon_open {
            self.index = n;
        } else {
            self.set_flat_position(n);
        }
    }

    fn jump_last(&mut self) {
        let total = if self.horizon_open { self.visible_horizon().len() } else { self.visible_total() };
        self.jump(total.saturating_sub(1));
    }

    /// `Tab` / `BackTab`: the first row of the next (or previous) section
    /// that has rows. A no-op when no other section has any.
    fn hop_section(&mut self, forward: bool) {
        self.ensure_valid_selection();
        let at = SECTIONS.iter().position(|s| *s == self.section).unwrap_or(0);
        let n = SECTIONS.len();
        let target = (1..n)
            .map(|step| SECTIONS[if forward { (at + step) % n } else { (at + n - step) % n }])
            .find(|s| self.section_len(*s) > 0);
        if let Some(section) = target {
            self.section = section;
            self.index = 0;
        }
    }

    fn activate_selection(&self) -> Outcome {
        self.selected_context().map(Outcome::Switch).unwrap_or(Outcome::None)
    }

    /// The last placement press came back latched: a repeat of the same
    /// verb on the same row confirms it. A press that ran arms nothing, so
    /// `d` after a demote step that ran is another plain step, and the step
    /// that archives always waits for its own latch.
    pub fn latched(&mut self) {
        self.pending_confirm = self.last_placement.take();
    }

    /// Placement verbs (`p`/`d`/`z`/`a`/`c`) mapped to `kj context <verb>`,
    /// on the row under the cursor — in the horizon as in the main list.
    /// A repeat confirms a press that came back latched (`a`, or archiving `d`).
    fn placement(&mut self, verb: char) -> Outcome {
        let selected = if self.horizon_open {
            self.visible_horizon().get(self.index).map(|r| (r.context_id, r.paused))
        } else {
            match self.section {
                Section::Active => self.visible_active().get(self.index).map(|r| (r.context_id, r.paused)),
                Section::Recent => self.visible_recent().get(self.index).map(|r| (r.context_id, r.paused)),
                Section::Tracks => None,
            }
        };
        let Some((target, paused)) = selected else {
            return Outcome::None;
        };
        let confirm = self.pending_confirm == Some((verb, target));
        let sub = match verb {
            'p' => "promote",
            'd' => "demote",
            'c' => "conclude",
            'a' => "archive",
            'z' if paused => "resume",
            'z' => "pause",
            _ => return Outcome::None,
        };
        let mut argv = vec!["context".to_string(), sub.to_string(), target.to_hex()];
        self.pending_confirm = None;
        if confirm {
            argv.push("--confirm".to_string());
            self.last_placement = None;
        } else {
            self.last_placement = Some((verb, target));
        }
        Outcome::Placement { context_id: target, argv }
    }

    /// Move the cursor onto the highest-ranked visible label match when the
    /// filter text changes: exact label match first, then label prefix, then
    /// label substring, across sections in display order. Falls back to
    /// [`Self::ensure_valid_selection`] when only non-label fields match.
    fn select_best_filter_match(&mut self) {
        if self.filter.is_empty() {
            self.ensure_valid_selection();
            return;
        }
        let needle = self.filter.to_lowercase();
        if self.horizon_open {
            let mut best: Option<(u8, usize)> = None;
            for (i, row) in self.visible_horizon().iter().enumerate() {
                let rank = label_match_rank(&row.label, &needle);
                if rank > best.map_or(0, |(r, _)| r) {
                    best = Some((rank, i));
                }
            }
            if let Some((_, idx)) = best {
                self.index = idx;
            } else {
                self.ensure_valid_selection();
            }
            return;
        }

        let mut best: Option<(u8, Section, usize)> = None;
        for (i, row) in self.visible_active().iter().enumerate() {
            let rank = label_match_rank(&row.label, &needle);
            if rank > best.map_or(0, |(r, _, _)| r) {
                best = Some((rank, Section::Active, i));
            }
        }
        for (i, row) in self.visible_recent().iter().enumerate() {
            let rank = label_match_rank(&row.label, &needle);
            if rank > best.map_or(0, |(r, _, _)| r) {
                best = Some((rank, Section::Recent, i));
            }
        }
        for (i, track) in self.visible_tracks().iter().enumerate() {
            let rank = label_match_rank(&track.id, &needle);
            if rank > best.map_or(0, |(r, _, _)| r) {
                best = Some((rank, Section::Tracks, i));
            }
        }
        if let Some((_, section, idx)) = best {
            self.section = section;
            self.index = idx;
        } else {
            self.ensure_valid_selection();
        }
    }

    /// A key while the filter input has focus. `Ctrl+U` clears the filter
    /// and `Ctrl+W` deletes its last word; other Ctrl/Alt chords do nothing.
    fn handle_filter_key(&mut self, key: KeyEvent) {
        let chord = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.filter.clear();
                self.filter_editing = false;
                self.ensure_valid_selection();
            }
            KeyCode::Enter => {
                self.filter_editing = false;
                self.ensure_valid_selection();
            }
            KeyCode::Backspace if !chord => {
                if self.filter.pop().is_some() {
                    self.select_best_filter_match();
                }
            }
            KeyCode::Char('u') if ctrl_only => {
                self.filter.clear();
                self.ensure_valid_selection();
            }
            KeyCode::Char('w') if ctrl_only => {
                let trimmed = self.filter.trim_end();
                let kept = trimmed
                    .rfind(char::is_whitespace)
                    .map_or(0, |i| i + trimmed[i..].chars().next().map_or(0, char::len_utf8));
                if kept != self.filter.len() {
                    self.filter.truncate(kept);
                    self.select_best_filter_match();
                }
            }
            KeyCode::Char(c) if !chord => {
                self.filter.push(c);
                self.select_best_filter_match();
            }
            _ => {}
        }
    }

    fn start_filter(&mut self) {
        self.filter_editing = true;
        self.filter.clear();
        self.ensure_valid_selection();
    }

    fn open_horizon(&mut self) {
        self.main_cursor = (self.section, self.index);
        self.horizon_open = true;
        self.index = 0;
        self.ensure_valid_selection();
    }

    fn close_horizon(&mut self) {
        self.horizon_open = false;
        (self.section, self.index) = self.main_cursor;
        self.ensure_valid_selection();
    }

    /// `Esc`: clear an applied filter first; then leave the horizon; then
    /// dismiss.
    fn escape(&mut self) -> Outcome {
        if !self.filter.is_empty() {
            self.filter.clear();
            self.ensure_valid_selection();
            Outcome::None
        } else if self.horizon_open {
            self.close_horizon();
            Outcome::None
        } else {
            Outcome::Dismiss
        }
    }

    /// Interpret one key event. Filter-editing is a mode over the same
    /// state; the horizon is the same keys over its own list.
    pub fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::None;
        }
        let chord = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        // The one key that may keep a latch is the verb that confirms it
        // (`placement` reads and resets it itself); everything else —
        // unbound keys, empty seats, filter edits — drops it.
        let verb = match key.code {
            KeyCode::Char(v @ ('p' | 'd' | 'z' | 'a' | 'c')) if !chord && !self.filter_editing => Some(v),
            _ => None,
        };
        if verb.is_none() {
            self.pending_confirm = None;
        }

        if self.filter_editing {
            self.handle_filter_key(key);
            return Outcome::None;
        }
        // Every other key is a bare key. A Ctrl or Alt chord is someone
        // reaching for another surface (`Ctrl+A Ctrl+A` is the last-context
        // toggle), so it is never a verb.
        if chord {
            return Outcome::None;
        }
        if let Some(v) = verb {
            return self.placement(v);
        }

        match key.code {
            KeyCode::Char('q') => Outcome::Dismiss,
            KeyCode::Esc => self.escape(),
            KeyCode::Char('/') => {
                self.start_filter();
                Outcome::None
            }
            KeyCode::Char('h') => {
                if self.horizon_open {
                    self.close_horizon();
                } else {
                    self.open_horizon();
                }
                Outcome::None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.step(1, true);
                Outcome::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.step(-1, true);
                Outcome::None
            }
            KeyCode::PageDown => {
                self.step(PAGE as isize, false);
                Outcome::None
            }
            KeyCode::PageUp => {
                self.step(-(PAGE as isize), false);
                Outcome::None
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.ensure_valid_selection();
                self.jump(0);
                Outcome::None
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.ensure_valid_selection();
                self.jump_last();
                Outcome::None
            }
            KeyCode::Tab if !self.horizon_open => {
                self.hop_section(true);
                Outcome::None
            }
            KeyCode::BackTab if !self.horizon_open => {
                self.hop_section(false);
                Outcome::None
            }
            // Digits name seats — the original ones, even when the filter
            // hides the row. The horizon has none.
            KeyCode::Char(c) if c.is_ascii_digit() && !self.horizon_open => {
                let n = c as usize - '0' as usize;
                self.active
                    .iter()
                    .chain(self.recent.iter())
                    .find(|r| r.digit == Some(n))
                    .map(|r| Outcome::Switch(r.context_id))
                    .unwrap_or(Outcome::None)
            }
            KeyCode::Enter => self.activate_selection(),
            _ => Outcome::None,
        }
    }
}

// Render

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

const KEY_LINE_FULL: &str = "j/k move  Tab section  Enter switch  0-9 seat  p promote  d demote  z pause  a archive  c conclude  / filter  h horizon  Esc dismiss  q close";
const KEY_LINE_SHORT: &str = "j/k move  Enter switch  / filter  h horizon  Esc dismiss  q close";
const KEY_LINE_HORIZON_FULL: &str = "j/k move  Enter switch  p promote  d demote  z pause  a archive  c conclude  / filter  h/Esc back  q close";
const KEY_LINE_HORIZON_SHORT: &str = "j/k move  Enter switch  p promote  h/Esc back  q close";
const KEY_LINE_FILTERING: &str = "Type to filter  Enter apply  Esc clear";

/// The footer's key hints for what the picker is doing now, as wide as
/// `width` allows. With a filter applied, `Esc` clears it before it dismisses.
fn key_hints(model: &PickerModel, width: usize) -> String {
    if model.filter_editing {
        return KEY_LINE_FILTERING.to_string();
    }
    let (full, short) = if model.horizon_open {
        (KEY_LINE_HORIZON_FULL, KEY_LINE_HORIZON_SHORT)
    } else {
        (KEY_LINE_FULL, KEY_LINE_SHORT)
    };
    let text = if display_width(full) <= width { full } else { short };
    if !model.horizon_open && !model.filter.is_empty() {
        text.replace("Esc dismiss", "Esc clear filter")
    } else {
        text.to_string()
    }
}

fn track_row_line(row: &TrackRow, selected: bool, id_w: usize, width: usize, palette: &Palette) -> Line<'static> {
    let marker = if selected { "› " } else { "  " };
    let glyph = if row.playing { "▮" } else { "▯" };
    let text = format!(
        "{marker}{glyph} {} {:>3} bpm  {}.{}  {}",
        pad(&row.id, id_w),
        row.bpm.map_or_else(|| "--".to_string(), |bpm| bpm.to_string()),
        row.bar,
        row.beat,
        pulse_glyph(row.beat, BEATS_PER_BAR),
    );
    Line::from(Span::styled(ellipsize(&text, width), palette.status()))
}

fn label_width(rows: &[&Row]) -> usize {
    rows.iter().map(|r| display_width(&r.label)).max().unwrap_or(0).clamp(8, 20)
}

fn performer_width(rows: &[&Row]) -> usize {
    rows.iter().map(|r| display_width(&r.performer)).max().unwrap_or(0).clamp(6, 10)
}

/// Draw the full-screen Context Browser onto `frame`:
/// - Top header bar (`CONTEXTS` / `HORIZON`, counts, and live filter prompt)
/// - Scrollable list of ACTIVE / RECENT / TRACKS (or HORIZON), keeping the
///   selected row centered in the viewport
/// - Bottom detail preview pane for the selected context (when height >= 12)
/// - Bottom key-hints / notice / armed-prefix status bar
pub fn draw_fullscreen(
    frame: &mut ratatui::Frame<'_>,
    model: &PickerModel,
    current: Option<ContextId>,
    detail: Option<&ContextInfo>,
    notice: Option<&str>,
    armed: bool,
    palette: &Palette,
) {
    let area = frame.area();
    let width = usize::from(area.width.max(1));
    let show_detail = area.height >= 12;
    let tall_detail = area.height >= 15;
    let detail_h: u16 = if tall_detail { 5 } else if show_detail { 4 } else { 0 };

    let [header_area, list_area, detail_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(detail_h),
        Constraint::Length(1),
    ])
    .areas(area);

    // 1. Header bar
    let (header_line, filter_cursor_col) = fullscreen_header(model, width, palette);
    frame.render_widget(Paragraph::new(header_line), header_area);
    if let Some(col) = filter_cursor_col {
        let x = header_area.x + u16::try_from(col).unwrap_or(u16::MAX).min(header_area.width.saturating_sub(1));
        frame.set_cursor_position((x, header_area.y));
    }

    // 2. Scrollable list
    let (list_lines, selected_line) = fullscreen_list_lines(model, current, width, palette);
    let view_h = usize::from(list_area.height);
    let scroll = if let Some(sel) = selected_line {
        if list_lines.len() <= view_h {
            0
        } else {
            let max_scroll = list_lines.len().saturating_sub(view_h);
            sel.saturating_sub(view_h / 2).min(max_scroll)
        }
    } else {
        0
    };
    let visible: Vec<Line<'static>> = list_lines
        .into_iter()
        .skip(scroll)
        .take(view_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), list_area);

    // 3. Selected-context detail pane
    if show_detail {
        let detail_lines = fullscreen_detail_lines(model, detail, width, tall_detail, palette);
        frame.render_widget(Paragraph::new(detail_lines), detail_area);
    }

    // 4. Footer bar (armed legend, notice, or key hints)
    let footer = if armed {
        crate::status::legend_line(area.width, palette)
    } else if let Some(msg) = notice {
        let clipped = ellipsize(msg, width);
        let pad = width.saturating_sub(display_width(&clipped));
        Line::from(vec![
            Span::styled(clipped, palette.status_warning()),
            Span::styled(" ".repeat(pad), palette.status_bar()),
        ])
    } else {
        let hints = key_hints(model, width);
        let clipped = ellipsize(&hints, width);
        let pad = width.saturating_sub(display_width(&clipped));
        Line::from(vec![
            Span::styled(clipped, palette.status_bar()),
            Span::styled(" ".repeat(pad), palette.status_bar()),
        ])
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn fullscreen_header(model: &PickerModel, width: usize, palette: &Palette) -> (Line<'static>, Option<usize>) {
    let title = if model.horizon_open {
        let visible = model.visible_horizon().len();
        format!(" HORIZON  {visible} of {}", model.horizon.len())
    } else {
        format!(
            " CONTEXTS  {} active · {} recent · {} horizon · {} tracks",
            model.visible_active().len(),
            model.visible_recent().len(),
            model.visible_horizon().len(),
            model.visible_tracks().len(),
        )
    };
    let right = if model.filter_editing {
        format!("/ {} ", model.filter)
    } else if !model.filter.is_empty() {
        format!("filter: {} ", model.filter)
    } else {
        "/ filter · q close ".to_string()
    };

    let right_w = display_width(&right);
    let title_room = width.saturating_sub(right_w + 1);
    let left = ellipsize(&title, title_room);
    let left_w = display_width(&left);
    let gap = width.saturating_sub(left_w + right_w);

    let cursor_col = model.filter_editing.then(|| left_w + gap + right_w.saturating_sub(1));
    let right_style = if model.filter_editing || !model.filter.is_empty() {
        palette.status_warning()
    } else {
        palette.status_bar()
    };
    let line = Line::from(vec![
        Span::styled(left, palette.status_active()),
        Span::styled(" ".repeat(gap), palette.status_bar()),
        Span::styled(ellipsize(&right, width.saturating_sub(left_w + gap)), right_style),
    ]);
    (line, cursor_col)
}

/// Which list a row is drawn in — its digit reads differently in each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowBand {
    Active,
    Recent,
    Horizon,
}

/// The state column, fixed at nine columns. Precedence: errored, running,
/// paused, concluded, demoted, idle.
fn state_label(row: &Row) -> &'static str {
    if row.errored {
        "error    "
    } else if row.running {
        "running  "
    } else if row.paused {
        "paused   "
    } else if row.concluded {
        "concluded"
    } else if row.demoted {
        "demoted  "
    } else {
        "idle     "
    }
}

/// The column widths and palette every row of one list is drawn with.
struct RowLayout<'a> {
    label_w: usize,
    performer_w: usize,
    width: usize,
    palette: &'a Palette,
}

fn fullscreen_row_line(row: &Row, band: RowBand, selected: bool, is_current: bool, layout: &RowLayout<'_>) -> Line<'static> {
    let RowLayout { label_w, performer_w, width, palette } = *layout;
    let marker = if selected { "› " } else { "  " };
    let digit = row.digit.map(|d| d.to_string()).unwrap_or_else(|| " ".to_string());
    let cur = if is_current { "*" } else { " " };
    // Two cells so `●`/`@` and `!` both show: `●!`, `@ `, ` !`.
    let flag = format!(
        "{}{}",
        if row.chatter { "●" } else if row.activity { "@" } else { " " },
        if row.ask { "!" } else { " " }
    );
    let head_lead = marker.to_string();
    let head_rest = format!(
        " {}{cur} {flag} {} {} {:>3}  ",
        pad(&row.label, label_w),
        pad(&row.performer, performer_w),
        state_label(row),
        format_age(row.age_ms),
    );
    let remaining = width.saturating_sub(display_width(&head_lead) + display_width(&digit) + display_width(&head_rest));
    // Prefer open-ask headline when waiting on review, live tail while
    // actively running/errored/chattering, and persistent session intent at rest.
    let preview = if row.ask
        && let Some(ask_h) = row.ask_headline.as_deref()
    {
        ask_h
    } else if (row.running || row.errored || row.chatter)
        && let Some(live) = row.tail.as_deref()
    {
        live
    } else {
        row.intent
            .as_deref()
            .or(row.tail.as_deref())
            .unwrap_or("")
    };
    let tail = ellipsize(preview, remaining);
    let rest = format!("{head_rest}{tail}");
    let used = display_width(&head_lead) + display_width(&digit) + display_width(&rest);
    let fill = " ".repeat(width.saturating_sub(used));

    let body = if selected {
        palette.copy_selection()
    } else if row.errored {
        palette.alarm()
    } else if is_current {
        palette.status().add_modifier(Modifier::BOLD)
    } else {
        palette.status()
    };
    // RECENT's digits read dimmer than ACTIVE's: same seats, one step
    // further from the well.
    let digit_style = if selected || row.errored {
        body
    } else if band == RowBand::Recent {
        palette.divider()
    } else {
        palette.status().add_modifier(Modifier::BOLD)
    };
    Line::from(vec![
        Span::styled(head_lead, body),
        Span::styled(digit, digit_style),
        Span::styled(format!("{rest}{fill}"), body),
    ])
}

fn push_section_rows(
    lines: &mut Vec<Line<'static>>,
    selected_line: &mut Option<usize>,
    rows: &[&Row],
    band: RowBand,
    cursor: Option<usize>,
    current: Option<ContextId>,
    layout: &RowLayout<'_>,
) {
    for (i, row) in rows.iter().enumerate() {
        let selected = cursor == Some(i);
        if selected {
            *selected_line = Some(lines.len());
        }
        lines.push(fullscreen_row_line(row, band, selected, current == Some(row.context_id), layout));
    }
}

fn fullscreen_list_lines(
    model: &PickerModel,
    current: Option<ContextId>,
    width: usize,
    palette: &Palette,
) -> (Vec<Line<'static>>, Option<usize>) {
    let mut lines = Vec::new();
    let mut selected_line = None;

    if model.horizon_open {
        let rows = model.visible_horizon();
        let layout = RowLayout { label_w: label_width(&rows), performer_w: performer_width(&rows), width, palette };
        push_section_rows(&mut lines, &mut selected_line, &rows, RowBand::Horizon, Some(model.index), current, &layout);
        if rows.is_empty() {
            lines.push(Line::from(Span::styled("  (no contexts in horizon)", palette.divider())));
        }
        return (lines, selected_line);
    }

    let active = model.visible_active();
    let recent = model.visible_recent();
    let both: Vec<&Row> = active.iter().chain(recent.iter()).copied().collect();
    let layout = RowLayout { label_w: label_width(&both), performer_w: performer_width(&both), width, palette };
    let cursor_in = |section: Section| (model.section == section).then_some(model.index);

    lines.push(Line::from(Span::styled("ACTIVE", palette.divider().add_modifier(Modifier::BOLD))));
    if active.is_empty() {
        lines.push(Line::from(Span::styled("  (none)", palette.divider())));
    } else {
        push_section_rows(&mut lines, &mut selected_line, &active, RowBand::Active, cursor_in(Section::Active), current, &layout);
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled("RECENT", palette.divider().add_modifier(Modifier::BOLD))));
    if recent.is_empty() {
        lines.push(Line::from(Span::styled("  (none)", palette.divider())));
    } else {
        push_section_rows(&mut lines, &mut selected_line, &recent, RowBand::Recent, cursor_in(Section::Recent), current, &layout);
    }

    let beyond = model.visible_horizon().len();
    if beyond > 0 {
        lines.push(Line::from(Span::styled(format!("  +{beyond} beyond the horizon (press h)"), palette.divider())));
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled("TRACKS", palette.divider().add_modifier(Modifier::BOLD))));
    let tracks = model.visible_tracks();
    if tracks.is_empty() {
        lines.push(Line::from(Span::styled("  (no tracks)", palette.divider())));
    } else {
        let id_w = tracks.iter().map(|t| display_width(&t.id)).max().unwrap_or(0).clamp(6, 16);
        for (i, track) in tracks.iter().enumerate() {
            let selected = cursor_in(Section::Tracks) == Some(i);
            if selected {
                selected_line = Some(lines.len());
            }
            let mut line = track_row_line(track, selected, id_w, width, palette);
            if selected {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                let fill = width.saturating_sub(display_width(&text));
                line = Line::from(Span::styled(format!("{text}{}", " ".repeat(fill)), palette.copy_selection()));
            }
            lines.push(line);
        }
    }

    (lines, selected_line)
}

fn fullscreen_detail_lines(
    model: &PickerModel,
    detail: Option<&ContextInfo>,
    width: usize,
    tall: bool,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(Span::styled("─".repeat(width), palette.divider()))];
    let Some(info) = detail else {
        lines.push(Line::from(Span::styled("  (nothing selected)", palette.divider())));
        return lines;
    };
    let label = if info.label.is_empty() { info.id.short() } else { info.label.clone() };
    let performer = info.performer.as_deref().unwrap_or(crate::app::NO_PERFORMER);
    let model_name = kaijutsu_present::context::model_route(&info.provider, &info.model, info.hud.model_effort.as_deref())
        .unwrap_or_else(|| "-".into());
    let tokens = info
        .context_used_tokens
        .map(|used| {
            crate::status::TokenFigure { used, window: info.context_window }
                .figure()
                .text
        })
        .unwrap_or_else(|| "—".to_string());
    let cost = info
        .cost
        .as_ref()
        .and_then(crate::status::cost_figure)
        .map(|f| f.text)
        .unwrap_or_else(|| "—".to_string());
    // Each role's cost outside the context's turns follows the context's own.
    let side: String = info
        .side_costs
        .iter()
        .filter_map(|(role, cost)| crate::status::cost_figure(cost).map(|f| format!(" · {role} {}", f.text)))
        .collect();
    // Placement state rides after the performer so the row stays one line.
    let placement: String = [
        (info.paused_at.is_some(), "paused"),
        (info.concluded_at.is_some(), "concluded"),
        (info.demoted_at.is_some(), "demoted"),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, word)| format!(" · {word}"))
    .collect();
    let row1 = format!("  {label} ({}) · {performer}{placement} · {model_name} · {tokens} · {cost}{side}", info.id.short());
    lines.push(Line::from(Span::styled(ellipsize(&row1, width), palette.compose())));

    let sel_row = model.selected_row();
    let intent = sel_row
        .and_then(|r| r.intent.as_deref())
        .or(info.top_block_preview.as_deref())
        .filter(|s| !s.is_empty());
    let latest = sel_row
        .and_then(|r| r.ask_headline.as_deref().or(r.tail.as_deref()))
        .filter(|s| !s.is_empty());

    if tall {
        let intent_line = format!("  intent: {}", intent.unwrap_or("—"));
        lines.push(Line::from(Span::styled(ellipsize(&intent_line, width), palette.status())));
        let latest_line = format!("  latest: {}", latest.or(intent).unwrap_or("—"));
        lines.push(Line::from(Span::styled(ellipsize(&latest_line, width), palette.divider())));
    } else {
        let summary_line = match (intent, latest) {
            (Some(i), _) => format!("  intent: {i}"),
            (None, Some(l)) => format!("  latest: {l}"),
            (None, None) => "  intent: —".to_string(),
        };
        lines.push(Line::from(Span::styled(ellipsize(&summary_line, width), palette.status())));
    }

    static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let home = HOME
        .get_or_init(|| dirs::home_dir().and_then(|p| p.into_os_string().into_string().ok()))
        .as_deref();
    let cwd = info
        .cwd
        .as_deref()
        .map(|p| kaijutsu_present::kaish::compact_path(&p.display().to_string(), home, width.saturating_sub(10).clamp(16, 48)))
        .unwrap_or_else(|| "—".to_string());
    let tags = if info.keywords.is_empty() {
        String::new()
    } else {
        let joined = info.keywords.iter().take(5).map(String::as_str).collect::<Vec<_>>().join(", ");
        format!("  ·  tags: {joined}")
    };
    let row_cwd = format!("  cwd: {cwd}{tags}");
    lines.push(Line::from(Span::styled(ellipsize(&row_cwd, width), palette.divider())));
    lines
}

impl PickerModel {
    fn selected_row(&self) -> Option<&Row> {
        if self.horizon_open {
            return self.visible_horizon().get(self.index).copied();
        }
        match self.section {
            Section::Active => self.visible_active().get(self.index).copied(),
            Section::Recent => self.visible_recent().get(self.index).copied(),
            Section::Tracks => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use kaijutsu_types::{BlockId, BlockSnapshotBuilder, PrincipalId};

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
            tracks,
            activity: &HashSet::new(),
            asks,
            tails: &PickerTails::new(),
            current,
            now_millis,
        })
    }

    fn refresh(model: &PickerModel, contexts: &[ContextInfo], tracks: &[TrackRow], now_millis: u64) -> PickerModel {
        model.refreshed(&PickerInputs {
            contexts,
            tracks,
            activity: &HashSet::new(),
            asks: &HashSet::new(),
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
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let palette = Palette::builtin();
        terminal.draw(|f| draw_fullscreen(f, model, current, None, notice, false, &palette)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn active_and_recent_split_matches_promotion_and_horizon_counts_the_rest() {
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
        assert_eq!(model.active.len(), 1);
        assert_eq!(model.active[0].context_id, promoted.id);
        assert_eq!(model.active[0].digit, Some(0));
        assert_eq!(model.recent.len(), 10, "RECENT caps at 10 seats");
        assert_eq!(model.horizon.len(), 2, "auto (11+1) minus RECENT's 10 seats spills 2 to the horizon");
    }

    #[test]
    fn seat_digits_run_across_active_then_recent_and_stop_at_ten() {
        let mut contexts = vec![promoted("a0", 2_000), promoted("a1", 1_000)];
        contexts.extend((0..9).map(|i| {
            let mut c = ctx(&format!("r{i}"));
            c.last_activity_at = Some(3_000 + i as u64);
            c
        }));
        let model = built(&contexts, &[], 5_000);
        assert_eq!(model.active.len(), 2);
        let digits: Vec<Option<usize>> = model.active.iter().chain(model.recent.iter()).map(|r| r.digit).collect();
        let want: Vec<Option<usize>> = (0..10).map(Some).chain(std::iter::once(None)).collect();
        assert_eq!(digits, want, "0-9 over ACTIVE then RECENT; the eleventh row has none");
        assert!(model.horizon.iter().all(|r| r.digit.is_none()));
    }

    #[test]
    fn a_digit_in_recent_switches_to_that_seat() {
        let a = promoted("a", 1_000);
        let r = ctx("r");
        let mut model = built(&[a.clone(), r.clone()], &[], 5_000);
        assert_eq!(model.recent[0].digit, Some(1));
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
        assert!(model.visible_recent().is_empty());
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
        assert_eq!(model.visible_active().len(), 2, "both labels contain 'kai'");
        model.filter = "kaish".to_string();
        let visible = model.visible_active();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].context_id, b.id);

        // A digit still resolves the original seat even though the filter
        // would hide it — digits address seats, not the filtered view.
        assert_eq!(model.handle_key(press(KeyCode::Char('0'))), Outcome::Switch(a.id));
    }

    #[test]
    fn tab_hops_to_the_next_non_empty_section_and_resets_the_index() {
        let a = promoted("a", 2_000);
        let b = promoted("b", 1_000);
        let r = ctx("r");
        let t = track("bass", a.id);
        let mut model = built(&[a, b, r], &[t], 5_000);
        key(&mut model, KeyCode::Char('j'));
        assert_eq!((model.section, model.index), (Section::Active, 1));
        key(&mut model, KeyCode::Tab);
        assert_eq!((model.section, model.index), (Section::Recent, 0));
        key(&mut model, KeyCode::Tab);
        assert_eq!((model.section, model.index), (Section::Tracks, 0));
        key(&mut model, KeyCode::Tab);
        assert_eq!((model.section, model.index), (Section::Active, 0));
        key(&mut model, KeyCode::BackTab);
        assert_eq!(model.section, Section::Tracks);
        key(&mut model, KeyCode::BackTab);
        assert_eq!(model.section, Section::Recent);
    }

    #[test]
    fn tab_skips_empty_sections_and_is_a_no_op_with_only_one() {
        let a = promoted("a", 1_000);
        let t = track("bass", a.id);
        let mut model = built(std::slice::from_ref(&a), &[t], 5_000);
        key(&mut model, KeyCode::Tab);
        assert_eq!(model.section, Section::Tracks, "RECENT is empty and skipped");
        key(&mut model, KeyCode::BackTab);
        assert_eq!(model.section, Section::Active);

        let mut only = built(&[a], &[], 5_000);
        key(&mut only, KeyCode::Tab);
        key(&mut only, KeyCode::BackTab);
        assert_eq!((only.section, only.index), (Section::Active, 0));
        let mut none = built(&[], &[], 0);
        key(&mut none, KeyCode::Tab);
        assert_eq!((none.section, none.index), (Section::Active, 0));
    }

    /// ACTIVE: a, b. RECENT: r. TRACKS: t. Four rows in one list.
    fn four_rows() -> (PickerModel, [ContextId; 3]) {
        let a = promoted("a", 2_000);
        let b = promoted("b", 1_000);
        let r = ctx("r");
        let t = track("t", r.id);
        let ids = [a.id, b.id, r.id];
        (built(&[a, b, r], &[t], 5_000), ids)
    }

    fn at(model: &PickerModel) -> (Section, usize) {
        (model.section, model.index)
    }

    #[test]
    fn j_and_k_walk_one_list_across_sections_and_wrap_at_the_ends() {
        let (mut model, _) = four_rows();
        let walk: Vec<(Section, usize)> = (0..4)
            .map(|_| {
                let here = at(&model);
                key(&mut model, KeyCode::Char('j'));
                here
            })
            .collect();
        assert_eq!(
            walk,
            [(Section::Active, 0), (Section::Active, 1), (Section::Recent, 0), (Section::Tracks, 0)]
        );
        assert_eq!(at(&model), (Section::Active, 0), "j from the last row wraps to the first");
        key(&mut model, KeyCode::Up);
        assert_eq!(at(&model), (Section::Tracks, 0), "k from the first row wraps to the last");
        key(&mut model, KeyCode::Char('k'));
        assert_eq!(at(&model), (Section::Recent, 0), "k crosses back into the section above");
        key(&mut model, KeyCode::Down);
        assert_eq!(at(&model), (Section::Tracks, 0));
    }

    #[test]
    fn paging_moves_ten_rows_and_clamps() {
        let mut contexts: Vec<ContextInfo> = (0..10).map(|i| promoted(&format!("p{i}"), 1_000 + i)).collect();
        contexts.extend((0..5).map(|i| ctx(&format!("r{i}"))));
        let mut model = built(&contexts, &[track("t", contexts[0].id)], 5_000);
        let total = model.visible_total();
        assert_eq!(total, 10 + 5 + 1);
        key(&mut model, KeyCode::PageDown);
        assert_eq!(model.flat_position(), 10);
        key(&mut model, KeyCode::PageDown);
        assert_eq!(model.flat_position(), total - 1, "PageDown clamps at the end");
        key(&mut model, KeyCode::PageUp);
        assert_eq!(model.flat_position(), total - 11);
        key(&mut model, KeyCode::PageUp);
        key(&mut model, KeyCode::PageUp);
        assert_eq!(at(&model), (Section::Active, 0), "PageUp clamps at the start");
    }

    #[test]
    fn home_g_and_end_capital_g_jump_across_sections() {
        let (mut model, _) = four_rows();
        key(&mut model, KeyCode::End);
        assert_eq!(at(&model), (Section::Tracks, 0));
        key(&mut model, KeyCode::Home);
        assert_eq!(at(&model), (Section::Active, 0));
        key(&mut model, KeyCode::Char('G'));
        assert_eq!(at(&model), (Section::Tracks, 0));
        key(&mut model, KeyCode::Char('g'));
        assert_eq!(at(&model), (Section::Active, 0));
    }

    #[test]
    fn navigation_skips_empty_sections() {
        let a = promoted("a", 1_000);
        let t = track("t", a.id);
        let mut model = built(&[a], &[t], 5_000);
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(at(&model), (Section::Tracks, 0), "RECENT is empty; j goes straight to TRACKS");
        key(&mut model, KeyCode::Char('j'));
        assert_eq!(at(&model), (Section::Active, 0));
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
        assert_eq!(model.section, Section::Recent);
        assert_eq!(model.selected_context(), Some(r.id));
        let on_a = built_with(&[a.clone(), r], &[], Some(a.id), &HashSet::new(), 5_000);
        assert_eq!(on_a.selected_context(), Some(a.id));
    }

    #[test]
    fn a_fresh_picker_never_strands_the_cursor_on_an_empty_section() {
        let r = ctx("r");
        let model = built(std::slice::from_ref(&r), &[], 5_000);
        assert!(model.active.is_empty());
        assert_eq!(at(&model), (Section::Recent, 0));
        assert_eq!(model.selected_context(), Some(r.id));

        let t = track("t", ContextId::new());
        let tracks_only = built(&[], &[t], 0);
        assert_eq!(at(&tracks_only), (Section::Tracks, 0));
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
        assert_eq!(model.section, Section::Recent);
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
    fn z_toggles_pause_by_the_rows_own_flag() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = Some(1_000);
        a.paused_at = Some(1_000);
        let mut model = built(std::slice::from_ref(&a), &[], 0);
        let outcome = model.handle_key(press(KeyCode::Char('z')));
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
    fn the_list_grows_with_the_row_count() {
        let palette = Palette::builtin();
        let empty = built(&[], &[], 0);
        let one = built(&[promoted("kaijutsu", 1_000)], &[], 0);
        let count = |m: &PickerModel| fullscreen_list_lines(m, None, 80, &palette).0.len();
        // The one row replaces ACTIVE's `(none)` placeholder and RECENT's stays.
        assert_eq!(count(&one), count(&empty));
        let two = built(&[promoted("kaijutsu", 1_000), promoted("kaish", 2_000)], &[], 0);
        assert!(count(&two) > count(&one));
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
        assert!(last.starts_with("j/k move"), "got {last:?}");
        assert!(last.contains("q close"), "got {last:?}");
    }

    #[test]
    fn the_screen_shows_flush_left_active_rows() {
        let mut a = promoted("kaijutsu", 1_000);
        a.live_status = Status::Running;
        let model = built(&[a], &[], 1_004_000);
        let screen = drawn(&model, None, None, 60, 14);
        assert!(screen[0].contains("CONTEXTS"), "{screen:?}");
        assert_eq!(screen[1], "ACTIVE");
        assert!(screen[2].starts_with("› 0 kaijutsu"), "got {:?}", screen[2]);
        assert!(screen[2].contains("running"), "got {:?}", screen[2]);
    }

    #[test]
    fn a_recent_row_carries_the_next_seat_digit_after_active() {
        let model = built(&[promoted("a", 1_000), ctx("r")], &[], 5_000);
        let screen = drawn(&model, None, None, 80, 14);
        let recent = screen.iter().position(|r| r == "RECENT").expect("RECENT header");
        assert!(screen[recent + 1].starts_with("  1 r"), "got {:?}", screen[recent + 1]);
    }

    #[test]
    fn recent_digits_are_drawn_dimmer_than_active_digits_unless_selected() {
        let palette = Palette::builtin();
        // The cursor starts on ACTIVE's first row; the digits under test are
        // the rows below it.
        let model = built(&[promoted("a0", 1_000), promoted("a1", 2_000), ctx("r")], &[], 5_000);
        let (lines, _) = fullscreen_list_lines(&model, None, 80, &palette);
        let digit_span = |needle: &str| {
            let line = lines.iter().find(|l| l.spans.iter().any(|s| s.content.contains(needle))).expect(needle);
            line.spans[1].clone()
        };
        let active = digit_span(" a1 ");
        let recent = digit_span(" r ");
        assert_eq!(active.content, "1");
        assert_eq!(recent.content, "2");
        assert_eq!(recent.style, palette.divider());
        assert_eq!(active.style, palette.status().add_modifier(Modifier::BOLD));
        // The selected row (ACTIVE 0) is one style across the line.
        let selected = lines.iter().find(|l| l.spans[0].content.starts_with('›')).expect("selected row");
        assert!(selected.spans.iter().all(|s| s.style == palette.copy_selection()));
    }

    #[test]
    fn the_state_column_is_nine_wide_and_follows_precedence() {
        let mut base = row_from(
            &ctx("x"),
            None,
            &PickerInputs {
                contexts: &[],
                tracks: &[],
                activity: &HashSet::new(),
                asks: &HashSet::new(),
                tails: &PickerTails::new(),
                current: None,
                now_millis: 0,
            },
        );
        assert_eq!(state_label(&base), "idle     ");
        base.demoted = true;
        assert_eq!(state_label(&base), "demoted  ");
        base.concluded = true;
        assert_eq!(state_label(&base), "concluded");
        base.paused = true;
        assert_eq!(state_label(&base), "paused   ");
        base.running = true;
        assert_eq!(state_label(&base), "running  ");
        base.errored = true;
        assert_eq!(state_label(&base), "error    ");
        assert!(["error    ", "running  ", "paused   ", "concluded", "demoted  ", "idle     "]
            .iter()
            .all(|s| display_width(s) == 9));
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
        assert!(built(&[row], &[], 5_000).active[0].running);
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
        let of = |id| model.active.iter().find(|r| r.context_id == id).unwrap().running;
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
        assert!(model.active.iter().find(|r| r.context_id == a.id).unwrap().ask);
        assert_eq!(model.active.iter().filter(|r| r.ask).count(), 1);
        let screen = drawn(&model, None, None, 100, 16);
        let line = screen.iter().find(|r| r.contains("asker")).unwrap();
        assert!(line.contains(" ! "), "the ask flag shows: {line:?}");
        let other = screen.iter().find(|r| r.contains("quiet")).unwrap();
        assert!(!other.contains('!'), "{other:?}");
    }

    #[test]
    fn the_flag_cell_keeps_chatter_and_ask_both_visible() {
        let palette = Palette::builtin();
        let mut tails = PickerTails::new();
        let a = promoted("both", 1_000);
        tails.observe(
            &ServerEvent::BlockInserted { context_id: a.id, block: Box::new(block(BlockKind::Text, Role::Model, "hi")) },
            5_000,
        );
        let asks: HashSet<ContextId> = [a.id].into();
        let model = PickerModel::build(&PickerInputs {
            contexts: std::slice::from_ref(&a),
            tracks: &[],
            activity: &HashSet::new(),
            asks: &asks,
            tails: &tails,
            current: None,
            now_millis: 5_000,
        });
        let layout = RowLayout { label_w: 8, performer_w: 6, width: 80, palette: &palette };
        let line = fullscreen_row_line(&model.active[0], RowBand::Active, false, false, &layout);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("●!"), "{text:?}");
    }

    #[test]
    fn the_detail_pane_names_a_paused_concluded_or_demoted_context() {
        let palette = Palette::builtin();
        let mut c = ctx("x");
        c.paused_at = Some(1);
        c.demoted_at = Some(1);
        c.top_block_preview = Some("rethink tui status bar".into());
        c.keywords = vec!["tui".into(), "otel".into()];
        let model = built(std::slice::from_ref(&c), &[], 0);
        let lines = fullscreen_detail_lines(&model, Some(&c), 120, true, &palette);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(text[1].contains("paused") && text[1].contains("demoted"), "{text:?}");
        assert!(text[2].contains("intent: rethink tui status bar"), "{text:?}");
        assert!(text[4].contains("tags: tui, otel"), "{text:?}");

        c.paused_at = None;
        c.demoted_at = None;
        let lines = fullscreen_detail_lines(&model, Some(&c), 120, false, &palette);
        let row1: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!row1.contains("paused") && !row1.contains("demoted"), "{row1:?}");
    }
    /// A demoted context sits in the horizon alongside a promoted one in ACTIVE.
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
    fn placement_verbs_work_on_the_horizon_row() {
        let (mut model, _, gone) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        for (verb, sub) in [('p', "promote"), ('d', "demote"), ('z', "pause"), ('c', "conclude"), ('a', "archive")] {
            assert_eq!(
                key(&mut model, KeyCode::Char(verb)),
                Outcome::Placement { context_id: gone, argv: vec!["context".into(), sub.into(), gone.to_hex()] },
                "{verb}"
            );
        }
    }

    #[test]
    fn a_paused_horizon_row_resumes_and_a_latch_confirms_in_the_horizon() {
        let mut gone = ctx("gone");
        gone.demoted_at = Some(9_000);
        gone.paused_at = Some(9_000);
        let mut model = built(std::slice::from_ref(&gone), &[], 5_000);
        key(&mut model, KeyCode::Char('h'));
        assert_eq!(
            key(&mut model, KeyCode::Char('z')),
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
        let visible = |m: &PickerModel| m.visible_active().iter().map(|r| r.context_id).collect::<Vec<_>>();
        model.filter = "ALPH".into();
        assert_eq!(visible(&model), [a.id], "label, any case");
        model.filter = "claud".into();
        assert_eq!(visible(&model), [a.id], "performer");
        model.filter = b.id.short().to_uppercase();
        assert_eq!(visible(&model), [b.id], "short id");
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
        assert_eq!(model.visible_tracks(), [&lead]);
        assert!(model.visible_active().is_empty());
        assert_eq!((model.section, model.index), (Section::Tracks, 0), "the cursor left the emptied ACTIVE");
        assert_eq!(model.selected_context(), Some(lead.score_context_id));
        assert_eq!(key(&mut model, KeyCode::Enter), Outcome::Switch(lead.score_context_id));
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[0].contains("0 active · 0 recent · 0 horizon · 1 tracks"), "{:?}", screen[0]);
        assert!(screen.iter().any(|r| r.contains("lead")) && !screen.iter().any(|r| r.contains("bass")), "{screen:?}");
    }

    #[test]
    fn editing_the_filter_snaps_the_cursor_onto_a_section_with_matches() {
        let a = promoted("alpha", 1_000);
        let r = ctx("recent-one");
        let mut model = built(&[a, r.clone()], &[], 5_000);
        assert_eq!(model.section, Section::Active);
        key(&mut model, KeyCode::Char('/'));
        typed(&mut model, "recent");
        assert_eq!((model.section, model.index), (Section::Recent, 0));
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
        assert_eq!(model.section, Section::Recent);
        assert_eq!(key(&mut model, KeyCode::Esc), Outcome::None);
        assert!(!model.filter_editing() && model.filter.is_empty());
        assert!(model.selected_context().is_some());
    }

    #[test]
    fn the_header_counts_follow_the_filter_in_all_four_categories() {
        let a = promoted("keep-a", 1_000);
        let r = ctx("keep-r");
        let mut gone = ctx("keep-h");
        gone.demoted_at = Some(9_000);
        let other = promoted("drop", 2_000);
        let t = track("keep-t", a.id);
        let mut model = built(&[a, r, gone, other], &[t, track("drop-t", ContextId::new())], 5_000);
        let header = |m: &PickerModel| fullscreen_header(m, 120, &Palette::builtin()).0.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert!(header(&model).contains("2 active · 1 recent · 1 horizon · 2 tracks"), "{}", header(&model));
        model.filter = "keep".into();
        assert!(header(&model).contains("1 active · 1 recent · 1 horizon · 1 tracks"), "{}", header(&model));
        model.filter = "zzz".into();
        assert!(header(&model).contains("0 active · 0 recent · 0 horizon · 0 tracks"), "{}", header(&model));
        let screen = drawn(&model, None, None, 100, 16);
        assert!(!screen.iter().any(|r| r.contains("beyond the horizon")), "{screen:?}");
        model.filter = "keep".into();
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen.iter().any(|r| r.contains("+1 beyond the horizon (press h)")), "{screen:?}");
    }

    #[test]
    fn the_horizon_title_counts_the_filtered_rows_of_the_whole() {
        let (mut model, ..) = with_one_in_the_horizon();
        key(&mut model, KeyCode::Char('h'));
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[0].contains("HORIZON  1 of 1"), "{:?}", screen[0]);
        model.filter = "zzz".into();
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen[0].contains("HORIZON  0 of 1"), "{:?}", screen[0]);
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
    fn the_footer_hints_follow_the_mode() {
        let (mut model, ..) = with_one_in_the_horizon();
        let wide = |m: &PickerModel| drawn(m, None, None, 160, 16).last().cloned().unwrap();
        let narrow = |m: &PickerModel| drawn(m, None, None, 70, 16).last().cloned().unwrap();
        assert!(wide(&model).starts_with("j/k move  Tab section"), "{:?}", wide(&model));
        assert!(wide(&model).contains("0-9 seat") && wide(&model).contains("q close"));
        assert!(narrow(&model).starts_with("j/k move  Enter switch  / filter"), "{:?}", narrow(&model));
        assert!(narrow(&model).contains("q close"), "{:?}", narrow(&model));

        key(&mut model, KeyCode::Char('h'));
        assert!(wide(&model).contains("c conclude") && wide(&model).contains("h/Esc back"), "{:?}", wide(&model));
        assert!(!wide(&model).contains("0-9"), "the horizon has no digits: {:?}", wide(&model));
        assert_eq!(narrow(&model), KEY_LINE_HORIZON_SHORT);
        key(&mut model, KeyCode::Char('h'));

        key(&mut model, KeyCode::Char('/'));
        assert_eq!(wide(&model), KEY_LINE_FILTERING);
        assert_eq!(narrow(&model), KEY_LINE_FILTERING);
        typed(&mut model, "al");
        key(&mut model, KeyCode::Enter);
        assert!(wide(&model).contains("Esc clear filter") && !wide(&model).contains("Esc dismiss"), "{:?}", wide(&model));
    }

    #[test]
    fn a_notice_replaces_the_hints_but_not_the_screen() {
        let (model, ..) = with_one_in_the_horizon();
        let screen = drawn(&model, None, Some("placement failed"), 100, 16);
        assert_eq!(screen.last().unwrap(), "placement failed");
        let screen = drawn(&model, None, None, 100, 16);
        assert!(screen.last().unwrap().starts_with("j/k move"));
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
        assert_eq!((model.section, model.index), (Section::Recent, 0));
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
    fn a_refresh_follows_the_selected_row_into_active_after_a_promote() {
        let mut a = ctx("kaijutsu");
        a.promoted_at = None;
        let b = ctx("kaish");
        let mut model = built(&[a.clone(), b.clone()], &[], 0);
        model.handle_key(press(KeyCode::Tab)); // RECENT
        model.handle_key(press(KeyCode::Char('j')));
        assert_eq!(model.selected_context(), Some(b.id), "cursor on b in RECENT");

        // The kernel promoted b: it moves to ACTIVE seat 0.
        let mut promoted = b.clone();
        promoted.promoted_at = Some(1_000);
        let model = refresh(&model, &[a.clone(), promoted], &[], 0);
        assert_eq!(model.section, Section::Active);
        assert_eq!(model.selected_context(), Some(b.id), "cursor followed b into ACTIVE");
        assert_eq!(model.active[model.index].digit, Some(0));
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
        assert_eq!(model.section, Section::Active);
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
        model.handle_key(press(KeyCode::Tab)); // RECENT is empty: straight to TRACKS
        assert_eq!(model.section, Section::Tracks);
        assert_eq!(model.selected_context(), Some(score.id));

        let model = refresh(&model, &[score.clone()], &[track], 0);
        assert_eq!(model.section, Section::Tracks, "the cursor did not jump to the ACTIVE row of the same id");
        assert_eq!(model.index, 0);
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
            tracks: &[],
            activity: &HashSet::new(),
            asks: &HashSet::new(),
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
        assert_eq!(model.visible_active().len(), 2);
        assert_eq!(model.visible_recent().len(), 1);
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
