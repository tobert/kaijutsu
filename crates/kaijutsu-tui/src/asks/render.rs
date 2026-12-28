//! Rendering: the ask card, the ledger view and one ask in full, as `Line`s
//! from rows and a width, with the text helpers they share.

use ratatui::layout::{Constraint, Layout};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::present::Palette;
use crate::width::{display_width, ellipsize};

use super::fold::{context_facts, short_ask};
use super::state::{LedgerRow, LedgerViewState, Offer, RedeemedMark, filtered_rows};

/// One ask, resolved to what the card needs to render — the fields
/// [`crate::app::App`] already has to hand (context label/type from
/// `ContextInfo`, the rest from [`kaijutsu_types::AskDetail`]).
pub struct AskCard<'a> {
    pub request_id: &'a str,
    /// Ledger `tool` column (rendered as the ask's hook).
    pub hook: &'a str,
    pub context_label: &'a str,
    pub performer: &'a str,
    pub statement: &'a str,
    pub asker: Option<&'a str>,
    pub reviewer: Option<&'a str>,
    pub notes: &'a [&'a str],
    /// The keys the viewer has on this ask.
    pub offer: Offer,
    /// Whether the card's keys act yet. A disarmed card shows no keys; its
    /// key line says keys still go to the draft.
    pub armed: bool,
}

/// The key line of a card whose keys do not act yet. Text rather than a
/// color, so it reads the same with `NO_COLOR`.
pub const ARMING_KEY_LINE: &str = "  arming… keys still go to the draft";

/// `⚠ ask <id>  <hook>  from <context> (<type>)`, flush-left statement, and
/// wrapped key lines (preserving line count while disarmed so arming doesn't jump).
pub fn render_ask_card(card: &AskCard<'_>, width: u16, palette: &Palette) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        format!(
            "⚠ ask {}  {}  from {} ({}){}{}",
            card.request_id,
            card.hook,
            card.context_label,
            card.performer,
            card.asker.map(|name| format!("  asker {name}")).unwrap_or_default(),
            card.reviewer.map(|name| format!("  reviewer {name}")).unwrap_or_default(),
        ),
        palette.warning(),
    )));
    for row in wrap_plain(card.statement, width.saturating_sub(2)) {
        lines.push(Line::from(Span::styled(format!("  {row}"), palette.status())));
    }
    for note in card.notes {
        for row in wrap_plain(note, width.saturating_sub(2)) {
            lines.push(Line::from(Span::styled(format!("  {row}"), palette.divider())));
        }
    }
    let mut key_rows = wrap_items(&card_key_items(card), width.saturating_sub(2));
    if !card.armed {
        let held = key_rows.len();
        key_rows = vec![ARMING_KEY_LINE.trim_start().to_string()];
        key_rows.resize(held.max(1), String::new());
    }
    for row in key_rows {
        lines.push(Line::from(Span::styled(format!("  {row}"), palette.divider())));
    }
    lines
}

/// The card's keys for this viewer, one item per key.
fn card_key_items(card: &AskCard<'_>) -> Vec<String> {
    let offer = card.offer;
    let mut items = Vec::new();
    if offer.review {
        let who = card.asker.unwrap_or("the performer");
        items.push("[a]llow once".to_string());
        if offer.always {
            items.push("[A]llow always (global)".to_string());
        }
        if offer.remember {
            items.push(format!("[c] always for {who}"));
            items.push(format!("[C] {who}, command family"));
        }
        items.push("[d]eny".to_string());
        if offer.escalate {
            items.push("[e]scalate".to_string());
        }
    } else {
        items.push(format!("waiting for reviewer {}", card.reviewer.unwrap_or("(unassigned)")));
        if offer.take_over {
            items.push("[t]ake over".to_string());
        }
    }
    items.push("[v]iew ledger".to_string());
    items.push("Esc aside".to_string());
    items
}

/// Items joined by two spaces, wrapped between items at `width`.
fn wrap_items(items: &[String], width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut current = String::new();
    for item in items {
        if current.is_empty() {
            current.push_str(item);
        } else if current.chars().count() + 2 + item.chars().count() <= width {
            current.push_str("  ");
            current.push_str(item);
        } else {
            rows.push(std::mem::take(&mut current));
            current.push_str(item);
        }
    }
    rows.push(current);
    rows
}

fn normalize_decision_word(raw: &str) -> &str {
    match raw {
        "allow once" | "allow_once" | "allow" => "once",
        "allow always" | "allow_always" => "always",
        "auto_allow" => "auto",
        "prompt_cancelled" => "cancel",
        other => other,
    }
}

fn normalize_actor_word(raw: &str) -> &str {
    if raw == "you" { "user" } else { raw }
}

fn pending_columns_header() -> String {
    format!(
        "    {:<8} {:>4}  {:<18}  {:<11}  COMMAND",
        "ID", "AGE", "CONTEXT", "HOOK",
    )
}

fn answered_columns_header() -> String {
    format!(
        "    {:<8} {:<5}  {:<12}  {:<15}  {:<4}  COMMAND",
        "ID", "TIME", "CONTEXT", "DECISION", "R",
    )
}

/// Format one ledger row with an 8-char short ID, compact decision + `R`
/// redemption state, deterministic `[kaish]` verbs, and the command gloss.
fn format_ledger_row(row: &LedgerRow, selected: bool, width: usize) -> String {
    let cursor = if selected { "› " } else { "  " };
    match row {
        LedgerRow::Pending(r) => {
            let id = short_ask(&r.request_id);
            let ctx = if r.performer.is_empty()
                || r.performer == crate::app::NO_PERFORMER
                || r.performer == r.context_label
            {
                ellipsize(&r.context_label, 18)
            } else {
                ellipsize(&format!("{} ({})", r.context_label, r.performer), 18)
            };
            let verbs = kaijutsu_present::kaish::planned_verbs(&r.statement);
            let verb_chip = if verbs.is_empty() {
                String::new()
            } else {
                format!("[{}] ", verbs.into_iter().take(3).collect::<Vec<_>>().join(", "))
            };
            let head = format!(
                "{cursor}! {:<8} {:>4}  {:<18}  {:<11}  {verb_chip}",
                ellipsize(id, 8),
                ellipsize(r.age.as_deref().unwrap_or("—"), 4),
                ctx,
                ellipsize(&r.hook, 11),
            );
            let room = width.saturating_sub(display_width(&head)).max(8);
            let body = r
                .gloss
                .as_deref()
                .map(|g| ellipsize(g, room))
                .unwrap_or_else(|| {
                    kaijutsu_present::kaish::tier0_shell_command_gloss(&r.statement, room).text
                });
            ellipsize(&format!("{head}{body}"), width)
        }
        LedgerRow::Answered(r) => {
            let id = short_ask(&r.request_id);
            let dec_word = normalize_decision_word(r.decision.as_deref().unwrap_or("—"));
            let glyph = if matches!(
                dec_word,
                "once" | "always" | "char" | "session" | "auto" | "allowed"
            ) || dec_word.starts_with("allow")
            {
                "✓"
            } else if dec_word.starts_with("den") {
                "✗"
            } else if matches!(dec_word, "cancel" | "expired" | "abandoned") {
                "⊘"
            } else {
                "·"
            };
            let who_dec = match r.principal.as_deref().map(normalize_actor_word) {
                Some(who) if !who.is_empty() && who != "—" => format!("{dec_word} ({who})"),
                _ => dec_word.to_string(),
            };
            let verbs = kaijutsu_present::kaish::planned_verbs(&r.statement);
            let verb_chip = if verbs.is_empty() {
                String::new()
            } else {
                format!("[{}] ", verbs.into_iter().take(3).collect::<Vec<_>>().join(", "))
            };
            let head = format!(
                "{cursor}{glyph} {:<8} {:<5}  {:<12}  {:<15}  {:<4}  {verb_chip}",
                ellipsize(id, 8),
                ellipsize(r.time.as_deref().unwrap_or("—"), 5),
                ellipsize(&r.context_label, 12),
                ellipsize(&who_dec, 15),
                ellipsize(r.redeemed.cell(), 4),
            );
            let room = width.saturating_sub(display_width(&head)).max(8);
            let body = r
                .gloss
                .as_deref()
                .map(|g| ellipsize(g, room))
                .unwrap_or_else(|| {
                    kaijutsu_present::kaish::tier0_shell_command_gloss(&r.statement, room).text
                });
            ellipsize(&format!("{head}{body}"), width)
        }
    }
}

