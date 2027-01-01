//! Status line: current context, `Ctrl+A Ctrl+A` bounce target, and off-screen
//! activity rollup on the left; mode, tokens, cost, last-turn age, beat clock,
//! and connection trouble on the right.
//!
//! Pure: every figure is computed from caller-provided inputs and `now`.

use std::time::Duration;

use kaijutsu_client::{ConnectionStatus, ContextCost, ContextInfo};
use ratatui::text::{Line, Span};

use crate::present::Palette;

/// How much attention a figure is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Ok,
    Warning,
    Alarm,
}

/// One rendered status-line figure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Figure {
    pub text: String,
    pub severity: Severity,
}

impl Figure {
    fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            severity: Severity::Ok,
        }
    }

    fn at(severity: Severity, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            severity,
        }
    }

    fn span_for(&self, palette: &Palette, highlight: bool, is_mode: bool) -> Span<'static> {
        let style = if is_mode {
            palette.status_mode(&self.text)
        } else if highlight && self.severity == Severity::Ok {
            palette.status_active()
        } else {
            match self.severity {
                Severity::Ok => palette.status_bar(),
                Severity::Warning => palette.status_warning(),
                Severity::Alarm => palette.status_alarm(),
            }
        };
        Span::styled(self.text.clone(), style)
    }
}

/// Turn-age and cache-TTL health for one context, from the last completed LLM call.
///
/// Every field is `None` when the kernel reported `0`, which means unknown —
/// an age is never dressed up as an expiry and a share is never guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheHealth {
    /// Age of the last completed call.
    pub age: Option<Duration>,
    /// The TTL that call's cache breakpoints chose (300s ephemeral, 3600s
    /// extended). `None` when the provider path emitted no `cache_control`.
    pub ttl: Option<Duration>,
    /// The cached share of the last call's prompt, in whole percent.
    pub cached_share: Option<u32>,
}

/// Read cache health off a `ContextInfo`. `now_millis` is unix milliseconds,
/// the same base `last_call_at` carries.
///
/// The cached share's denominator is `input_tokens` — the last call's whole
/// prompt, cache traffic included — so a long completion does not pull it down.
pub fn cache_health(info: &ContextInfo, now_millis: u64) -> CacheHealth {
    let age = info
        .last_call_at
        .map(|at| Duration::from_millis(now_millis.saturating_sub(at)));
    let ttl = info.cache_ttl_secs.map(Duration::from_secs);
    let cached_share = match (info.cache_read_tokens, info.input_tokens) {
        (Some(read), Some(total)) if total > 0 => Some(((read * 100) / total) as u32),
        _ => None,
    };
    CacheHealth {
        age,
        ttl,
        cached_share,
    }
}

impl CacheHealth {
    /// `4m`, `1h04m`, or `6m ✗` past the TTL; `None` before any call so an
    /// unused context carries no placeholder dash. Whole minutes: seconds
    /// ticking beside the prompt were a distraction.
    ///
    /// The segment warns past 80% of the TTL and alarms past it. With no TTL
    /// known the age stands alone and never warns — there is nothing to be
    /// past.
    pub fn age_figure(&self) -> Option<Figure> {
        let age = self.age?;
        let age_text = format_minutes(age);
        let fig = match self.ttl {
            None => Figure::ok(age_text),
            Some(ttl) if age > ttl => Figure::at(Severity::Alarm, format!("{age_text} ✗")),
            Some(ttl) => {
                let warn = age.as_secs() * 100 >= ttl.as_secs() * 80;
                let severity = if warn { Severity::Warning } else { Severity::Ok };
                Figure::at(severity, age_text)
            }
        };
        Some(fig)
    }
}

/// `0m`, `4m`, `1h04m` — whole minutes, for the status line.
fn format_minutes(age: Duration) -> String {
    let mins = age.as_secs() / 60;
    if mins >= 60 {
        format!("{}h{:02}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
    }
}

/// `4m12s`, `17s`, `1h04m`.
pub(crate) fn format_age(age: Duration) -> String {
    let secs = age.as_secs();
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// The context currently on screen: `kaijutsu*` (or `kaijutsu*!` when an ask
/// is open on it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HereCell {
    pub label: String,
    pub ask: bool,
}

impl HereCell {
    pub fn text(&self) -> String {
        if self.ask {
            format!("{}*!", self.label)
        } else {
            format!("{}*", self.label)
        }
    }

    fn ellipsized_text(&self, room: usize) -> String {
        let suffix = if self.ask { "*!" } else { "*" };
        let suffix_w = suffix.len();
        if room <= suffix_w {
            return crate::width::clip_cols(&self.text(), room);
        }
        format!("{}{suffix}", crate::width::ellipsize(&self.label, room - suffix_w))
    }
}

/// The `Ctrl+A Ctrl+A` previous context: `↔ scout@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BounceCell {
    pub label: String,
    /// `◐` — a turn is running there right now.
    pub running: bool,
    /// `@` — activity since you last looked.
    pub activity: bool,
    /// `!` — an ask is waiting there.
    pub ask: bool,
}

