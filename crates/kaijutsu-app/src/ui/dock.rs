//! MSDF-drawn dock bars (North + South).
//!
//! Each dock entity holds `MsdfBlockGlyphs` + `UiRttTexture` + `ImageNode` and
//! renders via the shared MSDF pass. Data-gathering systems write to `DockState`;
//! render systems rebuild glyphs and sparkline geometry on change.

use std::collections::VecDeque;

use bevy::prelude::*;
use crate::text::shaping::{VelloFont, VelloTextAlign, VelloTextStyle};
use crate::text::color_to_rgba8;
use crate::text::msdf::{
    FontDataMap, MsdfAtlas, MsdfBlockGeometry, MsdfBlockGlyphs, PositionedGlyph,
    collect_msdf_glyphs, geometry::{GeometryVertex, rect_quad},
};
use crate::shaders::BlockFxMaterial;
use crate::view::block_render::GpuTextureLimits;
use crate::view::ui_rtt::{UiRttTexture, logical_size};

use crate::cell::ContextSwitchRequested;
use crate::connection::RpcConnectionState;
use crate::connection::actor_plugin::ServerEventMessage;
use crate::input::FocusArea;
use crate::text::sparkline::{SparklineData, build_sparkline_vertices};

/// A dock sparkline — ring-buffer time series with fixed capacity.
#[derive(Clone, Debug)]
pub struct DockSparkline {
    pub data: SparklineData,
    capacity: usize,
}

impl DockSparkline {
    pub fn new(capacity: usize) -> Self {
        Self {
            data: SparklineData {
                values: Vec::with_capacity(capacity),
            },
            capacity,
        }
    }

    /// Push a new sample, evicting the oldest if at capacity.
    pub fn push(&mut self, value: f64) {
        if self.data.values.len() >= self.capacity {
            self.data.values.remove(0);
        }
        self.data.values.push(value);
    }
}
use crate::text::{ShapingFonts, bevy_color_to_brush};
use crate::connection::drift::DriftState;
use crate::ui::theme::Theme;

/// A single text item to draw in a dock.
#[derive(Debug, Clone)]
pub struct DockText {
    pub text: String,
    pub color: Color,
    pub font_size: f32,
}

/// Badge data for a context in the context strip.
#[derive(Debug, Clone)]
pub struct ContextBadgeData {
    pub context_id: kaijutsu_types::ContextId,
    pub label: String,
    pub is_active: bool,
}

/// Context strip state for the South dock.
#[derive(Debug, Clone, Default)]
pub struct ContextsState {
    pub badges: Vec<ContextBadgeData>,
    pub overflow_count: usize,
    pub staged_count: usize,
    pub notification: Option<(String, String)>, // (source_ctx, preview)
}

/// Active context's performer mark and name for the North dock header.
#[derive(Debug, Clone)]
pub struct PerformerBadge {
    pub name: String,
    pub mark: Color,
}

impl Default for PerformerBadge {
    fn default() -> Self {
        Self {
            name: String::new(),
            mark: Color::NONE,
        }
    }
}

/// Resource driving both dock renders.
#[derive(Resource)]
pub struct DockState {
    // North dock
    pub title: DockText,
    pub event_pulse: DockText,
    /// Ambient HUD signal for `GlobalErrorQueue` (context-free RPC/config errors).
    pub global_errors: DockText,
    pub connection: DockText,
    pub performer: PerformerBadge,

    // North dock sparklines
    pub event_spark: DockSparkline,
    pub activity_spark: DockSparkline,

    // South dock
    pub mode: DockText,
    pub model_badge: DockText,
    pub context_usage: DockText,
    pub agent_activity: DockText,
    pub block_activity: DockText,
    pub background_jobs: DockText,
    /// Roster presence summary (`<bound>● <recent>◐`); empty when disconnected or stale.
    pub presence: DockText,
    pub hints: DockText,
    pub contexts: ContextsState,
    /// True on fleet views (`Room`, `Heroic`, `Boards`) to skip rendering
    /// context-bound widgets while keeping data-gathering running.
    pub detached: bool,
}