/// Build the scrollable list lines (`PENDING` and `ANSWERED`, each with aligned
/// column headers and a thin divider rule) and the line index of the selected row.
fn ledger_list_lines(
    rows: &[LedgerRow],
    filter: &str,
    selected: usize,
    width: usize,
    palette: &Palette,
) -> (Vec<Line<'static>>, Option<usize>) {
    let visible = filtered_rows(rows, filter);
    let mut lines = Vec::new();
    let mut selected_line = None;
    let mut section: Option<bool> = None;

    for (idx, row) in visible.iter().enumerate() {
        let is_pending = matches!(row, LedgerRow::Pending(_));
        if section != Some(is_pending) {
            if section.is_some() {
                lines.push(Line::default());
            }
            section = Some(is_pending);
            lines.push(Line::from(Span::styled(
                if is_pending { "PENDING" } else { "ANSWERED" }.to_string(),
                palette.divider().add_modifier(Modifier::BOLD),
            )));
            let cols = if is_pending {
                pending_columns_header()
            } else {
                answered_columns_header()
            };
            lines.push(Line::from(Span::styled(
                ellipsize(&cols, width),
                palette.divider(),
            )));
            lines.push(Line::from(Span::styled(
                "─".repeat(width),
                palette.divider(),
            )));
        }
        let is_sel = idx == selected;
        if is_sel {
            selected_line = Some(lines.len());
        }
        let text = format_ledger_row(row, is_sel, width);
        let pad_w = width.saturating_sub(display_width(&text));
        let style = if is_sel {
            palette.copy_selection()
        } else if is_pending {
            palette.warning()
        } else {
            palette.status()
        };
        lines.push(Line::from(Span::styled(
            format!("{text}{}", " ".repeat(pad_w)),
            style,
        )));
    }

    if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            if filter.is_empty() {
                "  (nothing pending or answered)".to_string()
            } else {
                format!("  (nothing matches {filter:?})")
            },
            palette.divider(),
        )));
    }

    (lines, selected_line)
}

/// `LEDGER` header, PENDING and ANSWERED sections, and the key-hints line.
pub fn render_ledger(
    rows: &[LedgerRow],
    filter: &str,
    selected: usize,
    width: u16,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let width_usize = usize::from(width.max(1));
    let pending_total = rows.iter().filter(|r| matches!(r, LedgerRow::Pending(_))).count();
    let answered_total = rows.len() - pending_total;
    let visible = filtered_rows(rows, filter);

    let mut lines = Vec::new();
    let header_right = format!("pending {pending_total}   answered {answered_total}");
    let header_left = "LEDGER".to_string();
    let pad = width_usize.saturating_sub(header_left.chars().count() + header_right.chars().count());
    lines.push(Line::from(Span::styled(
        format!("{header_left}{}{header_right}", " ".repeat(pad.max(1))),
        palette.status(),
    )));

    let (list_lines, _) = ledger_list_lines(rows, filter, selected, width_usize, palette);
    lines.extend(list_lines);

    let hints = ledger_hints(visible.get(selected).copied(), width_usize);
    lines.push(Line::from(Span::styled(hints, palette.divider())));
    lines
}

