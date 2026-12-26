//! Context Diagnostics / trace log (`Ctrl+A t`): the current context's health
//! summary and its unfolded `Trace` (RC lifecycle) and `Error` blocks.
//!
//! `BlockKind::Trace` blocks are operator-facing diagnostics, not conversation:
//! the default transcript hides them (`render::transcript_plan`) and this
//! full-screen aspect is where they are read. Pure state besides the frame
//! drawing; the clock is passed in.

use std::time::Duration;

use kaijutsu_client::ContextInfo;
use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContextId, Status};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use unicode_segmentation::UnicodeSegmentation;

use crate::present::Palette;
use crate::width::{display_width, ellipsize};

/// Header hint listing the surface's keys.
const HINT: &str = "[j/k scroll · g/G top/bottom · / filter · Esc close]";

/// Footer hint when the header already carries the full line.
const FOOTER_HINT: &str = "j/k scroll · g/G top/bottom · / filter · Esc close";

/// A key's effect on the Diagnostics overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsOutcome {
    /// Stay open; the model handled the key.
    None,
    /// Close the overlay back to the conversation view.
    Dismiss,
}

/// One rendered log line's stable identity: which block it came from and its
/// offset inside that entry's rendered lines. Used to keep the reader on the
/// same text when new diagnostics land above the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LineAnchor {
    block: BlockId,
    line: usize,
}

/// A navigation intent queued until the next draw has fresh extents and
/// rendered lines to resolve it against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiagnosticNav {
    Top,
    Bottom,
    Lines(isize),
    Pages(isize),
}

/// Pure state for the full-screen Context Diagnostics aspect.
#[derive(Debug, Default)]
pub struct DiagnosticsModel {
    /// Substring filter over the trace text; empty shows every entry.
    pub filter: String,
    /// Whether `/` has the filter input open.
    pub filtering: bool,
    /// Top visible log line resolved on the last draw.
    pub scroll: usize,
    /// Largest legal `scroll` for the last drawn body; updated while drawing.
    pub max_scroll: usize,
    /// Page step for `PageUp`/`PageDown`; the last drawn body height.
    pub page: usize,
    /// Pinned to the bottom so newly appended diagnostics stay in view (`G`).
    pub follow_bottom: bool,
    /// Navigation keys pressed since the last draw; resolved against the
    /// freshly rendered lines and extents before they take effect.
    pending: Vec<DiagnosticNav>,
    /// The top visible log line at the last draw, so blocks inserted above it
    /// leave the reader on the same text.
    anchor: Option<LineAnchor>,
}

impl DiagnosticsModel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset the viewport to the top after a filter change.
    fn reset_view(&mut self) {
        self.scroll = 0;
        self.follow_bottom = false;
        self.anchor = None;
        self.pending.clear();
    }

    /// Interpret one key event for the overlay. Keys with Ctrl/Alt are
    /// ignored here: the `Ctrl+A` prefix is the event loop's, and the overlay
    /// has no other chords.
    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> DiagnosticsOutcome {
        use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
        if key.kind == KeyEventKind::Release {
            return DiagnosticsOutcome::None;
        }
        let chord = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.filtering {
            self.handle_filter_key(key, chord);
            return DiagnosticsOutcome::None;
        }
        if chord {
            return DiagnosticsOutcome::None;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return DiagnosticsOutcome::Dismiss,
            KeyCode::Char('/') => {
                self.filter.clear();
                self.filtering = true;
                self.reset_view();
            }
            KeyCode::Char('j') | KeyCode::Down => self.pending.push(DiagnosticNav::Lines(1)),
            KeyCode::Char('k') | KeyCode::Up => self.pending.push(DiagnosticNav::Lines(-1)),
            KeyCode::PageDown => self.pending.push(DiagnosticNav::Pages(1)),
            KeyCode::PageUp => self.pending.push(DiagnosticNav::Pages(-1)),
            KeyCode::Char('g') | KeyCode::Home => self.pending.push(DiagnosticNav::Top),
            KeyCode::Char('G') | KeyCode::End => self.pending.push(DiagnosticNav::Bottom),
            _ => {}
        }
        DiagnosticsOutcome::None
    }

    fn handle_filter_key(&mut self, key: crossterm::event::KeyEvent, chord: bool) {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.filtering = false;
                self.filter.clear();
                self.reset_view();
            }
            KeyCode::Enter => self.filtering = false,
            KeyCode::Backspace if !chord => {
                self.filter.pop();
                self.reset_view();
            }
            KeyCode::Char('u') if ctrl_only => {
                self.filter.clear();
                self.reset_view();
            }
            KeyCode::Char(c) if !chord => {
                self.filter.push(c);
                self.reset_view();
            }
            _ => {}
        }
    }
}

/// The trace and error entries for the current context, in document order.
fn diagnostic_blocks(blocks: &[BlockSnapshot]) -> impl Iterator<Item = &BlockSnapshot> {
    blocks
        .iter()
        .filter(|block| matches!(block.kind, BlockKind::Trace | BlockKind::Error))
}

fn placement_label(info: &ContextInfo) -> String {
    if let Some(slot) = info.pinned_slot {
        return format!("pinned {slot}");
    }
    if info.is_root_console {
        return "root console".to_string();
    }
    if info.is_console {
        return "console".to_string();
    }
    if info.is_mcp_session {
        return "mcp session".to_string();
    }
    if info.archived {
        return "archived".to_string();
    }
    if info.concluded_at.is_some() {
        return "concluded".to_string();
    }
    if info.demoted_at.is_some() {
        return "demoted".to_string();
    }
    if info.paused_at.is_some() {
        return "paused".to_string();
    }
    if info.promoted_at.is_some() {
        return "promoted".to_string();
    }
    "fluid".to_string()
}

fn state_label(info: &ContextInfo) -> &'static str {
    if info.archived {
        "archived"
    } else if info.concluded_at.is_some() {
        "concluded"
    } else if info.paused_at.is_some() {
        "paused"
    } else if info.hud.turn_in_flight || info.live_status == Status::Running {
        "running"
    } else if info.live_status == Status::Error {
        "error"
    } else {
        "idle"
    }
}

