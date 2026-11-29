//! Time-well card and label text layout via Parley + MSDF.
//!
//! Card bodies and rings are rendered by `well_card.wesl` (SDF) from
//! `WellCardMaterial` uniforms; this module owns the MSDF glyph textures for
//! rim cards, the reading card, and the horizon count label.

use bevy::prelude::*;
use peniko::Brush;

use kaijutsu_client::ContextInfo;
use kaijutsu_types::ContextId;
use kaijutsu_viz::join::Join;
use kaijutsu_viz::layout::Band;

use super::panel::commit_panel_glyphs;
use super::scene::{
    CARD_TEX_H, CARD_TEX_W, Card, CardParams, HorizonLabel, LABEL_TEX_W, READING_TEX_H,
    READING_TEX_W, ReadingCard, TimeWellState, accent_vec4,
};
use crate::shaders::WellCardMaterial;
use crate::text::ShapingFonts;
use crate::text::components::bevy_color_to_brush;
use crate::text::msdf::{FontDataMap, MsdfAtlas, MsdfBlockGlyphs, PositionedGlyph, collect_msdf_glyphs};
use crate::text::shaping::{VelloFont, VelloTextAlign, VelloTextStyle};

/// Inner padding (logical px in the card-texture space).
const PAD: f32 = 14.0;

/// Font size (logical px in the label-texture space) for [`HorizonLabel`] text.
const LABEL_FONT_SIZE: f32 = 24.0;
/// Inner padding (logical px in the label-texture space).
const LABEL_PAD: f32 = 10.0;
/// Font size for the card-face gist line, ~0.75× the smallest badge (fork
/// badge, 12.0 — see `card_text_glyphs`) so it reads smaller than every badge
/// above it, not just the biggest.
const GIST_FONT_SIZE: f32 = 9.0;
/// Heuristic characters-per-wrapped-line budget for the gist line — same
/// "approximate width, not measured" idiom the retired HUD South panel's
/// `SOUTH_LINE_CHARS` used. Deliberately conservative: parley's real glyph
/// widths drive the actual on-screen wrap ([`VelloFont::layout`]'s
/// `break_all_lines`), so `wrap_gist` just needs each pre-wrapped line to be
/// safely short enough that parley never wraps it a second time.
///
/// `pub(super)`: also the per-line budget the selected card's live-tail band
/// uses (`live::sync_selected_card_tail`) — same card width, same tuning.
pub(super) const GIST_LINE_CHARS: usize = 40;
/// Hard cap on wrapped gist lines; content beyond this is ellipsized.
const GIST_MAX_LINES: usize = 2;

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CardTextColors {
    title: Color,
    body: Color,
    paused: Color,
    identity: Color,
}

impl From<&crate::ui::theme::Theme> for CardTextColors {
    fn from(theme: &crate::ui::theme::Theme) -> Self {
        Self { title: theme.fg, body: theme.fg_dim, paused: theme.warning, identity: theme.accent }
    }
}

fn panel_needs_redraw(previous: Option<Entity>, current: Entity, content_changed: bool) -> bool {
    previous != Some(current) || content_changed
}

/// Tail lines shown on the reading card (snapshot on selection change).
const READING_TAIL_LINES: usize = 6;

const READING_BLOCK_HEADER_SIZE: f32 = 8.0;
const READING_BLOCK_BODY_SIZE: f32 = 7.0;

fn word_wrap(text: &str, line_chars: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current = word.to_string();
        } else if current.chars().count() + 1 + word.chars().count() <= line_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current = word.to_string();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Wrap `text` to at most `max_lines` lines of at most `line_chars` characters
/// each, ellipsizing the final kept line when content overflows beyond that.
/// Pure and font-free — a heuristic pre-wrap, not a substitute for parley's
/// real per-glyph wrap, just a worst-case line-count bound. Returns `None` for
/// blank input so callers can skip the whole line box (no reserved blank
/// space) rather than render an empty line.
fn wrap_gist(text: &str, line_chars: usize, max_lines: usize) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || line_chars == 0 || max_lines == 0 {
        return None;
    }
    let mut lines = word_wrap(text, line_chars);
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            if last.chars().count() >= line_chars {
                *last = crate::text::truncate_chars(last, line_chars);
            } else {
                last.push('…');
            }
        }
    }
    if lines.is_empty() { None } else { Some(lines.join("\n")) }
}

