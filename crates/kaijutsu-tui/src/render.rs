//! The renderer, generic over `ratatui::Backend`.
//!
//! One frame draws the current context's wrapped transcript, the bottom band,
//! and any active overlay between them. Pure over passed-in `now_millis`.

use chrono::{Local, TimeZone};
use kaijutsu_types::{BlockSnapshot, ContextId, Status};
use std::collections::HashMap;

use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Layout};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::Terminal;

use crate::app::{App, ContextView};
use crate::kitty::KittyStore;
use crate::present::{Palette, WrapCache};
use crate::score::InlineScoreCache;
use crate::status::{legend_line, status_line};

/// Rows the band always takes: the separator/in-flight strip, one draft row,
/// and the status bar. A wrapped draft takes more, up to [`compose_rows_cap`]
/// — [`band_rows`] is the real height.
pub const BAND_ROWS: u16 = 3;

/// Rows the band takes at `width` right now: the strip, the draft's own rows
/// (capped at a third of the screen), and the status bar.
pub fn band_rows(app: &App, width: u16) -> u16 {
    if let Some(ref repl) = app.repl {
        let rows = repl.prompt_rows().clamp(1, compose_rows_cap(app).max(1));
        return BAND_ROWS.saturating_sub(1).saturating_add(u16::try_from(rows).unwrap_or(u16::MAX));
    }
    let draft = crate::compose::input_lines(app, width, &app.palette)
        .len()
        .clamp(1, compose_rows_cap(app).max(1));
    BAND_ROWS.saturating_sub(1).saturating_add(u16::try_from(draft).unwrap_or(u16::MAX))
}

/// The compose region's ceiling: a third of the screen.
pub fn third_of_screen(app: &App) -> u16 {
    (app.screen_rows / 3).max(1)
}

/// Whether the in-flight strip has a running entry or active turn to animate
/// — the event loop redraws on `inflight::PHASE_MILLIS` only while focused and active.
pub fn strip_animating(app: &App) -> bool {
    if !app.focused {
        return false;
    }
    if app.repl.as_ref().is_some_and(|r| r.running.is_some()) {
        return true;
    }
    if app.overlay.stage().is_some() && app.playing_track().is_some() {
        return true;
    }
    if app.current.is_some_and(|id| {
        app.turn_running(id) || app.info(id).is_some_and(|c| c.hud.judging_tool.is_some())
    }) {
        return true;
    }
    let Some(view) = app.current_view() else {
        return false;
    };
    crate::inflight::animating(&crate::inflight::entries(view.mirror.blocks().iter(), 0, &Default::default()))
}

/// `1756819331000` → `14:02:11`, in the terminal's own timezone.
///
/// The one place the wallclock is read; [`crate::present`] takes the result
/// as a string so it stays pure.
pub fn wallclock(millis: u64) -> String {
    match Local.timestamp_millis_opt(millis as i64) {
        chrono::LocalResult::Single(t) => t.format("%H:%M:%S").to_string(),
        // An unrepresentable stamp is a kernel bug, not something to invent a
        // time for.
        _ => "--:--:--".to_string(),
    }
}

/// Whether a block has finished.
///
/// `Waiting` is deliberately not settled: a gate's ask has stopped the block
/// but an answer still moves it, and the in-flight strip is where a held
/// call belongs until then.
pub fn is_settled(block: &BlockSnapshot) -> bool {
    matches!(block.status, Status::Done | Status::Error)
}

/// Whether a blank row goes above a block's divider (between speakers, not at the start).
pub fn speaker_gap(show_divider: bool, last_speaker: Option<&str>) -> bool {
    show_divider && last_speaker.is_some()
}

/// What one transcript block needs to render, resolved before the wrap cache
/// is borrowed mutably.
struct BlockPlan {
    speaker: String,
    stamp: String,
    show_divider: bool,
    gap: bool,
    collapsed: bool,
}

/// Whether a block stays out of the default conversation transcript.
///
/// Ordinary `BlockKind::Trace` blocks (rc lifecycle runs, drift diagnostics)
/// live in the Context Diagnostics view (`Ctrl+A t`). A typed diff authored as
/// a Trace — the workbench's `Role::Asset, ContentType::Diff` block — stays in
/// the transcript so it remains visible inline and `Ctrl+A v` can open it.
pub fn is_hidden_in_transcript(block: &BlockSnapshot) -> bool {
    block.kind == kaijutsu_types::BlockKind::Trace
        && block.content_type != kaijutsu_types::ContentType::Diff
}

/// Find a telemetry summary on a contiguous non-tool `Text` block sharing
/// `speaker`, so a `Thinking -> Text` run surfaces the reply's summary on the
/// run's single divider without overwriting the folded thinking stub.
fn run_text_summary<'a>(
    app: &App,
    info: Option<&kaijutsu_client::ContextInfo>,
    tail: &'a [BlockSnapshot],
    role: kaijutsu_types::Role,
    speaker: &str,
) -> Option<&'a str> {
    for next in tail {
        if next.status == Status::Draft || is_hidden_in_transcript(next) {
            continue;
        }
        if next.kind == kaijutsu_types::BlockKind::ToolCall
            || next.role != role
            || app.speaker_for(next, info) != speaker
        {
            break;
        }
        if next.kind == kaijutsu_types::BlockKind::Text
            && let Some(s) = next.summary.as_deref().filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

/// Every block of the current context that belongs in the transcript, with
/// its speaker, stamp, divider decision and fold resolved.
///
/// The draft is not one of them — it is the compose line. Neither is a block
/// the in-flight strip has taken (`inflight::takes_from_stream`): a block is
/// on screen once. A hidden block still moves the divider decision along, so
/// a call in the strip and its result still read as one unit when the pair
/// lands.
///
/// Each entry is the block's position in the current mirror: a frame plans
/// every block, so it copies none of their bodies.
fn transcript_plan(app: &App) -> Vec<(usize, BlockPlan)> {
    let Some(context_id) = app.current else {
        return Vec::new();
    };
    let Some(view) = app.views.get(&context_id) else {
        return Vec::new();
    };
    let info = app.info(context_id);
    let mut out: Vec<(usize, BlockPlan)> = Vec::new();
    let mut last_speaker: Option<(kaijutsu_types::Role, String)> = None;
    let mut last_block = None;
    let mut last_visible_pair_author = None;
    let blocks = view.mirror.blocks();
    for (idx, block) in blocks.iter().enumerate() {
        if block.status == Status::Draft {
            continue;
        }
        // RC lifecycle traces are operator-facing diagnostics, not chat: the
        // Context Diagnostics view (`Ctrl+A t`) renders them unfolded. Typed
        // workbench diffs and Errors stay inline (`is_hidden_in_transcript`).
        if is_hidden_in_transcript(block) {
            continue;
        }
        let speaker = app.speaker_for(block, info);
        let pair = crate::present::continues_pair(last_block, block);
        // Tool calls always keep their pair header so preceding reasoning or
        // text by the same model does not hide their command or gate verdict.
        let show_divider = !pair
            && (block.kind == kaijutsu_types::BlockKind::ToolCall
                || last_speaker
                    .as_ref()
                    .is_none_or(|(role, prev)| *role != block.role || prev != &speaker));
        // Decide the gap when the call becomes visible, so its result can
        // appear later without moving the divider.
        let continues_tool_run = block.kind == kaijutsu_types::BlockKind::ToolCall
            && block.role == kaijutsu_types::Role::Model
            && last_visible_pair_author == Some(block.author());
        let gap = !pair && !continues_tool_run
            && speaker_gap(show_divider, last_speaker.as_ref().map(|(_, s)| s.as_str()));
        last_speaker = Some((block.role, speaker.clone()));
        let previous = last_block.replace((block.id, block.kind));
        if crate::inflight::takes_from_stream(block) {
            continue;
        }
        // A result continues the run only if its paired call was also drawn.
        last_visible_pair_author = if pair {
            out.last().and_then(|(call_at, _)| {
                let call = &blocks[*call_at];
                (previous == Some((call.id, call.kind)) && call.role == kaijutsu_types::Role::Model)
                    .then(|| call.author())
            })
        } else {
            None
        };
        let meta = match block.kind {
            kaijutsu_types::BlockKind::ToolCall | kaijutsu_types::BlockKind::Text => {
                block.summary.as_deref().filter(|s| !s.is_empty())
            }
            kaijutsu_types::BlockKind::Thinking if show_divider => {
                run_text_summary(app, info, &blocks[idx + 1..], block.role, &speaker)
            }
            _ => None,
        };
        let chat_model = (block.role == kaijutsu_types::Role::Model)
            .then(|| app.model_for(info))
            .flatten();
        let clock = wallclock(block.created_at);
        let mut parts: Vec<&str> = Vec::with_capacity(3);
        if let Some(model) = chat_model {
            parts.push(model);
        }
        if let Some(meta) = meta {
            parts.push(meta);
        }
        parts.push(&clock);
        let stamp = parts.join(" · ");
        out.push((
            idx,
            BlockPlan {
                speaker,
                stamp,
                show_divider,
                gap,
                collapsed: view.is_collapsed(block),
            },
        ));
    }
    out
}

/// The block holding the line the scrolled view rests on, or `None` on the live tail.
/// Settles the view first so every act asking [`reader_target`] sees recent moves.
pub fn reader_block(app: &mut App, width: u16) -> Option<kaijutsu_types::BlockId> {
    app.scrolled()?;
    let index = row_index(app, width);
    let height = transcript_height(app, width);
    let scrolled = app.scrolled_mut()?;
    scrolled.settle(&index, height);
    scrolled.reader_block()
}

/// The block an act applies to: `kaijutsu_present::reader::target` over the
/// blocks the transcript draws, from the reader's block. A call or a held
/// result in the in-flight strip is not on screen, so it is not offered.
pub fn reader_target(
    app: &mut App,
    width: u16,
    fits: impl Fn(&crate::app::ContextView, &BlockSnapshot) -> bool,
) -> Option<kaijutsu_types::BlockId> {
    let reader = reader_block(app, width);
    let view = app.current_view()?;
    let plan = transcript_plan(app);
    let blocks = view.mirror.blocks();
    kaijutsu_present::reader::target(plan.iter().map(|(at, _)| &blocks[*at]), reader, |b| fits(view, b))
}

/// The block `Ctrl+O` acts on: the reader's block, or the nearest foldable block above it.
pub fn fold_target(app: &mut App, width: u16) -> Option<kaijutsu_types::BlockId> {
    reader_target(app, width, |view, block| {
        kaijutsu_present::fold::has_fold(block, view.is_collapsed(block))
    })
}

/// Open or close the fold [`fold_target`] names, on this viewer only — no
/// RPC. `Err` says why nothing changed, for the status line.
pub fn toggle_fold(app: &mut App, width: u16) -> Result<kaijutsu_types::BlockId, &'static str> {
    let context_id = app.current.ok_or("no context on screen")?;
    let target = fold_target(app, width).ok_or("nothing to fold: no reasoning, error or long result at or above the reader")?;
    let view = app.views.get_mut(&context_id).ok_or("no transcript here; Ctrl+A <digit> reattaches")?;
    let toggled = view.toggle_fold(target);
    assert!(toggled, "the fold target {target:?} came from this context's own mirror");
    Ok(target)
}

/// The performer the current context's blocks render under.
fn performer_of(app: &App) -> String {
    app.current
        .and_then(|id| app.info(id))
        .and_then(|c| c.performer.clone())
        .unwrap_or_else(|| crate::app::NO_PERFORMER.to_string())
}

/// The one row a context with no view draws.
///
/// A context this client is not watching renders nothing at all — no blocks,
/// no stream — and an empty area reads as an empty conversation. It is two
/// states, and the status row says which: a background hydrate is still in
/// flight (`run::hydrating_notice`), or the feed ended and a switch
/// reattaches (`run::apply_feed`). Either way the transcript is waiting.
///
/// `None` for a watched context, whose own blocks are the answer, and for no
/// context at all.
fn waiting_line(app: &App) -> Option<Line<'static>> {
    let id = app.current?;
    if app.views.contains_key(&id) {
        return None;
    }
    Some(Line::styled(
        format!("waiting for {}", app.label_for(id)),
        app.palette.status(),
    ))
}

/// What drawing a block reads and fills, borrowed apart from each other so a
/// block can stay borrowed from its view while the caches change.
struct Painter<'a> {
    views: &'a HashMap<ContextId, ContextView>,
    wrap: &'a mut WrapCache,
    scores: &'a mut InlineScoreCache,
    kitty: &'a mut KittyStore,
    palette: Palette,
}

/// Split `app` into the painter and the current context's blocks. `None` with
/// no current view.
fn painter(app: &mut App) -> Option<(Painter<'_>, &[BlockSnapshot])> {
    let current = app.current?;
    let App { views, wrap, inline_scores, kitty, palette, .. } = app;
    let blocks = views.get(&current)?.mirror.blocks();
    Some((Painter { views, wrap, scores: inline_scores, kitty, palette: *palette }, blocks))
}

/// Measure a block's row count without rasterizing or uploading Kitty images.
///
/// For settled uncollapsed ABC blocks when Kitty graphics are active, this hits
/// `app.inline_scores` (O(1) on repeat frames and keystrokes); otherwise it
/// uses the wrap cache.
fn measure_block_rows(
    paint: &mut Painter<'_>,
    block: &BlockSnapshot,
    item: &BlockPlan,
    performer: &str,
    width: u16,
) -> usize {
    let palette = paint.palette;
    let revision = crate::app::revision_in(paint.views, block);
    if !item.collapsed && paint.kitty.enabled && is_settled(block) {
        let ver = crate::present::block_version(block, revision, item.collapsed);
        if let Some(entry) = paint.scores.measure(block, ver, width, paint.kitty.cell_px, &palette) {
            return usize::from(item.show_divider) + entry.total_rows;
        }
    }
    let view = block_view(item, performer, block);
    let lineage = crate::app::lineage_in(paint.views, block);
    let view = crate::present::BlockView { lineage, revision, ..view };
    paint.wrap.lines(block, &view, width, &palette).len()
}