/// The compact health summary: performer/model/cwd/placement/state,
/// token/cache/cost/side costs, and guardian state.
fn health_lines(info: Option<&ContextInfo>, now_millis: u64) -> Vec<String> {
    let Some(info) = info else {
        return vec![
            "  performer: — · model: — · cwd: — · placement: — · state: —".to_string(),
            "  tokens: — · cache: — · cost: —".to_string(),
            "  guardian: none".to_string(),
        ];
    };
    let performer = info
        .performer
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(crate::app::NO_PERFORMER);
    let model = if info.performed_by_person {
        "person".to_string()
    } else {
        kaijutsu_present::context::model_route(&info.provider, &info.model, info.hud.model_effort.as_deref())
            .unwrap_or_else(|| "—".to_string())
    };
    let cwd = info
        .cwd
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "—".to_string());
    let line1 = format!(
        "  performer: {performer} · model: {model} · cwd: {cwd} · placement: {} · state: {}",
        placement_label(info),
        state_label(info),
    );

    let mut usage = Vec::new();
    match info.context_used_tokens {
        Some(used) => {
            let tokens = crate::status::TokenFigure { used, window: info.context_window }.figure();
            let pct = info
                .context_used_pct
                .map(|p| format!(" ({p:.0}%)"))
                .unwrap_or_default();
            usage.push(format!("tokens: {}{pct}", tokens.text));
        }
        None => usage.push("tokens: —".to_string()),
    }
    let cache = crate::status::cache_health(info, now_millis);
    let mut cache_parts = Vec::new();
    if let Some(share) = cache.cached_share {
        cache_parts.push(format!("{share}%"));
    }
    if let Some(ttl) = cache.ttl {
        cache_parts.push(format!("ttl {}s", ttl.as_secs()));
    }
    if let Some(age) = cache.age_figure() {
        cache_parts.push(format!("last call {}", age.text));
    }
    if cache_parts.is_empty() {
        usage.push("cache: —".to_string());
    } else {
        usage.push(format!("cache: {}", cache_parts.join(" · ")));
    }
    let mut cost_parts = Vec::new();
    if let Some(cost) = info.cost.as_ref().and_then(crate::status::cost_figure) {
        cost_parts.push(format!("cost: {}", cost.text));
    }
    let side: Vec<String> = info
        .side_costs
        .iter()
        .filter_map(|(role, cost)| {
            crate::status::cost_figure(cost).map(|figure| format!("{role} {}", figure.text))
        })
        .collect();
    if !side.is_empty() {
        cost_parts.push(format!("side: {}", side.join(" · ")));
    }
    if cost_parts.is_empty() {
        usage.push("cost: —".to_string());
    } else {
        usage.push(cost_parts.join(" · "));
    }
    let line2 = format!("  {}", usage.join(" · "));

    let hud = &info.hud;
    let mut guardian = Vec::new();
    if let Some(gate) = hud.gate_label.as_deref().filter(|s| !s.is_empty()) {
        guardian.push(format!("gate {gate}"));
    }
    if let Some(tool) = hud.judging_tool.as_deref().filter(|s| !s.is_empty()) {
        guardian.push(format!("judging {tool}"));
    }
    if let Some(vibe) = hud.vibe.as_deref().filter(|s| !s.is_empty()) {
        guardian.push(format!("vibe {vibe}"));
    }
    if hud.bump_streak > 0 || hud.bump_limit > 0 {
        let bump = if hud.bump_limit > 0 {
            format!("bump {}/{}", hud.bump_streak, hud.bump_limit)
        } else {
            format!("bump {}", hud.bump_streak)
        };
        guardian.push(bump);
    }
    if hud.held_refusal {
        guardian.push("held refusal".to_string());
    }
    let line3 = format!(
        "  guardian: {}",
        if guardian.is_empty() { "none".to_string() } else { guardian.join(" · ") },
    );

    vec![line1, line2, line3]
}

/// Hard-wrap one line at `width` display columns, keeping Unicode grapheme
/// clusters whole so combining marks, skin-tone modifiers, flags and ZWJ
/// emoji never split across rows.
fn hard_wrap(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    if display_width(line) <= width {
        return vec![line.to_string()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut columns = 0usize;
    for cluster in UnicodeSegmentation::graphemes(line, true) {
        let w = display_width(cluster);
        if columns + w > width && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            columns = 0;
        }
        current.push_str(cluster);
        columns += w;
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// The indented, wrapped body lines of one trace/error entry.
fn entry_body_lines(content: &str, width: usize, palette: &Palette, style: ratatui::style::Style) -> Vec<Line<'static>> {
    const INDENT: &str = "    ";
    let content = content.trim_end_matches('\n');
    if content.trim().is_empty() {
        return vec![Line::from(Span::styled(
            format!("{INDENT}(empty)"),
            palette.divider(),
        ))];
    }
    let avail = width.saturating_sub(display_width(INDENT)).max(1);
    let mut out = Vec::new();
    for raw in content.split('\n') {
        let expanded = raw.replace('\t', "    ");
        if expanded.is_empty() {
            out.push(Line::default());
            continue;
        }
        for piece in hard_wrap(&expanded, avail) {
            out.push(Line::from(Span::styled(format!("{INDENT}{piece}"), style)));
        }
    }
    out
}

/// The rendered log lines plus each line's stable anchor.
struct AnchoredLog {
    lines: Vec<Line<'static>>,
    anchors: Vec<LineAnchor>,
}

/// The rendered log lines for the entries matching `filter`.
fn log_lines(
    blocks: &[BlockSnapshot],
    filter: &str,
    width: usize,
    now_millis: u64,
    palette: &Palette,
) -> AnchoredLog {
    let needle = filter.trim().to_lowercase();
    let mut out = AnchoredLog { lines: Vec::new(), anchors: Vec::new() };
    for block in diagnostic_blocks(blocks) {
        if !needle.is_empty() && !block.content.to_lowercase().contains(&needle) {
            continue;
        }
        let is_error = block.kind == BlockKind::Error;
        let kind = if is_error { "error" } else { "trace" };
        let age = Duration::from_millis(now_millis.saturating_sub(block.created_at));
        // Kind and short key lead so they stay readable at narrow widths.
        let header = format!(
            "  {kind} · {}#{} · {} · {}",
            block.id.principal_id.short(),
            block.id.seq,
            crate::render::wallclock(block.created_at),
            crate::status::format_age(age),
        );
        let (header_style, body_style) = if is_error {
            (palette.alarm().add_modifier(Modifier::BOLD), palette.alarm())
        } else {
            (palette.status_active().add_modifier(Modifier::BOLD), palette.status())
        };
        let mut entry = Vec::new();
        for piece in hard_wrap(&header, width) {
            entry.push(Line::from(Span::styled(piece, header_style)));
        }
        entry.extend(entry_body_lines(&block.content, width, palette, body_style));
        for (offset, line) in entry.into_iter().enumerate() {
            out.lines.push(line);
            out.anchors.push(LineAnchor { block: block.id, line: offset });
        }
    }
    out
}

fn log_heading_line(blocks: &[BlockSnapshot], filter: &str, width: usize, palette: &Palette) -> Line<'static> {
    let total = diagnostic_blocks(blocks).count();
    let needle = filter.trim().to_lowercase();
    let shown = diagnostic_blocks(blocks)
        .filter(|block| needle.is_empty() || block.content.to_lowercase().contains(&needle))
        .count();
    let filter_part = if filter.is_empty() {
        String::new()
    } else {
        format!(" · filter: {filter}")
    };
    styled_line(
        &format!(" TRACES & RC LIFECYCLE · {shown}/{total}{filter_part}"),
        width,
        palette.status_active(),
    )
}

fn empty_note_line(blocks: &[BlockSnapshot], width: usize, palette: &Palette) -> Line<'static> {
    let note = if diagnostic_blocks(blocks).next().is_none() {
        "No rc traces or diagnostics recorded in this context yet."
    } else {
        "No traces match this filter."
    };
    let fitted = ellipsize(note, width);
    let pad = width.saturating_sub(display_width(&fitted)) / 2;
    Line::from(Span::styled(
        format!("{}{fitted}", " ".repeat(pad)),
        palette.divider(),
    ))
}

