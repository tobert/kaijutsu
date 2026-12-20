//! Pure ratatui renderers for local welcome, connected console states,
//! kernel-trusted one-shot review, explicit `Ctrl+Z` human shell, and
//! regular-context handoff.
//!
//! Every mode and decision cue is explicit text so the views remain unambiguous
//! with `NO_COLOR` and inside tiny/compact terminals (`40x12`, `60x16`).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::present::Palette;
use crate::terminal_safe::terminal_safe;
use crate::width::{display_width, ellipsize};

use super::contract::{
    ActionOutcome, AssistCapability, ConsoleAdapter, ConsolePhase, HomeBootstrapState,
    KernelPinStatus, OneShotProposal, WelcomeAction,
};
use super::state::{ActiveSurface, ConsoleSession, TranscriptEntry, WelcomeFocus};

/// Draw whichever surface `session` currently owns into a ratatui [`ratatui::Frame`].
pub fn draw_session<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    frame: &mut ratatui::Frame<'_>,
    palette: &Palette,
) {
    let area = frame.area();
    render_session(session, area, frame.buffer_mut(), palette);
}

/// Render whichever surface `session` currently owns into `buf`.
pub fn render_session<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    area: Rect,
    buf: &mut Buffer,
    palette: &Palette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let lines = match &session.surface {
        ActiveSurface::Welcome => render_welcome(session, area.width, area.height, palette),
        ActiveSurface::LocalSetupReview(review) => {
            render_local_setup_review(session, review, area.width, area.height, palette)
        }
        ActiveSurface::Console | ActiveSurface::HumanShell(_) => {
            render_console(session, area.width, area.height, palette)
        }
        ActiveSurface::RegularContext(ctx) => {
            render_regular_context(ctx, area.width, area.height, palette)
        }
    };
    Paragraph::new(lines).render(area, buf);
}

/// Measure how many wrapped detail lines (kernel-built `effect` + `undo_hint`)
/// `proposal` needs at `width` and how many fit in a terminal of `height`.
pub(crate) fn proposal_detail_layout(
    proposal: &OneShotProposal,
    width: u16,
    height: u16,
) -> (usize, usize) {
    let w = usize::from(width.max(1));
    let h = usize::from(height.max(1));
    let detail_lines = build_proposal_detail_lines(proposal, w, Palette::tokyo_midnight());
    let total = detail_lines.len();
    let max_visible = max_proposal_detail_rows(h);
    (total, max_visible)
}

fn max_proposal_detail_rows(height: usize) -> usize {
    // Reserve room for header (1), proposal title (1), truncation line (1),
    // key line (1), compose/notice/status band (3), and at least 1 transcript row.
    if height <= 12 {
        2
    } else if height <= 16 {
        3
    } else if height <= 20 {
        5
    } else {
        8
    }
}