/// Reading card specs block (band, keywords, cluster, and track transport),
/// sorted longest-line-first to taper into the corner.
pub fn reading_specs_text(
    d: &super::card::CardData,
    track: Option<&kaijutsu_client::TrackInfo>,
) -> String {
    let keys = if d.keywords.is_empty() {
        "—".to_string()
    } else {
        d.keywords.join(", ")
    };
    let mut lines = vec![
        format!("band     {}", band_label(d.band)),
        format!("keywords {keys}"),
    ];
    if let Some(c) = &d.cluster_label {
        lines.push(format!("cluster  ◇ {c}"));
    }
    if let Some(t) = track {
        let bpm = (60_000_000f64 / t.period_us.max(1) as f64).round() as u64;
        let transport = if t.playing {
            format!("▶ ♩{bpm} · tick {}", t.playhead_tick)
        } else {
            "■ stopped".to_string()
        };
        lines.push(format!("track    ♪ {} {transport}", t.id));
    }
    lines.sort_by_key(|l| std::cmp::Reverse(l.chars().count()));
    format!("SPECS\n{}", lines.join("\n"))
}

fn band_label(band: Band) -> &'static str {
    match band {
        Band::Active => "active",
        Band::Recent => "recent",
    }
}

/// Ancestry chain (`selected ◂ parent ◂ ...`), capped at 6 generations and cycle-safe.
/// Appends `"(root)"` only when `selected` itself has no parent.
pub fn ancestry_text(
    selected: ContextId,
    title_and_parent: impl Fn(ContextId) -> Option<(String, Option<ContextId>)>,
) -> String {
    let mut out = String::from("LINEAGE\n");
    let mut cur = Some(selected);
    let mut depth = 0;
    while let Some(id) = cur {
        let (title, parent) = match title_and_parent(id) {
            Some(tp) => tp,
            None => (id.short(), None),
        };
        if depth == 0 {
            out.push_str(&title);
        } else {
            out.push_str(&format!("\n◂ {title}"));
        }
        depth += 1;
        if depth >= 6 {
            out.push_str("\n◂ …");
            break;
        }
        cur = parent;
        if cur == Some(id) {
            break;
        }
    }
    if depth == 1 {
        out.push_str("\n(root)");
    }
    out
}

/// `WellCardMaterial.params` for a card: `[selected, in_lineage, status, drifting]`.
/// `status` is a float code the shader switches on for the rim FX: pending/none →
/// 0, running → 1 (breathing pulse), done → 2 (no rim), error → 3 (steady red).
/// `drifting` (0/1) gates the drift sheen sweep. Time-based animation reads
/// `globals.time` in the shader.
fn card_params(params: &CardParams) -> Vec4 {
    use kaijutsu_types::Status;
    let status = match params.status {
        Some(Status::Running) => 1.0,
        Some(Status::Done) => 2.0,
        Some(Status::Error) => 3.0,
        _ => 0.0, // None or Pending
    };
    Vec4::new(
        if params.selected { 1.0 } else { 0.0 },
        if params.in_lineage { 1.0 } else { 0.0 },
        status,
        if params.drifting { 1.0 } else { 0.0 },
    )
}

/// Register a layout's fonts and collect its MSDF glyphs at `offset`, colored by
/// `brush`, appending into `out`.
fn collect_field(
    layout: &parley::Layout<Brush>,
    offset: (f64, f64),
    brush: &Brush,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
    out: &mut Vec<PositionedGlyph>,
) {
    for line in layout.lines() {
        for item in line.items() {
            if let parley::PositionedLayoutItem::GlyphRun(gr) = item {
                font_data_map.register(gr.run().font());
            }
        }
    }
    out.extend(collect_msdf_glyphs(layout, &[], brush, offset, atlas));
}