fn rule_line(width: usize, palette: &Palette) -> Line<'static> {
    Line::from(Span::styled("─".repeat(width), palette.divider()))
}

fn styled_line(text: &str, width: usize, style: ratatui::style::Style) -> Line<'static> {
    Line::from(Span::styled(ellipsize(text, width), style))
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    header_h: usize,
    same_row: bool,
    title: &str,
    width: usize,
    palette: &Palette,
) {
    if area.height == 0 {
        return;
    }
    if header_h == 1 && same_row {
        let title_w = display_width(title);
        let hint_w = display_width(HINT);
        let gap = width.saturating_sub(title_w + hint_w);
        let header = Line::from(vec![
            Span::styled(title.to_string(), palette.status_active()),
            Span::styled(" ".repeat(gap), palette.status_bar()),
            Span::styled(HINT.to_string(), palette.status_bar()),
        ]);
        frame.render_widget(Paragraph::new(header), area);
    } else if header_h == 2 {
        let lines = vec![
            styled_line(title, width, palette.status_active()),
            styled_line(&format!(" {HINT}"), width, palette.status_bar()),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    } else {
        frame.render_widget(
            Paragraph::new(styled_line(title, width, palette.status_active())),
            area,
        );
    }
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    model: &DiagnosticsModel,
    notice: Option<&str>,
    armed: bool,
    width: usize,
    palette: &Palette,
) {
    if area.height == 0 {
        return;
    }
    if armed {
        frame.render_widget(
            Paragraph::new(crate::status::legend_line(area.width, palette)),
            area,
        );
    } else if model.filtering {
        let prompt = format!("/ {}", model.filter);
        frame.render_widget(
            Paragraph::new(styled_line(&prompt, width, palette.status_warning())),
            area,
        );
        let cursor_x = display_width(&prompt).min(width.saturating_sub(1));
        frame.set_cursor_position((
            area.x + u16::try_from(cursor_x).unwrap_or(u16::MAX),
            area.y,
        ));
    } else if let Some(notice) = notice {
        let safe = crate::terminal_safe::terminal_safe(&notice.replace('\n', " "));
        frame.render_widget(
            Paragraph::new(styled_line(&safe, width, palette.status_warning())),
            area,
        );
    } else {
        let hint = if model.filter.is_empty() {
            format!(" {FOOTER_HINT}")
        } else {
            format!(" {FOOTER_HINT} · filter: {}", model.filter)
        };
        frame.render_widget(
            Paragraph::new(styled_line(&hint, width, palette.status_bar())),
            area,
        );
    }
}

fn render_scroll_body(
    frame: &mut Frame<'_>,
    area: Rect,
    model: &mut DiagnosticsModel,
    lines: Vec<Line<'static>>,
    anchors: &[Option<LineAnchor>],
) {
    let view_h = usize::from(area.height);
    if view_h == 0 {
        return;
    }
    let max_scroll = lines.len().saturating_sub(view_h);
    model.page = view_h.max(1);
    model.max_scroll = max_scroll;

    // Resolve the held reading position against this frame's lines first:
    // an anchor that still exists keeps the reader on its text (clamped to
    // the new extents), then any queued navigation applies in order.
    let mut next = if model.follow_bottom {
        max_scroll
    } else if let Some(anchor) = model.anchor {
        anchors
            .iter()
            .position(|candidate| *candidate == Some(anchor))
            .map(|at| at.min(max_scroll))
            .unwrap_or_else(|| model.scroll.min(max_scroll))
    } else {
        model.scroll.min(max_scroll)
    };
    let pending = std::mem::take(&mut model.pending);
    for nav in pending {
        match nav {
            DiagnosticNav::Top => {
                next = 0;
                model.follow_bottom = false;
            }
            DiagnosticNav::Bottom => {
                next = max_scroll;
                model.follow_bottom = true;
            }
            DiagnosticNav::Lines(delta) => {
                next = (next as isize + delta).clamp(0, max_scroll as isize) as usize;
                model.follow_bottom = false;
            }
            DiagnosticNav::Pages(delta) => {
                let step = view_h.max(1) as isize;
                next = (next as isize + delta * step).clamp(0, max_scroll as isize) as usize;
                model.follow_bottom = false;
            }
        }
    }
    next = next.min(max_scroll);
    model.scroll = next;
    model.anchor = anchors.get(next).copied().flatten();
    let visible: Vec<Line<'static>> = lines.into_iter().skip(next).take(view_h).collect();
    frame.render_widget(Paragraph::new(visible), area);
}

/// Draw the full-screen Context Diagnostics view onto `frame`.
#[allow(clippy::too_many_arguments)]
pub fn draw_fullscreen(
    frame: &mut Frame<'_>,
    model: &mut DiagnosticsModel,
    info: Option<&ContextInfo>,
    current: Option<ContextId>,
    blocks: &[BlockSnapshot],
    now_millis: u64,
    notice: Option<&str>,
    armed: bool,
    palette: &Palette,
) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width.max(1));
    let height = usize::from(area.height);

    let short = current.map(|id| id.short()).unwrap_or_else(|| "—".to_string());
    let label = info
        .map(|info| info.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| short.clone());
    let traces = blocks.iter().filter(|b| b.kind == BlockKind::Trace).count();
    let errors = blocks.iter().filter(|b| b.kind == BlockKind::Error).count();
    let errors_part = if errors > 0 { format!(" · {errors} errors") } else { String::new() };
    let title = format!(" DIAGNOSTICS · {label} ({short}) · {traces} traces{errors_part}");

    // The header is one row when the title and key hint fit together, else
    // the hint takes its own row (kept only when there is room for a body).
    let same_row = display_width(&title) + 1 + display_width(HINT) <= width;
    let header_h = if same_row || height < 8 { 1 } else { 2 };
    let footer_h = usize::from(height >= 2);

    let wrapped_health: Vec<String> = health_lines(info, now_millis)
        .into_iter()
        .flat_map(|line| hard_wrap(&line, width))
        .collect();
    let log = log_lines(blocks, &model.filter, width, now_millis, palette);

    // When the full health summary cannot fit the fixed band (narrow or tiny
    // terminals), fold the summary and the log into one scrollable body so no
    // field is permanently clipped.
    let band_capacity = height.saturating_sub(header_h + footer_h + 3);
    let unified = height < 8 || wrapped_health.len() > band_capacity;

    if unified {
        let body_h = height.saturating_sub(header_h + footer_h);
        let [header_area, body_area, footer_area] = Layout::vertical([
            Constraint::Length(u16::try_from(header_h).unwrap_or(u16::MAX)),
            Constraint::Length(u16::try_from(body_h).unwrap_or(u16::MAX)),
            Constraint::Length(u16::try_from(footer_h).unwrap_or(u16::MAX)),
        ])
        .areas(area);
        render_header(frame, header_area, header_h, same_row, &title, width, palette);
        if body_area.height > 0 {
            let mut lines: Vec<Line<'static>> = Vec::new();
            let mut anchors: Vec<Option<LineAnchor>> = Vec::new();
            for line in &wrapped_health {
                lines.push(styled_line(line, width, palette.status()));
                anchors.push(None);
            }
            lines.push(rule_line(width, palette));
            anchors.push(None);
            lines.push(log_heading_line(blocks, &model.filter, width, palette));
            anchors.push(None);
            if log.lines.is_empty() {
                lines.push(empty_note_line(blocks, width, palette));
                anchors.push(None);
            } else {
                for (line, anchor) in log.lines.into_iter().zip(log.anchors) {
                    lines.push(line);
                    anchors.push(Some(anchor));
                }
            }
            render_scroll_body(frame, body_area, model, lines, &anchors);
        }
        render_footer(frame, footer_area, model, notice, armed, width, palette);
        return;
    }

    let after_chrome = height.saturating_sub(header_h + footer_h);
    let (rule_h, loghead_h) = match after_chrome {
        0 => (0, 0),
        1 => (0, 1),
        _ => (1, 1),
    };
    let remaining = after_chrome.saturating_sub(rule_h + loghead_h);
    let health_h = wrapped_health.len().min(remaining.saturating_sub(1));
    let body_h = remaining.saturating_sub(health_h);

    let [header_area, health_area, rule_area, loghead_area, body_area, footer_area] = Layout::vertical([
        Constraint::Length(u16::try_from(header_h).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(health_h).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(rule_h).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(loghead_h).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(body_h).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(footer_h).unwrap_or(u16::MAX)),
    ])
    .areas(area);

    render_header(frame, header_area, header_h, same_row, &title, width, palette);

    if health_area.height > 0 {
        let lines: Vec<Line<'static>> = wrapped_health
            .iter()
            .take(usize::from(health_area.height))
            .map(|line| styled_line(line, width, palette.status()))
            .collect();
        frame.render_widget(Paragraph::new(lines), health_area);
    }

    if rule_area.height > 0 {
        frame.render_widget(Paragraph::new(rule_line(width, palette)), rule_area);
    }

    if loghead_area.height > 0 {
        frame.render_widget(
            Paragraph::new(log_heading_line(blocks, &model.filter, width, palette)),
            loghead_area,
        );
    }

    if body_area.height > 0 {
        if log.lines.is_empty() {
            let view_h = usize::from(body_area.height);
            // Settle queued navigation at the zero extent of an empty frame:
            // a relative key (e.g. PageDown) must not replay on the first
            // trace that arrives later, while `G` keeps its bottom pin for it.
            let pending = std::mem::take(&mut model.pending);
            for nav in pending {
                match nav {
                    DiagnosticNav::Top => model.follow_bottom = false,
                    DiagnosticNav::Bottom => model.follow_bottom = true,
                    DiagnosticNav::Lines(_) | DiagnosticNav::Pages(_) => model.follow_bottom = false,
                }
            }
            model.page = view_h.max(1);
            model.max_scroll = 0;
            model.scroll = 0;
            model.anchor = None;
            let mut rows = vec![Line::default(); view_h];
            rows[view_h / 2] = empty_note_line(blocks, width, palette);
            frame.render_widget(Paragraph::new(rows), body_area);
        } else {
            let anchors: Vec<Option<LineAnchor>> = log.anchors.into_iter().map(Some).collect();
            render_scroll_body(frame, body_area, model, log.lines, &anchors);
        }
    }

    render_footer(frame, footer_area, model, notice, armed, width, palette);
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_client::ContextCost;
    use kaijutsu_types::{BlockId, BlockSnapshotBuilder, PrincipalId, Role};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn info(id: ContextId) -> ContextInfo {
        ContextInfo {
            id,
            label: "kaijutsu".to_string(),
            forked_from: None,
            provider: "gateway".to_string(),
            model: "org/model".to_string(),
            created_at: 1_000,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: Status::Running,
            last_activity_at: None,
            track_id: None,
            promoted_at: None,
            pinned_slot: Some(0),
            demoted_at: None,
            paused_at: None,
            context_window: Some(1_000),
            context_used_tokens: Some(1_000),
            context_used_pct: Some(42.0),
            background_running_count: 0,
            background_oldest_running_started_at: None,
            background_last_finished_at: None,
            background_last_finished_status: None,
            background_last_exit_code: None,
            origin_host: None,
            cwd: Some("/work/demo".into()),
            last_call_at: Some(760_000),
            cache_read_tokens: Some(910),
            cache_write_tokens: None,
            cache_ttl_secs: Some(300),
            input_tokens: Some(1_000),
            cost: Some(ContextCost { micros: 1_240_000, priced_calls: 2, unpriced_calls: 0 }),
            side_costs: vec![
                ("guardian".to_string(), ContextCost { micros: 20_000, priced_calls: 1, unpriced_calls: 0 }),
                ("judge".to_string(), ContextCost { micros: 30_000, priced_calls: 1, unpriced_calls: 0 }),
            ],
            performer: Some("coder".to_string()),
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: kaijutsu_types::ContextHud {
                model_effort: Some("high".to_string()),
                gate_label: Some("luna".to_string()),
                judging_tool: Some("shell".to_string()),
                vibe: Some("🌊".to_string()),
                bump_streak: 2,
                bump_limit: 3,
                held_refusal: true,
                ..Default::default()
            },
        }
    }

    fn block(
        context: ContextId,
        seq: u64,
        kind: BlockKind,
        created_at: u64,
        content: &str,
    ) -> BlockSnapshot {
        BlockSnapshotBuilder::new(BlockId::new(context, PrincipalId::new(), seq), kind)
            .role(Role::System)
            .status(if kind == BlockKind::Error { Status::Error } else { Status::Done })
            .created_at(created_at)
            .content(content)
            .build()
    }

    fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn render(
        model: &mut DiagnosticsModel,
        info: Option<&ContextInfo>,
        current: Option<ContextId>,
        blocks: &[BlockSnapshot],
        now: u64,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
        let palette = Palette::builtin();
        terminal
            .draw(|frame| {
                draw_fullscreen(frame, model, info, current, blocks, now, None, false, &palette);
            })
            .expect("draw");
        rows(&terminal)
    }

    fn press(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    fn screen_has(screen: &[String], needle: &str) -> bool {
        screen.iter().any(|row| row.contains(needle))
    }

    /// Render the view from the top, paging down until the bottom, and return
    /// every row that was ever visible.
    fn collect_scroll(
        model: &mut DiagnosticsModel,
        info: Option<&ContextInfo>,
        current: Option<ContextId>,
        blocks: &[BlockSnapshot],
        width: u16,
        height: u16,
    ) -> String {
        model.handle_key(press(crossterm::event::KeyCode::Char('g')));
        let mut seen = String::new();
        let mut last = usize::MAX;
        loop {
            let screen = render(model, info, current, blocks, 1_000_000, width, height);
            assert_eq!(screen.len(), usize::from(height));
            seen.push_str(&screen.join("\n"));
            seen.push('\n');
            if model.scroll == last {
                break;
            }
            last = model.scroll;
            model.handle_key(press(crossterm::event::KeyCode::PageDown));
        }
        seen
    }

    #[test]
    fn renders_header_health_and_unfolded_traces_and_errors() {
        let id = ContextId::new();
        let info = info(id);
        let now = 1_000_000;
        let trace = block(
            id,
            1,
            BlockKind::Trace,
            now - 60_000,
            "* S10 coder/create/S10-binding.kai  [ ok ]\n--- stdout ---\nbound",
        );
        let error = block(
            id,
            2,
            BlockKind::Error,
            now - 30_000,
            "rc S40-cache.kai exit 1: /config/rc/S40-cache.kai\n--- stderr ---\nboom",
        );
        let blocks = vec![trace.clone(), error.clone()];
        let mut model = DiagnosticsModel::new();
        let screen = render(&mut model, Some(&info), Some(id), &blocks, now, 140, 24);
        let all = screen.join("\n");

        assert!(screen[0].contains("DIAGNOSTICS"), "{all}");
        assert!(screen[0].contains("kaijutsu"), "{all}");
        assert!(screen[0].contains(&id.short()), "{all}");
        assert!(screen[0].contains("1 traces"), "{all}");
        assert!(screen[0].contains("1 errors"), "{all}");
        assert!(all.contains("[j/k scroll · g/G top/bottom · / filter · Esc close]"), "{all}");

        assert!(all.contains("performer: coder"), "{all}");
        assert!(all.contains("model: gateway/org/model (high)"), "{all}");
        assert!(all.contains("cwd: /work/demo"), "{all}");
        assert!(all.contains("placement: pinned 0"), "{all}");
        assert!(all.contains("state: running"), "{all}");
        assert!(all.contains("tokens: 1.0/1.0k (42%)"), "{all}");
        assert!(all.contains("cache: 91% · ttl 300s · last call 4m"), "{all}");
        assert!(all.contains("cost: $1.24"), "{all}");
        assert!(all.contains("guardian $0.020"), "{all}");
        assert!(all.contains("judge $0.030"), "{all}");
        assert!(all.contains("guardian: gate luna"), "{all}");
        assert!(all.contains("judging shell"), "{all}");
        assert!(all.contains("vibe 🌊"), "{all}");
        assert!(all.contains("bump 2/3"), "{all}");
        assert!(all.contains("held refusal"), "{all}");

        // Unfolded trace and error entries with age, kind, short key and full text.
        assert!(all.contains("1m00s"), "{all}");
        assert!(all.contains("30s"), "{all}");
        assert!(all.contains("trace"), "{all}");
        assert!(all.contains("error"), "{all}");
        assert!(all.contains(&format!("{}#1", trace.id.principal_id.short())), "{all}");
        assert!(all.contains(&format!("{}#2", error.id.principal_id.short())), "{all}");
        assert!(all.contains("S10 coder/create/S10-binding.kai"), "{all}");
        assert!(all.contains("bound"), "{all}");
        assert!(all.contains("rc S40-cache.kai exit 1"), "{all}");
        assert!(all.contains("boom"), "{all}");
        assert!(!all.contains('▸'), "unfolded by default: {all}");
    }

    #[test]
    fn narrow_terminal_and_empty_traces_render_without_panicking() {
        let id = ContextId::new();
        let info = info(id);
        let mut model = DiagnosticsModel::new();
        let screen = render(&mut model, Some(&info), Some(id), &[], 1_000_000, 40, 10);
        assert_eq!(screen.len(), 10);
        assert!(screen[0].contains("DIAGNOSTICS"), "{screen:?}");
        let empty_seen = collect_scroll(&mut model, Some(&info), Some(id), &[], 40, 10);
        assert!(empty_seen.contains("No rc traces"), "{empty_seen}");

        // No info and no blocks (an unattached / empty context).
        let empty = render(&mut model, None, None, &[], 1_000_000, 40, 10);
        assert_eq!(empty.len(), 10);
        assert!(empty[0].contains("DIAGNOSTICS"), "{empty:?}");

        // Non-empty log with multibyte and ZWJ emoji on tiny screens: the
        // scrollable body holds the full wrapping health summary plus the log,
        // and kind + short key stay readable at 20 columns.
        let body = format!(
            "漢字 e\u{301} {} {}\n{}",
            "👨‍👩‍👧‍👦",
            "word ".repeat(20),
            "👨‍👩‍👧‍👦".repeat(2),
        );
        let rich = block(id, 1, BlockKind::Trace, 0, &body);
        let seen = collect_scroll(&mut model, Some(&info), Some(id), &[rich.clone()], 20, 6);
        assert!(seen.contains("performer:"), "health summary is scrollable, not clipped: {seen}");
        assert!(seen.contains("model:"), "health summary is scrollable, not clipped: {seen}");
        assert!(seen.contains("guardian:"), "health summary is scrollable, not clipped: {seen}");
        assert!(seen.contains("trace"), "log kind stays readable: {seen}");
        assert!(
            seen.contains(&format!("{}#1", rich.id.principal_id.short())),
            "log short key stays readable: {seen}"
        );

        // A very short screen still draws without panicking.
        let tiny4 = render(&mut model, Some(&info), Some(id), &[rich], 1_000_000, 20, 4);
        assert_eq!(tiny4.len(), 4);
        let short = render(&mut model, None, Some(id), &[], 1_000_000, 8, 2);
        assert_eq!(short.len(), 2);
    }

    #[test]
    fn empty_tiny_viewports_scroll_health_and_the_empty_note() {
        let id = ContextId::new();
        let info = info(id);
        let mut model = DiagnosticsModel::new();
        for (width, height) in [(20, 6), (20, 4)] {
            let seen = collect_scroll(&mut model, Some(&info), Some(id), &[], width, height);
            assert!(seen.contains("performer:"), "{width}x{height}: {seen}");
            assert!(seen.contains("guardian:"), "{width}x{height}: {seen}");
            assert!(seen.contains("No rc traces"), "{width}x{height}: {seen}");
        }
    }

    #[test]
    fn hard_wrap_keeps_grapheme_clusters_whole() {
        let family = "👨‍👩‍👧‍👦";
        let line = family.repeat(3);
        let pieces = hard_wrap(&line, 4);
        assert!(pieces.len() > 1);
        for piece in &pieces {
            let count = piece.matches(family).count();
            assert!(count >= 1);
            assert_eq!(
                *piece,
                family.repeat(count),
                "a ZWJ emoji must not split across rows: {piece:?}"
            );
        }

        let combined = "e\u{301}".repeat(4);
        for piece in hard_wrap(&combined, 3) {
            let mut prev = None;
            for ch in piece.chars() {
                if ch == '\u{301}' {
                    assert_eq!(prev, Some('e'), "combining mark detached: {piece:?}");
                }
                prev = Some(ch);
            }
            assert_eq!(
                piece.chars().filter(|&ch| ch == 'e').count() * 2,
                piece.chars().count(),
                "a base letter was cut from its combining mark: {piece:?}"
            );
        }

        // A Fitzpatrick skin-tone modifier is part of the same cluster.
        let toned = "xx👍🏽x";
        let pieces = hard_wrap(toned, 4);
        assert!(pieces.iter().any(|piece| piece.contains("👍🏽")), "{pieces:?}");
        assert_eq!(pieces.join(""), toned);
        for piece in &pieces {
            assert_eq!(
                piece.matches('👍').count(),
                piece.matches('🏽').count(),
                "skin-tone modifier detached from its base: {piece:?}"
            );
        }

        let regional = |ch: char| ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch);
        let flags = "🇯🇵🇺🇸";
        for piece in hard_wrap(flags, 2) {
            let count = piece.chars().filter(|ch| regional(*ch)).count();
            assert_eq!(count % 2, 0, "a flag pair must stay together: {piece:?}");
        }
    }

    #[test]
    fn scrolling_j_k_g_g_and_page_keys() {
        let id = ContextId::new();
        let body = (0..40).map(|n| format!("trace-line-{n}")).collect::<Vec<_>>().join("\n");
        let blocks = vec![block(id, 1, BlockKind::Trace, 0, &body)];
        let mut model = DiagnosticsModel::new();
        let top = render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert!(screen_has(&top, "trace-line-0"), "{top:?}");
        assert_eq!(model.scroll, 0);
        assert!(model.max_scroll > 0, "the log is taller than the viewport");

        model.handle_key(press(crossterm::event::KeyCode::Char('G')));
        let bottom = render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert!(screen_has(&bottom, "trace-line-39"), "{bottom:?}");
        assert!(!screen_has(&bottom, "trace-line-0"), "{bottom:?}");
        assert_eq!(model.scroll, model.max_scroll);

        model.handle_key(press(crossterm::event::KeyCode::Char('k')));
        render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert_eq!(model.scroll, model.max_scroll - 1);

        model.handle_key(press(crossterm::event::KeyCode::Char('g')));
        let back_top = render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert!(screen_has(&back_top, "trace-line-0"), "{back_top:?}");
        assert_eq!(model.scroll, 0);

        model.handle_key(press(crossterm::event::KeyCode::Char('j')));
        render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert_eq!(model.scroll, 1);
        model.handle_key(press(crossterm::event::KeyCode::Down));
        render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert_eq!(model.scroll, 2);
        model.handle_key(press(crossterm::event::KeyCode::Up));
        render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert_eq!(model.scroll, 1);

        model.handle_key(press(crossterm::event::KeyCode::PageDown));
        render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert_eq!(model.scroll, 1 + model.page);
        model.handle_key(press(crossterm::event::KeyCode::PageUp));
        render(&mut model, None, Some(id), &blocks, 10_000, 80, 14);
        assert_eq!(model.scroll, 1);
    }

    #[test]
    fn filter_narrows_the_log_and_esc_cancels_editing_first() {
        let id = ContextId::new();
        let blocks = vec![
            block(id, 1, BlockKind::Trace, 0, "S40-cache.kai ready\nloaded cache"),
            block(id, 2, BlockKind::Trace, 0, "S10-binding.kai ready\nbound key"),
        ];
        let mut model = DiagnosticsModel::new();
        let all = render(&mut model, None, Some(id), &blocks, 1_000, 80, 16);
        assert!(screen_has(&all, "loaded cache"), "{all:?}");
        assert!(screen_has(&all, "bound key"), "{all:?}");

        for ch in ['/', 'c', 'a', 'c', 'h', 'e'] {
            assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Char(ch))), DiagnosticsOutcome::None);
        }
        assert!(model.filtering);
        // `q` while filtering types into the filter instead of closing.
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Char('q'))), DiagnosticsOutcome::None);
        assert_eq!(model.filter, "cacheq");
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Backspace)), DiagnosticsOutcome::None);
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Enter)), DiagnosticsOutcome::None);
        assert!(!model.filtering);

        let filtered = render(&mut model, None, Some(id), &blocks, 1_000, 80, 16);
        assert!(screen_has(&filtered, "loaded cache"), "{filtered:?}");
        assert!(!screen_has(&filtered, "bound key"), "{filtered:?}");
        assert!(screen_has(&filtered, "filter: cache"), "{filtered:?}");

        // No match yields a clean note.
        model.handle_key(press(crossterm::event::KeyCode::Char('/')));
        for ch in ['z', 'z', 'z'] {
            model.handle_key(press(crossterm::event::KeyCode::Char(ch)));
        }
        model.handle_key(press(crossterm::event::KeyCode::Enter));
        let none = render(&mut model, None, Some(id), &blocks, 1_000, 80, 16);
        assert!(screen_has(&none, "No traces match this filter."), "{none:?}");

        // Esc inside filter editing clears it but keeps the overlay open.
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Char('/'))), DiagnosticsOutcome::None);
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Esc)), DiagnosticsOutcome::None);
        assert!(!model.filtering);
        assert!(model.filter.is_empty());
        let cleared = render(&mut model, None, Some(id), &blocks, 1_000, 80, 16);
        assert!(screen_has(&cleared, "bound key"), "{cleared:?}");
    }

    #[test]
    fn bottom_pin_follows_new_traces_and_insertion_above_keeps_the_reader_anchored() {
        let id = ContextId::new();
        let lines = (0..20).map(|i| format!("line-{i:02}")).collect::<Vec<_>>().join("\n");
        let first = vec![block(id, 1, BlockKind::Trace, 0, &lines)];
        let mut model = DiagnosticsModel::new();
        render(&mut model, None, Some(id), &first, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('G')));
        let bottom = render(&mut model, None, Some(id), &first, 10_000, 80, 14);
        assert!(screen_has(&bottom, "line-19"), "{bottom:?}");

        let mut appended = first.clone();
        appended.push(block(id, 2, BlockKind::Trace, 0, "newest-tail"));
        let follow = render(&mut model, None, Some(id), &appended, 10_000, 80, 14);
        assert!(screen_has(&follow, "newest-tail"), "bottom pin follows appended traces: {follow:?}");
        assert!(model.follow_bottom);

        // Leave the bottom, hold a mid-log line, then insert a new trace above it.
        model.handle_key(press(crossterm::event::KeyCode::Char('g')));
        render(&mut model, None, Some(id), &appended, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('j')));
        model.handle_key(press(crossterm::event::KeyCode::Char('j')));
        let held = render(&mut model, None, Some(id), &appended, 10_000, 80, 14);
        assert!(!model.follow_bottom);
        let held_scroll = model.scroll;
        let before_row = held
            .iter()
            .position(|row| row.contains("line-02"))
            .unwrap_or_else(|| panic!("line-02 is visible: {held:?}"));

        let mut inserted = vec![block(id, 9, BlockKind::Trace, 0, "inserted-a\ninserted-b")];
        inserted.extend(appended.clone());
        let after = render(&mut model, None, Some(id), &inserted, 10_000, 80, 14);
        assert_eq!(
            model.scroll,
            held_scroll + 3,
            "scroll shifted by the inserted header + two body lines: {after:?}"
        );
        let after_row = after
            .iter()
            .position(|row| row.contains("line-02"))
            .unwrap_or_else(|| panic!("line-02 is still visible: {after:?}"));
        assert_eq!(after_row, before_row, "the reader stayed on the same text: {after:?}");
    }

    #[test]
    fn queued_navigation_resolves_after_anchor_on_insertion_above() {
        let id = ContextId::new();
        let lines = (0..20).map(|i| format!("line-{i:02}")).collect::<Vec<_>>().join("\n");
        let base = vec![block(id, 1, BlockKind::Trace, 0, &lines)];
        let mut model = DiagnosticsModel::new();
        render(&mut model, None, Some(id), &base, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('g')));
        render(&mut model, None, Some(id), &base, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('j')));
        model.handle_key(press(crossterm::event::KeyCode::Char('j')));
        let held = render(&mut model, None, Some(id), &base, 10_000, 80, 14);
        assert_eq!(model.scroll, 2);
        let before_row = held
            .iter()
            .position(|row| row.contains("line-02"))
            .unwrap_or_else(|| panic!("line-02 visible before insertion: {held:?}"));

        let mut inserted = vec![block(id, 9, BlockKind::Trace, 0, "inserted-a\ninserted-b")];
        inserted.extend(base.clone());

        // Insert above and press j before the next repaint: the anchor resolves
        // first, then the queued line step applies.
        model.handle_key(press(crossterm::event::KeyCode::Char('j')));
        let after_j = render(&mut model, None, Some(id), &inserted, 10_000, 80, 14);
        assert_eq!(model.scroll, 2 + 3 + 1);
        let row_j = after_j
            .iter()
            .position(|row| row.contains("line-02"))
            .unwrap_or_else(|| panic!("line-02 visible after queued j: {after_j:?}"));
        assert_eq!(row_j + 1, before_row, "queued j moved one row from the anchor: {after_j:?}");

        // Insert another trace above and press g before repaint: top wins,
        // clearing the old anchor.
        let mut inserted2 = vec![block(id, 8, BlockKind::Trace, 0, "inserted-c")];
        inserted2.extend(inserted);
        model.handle_key(press(crossterm::event::KeyCode::Char('g')));
        let after_g = render(&mut model, None, Some(id), &inserted2, 10_000, 80, 14);
        assert_eq!(model.scroll, 0);
        assert!(!model.follow_bottom);
        assert!(screen_has(&after_g, "inserted-c"), "{after_g:?}");
    }

    #[test]
    fn surviving_anchor_clamps_when_viewport_grows_or_tail_shrinks() {
        let id = ContextId::new();
        let lines = |prefix: &str, n: usize| {
            (0..n).map(|i| format!("{prefix}-{i:02}")).collect::<Vec<_>>().join("\n")
        };
        let principal = PrincipalId::new();
        let mk = |seq: u64, text: &str| {
            BlockSnapshotBuilder::new(BlockId::new(id, principal, seq), BlockKind::Trace)
                .role(Role::System)
                .status(Status::Done)
                .created_at(0)
                .content(text)
                .build()
        };
        let a = mk(1, &lines("a", 10));
        let b = mk(2, &lines("b", 10));
        let two = vec![a.clone(), b];
        let mut model = DiagnosticsModel::new();
        render(&mut model, None, Some(id), &two, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('G')));
        render(&mut model, None, Some(id), &two, 10_000, 80, 14);
        let bottom_scroll = model.scroll;
        assert!(bottom_scroll > 1);
        // Step off the pin so the next frame resolves through the held anchor.
        model.handle_key(press(crossterm::event::KeyCode::Char('k')));
        render(&mut model, None, Some(id), &two, 10_000, 80, 14);
        assert!(!model.follow_bottom);
        let held_scroll = model.scroll;
        assert!(held_scroll > 0);

        // Grow the viewport: the anchor survives at its old index but the new
        // max_scroll is smaller, so scroll clamps into range.
        let grown = render(&mut model, None, Some(id), &two, 10_000, 80, 30);
        assert!(model.max_scroll < held_scroll);
        assert_eq!(model.scroll, model.max_scroll, "clamped to the new max_scroll: {grown:?}");
        assert!(model.scroll <= model.max_scroll);

        // Back to the short viewport, scroll to the bottom, step off the pin
        // again, then shrink the tail while the anchor line still exists.
        render(&mut model, None, Some(id), &two, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('G')));
        render(&mut model, None, Some(id), &two, 10_000, 80, 14);
        model.handle_key(press(crossterm::event::KeyCode::Char('k')));
        render(&mut model, None, Some(id), &two, 10_000, 80, 14);
        assert!(!model.follow_bottom);
        let before = model.scroll;
        // Same principal + seq as `b`, so its BlockId survives and the anchor
        // resolves to the surviving line before clamping.
        let shortened = vec![a, mk(2, &lines("b", 7))];
        let clamped = render(&mut model, None, Some(id), &shortened, 10_000, 80, 14);
        assert!(model.max_scroll < before);
        assert_eq!(model.scroll, model.max_scroll, "clamped to the shrunken tail: {clamped:?}");
        assert!(model.scroll <= model.max_scroll);
    }

    #[test]
    fn queued_navigation_does_not_survive_an_empty_frame() {
        let id = ContextId::new();
        let body = (0..40).map(|i| format!("trace-line-{i:02}")).collect::<Vec<_>>().join("\n");
        let trace = block(id, 1, BlockKind::Trace, 0, &body);
        let empty = Vec::new();
        let one = vec![trace];

        // Wide empty context on the fixed band: PageDown is settled at zero
        // extent and must not replay once the first trace arrives.
        let mut model = DiagnosticsModel::new();
        render(&mut model, None, Some(id), &empty, 10_000, 80, 24);
        model.handle_key(press(crossterm::event::KeyCode::PageDown));
        let frame = render(&mut model, None, Some(id), &empty, 10_000, 80, 24);
        assert!(screen_has(&frame, "No rc traces"), "{frame:?}");
        let after = render(&mut model, None, Some(id), &one, 10_000, 80, 24);
        assert_eq!(model.scroll, 0, "stale PageDown replayed on the new trace: {after:?}");
        assert!(screen_has(&after, "trace-line-00"), "{after:?}");

        // `G` on the empty frame still pins the new trace to the bottom.
        let mut pinned = DiagnosticsModel::new();
        render(&mut pinned, None, Some(id), &empty, 10_000, 80, 24);
        pinned.handle_key(press(crossterm::event::KeyCode::Char('G')));
        render(&mut pinned, None, Some(id), &empty, 10_000, 80, 24);
        assert!(pinned.follow_bottom);
        let bottom = render(&mut pinned, None, Some(id), &one, 10_000, 80, 24);
        assert!(pinned.scroll > 0);
        assert_eq!(pinned.scroll, pinned.max_scroll);
        assert!(screen_has(&bottom, "trace-line-39"), "{bottom:?}");
    }

    #[test]
    fn esc_and_q_dismiss_and_clean_exit() {
        let mut model = DiagnosticsModel::new();
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Esc)), DiagnosticsOutcome::Dismiss);
        assert_eq!(model.handle_key(press(crossterm::event::KeyCode::Char('q'))), DiagnosticsOutcome::Dismiss);
        // A key release is not a keystroke.
        let mut release = press(crossterm::event::KeyCode::Esc);
        release.kind = crossterm::event::KeyEventKind::Release;
        assert_eq!(model.handle_key(release), DiagnosticsOutcome::None);
        // A Ctrl chord is never the overlay's; the prefix claims it.
        let chord = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('o'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert_eq!(model.handle_key(chord), DiagnosticsOutcome::None);
    }
}