impl BounceCell {
    pub fn text(&self) -> String {
        let mut flags = String::new();
        if self.running {
            flags.push('◐');
        }
        if self.activity {
            flags.push('@');
        }
        if self.ask {
            flags.push('!');
        }
        format!("↔ {}{flags}", self.label)
    }
}

/// Compact mode word right of `│`, stripping vim's `-- ` / ` --` framing.
pub fn format_mode(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('-').trim();
    match trimmed {
        "" => String::new(),
        "VISUAL LINE" => "V-LINE".to_string(),
        "VISUAL BLOCK" => "V-BLOCK".to_string(),
        other => other.to_string(),
    }
}

/// One- or two-letter mode abbreviation (`N`, `I`, `V`, `VL`, `VB`, `R`) used
/// when a narrow terminal needs the 5–6 extra columns for gauges.
pub fn short_mode(formatted: &str) -> &str {
    match formatted {
        "NORMAL" => "N",
        "INSERT" => "I",
        "VISUAL" => "V",
        "V-LINE" => "VL",
        "V-BLOCK" => "VB",
        "REPLACE" => "R",
        other => other,
    }
}

/// Everything the status line draws.
#[derive(Debug, Clone, Default)]
pub struct StatusModel {
    pub here: Option<HereCell>,
    pub previous: Option<BounceCell>,
    /// Live contexts outside `here` and `previous` with an active turn (`◐`).
    pub other_running: usize,
    /// Watched contexts outside `here` and `previous` with unread activity (`@`).
    pub other_activity: usize,
    /// Vi mode of the draft (`-- INSERT --`, `-- NORMAL --`, or `NORMAL`).
    pub mode: String,
    /// Last completed call's tokens against the model's window.
    pub tokens: Option<TokenFigure>,
    /// What the context's turns have cost (`kj price`). `None` before any
    /// call is recorded.
    pub cost: Option<ContextCost>,
    /// What guardians, judges and other calls about the context have cost,
    /// outside its turns. Not part of `cost`.
    pub side_cost: Option<ContextCost>,
    pub cache: CacheHealth,
    /// Pending asks across every context. Rendered `!n`.
    pub pending_asks: usize,
    pub connection: Option<ConnectionStatus>,
    /// Transient notice replacing the left cluster until the next keystroke.
    pub notice: Option<String>,
    /// `bar.beat` + pulse for the playing track, or `None` when stopped.
    pub track: Option<TrackFigure>,
    /// Present when the kaish REPL surface is active; swaps the right-hand
    /// token/cost/age figures for `$?` (`kaish · cwd · jobs` rides Row -3).
    pub repl: Option<ReplStatus>,
}

/// REPL-mode right-hand status bar figures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplStatus {
    pub exit_code: i32,
}

/// Tokens the last completed call used, and the window it ran against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenFigure {
    pub used: u64,
    /// `None` when the model's window is unconfigured.
    pub window: Option<u64>,
}

impl TokenFigure {
    /// `17.3/128k`, or `17.3k` with no window known. Both in thousands, the
    /// unit once. A window of a million or more puts each half in its own
    /// unit: `234k/1M`. Warns past 75% of the window, alarms past 90%.
    pub fn figure(&self) -> Figure {
        self.render(false)
    }

    fn render(&self, tenths: bool) -> Figure {
        let own_unit = self.window.is_none_or(|window| window >= 1_000_000);
        let used = if tenths && (100_000..1_000_000).contains(&self.used) {
            let unit = if own_unit { "k" } else { "" };
            format!("{}.{}{unit}", self.used / 1000, self.used / 100 % 10)
        } else if own_unit {
            format_count(self.used)
        } else {
            format_k(self.used, false)
        };
        let text = match self.window {
            Some(window) => format!("{used}/{}", format_count(window)),
            None => used,
        };
        let severity = match self.window {
            Some(window) if window > 0 && self.used * 100 >= window * 90 => Severity::Alarm,
            Some(window) if window > 0 && self.used * 100 >= window * 75 => Severity::Warning,
            _ => Severity::Ok,
        };
        Figure::at(severity, text)
    }
}

/// `17.3k`, `234k`, `1.2M`, `1M`: thousands as in [`format_k`], millions with
/// one decimal that drops when it would be `.0`. The unit is always written.
fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        let tenths = (n + 50_000) / 100_000;
        if tenths.is_multiple_of(10) {
            format!("{}M", tenths / 10)
        } else {
            format!("{}.{}M", tenths / 10, tenths % 10)
        }
    } else {
        format_k(n, true)
    }
}

/// The context's cost: `$1.24`, `$0.042` under ten cents, `$123` from a
/// hundred dollars. A `+` after the amount says some calls had no price, so
/// the cost is at least that; `None` when no call had a price (`priced_calls == 0`),
/// so an unpriced model renders nothing instead of `$?`.
pub fn cost_figure(cost: &ContextCost) -> Option<Figure> {
    if cost.priced_calls == 0 {
        return None;
    }
    let amount = kaijutsu_types::format_micro_dollars(cost.micros);
    let at_least = if cost.unpriced_calls > 0 { "+" } else { "" };
    Some(Figure::ok(format!("{amount}{at_least}")))
}