impl Default for DockState {
    fn default() -> Self {
        Self {
            title: DockText {
                text: "会術 Kaijutsu".into(),
                color: Color::WHITE, // overridden by theme in render
                font_size: 26.0,
            },
            event_pulse: DockText {
                text: "quiet".into(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            global_errors: DockText {
                text: String::new(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            connection: DockText {
                text: "Connecting...".into(),
                color: Color::WHITE,
                font_size: 16.0,
            },
            performer: PerformerBadge::default(),
            event_spark: DockSparkline::new(40),
            activity_spark: DockSparkline::new(40),
            mode: DockText {
                text: "INPUT".into(),
                color: Color::WHITE,
                font_size: 16.0,
            },
            model_badge: DockText {
                text: "—".into(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            context_usage: DockText {
                text: "—".into(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            agent_activity: DockText {
                text: String::new(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            block_activity: DockText {
                text: String::new(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            background_jobs: DockText {
                text: String::new(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            presence: DockText {
                text: String::new(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            hints: DockText {
                text: "Esc Enter: submit │ Ctrl+Z: shell │ Esc Esc: dismiss".into(),
                color: Color::WHITE,
                font_size: 13.0,
            },
            contexts: ContextsState::default(),
            detached: false,
        }
    }
}

/// Click hit regions for the South dock (context badges).
#[derive(Resource, Default)]
pub struct DockHitRegions {
    /// (x_min, x_max, context_id) in dock-local coordinates.
    pub south_regions: Vec<(f32, f32, kaijutsu_types::ContextId)>,
}

/// Marker for the North dock entity.
#[derive(Component, Debug, Reflect)]
#[reflect(Component)]
pub struct NorthDock;

/// Marker for the South dock entity.
#[derive(Component, Debug, Reflect)]
#[reflect(Component)]
pub struct SouthDock;

/// Collects MSDF glyphs for one run of dock text at `(x, y)` and returns advance width.
pub(crate) fn collect_dock_text_glyphs(
    glyphs: &mut Vec<PositionedGlyph>,
    text: &str,
    x: f64,
    y: f64,
    font_size: f32,
    font: &VelloFont,
    brush: &peniko::Brush,
    atlas: &mut MsdfAtlas,
    font_data_map: &mut FontDataMap,
) -> f64 {
    if text.is_empty() {
        return 0.0;
    }

    let style = VelloTextStyle {
        font_size,
        ..default()
    };
    let layout = font.layout(text, &style, VelloTextAlign::Left, None);

    for line in layout.lines() {
        for item in line.items() {
            if let parley::PositionedLayoutItem::GlyphRun(gr) = item {
                font_data_map.register(gr.run().font());
            }
        }
    }

    glyphs.extend(collect_msdf_glyphs(&layout, &[], brush, (x, y), atlas));

    layout.width() as f64
}

pub(crate) fn measure_text(text: &str, font_size: f32, font: &VelloFont) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let style = VelloTextStyle {
        font_size,
        ..default()
    };
    let layout = font.layout(text, &style, VelloTextAlign::Left, None);
    layout.width() as f64
}

fn append_dock_sparkline(
    vertices: &mut Vec<GeometryVertex>,
    data: &SparklineData,
    width: f64,
    height: f64,
    x: f64,
    y: f64,
    line_color: Color,
    fill_alpha: f32,
) {
    vertices.extend(build_sparkline_vertices(
        data,
        width as f32,
        height as f32,
        2.0,
        (x as f32, y as f32),
        color_to_rgba8(line_color),
        Some(color_to_rgba8(line_color.with_alpha(fill_alpha))),
    ));
}

pub(crate) const PERFORMER_MARK_SIZE: f64 = 8.0;
pub(crate) const PERFORMER_MARK_NAME_GAP: f64 = 6.0;
pub(crate) const PERFORMER_BADGE_GAP: f64 = 16.0;
pub(crate) const PERFORMER_NAME_FONT_SIZE: f32 = 13.0;

// UI-lane saturation/lightness (< 1.0 so the mark stays LDR).
const PERFORMER_MARK_SATURATION: f32 = 0.55;
const PERFORMER_MARK_LIGHTNESS: f32 = 0.62;

pub(crate) fn performer_mark_color(name: &str) -> Color {
    Color::LinearRgba(crate::view::scene_palette::identity_color_linear(
        name,
        PERFORMER_MARK_SATURATION,
        PERFORMER_MARK_LIGHTNESS,
    ))
}

pub(crate) fn performer_badge(
    screen: crate::ui::screen::Screen,
    performer: Option<&str>,
) -> PerformerBadge {
    use crate::ui::screen::Screen;

    if screen != Screen::Conversation {
        return PerformerBadge::default();
    }
    let Some(name) = performer.filter(|name| !name.is_empty()) else {
        return PerformerBadge::default();
    };
    PerformerBadge {
        name: name.to_string(),
        mark: performer_mark_color(name),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PerformerBadgeLayout {
    pub mark_x: f64,
    pub name_x: f64,
}

/// Places the performer badge after `title_right`, returning `None` if it doesn't fit.
pub(crate) fn performer_badge_layout(
    title_right: f64,
    name_width: f64,
    right_limit: f64,
) -> Option<PerformerBadgeLayout> {
    let mark_x = title_right + PERFORMER_BADGE_GAP;
    let name_x = mark_x + PERFORMER_MARK_SIZE + PERFORMER_MARK_NAME_GAP;
    (name_x + name_width <= right_limit - PERFORMER_BADGE_GAP).then_some(PerformerBadgeLayout {
        mark_x,
        name_x,
    })
}

pub fn spawn_docks(
    mut commands: Commands,
    theme: Res<Theme>,
    mut fx_materials: ResMut<Assets<BlockFxMaterial>>,
    tiling_root: Query<Entity, With<super::tiling_reconciler::TilingRoot>>,
) {
    let Ok(root) = tiling_root.single() else {
        return;
    };

    // Composite premultiplied RTT textures via BlockFxMaterial; ImageNode is kept
    // transparent as a handle slot for resize_rtt_texture.
    let north = commands
        .spawn((
            NorthDock,
            Node {
                width: Val::Percent(100.0),
                height: Val::Px(40.0),
                ..default()
            },
            BorderColor::all(theme.border),
            ImageNode::default().with_color(Color::NONE).with_mode(NodeImageMode::Stretch),
            MaterialNode(fx_materials.add(BlockFxMaterial::default())),
            MsdfBlockGlyphs::default(),
            MsdfBlockGeometry::default(),
            UiRttTexture::default(),
            GlobalZIndex(crate::constants::ZLayer::HUD),
        ))
        .id();
    commands.entity(root).insert_children(0, &[north]);

    // South dock — appended (after ContentArea)
    let south = commands
        .spawn((
            SouthDock,
            Node {
                width: Val::Percent(100.0),
                height: Val::Px(32.0),
                border: UiRect::top(Val::Px(1.0)),
                ..default()
            },
            BorderColor::all(theme.border),
            ImageNode::default().with_color(Color::NONE).with_mode(NodeImageMode::Stretch),
            MaterialNode(fx_materials.add(BlockFxMaterial::default())),
            MsdfBlockGlyphs::default(),
            UiRttTexture::default(),
            GlobalZIndex(crate::constants::ZLayer::HUD),
        ))
        .id();
    commands.entity(root).add_child(south);
}

fn sync_dock_borders(
    theme: Res<Theme>,
    mut borders: Query<&mut BorderColor, Or<(With<NorthDock>, With<SouthDock>)>>,
) {
    if theme.is_changed() {
        for mut border in &mut borders {
            *border = BorderColor::all(theme.border);
        }
    }
}

// ============================================================================
// RENDER SYSTEMS (PostUpdate, after Layout)
// ============================================================================

/// Render the North dock scene: title (left), pulse + connection (right).
pub fn render_north_dock(
    dock_state: Res<DockState>,
    theme: Res<Theme>,
    fonts: Res<Assets<VelloFont>>,
    font_handles: Res<ShapingFonts>,
    mut query: Query<
        (
            &mut MsdfBlockGlyphs,
            &mut MsdfBlockGeometry,
            &mut UiRttTexture,
            &ComputedNode,
        ),
        With<NorthDock>,
    >,
    mut atlas: Option<ResMut<MsdfAtlas>>,
    mut font_data_map: ResMut<FontDataMap>,
) {
    let Ok((mut msdf_glyphs, mut msdf_geometry, mut rtt, computed)) = query.single_mut() else {
        return;
    };

    // Rebuild on data/theme change or when the dock changed width (right-aligned
    // groups must reflow; a stale-width glyph layout would otherwise stretch
    // onto the resized texture).
    // ComputedNode is physical px; the dock scene builds in logical.
    let logical_width = logical_size(computed).x;
    let width_changed = (rtt.built_width - logical_width).abs() > 0.5;
    if !dock_state.is_changed() && !theme.is_changed() && !width_changed {
        return;
    }

    let Some(font) = fonts.get(&font_handles.mono) else {
        return;
    };
    let Some(ref mut atlas) = atlas else {
        return;
    };

    let mut glyphs: Vec<PositionedGlyph> = Vec::new();
    let mut geometry: Vec<GeometryVertex> = Vec::new();
    let width = logical_width as f64;

    // Insets: 16px horizontal, 6px vertical
    let pad_h = 16.0_f64;
    let pad_v = 6.0_f64;

    // Left group: title (CJK font for kanji, falls back to mono)
    let title_font = fonts.get(&font_handles.cjk).unwrap_or(font);
    let title_brush = bevy_color_to_brush(theme.accent);
    collect_dock_text_glyphs(
        &mut glyphs,
        &dock_state.title.text,
        pad_h,
        pad_v,
        dock_state.title.font_size,
        title_font,
        &title_brush,
        atlas,
        &mut font_data_map,
    );

    // Right group: sparklines + pulse + gap + connection (right-aligned)
    let gap = 12.0_f64;
    let conn_brush = bevy_color_to_brush(dock_state.connection.color);
    let conn_w = measure_text(
        &dock_state.connection.text,
        dock_state.connection.font_size,
        font,
    );

    let pulse_brush = bevy_color_to_brush(dock_state.event_pulse.color);
    let pulse_w = measure_text(
        &dock_state.event_pulse.text,
        dock_state.event_pulse.font_size,
        font,
    );

    // Ambient GlobalErrorQueue signal — sits between the pulse and the
    // connection status; empty (width 0) when the queue has nothing to show,
    // so it costs no space when there's nothing wrong.
    let errors_brush = bevy_color_to_brush(dock_state.global_errors.color);
    let errors_w = measure_text(
        &dock_state.global_errors.text,
        dock_state.global_errors.font_size,
        font,
    );

    // Sparkline dimensions. The activity sparkline samples the ACTIVE
    // context's running blocks, so it drops out while the HUD is detached
    // (`DockState::detached`); the event sparkline is kernel-wide and stays.
    let spark_w = 80.0_f64;
    let spark_h = 20.0_f64;
    let spark_gap = 8.0_f64;
    let sparks_total = if dock_state.detached {
        spark_w + gap
    } else {
        spark_w + spark_gap + spark_w + gap
    };

    let right_total = sparks_total + pulse_w + gap + errors_w + gap + conn_w;
    let right_x = (width - pad_h - right_total).max(pad_h);

    // Draw sparklines
    let spark_y = (36.0 - spark_h) / 2.0; // vertically center in 36px dock

    // Conversation header: the active performer's identity mark and name,
    // right of the title. One unit — drawn whole or omitted whole — so a
    // narrow dock never shows a mark without its name, and the badge keeps a
    // gap of clearance before the right group so the two never overlap.
    let title_w = measure_text(&dock_state.title.text, dock_state.title.font_size, title_font);
    let name_w = measure_text(&dock_state.performer.name, PERFORMER_NAME_FONT_SIZE, font);
    if !dock_state.performer.name.is_empty()
        && let Some(badge) = performer_badge_layout(pad_h + title_w, name_w, right_x)
    {
        geometry.extend(rect_quad(
            badge.mark_x,
            spark_y + (spark_h - PERFORMER_MARK_SIZE) * 0.5,
            PERFORMER_MARK_SIZE,
            PERFORMER_MARK_SIZE,
            color_to_rgba8(dock_state.performer.mark),
        ));
        collect_dock_text_glyphs(
            &mut glyphs,
            &dock_state.performer.name,
            badge.name_x,
            pad_v + 4.0, // the small text class, same offset as the pulse
            PERFORMER_NAME_FONT_SIZE,
            font,
            &bevy_color_to_brush(theme.fg_dim),
            atlas,
            &mut font_data_map,
        );
    }
    append_dock_sparkline(
        &mut geometry,
        &dock_state.event_spark.data,
        spark_w,
        spark_h,
        right_x,
        spark_y,
        theme.accent,
        0.15,
    );
    if !dock_state.detached {
        append_dock_sparkline(
            &mut geometry,
            &dock_state.activity_spark.data,
            spark_w,
            spark_h,
            right_x + spark_w + spark_gap,
            spark_y,
            theme.fg_dim,
            0.10,
        );
    }

    let text_right_x = right_x + sparks_total;

    if !dock_state.event_pulse.text.is_empty() {
        collect_dock_text_glyphs(
            &mut glyphs,
            &dock_state.event_pulse.text,
            text_right_x,
            pad_v + 4.0, // slightly lower for smaller text
            dock_state.event_pulse.font_size,
            font,
            &pulse_brush,
            atlas,
            &mut font_data_map,
        );
    }

    if !dock_state.global_errors.text.is_empty() {
        collect_dock_text_glyphs(
            &mut glyphs,
            &dock_state.global_errors.text,
            text_right_x + pulse_w + gap,
            pad_v + 4.0, // same size class as the pulse text, same offset
            dock_state.global_errors.font_size,
            font,
            &errors_brush,
            atlas,
            &mut font_data_map,
        );
    }

    collect_dock_text_glyphs(
        &mut glyphs,
        &dock_state.connection.text,
        text_right_x + pulse_w + gap + errors_w + gap,
        pad_v,
        dock_state.connection.font_size,
        font,
        &conn_brush,
        atlas,
        &mut font_data_map,
    );

    // Fill both, bump once: sparkline triangles ride the glyph version (see
    // `MsdfBlockGeometry`'s doc comment for why it has no counter of its own).
    msdf_geometry.vertices = geometry;
    msdf_glyphs.glyphs = glyphs;
    msdf_glyphs.version = msdf_glyphs.version.wrapping_add(1).max(1);
    let logical = logical_size(computed);
    rtt.built_width = logical.x;
    rtt.built_height = logical.y;
}

/// Render the South dock scene.
///
/// Layout: `[mode] [activity] [model] [contexts] [presence] [context_usage] [hints]`
pub fn render_south_dock(
    dock_state: Res<DockState>,
    theme: Res<Theme>,
    fonts: Res<Assets<VelloFont>>,
    font_handles: Res<ShapingFonts>,
    mut query: Query<(&mut MsdfBlockGlyphs, &mut UiRttTexture, &ComputedNode), With<SouthDock>>,
    mut hit_regions: ResMut<DockHitRegions>,
    mut atlas: Option<ResMut<MsdfAtlas>>,
    mut font_data_map: ResMut<FontDataMap>,
) {
    let Ok((mut msdf_glyphs, mut rtt, computed)) = query.single_mut() else {
        return;
    };

    // ComputedNode is physical px; the dock scene builds in logical.
    let logical_width = logical_size(computed).x;
    let width_changed = (rtt.built_width - logical_width).abs() > 0.5;
    if !dock_state.is_changed() && !theme.is_changed() && !width_changed {
        return;
    }

    let Some(font) = fonts.get(&font_handles.mono) else {
        return;
    };
    let Some(ref mut atlas) = atlas else {
        return;
    };

    let mut glyphs: Vec<PositionedGlyph> = Vec::new();
    let width = logical_width as f64;
    hit_regions.south_regions.clear();

    // Insets: 12px horizontal, 4px vertical
    let pad_h = 12.0_f64;
    let pad_v = 4.0_f64;
    let gap = 12.0_f64;

    // === Left group: mode ===
    let mut x = pad_h;

    let mode_brush = bevy_color_to_brush(dock_state.mode.color);
    let mode_w = collect_dock_text_glyphs(
        &mut glyphs,
        &dock_state.mode.text,
        x,
        pad_v,
        dock_state.mode.font_size,
        font,
        &mode_brush,
        atlas,
        &mut font_data_map,
    );
    x += mode_w + gap;

    // Reserve ledger hints first. Context badges and their click targets must
    // stop together before reaching the right group.
    let hints_brush = bevy_color_to_brush(theme.fg_dim);
    let hints_w = measure_text(&dock_state.hints.text, dock_state.hints.font_size, font);
    let hints_x = (width - pad_h - hints_w).max(x);
    let mut right_x = hints_x;
    for item in [
        (!dock_state.detached).then_some(&dock_state.context_usage),
        Some(&dock_state.presence),
    ].into_iter().flatten().filter(|item| !item.text.is_empty()) {
        let start = right_x - gap - measure_text(&item.text, item.font_size, font);
        if start < x {
            continue;
        }
        collect_dock_text_glyphs(
            &mut glyphs, &item.text, start, pad_v, item.font_size, font,
            &bevy_color_to_brush(item.color), atlas, &mut font_data_map,
        );
        right_x = start;
    }

    collect_dock_text_glyphs(
        &mut glyphs,
        &dock_state.hints.text,
        hints_x,
        pad_v,
        dock_state.hints.font_size,
        font,
        &hints_brush,
        atlas,
        &mut font_data_map,
    );

    if !dock_state.detached {
        let mut draw = |text: &str, start: f64, size: f32, color: Color| {
            if text.is_empty() || start + gap + measure_text(text, size, font) > right_x {
                return None;
            }
            let w = collect_dock_text_glyphs(
                &mut glyphs, text, start, pad_v, size, font,
                &bevy_color_to_brush(color), atlas, &mut font_data_map,
            );
            Some(start + w)
        };
        for item in [&dock_state.agent_activity, &dock_state.block_activity, &dock_state.background_jobs, &dock_state.model_badge] {
            if let Some(end) = draw(&item.text, x, item.font_size, item.color) {
                x = end + gap;
            }
        }

        let ctx = &dock_state.contexts;
        if let Some((source, preview)) = &ctx.notification {
            let notice = format!("← @{source}: \"{preview}\"");
            draw(&notice, x, 11.0, theme.accent);
        } else {
            let badge_gap = 8.0_f64;
            for badge in &ctx.badges {
                let (label, color) = if badge.is_active {
                    (format!("[{}]", badge.label), theme.accent)
                } else {
                    (badge.label.clone(), theme.fg_dim)
                };
                let Some(end) = draw(&label, x, 11.0, color) else { break };
                hit_regions.south_regions.push((x as f32, end as f32, badge.context_id));
                x = end + badge_gap;
            }
            let overflow = ctx.overflow_count + ctx.badges.len() - hit_regions.south_regions.len();
            if overflow > 0 && let Some(end) = draw(&format!("+{overflow}"), x, 11.0, theme.fg_dim) {
                x = end + badge_gap;
            }
            if ctx.staged_count > 0 {
                draw(&format!("·{} staged", ctx.staged_count), x, 11.0, theme.fg_dim);
            }
        }
    }

    msdf_glyphs.glyphs = glyphs;
    msdf_glyphs.version = msdf_glyphs.version.wrapping_add(1).max(1);
    let logical = logical_size(computed);
    rtt.built_width = logical.x;
    rtt.built_height = logical.y;
}

/// Size each dock's render texture to its laid-out node (physical pixels) and
/// repoint the `ImageNode` when it changes. Mirrors `block_render`'s resize but
/// sizes from `ComputedNode` (full-width bar) rather than measured content.
pub fn resize_dock_textures(
    mut query: Query<
        (
            &ComputedNode,
            &mut UiRttTexture,
            &mut ImageNode,
            &MaterialNode<BlockFxMaterial>,
        ),
        Or<(With<NorthDock>, With<SouthDock>)>,
    >,
    text_metrics: Res<crate::text::TextMetrics>,
    gpu_limits: Res<GpuTextureLimits>,
    mut images: ResMut<Assets<Image>>,
    mut fx_materials: ResMut<Assets<BlockFxMaterial>>,
) {
    let scale = text_metrics.scale_factor;
    let max_dim = gpu_limits.max_texture_dim;

    for (computed, mut texture, mut image_node, mat_node) in query.iter_mut() {
        // ComputedNode is physical px; resize_rtt_texture expects logical.
        let size = logical_size(computed);
        let resized = crate::view::ui_rtt::resize_rtt_texture(
            &mut texture,
            &mut image_node,
            size.x,
            size.y,
            scale,
            max_dim,
            &mut images,
        );
        // The material draws the texture on screen (the ImageNode is a
        // non-drawing handle slot) — repoint it at the fresh allocation.
        if resized && let Some(mut mat) = fx_materials.get_mut(&mat_node.0) {
            mat.texture = texture.image.clone();
        }
    }
}

// ============================================================================
// CLICK HANDLER
// ============================================================================

/// Handle clicks on context badges in the South dock.
pub fn handle_dock_click(
    mouse: Res<ButtonInput<MouseButton>>,
    windows: Query<&Window>,
    south_dock: Query<(&ComputedNode, &GlobalTransform), With<SouthDock>>,
    hit_regions: Res<DockHitRegions>,
    mut switch_writer: MessageWriter<ContextSwitchRequested>,
) {
    if !mouse.just_pressed(MouseButton::Left) {
        return;
    }

    let Ok(window) = windows.single() else {
        return;
    };
    let Some(cursor_pos) = window.cursor_position() else {
        return;
    };
    let Ok((computed, global_transform)) = south_dock.single() else {
        return;
    };

    // Convert cursor to dock-local coordinates. The UI transform and
    // ComputedNode are physical px; cursor_position() and the hit regions
    // (built in the logical-space scene) are logical — convert to logical.
    let inv = computed.inverse_scale_factor();
    let dock_global = global_transform.translation() * inv;
    let dock_size = logical_size(computed);
    // UI node origin is at the center of the node in global transform
    let local_x = cursor_pos.x - (dock_global.x - dock_size.x / 2.0);
    let local_y = cursor_pos.y - (dock_global.y - dock_size.y / 2.0);

    // Check if within dock bounds
    if local_x < 0.0 || local_x > dock_size.x || local_y < 0.0 || local_y > dock_size.y {
        return;
    }

    // Check hit regions
    for &(x_min, x_max, context_id) in &hit_regions.south_regions {
        if local_x >= x_min && local_x <= x_max {
            info!("Context badge clicked: {}", context_id.short());
            switch_writer.write(ContextSwitchRequested { context_id });
            return;
        }
    }
}

// ============================================================================
// DATA-GATHERING SYSTEMS (write to DockState)
// ============================================================================

/// Detach the HUD from the active context on fleet views (see
/// [`DockState::detached`]). `Editor` and `Diff` render content from the
/// active context and keep the HUD attached.
pub(crate) fn hud_detached(screen: crate::ui::screen::Screen) -> bool {
    use crate::ui::screen::Screen;
    matches!(screen, Screen::Room | Screen::Heroic | Screen::Boards)
}

/// The mode slot's label while the room owns the viewport: where you are,
/// not a vim mode — the zoomed station's engraved-nameplate label, or "ROOM"
/// at the carousel level.
pub(crate) fn room_slot_label(zoomed: Option<crate::view::room::nav::Station>) -> &'static str {
    match zoomed {
        Some(station) => station.label(),
        None => "ROOM",
    }
}

/// Keep [`DockState::detached`] in sync with the active screen. Writes only
/// on a real transition so an idle frame never dirties `DockState` (both
/// dock renders rebuild on its change detection).
pub fn sync_hud_detach(
    screen: Res<State<crate::ui::screen::Screen>>,
    mut dock: ResMut<DockState>,
) {
    let want = hud_detached(*screen.get());
    if dock.detached != want {
        dock.detached = want;
    }
}

/// Update mode widget text from vim state + focus area + screen.
///
/// When the user is in a text-editing surface (Compose/Dialog), shows the vim
/// editing mode (NORMAL/INSERT/VISUAL). Otherwise shows the app-level mode.
/// All labels come from the `mode_label_*` fields of `theme.toml` (kernel-owned,
/// fetched over RPC from the kernel) — except the detached `Room` screen,
/// whose slot shows *where you are* ([`room_slot_label`]) instead of a vim
/// mode that has no surface behind it there.
pub fn update_mode(
    focus_area: Res<FocusArea>,
    screen: Res<State<crate::ui::screen::Screen>>,
    room: Res<crate::view::room::RoomState>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
    surface: Res<crate::input::focus::ActiveSurface>,
    overlay_q: Query<&crate::view::components::InputOverlay>,
) {
    use crate::ui::screen::Screen;

    // The vim mode of the surface being typed into: chat and shell each
    // keep their own.
    let vim_mode = overlay_q
        .iter()
        .find(|o| o.is_shell() == surface.is_shell())
        .and_then(|o| o.vim_mode.clone());

    let (color, label): (Color, &str) = match screen.get() {
        Screen::Conversation => match focus_area.as_ref() {
            FocusArea::Compose | FocusArea::Dialog => {
                vim_mode_to_dock(&vim_mode, &theme)
            }
            FocusArea::Conversation => (theme.mode_normal, &theme.mode_label_normal),
        },
        Screen::Editor | Screen::Diff => (theme.mode_normal, &theme.mode_label_normal),
        // Detached screens: the slot names the place, not a mode.
        Screen::Room => (theme.accent, room_slot_label(room.zoomed)),
        Screen::Heroic => (theme.accent, "HEROIC"),
        Screen::Boards => (theme.accent, "BOARDS"),
    };

    if dock.mode.text != label || dock.mode.color != color {
        dock.mode.text = label.to_string();
        dock.mode.color = color;
    }
}

/// Map a vim mode string from modalkit to a dock (color, label) pair.
fn vim_mode_to_dock<'a>(vim_mode: &Option<String>, theme: &'a Theme) -> (Color, &'a str) {
    match vim_mode.as_deref() {
        Some(s) if s.contains("INSERT") => (theme.mode_insert, &theme.mode_label_insert),
        Some(s) if s.contains("VISUAL") => (theme.mode_visual, &theme.mode_label_visual),
        Some(s) if s.contains("REPLACE") => (theme.mode_insert, &theme.mode_label_insert),
        _ => (theme.mode_normal, &theme.mode_label_normal),
    }
}

pub(crate) fn classify_connection_error(msg: &str) -> Option<&'static str> {
    if msg.contains("SSH_AUTH_SOCK") {
        Some("\u{26a0} no SSH agent (set SSH_AUTH_SOCK)")
    } else if msg.contains("No SSH keys available") {
        Some("\u{26a0} SSH agent has no keys")
    } else if msg.contains("Key rejected") || msg.contains("No keys accepted") {
        Some("\u{26a0} SSH key rejected by server")
    } else if msg.contains("HOST KEY CHANGED") || msg.contains("Host key verification failed") {
        Some("\u{26a0} SSH host key mismatch")
    } else if msg.contains("Failed to load key") {
        Some("\u{26a0} SSH key load failed")
    } else {
        None
    }
}

/// Update connection widget when RpcConnectionState changes.
pub fn update_connection(
    conn_state: Res<RpcConnectionState>,
    control: Res<crate::agent_control::AgentControl>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    if !conn_state.is_changed() && !control.is_changed() {
        return;
    }

    let (text, color) = if conn_state.connected {
        let status = conn_state
            .identity
            .as_ref()
            .map(|i| format!("\u{2713} @{}", i.username))
            .unwrap_or_else(|| "\u{2713} Connected".to_string());
        let text = match conn_state.kernel_id {
            Some(id) => format!("{status} · {}", kaijutsu_present::context::kernel_label(id)),
            None => status,
        };
        (text, theme.success)
    } else if let Some(label) = conn_state
        .last_error
        .as_deref()
        .and_then(classify_connection_error)
    {
        (label.to_string(), theme.error)
    } else if conn_state.reconnect_attempt > 0 {
        (
            format!(
                "\u{27f3} Reconnecting ({})...",
                conn_state.reconnect_attempt
            ),
            theme.warning,
        )
    } else {
        ("\u{26a0} Disconnected".to_string(), theme.error)
    };

    // The latch is the player's consent; say so wherever the connection is.
    // It takes the warning color: someone else may be driving.
    if control.enabled {
        dock.connection.text = format!("{text} \u{b7} AGENT CONTROL");
        dock.connection.color = theme.warning;
    } else {
        dock.connection.text = text;
        dock.connection.color = color;
    }
}

fn format_global_error_badge(
    count: usize,
    last_operation: &str,
    last_message: &str,
    last_repeat_count: u32,
) -> Option<String> {
    if count == 0 {
        return None;
    }
    let msg = crate::text::truncate_chars(last_message, 40);
    let suffix = if last_repeat_count > 1 {
        format!(" (\u{d7}{last_repeat_count})")
    } else {
        String::new()
    };
    if count == 1 {
        Some(format!("\u{26a0} {last_operation}: {msg}{suffix}"))
    } else {
        Some(format!("\u{26a0} {count} errors (last: {msg}{suffix})"))
    }
}

/// Updates the global-error badge (gates on rendered text diff because
/// `GlobalErrorQueue::gc` mutates change ticks every frame).
pub fn update_global_errors_badge(
    queue: Res<crate::view::components::GlobalErrorQueue>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    let text = match queue.entries.back() {
        Some(last) => format_global_error_badge(
            queue.entries.len(),
            &last.operation,
            &last.message,
            last.repeat_count,
        )
        .unwrap_or_default(),
        None => String::new(),
    };

    if dock.global_errors.text != text {
        dock.global_errors.text = text;
        dock.global_errors.color = theme.error;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_connection_error, count_block_activity, format_background_activity,
        format_block_activity, format_context_usage, format_elapsed_ms, format_global_error_badge,
        clip_to_width, format_presence, format_token_count, hints_with_asks, hints_with_notice, hud_detached,
        room_slot_label,
        BackgroundActivityLevel, PRESENCE_MAX_AGE,
    };
    use crate::ui::theme::Theme;

    #[test]
    fn dock_borders_follow_theme_after_spawn() {
        use bevy::prelude::*;
        use super::{NorthDock, SouthDock, spawn_docks, sync_dock_borders};
        use crate::shaders::BlockFxMaterial;
        use crate::ui::tiling_reconciler::TilingRoot;

        let mut app = App::new();
        app.init_resource::<Theme>();
        app.init_resource::<Assets<BlockFxMaterial>>();
        app.world_mut().spawn((TilingRoot, Node::default()));
        app.add_systems(Startup, spawn_docks);
        app.add_systems(Update, sync_dock_borders);
        app.update();
        let color = Color::srgb(0.2, 0.8, 0.3);
        app.world_mut().resource_mut::<Theme>().border = color;
        app.update();
        let world = app.world_mut();
        let north = world.query_filtered::<&BorderColor, With<NorthDock>>().single(world).unwrap();
        assert_eq!(*north, BorderColor::all(color));
        let south = world.query_filtered::<&BorderColor, With<SouthDock>>().single(world).unwrap();
        assert_eq!(*south, BorderColor::all(color));
    }

    /// The mark's color is a pure function of the performer's name: one
    /// performer keeps one color, and different performers do not share one.
    /// The hue comes from the shared identity rule at this lane's saturation
    /// and lightness, so every channel stays inside sRGB — a mark that reached
    /// HDR would bloom, and dock chrome must not (`docs/newui.md`, "Light").
    #[test]
    fn performer_mark_color_is_deterministic_and_ui_scale() {
        use super::performer_mark_color;

        assert_eq!(
            performer_mark_color("soprano"),
            performer_mark_color("soprano"),
            "one performer, one color",
        );
        let names = ["bass", "drums", "lead", "vox"];
        assert!(
            names
                .windows(2)
                .any(|pair| performer_mark_color(pair[0]) != performer_mark_color(pair[1])),
            "a constant color would satisfy determinism and nothing else",
        );

        for name in ["bass", "drums", "lead", "vox", "", "soprano"] {
            let s = performer_mark_color(name).to_srgba();
            for channel in [s.red, s.green, s.blue, s.alpha] {
                assert!(
                    (0.0..=1.0).contains(&channel),
                    "{name}: {channel} is outside the sRGB range a dock mark may use",
                );
            }
        }
    }

    /// The badge appears on the conversation screen and nowhere else, and an
    /// unrecorded performer gets no mark and no name — the model and the
    /// context label are different facts and never stand in. The badge is a
    /// pure function of this frame's performer, so a switch to a context
    /// without metadata yields the empty badge rather than the previous
    /// identity.
    #[test]
    fn performer_badge_needs_the_conversation_and_a_recorded_performer() {
        use super::{performer_badge, performer_mark_color};
        use crate::ui::screen::Screen;
        use bevy::prelude::Color;

        let shown = performer_badge(Screen::Conversation, Some("soprano"));
        assert_eq!(shown.name, "soprano");
        assert_eq!(shown.mark, performer_mark_color("soprano"));

        // A switch is simply the next frame's performer: the badge names the
        // new one and never carries the previous identity forward.
        let switched = performer_badge(Screen::Conversation, Some("baritone"));
        assert_ne!(shown.name, switched.name);
        assert_ne!(
            performer_badge(Screen::Conversation, None).mark,
            shown.mark,
            "a context with no performer keeps no color, not the old one",
        );

        for screen in [Screen::Room, Screen::Editor, Screen::Diff, Screen::Heroic] {
            let badge = performer_badge(screen, Some("soprano"));
            assert!(
                badge.name.is_empty(),
                "{screen:?} has no conversation header",
            );
            assert_eq!(badge.mark, Color::NONE);
        }

        for missing in [None, Some("")] {
            let badge = performer_badge(Screen::Conversation, missing);
            assert!(badge.name.is_empty(), "{missing:?} records no performer");
            assert_eq!(badge.mark, Color::NONE);
        }
    }

    /// A tight header drops the badge whole: it is placed only when the mark,
    /// its gap and the name all clear the right group's left edge.
    #[test]
    fn performer_badge_is_omitted_when_the_header_is_tight() {
        use super::{
            PERFORMER_BADGE_GAP, PERFORMER_MARK_NAME_GAP, PERFORMER_MARK_SIZE,
            performer_badge_layout,
        };

        let title_right = 120.0;
        let name_width = 60.0;

        let roomy =
            performer_badge_layout(title_right, name_width, 400.0).expect("room to spare");
        assert_eq!(roomy.mark_x, title_right + PERFORMER_BADGE_GAP);
        assert_eq!(
            roomy.name_x,
            roomy.mark_x + PERFORMER_MARK_SIZE + PERFORMER_MARK_NAME_GAP,
        );

        // Exactly enough room still places it; one pixel less does not.
        let needed = roomy.name_x + name_width + PERFORMER_BADGE_GAP;
        assert!(performer_badge_layout(title_right, name_width, needed).is_some());
        assert!(
            performer_badge_layout(title_right, name_width, needed - 1.0).is_none(),
            "the badge must not creep into the right group",
        );

        // A header narrower than the title alone never places it.
        assert!(performer_badge_layout(title_right, name_width, title_right).is_none());
    }

    /// The dock says so while an agent may drive the app, and stops saying so
    /// when the latch is released.
    #[test]
    fn the_connection_text_names_agent_control_while_it_is_on() {
        use super::{update_connection, DockState};
        use crate::agent_control::AgentControl;
        use crate::connection::RpcConnectionState;
        use bevy::ecs::system::RunSystemOnce;
        use bevy::prelude::*;

        let mut world = World::new();
        world.insert_resource(RpcConnectionState::default());
        world.insert_resource(Theme::default());
        world.insert_resource(DockState::default());
        world.insert_resource(AgentControl::new(true));
        world.run_system_once(update_connection).unwrap();
        assert!(world
            .resource::<DockState>()
            .connection
            .text
            .ends_with("AGENT CONTROL"));

        world.insert_resource(AgentControl::new(false));
        world.run_system_once(update_connection).unwrap();
        assert!(!world
            .resource::<DockState>()
            .connection
            .text
            .contains("AGENT CONTROL"));
    }

    #[test]
    fn active_route_never_leaves_context_hit_targets_under_ledger_hints() {
        use bevy::prelude::*;
        let mut fonts = Assets::<super::VelloFont>::default();
        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/fonts/NotoMono-Regular.ttf")).unwrap();
        let mono = fonts.add(crate::text::shaping::load_into_font_context(bytes));
        let mut dock = super::DockState::default();
        dock.model_badge.text = "gateway/org/model-1 (medium)".into();
        dock.agent_activity.text = "turn active".into();
        dock.hints.text = "!2 │ open ledger".into();
        dock.contexts.badges.push(super::ContextBadgeData {
            context_id: kaijutsu_types::ContextId::new(), label: "project-lead".into(), is_active: true,
        });
        let mut app = App::new();
        let mut images = Assets::<Image>::default();
        app.insert_resource(super::MsdfAtlas::new(&mut images, 64, 64))
            .insert_resource(super::ShapingFonts { mono, ..default() }).insert_resource(fonts)
            .insert_resource(dock).init_resource::<super::DockHitRegions>()
            .init_resource::<Theme>().init_resource::<super::FontDataMap>()
            .add_systems(Update, super::render_south_dock);
        let bar = app.world_mut().spawn((
            super::SouthDock, super::UiRttTexture::default(), super::MsdfBlockGlyphs::default(),
            ComputedNode { size: Vec2::new(2000.0, 80.0), inverse_scale_factor: 0.5, ..default() },
        )).id();
        app.update();
        assert_eq!(app.world().resource::<super::DockHitRegions>().south_regions.len(), 1);
        app.world_mut().get_mut::<ComputedNode>(bar).unwrap().size.x = 520.0;
        app.update();
        assert!(app.world().resource::<super::DockHitRegions>().south_regions.is_empty());
    }

    #[test]
    fn active_route_context_badges_clip_by_columns_without_splitting_a_character() {
        use bevy::prelude::*;
        let id = kaijutsu_types::ContextId::new();
        let mut docs = crate::cell::DocumentCache::default();
        docs.install(id, ContextMirror::new(id), None, || "a会術会術会術".into());
        docs.set_active(id);
        let mut app = App::new();
        app.insert_resource(docs).init_resource::<super::DriftState>()
            .init_resource::<Theme>().init_resource::<super::DockState>()
            .add_systems(Update, super::update_contexts);
        app.update();
        let badges = &app.world().resource::<super::DockState>().contexts.badges;
        assert_eq!(badges[0].label, "a会術会術会…");
    }

    #[test]
    fn active_route_dock_shows_the_bound_kernel_and_exact_model() {
        use bevy::prelude::*;
        use crate::connection::{RpcConnectionState, drift::DriftState};
        let id = kaijutsu_types::ContextId::new();
        let mut context = crate::view::time_well::scene::tests::minimal_ctx(id);
        context.provider = "gateway".into();
        context.model = "org/model-1".into();
        context.hud.model_effort = Some("medium".into());
        context.hud.turn_in_flight = true;
        let mut docs = crate::cell::DocumentCache::default();
        docs.install(id, ContextMirror::new(id), None, || "test".into());
        docs.set_active(id);
        let mut connection = RpcConnectionState::default();
        let kernel = kaijutsu_types::KernelId::new();
        connection.kernel_id = Some(kernel);
        connection.connected = true;
        let mut app = App::new();
        app.insert_resource(docs).insert_resource(connection)
            .insert_resource(DriftState { contexts: vec![context], ..Default::default() })
            .insert_resource(crate::agent_control::AgentControl::new(false))
            .init_resource::<Theme>().init_resource::<super::DockState>()
            .add_systems(Update, (super::update_connection, super::update_model_badge));
        app.update();
        let dock = app.world().resource::<super::DockState>();
        assert_eq!(dock.model_badge.text, "gateway/org/model-1 (medium)");
        assert!(dock.connection.text.contains(&format!("kernel {}", kernel.short())));
        assert_eq!(dock.agent_activity.text, "turn active");
        app.world_mut().resource_mut::<RpcConnectionState>().connected = false;
        app.update();
        assert!(app.world().resource::<super::DockState>().agent_activity.text.is_empty());
        app.world_mut().resource_mut::<DriftState>().contexts.clear();
        app.update();
        let dock = app.world().resource::<super::DockState>();
        assert!(!dock.connection.text.contains(&kernel.short()));
        assert_eq!(dock.model_badge.text, "—");
    }

    /// The hints line carries the waiting-ask count on every screen: a
    /// player must see that the instrument is waiting on them without
    /// opening anything.
    #[test]
    fn the_hints_line_leads_with_the_pending_ask_count() {
        assert_eq!(
            hints_with_asks("i: chat", 2),
            "!2 \u{2502} i: chat",
            "the count leads the line, before the keys"
        );
        assert_eq!(hints_with_asks("i: chat", 0), "i: chat", "no asks, no marker");
        assert_eq!(hints_with_asks("", 3), "!3", "no separator with nothing to separate");
        assert_eq!(hints_with_asks("", 0), "");
    }

    /// An approval notice sits behind the count and ahead of the keys — the
    /// count says how many are waiting, the notice says what just happened,
    /// the keys say what to press.
    #[test]
    fn clipping_counts_display_columns_and_never_splits_a_character() {
        use unicode_width::UnicodeWidthStr;
        assert_eq!(clip_to_width("short", 100), "short");
        let exact = "n".repeat(100);
        assert_eq!(clip_to_width(&exact, 100), exact, "exactly the bound is not clipped");
        let over = "n".repeat(101);
        let clipped = clip_to_width(&over, 100);
        assert_eq!(clipped.width(), 100);
        assert!(clipped.ends_with('\u{2026}'));
        // CJK: two columns each. 60 characters are 120 columns.
        let cjk = "\u{627f}".repeat(60);
        let clipped = clip_to_width(&cjk, 100);
        assert!(clipped.width() <= 100, "{}", clipped.width());
        assert_eq!(clipped.width(), 99, "49 wide characters and the ellipsis");
        assert_eq!(clipped.chars().count(), 50);
        // 50 CJK characters are exactly 100 columns and stay whole.
        let fits = "\u{627f}".repeat(50);
        assert_eq!(clip_to_width(&fits, 100), fits);
    }

    #[test]
    fn a_long_notice_is_clipped_to_the_hints_line() {
        let long = "n".repeat(300);
        let line = hints_with_notice("i: chat", 0, Some(&long));
        assert!(line.contains('\u{2026}'), "{line}");
        assert!(line.chars().count() < 120, "{}", line.chars().count());
        let short = hints_with_notice("i: chat", 0, Some("ask 01a04eb6 expired"));
        assert!(short.contains("ask 01a04eb6 expired") && !short.contains('\u{2026}'));
    }

    #[test]
    fn an_approval_notice_rides_the_hints_line_behind_the_count() {
        assert_eq!(
            hints_with_notice("i: chat", 1, Some("ask 01a04eb6 allow once by you")),
            "!1 \u{2502} ask 01a04eb6 allow once by you \u{2502} i: chat"
        );
        // The last ask answered: no count left to lead with.
        assert_eq!(
            hints_with_notice("i: chat", 0, Some("ask 01a04eb6 expired")),
            "ask 01a04eb6 expired \u{2502} i: chat"
        );
        assert_eq!(
            hints_with_notice("i: chat", 2, None),
            "!2 \u{2502} i: chat",
            "no notice, the line is unchanged"
        );
        assert_eq!(
            hints_with_notice("i: chat", 2, Some("")),
            "!2 \u{2502} i: chat",
            "an empty notice is no notice"
        );
    }

    /// The dock's presence summary is allowed to say only what a *current*
    /// feed on a *live* connection supports. Every other condition renders
    /// NOTHING — a bare number has no room beside it to qualify itself, and
    /// a stale or invented count is worse than an empty slot
    /// (`ui::quick_context` is where the honest long form lives).
    #[test]
    fn the_presence_badge_only_speaks_for_a_current_feed() {
        use crate::connection::roster::{parse_roster_index, RosterFeed, RosterFetch};

        let header = "entity_kind\tentity_id\tlabel\tliveness_kind\tlive\thost\tstatus_text\tavailability\trecorded_at";
        let doc = format!(
            "{header}\n\
             principal\t1\tamy\tbound\ttrue\t\t\t\t\n\
             principal\t2\tbob\tbound\tfalse\t\t\t\t\n\
             context\t3\tagent\trecent\ttrue\t\t\t\t\n"
        );
        let parsed = parse_roster_index(&doc).unwrap();

        let mut feed = RosterFeed::default();
        feed.set_for_test(parsed.clone(), RosterFetch::Fresh, 100.0);
        assert_eq!(format_presence(&feed, true, 101.0), "1\u{25cf} 1\u{25d0}");

        // A fresh but empty fleet says nothing rather than "0".
        let mut empty = RosterFeed::default();
        empty.set_for_test(Default::default(), RosterFetch::Fresh, 100.0);
        assert_eq!(format_presence(&empty, true, 101.0), "");

        // Never fetched / no roster / failed: all silent in the dock.
        for state in [
            RosterFetch::Never,
            RosterFetch::NoRoster { detail: "not found".into() },
            RosterFetch::Error { detail: "boom".into() },
        ] {
            let mut bad = RosterFeed::default();
            bad.set_for_test(parsed.clone(), state.clone(), 100.0);
            assert_eq!(
                format_presence(&bad, true, 101.0),
                "",
                "{state:?} must not claim a count"
            );
        }
    }

    /// The disconnect trap: the poll stops, no error ever arrives, and the
    /// feed stays `Fresh` with real rows in it. Both guards must silence the
    /// badge — the connection flag immediately, and the age even if the flag
    /// somehow lied.
    #[test]
    fn a_stale_or_disconnected_feed_renders_no_badge() {
        use crate::connection::roster::{parse_roster_index, RosterFeed, RosterFetch};

        let header = "entity_kind\tentity_id\tlabel\tliveness_kind\tlive\thost\tstatus_text\tavailability\trecorded_at";
        let doc = format!("{header}\nprincipal\t1\tamy\tbound\ttrue\t\t\t\t\n");
        let mut feed = RosterFeed::default();
        feed.set_for_test(parse_roster_index(&doc).unwrap(), RosterFetch::Fresh, 100.0);

        // Connected and recent: the one case that speaks.
        assert_eq!(format_presence(&feed, true, 101.0), "1\u{25cf}");

        // Disconnected, same feed.
        assert_eq!(
            format_presence(&feed, false, 101.0),
            "",
            "a dropped connection must silence the badge at once"
        );

        // Still nominally connected, but nothing has landed in three poll
        // intervals — the poll is wedged or the actor is gone.
        assert_eq!(
            format_presence(&feed, true, 100.0 + PRESENCE_MAX_AGE + 0.1),
            "",
            "a Fresh feed nobody refreshed must expire"
        );
        assert!(
            feed.is_fresh(),
            "the state never moved off Fresh — that is exactly the trap"
        );
    }

    #[test]
    fn hud_detaches_on_fleet_views_only() {
        use crate::ui::screen::Screen;
        for screen in [
            Screen::Conversation,
            Screen::Editor,
            Screen::Room,
            Screen::Diff,
            Screen::Heroic,
            Screen::Boards,
        ] {
            let expect = match screen {
                Screen::Conversation | Screen::Editor | Screen::Diff => false,
                Screen::Room | Screen::Heroic | Screen::Boards => true,
            };
            assert_eq!(hud_detached(screen), expect, "{screen:?}");
        }
    }

    /// The detached mode slot names the place: the zoomed station's
    /// engraved-nameplate label, or "ROOM" at the carousel level.
    #[test]
    fn room_slot_label_names_the_place() {
        use crate::view::room::nav::Station;
        assert_eq!(room_slot_label(None), "ROOM");
        assert_eq!(room_slot_label(Some(Station::TimeWell)), "TIME WELL");
        assert_eq!(room_slot_label(Some(Station::Switchboard)), "SWITCHBOARD");
    }

    #[test]
    fn format_token_count_below_thousand_is_exact() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
    }

    #[test]
    fn format_token_count_thousands_abbreviate() {
        assert_eq!(format_token_count(234_000), "234k");
        assert_eq!(format_token_count(1_500), "1.5k");
    }

    #[test]
    fn format_token_count_millions_abbreviate() {
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(1_200_000), "1.2M");
    }

    /// No usage yet (never completed an LLM call) shows the SAME em-dash
    /// placeholder as the model badge — never a fabricated "0/0" or "0".
    #[test]
    fn format_context_usage_no_usage_is_em_dash() {
        assert_eq!(format_context_usage(None, None), "\u{2014}");
        // Even a stray window with no usage must not claim a fraction —
        // there is no observed fill to show.
        assert_eq!(format_context_usage(None, Some(200_000)), "\u{2014}");
    }

    /// Usage exists but the model's window isn't configured — show the raw
    /// count alone, never guess a denominator to build a fraction/percentage.
    #[test]
    fn format_context_usage_unknown_window_shows_raw_count_only() {
        assert_eq!(format_context_usage(Some(45_231), None), "45.2k");
    }

    #[test]
    fn format_context_usage_known_window_shows_fraction() {
        assert_eq!(format_context_usage(Some(234_000), Some(1_000_000)), "234k/1M");
    }

    /// A genuinely fresh, known-window context (0 used) must render `0/window`,
    /// not fall back to the unknown em-dash — this is the exact distinction
    /// the wire's `-1.0` percentage sentinel exists to protect (0% used is
    /// real data, not an absence).
    #[test]
    fn format_context_usage_zero_used_known_window_is_not_em_dash() {
        assert_eq!(format_context_usage(Some(0), Some(200_000)), "0/200k");
    }

    #[test]
    fn agent_missing_classified() {
        let msg = "SSH: SSH error: SSH agent error: Environment variable \
                   `SSH_AUTH_SOCK` not found";
        assert_eq!(
            classify_connection_error(msg),
            Some("\u{26a0} no SSH agent (set SSH_AUTH_SOCK)")
        );
    }

    #[test]
    fn no_keys_classified() {
        let msg = "SSH: SSH error: No SSH keys available in agent";
        assert_eq!(
            classify_connection_error(msg),
            Some("\u{26a0} SSH agent has no keys")
        );
    }

    #[test]
    fn key_rejected_classified() {
        let msg = "SSH: SSH error: Auth failed: Key rejected by server";
        assert_eq!(
            classify_connection_error(msg),
            Some("\u{26a0} SSH key rejected by server")
        );
    }

    #[test]
    fn host_key_mismatch_classified() {
        let msg = "SSH: SSH error: HOST KEY CHANGED for localhost:2222! ...";
        assert_eq!(
            classify_connection_error(msg),
            Some("\u{26a0} SSH host key mismatch")
        );
    }

    #[test]
    fn key_load_failed_classified() {
        let msg = "SSH: SSH error: Failed to load key: /home/x/.ssh/id_rsa: bad passphrase";
        assert_eq!(
            classify_connection_error(msg),
            Some("\u{26a0} SSH key load failed")
        );
    }

    #[test]
    fn transient_unclassified() {
        // Network-style errors stay unclassified — they fall back to the
        // generic Reconnecting label which is appropriate.
        assert_eq!(
            classify_connection_error("SSH: SSH error: Connection failed: connection refused"),
            None
        );
        assert_eq!(
            classify_connection_error("connect timeout (10s)"),
            None
        );
        assert_eq!(
            classify_connection_error("reconnect backoff (attempt 3, 4.0s remaining)"),
            None
        );
    }

    #[test]
    fn format_elapsed_ms_seconds_only_under_a_minute() {
        assert_eq!(format_elapsed_ms(0), "0s");
        assert_eq!(format_elapsed_ms(59_000), "59s");
    }

    #[test]
    fn format_elapsed_ms_minutes_and_seconds_under_an_hour() {
        assert_eq!(format_elapsed_ms(60_000), "1m00s");
        assert_eq!(format_elapsed_ms(192_000), "3m12s");
    }

    #[test]
    fn format_elapsed_ms_hours_and_minutes_past_an_hour() {
        assert_eq!(format_elapsed_ms(3_600_000), "1h00m");
        assert_eq!(format_elapsed_ms(3_600_000 + 5 * 60_000), "1h05m");
    }

    /// Nothing running, nothing ever finished — the "hidden when idle"
    /// state, same convention `block_activity` uses for its own empty text.
    #[test]
    fn background_activity_idle_when_nothing_running_or_finished() {
        let (text, level) = format_background_activity(0, None, None, None, None, 10_000);
        assert_eq!(text, "");
        assert_eq!(level, BackgroundActivityLevel::Idle);
    }

    /// One process running: singular phrasing, elapsed anchored on its own
    /// start time.
    #[test]
    fn background_activity_one_running_shows_elapsed_since_start() {
        let (text, level) =
            format_background_activity(1, Some(1_000), None, None, None, 1_000 + 5_000);
        assert_eq!(text, "\u{2699} running 5s");
        assert_eq!(level, BackgroundActivityLevel::Running);
    }

    /// Several running: count shown, elapsed anchored on the OLDEST one
    /// (the wire's `oldest_running_started_at`), not an average or the
    /// newest.
    #[test]
    fn background_activity_several_running_shows_count_and_oldest_elapsed() {
        let (text, level) =
            format_background_activity(3, Some(0), None, None, None, 192_000);
        assert_eq!(text, "\u{2699} 3 running (3m12s)");
        assert_eq!(level, BackgroundActivityLevel::Running);
    }

    /// A running process always wins over a stale finished outcome — there
    /// IS something to watch right now, so the last-finished text must not
    /// leak through while something is still going.
    #[test]
    fn background_activity_running_takes_precedence_over_last_finished() {
        let (text, level) = format_background_activity(
            1,
            Some(9_000),
            Some(1_000),
            Some("exited"),
            Some(1),
            10_000,
        );
        assert!(text.starts_with("\u{2699} running"), "got: {text:?}");
        assert_eq!(level, BackgroundActivityLevel::Running);
    }

    /// A clean exit(0) after everything else finished — the "just
    /// succeeded" case, rendered calmly (Finished, not Failed).
    #[test]
    fn background_activity_clean_exit_is_finished_not_failed() {
        let (text, level) =
            format_background_activity(0, None, Some(5_000), Some("exited"), Some(0), 17_000);
        assert_eq!(text, "\u{2699} exited 12s ago");
        assert_eq!(level, BackgroundActivityLevel::Finished);
    }

    /// A nonzero exit is the "just failed" case the dock must call out —
    /// Failed level, exit code visible.
    #[test]
    fn background_activity_nonzero_exit_is_failed_with_code() {
        let (text, level) =
            format_background_activity(0, None, Some(5_000), Some("exited"), Some(1), 17_000);
        assert_eq!(text, "\u{2699} exited(1) 12s ago");
        assert_eq!(level, BackgroundActivityLevel::Failed);
    }

    /// A killed process has no exit code — must read "killed", never a
    /// fabricated exit code.
    #[test]
    fn background_activity_killed_is_failed_with_no_fabricated_code() {
        let (text, level) =
            format_background_activity(0, None, Some(5_000), Some("killed"), None, 17_000);
        assert_eq!(text, "\u{2699} killed 12s ago");
        assert_eq!(level, BackgroundActivityLevel::Failed);
    }

    /// The running -> terminal transition: once `running_count` drops to 0
    /// and a finished outcome is reported, the badge must switch from the
    /// "running" phrasing to the "how did it end" phrasing — never keep
    /// showing "running" past the process's actual completion.
    #[test]
    fn background_activity_transitions_from_running_to_finished() {
        let (running_text, running_level) =
            format_background_activity(1, Some(1_000), None, None, None, 3_000);
        assert_eq!(running_level, BackgroundActivityLevel::Running);
        assert!(running_text.contains("running"));

        let (done_text, done_level) =
            format_background_activity(0, None, Some(4_000), Some("exited"), Some(0), 6_000);
        assert_eq!(done_level, BackgroundActivityLevel::Finished);
        assert!(!done_text.contains("running"), "must not still say 'running' after it finished");
    }

    // ------------------------------------------------------------------
    // format_global_error_badge — GlobalErrorQueue HUD rendering
    // ------------------------------------------------------------------

    #[test]
    fn global_error_badge_empty_queue_shows_nothing() {
        // No errors -> no badge, never a fabricated "0 errors".
        assert_eq!(format_global_error_badge(0, "op", "msg", 1), None);
    }

    #[test]
    fn global_error_badge_single_entry_shows_operation_and_message() {
        assert_eq!(
            format_global_error_badge(1, "config", "theme.toml: bad TOML", 1),
            Some("\u{26a0} config: theme.toml: bad TOML".to_string())
        );
    }

    #[test]
    fn global_error_badge_several_entries_shows_count_and_last_message() {
        assert_eq!(
            format_global_error_badge(3, "context", "create failed", 1),
            Some("\u{26a0} 3 errors (last: create failed)".to_string())
        );
    }

    #[test]
    fn global_error_badge_repeat_count_shows_multiplier_suffix() {
        // GlobalErrorQueue::push collapses exact repeats into one entry with
        // a growing repeat_count rather than consuming new slots — the
        // badge must surface that count, or a reconnect storm just looks
        // like one unremarkable error forever.
        assert_eq!(
            format_global_error_badge(1, "ssh", "no SSH agent", 7),
            Some("\u{26a0} ssh: no SSH agent (\u{d7}7)".to_string())
        );
    }

    #[test]
    fn global_error_badge_single_occurrence_has_no_multiplier_suffix() {
        assert_eq!(
            format_global_error_badge(1, "ssh", "no SSH agent", 1),
            Some("\u{26a0} ssh: no SSH agent".to_string())
        );
    }

    #[test]
    fn global_error_badge_truncates_long_messages() {
        let long = "x".repeat(80);
        let badge = format_global_error_badge(1, "op", &long, 1).unwrap();
        // "⚠ op: " prefix + 40-char truncated message (39 chars + ellipsis).
        let expected_msg = crate::text::truncate_chars(&long, 40);
        assert_eq!(badge, format!("\u{26a0} op: {expected_msg}"));
        assert!(badge.ends_with('…'));
    }

    // ------------------------------------------------------------------
    // count_block_activity — pure counting logic over document state
    // ------------------------------------------------------------------

    use kaijutsu_client::{ContextChange, ContextDelivery, ContextMirror};
    use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, PrincipalId, Status};

    fn test_block_id() -> kaijutsu_types::BlockId {
        kaijutsu_types::BlockId::new(
            kaijutsu_types::ContextId::new(),
            PrincipalId::new(),
            0,
        )
    }

    #[test]
    fn count_block_activity_counts_running_and_error_only() {
        let blocks = vec![
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Running)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Running)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Error)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Done)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Pending)
                .build(),
        ];
        assert_eq!(count_block_activity(&blocks, &Default::default()), (2, 1));
    }

    #[test]
    fn count_block_activity_skips_excluded_blocks_for_both_counters() {
        // Defect 2 (exclusion half): a user-excluded block is the "I've
        // dealt with this" gesture and must not keep nagging the HUD, even
        // though it's still visible (dimmed) in the transcript.
        let blocks = vec![
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Error)
                .excluded(true)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Running)
                .excluded(true)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Error)
                .build(),
        ];
        assert_eq!(count_block_activity(&blocks, &Default::default()), (0, 1));
    }

    #[test]
    fn count_block_activity_dedupes_tool_result_and_its_error_child() {
        // One failed tool call mints TWO Status::Error blocks: the
        // ToolResult and a child BlockKind::Error (parent_id = the
        // ToolResult) carrying diagnostics. Naive counting sees "2 failed"
        // for one real failure.
        let tool_result_id = test_block_id();
        let blocks = vec![
            BlockSnapshotBuilder::new(tool_result_id, BlockKind::ToolResult)
                .status(Status::Error)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Error)
                .parent_id(tool_result_id)
                .status(Status::Error)
                .build(),
        ];
        assert_eq!(count_block_activity(&blocks, &Default::default()), (0, 1));
    }

    #[test]
    fn pending_tool_errors_stop_counting_until_the_ask_closes() {
        let call = test_block_id();
        let result = test_block_id();
        let blocks = vec![
            BlockSnapshotBuilder::new(call, BlockKind::ToolCall).status(Status::Error).build(),
            BlockSnapshotBuilder::new(result, BlockKind::ToolResult).tool_call_id(call).status(Status::Error).build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text).status(Status::Error).build(),
        ];
        let waiting = std::collections::HashMap::from([(call, "ask".to_string())]);
        assert_eq!(count_block_activity(&blocks, &waiting), (0, 1));
        assert_eq!(count_block_activity(&blocks, &Default::default()), (0, 3));
    }

    #[test]
    fn ledger_only_changes_refresh_the_activity_badge() {
        use bevy::prelude::*;
        use kaijutsu_types::{AskOrigin, AskStatus, AskSummary};
        let call = test_block_id();
        let result = test_block_id();
        let context = kaijutsu_types::ContextId::new();
        let mut mirror = ContextMirror::new(context);
        mirror.apply_snapshot(vec![
            BlockSnapshotBuilder::new(result, BlockKind::ToolResult)
                .tool_call_id(call).status(Status::Error).build(),
        ], 1).unwrap();
        let mut docs = crate::cell::DocumentCache::default();
        docs.install(context, mirror, None, || "test".into());
        docs.set_active(context);
        let ask = AskSummary {
            request_id: "01a04eb6-aaaa-bbbb-cccc-000000000001".into(),
            status: AskStatus::Pending, origin: AskOrigin::ShellGate,
            context_id: Some(context), description: String::new(), statements: vec![],
            requester: None, performer: None, reviewer: None, created_at_ms: 0,
            decided_at_ms: None, tool_call_block_id: Some(call), lineage_root: None,
            has_exec_source: false,
        };
        let mut app = App::new();
        app.insert_resource(docs).init_resource::<Time>().init_resource::<Theme>()
            .init_resource::<super::DockState>()
            .init_resource::<crate::connection::ledger::LedgerMirror>()
            .add_systems(Update, super::update_block_activity);
        app.update();
        assert!(app.world().resource::<super::DockState>().block_activity.text.contains("1 failed"));
        app.world_mut().resource_mut::<crate::connection::ledger::LedgerMirror>()
            .apply_state(&kaijutsu_client::LedgerState::from_listing(1, vec![ask]));
        app.update();
        assert!(app.world().resource::<super::DockState>().block_activity.text.is_empty());
        app.world_mut().resource_mut::<crate::connection::ledger::LedgerMirror>()
            .apply_state(&kaijutsu_client::LedgerState::from_listing(2, vec![]));
        app.update();
        assert!(app.world().resource::<super::DockState>().block_activity.text.contains("1 failed"));
    }

    #[test]
    fn count_block_activity_counts_standalone_error_block() {
        // A stream error's parent is a Text turn (never Status::Error) — the
        // dedup must not eat it just because it's a BlockKind::Error child.
        let turn_id = test_block_id();
        let blocks = vec![
            BlockSnapshotBuilder::new(turn_id, BlockKind::Text)
                .status(Status::Done)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Error)
                .parent_id(turn_id)
                .status(Status::Error)
                .build(),
        ];
        assert_eq!(count_block_activity(&blocks, &Default::default()), (0, 1));
    }