/// Render the visible slice `[skip .. skip + room)` of one block for the
/// transcript window, returning `(lines, score_truncated)`.
///
/// Only visible inline ABC systems are rasterized/uploaded to Kitty.
fn render_block_window_slice(
    paint: &mut Painter<'_>,
    block: &BlockSnapshot,
    item: &BlockPlan,
    performer: &str,
    width: u16,
    skip: usize,
    room: usize,
) -> (Vec<Line<'static>>, bool) {
    let palette = paint.palette;
    let view = block_view(item, performer, block);
    let revision = crate::app::revision_in(paint.views, block);
    let lineage = crate::app::lineage_in(paint.views, block);
    let view = crate::present::BlockView { lineage, revision, ..view };
    if !item.collapsed && paint.kitty.enabled && is_settled(block) {
        let ver = crate::present::block_version(block, view.revision, item.collapsed);
        let entry = paint
            .scores
            .measure(block, ver, width, paint.kitty.cell_px, &palette)
            .cloned();
        if let Some(entry) = entry {
            let mut out = Vec::with_capacity(room);
            let mut rem_skip = skip;
            let mut rem_take = room;
            if item.gap {
                if rem_skip == 0 && rem_take > 0 {
                    out.push(Line::default());
                    rem_take -= 1;
                } else {
                    rem_skip = rem_skip.saturating_sub(1);
                }
            }
            if item.show_divider {
                if rem_skip == 0 && rem_take > 0 {
                    let header = crate::present::divider_text(&view, width);
                    out.push(Line::from(ratatui::text::Span::styled(header, palette.divider())));
                    rem_take -= 1;
                } else {
                    rem_skip = rem_skip.saturating_sub(1);
                }
            }
            if rem_take > 0 {
                out.extend(entry.render_slice(width, rem_skip, rem_take, paint.kitty));
            }
            return (out, entry.truncated);
        }
    }
    // Copy only the rows the window shows: a block can be far taller than it.
    let gap = item.gap.then(Line::default);
    let drawn: Vec<Line<'static>> = gap
        .iter()
        .chain(paint.wrap.lines(block, &view, width, &palette))
        .skip(skip)
        .take(room)
        .cloned()
        .collect();
    (drawn, false)
}

/// Render one block's plain-text lines for copy-mode search and yank, matching
/// the exact row count of [`measure_block_rows`] without emitting `U+10EEEE`
/// placeholder glyphs or triggering Kitty uploads.
fn render_block_plain_lines(
    paint: &mut Painter<'_>,
    block: &BlockSnapshot,
    item: &BlockPlan,
    performer: &str,
    width: u16,
) -> Vec<Line<'static>> {
    let palette = paint.palette;
    let view = block_view(item, performer, block);
    let revision = crate::app::revision_in(paint.views, block);
    let lineage = crate::app::lineage_in(paint.views, block);
    let view = crate::present::BlockView { lineage, revision, ..view };
    if !item.collapsed && paint.kitty.enabled && is_settled(block) {
        let ver = crate::present::block_version(block, view.revision, item.collapsed);
        if let Some(entry) = paint.scores.measure(block, ver, width, paint.kitty.cell_px, &palette) {
            let mut lines = entry.render_plain_lines();
            if item.show_divider {
                let header = crate::present::divider_text(&view, width);
                lines.insert(0, Line::from(ratatui::text::Span::styled(header, palette.divider())));
            }
            return lines;
        }
    }
    paint.wrap.lines(block, &view, width, &palette).to_vec()
}

/// The transcript's visible rows: `height` rows of the current context's
/// blocks, wrapped at `width`, ending at the newest row while the view
/// follows the tail ([`crate::app::ContextView::transcript`]).
///
/// Two passes over the plan. The first counts each block's rows through the
/// wrap cache; the second renders only the blocks the window touches, so a
/// frame costs a screenful of work rather than a context's.
pub fn transcript_window(app: &mut App, width: u16, height: u16) -> Vec<Line<'static>> {
    if height == 0 {
        return Vec::new();
    }
    if let Some(placeholder) = waiting_line(app) {
        return vec![placeholder];
    }
    let Some(frame) = plan_rows(app, width) else {
        return Vec::new();
    };
    let PlannedRows { plan, rows, performer } = frame;
    let height = usize::from(height);
    let palette = app.palette;

    let index = crate::copy::RowIndex::new(rows.clone());
    let total = index.total();
    let last_top = total.saturating_sub(height);
    // Off the tail the top row is the reader's anchor, settled against this
    // frame's counts; on it, the newest rows.
    let start = match app.scrolled_mut() {
        Some(scrolled) => scrolled.settle(&index, height),
        None => last_top,
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(height.min(total));
    let mut row = 0usize;
    let mut edge = None;
    let Some((mut paint, blocks)) = painter(app) else {
        return Vec::new();
    };
    for ((at, item), entry) in plan.iter().zip(&rows) {
        let block = &blocks[*at];
        let block_rows = entry.rows;
        if row + block_rows <= start {
            row += block_rows;
            continue;
        }
        let skip = start.saturating_sub(row);
        let room = height - lines.len();
        let remaining_in_block = block_rows.saturating_sub(skip);
        let cropped = remaining_in_block > room;
        let (drawn, score_truncated) =
            render_block_window_slice(&mut paint, block, item, &performer, width, skip, room);
        if !drawn.is_empty() {
            let whole = !cropped && !item.collapsed && !score_truncated;
            edge = Some((block.id, whole.then(|| block.content.chars().count() as u64)));
        }
        lines.extend(drawn);
        row += block_rows;
        if lines.len() >= height {
            break;
        }
    }
    if let Some((block, shown)) = edge {
        record_edge(app, block, shown);
    }
    // Compose focus keeps the terminal cursor on the draft. Only copy mode
    // paints the reader's cursor, marked range, and search matches.
    if app.scroll_focus() == Some(crate::copy::Focus::Copy)
        && let Some(scrolled) = app.scrolled()
    {
        scrolled.decorate(start, &mut lines, &palette);
    }
    lines
}

/// Every planned block of the transcript with the rows it takes at `width`
/// — the first of `transcript_window`'s two passes, shared with the
/// whole-transcript render the scrolled view's search and yank read.
struct PlannedRows {
    plan: Vec<(usize, BlockPlan)>,
    /// Where each block sits: its leading rows (the blank row and the
    /// divider) and its rows in all. The anchor counts from the first
    /// content row, so a divider appearing above a block — which a block
    /// inserted above it, or a tool call settling out of the in-flight
    /// strip, can do — leaves the reader on the same text.
    rows: Vec<crate::copy::RowBlock>,
    performer: String,
}

/// `None` when the current context has nothing to draw.
fn plan_rows(app: &mut App, width: u16) -> Option<PlannedRows> {
    let plan = transcript_plan(app);
    if plan.is_empty() {
        return None;
    }
    let performer = performer_of(app);
    let mut rows: Vec<crate::copy::RowBlock> = Vec::with_capacity(plan.len());
    let (mut paint, blocks) = painter(app)?;
    for (at, item) in &plan {
        let block = &blocks[*at];
        let counted = measure_block_rows(&mut paint, block, item, &performer, width);
        // `render_block` puts the divider first when there is one, and the
        // gap row goes above that.
        let leading = usize::from(item.gap) + usize::from(item.show_divider);
        rows.push(crate::copy::RowBlock {
            block: block.id,
            leading: leading.min(usize::from(item.gap) + counted),
            rows: usize::from(item.gap) + counted,
        });
    }
    Some(PlannedRows { plan, rows, performer })
}

/// Where every block of the transcript sits at `width`, so a key path that
/// runs between frames can settle the scrolled view against the same counts
/// the next frame will use. Pass one of [`transcript_window`]'s two passes,
/// which the wrap cache makes cheap; no block is rendered.
pub fn row_index(app: &mut App, width: u16) -> crate::copy::RowIndex {
    match plan_rows(app, width) {
        Some(PlannedRows { rows, .. }) => crate::copy::RowIndex::new(rows),
        None => crate::copy::RowIndex::default(),
    }
}

/// The whole transcript, row for row as [`transcript_window`] draws it —
/// what the scrolled view searches and what a yank copies out. Rendering
/// every block is a keystroke's worth of work, not a frame's, so only `/`,
/// `n`, `N` and `y` ask for it.
pub fn transcript_all_lines(app: &mut App, width: u16) -> Vec<Line<'static>> {
    let Some(PlannedRows { plan, rows, performer }) = plan_rows(app, width) else {
        return Vec::new();
    };
    let mut out: Vec<Line<'static>> = Vec::with_capacity(rows.iter().map(|r| r.rows).sum());
    let Some((mut paint, blocks)) = painter(app) else {
        return Vec::new();
    };
    for (at, item) in &plan {
        let block = &blocks[*at];
        let mut block_lines = render_block_plain_lines(&mut paint, block, item, &performer, width);
        if item.gap {
            block_lines.insert(0, Line::default());
        }
        out.extend(block_lines);
    }
    debug_assert_eq!(
        out.len(),
        rows.iter().map(|r| r.rows).sum::<usize>(),
        "the row index and the rendered rows must agree"
    );
    out
}

/// The plain text of an inclusive range of transcript rows, newline-joined —
/// what `y` puts on the clipboard and in the vi registers.
pub fn transcript_rows_text(app: &mut App, width: u16, start: usize, end: usize) -> String {
    let lines = transcript_all_lines(app, width);
    if lines.is_empty() {
        return String::new();
    }
    let start = start.min(lines.len() - 1);
    let end = end.min(lines.len() - 1);
    lines[start..=end].iter().map(crate::copy::line_text).collect::<Vec<_>>().join("\n")
}

/// How a screen `height` rows tall is divided: the transcript's rows, the
/// overlay's, and the band's. The band takes what it needs from the bottom,
/// an overlay takes what is left of `overlay` rows, and the transcript has
/// the rest.
///
/// One answer for the frame and for the key path, so a page step and the
/// reader's own offset agree with what was drawn. An overlay opening while
/// the view is scrolled shortens the transcript, and a key measured against
/// the taller screen would overshoot.
fn split_rows(height: u16, band: u16, overlay: usize) -> (u16, u16, u16) {
    let band = band.min(height);
    let overlay = u16::try_from(overlay).unwrap_or(u16::MAX).min(height.saturating_sub(band));
    (height.saturating_sub(band).saturating_sub(overlay), overlay, band)
}

/// The rows the transcript area has at `width` right now — the screen less
/// the band and whatever overlay is open ([`split_rows`]). What the key path
/// sizes a page step and the scrolled view's own settle with.
pub fn transcript_height(app: &mut App, width: u16) -> usize {
    let band = band_rows(app, width);
    let overlay = overlay_lines(app, width).len();
    usize::from(split_rows(app.screen_rows, band, overlay).0).max(1)
}

/// The view a planned block renders through, lineage and revision left empty
/// for the caller to fill — they need `app` immutably, and the wrap cache is
/// a mutable borrow that cannot overlap it.
fn block_view<'a>(
    item: &'a BlockPlan,
    performer: &'a str,
    block: &'a BlockSnapshot,
) -> crate::present::BlockView<'a> {
    let tool = crate::app::tool_header(block);
    let performer = if block.role == kaijutsu_types::Role::Model && performer == crate::app::NO_PERFORMER {
        ""
    } else {
        performer
    };
    crate::present::BlockView {
        speaker: &item.speaker,
        performer,
        stamp: &item.stamp,
        show_divider: item.show_divider,
        tool,
        lineage: Vec::new(),
        revision: 0,
        collapsed: item.collapsed,
        local_ctx: Some(block.id.context_id),
    }
}

/// Record the player's edge of context: the ending block and drawn char count
/// (`None` when cropped or folded). Frames that draw no transcript rows leave it unchanged.
fn record_edge(app: &mut App, block: kaijutsu_types::BlockId, shown: Option<u64>) {
    let Some(context_id) = app.current else {
        return;
    };
    if let Some(view) = app.views.get_mut(&context_id) {
        view.shown_tail = Some((block, shown));
    }
}

/// One frame of the band: its rows, and where the terminal's cursor sits
/// among them as `(row, col)` indexed into `lines`. `None` while nothing is
/// being typed — the armed legend and every overlay that owns the keyboard
/// have no cursor, and the terminal hides it.
pub struct BandFrame {
    pub lines: Vec<Line<'static>>,
    pub cursor: Option<(u16, u16)>,
}

/// The band's rows alone — [`band_frame`] without the cursor. The frame
/// path wants the cursor with them, so this is the tests' way in.
#[cfg(test)]
fn band_lines(app: &mut App, width: u16, now_millis: u64, armed: bool) -> Vec<Line<'static>> {
    band_frame(app, width, now_millis, armed).lines
}

