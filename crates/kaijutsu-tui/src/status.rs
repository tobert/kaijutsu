//! Status line: seat rank on the left, mode/tokens/cost/cache/track/connection
//! on the right, or the armed `Ctrl+A` legend while pending.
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

/// Cache health for one context, from the last completed LLM call.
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
    /// `4m`, `1h04m`, `6m ✗` past the TTL, or `—` before any call. Whole
    /// minutes: seconds ticking beside the prompt were a distraction.
    ///
    /// The segment warns past 80% of the TTL and alarms past it. With no TTL
    /// known the age stands alone and never warns — there is nothing to be
    /// past.
    pub fn age_figure(&self) -> Figure {
        let Some(age) = self.age else {
            return Figure::ok("—");
        };
        let age_text = format_minutes(age);
        match self.ttl {
            None => Figure::ok(age_text),
            Some(ttl) if age > ttl => Figure::at(Severity::Alarm, format!("{age_text} ✗")),
            Some(ttl) => {
                let warn = age.as_secs() * 100 >= ttl.as_secs() * 80;
                let severity = if warn { Severity::Warning } else { Severity::Ok };
                Figure::at(severity, age_text)
            }
        }
    }

    /// `91%`, or `—` when the provider reported no cache accounting.
    pub fn share_figure(&self) -> Figure {
        match self.cached_share {
            Some(pct) => Figure::ok(format!("{pct}%")),
            None => Figure::ok("—"),
        }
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

/// One seat in the rank: `2 scout@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatCell {
    pub digit: usize,
    pub label: String,
    /// `*` — the context on screen.
    pub current: bool,
    /// `@` — activity since you last looked (screen's monitor flag).
    pub activity: bool,
    /// `!` — an ask waiting in that seat.
    pub ask: bool,
}

impl SeatCell {
    fn text(&self) -> String {
        let mut flags = String::new();
        if self.current {
            flags.push('*');
        }
        if self.activity {
            flags.push('@');
        }
        if self.ask {
            flags.push('!');
        }
        format!("{} {}{}", self.digit, self.label, flags)
    }
}

/// Everything the status line draws.
#[derive(Debug, Clone, Default)]
pub struct StatusModel {
    pub seats: Vec<SeatCell>,
    /// Vi mode of the draft (`-- INSERT --`, `-- NORMAL --`).
    pub mode: String,
    /// Last completed call's tokens against the model's window.
    pub tokens: Option<TokenFigure>,
    /// What the context's turns have cost (`kj price`). `None` before any
    /// call is recorded.
    pub cost: Option<ContextCost>,
    pub cache: CacheHealth,
    /// Pending asks across every context. Rendered `!n`.
    pub pending_asks: usize,
    pub connection: Option<ConnectionStatus>,
    /// Transient notice replacing the seat list until the next keystroke.
    pub notice: Option<String>,
    /// `bar.beat` + pulse for the playing track, or `None` when stopped.
    pub track: Option<TrackFigure>,
    /// Present when the kaish REPL surface is active; swaps the right-hand
    /// token/cost/cache figures for `kaish`, cwd, bg job count, and `$?`.
    pub repl: Option<ReplStatus>,
}