/// Draw the full-screen Master/Detail Ledger Browser (`Ctrl+A l`).
pub fn draw_fullscreen(
    frame: &mut ratatui::Frame<'_>,
    app: &crate::app::App,
    armed: bool,
) {
    let Some(view) = app.overlay.ledger() else {
        return;
    };
    let palette = &app.palette;
    let area = frame.area();
    let width = usize::from(area.width.max(1));

    // If `Enter` opened a single ask in full-screen detail mode, render it with
    // a header, scrollable detail body, and footer bar.
    if let Some(detail) = &view.detail {
        let [header_area, body_area, footer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(area);

        let title = format!(" ASK {}  ({})", short_ask(&detail.summary.request_id), detail.summary.status.as_str());
        let right = "j/k scroll · Esc back ";
        let gap = width.saturating_sub(display_width(&title) + display_width(right));
        let header = Line::from(vec![
            Span::styled(ellipsize(&title, width), palette.status_active()),
            Span::styled(" ".repeat(gap), palette.status_bar()),
            Span::styled(ellipsize(right, width.saturating_sub(display_width(&title) + gap)), palette.status_bar()),
        ]);
        frame.render_widget(Paragraph::new(header), header_area);

        let mut all_lines = build_ask_detail_lines(app, detail, area.width);
        let footer_hint = all_lines.pop();
        let view_h = usize::from(body_area.height);
        let max_scroll = all_lines.len().saturating_sub(view_h);
        let scroll = view.detail_scroll.min(max_scroll);
        let visible: Vec<Line<'static>> = all_lines.into_iter().skip(scroll).take(view_h).collect();
        frame.render_widget(Paragraph::new(visible), body_area);

        let footer = ledger_footer_line(
            area.width,
            armed,
            app.notice(),
            footer_hint
                .as_ref()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
                .unwrap_or_else(|| "Esc back".to_string()),
            palette,
        );
        frame.render_widget(Paragraph::new(footer), footer_area);
        return;
    }

    // Master/detail split view: header, list, detail preview pane, and footer.
    let detail_lines = selected_preview_lines(app, view, width);
    let show_detail = area.height >= 12 && !detail_lines.is_empty();
    let max_detail_h = (area.height / 2).clamp(5, 9);
    let detail_h = if show_detail {
        u16::try_from(detail_lines.len() + 1).unwrap_or(max_detail_h).min(max_detail_h)
    } else {
        0
    };

    let [header_area, list_area, detail_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(detail_h),
        Constraint::Length(1),
    ])
    .areas(area);

    // 1. Header bar
    let (header_line, cursor_col) = ledger_fullscreen_header(view, width, palette);
    frame.render_widget(Paragraph::new(header_line), header_area);
    if let Some(col) = cursor_col {
        let x = header_area.x + u16::try_from(col).unwrap_or(u16::MAX).min(header_area.width.saturating_sub(1));
        frame.set_cursor_position((x, header_area.y));
    }

    // 2. Centered scrollable list
    let (list_lines, selected_line) =
        ledger_list_lines(&view.rows, &view.filter, view.selected, width, palette);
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
    let visible_list: Vec<Line<'static>> = list_lines.into_iter().skip(scroll).take(view_h).collect();
    frame.render_widget(Paragraph::new(visible_list), list_area);

    // 3. Master/detail preview pane (with `J`/`K` scroll when taller than `detail_h - 1`)
    if show_detail {
        let body_cap = usize::from(detail_h.saturating_sub(1));
        let max_scroll = detail_lines.len().saturating_sub(body_cap);
        let d_scroll = view.detail_scroll.min(max_scroll);
        let rule_label = if max_scroll > 0 {
            let note = format!(" J/K scroll ({}/{}) ─", d_scroll + 1, max_scroll + 1);
            let fill = width.saturating_sub(display_width(&note));
            format!("{}{note}", "─".repeat(fill))
        } else {
            "─".repeat(width)
        };
        let mut pane = Vec::with_capacity(body_cap + 1);
        pane.push(Line::from(Span::styled(rule_label, palette.divider())));
        pane.extend(detail_lines.into_iter().skip(d_scroll).take(body_cap));
        frame.render_widget(Paragraph::new(pane), detail_area);
    }

    // 4. Footer bar
    let visible_rows = filtered_rows(&view.rows, &view.filter);
    let hints = ledger_hints(visible_rows.get(view.selected).copied(), width);
    let footer = ledger_footer_line(area.width, armed, app.notice(), hints, palette);
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn ledger_fullscreen_header(
    view: &LedgerViewState,
    width: usize,
    palette: &Palette,
) -> (Line<'static>, Option<usize>) {
    let visible = filtered_rows(&view.rows, &view.filter);
    let pending = visible.iter().filter(|r| matches!(r, LedgerRow::Pending(_))).count();
    let answered = visible.len() - pending;
    let title = format!(" LEDGER  {pending} pending · {answered} answered");
    let right = if view.filtering {
        format!("/ {} ", view.filter)
    } else if !view.filter.is_empty() {
        format!("filter: {} ", view.filter)
    } else {
        "/ filter · q close ".to_string()
    };

    let right_w = display_width(&right);
    let left = ellipsize(&title, width.saturating_sub(right_w + 1));
    let left_w = display_width(&left);
    let gap = width.saturating_sub(left_w + right_w);
    let cursor_col = view.filtering.then(|| left_w + gap + right_w.saturating_sub(1));
    let right_style = if view.filtering || !view.filter.is_empty() {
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

fn ledger_footer_line(
    area_width: u16,
    armed: bool,
    notice: Option<&str>,
    hints: String,
    palette: &Palette,
) -> Line<'static> {
    let width = usize::from(area_width.max(1));
    if armed {
        return crate::status::legend_line(area_width, palette);
    }
    if let Some(msg) = notice {
        let clipped = ellipsize(msg, width);
        let pad = width.saturating_sub(display_width(&clipped));
        return Line::from(vec![
            Span::styled(clipped, palette.status_warning()),
            Span::styled(" ".repeat(pad), palette.status_bar()),
        ]);
    }
    let clipped = ellipsize(&hints, width);
    let pad = width.saturating_sub(display_width(&clipped));
    Line::from(vec![
        Span::styled(clipped, palette.status_bar()),
        Span::styled(" ".repeat(pad), palette.status_bar()),
    ])
}

fn cached_home_dir() -> Option<&'static str> {
    static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| dirs::home_dir().and_then(|p| p.into_os_string().into_string().ok()))
        .as_deref()
}

fn actor_label<'a>(
    who: &'a kaijutsu_types::PrincipalRef,
    viewer: Option<kaijutsu_types::PrincipalId>,
) -> &'a str {
    if viewer == Some(who.id) {
        "user"
    } else {
        who.name.as_str()
    }
}

fn format_actor_chain(
    asker: Option<&str>,
    reviewer: Option<&str>,
    requester: Option<&str>,
    reassignments: &[kaijutsu_types::AskReassignment],
    viewer: Option<kaijutsu_types::PrincipalId>,
    performer_fallback: &str,
) -> String {
    let first = asker
        .filter(|s| !s.is_empty())
        .unwrap_or(performer_fallback);
    let mut chain = vec![first.to_string()];
    if !reassignments.is_empty() {
        for hop in reassignments {
            if let Some(from) = hop.from.as_ref() {
                let lbl = actor_label(from, viewer);
                if chain.last().map(String::as_str) != Some(lbl) {
                    chain.push(lbl.to_string());
                }
            }
            let to_lbl = actor_label(&hop.to, viewer);
            if chain.last().map(String::as_str) != Some(to_lbl) {
                chain.push(to_lbl.to_string());
            }
        }
    } else if let Some(rev) = reviewer.filter(|s| !s.is_empty() && *s != "—")
        && chain.last().map(String::as_str) != Some(rev)
    {
        chain.push(rev.to_string());
    }
    let mut joined = chain.join(" → ");
    if let Some(req) = requester.filter(|s| !s.is_empty())
        && Some(req) != asker
        && Some(req) != reviewer
        && !chain.iter().any(|c| c == req)
    {
        joined.push_str(&format!(", req {req}"));
    }
    joined
}

fn format_decision_lifecycle<'a>(
    status: &str,
    decided_time: Option<&str>,
    decision: Option<&'a kaijutsu_types::AskDecision>,
    viewer: Option<kaijutsu_types::PrincipalId>,
    redeemed: &RedeemedMark,
) -> (Option<String>, Option<&'a str>) {
    if matches!(status, "pending" | "claimed") && decision.is_none() {
        return (None, None);
    }
    let opt = decision.and_then(|d| d.option.as_deref());
    let scope = decision.and_then(|d| d.remember_scope.as_deref());
    let actor = decision
        .and_then(|d| d.decided_by.as_ref())
        .map(|by| actor_label(by, viewer));
    let reason = decision
        .and_then(|d| d.auto_reason.as_deref())
        .filter(|r| !r.is_empty());

    let core = match opt {
        Some("auto_allow") => "✓ auto rule".to_string(),
        Some("cancel" | "prompt_cancelled") => match actor {
            Some(who) => format!("⊘ cancelled by {who}"),
            None => "⊘ cancelled".to_string(),
        },
        _ if status == "allowed" || matches!(opt, Some("allow_once" | "allow_always" | "allow")) => {
            let mode = match (opt, scope) {
                (Some("allow_always"), _) | (_, Some("always")) => "global rule",
                (_, Some("character")) => "character rule",
                (_, Some("session")) => "session rule",
                _ => "once",
            };
            match actor {
                Some(who) => format!("✓ {mode} by {who}"),
                None => format!("✓ allowed ({mode})"),
            }
        }
        _ if status == "denied" || opt == Some("deny") => {
            let scope_note = match scope {
                Some("always") => " (global rule)",
                Some("character") => " (character rule)",
                Some("session") => " (session rule)",
                _ => "",
            };
            match actor {
                Some(who) => format!("✗ denied{scope_note} by {who}"),
                None => format!("✗ denied{scope_note}"),
            }
        }
        _ if status == "expired" => "⊘ expired".to_string(),
        _ if status == "abandoned" => "⊘ abandoned".to_string(),
        _ => format!("· {status}"),
    };

    let mut line = core;
    if let Some(t) = decided_time.filter(|s| !s.is_empty()) {
        line.push_str(&format!(" at {t}"));
    }
    if let Some(clause) = redeemed.detail_clause(status) {
        line.push_str(&format!(" · {clause}"));
    }
    (Some(line), reason)
}