/// Render the pre-connection local welcome surface.
pub fn render_welcome<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    width: u16,
    height: u16,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let w = usize::from(width.max(1));
    let h = usize::from(height.max(1));
    let compact = h <= 18 || w <= 68;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);

    let home_badge = if let Some(bs) = &session.welcome.bootstrap {
        bs.readiness.badge()
    } else {
        match &session.welcome.home_state {
            HomeBootstrapState::Empty => "FRESH HOME",
            HomeBootstrapState::Resumable { .. } => "SAVED STATE",
            HomeBootstrapState::Incomplete { .. } => "INCOMPLETE SETUP",
            HomeBootstrapState::AmbiguousIdentity { .. } => "AMBIGUOUS IDENTITY",
        }
    };
    lines.push(Line::from(Span::styled(
        ellipsize(&format!("KAIJUTSU · LOCAL WELCOME  [{home_badge}]"), w),
        palette.status_active(),
    )));

    if let Some(bs) = &session.welcome.bootstrap {
        let steps_summary = bs
            .steps
            .iter()
            .map(|(step, st)| format!("{}:{}", step.label(), st.badge()))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("  Steps (r{}): {steps_summary}", bs.plan_revision), w),
            palette.divider(),
        )));
    }

    if !compact {
        lines.push(Line::from(Span::styled(
            ellipsize(
                "One console, owned by you. Shell (Ctrl-Z) requires a kernel connection; no local shell is spawned here.",
                w,
            ),
            palette.divider(),
        )));
    }

    let action_head = if session.welcome_focus == WelcomeFocus::Action {
        "▸ 1. Action"
    } else {
        "  1. Action"
    };
    lines.push(Line::from(Span::styled(
        ellipsize(action_head, w),
        palette.status(),
    )));
    if compact {
        let mut items = Vec::new();
        for (idx, action) in WelcomeAction::ALL.iter().enumerate() {
            let mark = if idx == session.selected_action { "*" } else { " " };
            let unavail = if *action == WelcomeAction::Resume && !session.welcome.can_resume {
                " (none)"
            } else {
                ""
            };
            items.push(format!("[{}{}] {}{}", idx + 1, mark, action.label(), unavail));
        }
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("  {}", items.join("  ")), w),
            palette.status(),
        )));
    } else {
        for (idx, action) in WelcomeAction::ALL.iter().enumerate() {
            let selected = idx == session.selected_action;
            let cursor = if selected { ">" } else { " " };
            let suffix = if *action == WelcomeAction::Resume && !session.welcome.can_resume {
                " (no saved state yet)".to_string()
            } else if *action == WelcomeAction::Connect {
                format!(
                    " ({}:{})",
                    terminal_safe(&session.welcome.connect_host),
                    session.welcome.connect_port
                )
            } else {
                String::new()
            };
            let text = format!(
                "  {cursor} [{}] {} — {}{}",
                idx + 1,
                action.label(),
                action.short_hint(),
                suffix
            );
            let style = if selected {
                palette.status_active()
            } else {
                palette.status()
            };
            lines.push(Line::from(Span::styled(ellipsize(&text, w), style)));
        }
    }

    let id_head = if session.welcome_focus == WelcomeFocus::Identity {
        "▸ 2. Identity & kernel pin"
    } else {
        "  2. Identity & kernel pin"
    };
    lines.push(Line::from(Span::styled(ellipsize(id_head, w), palette.status())));
    for (idx, opt) in session.welcome.identities.iter().enumerate() {
        let selected = idx == session.selected_identity;
        if compact && !selected {
            continue;
        }
        let cursor = if selected { ">" } else { " " };
        let style = if selected {
            palette.status_active()
        } else {
            palette.status()
        };
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("  {cursor} {}", terminal_safe(&opt.display_label())), w),
            style,
        )));
    }
    let pin_text = match &session.welcome.kernel_pin {
        KernelPinStatus::UnpinnedLocal => {
            format!(
                "  Pin: will pin local kernel on first connect ({}:{})",
                terminal_safe(&session.welcome.connect_host),
                session.welcome.connect_port
            )
        }
        KernelPinStatus::Pinned { host, fingerprint_short } => {
            format!(
                "  Pin: {} ({})",
                terminal_safe(host),
                terminal_safe(fingerprint_short)
            )
        }
        KernelPinStatus::Mismatch {
            host,
            expected_short,
            observed_short,
        } => {
            format!(
                "  PIN MISMATCH on {}: expected {} got {}",
                terminal_safe(host),
                terminal_safe(expected_short),
                terminal_safe(observed_short)
            )
        }
    };
    let pin_style = if matches!(session.welcome.kernel_pin, KernelPinStatus::Mismatch { .. }) {
        palette.alarm()
    } else {
        palette.divider()
    };
    lines.push(Line::from(Span::styled(ellipsize(&pin_text, w), pin_style)));
    lines.push(Line::from(Span::styled(
        ellipsize(
            &format!("  Keys: {}", terminal_safe(&session.welcome.key_guidance.mcp_keys_note)),
            w,
        ),
        palette.divider(),
    )));

    let model_head = if session.welcome_focus == WelcomeFocus::Model {
        "▸ 3. Model (Credentials stay out of chat)"
    } else {
        "  3. Model (Credentials stay out of chat)"
    };
    lines.push(Line::from(Span::styled(
        ellipsize(model_head, w),
        palette.status(),
    )));
    for (idx, opt) in session.welcome.models.iter().enumerate() {
        let selected = idx == session.selected_model;
        if compact && !selected && !matches!(opt, super::contract::ModelOption::NoModel) {
            continue;
        }
        let cursor = if selected { ">" } else { " " };
        let style = if selected {
            palette.status_active()
        } else {
            palette.status()
        };
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("  {cursor} {}", terminal_safe(&opt.display_label())), w),
            style,
        )));
    }

    for warn in &session.welcome.warnings {
        if lines.len() + 2 >= h {
            break;
        }
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("  ! {}", terminal_safe(warn)), w),
            palette.warning(),
        )));
    }

    let footer_rows = if session.notice.is_some() { 2 } else { 1 };
    let body_cap = h.saturating_sub(footer_rows);
    lines.truncate(body_cap);
    while lines.len() < body_cap {
        lines.push(Line::default());
    }

    if let Some(notice) = &session.notice {
        let style = if notice.is_warning {
            palette.warning()
        } else {
            palette.status()
        };
        lines.push(Line::from(Span::styled(
            ellipsize(&terminal_safe(&notice.text), w),
            style,
        )));
    }
    let footer = if compact {
        "Tab section  j/k choose  Enter confirm  q quit"
    } else {
        "Tab switch section  j/k choose  1/2/3 action  Enter confirm  q quit"
    };
    lines.push(Line::from(Span::styled(
        ellipsize(footer, w),
        palette.status_bar(),
    )));
    lines
}