/// REPL-mode right-hand status bar figures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplStatus {
    pub cwd: String,
    pub bg_jobs: usize,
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
        let text = match self.window {
            Some(window) if window >= 1_000_000 => {
                format!("{}/{}", format_count(self.used), format_count(window))
            }
            Some(window) => format!("{}/{}", format_k(self.used, false), format_k(window, true)),
            None if self.used >= 1_000_000 => format_count(self.used),
            None => format_k(self.used, true),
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
/// the cost is at least that; `$?` says no call had one. An unknown cost is
/// never written as a free one.
pub fn cost_figure(cost: &ContextCost) -> Figure {
    if cost.priced_calls == 0 {
        return Figure::ok("$?");
    }
    let amount = kaijutsu_types::format_micro_dollars(cost.micros);
    let at_least = if cost.unpriced_calls > 0 { "+" } else { "" };
    Figure::ok(format!("{amount}{at_least}"))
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
    /// The left half: the rank, or a notice when one is set.
    pub fn left_figures(&self) -> Vec<Figure> {
        if let Some(notice) = &self.notice {
            return vec![Figure::at(Severity::Warning, notice.clone())];
        }
        let mut figures: Vec<Figure> = self
            .seats
            .iter()
            .map(|seat| {
                let severity = if seat.ask {
                    Severity::Warning
                } else {
                    Severity::Ok
                };
                Figure::at(severity, seat.text())
            })
            .collect();
        if self.pending_asks > 0 {
            figures.push(Figure::at(
                Severity::Warning,
                format!("!{}", self.pending_asks),
            ));
        }
        figures
    }

    /// The right half: separator, vi mode, tokens, cost, cache health, connection trouble.
    pub fn right_figures(&self) -> Vec<Figure> {
        let mut figures = Vec::new();
        // The separator stands left of the mode whatever else is shown,
        // so the eye finds the mode in the same place every time.
        figures.push(Figure::ok("│"));
        if !self.mode.is_empty() {
            figures.push(Figure::ok(self.mode.clone()));
        }
        if let Some(repl) = &self.repl {
            figures.push(Figure::ok("kaish"));
            if !repl.cwd.is_empty() {
                figures.push(Figure::ok(repl.cwd.clone()));
            }
            if repl.bg_jobs > 0 {
                let word = if repl.bg_jobs == 1 { "job" } else { "jobs" };
                figures.push(Figure::at(Severity::Warning, format!("{} {word}", repl.bg_jobs)));
            }
            if repl.exit_code == 0 {
                figures.push(Figure::ok("✓0"));
            } else {
                figures.push(Figure::at(Severity::Alarm, format!("✗{}", repl.exit_code)));
            }
        } else {
            if let Some(tokens) = &self.tokens {
                figures.push(tokens.figure());
            }
            if let Some(cost) = &self.cost {
                figures.push(cost_figure(cost));
            }
            figures.push(self.cache.share_figure());
            figures.push(self.cache.age_figure());
            if let Some(track) = &self.track {
                figures.push(track.figure());
            }
        }
        // A healthy connection says nothing; only trouble earns a figure.
        if !matches!(self.connection, Some(ConnectionStatus::Connected { .. })) {
            figures.push(connection_figure(self.connection.as_ref()));
        }
        figures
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
/// The rank is the elastic half: seats are dropped from the end until the
/// line fits, so the low digits and the fixed-width facts both survive a
/// narrow terminal. A rank of long labels is the ordinary case — the facts
/// would otherwise never be visible at all. The facts go only when the
/// terminal is too narrow to hold them alone.
pub fn status_line(model: &StatusModel, width: u16, palette: &Palette) -> Line<'static> {
    let width = usize::from(width.max(1));
    let mut left = model.left_figures();
    let mut right = model.right_figures();
    // Keep the ledger count beside the mode even as labels fall away.
    let show_asks = model.notice.is_none() && model.pending_asks > 0;
    if show_asks && let Some(asks) = left.pop() {
        right.insert(0, asks);
        if join_width(&right) + 2 > width {
            right.truncate(1);
        }
    }
    let right_w = join_width(&right);

    if right_w + 2 > width {
        if show_asks {
            return Line::styled(crate::width::clip_cols(&right[0].text, width), palette.status_warning());
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        push_left_joined(&mut spans, &left, model, palette);
        return Line::from(spans);
    }
    while !left.is_empty() && join_width(&left) + right_w + 2 > width {
        // A notice is one figure, so popping it would blank the line: clip
        // it to what fits instead. Seats drop from the end.
        if model.notice.is_some() && left.len() == 1 {
            let room = width - right_w - 2;
            left[0].text = crate::width::ellipsize(&left[0].text, room);
            break;
        }
        left.pop();
    }

    let left_w = join_width(&left);
    let mut spans: Vec<Span<'static>> = Vec::new();
    push_left_joined(&mut spans, &left, model, palette);
    spans.push(Span::styled(
        " ".repeat(width - left_w - right_w),
        palette.status_bar(),
    ));
    push_right_joined(&mut spans, &right, model, palette);
    Line::from(spans)
}

/// The armed-prefix legend, which replaces the compose row while `Ctrl+A` is
/// pending. `docs/input.md`, "The prefix table" — the chords this client
/// answers today, in that table's order.
pub fn legend_line(width: u16, palette: &Palette) -> Line<'static> {
    // Widest first; the first tier that fits wins, and the last is the floor.
    let tiers = [
        "Ctrl+A: 0-9 seat · n/p step · Ctrl+A last · \" picker · b boards · m stage · ' switch · A rename · r rotate · l ledger · s score · [ copy · ] paste · Esc cancel",
        "Ctrl+A: 0-9 · n/p · ^A · \" pick · b board · r rotate · l ledger · s score · [ copy · ] paste",
        "Ctrl+A: 0-9 · ^A last · \" picker · b boards",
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
    model: &StatusModel,
    palette: &Palette,
) {
    for (i, figure) in figures.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", palette.status_bar()));
        }
        let highlight = model.notice.is_none()
            && model.seats.get(i).is_some_and(|seat| seat.current);
        spans.push(figure.span_for(palette, highlight, false));
    }
}

fn push_right_joined(
    spans: &mut Vec<Span<'static>>,
    figures: &[Figure],
    model: &StatusModel,
    palette: &Palette,
) {
    for (i, figure) in figures.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", palette.status_bar()));
        }
        let is_mode = !model.mode.is_empty() && figure.text == model.mode;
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

    fn text(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_context_that_never_called_a_model_shows_both_dashes() {
        let health = cache_health(&info(), 10_000);
        assert_eq!(health.age_figure().text, "—");
        assert_eq!(health.share_figure().text, "—");
    }

    #[test]
    fn last_call_at_is_unix_milliseconds() {
        let mut c = info();
        c.last_call_at = Some(1_000_000);
        // 252 seconds later, in milliseconds.
        let health = cache_health(&c, 1_252_000);
        assert_eq!(health.age, Some(Duration::from_secs(252)));
        assert_eq!(health.age_figure().text, "4m");
    }

    #[test]
    fn an_age_with_no_ttl_never_warns() {
        let mut c = info();
        c.last_call_at = Some(0);
        let health = cache_health(&c, 3_600_000);
        assert_eq!(health.age_figure().severity, Severity::Ok);
        assert_eq!(health.age_figure().text, "1h00m");
    }

    #[test]
    fn a_known_ttl_follows_the_age_as_a_suffix() {
        let mut c = info();
        c.last_call_at = Some(0);
        c.cache_ttl_secs = Some(300);
        let health = cache_health(&c, 60_000);
        assert_eq!(health.age_figure().text, "1m");
        assert_eq!(health.age_figure().severity, Severity::Ok);
    }

    #[test]
    fn the_ttl_segment_warns_past_eighty_percent() {
        let mut c = info();
        c.last_call_at = Some(0);
        c.cache_ttl_secs = Some(300);
        let health = cache_health(&c, 240_000);
        assert_eq!(health.age_figure().severity, Severity::Warning);
        assert_eq!(health.age_figure().text, "4m");
    }

    #[test]
    fn past_the_ttl_the_suffix_becomes_a_cross() {
        let mut c = info();
        c.last_call_at = Some(0);
        c.cache_ttl_secs = Some(300);
        let health = cache_health(&c, 361_000);
        assert_eq!(health.age_figure().text, "6m ✗");
        assert_eq!(health.age_figure().severity, Severity::Alarm);
    }

    #[test]
    fn an_hour_ttl_renders_as_one_h() {
        let mut c = info();
        c.last_call_at = Some(0);
        c.cache_ttl_secs = Some(3600);
        let health = cache_health(&c, 60_000);
        assert_eq!(health.age_figure().text, "1m");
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
    }

    #[test]
    fn the_cached_share_figure_reads_whole_percent() {
        let mut c = info();
        c.cache_read_tokens = Some(910);
        c.input_tokens = Some(1000);
        assert_eq!(cache_health(&c, 0).share_figure().text, "91%");
    }

    #[test]
    fn a_zero_denominator_reads_as_unknown_not_as_a_division() {
        let mut c = info();
        c.cache_read_tokens = Some(910);
        c.input_tokens = Some(0);
        assert_eq!(cache_health(&c, 0).share_figure().text, "—");
    }

    #[test]
    fn seat_flags_render_in_order() {
        let seat = SeatCell {
            digit: 1,
            label: "kaish".to_string(),
            current: true,
            activity: true,
            ask: true,
        };
        assert_eq!(seat.text(), "1 kaish*@!");
    }

    #[test]
    fn the_status_line_pushes_the_facts_to_the_right_edge() {
        let palette = Palette::builtin();
        let model = StatusModel {
            seats: vec![
                SeatCell {
                    digit: 0,
                    label: "kaijutsu".to_string(),
                    current: true,
                    activity: false,
                    ask: false,
                },
                SeatCell {
                    digit: 1,
                    label: "kaish".to_string(),
                    current: false,
                    activity: true,
                    ask: false,
                },
            ],
            mode: "-- NORMAL --".to_string(),
            tokens: Some(TokenFigure { used: 17_300, window: Some(128_000) }),
            cost: None,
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
        let line = status_line(&model, 100, &palette);
        let rendered = text(&line);
        assert_eq!(rendered.chars().count(), 100);
        assert!(rendered.starts_with("0 kaijutsu*  1 kaish@"), "got {rendered:?}");
        assert!(
            rendered.ends_with("│  -- NORMAL --  17.3/128k  91%  4m  ○ offline"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn the_pending_ask_count_rides_next_to_the_rank() {
        let model = StatusModel {
            pending_asks: 2,
            ..Default::default()
        };
        let figures = model.left_figures();
        assert_eq!(figures.last().unwrap().text, "!2");
        assert_eq!(figures.last().unwrap().severity, Severity::Warning);
    }

    #[test]
    fn active_route_keeps_the_ask_count_when_the_rank_is_full() {
        let model = StatusModel {
            pending_asks: 2,
            seats: (0..10).map(|digit| SeatCell {
                digit, label: "会術会術会術".into(), current: digit == 0, activity: false, ask: false,
            }).collect(),
            ..Default::default()
        };
        for width in [20, 80] {
            let line = status_line(&model, width, &Palette::builtin());
            assert!(text(&line).contains("!2"), "{line:?}");
            assert!(line.width() <= usize::from(width));
        }
    }

    /// A healthy connection earns no figure; only trouble does. The right
    /// edge is the cache's while connected, and `○ offline` when not.
    #[test]
    fn a_connected_kernel_shows_no_connection_figure() {
        let connected = StatusModel {
            mode: "-- INSERT --".to_string(),
            connection: Some(ConnectionStatus::Connected { kernel_id: kaijutsu_types::KernelId::new(), context_id: None, since_ms: 0 }),
            ..Default::default()
        };
        let figures: Vec<String> = connected.right_figures().into_iter().map(|f| f.text).collect();
        assert!(!figures.iter().any(|f| f.contains("ok")), "{figures:?}");
        assert_eq!(figures[0], "│", "the separator stands left of the mode: {figures:?}");
        assert_eq!(figures[1], "-- INSERT --", "the vi mode leads the facts: {figures:?}");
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
            assert_eq!(cost_figure(&priced(micros, 3, 0)).text, text, "{micros}");
        }
    }

    /// Unpriced calls are never free: partly priced reads as at-least, and
    /// wholly unpriced reads as unknown.
    #[test]
    fn unpriced_calls_read_as_at_least_or_unknown_never_as_free() {
        assert_eq!(cost_figure(&priced(1_240_000, 3, 2)).text, "$1.24+");
        assert_eq!(cost_figure(&priced(0, 0, 4)).text, "$?");
        assert_eq!(cost_figure(&priced(0, 0, 4)).severity, Severity::Ok);
    }

    /// Cost stands between the tokens and the cache health, and is absent
    /// until the context has recorded a call.
    #[test]
    fn the_status_line_puts_cost_after_the_tokens() {
        let model = StatusModel {
            mode: "-- NORMAL --".to_string(),
            tokens: Some(TokenFigure { used: 17_300, window: Some(128_000) }),
            cost: Some(priced(1_240_000, 3, 0)),
            ..Default::default()
        };
        let texts: Vec<String> = model.right_figures().into_iter().map(|f| f.text).collect();
        assert_eq!(texts[..4], ["│", "-- NORMAL --", "17.3/128k", "$1.24"]);
        let none = StatusModel { cost: None, ..model };
        assert!(none.right_figures().iter().all(|f| !f.text.starts_with('$')));
    }

    #[test]
    fn a_notice_replaces_the_rank() {
        let model = StatusModel {
            seats: vec![SeatCell {
                digit: 0,
                label: "kaijutsu".to_string(),
                current: true,
                activity: false,
                ask: false,
            }],
            notice: Some("block #12 changed after print".to_string()),
            ..Default::default()
        };
        let figures = model.left_figures();
        assert_eq!(figures.len(), 1);
        assert_eq!(figures[0].text, "block #12 changed after print");
    }

    /// A notice longer than the room beside the facts is clipped, never
    /// dropped — the elastic-rank rule would otherwise blank the line, and
    /// a blank line says nothing about why the seats went away.
    #[test]
    fn a_long_notice_clips_rather_than_vanishing() {
        let palette = Palette::builtin();
        let model = StatusModel {
            notice: Some("ask 01a06c29-f9dd-7853-a101-12689a781ffd set aside, still pending; Ctrl+A l to answer it".to_string()),
            ..Default::default()
        };
        let line = status_line(&model, 60, &palette);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.starts_with("ask 01a06c29-f9dd"), "the notice's head survives: {text:?}");
        assert!(text.contains('…'), "the clip is marked: {text:?}");
        assert!(text.chars().count() <= 60, "{text:?}");
    }

    /// A rank of long labels is the ordinary case, so seats give way to the
    /// facts rather than the other way around — the low digits are the ones
    /// a hand reaches for, and they survive.
    #[test]
    fn a_crowded_rank_drops_its_last_seats_before_the_facts() {
        let palette = Palette::builtin();
        let seat = |digit: usize, label: &str| SeatCell {
            digit,
            label: label.to_string(),
            current: digit == 0,
            activity: false,
            ask: false,
        };
        let model = StatusModel {
            seats: vec![
                seat(0, "kaijutsu"),
                seat(1, "cc-exomemory-0816-1059"),
                seat(2, "cc-kaijutsu-0902-1816"),
                seat(3, "score-cap2-musician-e1"),
            ],
            mode: "-- NORMAL --".to_string(),
            tokens: Some(TokenFigure { used: 17_300, window: Some(128_000) }),
            ..Default::default()
        };
        let rendered = text(&status_line(&model, 80, &palette));
        assert_eq!(rendered.chars().count(), 80);
        assert!(rendered.starts_with("0 kaijutsu*"), "got {rendered:?}");
        assert!(!rendered.contains("score-cap2"), "got {rendered:?}");
        assert!(rendered.contains("-- NORMAL --"), "got {rendered:?}");
        assert!(rendered.ends_with("○ offline"), "got {rendered:?}");
    }

    #[test]
    fn a_terminal_too_narrow_for_the_facts_keeps_the_rank() {
        let palette = Palette::builtin();
        let model = StatusModel {
            seats: vec![SeatCell {
                digit: 0,
                label: "kaijutsu".to_string(),
                current: true,
                activity: false,
                ask: false,
            }],
            mode: "-- NORMAL --".to_string(),
            ..Default::default()
        };
        let rendered = text(&status_line(&model, 20, &palette));
        assert_eq!(rendered, "0 kaijutsu*");
    }

    #[test]
    fn the_track_figure_renders_bar_dot_beat_and_the_pulse_glyph() {
        let palette = Palette::builtin();
        let model = StatusModel {
            track: Some(TrackFigure { bar: 17, beat: 3, pulse: true }),
            ..Default::default()
        };
        let rendered = text(&status_line(&model, 40, &palette));
        assert!(rendered.contains("17.3 ●"), "got {rendered:?}");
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
        let full = text(&legend_line(200, &palette));
        assert!(full.contains("Esc cancel"), "got {full:?}");
        assert!(narrow.chars().count() <= 50);
    }
}