    #[test]
    fn count_block_activity_counts_error_child_when_parent_excluded() {
        // The ToolResult was individually excluded but its Error child was
        // not — the child is the sole remaining representative of the
        // failure and must still count (excluding the parent alone must not
        // silently zero the badge).
        let tool_result_id = test_block_id();
        let blocks = vec![
            BlockSnapshotBuilder::new(tool_result_id, BlockKind::ToolResult)
                .status(Status::Error)
                .excluded(true)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Error)
                .parent_id(tool_result_id)
                .status(Status::Error)
                .build(),
        ];
        assert_eq!(count_block_activity(&blocks, &Default::default()), (0, 1));
    }

    // State-derivation tests using ContextMirror::apply_snapshot / receive.

    fn mirror_delivery(
        context_id: kaijutsu_types::ContextId,
        version: u64,
        events: Vec<ContextChange>,
    ) -> ContextDelivery {
        ContextDelivery {
            context_id,
            events: events
                .into_iter()
                .map(|change| kaijutsu_client::VersionedChange { version, change })
                .collect(),
            version,
        }
    }

    #[test]
    fn joining_a_context_with_preexisting_error_blocks_shows_nonzero_failed_count() {
        // Defect 1: a document that already had Running/Error blocks BEFORE
        // this client ever attached — the exact shape `ContextHydration::
        // Joined`'s `apply_snapshot` installs on a fresh join — must show a
        // correct count from the first frame, with zero feed deliveries in
        // its history.
        let ctx = kaijutsu_types::ContextId::new();
        let blocks = vec![
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Done)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Error)
                .build(),
            BlockSnapshotBuilder::new(test_block_id(), BlockKind::Text)
                .status(Status::Running)
                .build(),
        ];

        let mut mirror = ContextMirror::new(ctx);
        mirror.apply_snapshot(blocks, 1).expect("apply_snapshot");

        assert_eq!(count_block_activity(mirror.blocks(), &Default::default()), (1, 1));
    }

    #[test]
    fn a_delivery_that_deletes_an_error_block_clears_it_from_the_count() {
        // Defect 2 (deletion half): the failed block is deleted server-side
        // and the change feed delivers that fact directly — no
        // `BlockStatusChanged` fabricated, and (unlike the pre-migration
        // resync this test used to drive) no full resnapshot needed
        // either: an ordinary `BlockDeleted` delivery must drop it from the
        // count on its own.
        let ctx = kaijutsu_types::ContextId::new();
        let failed_id = test_block_id();
        let mut mirror = ContextMirror::new(ctx);
        mirror
            .apply_snapshot(
                vec![BlockSnapshotBuilder::new(failed_id, BlockKind::Text)
                    .status(Status::Error)
                    .build()],
                1,
            )
            .unwrap();
        assert_eq!(count_block_activity(mirror.blocks(), &Default::default()), (0, 1), "sanity: starts failed");

        mirror
            .receive(mirror_delivery(
                ctx,
                2,
                vec![ContextChange::BlockDeleted { block_id: failed_id }],
            ))
            .expect("apply delivery");

        assert_eq!(count_block_activity(mirror.blocks(), &Default::default()), (0, 0));
    }

    #[test]
    fn a_delivery_that_excludes_an_error_block_clears_it_from_the_count() {
        // Defect 2 (exclusion half): the block is not deleted, just
        // excluded — same "must clear from the count without ever seeing a
        // fabricated status change" shape as the deletion case above.
        let ctx = kaijutsu_types::ContextId::new();
        let failed_id = test_block_id();
        let mut mirror = ContextMirror::new(ctx);
        mirror
            .apply_snapshot(
                vec![BlockSnapshotBuilder::new(failed_id, BlockKind::Text)
                    .status(Status::Error)
                    .build()],
                1,
            )
            .unwrap();
        assert_eq!(count_block_activity(mirror.blocks(), &Default::default()), (0, 1), "sanity: starts failed");

        mirror
            .receive(mirror_delivery(
                ctx,
                2,
                vec![ContextChange::ExcludedChanged {
                    block_id: failed_id,
                    excluded: true,
                }],
            ))
            .expect("apply delivery");

        assert_eq!(count_block_activity(mirror.blocks(), &Default::default()), (0, 0));
    }

    #[test]
    fn format_block_activity_idle_is_empty() {
        let theme = Theme::default();
        let (text, color) = format_block_activity(0, 0, &theme);
        assert_eq!(text, "");
        assert_eq!(color, theme.accent);
    }

    #[test]
    fn format_block_activity_running_only_is_accent_colored() {
        let theme = Theme::default();
        let (text, color) = format_block_activity(2, 0, &theme);
        assert_eq!(text, "2 running");
        assert_eq!(color, theme.accent);
    }

    #[test]
    fn format_block_activity_failed_only_is_error_colored() {
        let theme = Theme::default();
        let (text, color) = format_block_activity(0, 1, &theme);
        assert_eq!(text, "1 failed");
        assert_eq!(color, theme.error);
    }

    #[test]
    fn format_block_activity_running_and_failed_shows_both_error_colored() {
        // A failure tints the WHOLE widget theme.error, even while blocks
        // are still running — the failure is the more urgent signal.
        let theme = Theme::default();
        let (text, color) = format_block_activity(2, 1, &theme);
        assert_eq!(text, "2 running, 1 failed");
        assert_eq!(color, theme.error);
    }
}