/// Render the offline C2 local setup step-review channel.
///
/// Visually and structurally distinct from authenticated kernel assist
/// one-shot proposals: stays in `LocalWelcome`, never shows `[a] allow once`,
/// and requires explicit affirmative selection per step with no Enter
/// carry-through.
fn render_local_setup_review<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    review: &super::state::LocalSetupReviewState,
    width: u16,
    height: u16,
    palette: &Palette,
) -> Vec<Line<'static>> {
    use super::state::StepReviewChoice;

    let w = usize::from(width.max(1));
    let h = usize::from(height.max(1));
    let compact = h <= 16 || w <= 64;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);

    lines.push(Line::from(Span::styled(
        ellipsize(
            &format!(
                "LOCAL SETUP STEP {}/{} (OFFLINE · r{} · NOT KERNEL ASSIST)",
                review.current.step_index,
                review.current.total_steps,
                review.current.plan_revision
            ),
            w,
        ),
        palette.status_active(),
    )));

    let steps_line = review
        .status
        .steps
        .iter()
        .map(|(step, st)| format!("{}:{}", step.label(), st.badge()))
        .collect::<Vec<_>>()
        .join("  ");
    lines.push(Line::from(Span::styled(
        ellipsize(&format!("  Status [{}]: {steps_line}", review.status.readiness.badge()), w),
        palette.divider(),
    )));

    if let Some(last) = &review.last_applied_summary {
        lines.push(Line::from(Span::styled(
            ellipsize(&format!("  Previous step: {}", terminal_safe(last)), w),
            palette.divider(),
        )));
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        ellipsize(
            &format!(
                "  Action: {} ({})",
                review.current.action.label(),
                review.current.step.label()
            ),
            w,
        ),
        palette.status().add_modifier(Modifier::BOLD),
    )));
    lines.extend(wrap_prefixed(
        "  Target: ",
        &review.current.target,
        w,
        palette.status(),
    ));
    lines.extend(wrap_prefixed(
        "  Effect: ",
        &review.current.proposed_effect,
        w,
        palette.status(),
    ));

    lines.push(Line::default());
    let choice_line = if !review.armed {
        "  arming… queued Enter/keys ignored; review target & effect first".to_string()
    } else {
        match review.choice {
            StepReviewChoice::Unselected => {
                if compact {
                    "  [Cancel/Back (Esc/b)]   [Apply step (Tab/Right)]".to_string()
                } else {
                    "  [ Cancel / Back (Esc/b) ]   [ Apply step (press Tab/Right to select) ]".to_string()
                }
            }
            StepReviewChoice::CancelBack => {
                "  [> Cancel / Back (Enter) <]   [ Apply step ]".to_string()
            }
            StepReviewChoice::ApplyStep => {
                "  [ Cancel / Back ]   [> APPLY STEP (Enter) <]".to_string()
            }
        }
    };
    let choice_style = match review.choice {
        StepReviewChoice::ApplyStep if review.armed => palette.warning().add_modifier(Modifier::BOLD),
        _ => palette.status(),
    };
    lines.push(Line::from(Span::styled(ellipsize(&choice_line, w), choice_style)));

    let footer_rows = if session.notice.is_some() { 2 } else { 1 };
    let body_cap = h.saturating_sub(footer_rows);
    lines.truncate(body_cap);
    while lines.len() < body_cap {
        lines.push(Line::default());
    }

    if let Some(notice) = &session.notice {
        let style = if notice.is_warning {
            palette.warning()
        } else {
            palette.status()
        };
        lines.push(Line::from(Span::styled(
            ellipsize(&terminal_safe(&notice.text), w),
            style,
        )));
    }
    let footer = if compact {
        "Tab/Right select Apply  Enter confirm  Esc/b back"
    } else {
        "Tab/Right select Apply step  Left/Esc/b cancel/back  Enter confirm selection  Ctrl-Z (needs connection)"
    };
    lines.push(Line::from(Span::styled(
        ellipsize(footer, w),
        palette.status_bar(),
    )));
    lines
}