/// Build the rich master/detail preview lines for the currently selected row:
/// identity + lineage + compact cwd header, one-line decision + redemption
/// lifecycle, parsed `⚖` guardian badge, optional gloss summary, and command.
fn selected_preview_lines(
    app: &crate::app::App,
    view: &LedgerViewState,
    width: usize,
) -> Vec<Line<'static>> {
    let palette = &app.palette;
    let visible = filtered_rows(&view.rows, &view.filter);
    let Some(sel_row) = visible.get(view.selected).copied() else {
        return Vec::new();
    };
    let home = cached_home_dir();

    if let Some(detail) = view.selected_detail() {
        let summary = &detail.summary;
        let (ctx_label, perf) = summary
            .context_id
            .map(|ctx| context_facts(app, ctx))
            .unwrap_or_else(|| ("(unknown)".into(), crate::app::NO_PERFORMER.into()));
        let hook = detail.tool.as_deref().unwrap_or("-");
        let asker = summary.performer.as_ref().map(|p| actor_label(p, app.principal));
        let rev = summary.reviewer.as_ref().map(|p| actor_label(p, app.principal));
        let req = summary.requester.as_ref().map(|p| actor_label(p, app.principal));
        let chain = format_actor_chain(
            asker,
            rev,
            req,
            &detail.reassignments,
            app.principal,
            &perf,
        );
        let cwd_part = detail
            .cwd
            .as_deref()
            .map(|c| format!(" · {}", kaijutsu_present::kaish::compact_path(c, home, 34)))
            .unwrap_or_default();

        let mut lines = Vec::new();
        let meta = format!(
            "  {} · {hook} · {ctx_label} ({chain}){cwd_part}",
            short_ask(&summary.request_id),
        );
        lines.push(Line::from(Span::styled(ellipsize(&meta, width), palette.compose())));

        let decided_time = summary
            .decided_at_ms
            .map(|at| crate::render::wallclock(at.max(0) as u64));
        let redeemed = RedeemedMark::from_detail(detail);
        let (dec_line, dec_reason) = format_decision_lifecycle(
            summary.status.as_str(),
            decided_time.as_deref(),
            detail.decision.as_ref(),
            app.principal,
            &redeemed,
        );
        if let Some(headline) = dec_line {
            let dec_text = match dec_reason {
                Some(r) => format!("{headline} — {r}"),
                None => headline,
            };
            lines.push(Line::from(Span::styled(
                ellipsize(&format!("  decision:  {dec_text}"), width),
                palette.status(),
            )));
        }
        if let Some(abandoned) = detail.publication_abandoned.as_deref() {
            lines.push(Line::from(Span::styled(
                ellipsize(&format!("  retired:   {abandoned}"), width),
                palette.warning(),
            )));
        }

        let raw_notes = extra_ask_notes(summary, false);
        let (badge, other_notes) = kaijutsu_present::kaish::parse_guardian_notes(&raw_notes);
        if let Some(b) = badge {
            for (i, w) in wrap_plain(&b.compact_line(), width.saturating_sub(13)).into_iter().enumerate() {
                let pfx = if i == 0 { "  guardian:  " } else { "             " };
                lines.push(Line::from(Span::styled(format!("{pfx}{w}"), palette.warning())));
            }
        }

        let row_gloss = match sel_row {
            LedgerRow::Pending(r) => r.gloss.as_deref(),
            LedgerRow::Answered(r) => r.gloss.as_deref(),
        };
        if let Some(g) = row_gloss.filter(|s| !s.is_empty()) {
            lines.push(Line::from(Span::styled(
                ellipsize(&format!("  summary:   {g}"), width),
                palette.status(),
            )));
        }

        let stmts: Vec<&str> = if summary.statements.is_empty() {
            vec![summary.description.split("\n\n").next().unwrap_or("")]
        } else {
            summary.statements.iter().map(String::as_str).collect()
        };
        let mut first_stmt = true;
        for stmt in stmts {
            for w in wrap_plain(stmt, width.saturating_sub(13)) {
                let pfx = if first_stmt {
                    first_stmt = false;
                    "  command:   "
                } else {
                    "             "
                };
                lines.push(Line::from(Span::styled(format!("{pfx}{w}"), palette.status())));
            }
        }

        for note in other_notes {
            for (i, w) in wrap_plain(&note, width.saturating_sub(13)).into_iter().enumerate() {
                let pfx = if i == 0 { "  note:      " } else { "             " };
                lines.push(Line::from(Span::styled(format!("{pfx}{w}"), palette.divider())));
            }
        }
        return lines;
    }

    // Fallback when `LedgerViewState` was constructed in a test without `details`.
    let mut lines = Vec::new();
    match sel_row {
        LedgerRow::Pending(r) => {
            lines.push(Line::from(Span::styled(
                ellipsize(
                    &format!("  {} · {} · {} ({})", short_ask(&r.request_id), r.hook, r.context_label, r.performer),
                    width,
                ),
                palette.compose(),
            )));
            for (i, w) in wrap_plain(&r.statement, width.saturating_sub(13)).into_iter().enumerate() {
                let pfx = if i == 0 { "  command:   " } else { "             " };
                lines.push(Line::from(Span::styled(format!("{pfx}{w}"), palette.status())));
            }
        }
        LedgerRow::Answered(r) => {
            lines.push(Line::from(Span::styled(
                ellipsize(
                    &format!("  {} · {} · {}", short_ask(&r.request_id), r.context_label, r.redeemed.cell()),
                    width,
                ),
                palette.compose(),
            )));
            for (i, w) in wrap_plain(&r.statement, width.saturating_sub(13)).into_iter().enumerate() {
                let pfx = if i == 0 { "  command:   " } else { "             " };
                lines.push(Line::from(Span::styled(format!("{pfx}{w}"), palette.status())));
            }
        }
    }
    lines
}