/// Update contexts widget when DriftState or DocumentCache changes.
pub fn update_contexts(
    drift_state: Res<DriftState>,
    doc_cache: Res<crate::cell::DocumentCache>,
    _theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    if !drift_state.is_changed() && !doc_cache.is_changed() {
        return;
    }

    let ctx = &mut dock.contexts;

    // Notification takes precedence
    if let Some(ref notif) = drift_state.notification {
        ctx.notification = Some((notif.source_ctx.clone(), notif.preview.clone()));
        ctx.badges.clear();
        ctx.overflow_count = 0;
        ctx.staged_count = 0;
        return;
    }
    ctx.notification = None;

    let mru_ids = doc_cache.mru_ids();
    let active_id = doc_cache.active_id();
    let max_display = 5;

    if !mru_ids.is_empty() {
        ctx.badges = mru_ids
            .iter()
            .take(max_display)
            .map(|doc_id| {
                let ctx_name = doc_cache
                    .get(*doc_id)
                    .map(|c| c.context_name.clone())
                    .unwrap_or_else(|| "?".to_string());
                let is_active = active_id == Some(*doc_id);
                ContextBadgeData {
                    context_id: *doc_id,
                    label: clip_to_width(&ctx_name, 12),
                    is_active,
                }
            })
            .collect();

        ctx.overflow_count = mru_ids.len().saturating_sub(max_display);
        ctx.staged_count = drift_state.staged_count();
    } else {
        // Fall back to drift state contexts as text-based badges
        ctx.badges.clear();
        ctx.overflow_count = 0;
        ctx.staged_count = drift_state.staged_count();

        if !drift_state.contexts.is_empty() {
            for (i, drift_ctx) in drift_state.contexts.iter().enumerate() {
                if i >= max_display {
                    ctx.overflow_count = drift_state.contexts.len() - max_display;
                    break;
                }
                ctx.badges.push(ContextBadgeData {
                    context_id: drift_ctx.id,
                    label: format!("@{}", drift_ctx.id.short()),
                    is_active: drift_state.local_context_id == Some(drift_ctx.id),
                });
            }
        }
    }
}

