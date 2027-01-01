use super::*;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::present::Palette;
use crate::width::{display_width, ellipsize, pad};

fn styled(text: &str, width: usize, style: Style) -> Line<'static> {
    let text = ellipsize(&one_line(text), width);
    let fill = width.saturating_sub(display_width(&text));
    Line::from(Span::styled(format!("{text}{}", " ".repeat(fill)), style))
}

fn rule(width: usize, palette: &Palette) -> Line<'static> {
    Line::from(Span::styled("─".repeat(width), palette.divider()))
}

fn state_label(row: &Row) -> &'static str {
    if row.errored { "error" }
    else if row.running { "running" }
    else if row.paused { "paused" }
    else if row.concluded { "concluded" }
    else if row.demoted { "demoted" }
    else { "idle" }
}

pub(super) fn context_model(info: &ContextInfo) -> Option<String> {
    if info.performed_by_person {
        return None;
    }
    let effort = info.hud.model_effort.as_deref().map(|s| match s {
        "minimal" => "min", "low" => "lo", "medium" => "med", "high" => "hi", "xhigh" => "xhi", _ => s,
    });
    let leaf = info.model.rsplit('/').next().unwrap_or_default();
    kaijutsu_present::context::model_route("", leaf, effort)
}

fn flags(row: &Row) -> String {
    let activity = if row.chatter { '●' } else if row.activity { '@' } else { ' ' };
    let ask = if row.ask { '!' } else { ' ' };
    format!("{activity}{ask}")
}

fn row_gloss(row: &Row) -> &str {
    row.ask_headline.as_deref()
        .or_else(|| (row.running || row.errored || row.chatter).then_some(row.tail.as_deref()).flatten())
        .or(row.intent.as_deref()).or(row.tail.as_deref()).unwrap_or("")
}

fn topic_open(row: &TopicRow) -> bool {
    matches!(row.status.as_str(), "open" | "pinned")
}

fn track_readout(t: &TrackRow) -> String {
    let state = if t.playing { "playing" } else { "stopped" };
    let bpm = t.bpm.map_or_else(|| "—".to_string(), |n| n.to_string());
    format!("{state} · {bpm} bpm · {}.{} {}", t.bar, t.beat, pulse_glyph(t.beat, BEATS_PER_BAR))
}

fn heading(model: &PickerModel, focus: Focus, width: usize, palette: &Palette) -> (Line<'static>, Option<usize>) {
    let selected = model.focus == focus;
    let zoom = if selected && model.zoomed { " · zoomed" } else { "" };
    let title = match focus {
        Focus::Roster if model.horizon_open => format!("Horizon{zoom} · {} of {}", model.visible_roster().len(), model.horizon.len()),
        Focus::Roster => {
            let hidden = if model.show_sessions || !model.filter.is_empty() { 0 } else {
                model.roster.iter().filter(|r| model.folded(r)).count()
            };
            let mirrors = if hidden > 0 { format!("m +{hidden} sessions") } else { "m sessions".to_string() };
            let horizon = if !model.horizon.is_empty() && model.filter.is_empty() { format!(" · +{} horizon", model.horizon.len()) } else { String::new() };
            format!("Roster{zoom} · {} [s sort: {} · {mirrors}]{horizon}", model.visible_roster().len(), model.sort.label())
        }
        Focus::Boards => {
            let topics = model.visible_topics();
            format!("Boards{zoom} · {} recent ({} open) [Tab · Enter]", topics.len(), topics.iter().filter(|t| topic_open(t)).count())
        }
    };
    let style = if selected { palette.status_active() } else { palette.status_bar() };
    let filter = selected && (model.filter_editing || !model.filter.is_empty());
    if !filter || width < 10 {
        return (styled(&title, width, style), None);
    }
    let filter = one_line(&model.filter);
    let right = if model.filter_editing { format!("/ {filter} ") } else { format!("filter: {filter}") };
    let max_right = width.saturating_sub(if model.zoomed { 17 } else { 8 });
    let right = if display_width(&right) <= max_right {
        right
    } else if model.filter_editing {
        // Keep the insertion point visible when the input outgrows the header.
        let mut rest = right.as_str();
        while display_width(rest) > max_right.saturating_sub(1) {
            rest = &rest[rest.chars().next().map_or(0, char::len_utf8)..];
        }
        ellipsize(&format!("…{rest}"), max_right)
    } else {
        ellipsize(&right, max_right)
    };
    let right_width = display_width(&right);
    let left = styled(&title, width - right_width, style).spans.remove(0);
    let cursor = model.filter_editing.then(|| width.saturating_sub(1));
    (Line::from(vec![left, Span::styled(right, palette.status_warning())]), cursor)
}