/// What starts the figure for cost outside the context's turns.
const SIDE_COST: &str = "side ";

/// The costs of every role added up; `None` when there are none.
pub fn side_cost_total(costs: &[(String, ContextCost)]) -> Option<ContextCost> {
    costs.iter().map(|(_, cost)| *cost).reduce(|a, b| ContextCost {
        micros: a.micros.saturating_add(b.micros),
        priced_calls: a.priced_calls + b.priced_calls,
        unpriced_calls: a.unpriced_calls + b.unpriced_calls,
    })
}

/// `side $0.03`: cost outside the context's turns. Absent when nothing was
/// spent, so a judge on a free local model adds no figure.
fn side_cost_figure(cost: &ContextCost) -> Option<Figure> {
    if cost.micros == 0 {
        return None;
    }
    cost_figure(cost).map(|f| Figure::ok(format!("{SIDE_COST}{}", f.text)))
}

/// `17.3` / `128` / `1.2M`-free: thousands with one decimal under 100k,
/// whole thousands above; `unit` appends the `k`.
fn format_k(n: u64, unit: bool) -> String {
    let k = if unit { "k" } else { "" };
    if n < 100_000 {
        format!("{:.1}{k}", n as f64 / 1000.0)
    } else {
        format!("{}{k}", n / 1000)
    }
}

/// The status line's `17.3 ●` figure: bar.beat from the last `listTracks`
/// poll, pulse from the phasor's live envelope at redraw time — the same
/// `bar`/`beat` [`crate::picker::bar_beat`] derives, so the picker's TRACKS
/// row and this figure never disagree about which beat a track is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackFigure {
    pub bar: u64,
    pub beat: u64,
    /// Whether the phasor's envelope is over the beat threshold right now —
    /// `●` on the beat, `○` between beats.
    pub pulse: bool,
}

impl TrackFigure {
    fn figure(&self) -> Figure {
        let glyph = if self.pulse { "●" } else { "○" };
        Figure::ok(format!("{}.{} {glyph}", self.bar, self.beat))
    }
}

impl StatusModel {
    /// Off-screen activity rollup (`+1◐ 2@`, `+1◐`, or `+2@`), when any
    /// context outside `here` and `previous` is running or unread.
    pub fn rollup_figure(&self) -> Option<Figure> {
        match (self.other_running, self.other_activity) {
            (0, 0) => None,
            (run, 0) => Some(Figure::ok(format!("+{run}◐"))),
            (0, act) => Some(Figure::ok(format!("+{act}@"))),
            (run, act) => Some(Figure::ok(format!("+{run}◐ {act}@"))),
        }
    }

    /// The left half: `here`, `↔ previous`, `+running/@` rollup, and `!asks`
    /// — or a notice when one is set.
    pub fn left_figures(&self) -> Vec<Figure> {
        if let Some(notice) = &self.notice {
            return vec![Figure::at(Severity::Warning, notice.clone())];
        }
        let mut figures = Vec::new();
        if let Some(here) = &self.here {
            let sev = if here.ask { Severity::Warning } else { Severity::Ok };
            figures.push(Figure::at(sev, here.text()));
        }
        if let Some(prev) = &self.previous {
            let sev = if prev.ask { Severity::Warning } else { Severity::Ok };
            figures.push(Figure::at(sev, prev.text()));
        }
        if let Some(rollup) = self.rollup_figure() {
            figures.push(rollup);
        }
        if self.pending_asks > 0 {
            figures.push(Figure::at(
                Severity::Warning,
                format!("!{}", self.pending_asks),
            ));
        }
        figures
    }

    /// The right half: separator, vi mode, tokens, cost, turn age, beat clock,
    /// and connection trouble.
    pub fn right_figures(&self) -> Vec<Figure> {
        self.right_with_gauge().0
    }

    fn right_with_gauge(&self) -> (Vec<Figure>, Option<usize>) {
        let mut figures = Vec::new();
        let mut gauge = None;
        // The separator stands left of the mode whatever else is shown,
        // so the eye finds the mode in the same place every time.
        figures.push(Figure::ok("│"));
        let mode = format_mode(&self.mode);
        if !mode.is_empty() {
            figures.push(Figure::ok(mode));
        }
        if let Some(repl) = &self.repl {
            if repl.exit_code == 0 {
                figures.push(Figure::ok("✓0"));
            } else {
                figures.push(Figure::at(Severity::Alarm, format!("✗{}", repl.exit_code)));
            }
            if let Some(track) = &self.track {
                figures.push(track.figure());
            }
        } else {
            if let Some(tokens) = &self.tokens {
                gauge = Some(figures.len());
                figures.push(tokens.figure());
            }
            if let Some(cost) = self.cost.as_ref().and_then(cost_figure) {
                figures.push(cost);
            }
            if let Some(side) = self.side_cost.as_ref().and_then(side_cost_figure) {
                figures.push(side);
            }
            if let Some(age) = self.cache.age_figure() {
                figures.push(age);
            }
            if let Some(track) = &self.track {
                figures.push(track.figure());
            }
        }
        // A healthy connection says nothing; only trouble earns a figure.
        if !matches!(self.connection, Some(ConnectionStatus::Connected { .. })) {
            figures.push(connection_figure(self.connection.as_ref()));
        }
        (figures, gauge)
    }
}