/// Prepends the `!N` pending-ask count to `hints` when non-zero.
pub(crate) fn hints_with_asks(hints: &str, pending_asks: usize) -> String {
    if pending_asks == 0 {
        return hints.to_string();
    }
    if hints.is_empty() {
        return format!("!{pending_asks}");
    }
    format!("!{pending_asks} \u{2502} {hints}")
}

/// The widest approval notice the hints line carries, in terminal columns
/// (a CJK character is two).
const NOTICE_MAX_COLS: usize = 100;

/// `text` cut to at most `cols` display columns, ending in `\u{2026}` when
/// anything was cut. Never splits a character.
pub(crate) fn clip_to_width(text: &str, cols: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let total: usize = text.chars().map(|c| c.width().unwrap_or(0)).sum();
    if total <= cols {
        return text.to_string();
    }
    // One column is the ellipsis.
    let budget = cols.saturating_sub(1);
    let mut used = 0;
    let mut out = String::new();
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

/// The hints line with an approval notice in the middle: what became of an
/// ask, or why a decision key did not take (`ui::ask_sheet::AskNotice`).
///
/// The notice goes between the count and the keys, where the TUI's status
/// line puts it — visible on every screen, including the ones the ask sheet
/// will not raise on, and costing no dock widget of its own. It ages out on
/// its own ([`crate::ui::ask_sheet::NOTICE_TTL`]), which is when this line
/// goes back to being the keys.
pub(crate) fn hints_with_notice(hints: &str, pending_asks: usize, notice: Option<&str>) -> String {
    let line = hints_with_asks(hints, pending_asks);
    let Some(notice) = notice.filter(|n| !n.is_empty()) else {
        return line;
    };
    // A kernel note can run past the width of the line, and the line grows
    // leftward over the context strip. The line is a status, not the record.
    let clipped = clip_to_width(notice, NOTICE_MAX_COLS);
    let notice = clipped.as_str();
    if pending_asks == 0 {
        if line.is_empty() {
            return notice.to_string();
        }
        return format!("{notice} \u{2502} {line}");
    }
    // Behind the `!n` marker, ahead of the keys.
    match line.split_once(" \u{2502} ") {
        Some((marker, rest)) => format!("{marker} \u{2502} {notice} \u{2502} {rest}"),
        None => format!("{line} \u{2502} {notice}"),
    }
}

/// Update hints widget based on FocusArea and Screen.
///
/// `Screen::Room` shows one of several hint lines depending on
/// `RoomState::zoomed` — diving never changes `Screen`.
///
/// The waiting-ask count rides this line on every screen
/// ([`hints_with_asks`]), so the mirror is one more resource this system
/// wakes for.
pub fn update_hints(
    focus_area: Res<FocusArea>,
    screen: Res<State<crate::ui::screen::Screen>>,
    room: Res<crate::view::room::RoomState>,
    prefix: Res<crate::input::prefix::PrefixState>,
    neo: Res<crate::view::neo::NeoMode>,
    ledger: Res<crate::connection::ledger::LedgerMirror>,
    notice: Res<crate::ui::ask_sheet::AskNotice>,
    control: Res<crate::agent_control::AgentControl>,
    time: Res<Time>,
    mut dock: ResMut<DockState>,
) {
    if !focus_area.is_changed()
        && !control.is_changed()
        && !screen.is_changed()
        && !room.is_changed()
        && !prefix.is_changed()
        && !neo.is_changed()
        && !ledger.is_changed()
        && !notice.is_changed()
    {
        return;
    }
    // An agent's request for control outranks the ask notice: the keys come
    // first so a long reason is what the clip takes.
    let control_notice = control
        .pending_reason()
        .map(|reason| format!("^A g allow \u{2502} ^A G refuse \u{2502} agent asks: {reason}"));
    let notice = control_notice
        .as_deref()
        .or(notice.current(time.elapsed_secs_f64()));

    // Ctrl+A prefix legend replaces the hints line while armed.
    if prefix.armed() {
        let hints = "^A: 0-9 seat \u{2502} ^A last \u{2502} q close \u{2502} \
                     w well \u{2502} e spatial \u{2502} E panels \u{2502} ' switch \u{2502} A rename \u{2502} d detach \u{2502} h hold";
        let text = hints_with_notice(hints, ledger.pending_count(), notice);
        if dock.hints.text != text {
            dock.hints.text = text;
        }
        return;
    }

    use crate::ui::screen::Screen;
    use crate::view::room::nav::Station;
    let hints = match screen.get() {
        Screen::Conversation if neo.enabled && *focus_area == FocusArea::Conversation => {
            "[]: select \u{2502} \\: section \u{2502} Shift+Enter: source \u{2502} ^A e: exit"
        }
        Screen::Conversation => match focus_area.as_ref() {
            FocusArea::Compose => {
                "Esc Enter: submit \u{2502} Ctrl+Z: shell \u{2502} Esc Esc: dismiss"
            }
            FocusArea::Conversation => {
                "i: chat \u{2502} Ctrl+Z: shell \u{2502} j/k: navigate \u{2502} Alt+hjkl: pane"
            }
            FocusArea::Dialog => "Enter: confirm \u{2502} Esc: cancel \u{2502} j/k: navigate",
        },
        Screen::Editor => ":wq save and close \u{2502} :q! discard and close",
        Screen::Diff => {
            "j/k: line \u{2502} ]c/[c: hunk \u{2502} V: select \u{2502} y: yank \u{2502} q: close"
        }
        Screen::Room if room.zoomed == Some(Station::TimeWell) => {
            "0-9/\u{2190}\u{2192}\u{2191}\u{2193}: seat & ring \u{2502} Enter: focus/commit \u{2502} c/p/d/z/a: act \u{2502} Esc: room"
        }
        Screen::Room if room.carousel.focused_station() == Station::Switchboard => {
            "\u{2190}\u{2192}: station \u{2502} Esc: conversation"
        }
        Screen::Room => "\u{2190}\u{2192}: station \u{2502} Enter/\u{2193}: zoom \u{2502} Esc: conversation",
        Screen::Boards => "",
        Screen::Heroic => "0-9/\u{2190}\u{2192}: select \u{2502} r: reload theme \u{2502} Esc: clear / leave",
    };

    let text = hints_with_notice(hints, ledger.pending_count(), notice);
    if dock.hints.text != text {
        dock.hints.text = text;
    }
}

pub(crate) const PRESENCE_MAX_AGE: f64 =
    crate::connection::roster::ROSTER_POLL_INTERVAL * 3.0;

/// Returns the roster presence summary, or empty when disconnected or stale.
pub(crate) fn format_presence(
    feed: &crate::connection::roster::RosterFeed,
    connected: bool,
    now: f64,
) -> String {
    if !connected || !feed.is_current(now, PRESENCE_MAX_AGE) {
        return String::new();
    }
    let (bound, recent) = feed.presence_counts();
    if bound == 0 && recent == 0 {
        return String::new();
    }
    let mut out = String::new();
    if bound > 0 {
        out.push_str(&format!("{bound}\u{25cf}"));
    }
    if recent > 0 {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&format!("{recent}\u{25d0}"));
    }
    out
}