/// Render the connected console across all five connected states plus the
/// explicit `Ctrl+Z` human shell surface.
pub fn render_console<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    width: u16,
    height: u16,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let w = usize::from(width.max(1));
    let h = usize::from(height.max(1));

    if let ActiveSurface::HumanShell(shell) = &session.surface {
        return render_human_shell(session, shell, w, h, palette);
    }

    let header = console_header_line(session, w, palette);

    let mut cards: Vec<Line<'static>> = Vec::new();
    if session.phase == ConsolePhase::WaitingForOneDecision {
        if let Some(proposal) = &session.pending_proposal {
            cards.extend(render_one_shot_card(
                proposal,
                w,
                h,
                session.proposal_scroll,
                session.proposal_armed,
                session.proposal_truncated_unseen,
                palette,
            ));
        }
    } else if session.phase == ConsolePhase::AssistedIdle {
        if let Some(invite) = &session.handoff {
            cards.extend(render_handoff_card(invite, w, palette));
        }
    }

    let mut band: Vec<Line<'static>> = Vec::new();
    if let Some(notice) = &session.notice {
        let style = if notice.is_warning {
            palette.warning()
        } else {
            palette.status()
        };
        band.push(Line::from(Span::styled(
            ellipsize(&terminal_safe(&notice.text), w),
            style,
        )));
    }
    band.push(render_compose_line(session, w, palette));
    band.push(render_console_status_bar(session, w, palette));

    let fixed_rows = 1 + cards.len() + band.len();
    let transcript_rows = h.saturating_sub(fixed_rows);

    let mut transcript_lines = Vec::new();
    for entry in &session.transcript {
        transcript_lines.extend(render_transcript_entry(entry, w, palette));
    }
    if transcript_lines.is_empty() {
        transcript_lines.push(Line::from(Span::styled(
            ellipsize(
                "Console ready. Press Ctrl-Z anytime for the explicit human shell.",
                w,
            ),
            palette.divider(),
        )));
    }
    let start = transcript_lines.len().saturating_sub(transcript_rows);
    let mut visible_transcript = transcript_lines[start..].to_vec();
    while visible_transcript.len() < transcript_rows {
        visible_transcript.push(Line::default());
    }

    let mut out = Vec::with_capacity(h);
    out.push(header);
    out.extend(visible_transcript);
    out.extend(cards);
    out.extend(band);
    out.truncate(h);
    out
}

fn render_human_shell<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    shell: &super::contract::ShellSessionState,
    w: usize,
    h: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let mut out = Vec::with_capacity(h);
    let draft_note = if session.draft.is_empty() {
        "draft empty"
    } else {
        "draft preserved"
    };
    let hold_note = if session.phase == ConsolePhase::WaitingForOneDecision {
        " · proposal held"
    } else {
        ""
    };
    out.push(Line::from(Span::styled(
        ellipsize(
            &format!(
                "HUMAN SHELL (Ctrl-Z) · {} ({draft_note}{hold_note}) · Ctrl-D or fg to return",
                terminal_safe(&shell.cwd)
            ),
            w,
        ),
        palette.status_active(),
    )));

    let footer_rows = 2;
    let body_rows = h.saturating_sub(1 + footer_rows);
    let start = shell.lines.len().saturating_sub(body_rows);
    for row in &shell.lines[start..] {
        out.push(Line::from(Span::styled(
            ellipsize(&terminal_safe(row), w),
            palette.status(),
        )));
    }
    while out.len() < 1 + body_rows {
        out.push(Line::default());
    }

    out.push(Line::from(Span::styled(
        ellipsize(&format!("kaish $ {}", terminal_safe(&session.shell_input)), w),
        palette.status_active(),
    )));
    out.push(Line::from(Span::styled(
        ellipsize(
            &format!(
                "HUMAN SHELL  exit {}  Ctrl-D/fg return to console (draft kept)",
                shell.last_exit_code
            ),
            w,
        ),
        palette.status_bar(),
    )));
    out.truncate(h);
    out
}