/// `● ok`, `◐ connecting`, `○ offline`, `✗ terminal`.
pub fn connection_figure(status: Option<&ConnectionStatus>) -> Figure {
    match status {
        Some(ConnectionStatus::Connected { .. }) => Figure::ok("● ok"),
        Some(ConnectionStatus::Connecting { .. }) => Figure::at(Severity::Warning, "◐ connecting"),
        Some(ConnectionStatus::Cooldown { .. }) => Figure::at(Severity::Warning, "◐ retrying"),
        Some(ConnectionStatus::Closing { .. }) => Figure::at(Severity::Warning, "◌ closing"),
        Some(ConnectionStatus::Suspended) => Figure::at(Severity::Warning, "○ suspended"),
        Some(ConnectionStatus::Terminal { .. }) => Figure::at(Severity::Alarm, "✗ terminal"),
        Some(ConnectionStatus::Idle) | None => Figure::at(Severity::Warning, "○ offline"),
    }
}

/// The status line, left figures pushed against the right ones.
///
/// When width is tight, the `side` cost goes first, and then:
/// 1. The mode word compacts (`NORMAL` → `N`) before gauges or context names drop.
/// 2. `↔ previous` drops before `here` or the `+running/@` rollup, because
///    off-screen activity signals are compact and harder to recover by eye.
/// 3. `here` ellipsizes (`long-name…*`) before giving up the rollup; `!asks`
///    rides beside `│` so open approval counts survive down to tiny widths.
pub fn status_line(model: &StatusModel, width: u16, palette: &Palette) -> Line<'static> {
    let width = usize::from(width.max(1));
    let mode_full = format_mode(&model.mode);
    let mut mode_rendered = mode_full.clone();

    let mut left = model.left_figures();
    let (mut right, mut gauge) = model.right_with_gauge();

    // Keep the ledger count beside the separator even as left items fall away.
    let show_asks = model.notice.is_none() && model.pending_asks > 0;
    if show_asks && let Some(asks) = left.pop() {
        right.insert(0, asks);
        gauge = gauge.map(|index| index + 1);
    }

    // Spend two spare cells on changes smaller than a thousand tokens, never
    // at the expense of a context label, the mode or another figure.
    let needed = join_width(&left) + join_width(&right) + 2;
    if needed + 2 <= width && let (Some(index), Some(tokens)) = (gauge, model.tokens) {
        right[index] = tokens.render(true);
    }

    if needed > width {
        right.retain(|f| !f.text.starts_with(SIDE_COST));
    }

    // Step 1: if crowded, abbreviate `NORMAL`/`INSERT` to `N`/`I` first.
    if !mode_full.is_empty() && join_width(&left) + join_width(&right) + 2 > width {
        let short = short_mode(&mode_full).to_string();
        if short != mode_full
            && let Some(fig) = right.iter_mut().find(|f| f.text == mode_full)
        {
            fig.text = short.clone();
            mode_rendered = short;
        }
    }

    if show_asks && join_width(&right) + 2 > width {
        right.truncate(1);
    }
    let right_w = join_width(&right);

    if right_w + 2 > width {
        if show_asks {
            return Line::styled(
                crate::width::clip_cols(&right[0].text, width),
                palette.status_warning(),
            );
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        if model.notice.is_none()
            && let Some(here) = &model.here
            && !left.is_empty()
        {
            left.truncate(1);
            left[0].text = here.ellipsized_text(width);
        } else if !left.is_empty() {
            left.truncate(1);
            left[0].text = crate::width::ellipsize(&left[0].text, width);
        }
        push_left_joined(&mut spans, &left, model.notice.is_none() && model.here.is_some(), palette);
        return Line::from(spans);
    }

    let room = width - right_w - 2;
    if model.notice.is_some() {
        if !left.is_empty() && join_width(&left) > room {
            left[0].text = crate::width::ellipsize(&left[0].text, room);
        }
    } else {
        // Drop `↔ previous` first when crowded (`left` is `[here?, prev?, rollup?]`).
        if model.previous.is_some() && join_width(&left) > room {
            let prev_idx = usize::from(model.here.is_some());
            if prev_idx < left.len() {
                left.remove(prev_idx);
            }
        }
        // Ellipsize `here` next while keeping any `+running/@` rollup intact.
        if let Some(here) = &model.here
            && !left.is_empty()
            && join_width(&left) > room
        {
            let tail_w = if left.len() > 1 {
                2 + join_width(&left[1..])
            } else {
                0
            };
            if room > tail_w + 3 {
                left[0].text = here.ellipsized_text(room - tail_w);
            } else {
                // Too narrow for both `here` and rollup: drop rollup, then fit `here`.
                left.truncate(1);
                if join_width(&left) > room {
                    if room >= 2 {
                        left[0].text = here.ellipsized_text(room);
                    } else {
                        left.clear();
                    }
                }
            }
        }
        while !left.is_empty() && join_width(&left) > room {
            left.pop();
        }
    }

    let left_w = join_width(&left);
    let highlight_first = model.notice.is_none() && model.here.is_some() && !left.is_empty();
    let mut spans: Vec<Span<'static>> = Vec::new();
    push_left_joined(&mut spans, &left, highlight_first, palette);
    spans.push(Span::styled(
        " ".repeat(width - left_w - right_w),
        palette.status_bar(),
    ));
    push_right_joined(&mut spans, &right, &mode_rendered, palette);
    Line::from(spans)
}