/// Updates the presence summary on a 1s tick so stale feeds expire.
pub fn update_presence_badge(
    feed: Res<crate::connection::roster::RosterFeed>,
    conn: Res<RpcConnectionState>,
    theme: Res<Theme>,
    time: Res<Time>,
    mut dock: ResMut<DockState>,
    mut next_tick: Local<f64>,
) {
    let now = time.elapsed_secs_f64();
    if !feed.is_changed() && !conn.is_changed() && !theme.is_changed() && now < *next_tick {
        return;
    }
    *next_tick = now + 1.0;

    let text = format_presence(&feed, conn.connected, now);
    if dock.presence.text != text {
        dock.presence.text = text;
    }
    if dock.presence.color != theme.fg_dim {
        dock.presence.color = theme.fg_dim;
    }
}

/// Rolling event counter state for the EventPulse widget.
#[derive(Default)]
pub(crate) struct EventPulseState {
    timestamps: VecDeque<f64>,
    last_spark_sample: f64,
}

/// Update event pulse — shows server event rate in a rolling 5s window.
pub fn update_event_pulse(
    mut state: Local<EventPulseState>,
    time: Res<Time>,
    mut events: MessageReader<ServerEventMessage>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    let now = time.elapsed_secs_f64();
    let window = 5.0;

    let count = events.read().count();
    for _ in 0..count {
        state.timestamps.push_back(now);
    }

    while let Some(&front) = state.timestamps.front() {
        if now - front > window {
            state.timestamps.pop_front();
        } else {
            break;
        }
    }

    let total = state.timestamps.len();
    let (text, color) = if total > 0 {
        (format!("~{} ev", total), theme.accent)
    } else {
        ("quiet".to_string(), theme.fg_dim)
    };

    if dock.event_pulse.text != text {
        dock.event_pulse.text = text;
        dock.event_pulse.color = color;
    }

    // Sample event rate for sparkline every 250ms
    if now - state.last_spark_sample >= 0.25 {
        state.last_spark_sample = now;
        dock.event_spark.push(total as f64);
    }
}