/// Lay out the shared "title/badges up top" header every card face shows —
/// title, the paused marker, model badge, fork badge — appending glyphs into
/// `out` and returning the y-cursor so the caller can keep flowing content
/// below it. Shared by the rim card ([`card_text_glyphs`]) and the reading
/// card ([`reading_card_glyphs`], HUD-melt slice 3): both faces start
/// identically and diverge only below this point (rim: gist/tail/keywords/
/// cluster; reading: the absorbed specs/ancestry/tail blocks), so this is the
/// seam between them, extracted so neither copy can drift from the other.
fn card_header_glyphs(
    card: &Card,
    colors: &CardTextColors,
    font: &VelloFont,
    max_advance: Option<f32>,
    s: f32,
    pad: f32,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
    out: &mut Vec<PositionedGlyph>,
) -> f32 {
    let data = &card.data;
    let mut y = pad + 6.0 * s;

    // ── Title. ──
    let title_brush = bevy_color_to_brush(colors.title);
    let title = font.layout(
        &data.title,
        &VelloTextStyle { font_size: 22.0 * s, line_height: 1.1, ..default() },
        VelloTextAlign::Left,
        max_advance,
    );
    let title_h = title.height();
    collect_field(&title, (pad as f64, y as f64), &title_brush, atlas, font_data_map, out);
    y += title_h + 6.0 * s;

    // Plain text instead of ⏸ / ⑂ glyphs whose MSDF coverage is unverified.
    if data.paused {
        let brush = bevy_color_to_brush(colors.paused);
        let marker = font.layout(
            "PAUSED",
            &VelloTextStyle { font_size: 13.0 * s, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let mh = marker.height();
        collect_field(&marker, (pad as f64, y as f64), &brush, atlas, font_data_map, out);
        y += mh + 4.0 * s;
    }

    if !data.model_badge.is_empty() {
        let brush = bevy_color_to_brush(colors.identity);
        let badge = font.layout(
            &data.model_badge,
            &VelloTextStyle { font_size: 14.0 * s, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let bh = badge.height();
        collect_field(&badge, (pad as f64, y as f64), &brush, atlas, font_data_map, out);
        y += bh + 4.0 * s;
    }

    if let Some(fork) = &data.fork_badge {
        let brush = bevy_color_to_brush(colors.body);
        let label = format!("fork {fork}");
        let l = font.layout(
            &label,
            &VelloTextStyle { font_size: 12.0 * s, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let lh = l.height();
        collect_field(&l, (pad as f64, y as f64), &brush, atlas, font_data_map, out);
        y += lh + 4.0 * s;
    }

    y
}

fn card_text_glyphs(
    card: &Card,
    colors: &CardTextColors,
    font: &VelloFont,
    w: f32,
    h: f32,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
) -> Vec<PositionedGlyph> {
    let s = h / CARD_TEX_H;
    let pad = PAD * s;
    let data = &card.data;
    let max_advance = Some(w - 2.0 * pad);
    let mut out = Vec::new();
    let mut y = card_header_glyphs(card, colors, font, max_advance, s, pad, atlas, font_data_map, &mut out);

    if let Some(preview) = data.preview.as_deref()
        && let Some(wrapped) = wrap_gist(preview, GIST_LINE_CHARS, GIST_MAX_LINES)
        && y < h - pad
    {
        let brush = bevy_color_to_brush(colors.body);
        let l = font.layout(
            &wrapped,
            &VelloTextStyle { font_size: GIST_FONT_SIZE * s, line_height: 1.15, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let lh = l.height();
        collect_field(&l, (pad as f64, y as f64), &brush, atlas, font_data_map, &mut out);
        y += lh + 4.0 * s;
    }

    if let Some(tail_text) = card.tail.as_deref()
        && y < h - pad
    {
        let brush = bevy_color_to_brush(colors.body);
        let l = font.layout(
            tail_text,
            &VelloTextStyle { font_size: GIST_FONT_SIZE * s, line_height: 1.15, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let lh = l.height();
        collect_field(&l, (pad as f64, y as f64), &brush, atlas, font_data_map, &mut out);
        y += lh + 4.0 * s;
    }

    let tail = data.keywords.join(" · ");
    if !tail.is_empty() && y < h - pad {
        let brush = bevy_color_to_brush(colors.body);
        let l = font.layout(
            &tail,
            &VelloTextStyle { font_size: 12.0 * s, line_height: 1.15, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        collect_field(&l, (pad as f64, y as f64), &brush, atlas, font_data_map, &mut out);
    }

    if let Some(cluster) = &data.cluster_label {
        let brush = bevy_color_to_brush(colors.identity);
        let text = format!("◇ {cluster}");
        let l = font.layout(
            &text,
            &VelloTextStyle { font_size: 13.0 * s, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let lh = l.height();
        let fy = h - pad - lh;
        collect_field(&l, (pad as f64, fy as f64), &brush, atlas, font_data_map, &mut out);
    }

    out
}

fn layout_reading_block(
    text: &str,
    colors: &CardTextColors,
    font: &VelloFont,
    max_advance: Option<f32>,
    s: f32,
    pad: f32,
    y: f32,
    y_limit: f32,
    has_header: bool,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
    out: &mut Vec<PositionedGlyph>,
) -> f32 {
    if text.is_empty() || y >= y_limit {
        return y;
    }
    let mut y = y;
    let (header, body) = if has_header {
        match text.split_once('\n') {
            Some((h, b)) => (Some(h), b),
            None => (None, text),
        }
    } else {
        (None, text)
    };
    if let Some(header) = header {
        let l = font.layout(
            header,
            &VelloTextStyle { font_size: READING_BLOCK_HEADER_SIZE * s, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let lh = l.height();
        collect_field(&l, (pad as f64, y as f64), &bevy_color_to_brush(colors.title), atlas, font_data_map, out);
        y += lh + 3.0 * s;
    }
    if !body.is_empty() {
        let l = font.layout(
            body,
            &VelloTextStyle { font_size: READING_BLOCK_BODY_SIZE * s, line_height: 1.3, ..default() },
            VelloTextAlign::Left,
            max_advance,
        );
        let lh = l.height();
        collect_field(&l, (pad as f64, y as f64), &bevy_color_to_brush(colors.body), atlas, font_data_map, out);
        y += lh + 10.0 * s;
    }
    y
}

/// The reading (focus) card's own text composition (HUD-melt slice 3): the
/// shared title/badges header ([`card_header_glyphs`]), then the specs block
/// Render the reading card: specs, ancestry chain, and a deeper tail snapshot
/// (`READING_TAIL_LINES`).
///
/// `tail` is a snapshot refreshed only when selection changes in
/// [`update_reading_card`].
fn reading_card_glyphs(
    card: &Card,
    colors: &CardTextColors,
    join: &Join<ContextId, ContextInfo>,
    track: Option<&kaijutsu_client::TrackInfo>,
    tail: Option<&str>,
    font: &VelloFont,
    w: f32,
    h: f32,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
) -> Vec<PositionedGlyph> {
    let s = h / CARD_TEX_H;
    let pad = PAD * s;
    let max_advance = Some(w - 2.0 * pad);
    let y_limit = h - pad;
    let mut out = Vec::new();
    let mut y = card_header_glyphs(card, colors, font, max_advance, s, pad, atlas, font_data_map, &mut out);

    let specs = reading_specs_text(&card.data, track);
    y = layout_reading_block(
        &specs, colors, font, max_advance, s, pad, y, y_limit, true, atlas, font_data_map, &mut out,
    );

    let ancestry = ancestry_text(card.context_id, |id| {
        join.get(&id).map(|c| (c.id.display_or(Some(c.label.as_str())), c.forked_from))
    });
    y = layout_reading_block(
        &ancestry, colors, font, max_advance, s, pad, y, y_limit, true, atlas, font_data_map, &mut out,
    );

    if let Some(tail_text) = tail {
        layout_reading_block(
            tail_text, colors, font, max_advance, s, pad, y, y_limit, false, atlas, font_data_map, &mut out,
        );
    }

    out
}

/// Rebuilds rim card MSDF text and accent color when dived (`card_text_dirty`
/// forces a full rebuild on zoom-in since text systems skip room-scale frames).
pub fn build_card_scenes(
    theme: Res<crate::ui::theme::Theme>,
    fonts: Res<Assets<VelloFont>>,
    font_handles: Res<ShapingFonts>,
    mut atlas: Option<ResMut<MsdfAtlas>>,
    mut font_data_map: ResMut<FontDataMap>,
    mut materials: ResMut<Assets<WellCardMaterial>>,
    mut state: ResMut<TimeWellState>,
    mut query: Query<(
        Entity,
        &Card,
        &mut MsdfBlockGlyphs,
        &MeshMaterial3d<WellCardMaterial>,
    )>,
    changed: Query<Entity, Changed<Card>>,
    mut last_colors: Local<Option<CardTextColors>>,
) {
    let Some(font) = fonts.get(&font_handles.mono) else {
        return; // font still loading; retry next change, `card_text_dirty` untouched
    };
    let Some(atlas) = atlas.as_deref_mut() else {
        return; // atlas not ready yet; same retry contract
    };
    // Clear the dirty flag once glyphs can be committed for every card.
    let colors = CardTextColors::from(&*theme);
    let rebuild_all = state.card_text_dirty || *last_colors != Some(colors);
    let changed_set: std::collections::HashSet<Entity> = changed.iter().collect();
    for (entity, card, mut msdf, mat_node) in query.iter_mut() {
        if !rebuild_all && !changed_set.contains(&entity) {
            continue;
        }
        // Pure MSDF surface: the build size lives on the card's `UiRttTexture`
        // (set once at spawn); the MSDF pass clears and owns the texture. No
        // vello scene — the shader draws the body.
        let glyphs = card_text_glyphs(card, &colors, font, CARD_TEX_W, CARD_TEX_H, atlas, &mut font_data_map);
        commit_panel_glyphs(&mut msdf, glyphs);

        if let Some(mut mat) = materials.get_mut(&mat_node.0) {
            mat.accent = accent_vec4(&card.data.accent);
        }
    }
    if rebuild_all {
        *last_colors = Some(colors);
        state.card_text_dirty = false;
    }
}

/// Syncs `WellCardMaterial.params` from [`CardParams`] without triggering glyph re-layout.
pub fn sync_card_material_params(
    mut materials: ResMut<Assets<WellCardMaterial>>,
    query: Query<(&CardParams, &MeshMaterial3d<WellCardMaterial>), Changed<CardParams>>,
) {
    for (params, mat_node) in query.iter() {
        if let Some(mut mat) = materials.get_mut(&mat_node.0) {
            mat.params = card_params(params);
        }
    }
}

/// Renders the current selection into the focus reading card on selection change.
pub fn update_reading_card(
    theme: Res<crate::ui::theme::Theme>,
    fonts: Res<Assets<VelloFont>>,
    font_handles: Res<ShapingFonts>,
    mut atlas: Option<ResMut<MsdfAtlas>>,
    mut font_data_map: ResMut<FontDataMap>,
    mut materials: ResMut<Assets<WellCardMaterial>>,
    state: Res<TimeWellState>,
    tracks: Res<super::rays::WellTracks>,
    tails: Res<super::live::ContextTails>,
    palette: Res<crate::view::scene_palette::ScenePalette>,
    cards: Query<&Card>,
    mut reading: Query<
        (Entity, &mut MsdfBlockGlyphs, &MeshMaterial3d<WellCardMaterial>),
        With<ReadingCard>,
    >,
    mut last: Local<Option<ContextId>>,
    mut last_entity: Local<Option<Entity>>,
    mut last_colors: Local<Option<CardTextColors>>,
) {
    let Ok((entity, mut msdf, mat_node)) = reading.single_mut() else {
        return;
    };
    let colors = CardTextColors::from(&*theme);
    if !panel_needs_redraw(*last_entity, entity,
        state.selected != *last || *last_colors != Some(colors) || palette.is_changed()) {
        return;
    }
    let Some(font) = fonts.get(&font_handles.mono) else {
        return;
    };
    if state.selected.is_some() && atlas.is_none() {
        return;
    }
    *last = state.selected;
    *last_entity = Some(entity);
    *last_colors = Some(colors);

    // Build size lives on the focus card's `UiRttTexture` (set at spawn).
    let glyphs = match state
        .selected
        .and_then(|sel| cards.iter().find(|c| c.context_id == sel))
    {
        Some(card) => {
            if let Some(mut mat) = materials.get_mut(&mat_node.0) {
                let accent = accent_vec4(&card.data.accent);
                mat.accent = accent;
                // The focus card is the selection — no selection/lineage ring on it.
                mat.params = Vec4::ZERO;
                // Beveled frame: the accent lifted into HDR on the ring band.
                mat.border = (accent.truncate() * palette.gain_reading_border).extend(1.0);
            }
            match atlas.as_deref_mut() {
                Some(atlas) => {
                    let track = tracks.track_info_of(&card.context_id);
                    let tail = super::live::tail_lines(
                        &tails,
                        card.context_id,
                        READING_TAIL_LINES,
                        GIST_LINE_CHARS,
                    );
                    reading_card_glyphs(
                        card,
                        &colors,
                        &state.join,
                        track,
                        tail.as_deref(),
                        font,
                        READING_TEX_W,
                        READING_TEX_H,
                        atlas,
                        &mut font_data_map,
                    )
                }
                None => Vec::new(),
            }
        }
        None => {
            if let Some(mut mat) = materials.get_mut(&mat_node.0) {
                mat.accent = Vec4::ZERO; // blank plate
                mat.border = Vec4::ZERO; // no frame around nothing
            }
            Vec::new()
        }
    };
    commit_panel_glyphs(&mut msdf, glyphs);
}

/// Lays out dim LDR label text (brush must be passed to both `layout` and
/// `collect_msdf_glyphs` or text renders black).
fn layout_label_text(
    text: &str,
    color: Color,
    font: &VelloFont,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
) -> Vec<PositionedGlyph> {
    if text.is_empty() {
        return Vec::new();
    }
    let brush = bevy_color_to_brush(color);
    let layout = font.layout(
        text,
        &VelloTextStyle { font_size: LABEL_FONT_SIZE, line_height: 1.1, ..default() },
        VelloTextAlign::Middle,
        Some(LABEL_TEX_W - 2.0 * LABEL_PAD),
    );
    for line in layout.lines() {
        for item in line.items() {
            if let parley::PositionedLayoutItem::GlyphRun(gr) = item {
                font_data_map.register(gr.run().font());
            }
        }
    }
    collect_msdf_glyphs(&layout, &[], &brush, (LABEL_PAD as f64, LABEL_PAD as f64), atlas)
}

/// Refresh the [`HorizonLabel`]'s "+N" text only when
/// [`TimeWellState::horizon_count`] actually changes (zero shows a blank
/// panel, not "+0" — nothing has spilled past the horizon). Same font-asset
/// gate as the other label/card builders.
pub fn build_horizon_label(
    theme: Res<crate::ui::theme::Theme>,
    fonts: Res<Assets<VelloFont>>,
    font_handles: Res<ShapingFonts>,
    mut atlas: Option<ResMut<MsdfAtlas>>,
    mut font_data_map: ResMut<FontDataMap>,
    state: Res<TimeWellState>,
    mut query: Query<(Entity, &mut MsdfBlockGlyphs), With<HorizonLabel>>,
    mut last: Local<Option<(usize, Color)>>,
    mut last_entity: Local<Option<Entity>>,
) {
    let Ok((entity, mut msdf)) = query.single_mut() else {
        return;
    };
    if !panel_needs_redraw(*last_entity, entity, *last != Some((state.horizon_count, theme.fg_dim))) {
        return;
    }
    let Some(font) = fonts.get(&font_handles.mono) else {
        return; // font still loading; retry next tick (leaves `last` unset)
    };
    let Some(atlas) = atlas.as_deref_mut() else {
        return;
    };
    *last = Some((state.horizon_count, theme.fg_dim));
    *last_entity = Some(entity);

    let text = if state.horizon_count > 0 {
        format!("+{}", state.horizon_count)
    } else {
        String::new()
    };
    let glyphs = layout_label_text(&text, theme.fg_dim, font, atlas, &mut font_data_map);
    commit_panel_glyphs(&mut msdf, glyphs);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respawned_panel_needs_redraw_with_unchanged_content() {
        let old = Entity::from_raw_u32(1).unwrap();
        let replacement = Entity::from_raw_u32(2).unwrap();
        assert!(!panel_needs_redraw(Some(old), old, false));
        assert!(panel_needs_redraw(Some(old), replacement, false));
        assert!(panel_needs_redraw(Some(old), old, true));
    }

    #[test]
    fn card_text_colors_follow_theme_roles() {
        let mut theme = crate::ui::theme::Theme::default();
        theme.fg = Color::srgb(0.1, 0.2, 0.3);
        theme.fg_dim = Color::srgb(0.4, 0.5, 0.6);
        theme.warning = Color::srgb(0.7, 0.8, 0.9);
        let colors = CardTextColors::from(&theme);
        assert_eq!(colors.title, theme.fg);
        assert_eq!(colors.body, theme.fg_dim);
        assert_eq!(colors.paused, theme.warning);
        assert_eq!(colors.identity, theme.accent);
        let previous = Some(colors);
        theme.fg = Color::srgb(0.9, 0.8, 0.7);
        assert!(previous != Some(CardTextColors::from(&theme)));
        assert!(previous == Some(colors));
    }

    #[test]
    fn horizon_glyphs_use_custom_muted_color() {
        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/fonts/NotoMono-Regular.ttf")).unwrap();
        let font = crate::text::shaping::load_into_font_context(bytes);
        let mut images = Assets::<Image>::default();
        let mut atlas = MsdfAtlas::new(&mut images, 64, 64);
        let mut fonts = FontDataMap::default();
        let glyphs = layout_label_text("+3", Color::srgb(0.2, 0.4, 0.6), &font, &mut atlas, &mut fonts);
        assert!(!glyphs.is_empty());
        assert!(glyphs.iter().all(|glyph| glyph.color == [51, 102, 153, 255]));
    }

    #[test]
    fn wrap_gist_none_for_blank_input() {
        assert_eq!(wrap_gist("", 20, 2), None);
        assert_eq!(wrap_gist("   ", 20, 2), None);
    }

    #[test]
    fn wrap_gist_short_text_passes_through_on_one_line() {
        let w = wrap_gist("a short gist", 40, 2).unwrap();
        assert_eq!(w, "a short gist");
        assert!(!w.contains('…'), "fits on one line, no ellipsis: {w}");
    }

    #[test]
    fn wrap_gist_wraps_to_two_lines_within_budget() {
        // "one two three four" (18 chars) / "five six seven eight" (20 chars)
        // — exactly two lines at line_chars=20, no overflow.
        let text = "one two three four five six seven eight";
        let w = wrap_gist(text, 20, 2).unwrap();
        let lines: Vec<&str> = w.lines().collect();
        assert_eq!(lines.len(), 2, "wraps to exactly two lines: {w:?}");
        for line in &lines {
            assert!(line.chars().count() <= 20, "line over budget: {line:?}");
        }
        assert!(!w.contains('…'), "content fit in two lines, no ellipsis: {w}");
    }

    #[test]
    fn wrap_gist_ellipsizes_when_content_overflows_two_lines() {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let w = wrap_gist(text, 15, 2).unwrap();
        let lines: Vec<&str> = w.lines().collect();
        assert_eq!(lines.len(), 2, "never exceeds max_lines: {w:?}");
        assert!(lines[1].ends_with('…'), "overflow past line 2 is elided: {w:?}");
    }

    #[test]
    fn wrap_gist_respects_max_lines_of_one() {
        let text = "one two three four five six";
        let w = wrap_gist(text, 15, 1).unwrap();
        assert_eq!(w.lines().count(), 1);
        assert!(w.ends_with('…'), "overflow past line 1 is elided: {w:?}");
    }

    // reading_specs_text tests

    fn card_data(band: Band) -> super::super::card::CardData {
        super::super::card::CardData {
            title: "alpha".into(),
            accent: "coder".into(),
            model_badge: "anthropic/claude-opus-4-8".into(),
            fork_badge: Some("full".into()),
            keywords: vec!["rings".into(), "pulse".into()],
            preview: None,
            band,
            forked_from: None,
            cluster_label: None,
            paused: false,
        }
    }

    #[test]
    fn reading_specs_text_omits_the_header_duplicated_lines() {
        let mut d = card_data(Band::Recent);
        d.cluster_label = Some("storage".into());
        let s = reading_specs_text(&d, None);
        assert!(s.starts_with("SPECS\n"), "headed block: {s}");
        assert!(!s.contains("model"), "model lives in the card header: {s}");
        assert!(!s.contains("fork"), "fork lives in the card header: {s}");
        assert!(s.contains("band     recent"), "band kept: {s}");
        assert!(s.contains("keywords rings, pulse"), "keywords kept: {s}");
        assert!(s.contains("cluster  ◇ storage"), "cluster kept: {s}");
    }

    #[test]
    fn reading_specs_text_shows_the_track_line_with_live_transport() {
        let mut t = kaijutsu_client::TrackInfo {
            id: "bass".into(),
            score_context_id: ContextId::from_bytes([9; 16]),
            playing: true,
            playhead_tick: 128,
            period_us: 500_000, // 120 BPM
            beats_per_phrase: 32,
            beat_count: 128,
            last_epoch_ns: 1,
            clock_kind: "system".into(),
            attached: vec![],
        };
        let s = reading_specs_text(&card_data(Band::Active), Some(&t));
        assert!(s.contains("track    ♪ bass ▶ ♩120 · tick 128"), "playing: {s}");

        t.playing = false;
        let s = reading_specs_text(&card_data(Band::Active), Some(&t));
        assert!(s.contains("track    ♪ bass ■ stopped"), "stopped: {s}");
    }

    // ancestry_text tests

    fn ctx(n: u8) -> ContextId {
        ContextId::from_bytes([n; 16])
    }

    #[test]
    fn ancestry_text_single_generation_marks_root() {
        let a = ctx(1);
        let out = ancestry_text(a, |_| Some(("alpha".into(), None)));
        assert_eq!(out, "LINEAGE\nalpha\n(root)");
    }

    #[test]
    fn ancestry_text_walks_the_chain_newest_first_no_marker_on_itself() {
        let (a, b, c) = (ctx(1), ctx(2), ctx(3));
        let titles: std::collections::HashMap<ContextId, (String, Option<ContextId>)> = [
            (a, ("child".to_string(), Some(b))),
            (b, ("parent".to_string(), Some(c))),
            (c, ("grandparent".to_string(), None)),
        ]
        .into_iter()
        .collect();
        let out = ancestry_text(a, |id| titles.get(&id).cloned());
        // `(root)` only fires when the SELECTED context itself has no parent
        // (see `ancestry_text_single_generation_marks_root`) — reaching an
        // ancestor with no further parent several generations up does not
        // retroactively mark it, a pre-existing quirk of the retired HUD West
        // panel this extraction keeps byte-identical rather than "fixing".
        assert_eq!(out, "LINEAGE\nchild\n◂ parent\n◂ grandparent");
    }

    #[test]
    fn ancestry_text_stops_at_an_ancestor_past_the_event_horizon() {
        // `b` has no join entry (a horizon ancestor — `sync_time_well` never
        // joins those): the chain still prints its short id, but can't
        // recurse further without parent info.
        let (a, b) = (ctx(1), ctx(2));
        let titles: std::collections::HashMap<ContextId, (String, Option<ContextId>)> =
            [(a, ("child".to_string(), Some(b)))].into_iter().collect();
        let out = ancestry_text(a, |id| titles.get(&id).cloned());
        assert_eq!(out, format!("LINEAGE\nchild\n◂ {}", b.short()));
        assert!(!out.contains("(root)"), "stopping short of a parent isn't the same as being one: {out}");
    }

    #[test]
    fn ancestry_text_caps_depth_at_six_generations() {
        let ids: Vec<ContextId> = (1..=8).map(ctx).collect();
        let titles: std::collections::HashMap<ContextId, (String, Option<ContextId>)> = (0..8)
            .map(|i| {
                let parent = ids.get(i + 1).copied();
                (ids[i], (format!("gen{i}"), parent))
            })
            .collect();
        let out = ancestry_text(ids[0], |id| titles.get(&id).cloned());
        assert!(out.ends_with("\n◂ …"), "depth cap trails off: {out}");
        // Header + 6 generations (gen0..gen5) + the ellipsis trailer.
        assert_eq!(out.lines().count(), 8, "header + 6 generations + ellipsis: {out:?}");
    }

    #[test]
    fn ancestry_text_self_parent_breaks_the_walk_without_hanging() {
        // A corrupted lineage (a context listing itself as its own
        // `forked_from`) must not spin forever: the immediate-self-loop
        // guard breaks the walk right after the first entry, same as a
        // genuine root (depth stays 1) — a malformed lineage reads as "no
        // known ancestor" rather than hanging the card.
        let a = ctx(1);
        let out = ancestry_text(a, move |_id| Some(("a".to_string(), Some(a))));
        assert_eq!(out, "LINEAGE\na\n(root)");
    }

    #[test]
    fn ancestry_text_longer_cycle_still_terminates_via_the_depth_cap() {
        // A 2-cycle (a's parent is b, b's parent is a) has no immediate
        // self-loop to catch, so the depth cap is what stops it — same
        // bound as `ancestry_text_caps_depth_at_six_generations`.
        let (a, b) = (ctx(1), ctx(2));
        let out = ancestry_text(a, move |id| {
            if id == a {
                Some(("a".to_string(), Some(b)))
            } else {
                Some(("b".to_string(), Some(a)))
            }
        });
        assert_eq!(out, "LINEAGE\na\n◂ b\n◂ a\n◂ b\n◂ a\n◂ b\n◂ …");
    }
}