fn build_ask_detail_lines(
    app: &crate::app::App,
    detail: &kaijutsu_types::AskDetail,
    width: u16,
) -> Vec<Line<'static>> {
    let summary = &detail.summary;
    let (context_label, performer) = summary
        .context_id
        .map(|ctx| context_facts(app, ctx))
        .unwrap_or_else(|| ("(unknown)".to_string(), crate::app::NO_PERFORMER.to_string()));
    let env: Vec<(String, Option<String>)> = detail
        .env
        .iter()
        .map(|entry| (entry.name.clone(), entry.value.clone()))
        .collect();
    let notes = extra_ask_notes(summary, false);
    let decided_time = summary
        .decided_at_ms
        .map(|at| crate::render::wallclock(at.max(0) as u64));
    let view = AskDetailView {
        request_id: &summary.request_id,
        status: summary.status.as_str(),
        origin: summary.origin.as_str(),
        hook: detail.tool.as_deref(),
        context_label: &context_label,
        performer: &performer,
        requester: summary.requester.as_ref().map(|who| actor_label(who, app.principal)),
        asker: summary.performer.as_ref().map(|who| actor_label(who, app.principal)),
        reviewer: summary.reviewer.as_ref().map(|who| actor_label(who, app.principal)),
        statements: &summary.statements,
        exec_source: detail.exec_source.as_deref(),
        cwd: detail.cwd.as_deref(),
        env: &env,
        notes: &notes,
        decision: detail.decision.as_ref(),
        decided_time: decided_time.as_deref(),
        viewer_principal: app.principal,
        reassignments: &detail.reassignments,
        publication_abandoned: detail.publication_abandoned.as_deref(),
        redeemed: RedeemedMark::from_detail(detail),
    };
    render_ask_detail(&view, width, &app.palette)
}

/// The ledger's key line: the selected pending row's own keys (none on
/// nothing or an answered row), then navigation. The long wording when it fits `width`, else the short one,
/// cut to `width` if even that is wider.
fn ledger_hints(selected: Option<&LedgerRow>, width: usize) -> String {
    let mut items: Vec<(String, String)> = Vec::new();
    let mut add = |full: &str, short: &str| items.push((full.to_string(), short.to_string()));
    if let Some(LedgerRow::Pending(row)) = selected {
        let who = row.asker.as_deref().unwrap_or("the performer");
        if row.offer.review {
            add("a allow once", "a allow once");
            if row.offer.always {
                add("A allow always (global)", "A global");
            }
            if row.offer.remember {
                add(&format!("c always for {who}"), &format!("c {who}"));
                add(&format!("C {who}, command family"), &format!("C {who} family"));
            }
            add("d deny", "d deny");
        }
        if row.offer.escalate {
            add("e escalate", "e escalate");
        }
        if row.offer.take_over {
            add("t take over", "t take over");
        }
    }
    add("Enter show", "Enter");
    add("j/k move", "j/k");
    add("/ filter", "/");
    add("Esc back", "Esc back");
    let full = items.iter().map(|(full, _)| full.as_str()).collect::<Vec<_>>().join("  ");
    if full.chars().count() <= width {
        return full;
    }
    let short = items.iter().map(|(_, short)| short.as_str()).collect::<Vec<_>>().join("  ");
    ellipsize(&short, width)
}

/// Extract extra paragraphs from `summary.description` (skipping paragraph 0).
pub fn extra_ask_notes(summary: &kaijutsu_types::AskSummary, include_env_note: bool) -> Vec<&str> {
    let mut notes = Vec::new();
    let paragraphs: Vec<&str> = summary.description.split("\n\n").collect();
    for (i, p) in paragraphs.into_iter().enumerate() {
        if i == 0 {
            continue;
        }
        let trimmed = p.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !include_env_note && trimmed.starts_with("NOTE: at ask time ") {
            continue;
        }
        notes.push(trimmed);
    }
    notes
}

/// One ask shown in full (`Enter` on a ledger row): dense 2-line identity and
/// lineage header, single-line decision + redemption lifecycle, parsed `⚖`
/// guardian probabilities, command statements (omitting duplicate `exec_source`),
/// and horizontally packed environment bindings.
pub fn render_ask_detail(detail: &AskDetailView<'_>, width: u16, palette: &Palette) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let body_w = width.saturating_sub(11).max(8);
    let home = cached_home_dir();

    let hook_part = match detail.hook.filter(|h| !h.is_empty() && *h != "-") {
        Some(h) => format!(" / {h}"),
        None => String::new(),
    };
    let head = format!(
        "ask:       {} · {} · {}{hook_part}",
        detail.request_id, detail.status, detail.origin,
    );
    let chain = format_actor_chain(
        detail.asker,
        detail.reviewer,
        detail.requester,
        detail.reassignments,
        detail.viewer_principal,
        detail.performer,
    );
    let cwd_part = detail
        .cwd
        .map(|c| format!(" · cwd {}", kaijutsu_present::kaish::compact_path(c, home, 48)))
        .unwrap_or_default();
    let lane = format!("lane:      {} ({chain}){cwd_part}", detail.context_label);

    let mut lines = vec![
        Line::from(Span::styled(ellipsize(&head, width), palette.compose())),
        Line::from(Span::styled(ellipsize(&lane, width), palette.status())),
    ];

    let (dec_line, dec_reason) = format_decision_lifecycle(
        detail.status,
        detail.decided_time,
        detail.decision,
        detail.viewer_principal,
        &detail.redeemed,
    );
    if let Some(headline) = dec_line {
        for (i, row) in wrap_plain(&headline, body_w).into_iter().enumerate() {
            let pfx = if i == 0 { "decision:  " } else { "           " };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.status())));
        }
        if let Some(r) = dec_reason {
            for (i, row) in wrap_plain(r, body_w).into_iter().enumerate() {
                let pfx = if i == 0 { "reason:    " } else { "           " };
                lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.divider())));
            }
        }
    }

    if let Some(reason) = detail.publication_abandoned {
        for (i, row) in wrap_plain(reason, body_w).into_iter().enumerate() {
            let pfx = if i == 0 { "retired:   " } else { "           " };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.warning())));
        }
    }

    let (badge, other_notes) = kaijutsu_present::kaish::parse_guardian_notes(detail.notes);
    if let Some(b) = badge {
        for (i, row) in wrap_plain(&b.compact_line(), body_w).into_iter().enumerate() {
            let pfx = if i == 0 { "guardian:  " } else { "           " };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.warning())));
        }
    }
    for note in other_notes {
        for (i, row) in wrap_plain(&note, body_w).into_iter().enumerate() {
            let pfx = if i == 0 { "note:      " } else { "           " };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.divider())));
        }
    }

    let mut first_cmd = true;
    for statement in detail.statements {
        for row in wrap_plain(statement, body_w) {
            let pfx = if first_cmd {
                first_cmd = false;
                "command:   "
            } else {
                "           "
            };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.status())));
        }
    }

    let joined_stmts = detail.statements.join("\n");
    if let Some(source) = detail
        .exec_source
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != joined_stmts.trim())
    {
        for (i, row) in wrap_plain(source, body_w).into_iter().enumerate() {
            let pfx = if i == 0 { "source:    " } else { "           " };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.divider())));
        }
    }

    if !detail.env.is_empty() {
        let env_items: Vec<String> = detail
            .env
            .iter()
            .map(|(name, value)| match value {
                Some(v) => format!("{name}={v}"),
                None => format!("{name} unset"),
            })
            .collect();
        for (i, row) in wrap_items(&env_items, body_w).into_iter().enumerate() {
            let pfx = if i == 0 { "env:       " } else { "           " };
            lines.push(Line::from(Span::styled(format!("{pfx}{row}"), palette.divider())));
        }
    }

    lines.push(Line::from(Span::styled(
        if matches!(detail.status, "pending" | "claimed") {
            "a allow once  A allow always  d deny  Esc back"
        } else {
            "Esc back"
        }
        .to_string(),
        palette.divider(),
    )));
    lines
}