/// The armed-prefix legend, which replaces the compose row while `Ctrl+A` is
/// pending. `docs/input.md`, "The prefix table" — the chords this client
/// answers today, in that table's order.
pub fn legend_line(width: u16, palette: &Palette) -> Line<'static> {
    // Widest first; the first tier that fits wins, and the last is the floor.
    let tiers = [
        "Ctrl+A: 0-9 seat · c console · n/p step · Ctrl+A last · \" picker · b boards · t diagnostics · m stage · ' switch · A rename · r rotate · l ledger · s score · [ copy · ] paste · Esc cancel",
        "Ctrl+A: 0-9 · c console · n/p · ^A · \" pick · b · t · r rotate · l ledger · s · [ copy ] paste",
        "Ctrl+A: 0-9 · c console · ^A · \" pick · b · t",
    ];
    let width = usize::from(width.max(1));
    let text = tiers
        .iter()
        .find(|tier| tier.chars().count() <= width)
        .unwrap_or(&tiers[tiers.len() - 1]);
    Line::from(Span::styled(text.to_string(), palette.warning()))
}

fn join_width(figures: &[Figure]) -> usize {
    if figures.is_empty() {
        return 0;
    }
    figures
        .iter()
        .map(|f| crate::width::display_width(&f.text))
        .sum::<usize>()
        + 2 * (figures.len() - 1)
}

fn push_left_joined(
    spans: &mut Vec<Span<'static>>,
    figures: &[Figure],
    highlight_first: bool,
    palette: &Palette,
) {
    for (i, figure) in figures.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", palette.status_bar()));
        }
        spans.push(figure.span_for(palette, highlight_first && i == 0, false));
    }
}