fn render_regular_context(
    ctx: &super::contract::RegularContextView,
    width: u16,
    height: u16,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let w = usize::from(width.max(1));
    let h = usize::from(height.max(1));
    let mut out = Vec::with_capacity(h);
    out.push(Line::from(Span::styled(
        ellipsize(
            &format!(
                "{} · performer {}",
                terminal_safe(&ctx.label),
                terminal_safe(&ctx.performer)
            ),
            w,
        ),
        palette.status(),
    )));
    let body_rows = h.saturating_sub(2);
    for line in ctx.lines.iter().take(body_rows) {
        out.push(Line::from(Span::styled(
            ellipsize(&terminal_safe(line), w),
            palette.divider(),
        )));
    }
    while out.len() < h.saturating_sub(1) {
        out.push(Line::default());
    }
    out.push(Line::from(Span::styled(
        ellipsize(&format!("❯ {}", terminal_safe(&ctx.label)), w),
        palette.status_bar(),
    )));
    out.truncate(h);
    out
}

fn console_header_line<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    w: usize,
    palette: &Palette,
) -> Line<'static> {
    let (text, style) = match session.phase {
        ConsolePhase::LocalWelcome => (
            "KAIJUTSU · LOCAL WELCOME".to_string(),
            palette.status_active(),
        ),
        ConsolePhase::ConnectedUnassisted => {
            let badge = match &session.capability {
                AssistCapability::Unavailable(reason) => reason.badge(),
                AssistCapability::Ready { .. } => "UNASSISTED",
            };
            (
                format!("CONSOLE · UNASSISTED [{badge}] · Ctrl-Z human shell"),
                palette.status_warning(),
            )
        }
        ConsolePhase::AssistedIdle => {
            let model = session
                .capability
                .active_model_label()
                .unwrap_or_else(|| "no model".to_string());
            (
                format!(
                    "CONSOLE · ASSISTED · {} · Ctrl-Z shell",
                    terminal_safe(&model)
                ),
                palette.status_active(),
            )
        }
        ConsolePhase::Responding => {
            let model = session
                .capability
                .active_model_label()
                .unwrap_or_else(|| "model".to_string());
            (
                format!(
                    "CONSOLE · RESPONDING · {} · Ctrl-C STOP",
                    terminal_safe(&model)
                ),
                palette.status_warning(),
            )
        }
        ConsolePhase::WaitingForOneDecision => {
            let model = session
                .capability
                .active_model_label()
                .unwrap_or_else(|| "model".to_string());
            (
                format!(
                    "CONSOLE · ONE-SHOT REVIEW · {} · a allow once · d deny",
                    terminal_safe(&model)
                ),
                palette.status_alarm(),
            )
        }
        ConsolePhase::Stopped => {
            let model = session
                .capability
                .active_model_label()
                .unwrap_or_else(|| "unassisted".to_string());
            (
                format!(
                    "CONSOLE · STOPPED (e{}) · {} · Ctrl-Z shell",
                    session.active_epoch,
                    terminal_safe(&model)
                ),
                palette.status_warning(),
            )
        }
    };
    Line::from(Span::styled(ellipsize(&text, w), style))
}

/// Build the kernel-trusted detail lines for a proposal (`effect` and `undo_hint`).
/// Contains ZERO model-authored text.
fn build_proposal_detail_lines(
    proposal: &OneShotProposal,
    w: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let mut lines = wrap_prefixed("  Effect: ", &proposal.effect, w, palette.status());
    lines.extend(wrap_prefixed("  Undo: ", &proposal.undo_hint, w, palette.divider()));
    lines
}