/// What [`render_ask_detail`] needs, resolved by the caller from
/// [`kaijutsu_types::AskDetail`] plus the context label/type
/// [`crate::app::App`] already has.
pub struct AskDetailView<'a> {
    pub request_id: &'a str,
    pub status: &'a str,
    pub origin: &'a str,
    pub hook: Option<&'a str>,
    pub context_label: &'a str,
    pub performer: &'a str,
    pub requester: Option<&'a str>,
    pub asker: Option<&'a str>,
    pub reviewer: Option<&'a str>,
    pub statements: &'a [String],
    pub exec_source: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub env: &'a [(String, Option<String>)],
    pub notes: &'a [&'a str],
    pub decision: Option<&'a kaijutsu_types::AskDecision>,
    pub decided_time: Option<&'a str>,
    pub viewer_principal: Option<kaijutsu_types::PrincipalId>,
    pub reassignments: &'a [kaijutsu_types::AskReassignment],
    pub redeemed: RedeemedMark,
    pub publication_abandoned: Option<&'a str>,
}

/// Greedy word wrap over plain text, one style throughout — the asks/ledger
/// surfaces render flush-left text, never a model's markdown
/// (`docs/input.md`, "Surfaces"), so this needs none of `present.rs`'s
/// per-span wrap machinery.
fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for source_line in text.lines() {
        if source_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in source_line.split(' ') {
            if cur.is_empty() {
                cur.push_str(word);
            } else if cur.chars().count() + 1 + word.chars().count() <= width {
                cur.push(' ');
                cur.push_str(word);
            } else {
                out.push(std::mem::take(&mut cur));
                cur.push_str(word);
            }
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// The inline overlay an open ask card draws over the foot of the transcript,
/// above the band (`crate::render::overlay_lines`). The ledger browser
/// (`Ctrl+A l`) renders full-screen via [`draw_fullscreen`].
pub fn active_view_lines(app: &crate::app::App, width: u16) -> Option<Vec<Line<'static>>> {
    if app.repl.is_some() {
        return None;
    }
    if let Some(card) = &app.ask_card {
        let (context_label, performer) = context_facts(app, card.context_id);
        let summary = &card.detail.summary;
        let statement = summary
            .statements
            .first()
            .map(String::as_str)
            .unwrap_or_else(|| summary.description.split("\n\n").next().unwrap_or(""));
        let notes = extra_ask_notes(summary, true);
        let view = AskCard {
            request_id: &card.request_id,
            hook: card.detail.tool.as_deref().unwrap_or("-"),
            context_label: &context_label,
            performer: &performer,
            statement,
            asker: summary.performer.as_ref().map(|who| who.name.as_str()),
            reviewer: summary.reviewer.as_ref().map(|who| who.name.as_str()),
            notes: &notes,
            offer: Offer::of(summary, app.principal),
            armed: app.ask_card_armed(),
        };
        return Some(render_ask_card(&view, width, &app.palette));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asks::fixtures::{REVIEWER, answered, app_with_program_card, pending, reviewer, row_with};
    use crate::asks::AnsweredRow;
    use kaijutsu_types::PrincipalId;

    #[test]
    fn the_ask_card_renders_the_figures_shape() {
        let card = AskCard {
            request_id: "01a04eb6",
            hook: "shell_write",
            context_label: "kaijutsu",
            performer: "coder",
            statement: "rm -rf ~/src/wt/kaish-arith",
            asker: Some("coder"),
            reviewer: Some("ann"),
            notes: &[],
            offer: REVIEWER,
            armed: true,
        };
        let lines = render_ask_card(&card, 80, &Palette::builtin());
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(text[0], "⚠ ask 01a04eb6  shell_write  from kaijutsu (coder)  asker coder  reviewer ann");
        assert_eq!(text[1], "  rm -rf ~/src/wt/kaish-arith");
        assert_eq!(text[2], "  [a]llow once  [A]llow always (global)  [d]eny  [v]iew ledger  Esc aside");
    }

    /// A card that is not armed yet shows no keys, only that typed keys
    /// still go to the draft; the line count is the armed card's, so
    /// arming never moves the transcript.
    #[test]
    fn a_disarmed_ask_card_says_so_instead_of_offering_keys() {
        for can_review in [true, false] {
            let card = AskCard {
                request_id: "01a04eb6", hook: "shell_write", context_label: "kaijutsu", performer: "coder",
                statement: "rm -rf ~/src/wt/kaish-arith", asker: None, reviewer: None, notes: &[], offer: if can_review { REVIEWER } else { Offer::default() }, armed: false,
            };
            let text: Vec<String> = render_ask_card(&card, 80, &Palette::builtin()).iter().map(line_text).collect();
            assert!(text.iter().any(|line| line == ARMING_KEY_LINE), "{text:?}");
            assert!(!text.iter().any(|line| line.contains("llow")), "{text:?}");
            let armed = AskCard { armed: true, ..card };
            assert_eq!(render_ask_card(&armed, 80, &Palette::builtin()).len(), text.len());
        }
    }

    #[test]
    fn a_long_statement_wraps_under_the_ask_card_header() {
        let card = AskCard {
            request_id: "id",
            hook: "shell_write",
            context_label: "kaijutsu",
            performer: "coder",
            statement: "one two three four five six seven eight nine ten",
            asker: None,
            reviewer: None,
            notes: &[],
            offer: REVIEWER,
            armed: true,
        };
        let lines = render_ask_card(&card, 24, &Palette::builtin());
        // Header, N wrapped statement lines, key line.
        assert!(lines.len() > 3, "expected the statement to wrap: {lines:?}");
    }

    fn key_rows(offer: Offer, width: u16, armed: bool) -> Vec<String> {
        let card = AskCard {
            request_id: "id", hook: "shell_write", context_label: "kaijutsu", performer: "coder",
            statement: "rm -rf", asker: Some("coder"), reviewer: Some("lead"), notes: &[], offer, armed,
        };
        render_ask_card(&card, width, &Palette::builtin()).iter().map(line_text).skip(2).collect()
    }

    #[test]
    fn the_card_renders_each_viewers_keys() {
        let all = Offer { review: true, always: true, remember: true, escalate: true, take_over: false };
        assert_eq!(
            key_rows(all, 200, true),
            vec!["  [a]llow once  [A]llow always (global)  [c] always for coder  [C] coder, command family  [d]eny  [e]scalate  [v]iew ledger  Esc aside"]
        );
        let no_program = Offer { remember: false, ..all };
        assert_eq!(
            key_rows(no_program, 200, true),
            vec!["  [a]llow once  [A]llow always (global)  [d]eny  [e]scalate  [v]iew ledger  Esc aside"]
        );
        let drift = Offer { always: false, remember: false, ..all };
        assert_eq!(
            key_rows(drift, 200, true),
            vec!["  [a]llow once  [d]eny  [e]scalate  [v]iew ledger  Esc aside"],
            "a drift ask offers no standing rule"
        );
        let claimed = Offer { escalate: false, ..all };
        assert!(!key_rows(claimed, 200, true)[0].contains("[e]"));
        let root = Offer { take_over: true, ..Offer::default() };
        assert_eq!(key_rows(root, 200, true), vec!["  waiting for reviewer lead  [t]ake over  [v]iew ledger  Esc aside"]);
        assert_eq!(
            key_rows(Offer::default(), 200, true),
            vec!["  waiting for reviewer lead  [v]iew ledger  Esc aside"]
        );
    }

    /// The reviewer's key line wraps by width, between keys; a disarmed
    /// card keeps the same number of rows.
    #[test]
    fn the_key_line_wraps_between_keys_and_arming_keeps_the_row_count() {
        let all = Offer { review: true, always: true, remember: true, escalate: true, take_over: false };
        let rows = key_rows(all, 50, true);
        assert!(rows.len() > 1, "{rows:?}");
        assert!(rows.iter().all(|row| row.chars().count() <= 50), "{rows:?}");
        let joined = rows.iter().map(|row| row.trim()).collect::<Vec<_>>().join("  ");
        assert!(joined.contains("[C] coder, command family  [d]eny"), "{joined:?}");
        let disarmed = key_rows(all, 50, false);
        assert_eq!(disarmed.len(), rows.len());
        assert_eq!(disarmed[0], ARMING_KEY_LINE);
    }

    /// The ask card wraps by width: a narrow screen renders more rows than
    /// a wide one, which is what the overlay's own crop-from-the-front has
    /// to survive (`render::draw_screen`).
    #[test]
    fn the_ask_card_wraps_by_width() {
        let card = AskCard {
            request_id: "id",
            hook: "shell_write",
            context_label: "kaijutsu",
            performer: "coder",
            statement: "one two three four five six seven eight nine ten eleven twelve",
            asker: None,
            reviewer: None,
            notes: &[],
            offer: REVIEWER,
            armed: true,
        };
        let narrow_rendered = render_ask_card(&card, 16, &Palette::builtin()).len();
        let wide_rendered = render_ask_card(&card, u16::MAX, &Palette::builtin()).len();
        assert!(
            narrow_rendered > wide_rendered,
            "a narrow width should wrap into more lines than u16::MAX: narrow {narrow_rendered} wide {wide_rendered}"
        );
    }

    /// A ledger row is truncated to width, never wrapped, so its row count
    /// does not depend on width.
    #[test]
    fn the_ledger_row_count_is_width_independent() {
        let rows = vec![
            pending("p1", "kaijutsu"),
            pending("p2", "scorer"),
            answered("a1", "kaijutsu", RedeemedMark::Never),
        ];
        let rendered_40 = render_ledger(&rows, "", 0, 40, &Palette::builtin()).len();
        let rendered_200 = render_ledger(&rows, "", 0, 200, &Palette::builtin()).len();
        assert_eq!(rendered_40, rendered_200, "row count should not depend on width");
    }

    fn line_text(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn the_ledger_view_carries_both_sections_column_headers_and_the_key_line() {
        let rows = vec![
            pending("p1", "kaijutsu"),
            pending("p2", "scorer"),
            answered("a1", "kaijutsu", RedeemedMark::At("13:58".to_string())),
            LedgerRow::Answered(AnsweredRow {
                request_id: "a2-char".into(),
                time: Some("13:54".into()),
                context_label: "monday-rc".into(),
                decision: Some("char".into()),
                principal: Some("user".into()),
                redeemed: RedeemedMark::AtLag {
                    when: "13:54".into(),
                    lag: "+4s".into(),
                },
                statement: "cargo test -p kaijutsu-tui".into(),
                gloss: None,
            }),
            LedgerRow::Answered(AnsweredRow {
                request_id: "a3-worker".into(),
                time: Some("13:51".into()),
                context_label: "kaijutsu".into(),
                decision: Some("auto".into()),
                principal: Some("rule".into()),
                redeemed: RedeemedMark::Queued,
                statement: "rg -n status_line crates/".into(),
                gloss: None,
            }),
        ];
        let lines = render_ledger(&rows, "", 0, 100, &Palette::builtin());
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert!(text[0].starts_with("LEDGER"), "got {text:?}");
        assert!(text[0].contains("pending 2"), "got {text:?}");
        assert!(text[0].contains("answered 3"), "got {text:?}");
        assert!(text.iter().any(|l| l == "PENDING"));
        assert!(text.iter().any(|l| l.contains("ID") && l.contains("AGE") && l.contains("HOOK") && l.contains("COMMAND")));
        assert!(text.iter().any(|l| l == "ANSWERED"));
        assert!(text.iter().any(|l| l.contains("ID") && l.contains("TIME") && l.contains("DECISION") && l.contains("  R ") && l.contains("COMMAND")));
        assert!(text.iter().any(|l| l.starts_with("────")), "expected section divider rule: {text:?}");
        assert!(text.iter().any(|l| l.contains("p1") && l.contains("shell_write")));
        assert!(text.iter().any(|l| l.contains("a1") && l.contains("once (user)") && l.contains("  R ")), "got {text:?}");
        assert!(text.iter().any(|l| l.contains("a2") && l.contains("char (user)") && l.contains(" +4s ")), "got {text:?}");
        assert!(text.iter().any(|l| l.contains("a3") && l.contains("auto (rule)") && l.contains("  W ")), "got {text:?}");
        assert_eq!(text.last().unwrap(), "a allow once  A allow always (global)  d deny  Enter show  j/k move  / filter  Esc back");
    }

    #[test]
    fn never_redeemed_renders_as_a_dash() {
        let rows = vec![answered("a1", "kaish", RedeemedMark::Never)];
        let lines = render_ledger(&rows, "", 0, 100, &Palette::builtin());
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert!(text.iter().any(|l| l.contains("a1") && l.contains("  —   ")), "got {text:?}");
    }

    #[test]
    fn a_filter_with_no_match_says_so() {
        let rows = vec![pending("p1", "kaijutsu")];
        let lines = render_ledger(&rows, "nope", 0, 100, &Palette::builtin());
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert!(text.iter().any(|l| l.contains("nothing matches")), "got {text:?}");
    }

    #[test]
    fn the_ask_detail_view_shows_inputs_and_publication_disposition() {
        let env = vec![
            ("TARGET".to_string(), Some("kaish-arith".to_string())),
            ("FORCE".to_string(), None),
        ];
        let detail = AskDetailView {
            request_id: "01a04eb6",
            status: "pending",
            origin: "shell_gate",
            hook: Some("shell_write"),
            context_label: "kaijutsu",
            performer: "coder",
            requester: Some("ann"),
            asker: Some("coder"),
            reviewer: Some("ann"),
            statements: &["rm -rf /work/wt/kaish-arith".to_string()],
            // Identical `exec_source` is omitted; a distinct one renders as `source:`.
            exec_source: Some("rm -rf /work/wt/kaish-arith"),
            cwd: Some("/work/wt/kaish-arith"),
            env: &env,
            notes: &[],
            decision: None,
            decided_time: None,
            viewer_principal: None,
            reassignments: &[],
            redeemed: RedeemedMark::Never,
            publication_abandoned: None,
        };
        let lines = render_ask_detail(&detail, 100, &Palette::builtin());
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert!(text[0].contains("01a04eb6 · pending · shell_gate / shell_write"), "{text:?}");
        assert!(text[1].contains("kaijutsu (coder → ann)") && text[1].contains("cwd /work/wt/kaish-arith"), "{text:?}");
        assert!(!text.iter().any(|l| l.starts_with("source:")), "duplicate exec_source must be omitted: {text:?}");
        assert!(!text.iter().any(|l| l.starts_with("decision:")), "open pending ask has no decision row: {text:?}");
        assert!(text.iter().any(|l| l == "env:       TARGET=kaish-arith  FORCE unset"), "{text:?}");
        for status in ["allowed", "denied", "abandoned"] {
            let retired = AskDetailView {
                status,
                decided_time: Some("12:00"),
                redeemed: RedeemedMark::At("12:00".into()),
                publication_abandoned: Some("Caller stopped. Source did not run."),
                ..detail
            };
            let text: Vec<String> = render_ask_detail(&retired, 60, &Palette::builtin()).iter().map(line_text).collect();
            assert!(text[0].contains(&format!(" · {status} · ")), "{text:?}");
            assert!(text.iter().any(|line| line.starts_with("decision:") && line.contains("redeemed 12:00")), "{text:?}");
            assert!(text.iter().any(|line| line.starts_with("retired:")), "{text:?}");
            assert!(text.join(" ").contains("Source did not run."), "{text:?}");
            assert_eq!(text.last().unwrap(), "Esc back", "an answered ask offers no decision keys");
        }
    }

    #[test]
    fn the_ask_card_renders_judge_notes_and_preserves_armed_line_count() {
        let card = AskCard {
            request_id: "01a04eb6",
            hook: "shell_write",
            context_label: "kaijutsu",
            performer: "coder",
            statement: "rm -rf target",
            asker: Some("coder"),
            reviewer: Some("ann"),
            notes: &["decisions judge (openrouter/jev): p(allow) 0.120, p(ask) 0.850, p(report) 0.030"],
            offer: REVIEWER,
            armed: true,
        };
        let lines_armed = render_ask_card(&card, 80, &Palette::builtin());
        let text: Vec<String> = lines_armed.iter().map(line_text).collect();
        assert!(text.iter().any(|l| l.contains("decisions judge")));

        let card_disarmed = AskCard { armed: false, ..card };
        let lines_disarmed = render_ask_card(&card_disarmed, 80, &Palette::builtin());
        assert_eq!(lines_armed.len(), lines_disarmed.len());
    }

    #[test]
    fn render_ask_detail_renders_parsed_guardian_badge_and_compact_decision() {
        let me = PrincipalId::new();
        let decision = kaijutsu_types::AskDecision {
            decided_by: Some(kaijutsu_types::PrincipalRef { id: me, name: "ann".into() }),
            option: Some("allow_once".into()),
            remember_scope: Some("character".into()),
            auto_reason: Some("high confidence".into()),
        };
        let detail = AskDetailView {
            request_id: "01a04eb6",
            status: "allowed",
            origin: "shell_gate",
            hook: Some("shell_write"),
            context_label: "kaijutsu",
            performer: "coder",
            requester: Some("user"),
            asker: Some("coder"),
            reviewer: Some("user"),
            statements: &["rm -rf target".into()],
            exec_source: Some("rm -rf target"),
            cwd: Some("/work/wt/kaish"),
            env: &[],
            notes: &[
                "decisions judge (openrouter/jev) answered ask: p(allow) 0.120, p(ask) 0.850, p(report) 0.030; allowing requires a choice of allow and p(allow) >= 0.9",
            ],
            decision: Some(&decision),
            decided_time: Some("11:59"),
            viewer_principal: Some(me),
            reassignments: &[],
            redeemed: RedeemedMark::AtLag {
                when: "12:00".into(),
                lag: "+4s".into(),
            },
            publication_abandoned: None,
        };
        let lines = render_ask_detail(&detail, 100, &Palette::builtin());
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert!(
            text.iter().any(|l| l == "decision:  ✓ character rule by user at 11:59 · redeemed 12:00 (+4s)"),
            "got {text:?}",
        );
        assert!(text.iter().any(|l| l == "reason:    high confidence"), "got {text:?}");
        assert!(
            text.iter().any(|l| l == "guardian:  ⚖ jev · ask 85% (allow 12%, report 3%)"),
            "got {text:?}",
        );
    }

    #[test]
    fn the_card_in_the_overlay_reads_the_viewers_offer_from_the_summary() {
        let (app, _) = app_with_program_card(|ask, me| {
            ask.reviewer = reviewer(PrincipalId::new(), "lead");
            ask.lineage_root = reviewer(me, "ann");
        });
        let mut app = app;
        let t0 = std::time::Instant::now();
        app.tick_ask_arming(t0);
        assert!(app.tick_ask_arming(t0 + std::time::Duration::from_millis(500)));
        let lines = active_view_lines(&app, 200).expect("a card");
        let last = line_text(lines.last().unwrap());
        assert_eq!(last, "  waiting for reviewer lead  [t]ake over  [v]iew ledger  Esc aside");
    }

    #[test]
    fn the_ledger_key_line_lists_the_selected_rows_keys() {
        let line = |offer: Offer, width: u16| {
            let rows = vec![row_with("p-1", offer)];
            line_text(render_ledger(&rows, "", 0, width, &Palette::builtin()).last().unwrap())
        };
        let full = Offer { review: true, always: true, remember: true, escalate: true, take_over: false };
        assert_eq!(
            line(full, 200),
            "a allow once  A allow always (global)  c always for coder  C coder, command family  d deny  e escalate  Enter show  j/k move  / filter  Esc back"
        );
        let root = Offer { take_over: true, ..Offer::default() };
        assert_eq!(line(root, 200), "t take over  Enter show  j/k move  / filter  Esc back");
        assert!(line(full, 60).chars().count() <= 60);
        assert!(line(full, 100).contains("c coder"), "{:?}", line(full, 100));
    }

    #[test]
    fn the_ledger_key_line_offers_no_answer_on_an_answered_or_empty_selection() {
        let hints = |rows: &[LedgerRow]| line_text(render_ledger(rows, "", 0, 200, &Palette::builtin()).last().unwrap());
        for line in [hints(&[]), hints(&[answered_row("a-1")])] {
            assert_eq!(line, "Enter show  j/k move  / filter  Esc back");
        }
    }

    fn answered_row(id: &str) -> LedgerRow {
        LedgerRow::Answered(AnsweredRow {
            request_id: id.into(),
            time: None,
            context_label: "kaijutsu".into(),
            decision: None,
            principal: None,
            redeemed: RedeemedMark::Never,
            statement: "rm".into(),
            gloss: None,
        })
    }
}