/// The band: the in-flight strip, a blank row, the draft (or the `:` bar, or
/// the armed prefix legend) and the status line.
pub fn band_frame(app: &mut App, width: u16, now_millis: u64, armed: bool) -> BandFrame {
    let palette = app.palette;
    if let Some(ref repl) = app.repl {
        let mut lines = Vec::new();
        lines.push(repl.render_separator(width, &palette));
        let cursor = if armed {
            lines.push(legend_line(width, &palette));
            None
        } else {
            let first = u16::try_from(lines.len()).unwrap_or(u16::MAX);
            let (prompt_lines, (row, col)) = repl.render_prompt(width, &palette);
            lines.extend(prompt_lines);
            (!overlay_holds_keys(app) && repl.running.is_none())
                .then_some((first.saturating_add(row), col))
        };
        lines.push(status_line(&app.status_model(now_millis), width, &palette));
        return BandFrame { lines, cursor };
    }
    let mut lines = Vec::new();

    // The separator / in-flight strip: one row, always, so the band never
    // resizes for a tool call coming or going — only the row's text changes.
    let strip = match app.current_view() {
        Some(view) => crate::inflight::entries(view.mirror.blocks().iter(), now_millis, &crate::inflight::ask_index(&app.open_asks)),
        None => Vec::new(),
    };
    let current_info = app.current_info();
    let kernel = match app.connection.as_ref() {
        Some(kaijutsu_client::ConnectionStatus::Connected { kernel_id, .. }) => Some(*kernel_id),
        _ => None,
    };
    let started = app.current.is_some_and(|id| app.turn_running(id));
    let listed = kernel.is_some() && current_info.is_some_and(|c| c.hud.turn_in_flight);
    let open_phase = if started || listed {
        app.current_view().and_then(|view| {
            view.mirror.blocks().iter().rev().find_map(|b| {
                if b.status != Status::Running {
                    return None;
                }
                match b.kind {
                    kaijutsu_types::BlockKind::Thinking => Some("thinking"),
                    kaijutsu_types::BlockKind::Text => Some("writing"),
                    _ => None,
                }
            })
        })
    } else {
        None
    };
    let streaming = started || open_phase.is_some();
    let route = current_info.and_then(|c| kaijutsu_present::context::model_route(
        &c.provider, &c.model, c.hud.model_effort.as_deref(),
    ));
    let strip_hud = crate::inflight::StripHud {
        hud: current_info.map(|c| &c.hud),
        kernel,
        performer: current_info.and_then(|c| c.performer.as_deref()),
        route: route.as_deref(),
        chat_model: app.model_for(current_info),
        open_phase,
        bg_running: current_info.map_or(0, |c| c.background_running_count),
        bg_oldest_age: current_info
            .and_then(|c| c.background_oldest_running_started_at)
            .map(|started| std::time::Duration::from_millis(now_millis.saturating_sub(started))),
        bg_failed_code: current_info
            .filter(|c| c.background_running_count == 0)
            .and_then(|c| c.background_last_exit_code)
            .filter(|&code| code != 0),
        now_millis,
    };
    lines.push(crate::inflight::strip_line_with_hud(
        &strip,
        width,
        &palette,
        crate::inflight::phase(now_millis),
        streaming,
        &strip_hud,
    ));

    // The draft wraps and takes up to a third of the screen. Past the cap it
    // shows the rows around the cursor, the way vim scrolls a long command
    // line.
    let mut input = crate::compose::input_lines(app, width, &palette);
    let (mut cursor_row, cursor_col) = app.compose.cursor_cell(width);
    let cap = compose_rows_cap(app);
    debug_assert_eq!(
        usize::from(band_rows(app, width)),
        input.len().min(cap.max(1)).max(1) + 2,
        "the band's counted height and its drawn rows must agree"
    );
    if input.len() > cap {
        let start = usize::from(cursor_row).saturating_sub(cap - 1).min(input.len() - cap);
        input = input[start..start + cap].to_vec();
        cursor_row = u16::try_from(usize::from(cursor_row) - start).unwrap_or(0);
    }

    let focus = app.scroll_focus();
    let copy = app.scrolled().filter(|_| focus == Some(crate::copy::Focus::Copy));
    // While `Ctrl+A` is pending the legend takes the compose row rather than
    // covering the status line's seat digits.
    let cursor = if armed {
        lines.push(legend_line(width, &palette));
        None
    } else {
        // The terminal's own cursor, on the draft's vi cursor: the row is
        // the compose region's first line plus the draft row it is on. An
        // overlay that owns the keyboard hides it — the keys go there, not
        // to the draft.
        let first = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        lines.extend(input);
        (!overlay_holds_keys(app) && copy.is_none())
            .then_some((first.saturating_add(cursor_row), cursor_col))
    };
    lines.push(match copy {
        Some(view) => view.hint_line(width, &palette),
        None => {
            // Keep compose status and notices while the transcript is held.
            let model = app.status_model(now_millis);
            let held = "held · ";
            let label_width = held.chars().count() as u16;
            if focus == Some(crate::copy::Focus::Compose) && model.notice.is_none() && width >= 40 {
                let mut line = status_line(&model, width - label_width, &palette);
                line.spans.insert(0, ratatui::text::Span::styled(held, palette.status_bar()));
                line
            } else {
                status_line(&model, width, &palette)
            }
        }
    });
    BandFrame { lines, cursor }
}

/// Whether an overlay owns the keyboard. The picker, an armed ask card and
/// the ledger take every key while they are up, so the draft shows no
/// cursor; a disarmed ask card leaves the keys, and the cursor, to the
/// draft.
fn overlay_holds_keys(app: &App) -> bool {
    app.overlay.picker().is_some() || app.overlay.boards().is_some() || app.overlay.stage().is_some() || app.overlay.diagnostics().is_some() || app.ask_card_armed() || app.overlay.ledger().is_some()
}

/// The overlay's rows: an ask card, the ledger view, or the `:kj ` completion
/// popup, whichever is open, and empty when none is. One overlay at a time,
/// drawn between the transcript and the band. The context browser
/// (`app.picker`) and board browser (`app.boards`) render full-screen.
pub fn overlay_lines(app: &mut App, width: u16) -> Vec<Line<'static>> {
    if let Some(lines) = crate::asks::active_view_lines(app, width) {
        return lines;
    }
    if let Some(completion) = app.completion.as_ref() {
        return crate::completion::popup_lines(completion, width, &app.palette);
    }
    Vec::new()
}

/// Draw the full-screen context browser (`Ctrl+A "` / `Ctrl+A w`).
pub fn draw_picker<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &App,
    armed: bool,
) -> Result<(), B::Error> {
    let Some(picker) = app.overlay.picker() else {
        return Ok(());
    };
    let detail = picker.selected_context().and_then(|id| app.info(id));
    let palette = app.palette;
    let current = app.current;
    let notice = app.notice();
    terminal.draw(|frame| {
        crate::picker::draw_fullscreen(frame, picker, current, detail, notice, armed, &palette);
    })?;
    Ok(())
}

/// Draw the full-screen approval ledger browser (`Ctrl+A l`).
pub fn draw_ledger<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &App,
    armed: bool,
) -> Result<(), B::Error> {
    if app.overlay.ledger().is_none() {
        return Ok(());
    }
    terminal.draw(|frame| {
        crate::asks::draw_fullscreen(frame, app, armed);
    })?;
    Ok(())
}

/// Draw the full-screen message board browser (`Ctrl+A b`).
pub fn draw_boards<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &App,
    armed: bool,
) -> Result<(), B::Error> {
    let Some(boards) = app.overlay.boards() else {
        return Ok(());
    };
    let palette = app.palette;
    let notice = app.notice();
    terminal.draw(|frame| {
        crate::boards::draw_fullscreen(frame, boards, notice, armed, &palette);
    })?;
    Ok(())
}

/// Draw the full-screen Context Diagnostics / trace log (`Ctrl+A t`).
pub fn draw_diagnostics<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    armed: bool,
) -> Result<(), B::Error> {
    let palette = app.palette;
    let notice: Option<String> = app.notice().map(str::to_string);
    let now_millis = kaijutsu_types::now_millis();
    let App { overlay, contexts, views, current, .. } = app;
    let current_id = *current;
    let info = current_id.and_then(|id| contexts.iter().find(|c| c.id == id));
    let blocks: &[BlockSnapshot] = current_id
        .and_then(|id| views.get(&id))
        .map(|view| view.mirror.blocks())
        .unwrap_or(&[]);
    let Some(model) = overlay.diagnostics_mut() else {
        return Ok(());
    };
    terminal.draw(|frame| {
        crate::diagnostics::draw_fullscreen(
            frame,
            model,
            info,
            current_id,
            blocks,
            now_millis,
            notice.as_deref(),
            armed,
            &palette,
        );
    })?;
    Ok(())
}

/// One frame of the owned screen: the transcript on top, the band at the
/// bottom, and an overlay between them while one is open.
///
/// Every region keeps its tail when the screen is too short for it: the
/// status line is the last row, an overlay's key-hints line is the last row
/// it has, and the transcript shows its newest lines. Showing everything but
/// the way to answer is the bug that cropping from the front closes.
/// A pre-built conversation frame ready to paint inside `BeginSynchronizedUpdate`.
pub struct PreparedScreen {
    transcript: Vec<Line<'static>>,
    overlay: Vec<Line<'static>>,
    overlay_rows: u16,
    band: BandFrame,
    band_rows: u16,
}

/// Build the conversation frame (wrapping, engraving, and Kitty rasterization)
/// without touching the terminal. Callers can run this before taking `TermLock`
/// or entering `?2026` synchronized update.
pub fn prepare_screen(
    app: &mut App,
    width: u16,
    height: u16,
    now_millis: u64,
    armed: bool,
) -> PreparedScreen {
    let overlay = overlay_lines(app, width);
    let (transcript_rows, overlay_rows, _) = split_rows(height, band_rows(app, width), overlay.len());
    // The transcript is rendered first: it is what settles the scrolled
    // view, and the band's status row reads the settled position. Built the
    // other way round, the readout showed the frame before.
    let transcript = if let Some(ref repl) = app.repl {
        repl.render_transcript(width, transcript_rows, now_millis, &app.palette)
    } else {
        transcript_window(app, width, transcript_rows)
    };
    let band = band_frame(app, width, now_millis, armed);
    let band_rows = u16::try_from(band.lines.len()).unwrap_or(u16::MAX).min(height);
    PreparedScreen {
        transcript,
        overlay,
        overlay_rows,
        band,
        band_rows,
    }
}

/// Paint a [`PreparedScreen`] onto `terminal`.
pub fn draw_prepared_screen<B: Backend>(
    terminal: &mut Terminal<B>,
    prepared: PreparedScreen,
) -> Result<(), B::Error> {
    draw_screen_prepared(
        terminal,
        prepared.transcript,
        prepared.overlay,
        prepared.overlay_rows,
        prepared.band,
        prepared.band_rows,
    )
}

/// Draw one frame of the conversation screen (test convenience wrapper).
pub fn draw_screen<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    now_millis: u64,
    armed: bool,
) -> Result<(), B::Error> {
    let size = terminal.size()?;
    let prepared = prepare_screen(app, size.width, size.height, now_millis, armed);
    draw_prepared_screen(terminal, prepared)
}

fn draw_screen_prepared<B: Backend>(
    terminal: &mut Terminal<B>,
    transcript: Vec<Line<'static>>,
    overlay: Vec<Line<'static>>,
    overlay_rows: u16,
    band: BandFrame,
    band_rows: u16,
) -> Result<(), B::Error> {
    terminal.draw(|frame| {
        let area = frame.area();
        let [transcript_area, overlay_area, band_area] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(overlay_rows),
            Constraint::Length(band_rows),
        ])
        .areas(area);

        if transcript_area.height > 0 && !transcript.is_empty() {
            frame.render_widget(Paragraph::new(transcript), transcript_area);
        }
        if overlay_area.height > 0 {
            let start = overlay.len().saturating_sub(usize::from(overlay_area.height));
            frame.render_widget(Paragraph::new(overlay[start..].to_vec()), overlay_area);
        }
        if band_area.height > 0 {
            let start = band.lines.len().saturating_sub(usize::from(band_area.height));
            frame.render_widget(Paragraph::new(band.lines[start..].to_vec()), band_area);
            // A cursor on a row the crop dropped stays hidden with the row.
            if let Some((row, col)) = band.cursor
                && let Some(y) = usize::from(row).checked_sub(start)
            {
                let y = u16::try_from(y).unwrap_or(u16::MAX);
                frame.set_cursor_position((band_area.x + col, band_area.y + y));
            }
        }
    })?;
    Ok(())
}

/// One full-screen surface — the editor, the diff viewer — drawn
/// over the whole owned screen. `cursor` places the terminal's cursor;
/// `None` hides it, which is what a surface with no insertion point wants.
pub fn draw_surface<B: Backend>(
    terminal: &mut Terminal<B>,
    lines: Vec<Line<'static>>,
    cursor: Option<(u16, u16)>,
) -> Result<(), B::Error> {
    terminal.draw(|frame| {
        let area = frame.area();
        frame.render_widget(Paragraph::new(lines), area);
        if let Some(position) = cursor {
            frame.set_cursor_position(position);
        }
    })?;
    Ok(())
}