/// Render the dedicated kernel-trusted one-shot review pane.
///
/// Renders ONLY kernel-trusted fields (`ask_id`, `epoch`, `op`, `label`,
/// `template`, `effect`, `undo_hint`). Never renders model-authored text, and
/// never displays remember/always options.
fn render_one_shot_card(
    proposal: &OneShotProposal,
    w: usize,
    h: usize,
    scroll: usize,
    armed: bool,
    truncated_unseen: bool,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let compact = h <= 16 || w <= 64;
    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        ellipsize(
            &format!(
                "⚠ ONE-SHOT PROPOSAL {} (e{}) · {} '{}' ({})",
                terminal_safe(&proposal.ask_id),
                proposal.epoch,
                proposal.op.kind_name(),
                terminal_safe(proposal.op.target_label()),
                terminal_safe(proposal.op.template_name()),
            ),
            w,
        ),
        palette.warning().add_modifier(Modifier::BOLD),
    )));

    let detail_lines = build_proposal_detail_lines(proposal, w, *palette);
    let max_visible = max_proposal_detail_rows(h);
    let total = detail_lines.len();
    let max_scroll = total.saturating_sub(max_visible);
    let clamped_scroll = scroll.min(max_scroll);
    let end = (clamped_scroll + max_visible).min(total);
    lines.extend(detail_lines[clamped_scroll..end].iter().cloned());

    if total > max_visible {
        let remaining = total.saturating_sub(end);
        let trunc_msg = if w <= 50 {
            if remaining > 0 {
                format!(
                    "  [truncated {}-{}/{total} · j/k scroll]",
                    clamped_scroll + 1,
                    end
                )
            } else {
                format!(
                    "  [end of action {}-{}/{total}]",
                    clamped_scroll + 1,
                    end
                )
            }
        } else if remaining > 0 {
            format!(
                "  [truncated: lines {}-{}/{total}, +{remaining} below — j/k scroll full action]",
                clamped_scroll + 1,
                end
            )
        } else {
            format!(
                "  [end of action: lines {}-{}/{total} — j/k scroll]",
                clamped_scroll + 1,
                end
            )
        };
        lines.push(Line::from(Span::styled(
            ellipsize(&trunc_msg, w),
            palette.warning(),
        )));
    }

    let keys = if !armed {
        if w <= 50 {
            "  arming… wait ([a] once [d] deny)"
        } else {
            "  arming… queued keys/paste ignored; wait then press [a] allow once or [d] deny"
        }
    } else if truncated_unseen {
        if w <= 50 {
            "  [j/k] scroll  [d] deny  [^Z] shell"
        } else {
            "  [j/k] view full action before [a] allow once  [d] deny  [Ctrl-Z] shell  [Ctrl-C] stop"
        }
    } else if w <= 50 {
        "  [a] allow once  [d] deny  [^Z] shell"
    } else if compact {
        "  [a] allow once  [d] deny  [Ctrl-Z] shell  [Ctrl-C] stop"
    } else {
        "  [a] allow once  [d] deny  [Ctrl-Z] human shell  [Ctrl-C] stop (one-shot only)"
    };
    lines.push(Line::from(Span::styled(ellipsize(keys, w), palette.divider())));
    lines
}

fn render_handoff_card(
    invite: &super::contract::HandoffInvite,
    w: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    vec![
        Line::from(Span::styled(
            ellipsize(
                &format!(
                    "→ HANDOFF READY: '{}' ({}) — {}",
                    terminal_safe(&invite.context_label),
                    terminal_safe(&invite.character_name),
                    terminal_safe(&invite.summary)
                ),
                w,
            ),
            palette.status_active(),
        )),
        Line::from(Span::styled(
            ellipsize(
                &format!(
                    "  [g] switch to '{}' (ordinary context)  [Esc] stay in console",
                    terminal_safe(&invite.context_label)
                ),
                w,
            ),
            palette.divider(),
        )),
    ]
}

fn render_compose_line<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    w: usize,
    palette: &Palette,
) -> Line<'static> {
    let (prefix, style) = match session.phase {
        ConsolePhase::WaitingForOneDecision => ("review held ❯ ", palette.warning()),
        ConsolePhase::Responding => ("responding (Ctrl-C stop) ❯ ", palette.warning()),
        ConsolePhase::ConnectedUnassisted => ("setup (not shell) ❯ ", palette.divider()),
        ConsolePhase::Stopped => ("assist (stopped) ❯ ", palette.status()),
        ConsolePhase::AssistedIdle => ("assist ❯ ", palette.status_active()),
        ConsolePhase::LocalWelcome => ("welcome ❯ ", palette.divider()),
    };
    let draft = terminal_safe(&session.draft);
    let prefix_w = display_width(prefix);
    let avail = w.saturating_sub(prefix_w);
    let shown_draft = if draft.is_empty() && session.phase == ConsolePhase::ConnectedUnassisted {
        ellipsize("(Ctrl-Z opens explicit human shell)", avail)
    } else {
        ellipsize(&draft, avail)
    };
    Line::from(vec![
        Span::styled(prefix.to_string(), style),
        Span::styled(shown_draft, palette.status()),
    ])
}