fn push_right_joined(
    spans: &mut Vec<Span<'static>>,
    figures: &[Figure],
    mode_rendered: &str,
    palette: &Palette,
) {
    for (i, figure) in figures.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", palette.status_bar()));
        }
        let is_mode = !mode_rendered.is_empty() && figure.text == mode_rendered;
        spans.push(figure.span_for(palette, false, is_mode));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::ContextId;

    fn info() -> ContextInfo {
        ContextInfo {
            id: ContextId::new(),
            label: "kaijutsu".to_string(),
            forked_from: None,
            provider: String::new(),
            model: "deepseek-v4".to_string(),
            created_at: 1_000,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: kaijutsu_types::Status::Pending,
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

    fn text(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_context_that_never_called_a_model_omits_age() {
        let health = cache_health(&info(), 10_000);
        assert_eq!(health.age_figure(), None);
    }

    #[test]
    fn last_call_at_is_unix_milliseconds() {
        let mut c = info();
        c.last_call_at = Some(1_000_000);
        // 252 seconds later, in milliseconds.
        let health = cache_health(&c, 1_252_000);
        assert_eq!(health.age, Some(Duration::from_secs(252)));
        assert_eq!(health.age_figure().unwrap().text, "4m");
    }

    #[test]
    fn an_age_with_no_ttl_never_warns() {
        let mut c = info();
        c.last_call_at = Some(0);
        let health = cache_health(&c, 3_600_000);
        let fig = health.age_figure().unwrap();
        assert_eq!(fig.severity, Severity::Ok);
        assert_eq!(fig.text, "1h00m");
    }

    #[test]
    fn a_known_ttl_warns_past_eighty_percent_and_alarms_past_expiry() {
        let mut c = info();
        c.last_call_at = Some(0);
        c.cache_ttl_secs = Some(300);
        let ok = cache_health(&c, 60_000).age_figure().unwrap();
        assert_eq!((ok.text.as_str(), ok.severity), ("1m", Severity::Ok));

        let warn = cache_health(&c, 240_000).age_figure().unwrap();
        assert_eq!((warn.text.as_str(), warn.severity), ("4m", Severity::Warning));

        let expired = cache_health(&c, 361_000).age_figure().unwrap();
        assert_eq!((expired.text.as_str(), expired.severity), ("6m ✗", Severity::Alarm));
    }

    /// The share's denominator is the last call's prompt, not its fill: a
    /// long completion must not pull the share down.
    #[test]
    fn the_cached_share_is_read_over_the_last_calls_prompt() {
        let mut c = info();
        c.cache_read_tokens = Some(900);
        c.input_tokens = Some(1_000);
        c.context_used_tokens = Some(1_800);
        assert_eq!(cache_health(&c, 0).cached_share, Some(90));
        c.input_tokens = None;
        assert_eq!(cache_health(&c, 0).cached_share, None);
        c.input_tokens = Some(0);
        assert_eq!(cache_health(&c, 0).cached_share, None);
    }

    #[test]
    fn here_and_bounce_flags_render_in_order() {
        assert_eq!(HereCell { label: "kaijutsu".into(), ask: false }.text(), "kaijutsu*");
        assert_eq!(HereCell { label: "kaijutsu".into(), ask: true }.text(), "kaijutsu*!");
        let prev = BounceCell {
            label: "kaish".into(),
            running: true,
            activity: true,
            ask: true,
        };
        assert_eq!(prev.text(), "↔ kaish◐@!");
    }

    #[test]
    fn mode_strips_dashes_and_compacts_when_squeezed() {
        assert_eq!(format_mode("-- NORMAL --"), "NORMAL");
        assert_eq!(format_mode("-- INSERT --"), "INSERT");
        assert_eq!(format_mode("-- VISUAL LINE --"), "V-LINE");
        assert_eq!(short_mode("NORMAL"), "N");
        assert_eq!(short_mode("INSERT"), "I");
        assert_eq!(short_mode("V-LINE"), "VL");
    }

    #[test]
    fn the_status_line_renders_here_bounce_rollup_and_right_gauges() {
        let palette = Palette::builtin();
        let model = StatusModel {
            here: Some(HereCell { label: "kaijutsu".into(), ask: false }),
            previous: Some(BounceCell {
                label: "scout".into(),
                running: false,
                activity: true,
                ask: false,
            }),
            other_running: 1,
            other_activity: 2,
            mode: "-- NORMAL --".to_string(),
            tokens: Some(TokenFigure { used: 17_300, window: Some(128_000) }),
            cost: None,
            side_cost: None,
            cache: CacheHealth {
                age: Some(Duration::from_secs(252)),
                ttl: Some(Duration::from_secs(300)),
                cached_share: Some(91),
            },
            pending_asks: 0,
            connection: None,
            notice: None,
            track: None,
            repl: None,
        };
        let line = status_line(&model, 90, &palette);
        let rendered = text(&line);
        assert_eq!(crate::width::display_width(&rendered), 90);
        assert!(rendered.starts_with("kaijutsu*  ↔ scout@  +1◐ 2@"), "got {rendered:?}");
        assert!(
            rendered.ends_with("│  NORMAL  17.3/128k  4m  ○ offline"),
            "cache share omitted, mode compact: {rendered:?}"
        );
    }

    #[test]
    fn the_pending_ask_count_survives_narrow_widths() {
        let model = StatusModel {
            here: Some(HereCell { label: "会術会術会術会術".into(), ask: false }),
            previous: Some(BounceCell {
                label: "会術会術会術会術".into(),
                running: true,
                activity: false,
                ask: false,
            }),
            other_running: 2,
            pending_asks: 2,
            mode: "-- NORMAL --".into(),
            ..Default::default()
        };
        for width in [20, 48, 80] {
            let line = status_line(&model, width, &Palette::builtin());
            let rendered = text(&line);
            assert!(rendered.contains("!2"), "width {width}: {rendered:?}");
            assert!(crate::width::display_width(&rendered) <= usize::from(width));
        }
    }

    /// A healthy connection earns no figure; only trouble does.
    #[test]
    fn a_connected_kernel_shows_no_connection_figure() {
        let connected = StatusModel {
            mode: "-- INSERT --".to_string(),
            connection: Some(ConnectionStatus::Connected {
                kernel_id: kaijutsu_types::KernelId::new(),
                context_id: None,
                since_ms: 0,
            }),
            ..Default::default()
        };
        let figures: Vec<String> = connected.right_figures().into_iter().map(|f| f.text).collect();
        assert!(!figures.iter().any(|f| f.contains("ok")), "{figures:?}");
        assert_eq!(figures, vec!["│", "INSERT"], "no dashes or placeholders on a fresh context");
        let offline = StatusModel { connection: None, ..Default::default() };
        let figures: Vec<String> = offline.right_figures().into_iter().map(|f| f.text).collect();
        assert_eq!(figures.last().map(String::as_str), Some("○ offline"));
    }

    /// `17.3/128k` — both in thousands, the unit once; whole thousands
    /// past 100k; the window absent when unconfigured. Warns at 75% and
    /// alarms at 90% of the window.
    #[test]
    fn the_token_figure_reads_used_over_window_in_thousands() {
        let f = TokenFigure { used: 17_300, window: Some(128_000) }.figure();
        assert_eq!((f.text.as_str(), f.severity), ("17.3/128k", Severity::Ok));
        let f = TokenFigure { used: 131_000, window: Some(200_000) }.figure();
        assert_eq!(f.text, "131/200k");
        assert_eq!(TokenFigure { used: 900, window: None }.figure().text, "0.9k");
        assert_eq!(TokenFigure { used: 96_100, window: Some(128_000) }.figure().severity, Severity::Warning);
        assert_eq!(TokenFigure { used: 120_000, window: Some(128_000) }.figure().severity, Severity::Alarm);
    }

    #[test]
    fn the_live_gauge_uses_spare_cells_before_compacting_anything_else() {
        let model = StatusModel {
            here: Some(HereCell { label: "lead".into(), ask: false }),
            mode: "-- NORMAL --".into(), pending_asks: 2,
            tokens: Some(TokenFigure { used: 207_600, window: Some(272_000) }),
            ..Default::default()
        };
        let compact = "lead*  !2  │  NORMAL  207/272k  ○ offline";
        let width = crate::width::display_width(compact) as u16;
        let row = |w| text(&status_line(&model, w, &Palette::builtin()));
        assert_eq!(row(width), compact);
        assert_eq!(row(width + 1), compact.replacen("  ", "   ", 1));
        assert_eq!(row(width + 2), compact.replace("207/", "207.6/"));
    }

    #[test]
    fn a_precise_gauge_preserves_units_and_thresholds() {
        for (used, window, expected) in [
            (98_200, Some(128_000), "98.2/128k"),
            (207_600, None, "207.6k"),
            (999_999, Some(1_000_000), "999.9k/1M"),
            (1_200_000, Some(2_000_000), "1.2M/2M"),
        ] {
            let tokens = TokenFigure { used, window };
            let detailed = tokens.render(true);
            assert_eq!(detailed.text, expected);
            assert_eq!(detailed.severity, tokens.figure().severity);
        }
    }

    /// A window of a million tokens or more is written in millions, so the
    /// two halves carry their own units: `234k/1M`, never `234.0/1000k`.
    #[test]
    fn a_million_token_window_reads_in_millions() {
        let f = TokenFigure { used: 234_000, window: Some(1_000_000) }.figure();
        assert_eq!(f.text, "234k/1M");
        let f = TokenFigure { used: 17_300, window: Some(1_000_000) }.figure();
        assert_eq!(f.text, "17.3k/1M");
        let f = TokenFigure { used: 1_200_000, window: Some(2_000_000) }.figure();
        assert_eq!(f.text, "1.2M/2M");
        assert_eq!(TokenFigure { used: 1_500_000, window: None }.figure().text, "1.5M");
        assert_eq!(TokenFigure { used: 950_000, window: Some(1_000_000) }.figure().severity, Severity::Alarm);
    }

    fn priced(micros: u64, priced_calls: u64, unpriced_calls: u64) -> ContextCost {
        ContextCost { micros, priced_calls, unpriced_calls }
    }

    /// Dollars scale with the amount: thousandths under ten cents, cents to a
    /// hundred dollars, whole dollars past it.
    #[test]
    fn the_cost_figure_scales_its_precision_with_the_amount() {
        for (micros, text) in [
            (0, "$0.000"),
            (42_000, "$0.042"),
            (99_600, "$0.100"),
            (100_000, "$0.10"),
            (1_240_000, "$1.24"),
            (99_994_000, "$99.99"),
            (123_400_000, "$123"),
        ] {
            assert_eq!(cost_figure(&priced(micros, 3, 0)).unwrap().text, text, "{micros}");
        }
    }

    /// Partly priced reads as at-least (`+`), and wholly unpriced omits the
    /// figure altogether rather than drawing `$?` or `$0`.
    #[test]
    fn unpriced_calls_read_as_at_least_or_absent_never_as_free_or_question_mark() {
        assert_eq!(cost_figure(&priced(1_240_000, 3, 2)).unwrap().text, "$1.24+");
        assert_eq!(cost_figure(&priced(0, 0, 4)), None);
    }

    /// Cost stands after tokens, and is absent when unknown or unpriced.
    #[test]
    fn the_status_line_puts_cost_after_the_tokens_and_hides_unpriced() {
        let model = StatusModel {
            mode: "-- NORMAL --".to_string(),
            tokens: Some(TokenFigure { used: 17_300, window: Some(128_000) }),
            cost: Some(priced(1_240_000, 3, 0)),
            ..Default::default()
        };
        let texts: Vec<String> = model.right_figures().into_iter().map(|f| f.text).collect();
        assert_eq!(texts[..4], ["│", "NORMAL", "17.3/128k", "$1.24"]);

        let unpriced = StatusModel { cost: Some(priced(0, 0, 3)), ..model.clone() };
        assert!(unpriced.right_figures().iter().all(|f| !f.text.starts_with('$')));

        let none = StatusModel { cost: None, ..model };
        assert!(none.right_figures().iter().all(|f| !f.text.starts_with('$')));
    }

    /// A guardian's spend stands beside the context's own, never inside it, and
    /// is the first figure to go when the row is crowded.
    #[test]
    fn cost_outside_turns_is_its_own_figure_and_yields_first() {
        let roles = [("guardian".to_string(), priced(30_000, 2, 0)), ("judge".to_string(), priced(12_000, 1, 1))];
        let model = StatusModel {
            here: Some(HereCell { label: "kaijutsu".into(), ask: false }),
            mode: "-- NORMAL --".to_string(),
            cost: Some(priced(1_240_000, 3, 0)),
            side_cost: side_cost_total(&roles),
            connection: None,
            ..Default::default()
        };
        let texts: Vec<String> = model.right_figures().into_iter().map(|f| f.text).collect();
        assert_eq!(texts[2..4], ["$1.24", "side $0.042+"]);
        let row = |width| -> String {
            status_line(&model, width, &Palette::builtin()).spans.iter().map(|s| s.content.to_string()).collect()
        };
        assert!(row(100).contains("side $0.042+"), "{}", row(100));
        let full = row(100).split_whitespace().collect::<Vec<_>>().join("  ").chars().count() as u16;
        let tight = row(full - 6);
        assert!(!tight.contains("side") && tight.contains("$1.24") && tight.contains("NORMAL") && tight.contains("kaijutsu"), "{tight}");

        assert_eq!(side_cost_total(&[]), None);
        let free = StatusModel { side_cost: Some(priced(0, 4, 0)), ..model };
        assert!(free.right_figures().iter().all(|f| !f.text.starts_with("side")));
    }

    #[test]
    fn a_notice_replaces_the_left_cluster_and_clips_rather_than_vanishing() {
        let palette = Palette::builtin();
        let model = StatusModel {
            here: Some(HereCell { label: "kaijutsu".into(), ask: false }),
            notice: Some("ask 01a06c29-f9dd-7853-a101-12689a781ffd set aside, still pending; Ctrl+A l to answer it".to_string()),
            ..Default::default()
        };
        let figures = model.left_figures();
        assert_eq!(figures.len(), 1);
        let line = status_line(&model, 60, &palette);
        let rendered = text(&line);
        assert!(rendered.starts_with("ask 01a06c29-f9dd"), "the notice's head survives: {rendered:?}");
        assert!(rendered.contains('…'), "the clip is marked: {rendered:?}");
        assert!(crate::width::display_width(&rendered) <= 60, "{rendered:?}");
    }

    /// When crowded, `NORMAL` compacts to `N` and `↔ previous` drops before
    /// `here` or the off-screen `+running/@` rollup.
    #[test]
    fn a_crowded_line_compacts_mode_and_drops_bounce_before_here_or_rollup() {
        let palette = Palette::builtin();
        let model = StatusModel {
            here: Some(HereCell { label: "kaijutsu".into(), ask: false }),
            previous: Some(BounceCell {
                label: "cc-exomemory-0816-1059-long".into(),
                running: false,
                activity: false,
                ask: false,
            }),
            other_running: 1,
            other_activity: 1,
            mode: "-- NORMAL --".to_string(),
            tokens: Some(TokenFigure { used: 17_300, window: Some(128_000) }),
            ..Default::default()
        };
        let rendered = text(&status_line(&model, 52, &palette));
        assert_eq!(crate::width::display_width(&rendered), 52, "{rendered:?}");
        assert!(rendered.starts_with("kaijutsu*  +1◐ 1@"), "here and rollup survive: {rendered:?}");
        assert!(!rendered.contains("cc-exomemory"), "bounce dropped first: {rendered:?}");
        assert!(rendered.contains("│  N  17.3/128k"), "mode compacted to N: {rendered:?}");
    }

    #[test]
    fn a_terminal_too_narrow_for_the_facts_keeps_here() {
        let palette = Palette::builtin();
        let model = StatusModel {
            here: Some(HereCell { label: "kaijutsu".into(), ask: false }),
            mode: "-- NORMAL --".to_string(),
            ..Default::default()
        };
        let rendered = text(&status_line(&model, 14, &palette));
        assert_eq!(rendered, "kaijutsu*");
    }

    #[test]
    fn the_track_figure_renders_in_conversation_and_repl() {
        let palette = Palette::builtin();
        let model = StatusModel {
            track: Some(TrackFigure { bar: 17, beat: 3, pulse: true }),
            ..Default::default()
        };
        let rendered = text(&status_line(&model, 40, &palette));
        assert!(rendered.contains("17.3 ●"), "got {rendered:?}");

        let repl_model = StatusModel {
            mode: "-- INSERT --".into(),
            repl: Some(ReplStatus { exit_code: 0 }),
            track: Some(TrackFigure { bar: 17, beat: 3, pulse: false }),
            ..Default::default()
        };
        let repl_rendered = text(&status_line(&repl_model, 45, &palette));
        assert!(repl_rendered.contains("INSERT  ✓0  17.3 ○"), "got {repl_rendered:?}");
    }

    #[test]
    fn no_playing_track_carries_no_figure() {
        let model = StatusModel { track: None, ..Default::default() };
        let figures = model.right_figures();
        assert!(figures.iter().all(|f| !f.text.contains('.')), "got {figures:?}");
    }

    #[test]
    fn the_legend_shortens_before_it_overflows() {
        let palette = Palette::builtin();
        let wide = text(&legend_line(100, &palette));
        let narrow = text(&legend_line(50, &palette));
        assert!(wide.contains("ledger"));
        assert!(wide.contains("[ copy"), "got {wide:?}");
        assert!(wide.contains("r rotate"), "got {wide:?}");
        assert!(!narrow.contains("ledger"));
        assert!(narrow.contains("c console"), "got {narrow:?}");
        let full = text(&legend_line(200, &palette));
        assert!(full.contains("Esc cancel"), "got {full:?}");
        assert!(narrow.chars().count() <= 50);
    }
}