/// The active context's model slot. Keep namespace and version spelling intact.
pub fn update_model_badge(
    drift_state: Res<DriftState>,
    doc_cache: Res<crate::cell::DocumentCache>,
    connection: Res<RpcConnectionState>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    if !drift_state.is_changed() && !doc_cache.is_changed() && !connection.is_changed() {
        return;
    }

    let active = doc_cache.active_id().and_then(|id| drift_state.contexts.iter().find(|ctx| ctx.id == id));
    let model_text = active.and_then(|ctx| kaijutsu_present::context::model_route(
        &ctx.provider, &ctx.model, ctx.hud.model_effort.as_deref(),
    )).unwrap_or_else(|| "—".into());

    if dock.model_badge.text != model_text {
        dock.model_badge.text = model_text;
        dock.model_badge.color = theme.fg_dim;
    }
    let activity = if connection.connected && active.is_some_and(|ctx| ctx.hud.turn_in_flight) {
        "turn active"
    } else {
        ""
    };
    if dock.agent_activity.text != activity {
        dock.agent_activity.text = activity.into();
        dock.agent_activity.color = theme.accent;
    }
}

/// Resolves the active context's performer for the North dock header.
pub fn update_performer_badge(
    screen: Res<State<crate::ui::screen::Screen>>,
    drift_state: Res<DriftState>,
    doc_cache: Res<crate::cell::DocumentCache>,
    mut dock: ResMut<DockState>,
) {
    if !screen.is_changed() && !drift_state.is_changed() && !doc_cache.is_changed() {
        return;
    }

    let performer = doc_cache.active_id().and_then(|active_id| {
        drift_state
            .contexts
            .iter()
            .find(|ctx| ctx.id == active_id)
            .and_then(|ctx| ctx.performer.as_deref())
    });
    let want = performer_badge(*screen.get(), performer);
    if dock.performer.name != want.name || dock.performer.mark != want.mark {
        dock.performer = want;
    }
}