struct RosterLayout<'a> {
    width: usize,
    context_marker: usize,
    label: usize,
    performer: usize,
    model: usize,
    gate: usize,
    palette: &'a Palette,
}

impl<'a> RosterLayout<'a> {
    fn new(width: usize, rows: &[RosterItem<'_>], palette: &'a Palette) -> Self {
        let contexts = || rows.iter().filter_map(|item| match item { RosterItem::Context(r) => Some(*r), _ => None });
        // Only a visible console with a numeric alias widens the marker column.
        let context_marker = contexts().find(|r| r.own_root_console)
            .map_or(0, |r| display_width(&RosterItem::Context(r).marker()));
        let label = contexts().map(|r| display_width(&r.label)).max().unwrap_or(0)
            .clamp(8, (width / 4).clamp(8, 24));
        let performer = if width >= 32 {
            contexts().map(|r| display_width(&r.performer)).max().unwrap_or(0).clamp(5, (width / 8).clamp(5, 12))
        } else { 0 };
        // Reserve marker, flags, state and age before assigning optional
        // columns. Keep room for the tail and leave the model out first.
        let room = width.saturating_sub(23 + context_marker.saturating_sub(2) + label + performer + usize::from(performer != 0));
        let gate = if width >= 60 {
            contexts().filter_map(|r| r.gate_badge.as_deref()).map(display_width)
                .max().unwrap_or(0).min(room.saturating_sub(8)).min(22)
        } else { 0 };
        let model_room = room.saturating_sub(gate + usize::from(gate != 0) + 8);
        let model = if width >= 76 && model_room >= 12 {
            contexts().filter_map(|r| r.model.as_deref()).map(display_width)
                .max().unwrap_or(0).min(model_room).min(23)
        } else { 0 };
        Self { width, context_marker, label, performer, model, gate, palette }
    }

    fn context(&self, r: &Row, current: bool) -> String {
        let mut out = format!("{} {} {}", if current { '*' } else { ' ' }, flags(r), pad(&r.label, self.label));
        for (value, width) in [(&*r.performer, self.performer), (r.model.as_deref().unwrap_or(""), self.model), (r.gate_badge.as_deref().unwrap_or(""), self.gate)] {
            if width != 0 {
                out.push_str(&format!(" {}", pad(value, width)));
            }
        }
        out.push_str(&format!(" {} {:>3}", pad(state_label(r), 9), format_age(r.age_ms)));
        let gloss = row_gloss(r);
        if !gloss.is_empty() {
            out.push_str(&format!("  {gloss}"));
        }
        out
    }

    fn line(&self, item: RosterItem<'_>, selected: bool, current: Option<ContextId>, now: u64) -> Line<'static> {
        let p = self.palette;
        let style = match item {
            _ if selected => p.copy_selection(),
            RosterItem::Context(r) if r.errored => p.alarm(),
            _ => p.status(),
        };
        let marker_style = match item {
            RosterItem::Context(r) if r.pinned => style.fg(p.status_active().fg.unwrap_or(ratatui::style::Color::Reset)).add_modifier(Modifier::BOLD),
            _ if selected => style.add_modifier(Modifier::DIM),
            _ => p.divider(),
        };
        let mut marker = item.marker();
        if matches!(item, RosterItem::Context(_)) && display_width(&marker) < self.context_marker {
            marker = pad(&marker, self.context_marker);
        }
        let body = match item {
            RosterItem::Context(r) => self.context(r, current == Some(r.context_id)),
            RosterItem::Guardian(g) => format!("  {} · {} · {}", g.name, g.state(now), g.metrics()),
            RosterItem::Track(t) => format!("  {} · {}", t.id, track_readout(t)),
        };
        let tail_width = self.width.saturating_sub(2 + display_width(&marker));
        let tail = ellipsize(&one_line(&body), tail_width);
        let fill = tail_width.saturating_sub(display_width(&tail));
        Line::from(vec![
            Span::styled(if selected { "› " } else { "  " }, style),
            Span::styled(marker, marker_style),
            Span::styled(format!("{tail}{}", " ".repeat(fill)), style),
        ])
    }
}

fn one_line(text: &str) -> String {
    crate::terminal_safe::terminal_safe(&text.replace(['\n', '\r', '\t'], " "))
}

fn topic_line(row: &TopicRow, selected: bool, width: usize, palette: &Palette) -> Line<'static> {
    let cursor = if selected { "›" } else { " " };
    let badge = if topic_open(row) { "●" } else if row.status == "resolved" { "✓" } else { "·" };
    let text = format!("{cursor} {badge} {:>3}  {}  {}p  {}", row.age, row.board, row.post_count, one_line(&row.title));
    styled(&text, width, if selected { palette.copy_selection() } else { palette.status() })
}

fn window(index: usize, total: usize, height: usize) -> usize {
    index.saturating_sub(height / 2).min(total.saturating_sub(height))
}

fn pane(
    frame: &mut ratatui::Frame<'_>, area: Rect, model: &PickerModel, focus: Focus,
    current: Option<ContextId>, palette: &Palette,
) {
    if area.is_empty() { return; }
    let width = usize::from(area.width);
    let height = usize::from(area.height).saturating_sub(1);
    let (head, cursor) = heading(model, focus, width, palette);
    let mut lines = vec![head];
    let focused = model.focus == focus;
    match focus {
        Focus::Roster => {
            let rows = model.visible_roster();
            let layout = RosterLayout::new(width, &rows, palette);
            if rows.is_empty() {
                lines.push(styled("  (no matching contexts)", width, palette.divider()));
            }
            let start = window(model.index, rows.len(), height);
            lines.extend(rows.into_iter().enumerate().skip(start).take(height)
                .map(|(i, row)| layout.line(row, focused && i == model.index, current, model.now)));
        }
        Focus::Boards => {
            let rows = model.visible_topics();
            if rows.is_empty() {
                let status = model.board.status.as_deref().unwrap_or(if model.board.loaded { "(no matching topics)" } else { "loading recent topics…" });
                lines.push(styled(&format!("  {status}"), width, palette.divider()));
            }
            let start = window(model.board_index, rows.len(), height);
            lines.extend(rows.into_iter().enumerate().skip(start).take(height)
                .map(|(i, row)| topic_line(row, focused && i == model.board_index, width, palette)));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
    if let Some(col) = cursor {
        frame.set_cursor_position((area.x + col as u16, area.y));
    }
}

fn context_preview(row: &Row, info: Option<&ContextInfo>, expanded: bool) -> Vec<String> {
    let placement: String = [
        (row.pinned, row.digit.map_or_else(String::new, |n| format!("pinned {n}"))),
        (row.paused, "paused".into()), (row.concluded, "concluded".into()),
        (row.demoted, "demoted".into()), (row.held, "held".into()),
    ].into_iter().filter(|(on, _)| *on).map(|(_, text)| format!(" · {text}")).collect();
    let route = row.model.as_deref().map_or_else(String::new, |m| format!(" · {m}"));
    let gate = row.gate_badge.as_deref().map_or_else(String::new, |g| format!(" · {g}"));
    let mut usage = Vec::new();
    if let Some(info) = info {
        if let Some(used) = info.context_used_tokens {
            usage.push(crate::status::TokenFigure { used, window: info.context_window }.figure().text);
        }
        if let Some(cost) = info.cost.as_ref().and_then(crate::status::cost_figure) {
            usage.push(cost.text);
        }
        usage.extend(info.side_costs.iter().filter_map(|(role, cost)| crate::status::cost_figure(cost).map(|f| format!("{role} {}", f.text))));
    }
    let usage = if usage.is_empty() { String::new() } else { format!(" · {}", usage.join(" · ")) };
    let mut out = vec![format!("{} ({}) · {}{placement}{route}{gate}{usage}", row.label, row.context_id.short(), row.performer)];
    if let Some(intent) = &row.intent {
        out.push(format!("intent: {}", if expanded { intent.clone() } else { one_line(intent) }));
    }
    static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| dirs::home_dir().and_then(|p| p.into_os_string().into_string().ok())).as_deref();
    let cwd = info.and_then(|c| c.cwd.as_deref()).map(|p| kaijutsu_present::kaish::compact_path(&p.display().to_string(), home, 48)).unwrap_or_else(|| "—".into());
    let tags = if row.keywords.is_empty() { String::new() } else { format!(" · tags: {}", row.keywords.join(", ")) };
    let location = format!("cwd: {cwd}{tags}");
    if expanded {
        out.push(location.clone());
    }
    if expanded && !row.ask_details.is_empty() {
        out.extend(row.ask_details.iter().map(|ask| format!("ask: {ask}")));
    } else if let Some(latest) = row.ask_headline.as_deref().or(if expanded { row.tail_body.as_deref() } else { row.tail.as_deref() }) {
        out.push(format!("latest: {latest}"));
    }
    if !expanded {
        out.push(location);
    }
    out
}

fn preview(model: &PickerModel, detail: Option<&ContextInfo>) -> Vec<String> {
    if model.focus == Focus::Boards {
        return model.selected_topic().map_or_else(|| vec!["No topic selected".into()], |t| {
            let mut rows = vec![format!("{} · {} · {} · {}p · {} ago", t.board, t.id, t.status, t.post_count, t.age)];
            if !t.tags.is_empty() {
                rows.push(format!("tags: {}", t.tags.join(", ")));
            }
            match model.board.posts.get(&t.id).and_then(Option::as_ref) {
                Some(Ok(Some(body))) => rows.push(body.to_string()),
                Some(Ok(None)) => rows.push("(no posts)".into()),
                Some(Err(why)) => rows.push(format!("could not read latest post: {why}")),
                None => rows.push("loading…".into()),
            }
            rows
        });
    }
    match model.selected_item() {
        Some(RosterItem::Context(r)) => context_preview(r, detail, model.preview_expanded),
        Some(RosterItem::Guardian(g)) => {
            let state = if g.judging.is_some() { g.state(model.now) } else { format!("watching {} contexts", g.watched.len()) };
            let labels = g.watched.iter().map(|(_, label)| label.as_str()).collect::<Vec<_>>().join(", ");
            let mut lines = vec![format!("⚖ {} · {state}", g.name), g.metrics(), format!("contexts: {labels}")];
            lines.extend(g.asks.iter().map(|(label, headline)| format!("{label}: {headline}")));
            lines
        }
        Some(RosterItem::Track(t)) => vec![format!("Track {} · {}", t.id, track_readout(t)),
            format!("score: {}{}", detail.map_or_else(String::new, |c| format!("{} ", c.label)), t.score_context_id.short())],
        None => vec!["No row selected".into()],
    }
}

fn summary(model: &PickerModel, detail: Option<&ContextInfo>) -> String {
    if model.focus == Focus::Boards {
        return model.selected_topic().map_or_else(|| "No topic selected".into(), |t| {
            format!("Topic {}/{}: {} · {}p · {} ago", model.board_index + 1, model.visible_topics().len(), t.board, t.post_count, t.age)
        });
    }
    let Some(item) = model.selected_item() else { return "No row selected".into() };
    let shape = match item {
        RosterItem::Context(r) => {
            let gate = r.gate_badge.as_ref().map_or_else(String::new, |g| format!(" · {g}"));
            let cost = detail.and_then(|i| i.cost.as_ref()).and_then(crate::status::cost_figure)
                .map_or_else(String::new, |f| format!(" · {}", f.text));
            format!("{}{gate}{cost}", state_label(r))
        }
        RosterItem::Guardian(g) => format!("{} · {} open asks", g.state(model.now), g.asks.len()),
        RosterItem::Track(t) => track_readout(t),
    };
    format!("Row {}/{}: {} ({shape})", model.index + 1, model.visible_roster().len(), item.label())
}

fn hints(m: &PickerModel, width: usize) -> String {
    if m.pin_target.is_some() { return "0-9 pin · Esc cancel".into(); }
    if m.filter_editing {
        let escape = if m.zoomed { "Esc restore" } else { "Esc clear" };
        return format!("Type to filter · Enter apply · {escape}");
    }
    let close = if m.zoomed { "z restore · Esc restore" }
    else if !m.filter.is_empty() { "Esc clear filter" }
    else if m.horizon_open { "h/Esc back" }
    else { "q/Esc close" };
    let options = match m.focus {
        Focus::Boards => "Tab pane · j/k move · Enter topic · / filter",
        Focus::Roster if m.horizon_open => "j/k move · Enter switch · p/P pin · d demote · Z pause/resume · a archive · / filter",
        Focus::Roster => "c console · Tab pane · j/k move · Enter select · 0-9 switch · / filter · h horizon · p/P pin · d demote · Z pause/resume · a archive",
    };
    let zoom = if m.zoomed { "" } else { " · z zoom · Space expand · v preview" };
    let full = format!("{options}{zoom} · {close}");
    if display_width(&full) <= width { return full; }
    let short = match m.focus {
        Focus::Boards => "Tab · Enter topic · / filter · z zoom · Space/v preview",
        Focus::Roster if m.horizon_open => "j/k · Enter · p/P/d/Z/a · / filter · z zoom",
        Focus::Roster => "c console · Tab · Enter · / filter · h horizon · p/P/d/Z/a · z · Space/v",
    };
    let concise = format!("{short} · {close}");
    if display_width(&concise) <= width { concise } else { format!("{close} · {short}") }
}

/// Draw the focused list(s), followed by the selected item's preview and the
/// mode-specific footer. Each pane scrolls its body without moving its header.
pub fn draw_fullscreen(
    frame: &mut ratatui::Frame<'_>, model: &PickerModel, current: Option<ContextId>,
    detail: Option<&ContextInfo>, notice: Option<&str>, armed: bool, palette: &Palette,
) {
    let area = frame.area();
    if area.is_empty() { return; }
    let width = usize::from(area.width);
    let footer_h = area.height.saturating_sub(1).min(2).max(1);
    let list_and_preview = area.height.saturating_sub(footer_h);
    let two_panes = !model.horizon_open && !model.zoomed && list_and_preview >= 5;
    let preview_h = if model.zoomed || model.preview_hidden || area.height < 14 { 0 } else {
        let desired = if model.preview_expanded { (u32::from(area.height) * 45 / 100) as u16 } else if area.height >= 18 { 6 } else { 5 };
        desired.min(list_and_preview.saturating_sub(if two_panes { 5 } else { 2 }))
    };
    let list_h = list_and_preview - preview_h;
    let [lists, preview_area, footer] = Layout::vertical([
        Constraint::Length(list_h), Constraint::Length(preview_h), Constraint::Length(footer_h),
    ]).areas(area);
    if two_panes {
        // Boards gets roughly a third of the list space when both panes
        // overflow. With a short roster, put Boards directly under its rows.
        let board_need = model.visible_topics().len().max(1) + 2;
        let roster_need = model.visible_roster().len().max(1) + 1;
        let board_h = board_need.min(usize::from((list_h / 3 + 1).max(3)))
            .max(usize::from(list_h).saturating_sub(roster_need)) as u16;
        let [roster, separator, boards] = Layout::vertical([
            Constraint::Length(list_h - board_h), Constraint::Length(1), Constraint::Length(board_h - 1),
        ]).areas(lists);
        pane(frame, roster, model, Focus::Roster, current, palette);
        frame.render_widget(Paragraph::new(rule(width, palette)), separator);
        pane(frame, boards, model, Focus::Boards, current, palette);
    } else {
        pane(frame, lists, model, model.focus, current, palette);
    }
    if preview_h > 0 {
        let [separator, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(preview_area);
        frame.render_widget(Paragraph::new(rule(width, palette)), separator);
        let rows: Vec<_> = preview(model, detail).into_iter().flat_map(|s| {
            s.split('\n').map(|l| format!("  {}", one_line(l))).collect::<Vec<_>>()
        }).collect();
        let lines = rows.into_iter().map(|s| if model.preview_expanded { Line::from(s) } else { Line::from(ellipsize(&s, width)) }).collect::<Vec<_>>();
        let body_text = Paragraph::new(lines).style(palette.status());
        frame.render_widget(if model.preview_expanded { body_text.wrap(Wrap { trim: false }) } else { body_text }, body);
    }
    let readout = if armed {
        crate::status::legend_line(area.width, palette)
    } else if let Some((_, label)) = &model.pin_target {
        styled(&format!("pin {label} to slot 0-9 (Esc cancels)"), width, palette.status_warning())
    } else if let Some(notice) = notice {
        styled(&one_line(notice), width, palette.status_warning())
    } else {
        styled(&summary(model, detail), width, palette.status_active())
    };
    let hints = styled(&hints(model, width), width, palette.status_bar());
    frame.render_widget(Paragraph::new(if footer_h > 1 { vec![readout, hints] } else { vec![hints] }), footer);
}