fn render_console_status_bar<A: ConsoleAdapter>(
    session: &ConsoleSession<A>,
    w: usize,
    palette: &Palette,
) -> Line<'static> {
    let phase_label = match session.phase {
        ConsolePhase::LocalWelcome => "WELCOME",
        ConsolePhase::ConnectedUnassisted => "UNASSISTED",
        ConsolePhase::AssistedIdle => "ASSISTED IDLE",
        ConsolePhase::Responding => "RESPONDING · Ctrl-C stop",
        ConsolePhase::WaitingForOneDecision => "ONE-SHOT · a allow once · d deny",
        ConsolePhase::Stopped => "STOPPED",
    };
    let model_part = session
        .capability
        .active_model_label()
        .map(|m| format!(" · {}", terminal_safe(&m)))
        .unwrap_or_default();
    let held_part = if session.held.is_empty() {
        String::new()
    } else {
        format!(" · {} held · Ctrl-R reclaim", session.held.len())
    };
    let text = format!(
        "{} · {phase_label}{model_part}{held_part} · Ctrl-Z human shell · Ctrl-D quit",
        terminal_safe(&session.console_label)
    );
    Line::from(Span::styled(ellipsize(&text, w), palette.status_bar()))
}

/// Model text is the model's claim, not a kernel fact: the label says so on
/// every entry, and the proposal pane (kernel-built fields only) is the place
/// to learn what an action does.
const ASSISTANT_PREFIX: &str = "assistant (model text, unverified): ";
/// Longest an assistant entry draws, in wrapped rows.
const ASSISTANT_MAX_LINES: usize = 6;

fn render_transcript_entry(
    entry: &TranscriptEntry,
    w: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    match entry {
        TranscriptEntry::System(text) => wrap_prefixed("console: ", text, w, palette.divider()),
        TranscriptEntry::Person(text) => wrap_prefixed("you: ", text, w, palette.status_active()),
        TranscriptEntry::Assistant(text) => {
            let mut lines = wrap_prefixed(ASSISTANT_PREFIX, text, w, palette.status());
            if lines.len() > ASSISTANT_MAX_LINES {
                let hidden = lines.len() - ASSISTANT_MAX_LINES;
                lines.truncate(ASSISTANT_MAX_LINES);
                lines.push(Line::from(Span::styled(
                    ellipsize(&format!("  ... {hidden} more line(s) of model text not shown"), w),
                    palette.divider(),
                )));
            }
            lines
        }
        TranscriptEntry::Guidance(reason) => wrap_prefixed(
            &format!("[{}] ", reason.badge()),
            &reason.guidance_line(),
            w,
            palette.warning(),
        ),
        TranscriptEntry::Outcome(outcome) => match outcome {
            ActionOutcome::Result { outcome, detail, .. } => {
                let style = match outcome {
                    super::contract::RunOutcome::Done => palette.status_active(),
                    super::contract::RunOutcome::Failed
                    | super::contract::RunOutcome::Unknown
                    | super::contract::RunOutcome::Denied => palette.warning(),
                };
                wrap_prefixed(&format!("[{}] ", outcome.badge()), detail, w, style)
            }
            ActionOutcome::Denied { summary, .. } => {
                wrap_prefixed("[DENIED] ", summary, w, palette.warning())
            }
            ActionOutcome::Stopped { summary, .. } => {
                wrap_prefixed("[STOPPED] ", summary, w, palette.warning())
            }
        },
    }
}

fn wrap_prefixed(
    prefix: &str,
    text: &str,
    w: usize,
    style: ratatui::style::Style,
) -> Vec<Line<'static>> {
    let clean = terminal_safe(text);
    let full = format!("{prefix}{clean}");
    if display_width(&full) <= w || w <= 4 {
        return vec![Line::from(Span::styled(ellipsize(&full, w), style))];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in full.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if display_width(&candidate) <= w {
            current = candidate;
        } else {
            if !current.is_empty() {
                lines.push(Line::from(Span::styled(current, style)));
            }
            current = format!("  {}", ellipsize(word, w.saturating_sub(2)));
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(Span::styled(current, style)));
    }
    lines
}