/// The most rows the compose region may take: [`third_of_screen`].
pub fn compose_rows_cap(app: &App) -> usize {
    usize::from(third_of_screen(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ContextView;
    use kaijutsu_client::{ContextInfo, ContextMirror};
    use kaijutsu_types::{
        BlockId, BlockKind, BlockSnapshotBuilder, ContextId, PrincipalId, Role,
    };
    use ratatui::backend::TestBackend;

    fn ctx(id: ContextId, label: &str) -> ContextInfo {
        ContextInfo {
            id,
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
            promoted_at: Some(1_000),
            pinned_slot: None,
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
            cwd: None,
            last_call_at: Some(0),
            cache_read_tokens: Some(910),
            cache_write_tokens: None,
            cache_ttl_secs: Some(300),
            input_tokens: Some(1_000),
            cost: None,
            side_costs: Vec::new(),
            performer: Some("coder".to_string()),
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: Default::default(),
        }
    }

    fn block(
        context: ContextId,
        seq: u64,
        kind: BlockKind,
        role: Role,
        status: Status,
        content: &str,
    ) -> BlockSnapshot {
        BlockSnapshotBuilder::new(BlockId::new(context, PrincipalId::new(), seq), kind)
            .role(role)
            .status(status)
            .content(content)
            .build()
    }

    /// Two settled blocks, a status line and a 24-row screen.
    fn fixture() -> (App, ContextId) {
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.set_contexts(vec![ctx(id, "kaijutsu")]);
        let mut mirror = ContextMirror::new(id);
        mirror
            .apply_snapshot(
                vec![
                    block(id, 1, BlockKind::Text, Role::User, Status::Done, "and getattr?"),
                    block(
                        id,
                        2,
                        BlockKind::Text,
                        Role::Model,
                        Status::Done,
                        "rename and getattr share the cause.",
                    ),
                ],
                1,
            )
            .expect("snapshot applies");
        app.views.insert(id, ContextView::new(mirror));
        app.switch_to(id);
        (app, id)
    }

    /// Replace the current context's blocks, the way a rehydrate does:
    /// the mirror is new, the view — and with it the reader's place in the
    /// transcript — is the one the context already had.
    fn snapshot(app: &mut App, id: ContextId, blocks: Vec<BlockSnapshot>) {
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(blocks, 1).expect("snapshot applies");
        match app.views.get_mut(&id) {
            Some(view) => {
                view.mirror = mirror;
                view.auto_fold();
            }
            None => {
                app.views.insert(id, ContextView::new(mirror));
            }
        }
        app.switch_to(id);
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

    fn text_of(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn feed(app: &mut App, id: ContextId, version: u64, change: kaijutsu_client::ContextChange) {
        let delivery = kaijutsu_client::ContextDelivery {
            context_id: id,
            events: vec![kaijutsu_client::context_feed::VersionedChange { version, change }],
            version,
        };
        app.views.get_mut(&id).expect("a view").mirror.receive(delivery).expect("delivery applies");
    }

    /// The cache key covers both hops the provenance line reads.
    #[test]
    fn a_change_to_a_grandparent_moves_an_error_blocks_revision() {
        let (mut app, id) = fixture();
        let call = block(id, 3, BlockKind::ToolCall, Role::Model, Status::Done, "{}");
        let mut result = block(id, 4, BlockKind::ToolResult, Role::Tool, Status::Error, "");
        result.parent_id = Some(call.id);
        let mut error = block(id, 5, BlockKind::Error, Role::System, Status::Done, "failed");
        error.parent_id = Some(result.id);
        snapshot(&mut app, id, vec![call.clone(), result, error.clone()]);
        let before = app.revision_for(&error);
        feed(&mut app, id, 2, kaijutsu_client::ContextChange::TextReplaced {
            block_id: call.id,
            content: "[]".into(),
        });
        assert_ne!(app.revision_for(&error), before);
    }

    /// A replacement of the same length still redraws the block.
    #[test]
    fn a_same_length_replacement_redraws_the_block() {
        let (mut app, id) = fixture();
        let target = app.views[&id].mirror.blocks()[1].id;
        let drawn = text_of(&transcript_window(&mut app, 80, 20)).join("\n");
        assert!(drawn.contains("rename and getattr share the cause."), "{drawn}");

        feed(&mut app, id, 2, kaijutsu_client::ContextChange::TextReplaced {
            block_id: target,
            content: "rename and getattr share the CAUSE.".into(),
        });
        let drawn = text_of(&transcript_window(&mut app, 80, 20)).join("\n");
        assert!(drawn.contains("share the CAUSE."), "stale wrap: {drawn}");
    }

    /// Stderr, which arrives as metadata, redraws the same way.
    #[test]
    fn a_same_length_stderr_change_redraws_the_block() {
        let (mut app, id) = fixture();
        let mut result = block(id, 3, BlockKind::ToolResult, Role::Tool, Status::Done, "out");
        result.stderr = Some("first".into());
        let target = result.id;
        snapshot(&mut app, id, vec![result.clone()]);
        let drawn = text_of(&transcript_window(&mut app, 80, 20)).join("\n");
        assert!(drawn.contains("first"), "{drawn}");

        let metadata = kaijutsu_types::BlockMetadata {
            exit_code: result.exit_code,
            is_error: result.is_error,
            content_type: result.content_type,
            ephemeral: result.ephemeral,
            tool_use_id: result.tool_use_id.clone(),
            stderr: Some("other".into()),
            task_status: result.task_status,
            summary: result.summary.clone(),
        };
        feed(&mut app, id, 2, kaijutsu_client::ContextChange::MetadataChanged {
            block_id: target,
            metadata: Box::new(metadata),
        });
        let drawn = text_of(&transcript_window(&mut app, 80, 20)).join("\n");
        assert!(drawn.contains("other"), "stale wrap: {drawn}");
    }

    /// The whole transcript at `width`, as plain text: a window taller than
    /// any fixture crops nothing.
    fn transcript_text(app: &mut App, width: u16) -> Vec<String> {
        text_of(&transcript_window(app, width, u16::MAX))
    }

    fn band_text(app: &mut App, width: u16) -> Vec<String> {
        text_of(&band_lines(app, width, 0, false))
    }

    #[test]
    fn active_route_turn_completion_supersedes_the_attach_snapshot() {
        let (mut app, id) = fixture();
        app.connection = Some(kaijutsu_client::ConnectionStatus::Connected {
            kernel_id: kaijutsu_types::KernelId::new(), context_id: Some(id), since_ms: 0,
        });
        app.contexts[0].hud.turn_in_flight = true;
        assert!(band_text(&mut app, 100)[0].contains("turn active"));
        assert!(app.mark_turn_ended(id), "an attach without a start still needs a redraw");
        assert!(!band_text(&mut app, 100)[0].contains("turn active"));
    }

    #[test]
    fn active_route_attach_uses_the_open_reasoning_block() {
        let (mut app, id) = fixture();
        app.connection = Some(kaijutsu_client::ConnectionStatus::Connected {
            kernel_id: kaijutsu_types::KernelId::new(), context_id: Some(id), since_ms: 0,
        });
        app.contexts[0].hud.turn_in_flight = true;
        snapshot(&mut app, id, vec![reasoning(id, 1, Status::Running, 1)]);
        assert!(band_text(&mut app, 100)[0].contains("thinking"));
        app.forget_turn_liveness();
        assert!(!band_text(&mut app, 100)[0].contains("thinking"));
    }

    #[test]
    fn active_route_strip_tracks_kernel_and_performer_without_displacing_a_call() {
        let (mut app, id) = fixture();
        let kernel = kaijutsu_types::KernelId::new();
        app.connection = Some(kaijutsu_client::ConnectionStatus::Connected {
            kernel_id: kernel, context_id: Some(id), since_ms: 0,
        });
        let info = &mut app.contexts[0];
        info.provider = "gateway".into();
        info.model = "org/model".into();
        info.performer = Some("astra".into());
        info.hud.model_effort = Some("medium".into());
        let strip = &band_text(&mut app, 100)[0];
        assert!(strip.contains(&format!("kernel {}", kernel.short())), "{strip}");
        assert!(strip.contains("astra · gateway/org/model (medium)"), "{strip}");
        assert!(band_text(&mut app, 14)[0].ends_with(" model ─"));
        app.contexts[0].hud.turn_in_flight = true;
        assert!(band_text(&mut app, 100)[0].contains("turn active"));
        app.connection = None;
        assert!(!band_text(&mut app, 100)[0].contains(&kernel.short()));
        assert!(!band_text(&mut app, 100)[0].contains("turn active"));
        snapshot(&mut app, id, vec![
            BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 1), BlockKind::ToolCall)
                .status(Status::Running).tool_name("shell").build(),
        ]);
        let narrow = &band_text(&mut app, 24)[0];
        assert!(narrow.contains("shell"), "{narrow}");
        assert_eq!(crate::width::display_width(narrow), 24);
    }

    /// Regression bound for warm frame cost over 5,000 blocks: the plan pass is
    /// O(blocks) using the wrap cache, while rendering only draws one screenful.
    #[test]
    fn a_warm_frame_over_five_thousand_blocks_costs_a_screenful_not_a_context() {
        let (mut app, id) = fixture();
        let blocks: Vec<BlockSnapshot> = (0..5_000)
            .map(|n| {
                block(
                    id,
                    n + 1,
                    BlockKind::Text,
                    if n % 2 == 0 { Role::User } else { Role::Model },
                    Status::Done,
                    &format!("block {n} body text that wraps at eighty columns once or twice over"),
                )
            })
            .collect();
        snapshot(&mut app, id, blocks);
        app.screen_rows = 40;

        // The first frame wraps every block; the warm frames that follow are
        // what a stream of appends actually costs.
        let _ = transcript_window(&mut app, 80, 40);
        let start = std::time::Instant::now();
        for _ in 0..10 {
            let _ = transcript_window(&mut app, 80, 40);
        }
        let per_frame = start.elapsed() / 10;
        assert!(
            per_frame < std::time::Duration::from_millis(50),
            "a warm 5,000-block frame took {per_frame:?}; the plan pass is wrapping again"
        );
        eprintln!("warm frame over 5,000 blocks: {per_frame:?}");
    }

    /// A context this client is not watching has no blocks to draw, so it
    /// draws one line saying so rather than an empty area that reads as an
    /// empty conversation. It is the state a switch to a context still being
    /// hydrated reaches (`run::switch_seat`), and the state a feed that
    /// ended leaves behind (`run::apply_feed`, `FeedEvent::Terminated`).
    #[test]
    fn a_context_with_no_view_draws_one_waiting_row() {
        let (mut app, watched) = fixture();
        let mut info = app.contexts.first().cloned().unwrap_or_else(|| {
            panic!("the fixture seats its context");
        });
        info.id = ContextId::new();
        info.label = "hotseat".to_string();
        let unwatched = info.id;
        app.set_contexts(vec![info]);
        app.switch_to(unwatched);

        assert_eq!(
            transcript_text(&mut app, 80),
            vec!["waiting for hotseat".to_string()],
            "the area says what it is waiting for"
        );

        // A watched context answers with its own blocks, never this row.
        app.switch_to(watched);
        let rows = transcript_text(&mut app, 80);
        assert!(!rows.is_empty(), "the fixture has blocks");
        assert!(
            !rows.iter().any(|r| r.contains("waiting for")),
            "a watched context never draws the waiting row: {rows:?}"
        );
    }

    /// The transcript is the whole context, redrawn every frame: a block
    /// does not leave it, and a second frame renders the same rows.
    #[test]
    fn the_transcript_holds_every_block_on_every_frame() {
        let (mut app, _) = fixture();
        let first = transcript_text(&mut app, 80);
        assert_eq!(first.len(), 5, "divider, text, blank, divider, text: {first:?}");
        assert_eq!(transcript_text(&mut app, 80), first, "the same frame twice");
    }

    /// `BlockKind::Trace` blocks are operator diagnostics: the conversation
    /// transcript hides them (Diagnostics renders them), while a `BlockKind::Error`
    /// stays inline and normal blocks are untouched. The trace is still in the
    /// mirror for the Diagnostics view.
    #[test]
    fn the_default_transcript_hides_traces_but_keeps_errors_and_normal_blocks() {
        let (mut app, id) = fixture();
        let trace = block(
            id,
            1,
            BlockKind::Trace,
            Role::System,
            Status::Done,
            "* S10-binding.kai [ ok ]\nunfolded-trace-body",
        );
        let error = block(
            id,
            2,
            BlockKind::Error,
            Role::System,
            Status::Error,
            "rc S40-cache.kai exit 1: failed body",
        );
        snapshot(
            &mut app,
            id,
            vec![
                block(id, 3, BlockKind::Text, Role::User, Status::Done, "hello there"),
                trace.clone(),
                error.clone(),
                block(id, 4, BlockKind::Text, Role::Model, Status::Done, "the answer"),
            ],
        );
        let rows = transcript_text(&mut app, 80);
        let all = rows.join("\n");
        assert!(!all.contains("S10-binding.kai"), "trace block hid from chat: {all}");
        assert!(!all.contains("unfolded-trace-body"), "trace body hid from chat: {all}");
        assert!(all.contains("hello there"), "normal user block kept: {all}");
        assert!(all.contains("the answer"), "normal model block kept: {all}");
        assert!(all.contains('✗'), "error stays inline: {all}");
        assert!(
            app.views[&id].mirror.blocks().iter().any(|b| b.kind == BlockKind::Trace && b.id == trace.id),
            "the trace stays stored for the Diagnostics view"
        );
        assert!(
            !text_of(&transcript_all_lines(&mut app, 80)).iter().any(|r| r.contains("unfolded-trace-body")),
            "search/yank see the same transcript"
        );
    }

    /// A workbench diff is authored as `Role::Asset, BlockKind::Trace,
    /// ContentType::Diff`: it stays in the transcript so `Ctrl+A v` can find
    /// and open it, while ordinary rc traces stay hidden.
    #[test]
    fn a_typed_diff_trace_stays_in_the_transcript_for_ctrl_a_v() {
        let (mut app, id) = fixture();
        let diff_text = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let mut diff = block(id, 1, BlockKind::Trace, Role::Asset, Status::Done, diff_text);
        diff.content_type = kaijutsu_types::ContentType::Diff;
        let rc_trace = block(id, 2, BlockKind::Trace, Role::System, Status::Done, "rc hidden");
        snapshot(&mut app, id, vec![diff.clone(), rc_trace]);
        let all = transcript_text(&mut app, 80).join("\n");
        assert!(all.contains("+new"), "typed diff trace stays visible inline: {all}");
        assert!(!all.contains("rc hidden"), "ordinary trace still hidden: {all}");
        let target = reader_target(&mut app, 80, |_, b| {
            kaijutsu_present::diff::openable_diff(b.kind, b.content_type, &b.content).is_some()
        });
        assert_eq!(target, Some(diff.id), "Ctrl+A v's reader_target finds the diff trace");
    }

    /// A hidden `System` trace between a model `Thinking` block and its
    /// summarized `Text` answer must not break the divider summary lookahead.
    #[test]
    fn a_hidden_trace_between_thinking_and_text_keeps_the_summary_lookahead() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 1, Status::Done, 3);
        let trace = block(id, 2, BlockKind::Trace, Role::System, Status::Done, "* S40-cache.kai [ ok ]\nloaded");
        let mut answer = block(id, 3, BlockKind::Text, Role::Model, Status::Done, "All set.");
        answer.summary = Some("🌊 · 31.4t/s · H ▂▃▅".to_string());
        snapshot(&mut app, id, vec![thinking, trace, answer]);
        let drawn = text_of(&transcript_all_lines(&mut app, 96));
        assert!(
            drawn[0].starts_with("─ coder ─")
                && drawn[0].contains("deepseek-v4 · 🌊 · 31.4t/s · H ▂▃▅ · "),
            "hidden trace must not stop the Thinking->Text summary lookahead: {drawn:?}"
        );
        assert!(!drawn.iter().any(|r| r.contains("S40-cache.kai")), "{drawn:?}");
    }

    /// A run of blocks by one speaker carries one divider.
    #[test]
    fn a_run_by_one_speaker_repeats_no_divider() {
        let id = ContextId::new();
        let mut app = App::new("ann");
        app.set_contexts(vec![ctx(id, "kaijutsu")]);
        snapshot(
            &mut app,
            id,
            vec![
                block(id, 1, BlockKind::Thinking, Role::Model, Status::Done, "hmm"),
                block(id, 2, BlockKind::Text, Role::Model, Status::Done, "ok"),
            ],
        );
        let rows = transcript_text(&mut app, 80);
        assert_eq!(
            rows.iter().filter(|r| r.starts_with('─')).count(),
            1,
            "one divider for one speaker: {rows:?}"
        );
    }

    /// A streaming block is in the transcript like any other, and its newest
    /// text is what a following view shows.
    #[test]
    fn a_streaming_block_is_in_the_transcript() {
        let (mut app, id) = fixture();
        snapshot(
            &mut app,
            id,
            vec![block(id, 3, BlockKind::Text, Role::Model, Status::Running, "still going")],
        );
        let text = transcript_text(&mut app, 80);
        assert!(text.iter().any(|l| l.contains("still going")), "got {text:?}");
    }

    /// Narrowing the width invalidates cached wraps and increases row count.
    #[test]
    fn a_narrower_width_rewraps_the_transcript() {
        let (mut app, id) = fixture();
        let long = "wrapme ".repeat(20);
        snapshot(
            &mut app,
            id,
            vec![block(id, 3, BlockKind::Text, Role::Model, Status::Done, &long)],
        );
        let wide = transcript_text(&mut app, 80).len();
        let narrow = transcript_text(&mut app, 40).len();
        assert!(narrow > wide, "40 columns takes more rows than 80: {narrow} vs {wide}");
        assert_eq!(transcript_text(&mut app, 80).len(), wide, "and back again");
    }

    /// Following shows the newest rows; scrolling off the tail holds the view while streaming.
    #[test]
    fn the_view_follows_the_tail_until_it_is_scrolled() {
        let (mut app, id) = fixture();
        let body = (0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        snapshot(
            &mut app,
            id,
            vec![block(id, 9, BlockKind::Text, Role::Model, Status::Running, &body)],
        );
        let tail = text_of(&transcript_window(&mut app, 80, 5));
        assert_eq!(tail.len(), 5);
        assert_eq!(tail.last().map(String::as_str), Some("line 59"), "the tail: {tail:?}");

        let mut scrolled = crate::copy::Scrolled::entering(5);
        scrolled.scroll(-4);
        assert!(app.set_scrolled(scrolled), "the fixture context is watched");
        let window = text_of(&transcript_window(&mut app, 80, 5));
        assert_eq!(window.last().map(String::as_str), Some("line 55"), "got {window:?}");

        // The block streams on; the anchored view does not move.
        let body = (0..70).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        snapshot(
            &mut app,
            id,
            vec![block(id, 9, BlockKind::Text, Role::Model, Status::Running, &body)],
        );
        let held = text_of(&transcript_window(&mut app, 80, 5));
        assert_eq!(held, window, "the anchor held the view still: {held:?}");
    }

    /// The text on the reader's own line: the one row `decorate` painted in
    /// reverse, since the terminal's cursor is hidden while scrolled.
    fn reader_line(window: &[Line<'static>]) -> String {
        let painted: Vec<&Line<'static>> = window
            .iter()
            .filter(|l| {
                l.spans
                    .iter()
                    .any(|s| s.style.add_modifier.contains(ratatui::style::Modifier::REVERSED))
            })
            .collect();
        assert_eq!(painted.len(), 1, "exactly one row is the reader's: {:?}", text_of(window));
        crate::copy::line_text(painted[0])
    }

    /// A block arriving above the anchored one by a different speaker gives
    /// that block a divider and a blank row, moving every one of its rows
    /// down two. The anchor counts from the block's first *content* row, so
    /// the reader keeps the same text — a row index would have slid.
    #[test]
    fn a_divider_arriving_above_the_anchor_leaves_the_reader_on_the_same_text() {
        let (mut app, id) = fixture();
        let body = |tag: &str| (0..30).map(|n| format!("{tag}-{n}")).collect::<Vec<_>>().join("\n");
        let m0 = block(id, 1, BlockKind::Text, Role::Model, Status::Done, &body("m0"));
        let m1 = block(id, 2, BlockKind::Text, Role::Model, Status::Done, &body("m1"));
        let interjection = block(id, 3, BlockKind::Text, Role::User, Status::Done, "wait");

        // Two model blocks in a row: the second carries no divider.
        snapshot(&mut app, id, vec![m0.clone(), m1.clone()]);
        let mut scrolled = crate::copy::Scrolled::entering(10);
        scrolled.scroll(-20);
        assert!(app.set_scrolled(scrolled), "the fixture context is watched");
        let before = reader_line(&transcript_window(&mut app, 80, 10));
        assert!(before.starts_with("m1-"), "the reader is inside the second block: {before:?}");

        // A different speaker lands between them: the second block gains a
        // blank row and a divider.
        snapshot(&mut app, id, vec![m0, interjection, m1]);
        let after = reader_line(&transcript_window(&mut app, 80, 10));
        assert_eq!(after, before, "the reader's own text moved");
    }

    /// The very first frame off the tail already says where the reader is.
    /// The band's status row carries the readout and the transcript is what
    /// settles the view, so the transcript is rendered first; built the
    /// other way round the first frame read `line 0/0`.
    #[test]
    fn the_first_frame_off_the_tail_reads_the_position() {
        let (mut app, id) = fixture();
        app.screen_rows = 12;
        let body = (0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        snapshot(
            &mut app,
            id,
            vec![block(id, 9, BlockKind::Text, Role::Model, Status::Done, &body)],
        );
        // Entered but never settled — what `Ctrl+A [` leaves for the frame.
        assert!(app.set_scrolled(crate::copy::Scrolled::entering(8)), "the fixture context is watched");

        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");
        draw_screen(&mut terminal, &mut app, 0, false).expect("draw");
        let status = rows(&terminal).last().expect("a status row").clone();
        let at = status.find("line ").unwrap_or_else(|| panic!("no readout: {status:?}")) + 5;
        let figure = status[at..].split_whitespace().next().expect("a figure");
        let (n, m) = figure.split_once('/').unwrap_or_else(|| panic!("not N/M: {figure:?}"));
        let (n, m): (usize, usize) = (n.parse().expect("N"), m.parse().expect("M"));
        assert!(n >= 1 && m >= 1, "the first frame read {n}/{m}");
        assert_eq!(m, 61, "sixty body rows under the block's divider");
        assert_eq!(n, 61, "entered on the newest row");
    }

    /// The reader's line is painted, since the terminal's own cursor is
    /// hidden while the view is off the tail.
    #[test]
    fn the_scrolled_view_paints_the_readers_line() {
        let (mut app, id) = fixture();
        let body = (0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        snapshot(
            &mut app,
            id,
            vec![block(id, 9, BlockKind::Text, Role::Model, Status::Running, &body)],
        );
        assert!(app.set_scrolled(crate::copy::Scrolled::entering(5)), "the fixture context is watched");
        let window = transcript_window(&mut app, 80, 5);
        let reversed: Vec<usize> = window
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.spans
                    .iter()
                    .any(|s| s.style.add_modifier.contains(ratatui::style::Modifier::REVERSED))
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(reversed, vec![4], "the reader entered on the last row: {reversed:?}");
    }

    // Context edge tracking

    /// The edge is the block that ended the window, with the count of
    /// characters actually rendered for it.
    #[test]
    fn the_edge_is_the_last_block_the_window_drew() {
        let (mut app, id) = fixture();
        let _ = transcript_window(&mut app, 80, u16::MAX);
        let edge = app.views[&id].edge().expect("two settled blocks were drawn");
        let last = app.views[&id].mirror.blocks().last().expect("a last block").clone();
        assert_eq!(edge.block, last.id);
        assert_eq!(edge.shown, Some(last.content.chars().count() as u64));
    }

    /// A scrolled view crops the last block's tail the same way.
    #[test]
    fn a_cropped_tail_sends_no_count() {
        let (mut app, id) = fixture();
        let body = (0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        snapshot(
            &mut app,
            id,
            vec![block(id, 9, BlockKind::Text, Role::Model, Status::Running, &body)],
        );
        let mut scrolled = crate::copy::Scrolled::entering(5);
        scrolled.scroll(-60);
        assert!(app.set_scrolled(scrolled), "the fixture context is watched");
        let _ = transcript_window(&mut app, 80, 5);
        let edge = app.views[&id].edge().expect("the block was drawn");
        assert_eq!(edge.shown, None, "the window cropped the tail");
    }

    /// A frame with no transcript rows records no edge: a screen full of
    /// overlay leaves the last one the player actually saw standing.
    #[test]
    fn a_window_with_no_rows_records_nothing() {
        let (mut app, id) = fixture();
        let _ = transcript_window(&mut app, 80, u16::MAX);
        let before = app.views[&id].edge();
        assert!(before.is_some());
        let _ = transcript_window(&mut app, 80, 0);
        assert_eq!(app.views[&id].edge(), before, "an empty window leaves the edge alone");
    }

    /// The terminal's own cursor rests on the compose row, past the prompt
    /// and the draft — no painted cell stands in for it — and the armed
    /// legend, which takes that row, leaves no cursor at all.
    #[test]
    fn the_cursor_sits_on_the_compose_row_after_the_draft() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _id) = fixture();
        for c in ['i', 'h', 'i'] {
            app.compose.press(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");
        draw_screen(&mut terminal, &mut app, 0, false).expect("draw");
        let compose_row = rows(&terminal)
            .iter()
            .position(|r| r.starts_with("❯ hi"))
            .expect("the compose row is drawn");
        let at = terminal.get_cursor_position().expect("cursor position");
        assert_eq!((at.x, at.y), (4, compose_row as u16), "past `❯ hi`");

        let armed = band_frame(&mut app, 80, 0, true);
        assert_eq!(armed.cursor, None, "the legend row has no cursor");
    }

    /// A settled tool call and its result, whose body is `rows` lines.
    fn long_result(id: ContextId, rows: usize) -> Vec<BlockSnapshot> {
        let call = BlockSnapshotBuilder::new(
            BlockId::new(id, PrincipalId::new(), 9),
            BlockKind::ToolCall,
        )
        .role(Role::Model)
        .status(Status::Done)
        .tool_name("builtin.shell.shell")
        .tool_input(r#"{"command":"cargo build"}"#)
        .content(r#"{"command":"cargo build"}"#)
        .created_at(1_000)
        .build();
        let body: String = (0..rows)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        let result = BlockSnapshotBuilder::new(
            BlockId::new(id, PrincipalId::new(), 10),
            BlockKind::ToolResult,
        )
        .role(Role::Tool)
        .status(Status::Done)
        .tool_call_id(call.id)
        .content(body)
        .created_at(2_000)
        .build();
        vec![call, result]
    }

    /// A trailing tool result renders whole until the next block arrives and folds it.
    #[test]
    fn a_long_tool_result_renders_whole_until_something_follows_it() {
        let (mut app, id) = fixture();
        app.screen_rows = 30;
        snapshot(&mut app, id, long_result(id, 500));

        // Off the tail, at the top: the first line is on screen.
        let mut scrolled = crate::copy::Scrolled::entering(26);
        scrolled.jump_to(0);
        assert!(app.set_scrolled(scrolled), "the fixture context is watched");
        let head = text_of(&transcript_window(&mut app, 80, 26));
        assert!(head.iter().any(|r| r.contains("cargo build")), "the call's divider: {head:?}");
        assert!(head.iter().any(|r| r.contains("line 0")), "got {head:?}");

        // Every one of the five hundred lines is in the transcript, and no
        // footer stands in for any of them.
        let whole = text_of(&transcript_all_lines(&mut app, 80));
        for n in [0usize, 1, 250, 498, 499] {
            assert!(whole.iter().any(|r| r == &format!("line {n}")), "line {n} is missing");
        }
        assert!(!whole.iter().any(|r| r.contains("more lines")), "no footer: {whole:?}");
    }

    /// A short result is untouched, as it always was.
    #[test]
    fn a_short_tool_result_keeps_every_line() {
        let (mut app, id) = fixture();
        app.screen_rows = 40;
        snapshot(&mut app, id, long_result(id, 3));

        let rows = transcript_text(&mut app, 80);
        for n in 0..3 {
            assert!(
                rows.iter().any(|r| r.contains(&format!("line {n}"))),
                "line {n} must survive: {rows:?}"
            );
        }
    }


    /// One frame: the transcript on top, the band under it, the status line
    /// last.
    #[test]
    fn the_frame_carries_the_transcript_and_the_status_line() {
        let (mut app, _) = fixture();
        // Five transcript rows, then the band's three: the separator/strip,
        // the prompt, and the status bar.
        let mut terminal =
            Terminal::new(TestBackend::new(96, 8)).expect("test backend builds");
        app.screen_rows = 8;
        draw_screen(&mut terminal, &mut app, 60_000, false).expect("draw");

        let rows = rows(&terminal);
        assert!(
            rows[0].starts_with("─ ann · coder ─"),
            "the user's divider leads: {rows:?}"
        );
        assert_eq!(rows[1], "and getattr?");
        assert_eq!(rows[2], "", "one blank row of air above the next speaker");
        assert!(
            rows[3].starts_with("─ coder ─") && rows[3].contains("deepseek-v4 · "),
            "the model's divider follows with the chat model on the right: {rows:?}"
        );
        assert_eq!(rows[4], "rename and getattr share the cause.");
        assert!(rows[6].starts_with('❯'), "the draft is the band's second row: {rows:?}");

        let status = rows.last().expect("a status line");
        assert!(status.starts_with("kaijutsu*"), "got {status:?}");
        assert!(status.contains("NORMAL"), "the vi mode is the status line's figure: {status:?}");
        assert!(status.contains("│  NORMAL  1.0/1.0k  1m"), "got {status:?}");
        assert!(!status.contains('▮') && !status.contains('⟳') && !status.contains('⏱'), "got {status:?}");
        assert!(status.ends_with("○ offline"), "got {status:?}");
    }

    #[test]
    /// The legend takes the compose row while `Ctrl+A` is pending; the
    /// status line stays, because its seat digits are what the player is
    /// about to press.
    fn the_armed_prefix_legend_takes_the_compose_row_and_the_status_line_stays() {
        let (mut app, _) = fixture();
        let idle = band_text(&mut app, 96);
        let status = idle.last().expect("a status line").clone();
        assert!(idle.iter().any(|l| l.starts_with(crate::compose::PROMPT)), "idle draws the compose row");

        let armed = text_of(&band_lines(&mut app, 96, 0, true));
        assert_eq!(armed.last(), Some(&status), "the status line is untouched");
        assert!(armed.iter().any(|l| l.starts_with("Ctrl+A:")), "the legend is drawn: {armed:?}");
        assert!(!armed.iter().any(|l| l.starts_with(crate::compose::PROMPT)), "the compose row is hidden: {armed:?}");
    }

    /// Nothing you would paste is inside a box: no border glyph opens any
    /// transcript row, and the only ruled lines are role dividers.
    #[test]
    fn the_transcript_has_no_border_glyphs() {
        let (mut app, _) = fixture();
        for text in transcript_text(&mut app, 96) {
            for glyph in ['│', '╭', '╮', '╰', '╯', '┌', '└'] {
                assert!(!text.contains(glyph), "{text:?} carries {glyph}");
            }
        }
    }

    /// Unsettled tool calls show in the one-row strip without growing the bottom band.
    #[test]
    fn an_unsettled_tool_call_is_a_strip_entry_and_the_band_does_not_grow() {
        let (mut app, id) = fixture();
        assert_eq!(band_lines(&mut app, 80, 0, false).len(), usize::from(BAND_ROWS));

        let call = BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 9), BlockKind::ToolCall)
            .role(Role::Model)
            .status(Status::Running)
            .tool_name("builtin.shell.shell")
            .tool_input(r#"{"command":"cargo test -p kaijutsu-kernel"}"#)
            .content(r#"{"command":"cargo test -p kaijutsu-kernel"}"#)
            .created_at(1_000)
            .build();
        let result = BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 10), BlockKind::ToolResult)
            .role(Role::Tool)
            .status(Status::Running)
            .tool_call_id(call.id)
            .content("test vfs::unlink_symlink ... ok")
            .created_at(2_000)
            .build();
        snapshot(&mut app, id, vec![call, result]);

        let band = text_of(&band_lines(&mut app, 80, 5_000, false));
        assert_eq!(band.len(), usize::from(BAND_ROWS), "a tool call never grows the band");
        assert!(
            band.iter().any(|l| l.contains("◐ shell cargo test -p kaijutsu-kernel · 4s")),
            "the strip names the running call: {band:?}"
        );
        let transcript = transcript_text(&mut app, 80);
        assert!(
            !transcript.iter().any(|l| l.contains(r#"{"command""#)),
            "the call's body left the transcript: {transcript:?}"
        );
        assert!(
            transcript.iter().any(|l| l.contains("unlink_symlink ... ok")),
            "the running result's output still streams: {transcript:?}"
        );
    }

    /// With nothing in flight the separator row is a horizontal rule carrying
    /// the current chat model on the right directly above `❯`, so the band's
    /// row count is the same in both states.
    #[test]
    fn the_strip_row_is_present_when_empty() {
        let (mut app, _) = fixture();
        let band = band_lines(&mut app, 40, 0, false);
        let prompt = band.iter().position(|l| l.spans.iter().any(|s| s.content.contains('❯'))).expect("prompt row");
        let strip = &band[prompt - 1];
        let text: String = strip.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text.chars().count(), 40);
        assert!(text.starts_with("───") && text.ends_with(" coder · deepseek/deepseek-v4 ─"), "got {text:?}");
    }

    /// A tool call and its result render under a single pair header, with the
    /// command below the divider rather than crowded into the rule.
    #[test]
    fn a_tool_pair_renders_under_one_header() {
        let (mut app, id) = fixture();
        let principal = PrincipalId::new();
        let call = BlockSnapshotBuilder::new(BlockId::new(id, principal, 9), BlockKind::ToolCall)
            .role(Role::Model)
            .status(Status::Done)
            .tool_name("shell")
            .tool_input(r#"{"command":"kj ledger list"}"#)
            .content(r#"{"command":"kj ledger list"}"#)
            .created_at(1_000)
            .build();
        let result = BlockSnapshotBuilder::new(BlockId::new(id, principal, 10), BlockKind::ToolResult)
            .role(Role::Tool)
            .status(Status::Done)
            .tool_call_id(call.id)
            .content("(no pending approvals)")
            .created_at(2_000)
            .build();
        let after = block(id, 11, BlockKind::Text, Role::Model, Status::Done, "Nothing pending.");
        snapshot(&mut app, id, vec![call, result, after]);

        let rows = transcript_text(&mut app, 96);
        let header = rows
            .iter()
            .position(|r| r.starts_with("─ coder · shell ─") && r.contains("deepseek-v4 · "))
            .expect("the pair header");
        assert!(!rows[header].contains("kj ledger list"), "command stays out of the divider: {rows:?}");
        assert_eq!(rows[header + 1], "kj ledger list", "the command renders below the header: {rows:?}");
        assert_eq!(rows[header + 2], "(no pending approvals)", "the result follows the command directly: {rows:?}");
        assert_eq!(rows.iter().filter(|r| r.contains("· shell")).count(), 1, "one header for the pair: {rows:?}");
        let next = rows.iter().position(|r| r == "Nothing pending.").expect("the model's next words");
        assert!(
            rows[next - 1].starts_with("─ coder ─") && rows[next - 1].contains("deepseek-v4 · "),
            "the model's words get their divider back: {rows:?}"
        );
    }

    /// A draft past one row grows the band, and the transcript gives up the
    /// rows — one screen, shared.
    #[test]
    fn a_multi_line_draft_takes_rows_from_the_transcript() {
        let (mut app, id) = fixture();
        let body = (0..20).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        snapshot(
            &mut app,
            id,
            vec![block(id, 9, BlockKind::Text, Role::Model, Status::Running, &body)],
        );
        let one_line = band_lines(&mut app, 80, 0, false).len();
        assert_eq!(one_line, usize::from(BAND_ROWS));
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test backend builds");
        app.screen_rows = 12;
        draw_screen(&mut terminal, &mut app, 0, false).expect("draw");
        let before = rows(&terminal);
        let newest = before
            .iter()
            .position(|r| r == "line 19")
            .unwrap_or_else(|| panic!("the newest line: {before:?}"));

        // `i` first: a fresh draft rests in normal mode.
        for code in [
            ratatui::crossterm::event::KeyCode::Char('i'),
            ratatui::crossterm::event::KeyCode::Char('a'),
            ratatui::crossterm::event::KeyCode::Enter,
            ratatui::crossterm::event::KeyCode::Char('b'),
        ] {
            app.compose.press(
                ratatui::crossterm::event::KeyEvent::new(
                    code,
                    ratatui::crossterm::event::KeyModifiers::NONE,
                ),
            );
        }
        assert_eq!(
            band_lines(&mut app, 80, 0, false).len(),
            one_line + 1,
            "the band grew one row for the draft"
        );
        draw_screen(&mut terminal, &mut app, 0, false).expect("draw");
        let after = rows(&terminal);
        assert!(after.iter().any(|l| l.starts_with("❯ a")), "got {after:?}");
        assert!(after.iter().any(|l| l.trim() == "b"), "the second draft row: {after:?}");
        assert_eq!(
            after.iter().position(|r| r == "line 19"),
            Some(newest - 1),
            "the transcript gave up a row: {after:?}"
        );

        // Past the cap the band stops growing and the draft scrolls instead.
        app.screen_rows = 6; // cap = 2 rows
        for _ in 0..3 {
            app.compose.press(ratatui::crossterm::event::KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Enter,
                ratatui::crossterm::event::KeyModifiers::NONE,
            ));
        }
        assert_eq!(
            band_lines(&mut app, 80, 0, false).len(),
            one_line + 1,
            "capped at a third of the screen"
        );
    }

    /// `:` swaps the compose row for the `:` bar and prompt glyph.
    #[test]
    fn the_colon_bar_replaces_the_compose_line() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = fixture();
        let press = |app: &mut App, code: KeyCode| {
            app.compose.press(KeyEvent::new(code, KeyModifiers::NONE));
        };
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char(':'));
        for c in "kj con".chars() {
            press(&mut app, KeyCode::Char(c));
        }

        let text = band_text(&mut app, 96);
        assert!(text.iter().any(|l| l.starts_with(":kj con")), "got {text:?}");
        assert!(!text.iter().any(|l| l.contains("❯")), "the draft prompt left with the draft: {text:?}");
    }

    #[test]
    fn a_waiting_block_is_not_settled() {
        let id = ContextId::new();
        let waiting = block(id, 1, BlockKind::ToolCall, Role::Model, Status::Waiting, "danger");
        assert!(!is_settled(&waiting), "an unanswered ask can still move");
        let done = block(id, 2, BlockKind::ToolCall, Role::Model, Status::Done, "ls");
        assert!(is_settled(&done));
    }

    /// An ask card, ready to put on `App::ask_card`.
    fn ask_card(id: ContextId, statement: &str) -> crate::asks::AskCardState {
        crate::asks::fixtures::card("01a04eb6", id, statement)
    }

    /// A ledger view of `n` pending rows.
    fn ledger_view(n: usize) -> crate::asks::LedgerViewState {
        crate::asks::LedgerViewState {
            rows: (0..n)
                .map(|i| {
                    crate::asks::LedgerRow::Pending(crate::asks::PendingRow {
                        request_id: format!("01a04eb{i}-895e-7b31-aa17-e497ed849f67"),
                        age: Some("1s".to_string()),
                        context_label: "kaijutsu".to_string(),
                        performer: "coder".to_string(),
                        hook: "shell_write".to_string(),
                        asker: None,
                        reviewer: None,
                        offer: crate::asks::Offer { review: true, ..Default::default() },
                        statement: "git worktree remove --force ~/src/wt/kaish-arith".to_string(),
                        gloss: None,
                    })
                })
                .collect(),
            details: Default::default(),
            filter: String::new(),
            selected: 0,
            detail_scroll: 0,
            filtering: false,
            detail: None,
        }
    }

    /// An open ask card overlays the transcript while keeping the compose and status rows.
    #[test]
    fn an_ask_card_is_an_overlay_over_the_transcript() {
        let (mut app, id) = fixture();
        app.ask_card = Some(ask_card(id, "git worktree remove --force"));
        let mut terminal = Terminal::new(TestBackend::new(96, 12)).expect("test backend builds");
        app.screen_rows = 12;
        draw_screen(&mut terminal, &mut app, 0, false).expect("draw");
        let text = rows(&terminal);
        let card = text
            .iter()
            .position(|l| l.contains("⚠ ask 01a04eb6"))
            .unwrap_or_else(|| panic!("the card is drawn: {text:?}"));
        assert!(text[card].contains("shell_write"), "got {text:?}");
        assert!(text.iter().any(|l| l.contains("git worktree remove --force")), "got {text:?}");
        let compose = text
            .iter()
            .position(|l| l.starts_with('❯'))
            .unwrap_or_else(|| panic!("the draft stays: {text:?}"));
        assert!(card < compose, "the card is above the band: {text:?}");
        assert!(text.last().unwrap().starts_with("kaijutsu*"), "status line still renders: {text:?}");
    }

    /// When an ask statement overflows the overlay, the bottom key-hints row stays visible.
    #[test]
    fn a_long_ask_statement_keeps_the_key_hints_line_last() {
        let (mut app, id) = fixture();
        app.ask_card = Some(ask_card(
            id,
            "one two three four five six seven eight nine ten eleven twelve thirteen",
        ));
        let t0 = std::time::Instant::now();
        app.tick_ask_arming(t0);
        app.tick_ask_arming(t0 + kaijutsu_client::ASK_ARM_DELAY);
        let overlay = text_of(&overlay_lines(&mut app, 16));
        assert!(
            overlay.last().is_some_and(|l| l.contains("Esc aside")),
            "key hints must be the overlay's last row, got {overlay:?}"
        );
    }

    /// Full-screen ledger view renders header, compact 8-char IDs with `[verbs]`,
    /// master/detail preview pane, and footer key hints at 80 cols.
    #[test]
    fn draw_ledger_renders_fullscreen_master_detail_and_footer() {
        let (mut app, _id) = fixture();
        app.overlay = crate::app::Overlay::Ledger(Box::new(ledger_view(2)));
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test backend builds");
        draw_ledger(&mut terminal, &app, false).expect("draw ledger");
        let screen = rows(&terminal);
        assert!(screen[0].contains("LEDGER"), "header on row 0: {screen:?}");
        assert!(screen[2].contains("ID") && screen[2].contains("COMMAND"), "aligned column header: {screen:?}");
        assert!(screen[3].starts_with("────"), "divider rule under column header: {screen:?}");
        assert!(screen.iter().any(|l| l.contains("01a04eb0") && l.contains("[git]")), "8-char id and kaish verb chip fit at 80 cols: {screen:?}");
        assert!(screen.iter().any(|l| l.contains("command:")), "master/detail preview pane renders: {screen:?}");
        assert!(screen.last().unwrap().contains("Esc back"), "key hints on footer row: {screen:?}");
    }

    /// A screen too short for an inline ask-card overlay crops it from the FRONT,
    /// so the key-hints line survives directly above the band.
    #[test]
    fn a_screen_shorter_than_the_overlay_keeps_its_tail() {
        let (mut app, id) = fixture();
        app.ask_card = Some(ask_card(id, "one two three four five six seven eight nine ten"));
        let t0 = std::time::Instant::now();
        app.tick_ask_arming(t0);
        app.tick_ask_arming(t0 + kaijutsu_client::ASK_ARM_DELAY);
        let mut terminal = Terminal::new(TestBackend::new(96, 6)).expect("test backend builds");
        app.screen_rows = 6;
        draw_screen(&mut terminal, &mut app, 0, false).expect("draw");
        let text = rows(&terminal);
        assert!(
            text.last().unwrap().starts_with("kaijutsu*"),
            "status line still last: {text:?}"
        );
        assert!(
            text.iter().any(|l| l.contains("Esc aside")),
            "the key hints survive the crop: {text:?}"
        );
    }

    /// The whole-transcript render the scrolled view searches and yanks
    /// holds every block and excludes the draft, which is compose's line,
    /// not the transcript.
    #[test]
    fn transcript_all_lines_covers_the_whole_context_but_not_the_draft() {
        let (mut app, id) = fixture();
        snapshot(
            &mut app,
            id,
            vec![
                block(id, 1, BlockKind::Text, Role::User, Status::Done, "and getattr?"),
                block(
                    id,
                    2,
                    BlockKind::Text,
                    Role::Model,
                    Status::Done,
                    "rename and getattr share the cause.",
                ),
                BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 3), BlockKind::Text)
                    .role(Role::User)
                    .status(Status::Draft)
                    .content("still typing")
                    .build(),
            ],
        );

        let text = text_of(&transcript_all_lines(&mut app, 80));
        assert!(text.iter().any(|l| l.contains("and getattr?")), "got {text:?}");
        assert!(text.iter().any(|l| l.contains("rename and getattr")), "got {text:?}");
        assert!(!text.iter().any(|l| l.contains("still typing")), "the draft is not the transcript: {text:?}");

        // Row for row, it is what a full-height window draws — the yank and
        // the search address the same rows the reader is looking at.
        assert_eq!(text, text_of(&transcript_window(&mut app, 80, u16::MAX)));
    }

    #[test]
    fn transcript_all_lines_is_empty_with_no_context_on_screen() {
        let mut app = App::new("ann");
        assert!(transcript_all_lines(&mut app, 80).is_empty());
    }

    /// The key path and the frame divide the screen with one function, so an
    /// inline ask-card overlay's rows come out of the transcript's for both.
    #[test]
    fn an_open_overlay_shortens_the_transcript_for_the_key_path_too() {
        let (mut app, id) = fixture();
        app.screen_rows = 24;
        let bare = transcript_height(&mut app, 80);
        assert_eq!(bare, 24 - usize::from(band_rows(&app, 80)));

        app.ask_card = Some(ask_card(id, "git worktree remove --force"));
        let overlay = overlay_lines(&mut app, 80).len();
        assert!(overlay > 0, "the ask card overlay is open");
        assert_eq!(
            transcript_height(&mut app, 80),
            bare - overlay,
            "the overlay's rows come out of the transcript's"
        );
    }

    // Folds

    fn reasoning(id: ContextId, seq: u64, status: Status, lines: usize) -> BlockSnapshot {
        let body = (0..lines).map(|n| format!("thought {n}")).collect::<Vec<_>>().join("\n");
        block(id, seq, BlockKind::Thinking, Role::Model, status, &body)
    }

    /// Streaming reasoning is an ordinary block at the tail: it renders
    /// whole, in document order under the model's divider, once — no pane
    /// holds a second copy, and no overlay takes rows for it.
    #[test]
    fn streaming_reasoning_renders_inline_once() {
        let (mut app, id) = fixture();
        app.mark_turn_running(id);
        let question = block(id, 1, BlockKind::Text, Role::User, Status::Done, "and getattr?");
        snapshot(&mut app, id, vec![question, reasoning(id, 2, Status::Running, 3)]);

        let rows = transcript_text(&mut app, 80);
        let first = rows.iter().position(|r| r == "thought 0").unwrap_or_else(|| panic!("inline: {rows:?}"));
        assert_eq!(rows[first + 1], "thought 1", "{rows:?}");
        assert_eq!(rows[first + 2], "thought 2", "{rows:?}");
        assert!(
            rows[first - 1].starts_with("─ coder ─") && rows[first - 1].contains("deepseek-v4 · "),
            "under the model's divider: {rows:?}"
        );
        assert_eq!(rows.iter().filter(|r| r.starts_with("thought")).count(), 3, "drawn once: {rows:?}");
        assert!(overlay_lines(&mut app, 80).is_empty(), "no overlay takes rows for it");
    }

    /// Settled reasoning that is the newest block stays open; the moment the
    /// answer follows it, it is one stub with the answer's first line
    /// directly under it.
    #[test]
    fn the_answer_lands_directly_under_folded_reasoning() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 9, Status::Done, 3);
        snapshot(&mut app, id, vec![thinking.clone()]);
        let open = transcript_text(&mut app, 80);
        assert!(open.iter().any(|r| r == "thought 2"), "settled and last: still open: {open:?}");

        let answer = block(id, 10, BlockKind::Text, Role::Model, Status::Running, "The unlink bug");
        snapshot(&mut app, id, vec![thinking, answer]);
        let rows = transcript_text(&mut app, 80);
        let stub = rows
            .iter()
            .position(|r| r.starts_with("▸ thinking · 3 lines · thought 0"))
            .unwrap_or_else(|| panic!("a stub: {rows:?}"));
        assert_eq!(rows[stub + 1], "The unlink bug", "the answer is directly under the stub: {rows:?}");
        assert!(!rows.iter().any(|r| r == "thought 2"), "the body folded away: {rows:?}");
    }

    /// A long settled result folds once something follows it; its call's
    /// header stays and the stub is its one body line. A short result and
    /// a running one render whole.
    #[test]
    fn only_a_long_settled_result_folds_and_its_header_stays() {
        let (mut app, id) = fixture();
        let after = block(id, 20, BlockKind::Text, Role::Model, Status::Done, "Built.");
        let mut blocks = long_result(id, 40);
        blocks.push(after.clone());
        snapshot(&mut app, id, blocks);
        let rows = transcript_text(&mut app, 80);
        let header = rows
            .iter()
            .position(|r| r.starts_with("─ coder · shell ─") && r.contains("deepseek-v4 · "))
            .unwrap_or_else(|| panic!("the call's header: {rows:?}"));
        assert!(!rows[header].contains("cargo build"), "command stays out of divider: {rows:?}");
        assert_eq!(rows[header + 1], "cargo build", "{rows:?}");
        assert_eq!(rows[header + 2], "▸ 40 lines · line 39", "{rows:?}");
        assert!(!rows.iter().any(|r| r == "line 20"), "{rows:?}");

        let mut blocks = long_result(id, 3);
        blocks.push(after.clone());
        snapshot(&mut app, id, blocks);
        let rows = transcript_text(&mut app, 80);
        assert!(rows.iter().any(|r| r == "line 2"), "a short result renders whole: {rows:?}");

        let mut blocks = long_result(id, 40);
        blocks[1].status = Status::Running;
        blocks.push(after);
        snapshot(&mut app, id, blocks);
        let rows = transcript_text(&mut app, 80);
        assert!(rows.iter().any(|r| r == "line 20"), "a running result streams whole: {rows:?}");
    }

    fn shell_pair(
        id: ContextId, seq: u64, author: PrincipalId, tool: PrincipalId, command: &str, output: &str,
    ) -> [BlockSnapshot; 2] {
        let call_id = BlockId::new(id, author, seq);
        let input = format!(r#"{{"command":"{command}"}}"#);
        [
            BlockSnapshotBuilder::new(call_id, BlockKind::ToolCall)
                .role(Role::Model).status(Status::Done).tool_name("builtin.shell.shell")
                .tool_input(input.clone()).content(input).build(),
            BlockSnapshotBuilder::new(BlockId::new(id, tool, seq + 1), BlockKind::ToolResult)
                .role(Role::Tool).status(Status::Done).tool_call_id(call_id).content(output).build(),
        ]
    }

    #[test]
    fn adjacent_tool_pairs_from_one_model_author_share_a_compact_run() {
        let (mut app, id) = fixture();
        let (model, other, tool) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let pair = |seq, author, command: &str, output: &str| shell_pair(id, seq, author, tool, command, output);
        let mut blocks = vec![block(id, 1, BlockKind::Text, Role::Model, Status::Done,
            "## Checks\n\nInspect the files.\n\n```text\nfirst\n\nsecond\n```")];
        blocks.extend(pair(2, model, "cat one.txt", "short output"));
        let long = (0..40).map(|i| format!("detail {i}\n")).collect::<String>();
        let second = pair(4, model, "cat two.txt", &long);
        let folded_id = second[1].id;
        blocks.extend(second);
        blocks.extend(pair(6, other, "cat three.txt", "other author's output"));
        blocks.push(block(id, 8, BlockKind::Text, Role::User, Status::Done, "Check another file."));
        blocks.extend(pair(9, other, "cat four.txt", "final output"));
        blocks.push(block(id, 11, BlockKind::Text, Role::Model, Status::Done, "Checks done."));
        snapshot(&mut app, id, blocks);

        let width = 80;
        let rows = text_of(&transcript_window(&mut app, width, u16::MAX));
        let row = |text: &str| rows.iter().position(|r| r == text).unwrap_or_else(|| panic!("missing {text:?}: {rows:?}"));
        let first_command = row("cat one.txt");
        let second_command = row("cat two.txt");
        let folded = row("▸ 40 lines · detail 39");
        assert_eq!(&rows[row("Checks") + 1..=row("Inspect the files.")], &["", "Inspect the files."]);
        assert_eq!(&rows[row("first")..=row("second")], &["first", "", "second"]);
        assert_eq!(rows[first_command - 2], "", "prose and the tool run stay separated");
        assert_eq!(rows[row("cat three.txt") - 2], "", "a different call author keeps the gap");
        assert_eq!(rows[row("Checks done.") - 2], "", "resumed prose stays separated");
        assert_eq!(rows[row("Check another file.") - 2], "", "the user keeps the gap");
        assert_eq!(rows[row("cat four.txt") - 2], "", "the interrupted run does not continue");
        assert!(rows[second_command - 1].starts_with("─ coder · shell ─"), "the second pair keeps its divider");
        assert_eq!(folded, second_command + 1, "the result remains under its command");
        assert_eq!(text_of(&transcript_all_lines(&mut app, width)), rows, "copy sees the same rows");
        assert_eq!(row_index(&mut app, width).total(), rows.len());
        let mut scrolled = crate::copy::Scrolled::entering(10);
        scrolled.jump_to(folded);
        assert!(app.set_scrolled(scrolled));
        assert_eq!(fold_target(&mut app, width), Some(folded_id), "the reader still targets the folded result");
        assert_eq!(second_command - 1, row("short output") + 1,
            "only the divider separates consecutive pairs from the same model author: {rows:?}");
    }

    #[test]
    fn a_visible_tool_call_does_not_shift_when_its_result_joins_the_transcript() {
        use kaijutsu_client::ContextChange;
        let (mut app, id) = fixture();
        let (model, tool) = (PrincipalId::new(), PrincipalId::new());
        let first = shell_pair(id, 1, model, tool, "cat one.txt", "first output");
        let [mut call, mut result] = shell_pair(id, 3, model, tool, "cat two.txt", "second output");
        let (call_id, result_id) = (call.id, result.id);
        call.status = Status::Running;
        result.status = Status::Waiting;
        snapshot(&mut app, id, first.into_iter().chain([call, result]).collect());
        let visible = |app: &mut App| text_of(&transcript_window(app, 80, u16::MAX));
        let pending = visible(&mut app);
        assert_eq!(pending.last().map(String::as_str), Some("first output"), "the next pair is still in the strip");

        feed(&mut app, id, 2, ContextChange::StatusChanged { block_id: call_id, status: Status::Done });
        let before = visible(&mut app);
        assert_eq!(before.last().map(String::as_str), Some("cat two.txt"), "the call is visible while its result is still in the strip");
        feed(&mut app, id, 3, ContextChange::StatusChanged { block_id: result_id, status: Status::Done });
        let after = visible(&mut app);
        let (output, prefix) = after.split_last().expect("the result joined the transcript");
        assert_eq!(output, "second output");

        let prose_id = BlockId::new(id, model, 5);
        let prose = BlockSnapshotBuilder::new(prose_id, BlockKind::Text)
            .role(Role::Model).status(Status::Done).content("One more check.").build();
        feed(&mut app, id, 4, ContextChange::BlockInserted { block: Box::new(prose), after_id: Some(result_id) });
        let [next, _] = shell_pair(id, 6, model, tool, "cat three.txt", "third output");
        feed(&mut app, id, 5, ContextChange::BlockInserted { block: Box::new(next), after_id: Some(prose_id) });
        let interrupted = visible(&mut app);
        assert_eq!(interrupted[interrupted.len() - 3], "", "even same-author prose interrupts a tool run");

        assert_eq!(before.as_slice(), prefix, "revealing the result appends output without moving the call's divider");
        assert_eq!(before.len(), pending.len() + 2, "only the divider and command join the transcript");
    }

    /// `Ctrl+O` on the live tail opens the newest fold, and the delivery
    /// after it does not fold it again: the fold is decided once.
    #[test]
    fn the_toggle_on_the_tail_opens_the_newest_fold_for_good() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 9, Status::Done, 3);
        let answer = block(id, 10, BlockKind::Text, Role::Model, Status::Done, "The unlink bug");
        snapshot(&mut app, id, vec![thinking.clone(), answer.clone()]);
        assert_eq!(fold_target(&mut app, 80), Some(thinking.id), "the newest foldable block");

        toggle_fold(&mut app, 80).expect("a fold to toggle");
        let rows = transcript_text(&mut app, 80);
        assert!(rows.iter().any(|r| r == "thought 2"), "opened: {rows:?}");

        let next = block(id, 11, BlockKind::Text, Role::User, Status::Done, "and then?");
        snapshot(&mut app, id, vec![thinking, answer, next]);
        let rows = transcript_text(&mut app, 80);
        assert!(rows.iter().any(|r| r == "thought 2"), "the next delivery left it open: {rows:?}");
    }

    /// On the tail the toggle passes over a short open result — nothing to
    /// open there — and reaches the reasoning stub above it.
    #[test]
    fn the_toggle_on_the_tail_passes_over_a_short_open_result() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 8, Status::Done, 3);
        let mut blocks = vec![thinking.clone()];
        blocks.extend(long_result(id, 3));
        let result = blocks.last().expect("the result").clone();
        snapshot(&mut app, id, blocks);
        assert_eq!(fold_target(&mut app, 80), Some(thinking.id), "the stub, not the short result");

        toggle_fold(&mut app, 80).expect("a fold to toggle");
        let view = app.current_view().expect("view");
        assert!(!view.is_collapsed(&thinking), "the stub opened");
        assert!(!view.is_collapsed(&result), "the short result was left alone");
    }

    /// The reader's block is `None` on the tail and the block holding the
    /// reader's line while scrolled.
    #[test]
    fn the_readers_block_is_none_on_the_tail_and_the_line_holder_when_scrolled() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 9, Status::Done, 30);
        let answer = block(id, 10, BlockKind::Text, Role::Model, Status::Done, &(0..30).map(|n| format!("answer {n}")).collect::<Vec<_>>().join("\n"));
        snapshot(&mut app, id, vec![thinking.clone(), answer.clone()]);
        assert_eq!(reader_block(&mut app, 80), None, "the tail has no reader's block");

        let rows = text_of(&transcript_all_lines(&mut app, 80));
        let at = rows.iter().position(|r| r == "answer 3").expect("answer row");
        let mut scrolled = crate::copy::Scrolled::entering(10);
        scrolled.jump_to(at);
        assert!(app.set_scrolled(scrolled));
        assert_eq!(reader_block(&mut app, 80), Some(answer.id), "no frame drew first; the call settles");

        let stub = rows.iter().position(|r| r.starts_with("▸ thinking")).expect("stub row");
        app.scrolled_mut().expect("scrolled").jump_to(stub);
        assert_eq!(reader_block(&mut app, 80), Some(thinking.id));
    }

    /// With nothing to fold, the toggle says so rather than doing nothing
    /// silently.
    #[test]
    fn the_toggle_with_nothing_foldable_says_so() {
        let (mut app, _id) = fixture();
        assert_eq!(fold_target(&mut app, 80), None);
        assert!(toggle_fold(&mut app, 80).is_err());
    }

    /// Scrolled, the toggle acts on the block under the reader, the view
    /// stays scrolled, and the reader is still on that block — on its stub
    /// once it folds, on its first line once it opens.
    #[test]
    fn the_toggle_while_scrolled_acts_under_the_reader_and_keeps_the_place() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 9, Status::Done, 30);
        let answer = block(id, 10, BlockKind::Text, Role::Model, Status::Done, &(0..30).map(|n| format!("answer {n}")).collect::<Vec<_>>().join("\n"));
        snapshot(&mut app, id, vec![thinking.clone(), answer]);
        let stub_row = text_of(&transcript_all_lines(&mut app, 80))
            .iter()
            .position(|r| r.starts_with("▸ thinking"))
            .expect("folded");
        let mut scrolled = crate::copy::Scrolled::entering(10);
        scrolled.jump_to(stub_row);
        assert!(app.set_scrolled(scrolled));
        let _ = transcript_window(&mut app, 80, 10);
        assert_eq!(app.scrolled().and_then(|s| s.reader_block()), Some(thinking.id));

        toggle_fold(&mut app, 80).expect("a fold to toggle");
        let window = transcript_window(&mut app, 80, 10);
        assert!(app.scrolled().is_some(), "the toggle did not snap to the tail");
        assert_eq!(reader_line(&window), "thought 0", "the reader is on the block's first line");
        assert_eq!(app.scrolled().and_then(|s| s.reader_block()), Some(thinking.id));

        toggle_fold(&mut app, 80).expect("a fold to toggle");
        let window = transcript_window(&mut app, 80, 10);
        assert!(reader_line(&window).starts_with("▸ thinking"), "back on the stub");
    }

    /// The row index the key path settles against agrees with the rows a
    /// frame draws once a block folds, so search and yank address what is
    /// on screen.
    #[test]
    fn the_row_index_agrees_with_the_drawn_rows_after_a_fold() {
        let (mut app, id) = fixture();
        let mut blocks = vec![reasoning(id, 8, Status::Done, 12)];
        blocks.extend(long_result(id, 40));
        blocks.push(block(id, 20, BlockKind::Text, Role::Model, Status::Done, "Built."));
        snapshot(&mut app, id, blocks);
        let drawn = transcript_all_lines(&mut app, 80);
        assert!(text_of(&drawn).iter().any(|r| r.starts_with("▸ 40 lines")), "folded: {:?}", text_of(&drawn));
        assert_eq!(row_index(&mut app, 80).total(), drawn.len());
        assert_eq!(text_of(&drawn), text_of(&transcript_window(&mut app, 80, u16::MAX)));
    }

    /// A folded tail block records the block id without a char count.
    #[test]
    fn a_folded_tail_block_sends_no_count() {
        let (mut app, id) = fixture();
        let error = block(id, 9, BlockKind::Error, Role::System, Status::Error, "the kernel restarted");
        snapshot(&mut app, id, vec![error.clone()]);
        let _ = transcript_window(&mut app, 80, u16::MAX);
        let edge = app.views[&id].edge().expect("the error was drawn");
        assert_eq!(edge.block, error.id);
        assert_eq!(edge.shown, None, "a stub is not the text");
    }

    /// The full-screen Context Diagnostics surface draws the current context's
    /// header, health summary and unfolded trace log over the conversation.
    #[test]
    fn draw_diagnostics_renders_the_current_context_trace_log_fullscreen() {
        let (mut app, id) = fixture();
        let trace = block(
            id,
            3,
            BlockKind::Trace,
            Role::System,
            Status::Done,
            "* S40-cache.kai [ ok ]\n--- rc loaded ---",
        );
        snapshot(
            &mut app,
            id,
            vec![
                block(id, 1, BlockKind::Text, Role::User, Status::Done, "hello"),
                trace.clone(),
            ],
        );
        app.overlay = crate::app::Overlay::Diagnostics(crate::diagnostics::DiagnosticsModel::new());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        draw_diagnostics(&mut terminal, &mut app, false).expect("draw diagnostics");
        let screen = rows(&terminal);
        let all = screen.join("\n");
        assert!(screen[0].contains("DIAGNOSTICS"), "header on row 0: {all}");
        assert!(screen[0].contains("kaijutsu") && screen[0].contains(&id.short()), "{all}");
        assert!(all.contains("1 traces"), "{all}");
        assert!(all.contains("performer: coder"), "{all}");
        assert!(all.contains("S40-cache.kai"), "{all}");
        assert!(all.contains("rc loaded"), "{all}");
        assert!(!all.contains("hello"), "conversation blocks stay out of diagnostics: {all}");
        assert!(!all.contains('❯'), "full-screen diagnostics hides compose: {all}");

        // A narrow terminal and an empty context draw without panicking.
        let mut small = Terminal::new(TestBackend::new(40, 10)).expect("small test backend");
        draw_diagnostics(&mut small, &mut app, false).expect("draw narrow diagnostics");
        assert_eq!(rows(&small).len(), 10);
        snapshot(&mut app, id, Vec::new());
        let mut empty = Terminal::new(TestBackend::new(80, 24)).expect("empty test backend");
        draw_diagnostics(&mut empty, &mut app, false).expect("draw empty diagnostics");
        let text = rows(&empty);
        assert!(text[0].contains("DIAGNOSTICS"), "{text:?}");
        assert!(text.iter().any(|r| r.contains("No rc traces")), "{text:?}");
    }

    /// An unfocused terminal pauses strip spinner animation.
    #[test]
    fn the_strip_stops_animating_while_the_terminal_is_unfocused() {
        let (mut app, id) = fixture();
        snapshot(
            &mut app,
            id,
            vec![block(id, 5, BlockKind::ToolCall, Role::Model, Status::Running, "kj ledger list")],
        );
        assert!(strip_animating(&app), "a running tool call animates while focused");
        app.focused = false;
        assert!(!strip_animating(&app), "nothing animates for a terminal nobody is looking at");
    }

    /// The full-screen dashboard draws both lists, the preview and two
    /// footer rows without drawing the compose row.
    #[test]
    fn draw_picker_renders_fullscreen_header_list_detail_and_footer() {
        let (mut app, _id) = fixture();
        app.open_picker(60_000);
        let mut terminal = Terminal::new(TestBackend::new(96, 16)).expect("test backend");
        draw_picker(&mut terminal, &app, false).expect("draw picker");
        let screen = rows(&terminal);
        assert!(screen[0].starts_with("Roster ·"), "header on row 0: {screen:?}");
        assert!(screen.iter().any(|r| r.starts_with("Boards ·")), "Boards heading: {screen:?}");
        assert!(screen[1].starts_with("› 0 *") && screen[1].contains("kaijutsu"), "current context marked: {screen:?}");
        assert!(screen.iter().any(|r| r.contains("deepseek-v4") && r.contains("1.0/1.0k")), "preview shows model and tokens: {screen:?}");
        assert!(screen[14].starts_with("Row 1/1: kaijutsu"), "selection readout: {screen:?}");
        assert!(screen[15].contains("q/Esc close"), "footer hints on last row: {screen:?}");
        assert!(!screen.iter().any(|r| r.starts_with('❯')), "compose row hidden in full-screen browser: {screen:?}");
    }

    /// The browser opens with its cursor on the attached context and shows
    /// that context's open ask as `!`.
    #[test]
    fn draw_picker_opens_on_the_attached_context_and_flags_its_ask() {
        let (mut app, id) = fixture();
        app.open_asks.insert("r-1".into(), crate::asks::fixtures::summary("r-1", id, "rm"));
        app.open_picker(60_000);
        let mut terminal = Terminal::new(TestBackend::new(110, 16)).expect("test backend");
        draw_picker(&mut terminal, &app, false).expect("draw picker");
        let screen = rows(&terminal);
        let selected = screen.iter().find(|r| r.starts_with('›')).unwrap_or_else(|| panic!("no cursor row: {screen:?}"));
        assert!(selected.starts_with("› 0 *") && selected.contains("kaijutsu"), "cursor on the attached context: {selected:?}");
        assert!(selected.contains(" ! "), "the ask flag: {selected:?}");
    }

    fn console_kj_call(id: ContextId, input: &str) -> BlockSnapshot {
        BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 1), BlockKind::ToolCall)
            .role(Role::User)
            .status(Status::Done)
            .tool_kind(kaijutsu_types::ToolKind::Builtin)
            .tool_name("kj")
            .tool_input(input)
            .content(input)
            .build()
    }

    #[test]
    fn structured_kj_transcript_shows_command_under_pair_divider() {
        let (mut app, id) = fixture();
        let input = serde_json::to_string_pretty(&serde_json::json!({"argv": ["mcp", "restart", "example"]})).unwrap();
        let call = console_kj_call(id, &input);
        let mut result = block(id, 2, BlockKind::ToolResult, Role::Tool, Status::Done, "restarted");
        result.tool_call_id = Some(call.id);
        snapshot(&mut app, id, vec![call, result]);

        let drawn = text_of(&transcript_window(&mut app, 96, 16));
        assert!(drawn[0].starts_with("─ ann · kj ─"), "tool divider: {drawn:?}");
        assert_eq!(&drawn[1..], ["$ kj mcp restart example", "restarted"]);
    }

    #[test]
    fn structured_kj_transcript_preserves_literal_arguments_and_raw_history() {
        let (mut app, id) = fixture();
        let argv = ["mcp", "restart", "--", "-example", " two words ", "", "true", "a'\"$b\\c", "x\n\t\r\x1b\u{009b}\u{202e}y"];
        let input = serde_json::to_string_pretty(&serde_json::json!({"argv": argv})).unwrap();
        let call = console_kj_call(id, &input);
        let call_id = call.id;
        snapshot(&mut app, id, vec![call]);

        let drawn = text_of(&transcript_window(&mut app, 120, 16));
        let stored = app.current_view().unwrap().mirror.block(&call_id).unwrap();
        assert_eq!(stored.tool_input.as_deref(), Some(input.as_str()));
        assert_eq!(stored.content, input);
        assert_eq!(&drawn[1..], [r#"$ kj mcp restart -- '-example' ' two words ' '' 'true' "a'\"\$b\\c" "x\n\t\r\u001b\u009b\u202ey""#]);
    }

    #[test]
    fn structured_kj_transcript_hides_malformed_payloads() {
        for input in [
            "{not-json: internal-marker\x1b",
            r#"{"argv":["internal-marker\u001b",17]}"#,
            r#"{"argv":["mcp","list"],"code":"internal-marker\u009b"}"#,
        ] {
            let (mut app, id) = fixture();
            snapshot(&mut app, id, vec![console_kj_call(id, input)]);

            let drawn = text_of(&transcript_window(&mut app, 96, 16));
            assert!(drawn[0].starts_with("─ ann · kj ─"), "tool divider: {drawn:?}");
            assert_eq!(drawn.len(), 1, "malformed input leaves only the divider: {drawn:?}");
        }
    }

    #[test]
    fn structured_kj_transcript_leaves_shell_and_other_tool_calls_alone() {
        let (mut app, id) = fixture();
        let mut shell = block(id, 1, BlockKind::ToolCall, Role::User, Status::Done, r#"{"code":"echo '$name'"}"#);
        shell.tool_input = Some(shell.content.clone());
        shell.tool_name = Some("shell".into());
        shell.tool_kind = Some(kaijutsu_types::ToolKind::Shell);
        let input = r#"{"argv":["one","two words"]}"#;
        let mut other = block(id, 2, BlockKind::ToolCall, Role::Model, Status::Done, input);
        other.tool_name = Some("example.inspect".into());
        other.tool_input = Some(input.into());
        other.tool_kind = Some(kaijutsu_types::ToolKind::Mcp);
        snapshot(&mut app, id, vec![shell, other]);

        let drawn = text_of(&transcript_window(&mut app, 96, 16));
        assert!(drawn[0].starts_with("─ ann · shell ─"), "shell divider: {drawn:?}");
        assert_eq!(drawn[1], "$ echo '$name'");
        assert!(drawn[3].starts_with("─ coder · inspect ─"), "other tool divider: {drawn:?}");
        assert_eq!(drawn[4], r#"["one","two words"]"#);
    }

    #[test]
    fn settled_tool_call_summary_renders_as_gate_stamp_on_divider() {
        let (mut app, id) = fixture();
        let mut call = block(id, 1, BlockKind::ToolCall, Role::Model, Status::Done, r#"{"command":"cargo test"}"#);
        call.tool_name = Some("shell_write".to_string());
        call.tool_input = Some(r#"{"command":"cargo test"}"#.to_string());
        call.summary = Some("jev-1.13 🌊 ✓ .97".to_string());
        let mut res = block(id, 2, BlockKind::ToolResult, Role::Model, Status::Done, "ok");
        res.tool_call_id = Some(call.id);
        snapshot(&mut app, id, vec![call, res]);

        let drawn = text_of(&transcript_all_lines(&mut app, 96));
        assert!(
            drawn[0].contains("jev-1.13 🌊 ✓ .97 · "),
            "expected settled gate stamp on tool divider: {drawn:?}"
        );
    }

    #[test]
    fn tool_call_after_thinking_keeps_its_pair_header_and_gate_stamp() {
        let (mut app, id) = fixture();
        let thinking = reasoning(id, 1, Status::Done, 2);
        let mut call = block(
            id,
            2,
            BlockKind::ToolCall,
            Role::Model,
            Status::Done,
            r#"{"command":"cargo test"}"#,
        );
        call.tool_name = Some("shell_write".to_string());
        call.tool_input = Some(r#"{"command":"cargo test"}"#.to_string());
        call.summary = Some("jev-1.13 🌊 ✓ .97".to_string());
        let mut res = block(id, 3, BlockKind::ToolResult, Role::Tool, Status::Done, "ok");
        res.tool_name = Some("shell_write".to_string());
        res.tool_call_id = Some(call.id);
        snapshot(&mut app, id, vec![thinking, call, res]);

        let drawn = text_of(&transcript_all_lines(&mut app, 96));
        let header = drawn
            .iter()
            .find(|line| line.starts_with("─ coder · shell_write ─"))
            .unwrap_or_else(|| panic!("expected ToolCall header after Thinking: {drawn:?}"));
        assert!(
            !header.contains("cargo test"),
            "command should render below the divider: {header:?}"
        );
        assert!(
            header.contains("deepseek-v4 · jev-1.13 🌊 ✓ .97 · "),
            "expected chat model left of gate stamp on ToolCall header: {header:?}"
        );
        assert!(
            drawn.iter().any(|line| line == "cargo test"),
            "expected command body below header: {drawn:?}"
        );
    }

    #[test]
    fn model_divider_before_time_carries_council_summary_and_keeps_thinking_stub() {
        let (mut app, id) = fixture();
        let mut thinking = reasoning(id, 1, Status::Done, 3);
        thinking.summary = Some("check the crate layout".to_string());
        let mut answer = block(id, 2, BlockKind::Text, Role::Model, Status::Done, "All set.");
        answer.summary = Some("🌊 · 31.4t/s · H ▂▃▅".to_string());
        snapshot(&mut app, id, vec![thinking, answer]);

        let drawn = text_of(&transcript_all_lines(&mut app, 96));
        assert!(
            drawn[0].starts_with("─ coder ─")
                && drawn[0].contains("deepseek-v4 · 🌊 · 31.4t/s · H ▂▃▅ · "),
            "expected chat model and telemetry before time on divider: {drawn:?}"
        );
        assert_eq!(
            drawn[1], "▸ thinking · 3 lines · check the crate layout",
            "thinking stub must preserve its own summary: {drawn:?}"
        );
        assert_eq!(drawn[2], "All set.", "{drawn:?}");
    }
}