pub fn update_context_usage_badge(
    drift_state: Res<DriftState>,
    doc_cache: Res<crate::cell::DocumentCache>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    if !drift_state.is_changed() && !doc_cache.is_changed() {
        return;
    }

    let text = if let Some(active_id) = doc_cache.active_id() {
        drift_state
            .contexts
            .iter()
            .find(|ctx| ctx.id == active_id)
            .map(|ctx| format_context_usage(ctx.context_used_tokens, ctx.context_window))
            .unwrap_or_else(|| "\u{2014}".to_string())
    } else {
        "\u{2014}".to_string()
    };

    if dock.context_usage.text != text {
        dock.context_usage.text = text;
        dock.context_usage.color = theme.fg_dim;
    }
}

fn format_context_usage(used_tokens: Option<u64>, window: Option<u64>) -> String {
    match (used_tokens, window) {
        (Some(used), Some(w)) => format!("{}/{}", format_token_count(used), format_token_count(w)),
        (Some(used), None) => format_token_count(used),
        (None, _) => "\u{2014}".to_string(),
    }
}

/// Abbreviate a token count for the dock's tight horizontal budget:
/// `999` -> `"999"`, `234_000` -> `"234k"`, `1_000_000` -> `"1M"`.
/// Not locale-aware, not exact for display — a legible-at-a-glance
/// approximation.
fn format_token_count(n: u64) -> String {
    const K: f64 = 1_000.0;
    const M: f64 = 1_000_000.0;
    if n as f64 >= M {
        format_abbreviated(n as f64 / M, "M")
    } else if n as f64 >= K {
        format_abbreviated(n as f64 / K, "k")
    } else {
        n.to_string()
    }
}

/// One decimal place, dropped when it would just be `.0` (`1.0M` -> `1M`,
/// `1.5M` stays `1.5M`).
fn format_abbreviated(value: f64, suffix: &str) -> String {
    if (value.round() - value).abs() < 0.05 {
        format!("{:.0}{suffix}", value.round())
    } else {
        format!("{value:.1}{suffix}")
    }
}

/// Which of the dock's semantic theme colors the background-jobs badge
/// should render with. Kept as a small enum (not `bevy::Color` itself) so
/// `format_background_activity`'s state -> text mapping is unit-testable
/// with no `Theme` resource involved — `update_background_jobs` maps this
/// to a color at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackgroundActivityLevel {
    /// Nothing running, nothing ever finished (or it aged out of the
    /// kernel's own retention and was reaped) — badge renders as empty text.
    Idle,
    /// At least one background process is still running.
    Running,
    /// The most-recently-finished process exited cleanly (code 0).
    Finished,
    /// The most-recently-finished process was killed or exited nonzero.
    Failed,
}

pub(crate) fn format_background_activity(
    running_count: u32,
    oldest_running_started_at_unix_ms: Option<u64>,
    last_finished_at_unix_ms: Option<u64>,
    last_finished_status: Option<&str>,
    last_exit_code: Option<i32>,
    now_unix_ms: u64,
) -> (String, BackgroundActivityLevel) {
    if running_count > 0 {
        let elapsed = oldest_running_started_at_unix_ms
            .map(|started| now_unix_ms.saturating_sub(started))
            .unwrap_or(0);
        let text = if running_count == 1 {
            format!("\u{2699} running {}", format_elapsed_ms(elapsed))
        } else {
            format!("\u{2699} {running_count} running ({})", format_elapsed_ms(elapsed))
        };
        return (text, BackgroundActivityLevel::Running);
    }

    match (last_finished_at_unix_ms, last_finished_status) {
        (None, None) => (String::new(), BackgroundActivityLevel::Idle),
        (Some(finished_at), Some(status)) => {
            let ago = format_elapsed_ms(now_unix_ms.saturating_sub(finished_at));
            match status {
                "exited" => match last_exit_code {
                    Some(0) => (
                        format!("\u{2699} exited {ago} ago"),
                        BackgroundActivityLevel::Finished,
                    ),
                    Some(code) => (
                        format!("\u{2699} exited({code}) {ago} ago"),
                        BackgroundActivityLevel::Failed,
                    ),
                    // Shouldn't happen (an "exited" status always carries a
                    // code) — shown rather than silently hidden, since a
                    // display gap here would mask a real wire/decode bug.
                    None => (
                        format!("\u{2699} exited(?) {ago} ago"),
                        BackgroundActivityLevel::Failed,
                    ),
                },
                "killed" => (
                    format!("\u{2699} killed {ago} ago"),
                    BackgroundActivityLevel::Failed,
                ),
                // Unrecognized status string — an honest "something's off"
                // marker rather than silently falling back to empty (a
                // real state we CAN observe is inconsistent).
                other => (format!("\u{2699} {other} {ago} ago"), BackgroundActivityLevel::Idle),
            }
        }
        // Half-set wire pair (one of the two set, the other not) — the
        // server always sets both or neither. Rendered rather than hidden,
        // for the same "don't silently mask an inconsistent state" reason.
        _ => ("\u{2699} ?".to_string(), BackgroundActivityLevel::Idle),
    }
}

/// Bucket a millisecond duration for the dock's tight horizontal budget:
/// `< 1min` -> seconds, `< 1hr` -> minutes+seconds, else hours+minutes.
/// Not locale-aware — a legible-at-a-glance approximation, same spirit as
/// `format_token_count`.
fn format_elapsed_ms(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub fn update_background_jobs(
    drift_state: Res<DriftState>,
    doc_cache: Res<crate::cell::DocumentCache>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    if !drift_state.is_changed() && !doc_cache.is_changed() {
        return;
    }

    let now_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let (text, level) = doc_cache
        .active_id()
        .and_then(|active_id| drift_state.contexts.iter().find(|ctx| ctx.id == active_id))
        .map(|ctx| {
            format_background_activity(
                ctx.background_running_count,
                ctx.background_oldest_running_started_at,
                ctx.background_last_finished_at,
                ctx.background_last_finished_status.as_deref(),
                ctx.background_last_exit_code,
                now_unix_ms,
            )
        })
        .unwrap_or((String::new(), BackgroundActivityLevel::Idle));

    let color = match level {
        BackgroundActivityLevel::Idle => theme.fg_dim,
        BackgroundActivityLevel::Running => theme.accent,
        BackgroundActivityLevel::Finished => theme.fg_dim,
        BackgroundActivityLevel::Failed => theme.error,
    };

    if dock.background_jobs.text != text {
        dock.background_jobs.text = text;
        dock.background_jobs.color = color;
    }
}

/// Cached running/failed counts derived directly from `ContextMirror::blocks()`
/// so snapshot syncs, deletions, exclusions, and lag resyncs never drift.
#[derive(Default)]
pub(crate) struct BlockActivityState {
    last_seen: Option<(kaijutsu_types::ContextId, u64)>,
    running: u32,
    failed: u32,
    last_spark_sample: f64,
}

/// Counts non-excluded Running/Error blocks, deduplicating `BlockKind::Error`
/// diagnostic children whose parent `ToolResult` is already `Status::Error`.
fn count_block_activity(blocks: &[kaijutsu_types::BlockSnapshot], waiting_on: &std::collections::HashMap<kaijutsu_types::BlockId, String>) -> (u32, u32) {
    use kaijutsu_types::{BlockKind, Status};

    let live_status_by_id: std::collections::HashMap<_, _> = blocks
        .iter()
        .map(|b| (b.id, (b.status, b.excluded)))
        .collect();

    let mut running = 0u32;
    let mut failed = 0u32;
    for b in blocks {
        if b.excluded || crate::view::surface::chrome::pending_tool_ask(b, waiting_on).is_some() {
            continue;
        }
        match b.status {
            Status::Running => running += 1,
            Status::Error => {
                let counted_by_parent = b.kind == BlockKind::Error
                    && b.parent_id
                        .and_then(|pid| live_status_by_id.get(&pid))
                        .is_some_and(|&(status, excluded)| status == Status::Error && !excluded);
                if !counted_by_parent {
                    failed += 1;
                }
            }
            _ => {}
        }
    }
    (running, failed)
}

/// Render the BlockActivity widget's (text, color) from running/failed
/// counts. Any failures tint the whole widget `theme.error` — a red count
/// alongside an otherwise-normal running count is more legible at a glance
/// than a single color trying to average two different signals.
fn format_block_activity(running: u32, failed: u32, theme: &Theme) -> (String, Color) {
    if failed > 0 {
        let text = if running > 0 {
            format!("{running} running, {failed} failed")
        } else {
            format!("{failed} failed")
        };
        (text, theme.error)
    } else if running > 0 {
        (format!("{running} running"), theme.accent)
    } else {
        (String::new(), theme.accent)
    }
}

/// Update block activity — shows running + failed block counts for the
/// active document, re-derived when its sync version or the ledger changes
/// (see `BlockActivityState`), never from the event stream.
pub fn update_block_activity(
    mut state: Local<BlockActivityState>,
    time: Res<Time>,
    doc_cache: Res<crate::cell::DocumentCache>,
    ledger: Res<crate::connection::ledger::LedgerMirror>,
    theme: Res<Theme>,
    mut dock: ResMut<DockState>,
) {
    let active = doc_cache
        .active_id()
        .and_then(|id| doc_cache.get(id).map(|entry| (id, entry)));
    let seen = active.as_ref().map(|(id, entry)| (*id, entry.mirror.version()));

    if seen != state.last_seen || ledger.is_changed() {
        state.last_seen = seen;
        let waiting_on = crate::view::surface::chrome::waiting_on_asks(ledger.open());
        let (running, failed) = active
            .map(|(_, entry)| count_block_activity(entry.mirror.blocks(), &waiting_on))
            .unwrap_or_default();
        state.running = running;
        state.failed = failed;

        let (text, color) = format_block_activity(state.running, state.failed, &theme);
        if dock.block_activity.text != text || dock.block_activity.color != color {
            dock.block_activity.text = text;
            dock.block_activity.color = color;
        }
    }

    // Sample running block count for sparkline every 250ms. Reuses the
    // cached count above rather than re-deriving — the gate already
    // guarantees it reflects the latest document and ledger changes.
    let now = time.elapsed_secs_f64();
    if now - state.last_spark_sample >= 0.25 {
        state.last_spark_sample = now;
        dock.activity_spark.push(state.running as f64);
    }
}

// ============================================================================
// PLUGIN
// ============================================================================

/// Plugin for the MSDF-drawn dock bars.
pub struct DockPlugin;

impl Plugin for DockPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<DockState>()
            .init_resource::<DockHitRegions>()
            .register_type::<NorthDock>()
            .register_type::<SouthDock>()
            // spawn_docks runs in PostStartup so TilingRoot exists (spawned in Startup)
            .add_systems(PostStartup, spawn_docks)
            .add_systems(
                Update,
                (
                    sync_dock_borders,
                    sync_hud_detach,
                    update_mode,
                    update_connection,
                    update_global_errors_badge,
                    update_contexts,
                    update_hints,
                    update_event_pulse,
                    update_model_badge,
                    update_performer_badge,
                    update_context_usage_badge,
                    update_block_activity,
                    update_background_jobs,
                    update_presence_badge,
                    // Gated to Conversation: ComputedNode survives Visibility::Hidden.
                    handle_dock_click
                        .run_if(in_state(crate::ui::screen::Screen::Conversation)),
                ),
            )
            .add_systems(
                PostUpdate,
                (
                    (render_north_dock, render_south_dock).after(bevy::ui::UiSystems::Layout),
                    resize_dock_textures
                        .after(render_north_dock)
                        .after(render_south_dock),
                ),
            );
    }
}
