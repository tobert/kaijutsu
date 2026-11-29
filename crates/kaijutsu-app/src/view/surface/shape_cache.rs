//! Shaped glyph runs cached per block and fed back into [`ConversationGeometry`].
//!
//! Shaping (parley) is expensive, so each block is shaped once into chunk-local
//! [`PositionedGlyph`] runs behind `Arc`. Rows within [`SYNC_SLACK_SCREENS`] of
//! the viewport shape synchronously; outer rows in [`SHAPE_SLACK_SCREENS`] go to
//! [`ShapeTasks`]. Streaming (`Running`) blocks reuse frozen leading chunks by
//! `Arc` pointer and re-shape only the tail; span-free blocks recolor in place
//! on theme swaps via `Arc::make_mut`. Eviction is LRU over [`SHAPE_CACHE_MAX_GLYPHS`],
//! preserving heights in `ConversationGeometry`.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, futures_lite::future};
use kaijutsu_types::{BlockId, Role, Status};
use peniko::Brush;

use crate::cell::{ConversationScrollState, EditorEntities};
use crate::text::ansi::{StyledBrush, StyledSpan};
use crate::text::components::{bevy_color_to_brush, color_to_rgba8};
use crate::text::msdf::geometry::{GeometryVertex, rect_quad, stroke_line_quad};
use crate::text::msdf::glyph::GlyphKey;
use crate::text::msdf::layout_bridge::{
    collect_msdf_glyphs_ansi_deferred, collect_msdf_glyphs_deferred,
    collect_msdf_glyphs_styled_deferred,
};
use crate::text::msdf::{FontDataMap, MsdfAtlas, PositionedGlyph};
use crate::text::rich::SpanBrush;
use crate::text::shaping::{VelloFont, VelloFontAxes, VelloTextAlign, VelloTextStyle};
use crate::text::{ShapingFonts, TextMetrics};
use crate::ui::theme::Theme;
use crate::view::geometry::{ConversationGeometry, DESPAWN_MARGIN_SCREENS, RowKey};
use crate::view::role_divider;

use super::chrome::BlockLayout;
use super::chunk::{
    CHUNK_LINES, chunk_ranges, chunk_shaping_range, chunk_shaping_text, frozen_chunk_count,
    slice_spans, slice_styled_spans,
};
use super::content::RichKindInfo;

/// Screens of slack around the viewport to shape (matches `window::WINDOW_SLACK_SCREENS`).
pub const SHAPE_SLACK_SCREENS: f32 = 1.0;

/// Screens of slack around the viewport shaped synchronously on the main thread.
pub const SYNC_SLACK_SCREENS: f32 = 0.5;

/// LRU glyph budget (~48 MB of `PositionedGlyph` at 32 bytes each).
pub const SHAPE_CACHE_MAX_GLYPHS: usize = 1_500_000;

/// Cap on concurrent backlog shaping tasks so nearest-row-first ordering holds.
pub const MAX_SHAPE_TASKS_IN_FLIGHT: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq)]
struct MetricsFingerprint {
    font_size: f32,
    line_height: f32,
    char_width: f32,
    letter_spacing: f32,
    label_font_size: f32,
}

/// Monotonic token bumped when shaping-relevant metrics change (ignores DPI
/// `scale_factor` changes since MSDF glyphs are resolution-independent).
#[derive(Resource, Debug, Default)]
pub struct SurfaceMetricsEpoch {
    epoch: u64,
    last: Option<MetricsFingerprint>,
}

impl SurfaceMetricsEpoch {
    pub fn get(&self) -> u64 {
        self.epoch
    }
}

pub fn track_surface_metrics_epoch(
    text_metrics: Res<TextMetrics>,
    theme: Res<Theme>,
    mut epoch: ResMut<SurfaceMetricsEpoch>,
) {
    let now = MetricsFingerprint {
        font_size: text_metrics.cell_font_size,
        line_height: text_metrics.cell_line_height,
        char_width: text_metrics.cell_char_width,
        letter_spacing: text_metrics.letter_spacing,
        label_font_size: theme.label_font_size,
    };
    if epoch.last == Some(now) {
        return;
    }
    let e = epoch.as_mut();
    e.last = Some(now);
    e.epoch = e.epoch.wrapping_add(1);
}

/// Monotonic token bumped on any `Theme` mutation to trigger recoloring/re-shaping.
#[derive(Resource, Debug, Default)]
pub struct SurfaceThemeEpoch {
    epoch: u64,
}

impl SurfaceThemeEpoch {
    pub fn get(&self) -> u64 {
        self.epoch
    }
}

pub fn track_surface_theme_epoch(theme: Res<Theme>, mut epoch: ResMut<SurfaceThemeEpoch>) {
    if !theme.is_changed() {
        return;
    }
    let e = epoch.as_mut();
    e.epoch = e.epoch.wrapping_add(1);
}

/// Cache key determining whether a block's shaping must be recomputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeKey {
    pub content_version: u64,
    pub wrap_width_bits: u32,
    /// Captured at geometry seed time (not refreshed on existing rows); collapse
    /// toggles still invalidate via `content_version`.
    pub collapsed: bool,
    pub indent_level: u32,
    pub metrics_epoch: u64,
    /// Non-zero only for blocks that bake theme colors into vertices (drawn rich
    /// kinds and ANSI style spans); zero for plain/markdown text to avoid full
    /// document re-shapes on theme swaps.
    pub baked_theme_epoch: u64,
    /// Physical pixels per logical pixel for ABC geometry; zero for other kinds.
    pub abc_raster_scale_bits: u32,
}

/// One chunk's shaped glyphs and geometry in chunk-local coordinates.
#[derive(Debug, Clone)]
pub struct ShapedChunk {
    pub byte_range: Range<usize>,
    pub glyphs: Arc<Vec<PositionedGlyph>>,
    /// Flat-colored geometry drawn under glyphs (ABC staff, diff bands, sparklines, ANSI bg/rules).
    pub geometry: Arc<Vec<GeometryVertex>>,
    pub height: f32,
    /// True for complete `CHUNK_LINES`-sized chunks whose bytes are immutable during streaming.
    pub frozen: bool,
}

pub fn empty_geometry() -> Arc<Vec<GeometryVertex>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<GeometryVertex>>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(Vec::new())).clone()
}

/// A block's cached shaping.
#[derive(Debug, Clone)]
pub struct ShapedBlock {
    pub key: ShapeKey,
    pub chunks: Vec<ShapedChunk>,
    /// Text height plus top/bottom border padding.
    pub height: f32,
    pub text_height: f32,
    /// Horizontal offset within the surface (`chrome::BlockLayout::text_x`).
    pub x_offset: f32,
    /// Vertical offset within the block row (`chrome::BlockLayout::text_y`).
    pub y_offset: f32,
    pub glyph_count: usize,
    pub last_used: u64,
    pub color: Color,
    pub text_len: usize,
    /// Shaped while `Running`; licenses incremental tail shaping on append.
    pub streaming: bool,
    /// Fieldset captions shaped from the unfocused border style (kept here so
    /// label updates ride `ShapedBlockCache::generation` into `WindowKey`).
    pub labels: super::labels::BlockLabels,
}

impl ShapedBlock {
    fn frozen_chunks(&self) -> usize {
        self.chunks.iter().take_while(|c| c.frozen).count()
    }
}

/// Shaped glyph runs for every block the surface might draw.
#[derive(Resource, Debug, Default)]
pub struct ShapedBlockCache {
    blocks: HashMap<BlockId, ShapedBlock>,
    tick: u64,
    total_glyphs: usize,
    /// Bumped on any visible mutation (insert, remove, recolor, placement shift)
    /// so `WindowKey` triggers re-assembly and GPU upload.
    generation: u64,
}

impl ShapedBlockCache {
    pub fn get(&self, id: &BlockId) -> Option<&ShapedBlock> {
        self.blocks.get(id)
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn total_glyphs(&self) -> usize {
        self.total_glyphs
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn touch(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn insert(&mut self, id: BlockId, block: ShapedBlock) {
        let added = block.glyph_count;
        if let Some(old) = self.blocks.insert(id, block) {
            self.total_glyphs -= old.glyph_count;
        }
        self.total_glyphs += added;
        self.generation = self.generation.wrapping_add(1);
    }

    fn remove(&mut self, id: &BlockId) -> Option<ShapedBlock> {
        let old = self.blocks.remove(id)?;
        self.total_glyphs -= old.glyph_count;
        self.generation = self.generation.wrapping_add(1);
        Some(old)
    }

    fn retain(&mut self, mut keep: impl FnMut(&BlockId) -> bool) {
        let mut freed = 0usize;
        self.blocks.retain(|id, block| {
            if keep(id) {
                true
            } else {
                freed += block.glyph_count;
                false
            }
        });
        if freed > 0 {
            self.generation = self.generation.wrapping_add(1);
        }
        self.total_glyphs -= freed;
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, id: BlockId, block: ShapedBlock) {
        self.insert(id, block);
    }
}

/// One role header's shaped label run.
#[derive(Debug, Clone)]
pub struct ShapedLabel {
    pub glyphs: Arc<Vec<PositionedGlyph>>,
    pub x_offset: f32,
    pub y_offset: f32,
    pub width: f32,
}

/// Shaped USER/ASSISTANT/... labels keyed by `(role_index, metrics_epoch)`.
#[derive(Resource, Debug, Default)]
pub struct HeaderLabelCache {
    labels: HashMap<(u8, u64), ShapedLabel>,
    theme_epoch: u64,
}

fn role_index(role: Role) -> u8 {
    match role {
        Role::User => 0,
        Role::Model => 1,
        Role::System => 2,
        Role::Tool => 3,
        Role::Asset => 4,
    }
}

impl HeaderLabelCache {
    pub fn get(&self, role: Role, metrics_epoch: u64) -> Option<&ShapedLabel> {
        self.labels.get(&(role_index(role), metrics_epoch))
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.labels.len()
    }

    pub fn sync_theme(&mut self, theme_epoch: u64) -> bool {
        if self.theme_epoch == theme_epoch {
            return false;
        }
        self.theme_epoch = theme_epoch;
        let had = !self.labels.is_empty();
        self.labels.clear();
        had
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, role: Role, metrics_epoch: u64, label: ShapedLabel) {
        self.labels.insert((role_index(role), metrics_epoch), label);
    }
}

/// Column width available to a block after removing indent (border padding is
/// subtracted separately by `super::chrome::surface_block_layout`).
pub fn surface_wrap_width(container_width: f32, indent_level: u32, indent_width: f32) -> f32 {
    (container_width - indent_level as f32 * indent_width).max(1.0)
}

pub fn block_text_style(text_metrics: &TextMetrics, brush: Brush) -> VelloTextStyle {
    VelloTextStyle {
        brush,
        font_size: text_metrics.cell_font_size,
        overflow_wrap: crate::text::shaping::OverflowWrap::BreakWord,
        font_axes: VelloFontAxes {
            weight: Some(200.0),
            ..default()
        },
        ..default()
    }
}

/// Shaping result carrying deferred atlas/font registrations for the main thread.
#[derive(Debug, Default)]
pub struct ShapeOutput {
    pub chunks: Vec<ShapedChunk>,
    /// Sum of the chunk heights.
    pub text_height: f32,
    pub glyph_keys: Vec<GlyphKey>,
    /// Fonts every glyph run resolved to. Cheap to carry — `FontData` is a
    /// refcounted blob, so this clones pointers, not font files.
    pub fonts: Vec<parley::FontData>,
}

impl ShapeOutput {
    /// Replay the deferred main-thread effects. The one place that knows the
    /// deferred-collector contract has two halves.
    fn apply_deferred(&self, atlas: &mut MsdfAtlas, font_data: &mut FontDataMap) {
        for font in &self.fonts {
            font_data.register(font);
        }
        for key in &self.glyph_keys {
            atlas.request(*key);
        }
    }
}

/// Shapes one chunk of a block's text into chunk-local glyphs (pure, thread-safe).
#[allow(clippy::too_many_arguments)]
pub fn shape_chunk(
    font: &VelloFont,
    text: &str,
    spans: &[SpanBrush],
    style_spans: &[StyledSpan],
    style: &VelloTextStyle,
    max_advance: Option<f32>,
    range: Range<usize>,
    frozen: bool,
    out: &mut ShapeOutput,
) {
    let chunk_text = chunk_shaping_text(text, &range);
    // Clip spans to the bytes actually shaped (excluding trailing hard break).
    let shaped = chunk_shaping_range(text, &range);
    let chunk_styled = slice_styled_spans(style_spans, shaped.clone());

    let (glyphs, keys, layout_height, geometry) = if !chunk_styled.is_empty() {
        let layout = font.layout_styled(
            chunk_text,
            style,
            VelloTextAlign::Left,
            max_advance,
            &chunk_styled,
        );
        collect_fonts(&layout, &mut out.fonts);
        let geometry = ansi_geometry(&layout, &chunk_styled, style.font_size);
        let (glyphs, keys) = collect_msdf_glyphs_ansi_deferred(&layout, (0.0, 0.0));
        (glyphs, keys, layout.height(), geometry)
    } else {
        let chunk_spans = slice_spans(spans, shaped);
        if chunk_spans.is_empty() {
            let layout = font.layout(chunk_text, style, VelloTextAlign::Left, max_advance);
            collect_fonts(&layout, &mut out.fonts);
            let (glyphs, keys) =
                collect_msdf_glyphs_deferred(&layout, &[], &style.brush, (0.0, 0.0));
            (glyphs, keys, layout.height(), Vec::new())
        } else {
            let layout = font.layout_spanned(
                chunk_text,
                style,
                VelloTextAlign::Left,
                max_advance,
                &chunk_spans,
            );
            collect_fonts(&layout, &mut out.fonts);
            let (glyphs, keys) = collect_msdf_glyphs_styled_deferred(&layout, (0.0, 0.0));
            (glyphs, keys, layout.height(), Vec::new())
        }
    };

    out.glyph_keys.extend(keys);
    out.text_height += layout_height;
    out.chunks.push(ShapedChunk {
        byte_range: range,
        glyphs: Arc::new(glyphs),
        geometry: if geometry.is_empty() {
            empty_geometry()
        } else {
            Arc::new(geometry)
        },
        height: layout_height,
        frozen,
    });
}

const DECORATION_THICKNESS: f32 = 0.06;
const STRIKETHROUGH_ASCENT_FRACTION: f32 = 0.30;

/// Builds ANSI background quads, underlines, and strikethroughs in chunk-local space.
/// Colors are baked into vertices, so ANSI blocks include theme epoch in `ShapeKey`.
fn ansi_geometry(
    layout: &parley::Layout<StyledBrush>,
    spans: &[StyledSpan],
    font_size: f32,
) -> Vec<GeometryVertex> {
    let thickness = (font_size * DECORATION_THICKNESS).max(1.0) as f64;
    let mut fills = Vec::new();
    let mut strokes = Vec::new();

    for span in spans {
        if !span.has_geometry() {
            continue;
        }
        for (rect, line_index) in
            crate::text::diff::layout_rects_with_lines(layout, span.start..span.end)
        {
            if !rect.is_visible() {
                continue;
            }
            if let Some(bg) = span.bg {
                fills.extend(rect_quad(
                    rect.x as f64,
                    rect.y as f64,
                    rect.width as f64,
                    rect.height as f64,
                    bg,
                ));
            }
            if !span.underline && !span.strikethrough {
                continue;
            }
            // The baseline is a per-line property and parley reports it in the
            // layout's own coordinate space, the same space the rect is in.
            let Some(line) = layout.get(line_index) else {
                continue;
            };
            let metrics = line.metrics();
            let baseline = metrics.baseline as f64;
            let (x1, x2) = (rect.x as f64, rect.right() as f64);
            if span.underline {
                strokes.extend(stroke_line_quad(
                    x1,
                    baseline + thickness,
                    x2,
                    baseline + thickness,
                    thickness,
                    span.ink,
                ));
            }
            if span.strikethrough {
                let y = baseline - (metrics.ascent * STRIKETHROUGH_ASCENT_FRACTION) as f64;
                strokes.extend(stroke_line_quad(x1, y, x2, y, thickness, span.ink));
            }
        }
    }

    fills.extend(strokes);
    fills
}

/// Shape one block's text into chunked, chunk-local glyph runs.
///
/// Pure for the same reason [`shape_chunk`] is — this is what the backlog
/// tasks call.
#[allow(clippy::too_many_arguments)]
pub fn shape_block(
    font: &VelloFont,
    text: &str,
    spans: &[SpanBrush],
    style_spans: &[StyledSpan],
    style: &VelloTextStyle,
    wrap_width: f32,
    chunk_lines: usize,
) -> ShapeOutput {
    let ranges = chunk_ranges(text, chunk_lines);
    let frozen = frozen_chunk_count(text, &ranges, chunk_lines);
    let max_advance = (wrap_width > 0.0).then_some(wrap_width);

    let mut out = ShapeOutput::default();
    for (i, range) in ranges.into_iter().enumerate() {
        shape_chunk(
            font,
            text,
            spans,
            style_spans,
            style,
            max_advance,
            range,
            i < frozen,
            &mut out,
        );
    }
    out
}

/// Collect every font a layout used, so MSDF generation has its bytes.
///
/// Deduplicated on [`FontId`] (a pointer, so the comparison is free) because
/// a chunk is dozens of glyph runs over the same one or two fonts, and the
/// list is carried across a thread boundary.
pub(crate) fn collect_fonts<B: parley::Brush>(
    layout: &parley::Layout<B>,
    fonts: &mut Vec<parley::FontData>,
) {
    for line in layout.lines() {
        for item in line.items() {
            if let parley::PositionedLayoutItem::GlyphRun(run) = item {
                let font = run.run().font();
                let id = crate::text::msdf::glyph::FontId::from_parley(font);
                if !fonts
                    .iter()
                    .any(|f| crate::text::msdf::glyph::FontId::from_parley(f) == id)
                {
                    fonts.push(font.clone());
                }
            }
        }
    }
}

/// Returns how many leading frozen chunks `existing` can reuse for `text`, or
/// `None` if the block must be re-shaped whole.
///
/// Spanned blocks always return `None` because appending (e.g. a setext heading
/// underline) or theme token changes can alter spans on earlier frozen bytes.
pub fn incremental_prefix(
    existing: &ShapedBlock,
    key: &ShapeKey,
    color: Color,
    text: &str,
    ranges: &[Range<usize>],
    spanned: bool,
) -> Option<usize> {
    if spanned || !existing.streaming || text.len() < existing.text_len || existing.color != color
    {
        return None;
    }
    let only_content_moved = ShapeKey {
        content_version: existing.key.content_version,
        ..*key
    } == existing.key;
    if !only_content_moved {
        return None;
    }

    let n = existing.frozen_chunks();
    if n == 0 || n > ranges.len() {
        return None;
    }
    for (chunk, range) in existing.chunks[..n].iter().zip(&ranges[..n]) {
        if chunk.byte_range != *range {
            return None;
        }
    }
    Some(n)
}

/// Repaints a span-free block's glyphs in place via `Arc::make_mut` without
/// re-shaping. Callers must ensure the block has no spans (`PositionedGlyph`
/// carries no byte offset to remap span colors).
pub fn recolor_block(block: &mut ShapedBlock, color: Color) {
    let rgba = color_to_rgba8(color);
    for chunk in &mut block.chunks {
        if chunk.glyphs.iter().all(|g| g.color == rgba) {
            continue;
        }
        for glyph in Arc::make_mut(&mut chunk.glyphs) {
            glyph.color = rgba;
        }
    }
    block.color = color;
}

/// Evictable `(id, glyph_count, last_used)` entries, excluding pinned and streaming blocks.
pub fn eviction_candidates(
    shaped: &ShapedBlockCache,
    pinned: &HashSet<BlockId>,
) -> Vec<(BlockId, usize, u64)> {
    shaped
        .blocks
        .iter()
        .filter(|(id, block)| !pinned.contains(id) && !block.streaming)
        .map(|(id, block)| (*id, block.glyph_count, block.last_used))
        .collect()
}

pub fn plan_evictions(
    candidates: &mut [(BlockId, usize, u64)],
    total: usize,
    budget: usize,
) -> Vec<BlockId> {
    if total <= budget {
        return Vec::new();
    }
    candidates.sort_by_key(|(_, _, last_used)| *last_used);

    let mut freed = 0usize;
    let mut evicted = Vec::new();
    for (id, glyphs, _) in candidates.iter() {
        if total - freed <= budget {
            break;
        }
        freed += glyphs;
        evicted.push(*id);
    }
    evicted
}

#[derive(Clone)]
pub struct ShapeJob {
    pub block: BlockId,
    pub key: ShapeKey,
    pub font: VelloFont,
    pub text: String,
    pub spans: Vec<SpanBrush>,
    pub style_spans: Vec<StyledSpan>,
    pub style: VelloTextStyle,
    pub wrap_width: f32,
    pub chunk_lines: usize,
    pub color: Color,
    pub layout: BlockLayout,
}

pub struct ShapedResult {
    pub block: BlockId,
    pub key: ShapeKey,
    pub output: ShapeOutput,
    pub color: Color,
    pub text_len: usize,
    pub layout: BlockLayout,
}

pub fn run_shape_job(job: ShapeJob) -> ShapedResult {
    let output = shape_block(
        &job.font,
        &job.text,
        &job.spans,
        &job.style_spans,
        &job.style,
        job.wrap_width,
        job.chunk_lines,
    );
    ShapedResult {
        block: job.block,
        key: job.key,
        output,
        color: job.color,
        text_len: job.text.len(),
        layout: job.layout,
    }
}

/// Tracks in-flight backlog shaping tasks (last-writer-wins per `BlockId`).
#[derive(Resource, Default)]
pub struct ShapeTasks {
    tasks: Vec<Task<ShapedResult>>,
    in_flight: HashMap<BlockId, ShapeKey>,
}

impl std::fmt::Debug for ShapeTasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShapeTasks")
            .field("tasks", &self.tasks.len())
            .field("in_flight", &self.in_flight.len())
            .finish()
    }
}

impl ShapeTasks {
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    pub fn is_pending(&self, block: &BlockId, key: &ShapeKey) -> bool {
        self.in_flight.get(block) == Some(key)
    }

    fn note_spawned(&mut self, block: BlockId, key: ShapeKey) {
        self.in_flight.insert(block, key);
    }

    pub fn accept(&mut self, block: &BlockId, key: &ShapeKey) -> bool {
        if self.in_flight.get(block) != Some(key) {
            return false;
        }
        self.in_flight.remove(block);
        true
    }

    pub fn cancel(&mut self, block: &BlockId) {
        self.in_flight.remove(block);
    }

    pub fn spawn(&mut self, job: ShapeJob) -> bool {
        if self.is_pending(&job.block, &job.key) {
            return false;
        }
        let (block, key) = (job.block, job.key);
        let task = AsyncComputeTaskPool::get().spawn(async move { run_shape_job(job) });
        self.note_spawned(block, key);
        self.tasks.push(task);
        true
    }

    fn drain_finished(&mut self) -> Vec<ShapedResult> {
        let mut done = Vec::new();
        self.tasks.retain_mut(|task| {
            if task.is_finished() {
                done.push(block_on(future::poll_once(task)).expect("finished task must yield"));
                false
            } else {
                true
            }
        });
        done
    }
}

/// Lands finished backlog shapings into [`ShapedBlockCache`]; runs before
/// [`shape_visible_blocks`] so landed blocks don't re-shape synchronously.
pub fn apply_shape_results(
    mut tasks: ResMut<ShapeTasks>,
    atlas: Option<ResMut<MsdfAtlas>>,
    font_data: Option<ResMut<FontDataMap>>,
    mut shaped: ResMut<ShapedBlockCache>,
) {
    // Wait until the render world initializes atlas/font_data before draining,
    // so finished results aren't discarded with their in-flight claims left open.
    let (Some(mut atlas), Some(mut font_data)) = (atlas, font_data) else {
        return;
    };

    let finished = tasks.drain_finished();
    if finished.is_empty() {
        return;
    }

    for result in finished {
        if !tasks.accept(&result.block, &result.key) {
            continue;
        }
        result.output.apply_deferred(&mut atlas, &mut font_data);

        let glyph_count = result.output.chunks.iter().map(|c| c.glyphs.len()).sum();
        let tick = shaped.tick;
        shaped.insert(
            result.block,
            ShapedBlock {
                key: result.key,
                height: result.layout.outer_height(result.output.text_height),
                text_height: result.output.text_height,
                chunks: result.output.chunks,
                x_offset: result.layout.text_x,
                y_offset: result.layout.text_y,
                glyph_count,
                last_used: tick,
                color: result.color,
                text_len: result.text_len,
                streaming: false,
                // Captions are shaped on the main thread in `shape_visible_blocks`.
                labels: super::labels::BlockLabels::default(),
            },
        );
    }
}

#[derive(bevy::ecs::system::SystemParam)]
pub struct ShapeCaches<'w> {
    pub content: Res<'w, super::content::BlockContentCache>,
    pub chrome: Res<'w, super::chrome::BlockChromeCache>,
    pub shaped: ResMut<'w, ShapedBlockCache>,
    pub headers: ResMut<'w, HeaderLabelCache>,
    pub labels: ResMut<'w, super::labels::LabelRunCache>,
    pub tasks: ResMut<'w, ShapeTasks>,
}

#[derive(bevy::ecs::system::SystemParam)]
pub struct ShapeEpochs<'w> {
    pub metrics: Res<'w, SurfaceMetricsEpoch>,
    pub theme: Res<'w, SurfaceThemeEpoch>,
}

/// Shapes blocks and role headers in [`SHAPE_SLACK_SCREENS`] around the viewport
/// (sync within [`SYNC_SLACK_SCREENS`], streaming, or rich; backlog otherwise).
#[allow(clippy::too_many_arguments)]
pub fn shape_visible_blocks(
    entities: Res<EditorEntities>,
    geometries: Query<&ConversationGeometry>,
    computed_nodes: Query<&ComputedNode>,
    surface_targets: Query<(&super::ConversationSurface, &crate::view::ui_rtt::UiRttTexture)>,
    scroll_state: Res<ConversationScrollState>,
    text_metrics: Res<TextMetrics>,
    theme: Res<Theme>,
    fonts: Res<Assets<VelloFont>>,
    font_handles: Res<ShapingFonts>,
    epochs: ShapeEpochs,
    mut caches: ShapeCaches,
    atlas: Option<ResMut<MsdfAtlas>>,
    font_data: Option<ResMut<FontDataMap>>,
) {
    let Some(main_ent) = entities.main_cell else {
        return;
    };
    let Ok(geom) = geometries.get(main_ent) else {
        return;
    };
    let Some(font) = fonts.get(&font_handles.mono) else {
        return;
    };
    // Wait for atlas/font_data before stamping ShapeKeys that cannot be rasterized.
    let (Some(mut atlas), Some(mut font_data)) = (atlas, font_data) else {
        return;
    };

    let container_width = entities
        .conversation_container
        .and_then(|e| computed_nodes.get(e).ok())
        .map(|c| crate::view::ui_rtt::logical_content_size(c).x)
        .filter(|w| *w > 1.0);
    let Some(container_width) = container_width else {
        return;
    };
    let raster_scale = surface_targets.iter()
        .find(|(surface, _)| Some(surface.pane) == entities.conversation_container)
        .and_then(|(_, rtt)| (rtt.width > 0 && rtt.built_width > 0.0).then_some(rtt.width as f32 / rtt.built_width))
        .unwrap_or(text_metrics.scale_factor).max(f32::MIN_POSITIVE);

    let vh = if scroll_state.visible_height > 0.0 {
        scroll_state.visible_height
    } else {
        600.0
    };
    let offset = scroll_state.offset;
    let band = geom.visible_rows(offset, vh, SHAPE_SLACK_SCREENS * vh);
    let sync_band = geom.visible_rows(offset, vh, SYNC_SLACK_SCREENS * vh);
    let metrics_epoch = epochs.metrics.get();
    let theme_epoch = epochs.theme.get();

    caches.headers.sync_theme(theme_epoch);
    caches.labels.sync_epochs(metrics_epoch, theme_epoch);

    caches.shaped.tick = caches.shaped.tick.wrapping_add(1);
    let tick = caches.shaped.tick;

    let mut backlog: Vec<(f32, ShapeJob)> = Vec::new();

    for (i, row) in geom.rows()[band.clone()].iter().enumerate() {
        let row_index = band.start + i;
        match row.key {
            RowKey::Header(_) => {
                shape_role_label(
                    font,
                    row.role,
                    metrics_epoch,
                    &theme,
                    &mut caches.headers,
                    &mut atlas,
                    &mut font_data,
                );
            }
            RowKey::Block(id) => {
                let Some(formatted) = caches.content.get(&id) else {
                    continue;
                };
                let layout =
                    caches
                        .chrome
                        .layout(&id, container_width, row.indent_level, theme.indent_width);
                let wrap_width = layout.wrap_width;
                let label_spec = super::labels::block_label_spec(
                    caches.chrome.get(&id).and_then(|c| c.style.as_ref()),
                    formatted.border.excluded,
                );
                let mut labels = caches.labels.shape_block(
                    font,
                    &label_spec,
                    theme.label_font_size,
                    &mut atlas,
                    &mut font_data,
                );
                if formatted.border.kind == crate::view::BlockKind::ToolCall {
                    let color = caches.chrome.get(&id).and_then(|c| c.style.as_ref())
                        .map_or(theme.fg_dim, |style| style.color.with_alpha(1.0));
                    labels.command = caches.labels.shape(
                        font, &super::labels::LabelSpec { text: ">", color },
                        theme.label_font_size, &mut atlas, &mut font_data,
                    );
                }
                let rich_drawn = formatted.rich.is_some_and(RichKindInfo::is_drawn);
                let ansi_spanned = !formatted.style_spans.is_empty();
                let key = ShapeKey {
                    content_version: formatted.version,
                    wrap_width_bits: wrap_width.to_bits(),
                    collapsed: row.collapsed,
                    indent_level: row.indent_level,
                    metrics_epoch,
                    baked_theme_epoch: if rich_drawn || ansi_spanned {
                        theme_epoch
                    } else {
                        0
                    },
                    abc_raster_scale_bits: if formatted.rich == Some(RichKindInfo::Abc) { raster_scale.to_bits() } else { 0 },
                };
                let streaming = formatted.status == Status::Running;
                let color = formatted.color;
                let complex = !formatted.spans.is_empty() || rich_drawn || ansi_spanned;

                let mut key_match_settled = false;
                if let Some(existing) = caches.shaped.blocks.get_mut(&id)
                    && existing.key == key
                {
                    existing.last_used = tick;
                    // Padding can change (e.g. ToolResult joining its call) without moving wrap_width.
                    let height = layout.outer_height(existing.text_height);
                    let mut mutated = existing.x_offset != layout.text_x
                        || existing.y_offset != layout.text_y
                        || existing.height != height;
                    existing.x_offset = layout.text_x;
                    existing.y_offset = layout.text_y;
                    existing.height = height;
                    if !existing.labels.same_runs(&labels) {
                        existing.labels = labels.clone();
                        mutated = true;
                    }

                    if existing.color == color || !complex {
                        if existing.color != color {
                            recolor_block(existing, color);
                            mutated = true;
                        }
                        existing.streaming &= streaming;
                        key_match_settled = true;
                    }
                    if mutated {
                        caches.shaped.touch();
                    }
                }
                if key_match_settled {
                    continue;
                }

                let inherit = match caches.shaped.get(&id) {
                    Some(existing) if existing.streaming => {
                        let ranges = chunk_ranges(&formatted.text, CHUNK_LINES);
                        incremental_prefix(existing, &key, color, &formatted.text, &ranges, complex)
                            .map(|n| (n, ranges))
                    }
                    _ => None,
                };

                let style = block_text_style(&text_metrics, bevy_color_to_brush(color));

                if !sync_band.contains(&row_index) && !streaming && !rich_drawn && inherit.is_none()
                {
                    if !caches.tasks.is_pending(&id, &key) {
                        backlog.push((
                            (row.y_offset - offset).abs(),
                            ShapeJob {
                                block: id,
                                key,
                                font: font.clone(),
                                text: formatted.text.clone(),
                                spans: formatted.spans.clone(),
                                style_spans: formatted.style_spans.clone(),
                                style,
                                wrap_width,
                                chunk_lines: CHUNK_LINES,
                                color,
                                layout,
                            },
                        ));
                    }
                    continue;
                }

                caches.tasks.cancel(&id);

                let output = if rich_drawn {
                    let Some(kind) = formatted.rich_content.as_ref().map(|p| p.kind()) else {
                        continue;
                    };
                    super::rich::RichShaper {
                        font,
                        theme: &theme,
                        atlas: &mut atlas,
                        font_data: &mut font_data,
                        raster_scale,
                    }
                    .shape(kind, &formatted.text, &formatted.spans, &style, wrap_width)
                } else {
                    match inherit {
                    Some((n, ranges)) => {
                        let inherited: Vec<ShapedChunk> =
                            caches.shaped.blocks[&id].chunks[..n].to_vec();
                        shape_tail(
                            font,
                            inherited,
                            &formatted.text,
                            &formatted.spans,
                            &formatted.style_spans,
                            &style,
                            wrap_width,
                            &ranges,
                        )
                    }
                    None => shape_block(
                        font,
                        &formatted.text,
                        &formatted.spans,
                        &formatted.style_spans,
                        &style,
                        wrap_width,
                        CHUNK_LINES,
                    ),
                    }
                };
                output.apply_deferred(&mut atlas, &mut font_data);

                let glyph_count = output.chunks.iter().map(|c| c.glyphs.len()).sum();
                caches.shaped.insert(
                    id,
                    ShapedBlock {
                        key,
                        height: layout.outer_height(output.text_height),
                        text_height: output.text_height,
                        chunks: output.chunks,
                        x_offset: layout.text_x,
                        y_offset: layout.text_y,
                        glyph_count,
                        last_used: tick,
                        color,
                        text_len: formatted.text.len(),
                        streaming,
                        labels,
                    },
                );
            }
        }
    }

    spawn_backlog(&mut caches.tasks, backlog);

    if caches.shaped.len() > caches.content.len() {
        let content = &caches.content;
        let tasks = &mut caches.tasks;
        caches.shaped.retain(|id| {
            if content.get(id).is_some() {
                true
            } else {
                tasks.cancel(id);
                false
            }
        });
    }

    evict_shaped_blocks(&mut caches, geom, offset, vh);
}

fn spawn_backlog(tasks: &mut ShapeTasks, mut backlog: Vec<(f32, ShapeJob)>) {
    if backlog.is_empty() {
        return;
    }
    let room = MAX_SHAPE_TASKS_IN_FLIGHT.saturating_sub(tasks.in_flight());
    if room == 0 {
        return;
    }
    backlog.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (_, job) in backlog.into_iter().take(room) {
        tasks.spawn(job);
    }
}

#[allow(clippy::too_many_arguments)]
fn shape_tail(
    font: &VelloFont,
    inherited: Vec<ShapedChunk>,
    text: &str,
    spans: &[SpanBrush],
    style_spans: &[StyledSpan],
    style: &VelloTextStyle,
    wrap_width: f32,
    ranges: &[Range<usize>],
) -> ShapeOutput {
    let keep = inherited.len();
    let frozen = frozen_chunk_count(text, ranges, CHUNK_LINES);
    let max_advance = (wrap_width > 0.0).then_some(wrap_width);

    let mut out = ShapeOutput {
        text_height: inherited.iter().map(|c| c.height).sum(),
        chunks: inherited,
        ..Default::default()
    };
    for (i, range) in ranges.iter().enumerate().skip(keep) {
        shape_chunk(
            font,
            text,
            spans,
            style_spans,
            style,
            max_advance,
            range.clone(),
            i < frozen,
            &mut out,
        );
    }
    out
}

/// Drops LRU blocks outside `DESPAWN_MARGIN_SCREENS` (and never streaming blocks).
fn evict_shaped_blocks(
    caches: &mut ShapeCaches,
    geom: &ConversationGeometry,
    offset: f32,
    vh: f32,
) {
    if caches.shaped.total_glyphs() <= SHAPE_CACHE_MAX_GLYPHS {
        return;
    }

    let pinned_rows = geom.visible_rows(offset, vh, DESPAWN_MARGIN_SCREENS * vh);
    let pinned: HashSet<BlockId> = geom.rows()[pinned_rows]
        .iter()
        .filter_map(|row| match row.key {
            RowKey::Block(id) => Some(id),
            RowKey::Header(_) => None,
        })
        .collect();

    let mut candidates = eviction_candidates(&caches.shaped, &pinned);
    let total = caches.shaped.total_glyphs();
    for id in plan_evictions(&mut candidates, total, SHAPE_CACHE_MAX_GLYPHS) {
        caches.shaped.remove(&id);
        caches.tasks.cancel(&id);
    }
}

fn shape_role_label(
    font: &VelloFont,
    role: Role,
    metrics_epoch: u64,
    theme: &Theme,
    headers: &mut HeaderLabelCache,
    atlas: &mut MsdfAtlas,
    font_data: &mut FontDataMap,
) {
    if headers.get(role, metrics_epoch).is_some() {
        return;
    }

    let color = match role {
        Role::User => theme.fg,
        Role::Model => theme.block_assistant,
        Role::System => theme.fg_dim,
        Role::Tool | Role::Asset => theme.block_tool_call,
    };
    let text = match role {
        Role::User => "USER",
        Role::Model => "ASSISTANT",
        Role::System => "SYSTEM",
        Role::Tool => "TOOL",
        Role::Asset => "ASSET",
    };

    let brush = bevy_color_to_brush(color);
    let style = VelloTextStyle {
        brush: brush.clone(),
        font_size: role_divider::ROLE_LABEL_FONT_SIZE,
        ..default()
    };
    let layout = font.layout(text, &style, VelloTextAlign::Left, None);
    let width = layout.width();
    let height = layout.height();
    let div = role_divider::compute_role_divider_layout(
        width as f64,
        theme.label_inset as f64,
        theme.label_pad as f64,
    );
    // Vertically centered in the header row, whose height on this path is the
    // theme constant the geometry reconcile already reserves for it.
    let y_offset = ((theme.role_header_height - height) * 0.5).max(0.0);

    let mut fonts = Vec::new();
    collect_fonts(&layout, &mut fonts);
    for font in &fonts {
        font_data.register(font);
    }
    let (glyphs, keys) = collect_msdf_glyphs_deferred(&layout, &[], &brush, (0.0, 0.0));
    for key in keys {
        atlas.request(key);
    }

    headers.labels.insert(
        (role_index(role), metrics_epoch),
        ShapedLabel {
            glyphs: Arc::new(glyphs),
            x_offset: div.label_x as f32,
            y_offset,
            width,
        },
    );
}

/// Applies row measurements and returns the scroll anchor delta for rows fully
/// above `viewport_top` against pre-measure offsets.
pub fn apply_measurements(
    geom: &mut ConversationGeometry,
    measurements: &[(RowKey, f32, f32, u64)],
    viewport_top: f32,
) -> f32 {
    let mut anchor_delta = 0.0_f32;
    for &(key, height, margin, version) in measurements {
        let Some((old_y, old_h)) = row_extent(geom, key) else {
            continue;
        };
        let above_viewport = old_y + old_h <= viewport_top;
        let delta = geom.measure(key, height, margin, version);
        if above_viewport {
            anchor_delta += delta;
        }
    }
    geom.recompute_offsets();
    anchor_delta
}

fn row_extent(geom: &ConversationGeometry, key: RowKey) -> Option<(f32, f32)> {
    match key {
        RowKey::Block(id) => geom.block_row(&id).map(|r| (r.y_offset, r.height)),
        RowKey::Header(id) => geom.header_row(&id).map(|r| (r.y_offset, r.height)),
    }
}

/// Feeds shaped block heights into `ConversationGeometry` and compensates
/// scroll offset for rows resized above the viewport.
pub fn apply_shaped_measurements(
    entities: Res<EditorEntities>,
    mut geometries: Query<&mut ConversationGeometry>,
    shaped: Res<ShapedBlockCache>,
    theme: Res<Theme>,
    mut scroll_state: ResMut<ConversationScrollState>,
    mut last_tail: Local<Option<BlockId>>,
) {
    let Some(main_ent) = entities.main_cell else {
        return;
    };
    let Ok(mut geom) = geometries.get_mut(main_ent) else {
        return;
    };

    let tail_now = geom
        .rows()
        .iter()
        .rev()
        .find_map(|r| match r.key {
            RowKey::Block(id) => Some(id),
            RowKey::Header(_) => None,
        });
    if let Some(tail) = tail_now
        && let Some(prev) = *last_tail
        && tail.context_id == prev.context_id
        && tail != prev
    {
        scroll_state.new_blocks_added = true;
    }
    if tail_now.is_some() {
        *last_tail = tail_now;
    }

    let mut measurements: Vec<(RowKey, f32, f32, u64)> = Vec::new();
    for row in geom.rows() {
        match row.key {
            RowKey::Block(id) => {
                let Some(block) = shaped.get(&id) else {
                    continue;
                };
                if (row.height - block.height).abs() <= 0.01 && row.measured_version != 0 {
                    continue;
                }
                measurements.push((
                    row.key,
                    block.height,
                    row.margin_bottom,
                    block.key.content_version,
                ));
            }
            RowKey::Header(_) => {
                if row.measured_version != 0 {
                    continue;
                }
                measurements.push((
                    row.key,
                    theme.role_header_height,
                    row.margin_bottom,
                    1,
                ));
            }
        }
    }

    if measurements.is_empty() && !scroll_state.new_blocks_added {
        if (scroll_state.content_height - geom.content_height).abs() > 0.5 {
            scroll_state.content_height = geom.content_height;
        }
        return;
    }

    let anchor_delta = apply_measurements(&mut geom, &measurements, scroll_state.offset);

    if scroll_state.new_blocks_added {
        scroll_state.pending_scroll_anchor = Some(scroll_state.content_height);
        scroll_state.new_blocks_added = false;
    }

    if (scroll_state.content_height - geom.content_height).abs() > 0.5 {
        scroll_state.content_height = geom.content_height;
    }

    if anchor_delta.abs() > 0.5 && !scroll_state.following {
        scroll_state.offset = (scroll_state.offset + anchor_delta).max(0.0);
        scroll_state.target_offset = (scroll_state.target_offset + anchor_delta).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockKind, ContextId, PrincipalId};

    use crate::cell::block_border::BorderInputs;
    use crate::text::msdf::layout_bridge::collect_msdf_glyphs_deferred;
    use crate::text::shaping::load_into_font_context;
    use crate::view::geometry::{EstimateParams, RowSeed};
    use crate::view::surface::chrome::{BlockChrome, BlockChromeCache};
    use crate::view::surface::content::BlockContentCache;
    use crate::view::surface::labels::LabelRunCache;

    fn bid(seq: u64) -> BlockId {
        use std::sync::OnceLock;
        static IDS: OnceLock<(ContextId, PrincipalId)> = OnceLock::new();
        let (ctx, prin) = IDS.get_or_init(|| (ContextId::new(), PrincipalId::new()));
        BlockId::new(*ctx, *prin, seq)
    }

    fn params() -> EstimateParams {
        EstimateParams {
            cols: 100,
            line_height: 30.0,
            block_spacing: 12.0,
            role_header_height: 20.0,
            role_header_spacing: 4.0,
        }
    }

    fn seed() -> RowSeed {
        RowSeed {
            text_len: 40,
            newline_count: 0,
            role: Role::User,
            kind: BlockKind::Text,
            collapsed: false,
            parent_id: None,
        }
    }

    /// Same-role blocks: header (20 + 4) at y=0, then blocks of 42 pitch
    /// (30 + 12) from y=24.
    fn strip(n: u64) -> ConversationGeometry {
        let mut geom = ConversationGeometry::default();
        let ids: Vec<BlockId> = (1..=n).map(bid).collect();
        geom.reconcile(&ids, |_| Some(seed()), &params(), 1);
        geom.recompute_offsets();
        geom
    }

    fn mono() -> VelloFont {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/fonts/NotoMono-Regular.ttf"
        ))
        .expect("shipped test font must be present");
        load_into_font_context(bytes)
    }

    fn style() -> VelloTextStyle {
        block_text_style(&TextMetrics::default(), bevy_color_to_brush(Color::WHITE))
    }

    #[test]
    fn long_tokens_wrap_inside_the_conversation_column() {
        let font = mono();
        let text = "abcdefgh0123456789".repeat(12);
        let wrap = 180.0;
        let style = style();
        let spans = [SpanBrush {
            start: 0,
            end: text.len(),
            brush: bevy_color_to_brush(Color::WHITE),
        }];
        let styled = [StyledSpan {
            start: 0,
            end: text.len(),
            brush: StyledBrush {
                color: [255, 255, 255, 255],
                ..default()
            },
            bg: None,
            ink: [255, 255, 255, 255],
            underline: false,
            strikethrough: false,
        }];
        for (spans, styled) in [(&[][..], &[][..]), (&spans[..], &[][..]), (&[][..], &styled[..])] {
            let output = shape_block(&font, &text, spans, styled, &style, wrap, CHUNK_LINES);
            let glyphs = &output.chunks[0].glyphs;
            assert_eq!(glyphs.len(), text.len(), "wrapping must preserve every glyph");
            assert!(output.text_height > style.font_size * 2.0, "long tokens must occupy several lines");
            assert!(glyphs.iter().all(|glyph| glyph.x >= 0.0 && glyph.x < wrap),
                "glyph origins must remain inside the wrap width");
        }
    }

    /// A styled span covering only a chunk-closing newline must not reach parley.
    #[test]
    fn a_styled_span_on_a_chunk_boundary_newline_shapes_without_panicking() {
        let font = mono();
        let text = "one\ntwo\nthree\n";
        let boundary = "one\ntwo\n".len();
        let styled = StyledSpan {
            start: boundary - 1,
            end: boundary,
            brush: crate::text::ansi::StyledBrush {
                color: [0, 0, 255, 255],
                style_index: 1,
                importance: 1.0,
            },
            bg: Some([255, 255, 255, 255]),
            ink: [0, 0, 255, 255],
            underline: false,
            strikethrough: false,
        };
        let out = shape_block(&font, text, &[], &[styled], &style(), 10_000.0, 2);
        assert_eq!(out.chunks.len(), 2);

        let span = SpanBrush {
            start: boundary - 1,
            end: boundary,
            brush: Brush::Solid(peniko::Color::from_rgba8(0, 0, 255, 255)),
        };
        let out = shape_block(&font, text, &[span], &[], &style(), 10_000.0, 2);
        assert_eq!(out.chunks.len(), 2);
    }

    // ---- ShapeKey --------------------------------------------------------

    fn key() -> ShapeKey {
        ShapeKey {
            content_version: 7,
            wrap_width_bits: 800.0_f32.to_bits(),
            collapsed: false,
            indent_level: 0,
            metrics_epoch: 3,
            baked_theme_epoch: 0,
            abc_raster_scale_bits: 0,
        }
    }

    #[test]
    fn every_shape_key_field_forces_a_reshape() {
        let base = key();
        let variants = [
            ShapeKey { content_version: 8, ..base },
            ShapeKey { wrap_width_bits: 640.0_f32.to_bits(), ..base },
            ShapeKey { collapsed: true, ..base },
            ShapeKey { indent_level: 1, ..base },
            ShapeKey { metrics_epoch: 4, ..base },
            ShapeKey { baked_theme_epoch: 1, ..base },
            ShapeKey { abc_raster_scale_bits: 1.0_f32.to_bits(), ..base },
        ];
        for (i, variant) in variants.iter().enumerate() {
            assert_ne!(*variant, base, "ShapeKey field {i} does not affect equality");
        }
        assert_eq!(key(), base, "an identical key must match");
    }

    // ---- wrap width ------------------------------------------------------

    #[test]
    fn wrap_width_subtracts_the_indent() {
        assert_eq!(surface_wrap_width(800.0, 0, 24.0), 800.0);
        assert_eq!(surface_wrap_width(800.0, 2, 24.0), 752.0);
    }

    #[test]
    fn wrap_width_never_goes_non_positive() {
        // A deeply indented block in a narrow pane still gets a layout width
        // parley can use rather than a zero/negative max_advance.
        assert_eq!(surface_wrap_width(20.0, 10, 24.0), 1.0);
    }

    // ---- shaped heights --------------------------------------------------

    #[test]
    fn shaped_height_is_line_height_times_lines() {
        let font = mono();
        let one_line = shape_block(&font, "one", &[], &[], &style(), 10_000.0, CHUNK_LINES).text_height;
        assert!(one_line > 0.0, "a single line must have a height");

        for lines in [2_usize, 5, 40] {
            let text = vec!["one"; lines].join("\n");
            let height =
                shape_block(&font, &text, &[], &[], &style(), 10_000.0, CHUNK_LINES).text_height;
            assert!(
                (height - one_line * lines as f32).abs() < 0.05,
                "{lines} lines measured {height}, expected {}",
                one_line * lines as f32,
            );
        }
    }

    #[test]
    fn block_height_is_the_sum_of_its_chunk_heights() {
        let font = mono();
        let text = (0..200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = shape_block(&font, &text, &[], &[], &style(), 10_000.0, CHUNK_LINES);
        let chunks = &out.chunks;
        assert!(chunks.len() > 1, "test premise: 200 lines must chunk");
        let stacked: f32 = chunks.iter().map(|c| c.height).sum();
        assert!((out.text_height - stacked).abs() < 0.01);
        assert_eq!(
            chunks.last().unwrap().byte_range.end,
            text.len(),
            "chunks must tile the whole text",
        );
    }

    #[test]
    fn shape_block_stacks_chunks_where_a_whole_layout_would_put_them() {
        let font = mono();
        let text = (0..150)
            .map(|i| format!("line {i} with a little more text on it"))
            .collect::<Vec<_>>()
            .join("\n");
        let wrap = 220.0_f32;

        let whole = font.layout(&text, &style(), VelloTextAlign::Left, Some(wrap));
        let (expected, _) =
            collect_msdf_glyphs_deferred(&whole, &[], &style().brush, (0.0, 0.0));

        let chunks = shape_block(&font, &text, &[], &[], &style(), wrap, CHUNK_LINES).chunks;
        assert!(chunks.len() > 1, "test premise: the text must chunk");

        let mut actual = Vec::new();
        let mut y = 0.0_f32;
        for chunk in &chunks {
            for glyph in chunk.glyphs.iter() {
                let mut g = glyph.clone();
                g.y += y;
                actual.push(g);
            }
            y += chunk.height;
        }

        assert_eq!(expected.len(), actual.len(), "glyph count differs");
        for (i, (a, b)) in expected.iter().zip(actual.iter()).enumerate() {
            assert_eq!(a.key, b.key, "glyph {i} differs");
            assert_eq!(a.x, b.x, "glyph {i} moved horizontally");
            // Sub-pixel: parley re-quantizes baselines per layout. See the
            // `chunk` module docs — the bound is one rounding, and it does not
            // accumulate.
            assert!((a.y - b.y).abs() < 1.0, "glyph {i} y: {} vs {}", a.y, b.y);
        }
    }

    // ---- ANSI spans: glyphs + the geometry lane --------------------------

    /// Resolve kernel spans the way `content::sync_block_content` does, then
    /// shape them the way the surface does. White default text, black
    /// background, the shipped ANSI palette.
    fn ansi_shape(text: &str, spans: &[kaijutsu_types::StyleSpan]) -> ShapeOutput {
        let resolved = crate::text::ansi::resolve_style_spans(
            spans,
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            &crate::ui::theme::AnsiColors::default().palette_256(),
        );
        shape_block(
            &mono(),
            text,
            &[],
            &resolved,
            &style(),
            10_000.0,
            CHUNK_LINES,
        )
    }

    fn ansi_span(start: u32, end: u32) -> kaijutsu_types::StyleSpan {
        kaijutsu_types::StyleSpan {
            start,
            end,
            fg: None,
            bg: None,
            attrs: kaijutsu_types::StyleAttrs::default(),
        }
    }

    /// The plain-text path emits geometry for the first time. A background
    /// span becomes one filled quad — six vertices, all of them the resolved
    /// palette color — drawn under the glyphs.
    #[test]
    fn a_background_span_emits_a_quad_under_the_glyphs() {
        let out = ansi_shape(
            "hello world",
            &[kaijutsu_types::StyleSpan {
                bg: Some(kaijutsu_types::StyleColor::Indexed(4)),
                ..ansi_span(0, 5)
            }],
        );
        let geometry = &out.chunks[0].geometry;
        assert_eq!(geometry.len(), 6, "one rect is two triangles");

        let palette = crate::ui::theme::AnsiColors::default().palette_256();
        let expected = [
            (palette[4][0] * 255.0) as u8,
            (palette[4][1] * 255.0) as u8,
            (palette[4][2] * 255.0) as u8,
            255,
        ];
        assert!(
            geometry.iter().all(|v| v.color == expected),
            "the quad must carry the *resolved* palette color: {:?}",
            geometry[0].color,
        );
        // The quad covers "hello" and stops there, not the whole line.
        let right = geometry.iter().map(|v| v.x).fold(f32::MIN, f32::max);
        let width = out.chunks[0].glyphs[0].font_size;
        assert!(right > 0.0 && right < width * 11.0, "quad right edge {right}");
    }

    /// Underline and strikethrough are two strokes, not one: a span carrying
    /// both must emit both, and neither may be swallowed by the other.
    #[test]
    fn underline_and_strikethrough_are_separate_strokes() {
        let none = ansi_shape("abcdef", &[]);
        assert!(none.chunks[0].geometry.is_empty(), "no spans, no geometry");

        let under = ansi_shape(
            "abcdef",
            &[kaijutsu_types::StyleSpan {
                attrs: kaijutsu_types::StyleAttrs::UNDERLINE,
                ..ansi_span(0, 6)
            }],
        );
        assert_eq!(under.chunks[0].geometry.len(), 6);

        let both = ansi_shape(
            "abcdef",
            &[kaijutsu_types::StyleSpan {
                attrs: kaijutsu_types::StyleAttrs::UNDERLINE
                    | kaijutsu_types::StyleAttrs::STRIKETHROUGH,
                ..ansi_span(0, 6)
            }],
        );
        assert_eq!(both.chunks[0].geometry.len(), 12);

        // A strikethrough sits above the baseline and an underline below it,
        // so the two strokes cannot share a y.
        let ys: Vec<f32> = both.chunks[0].geometry.iter().map(|v| v.y).collect();
        let (lo, hi) = ys.iter().fold((f32::MAX, f32::MIN), |(lo, hi), y| {
            (lo.min(*y), hi.max(*y))
        });
        assert!(hi - lo > 2.0, "strokes at {lo}..{hi} are on top of each other");
    }

    /// A decoration's color is **baked**, and it is baked from the palette
    /// rather than from the glyph color — an indexed foreground defers its
    /// glyph color to the GPU table, and a quad has no table to defer to.
    #[test]
    fn a_decoration_bakes_the_indexed_color_the_glyph_defers() {
        let out = ansi_shape(
            "abc",
            &[kaijutsu_types::StyleSpan {
                fg: Some(kaijutsu_types::StyleColor::Indexed(2)),
                attrs: kaijutsu_types::StyleAttrs::UNDERLINE,
                ..ansi_span(0, 3)
            }],
        );
        assert!(
            out.chunks[0].glyphs.iter().all(|g| g.style_index == 3
                && g.color == [255, 255, 255, 255]),
            "the glyph keeps the default color and defers to table index 3",
        );
        let ink = out.chunks[0].geometry[0].color;
        assert_ne!(
            ink,
            [255, 255, 255, 255],
            "the underline must carry slot 2, not the default text color",
        );
    }

    /// Spans are authored against the whole block and sliced per chunk. A span
    /// that straddles a boundary has to draw in *both* chunks, clipped to each
    /// — the same property `slice_spans` guarantees for brush spans.
    #[test]
    fn a_span_straddling_a_chunk_boundary_draws_in_both_chunks() {
        let text = (0..CHUNK_LINES * 2)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = ansi_shape(
            &text,
            &[kaijutsu_types::StyleSpan {
                bg: Some(kaijutsu_types::StyleColor::Rgb(9, 9, 9)),
                ..ansi_span(0, text.len() as u32)
            }],
        );
        assert!(out.chunks.len() > 1, "test premise: the text must chunk");
        for (i, chunk) in out.chunks.iter().enumerate() {
            assert!(
                !chunk.geometry.is_empty(),
                "chunk {i} lost the span that covers it",
            );
        }
    }

    /// An ANSI block still chunks, still stacks, and still measures the same
    /// height as the plain path — styling is not allowed to move a glyph.
    #[test]
    fn ansi_spans_do_not_move_glyphs_or_change_the_height() {
        let text = "the quick brown fox jumps over the lazy dog";
        let plain = ansi_shape(text, &[]);
        let styled = ansi_shape(
            text,
            &[kaijutsu_types::StyleSpan {
                fg: Some(kaijutsu_types::StyleColor::Indexed(1)),
                bg: Some(kaijutsu_types::StyleColor::Indexed(4)),
                attrs: kaijutsu_types::StyleAttrs::BOLD
                    | kaijutsu_types::StyleAttrs::UNDERLINE,
                ..ansi_span(4, 9)
            }],
        );
        assert_eq!(plain.text_height, styled.text_height);
        assert_eq!(plain.chunks[0].glyphs.len(), styled.chunks[0].glyphs.len());
        for (a, b) in plain.chunks[0]
            .glyphs
            .iter()
            .zip(styled.chunks[0].glyphs.iter())
        {
            assert_eq!(a.key, b.key);
            assert_eq!(a.x, b.x);
            assert_eq!(a.y, b.y);
        }
    }

    #[test]
    fn empty_text_still_shapes_one_chunk() {
        let font = mono();
        let out = shape_block(&font, "", &[], &[], &style(), 400.0, CHUNK_LINES);
        assert_eq!(out.chunks.len(), 1);
        assert!(out.chunks[0].glyphs.is_empty());
        assert!(out.glyph_keys.is_empty());
        assert!(out.text_height >= 0.0);
        assert!(!out.chunks[0].frozen, "an empty chunk is still open");
    }


    // ---- slice 3: incremental tail ---------------------------------------

    /// Wrap a `ShapeOutput` the way the shape pass does, so the tail-path
    /// tests exercise the same `ShapedBlock` shape production builds.
    fn shaped_from(out: ShapeOutput, key: ShapeKey, text: &str, streaming: bool) -> ShapedBlock {
        ShapedBlock {
            key,
            glyph_count: out.chunks.iter().map(|c| c.glyphs.len()).sum(),
            height: out.text_height,
            text_height: out.text_height,
            chunks: out.chunks,
            x_offset: 0.0,
            y_offset: 0.0,
            last_used: 0,
            color: Color::WHITE,
            text_len: text.len(),
            streaming,
            labels: crate::view::surface::labels::BlockLabels::default(),
        }
    }

    /// A block long enough to fill one chunk and open a second.
    fn streamed_text(extra_lines: usize) -> String {
        (0..CHUNK_LINES + extra_lines)
            .map(|i| format!("line {i} of a streamed reply"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_tail_append_reuses_the_frozen_chunks_by_pointer() {
        let font = mono();
        let text = streamed_text(5);
        let key = key();

        let first = shape_block(&font, &text, &[], &[], &style(), 10_000.0, CHUNK_LINES);
        assert!(first.chunks.len() >= 2, "test premise: the text must chunk");
        assert!(first.chunks[0].frozen, "a full chunk must freeze");
        assert!(
            !first.chunks.last().unwrap().frozen,
            "the open tail must not freeze",
        );
        let existing = shaped_from(first, key, &text, true);

        // The stream appends one more line.
        let grown = format!("{text}\nline extra");
        let grown_key = ShapeKey {
            content_version: key.content_version + 1,
            ..key
        };
        let ranges = chunk_ranges(&grown, CHUNK_LINES);
        let inherit = incremental_prefix(&existing, &grown_key, Color::WHITE, &grown, &ranges, false)
            .expect("an append to a streaming block must take the tail path");
        assert_eq!(inherit, 1, "exactly the frozen prefix comes across");

        let out = shape_tail(
            &font,
            existing.chunks[..inherit].to_vec(),
            &grown,
            &[],
            &[],
            &style(),
            10_000.0,
            &ranges,
        );

        assert!(
            Arc::ptr_eq(&out.chunks[0].glyphs, &existing.chunks[0].glyphs),
            "a frozen chunk must be carried forward as the same allocation",
        );
        assert!(
            !Arc::ptr_eq(
                &out.chunks[1].glyphs,
                &existing.chunks[1].glyphs,
            ),
            "the open tail must actually have been re-shaped",
        );

        // The cheap answer and the expensive answer must be the same answer.
        let whole = shape_block(&font, &grown, &[], &[], &style(), 10_000.0, CHUNK_LINES);
        assert_eq!(out.chunks.len(), whole.chunks.len());
        assert!(
            (out.text_height - whole.text_height).abs() < 0.01,
            "tail-shaped height {} vs whole {}",
            out.text_height,
            whole.text_height,
        );
        for (i, (a, b)) in out.chunks.iter().zip(whole.chunks.iter()).enumerate() {
            assert_eq!(a.byte_range, b.byte_range, "chunk {i} range");
            assert_eq!(a.glyphs.len(), b.glyphs.len(), "chunk {i} glyph count");
            assert_eq!(a.frozen, b.frozen, "chunk {i} frozen flag");
        }
    }

    #[test]
    fn a_chunk_freezes_as_soon_as_it_fills() {
        let font = mono();
        let text = streamed_text(5);
        let mut block = shaped_from(shape_block(&font, &text, &[], &[], &style(), 10_000.0, CHUNK_LINES), key(), &text, true);
        let mut text = text;

        // Push past the second chunk boundary one line at a time.
        for i in 0..CHUNK_LINES {
            text = format!("{text}\nappended {i}");
            let next = ShapeKey {
                content_version: block.key.content_version + 1,
                ..block.key
            };
            let ranges = chunk_ranges(&text, CHUNK_LINES);
            let inherit = incremental_prefix(&block, &next, Color::WHITE, &text, &ranges, false)
                .expect("every append must stay on the tail path");
            let out = shape_tail(
                &font,
                block.chunks[..inherit].to_vec(),
                &text,
                &[],
                &[],
                &style(),
                10_000.0,
                &ranges,
            );
            block = shaped_from(out, next, &text, true);
        }

        assert!(block.chunks.len() >= 3, "test premise: a third chunk opened");
        assert!(
            block.chunks[1].frozen,
            "the second chunk must have frozen once it filled",
        );
        let whole = shape_block(&font, &text, &[], &[], &style(), 10_000.0, CHUNK_LINES);
        assert!(
            (block.text_height - whole.text_height).abs() < 0.05,
            "{} incremental appends drifted: {} vs {}",
            CHUNK_LINES,
            block.text_height,
            whole.text_height,
        );
    }

    #[test]
    fn the_incremental_gate_rejects_everything_it_should() {
        let font = mono();
        let text = streamed_text(5);
        let out = shape_block(&font, &text, &[], &[], &style(), 10_000.0, CHUNK_LINES);
        let base = key();
        let streaming = shaped_from(out, base, &text, true);
        let grown = format!("{text}\nline extra");
        let grown_ranges = chunk_ranges(&grown, CHUNK_LINES);
        let next = ShapeKey {
            content_version: base.content_version + 1,
            ..base
        };

        // Sanity: the honest case is accepted.
        assert!(incremental_prefix(&streaming, &next, Color::WHITE, &grown, &grown_ranges, false).is_some());

        // A settled block: its text can have been *edited*, so equal byte
        // ranges say nothing about equal bytes.
        let mut settled = streaming.clone();
        settled.streaming = false;
        assert_eq!(
            incremental_prefix(&settled, &next, Color::WHITE, &grown, &grown_ranges, false),
            None,
            "a Done block must re-shape whole",
        );

        // A wrap-width change re-flows every line, frozen or not.
        let rewrapped = ShapeKey {
            wrap_width_bits: 320.0_f32.to_bits(),
            ..next
        };
        assert_eq!(
            incremental_prefix(&streaming, &rewrapped, Color::WHITE, &grown, &grown_ranges, false),
            None,
            "a resize must re-shape whole",
        );

        // A metrics change (font size) likewise.
        let remetriced = ShapeKey {
            metrics_epoch: next.metrics_epoch + 1,
            ..next
        };
        assert_eq!(
            incremental_prefix(&streaming, &remetriced, Color::WHITE, &grown, &grown_ranges, false),
            None,
        );

        // Text that shrank is not an append.
        let shrunk = &text[..text.len() / 2];
        let shrunk_ranges = chunk_ranges(shrunk, CHUNK_LINES);
        assert_eq!(
            incremental_prefix(&streaming, &next, Color::WHITE, shrunk, &shrunk_ranges, false),
            None,
            "a truncation must re-shape whole",
        );

        // A frozen range that no longer tiles the same bytes (an edit that
        // grew an early line) must be rejected even though the text got
        // longer.
        let edited = format!("prefix inserted at the very top\n{grown}");
        let edited_ranges = chunk_ranges(&edited, CHUNK_LINES);
        assert_eq!(
            incremental_prefix(&streaming, &next, Color::WHITE, &edited, &edited_ranges, false),
            None,
            "a shifted frozen range must re-shape whole",
        );

        // A color change: frozen chunks carry their colors baked in, so
        // inheriting them under a new palette would leave the head of the
        // block in the old theme while its tail arrived in the new one.
        assert_eq!(
            incremental_prefix(
                &streaming,
                &next,
                Color::srgb(1.0, 0.0, 0.5),
                &grown,
                &grown_ranges,
                false,
            ),
            None,
            "a repainted streaming block must re-shape whole",
        );

        // Spanned blocks NEVER take the tail path: byte-identical frozen
        // ranges don't prove the rendering is unchanged when spans re-derive
        // over the whole text (setext heading retro-coloring a frozen line;
        // an md_*-token theme change moving brushes under a still base
        // color). Same inputs that pass for span-free text must refuse.
        assert_eq!(
            incremental_prefix(&streaming, &next, Color::WHITE, &grown, &grown_ranges, true),
            None,
            "a spanned streaming block must re-shape whole",
        );

        // Nothing frozen yet: a short streaming block has one open chunk and
        // there is nothing to inherit.
        let short = "one\ntwo";
        let short_block = shaped_from(
            shape_block(&font, short, &[], &[], &style(), 10_000.0, CHUNK_LINES),
            base,
            short,
            true,
        );
        let short_grown = "one\ntwo\nthree";
        assert_eq!(
            incremental_prefix(
                &short_block,
                &next,
                Color::WHITE,
                short_grown,
                &chunk_ranges(short_grown, CHUNK_LINES),
                false,
            ),
            None,
            "with no frozen chunk the tail path has nothing to save",
        );
    }

    // ---- slice 3: async backlog ------------------------------------------

    /// A task per `(block, key)`, not per frame. The shape band is walked
    /// every tick, so without this guard a backlog row would spawn a duplicate
    /// task 60 times a second until the first one finished.
    #[test]
    fn a_second_task_is_not_spawned_for_an_in_flight_key() {
        let mut tasks = ShapeTasks::default();
        let id = bid(1);
        let k = key();

        assert!(!tasks.is_pending(&id, &k));
        tasks.note_spawned(id, k);
        assert!(tasks.is_pending(&id, &k), "the spawn must be remembered");
        assert_eq!(tasks.in_flight(), 1);

        // Same block, newer key: a different request, so it is *not* pending
        // and the newer spawn replaces the older one's claim.
        let newer = ShapeKey {
            content_version: k.content_version + 1,
            ..k
        };
        assert!(!tasks.is_pending(&id, &newer));
        tasks.note_spawned(id, newer);
        assert_eq!(tasks.in_flight(), 1, "one claim per block, always the newest");
    }

    /// Last-writer-wins, decided by what the main thread most recently asked
    /// for. The old task still finishes — nothing cancels a running future —
    /// so the drop has to happen on arrival or the cache ends up holding a
    /// shaping of text that has already moved on.
    #[test]
    fn a_stale_async_result_is_dropped() {
        let mut tasks = ShapeTasks::default();
        let id = bid(1);
        let old = key();
        let new = ShapeKey {
            content_version: old.content_version + 1,
            ..old
        };

        tasks.note_spawned(id, old);
        tasks.note_spawned(id, new);

        assert!(
            !tasks.accept(&id, &old),
            "the superseded task's result must be dropped",
        );
        assert!(
            tasks.accept(&id, &new),
            "the current task's result must be applied",
        );
        assert_eq!(tasks.in_flight(), 0, "accepting clears the claim");
        assert!(
            !tasks.accept(&id, &new),
            "a result can only be accepted once",
        );
    }

    /// The main thread shaping a block itself supersedes anything in flight
    /// for it — otherwise a backlog result landing a frame later would
    /// overwrite the synchronous answer with an older one.
    #[test]
    fn a_cancelled_blocks_result_is_dropped() {
        let mut tasks = ShapeTasks::default();
        let id = bid(1);
        let k = key();
        tasks.note_spawned(id, k);
        tasks.cancel(&id);
        assert!(!tasks.accept(&id, &k));
        assert_eq!(tasks.in_flight(), 0);
    }

    /// The job → result path is a pure function, so it can be checked without
    /// a task pool: what a task would produce must equal what the synchronous
    /// path produces for the same inputs. If these ever diverge, whether a
    /// block was near the viewport when it shaped becomes visible.
    #[test]
    fn a_backlog_job_shapes_exactly_what_the_sync_path_would() {
        let font = mono();
        let text = streamed_text(3);
        let layout = super::super::chrome::surface_block_layout(800.0, 0, 24.0, 0.0, None);

        let result = run_shape_job(ShapeJob {
            block: bid(1),
            key: key(),
            font: font.clone(),
            text: text.clone(),
            spans: Vec::new(),
            style_spans: Vec::new(),
            style: style(),
            wrap_width: layout.wrap_width,
            chunk_lines: CHUNK_LINES,
            color: Color::WHITE,
            layout,
        });
        let direct = shape_block(&font, &text, &[], &[], &style(), layout.wrap_width, CHUNK_LINES);

        assert_eq!(result.block, bid(1));
        assert_eq!(result.text_len, text.len());
        assert_eq!(result.output.chunks.len(), direct.chunks.len());
        assert_eq!(result.output.text_height, direct.text_height);
        assert_eq!(result.output.glyph_keys, direct.glyph_keys);
        for (a, b) in result.output.chunks.iter().zip(direct.chunks.iter()) {
            assert_eq!(a.byte_range, b.byte_range);
            assert_eq!(a.frozen, b.frozen);
            assert_eq!(a.glyphs.len(), b.glyphs.len());
        }
        assert!(
            !result.output.fonts.is_empty(),
            "the task must carry back the fonts the main thread has to register",
        );
    }

    // ---- slice 3: eviction ------------------------------------------------

    fn cached(glyphs: usize, last_used: u64, streaming: bool) -> ShapedBlock {
        ShapedBlock {
            key: key(),
            chunks: Vec::new(),
            height: 10.0,
            text_height: 10.0,
            x_offset: 0.0,
            y_offset: 0.0,
            glyph_count: glyphs,
            last_used,
            color: Color::WHITE,
            text_len: 0,
            streaming,
            labels: crate::view::surface::labels::BlockLabels::default(),
        }
    }

    #[test]
    fn a_cache_inside_its_budget_evicts_nothing() {
        let mut candidates = vec![(bid(1), 100, 1), (bid(2), 100, 2)];
        assert!(plan_evictions(&mut candidates, 200, 1000).is_empty());
        // Exactly at the budget is inside it.
        assert!(plan_evictions(&mut candidates, 200, 200).is_empty());
    }

    /// Least-recently-used first, and only as many as the budget demands —
    /// eviction is a trim, not a purge.
    #[test]
    fn eviction_drops_the_oldest_until_the_budget_fits() {
        let mut candidates = vec![
            (bid(1), 100, 30), // newest
            (bid(2), 100, 10), // oldest
            (bid(3), 100, 20),
        ];
        let evicted = plan_evictions(&mut candidates, 300, 150);
        assert_eq!(
            evicted,
            vec![bid(2), bid(3)],
            "oldest first, stopping as soon as 300 - freed <= 150",
        );
    }

    /// Pinned glyphs count against the budget but can never be freed. When the
    /// pinned set alone busts it, eviction takes everything it may and stops —
    /// the honest outcome, rather than dropping a row that is on screen.
    #[test]
    fn a_budget_smaller_than_the_pinned_set_evicts_only_what_it_may() {
        // 1000 glyphs total, of which only 200 are evictable.
        let mut candidates = vec![(bid(9), 200, 1)];
        let evicted = plan_evictions(&mut candidates, 1000, 100);
        assert_eq!(evicted, vec![bid(9)]);
    }

    /// The two pins, at the seam that applies them: a block in the window and
    /// a streaming block anywhere are both invisible to eviction.
    #[test]
    fn in_window_and_streaming_blocks_are_never_eviction_candidates() {
        let mut cache = ShapedBlockCache::default();
        cache.insert_for_test(bid(1), cached(10, 1, false)); // pinned by window
        cache.insert_for_test(bid(2), cached(20, 2, true)); // streaming
        cache.insert_for_test(bid(3), cached(30, 3, false)); // evictable

        let pinned: HashSet<BlockId> = [bid(1)].into_iter().collect();
        let candidates = eviction_candidates(&cache, &pinned);
        assert_eq!(
            candidates,
            vec![(bid(3), 30, 3)],
            "only the out-of-window, settled block may be evicted",
        );
    }

    /// The budget is read every frame, so the running total has to be right —
    /// a drift either stalls eviction forever or evicts a cache that fits.
    #[test]
    fn the_glyph_total_tracks_every_insert_and_remove() {
        let mut cache = ShapedBlockCache::default();
        assert_eq!(cache.total_glyphs(), 0);

        cache.insert_for_test(bid(1), cached(100, 1, false));
        cache.insert_for_test(bid(2), cached(250, 1, false));
        assert_eq!(cache.total_glyphs(), 350);

        // Replacing an entry accounts for both sides.
        cache.insert_for_test(bid(1), cached(40, 2, false));
        assert_eq!(cache.total_glyphs(), 290);

        cache.remove(&bid(2));
        assert_eq!(cache.total_glyphs(), 40);

        cache.insert_for_test(bid(3), cached(7, 1, false));
        cache.retain(|id| *id == bid(3));
        assert_eq!(cache.total_glyphs(), 7);
        assert_eq!(
            cache.total_glyphs(),
            cache.blocks.values().map(|b| b.glyph_count).sum::<usize>(),
            "the running total must equal the recomputed one",
        );
    }

    // ---- slice 3: theme recolor -------------------------------------------

    /// **Recolor moves colors and nothing else.** Bit-identical positions is
    /// the assertion, not "close enough": the whole claim that a theme swap
    /// needs no shaping rests on it, and a float comparison with a tolerance
    /// would hide exactly the bug that would break it.
    #[test]
    fn recolor_repaints_without_moving_a_single_glyph() {
        let font = mono();
        let text = "the quick brown fox\njumps over the lazy dog";
        let out = shape_block(&font, text, &[], &[], &style(), 200.0, CHUNK_LINES);
        let before: Vec<PositionedGlyph> =
            out.chunks.iter().flat_map(|c| c.glyphs.iter().cloned()).collect();
        assert!(!before.is_empty(), "test premise: the text must have glyphs");

        let mut block = shaped_from(out, key(), text, false);
        let new_color = Color::srgb(1.0, 0.0, 0.5);
        recolor_block(&mut block, new_color);

        let after: Vec<PositionedGlyph> =
            block.chunks.iter().flat_map(|c| c.glyphs.iter().cloned()).collect();
        assert_eq!(before.len(), after.len());
        let want = color_to_rgba8(new_color);
        for (i, (a, b)) in before.iter().zip(after.iter()).enumerate() {
            assert_eq!(a.key, b.key, "glyph {i} changed identity");
            assert_eq!(a.x.to_bits(), b.x.to_bits(), "glyph {i} moved in x");
            assert_eq!(a.y.to_bits(), b.y.to_bits(), "glyph {i} moved in y");
            assert_eq!(
                a.font_size.to_bits(),
                b.font_size.to_bits(),
                "glyph {i} resized",
            );
            assert_eq!(b.color, want, "glyph {i} kept the old color");
        }
        assert_eq!(block.color, new_color, "the cached color must be restamped");
    }

    /// A repaint to the color a block already has must keep its allocations —
    /// otherwise the "no-op" path deep-clones every glyph the render world is
    /// holding, which is worse than doing nothing at all.
    #[test]
    fn recoloring_to_the_same_color_keeps_the_allocation() {
        let font = mono();
        let text = "unchanged";
        let out = shape_block(&font, text, &[], &[], &style(), 200.0, CHUNK_LINES);
        let mut block = shaped_from(out, key(), text, false);
        // `style()` paints white, so this is genuinely a no-op.
        let held: Vec<Arc<Vec<PositionedGlyph>>> =
            block.chunks.iter().map(|c| c.glyphs.clone()).collect();

        recolor_block(&mut block, Color::WHITE);

        for (i, (chunk, before)) in block.chunks.iter().zip(held.iter()).enumerate() {
            assert!(
                Arc::ptr_eq(&chunk.glyphs, before),
                "chunk {i} was cloned for a repaint that changed nothing",
            );
        }
    }

    /// The theme epoch is an event counter, not a per-frame one: a frame that
    /// doesn't touch the theme must not invalidate anything.
    #[test]
    fn the_theme_epoch_moves_once_per_theme_write() {
        let mut app = App::new();
        app.init_resource::<Theme>();
        app.init_resource::<SurfaceThemeEpoch>();
        app.add_systems(Update, track_surface_theme_epoch);

        app.update();
        let first = app.world().resource::<SurfaceThemeEpoch>().get();
        app.update();
        app.update();
        assert_eq!(
            app.world().resource::<SurfaceThemeEpoch>().get(),
            first,
            "an untouched theme must not bump the epoch",
        );

        app.world_mut().resource_mut::<Theme>().fg = Color::srgb(0.1, 0.2, 0.3);
        app.update();
        assert_eq!(app.world().resource::<SurfaceThemeEpoch>().get(), first + 1);
        app.update();
        assert_eq!(
            app.world().resource::<SurfaceThemeEpoch>().get(),
            first + 1,
            "the bump is per write, not per frame after one",
        );
    }

    /// Role labels bake theme colors into their glyphs, so a theme swap has to
    /// drop them — this is the cache-clearing half of the recolor story.
    #[test]
    fn a_theme_bump_drops_the_cached_role_labels() {
        let mut headers = HeaderLabelCache::default();
        headers.insert_for_test(
            Role::User,
            1,
            ShapedLabel {
                glyphs: Arc::new(Vec::new()),
                x_offset: 0.0,
                y_offset: 0.0,
                width: 10.0,
            },
        );
        assert_eq!(headers.len(), 1);

        assert!(!headers.sync_theme(0), "epoch 0 is where it started");
        assert_eq!(headers.len(), 1);

        assert!(headers.sync_theme(1), "a theme bump must clear the labels");
        assert_eq!(headers.len(), 0);
        assert!(!headers.sync_theme(1), "and only once per bump");
    }

    // ---- apply_measurements ----------------------------------------------

    #[test]
    fn a_row_above_the_viewport_contributes_its_delta_to_the_anchor() {
        let mut geom = strip(4);
        // Row 1 (block 1) spans [24, 66). Viewport top well below it.
        let delta = apply_measurements(
            &mut geom,
            &[(RowKey::Block(bid(1)), 90.0, 12.0, 5)],
            500.0,
        );
        assert_eq!(delta, 60.0);
        assert_eq!(geom.block_row(&bid(1)).unwrap().height, 90.0);
    }

    #[test]
    fn a_row_below_the_viewport_does_not_move_the_anchor() {
        let mut geom = strip(4);
        let delta = apply_measurements(
            &mut geom,
            &[(RowKey::Block(bid(4)), 200.0, 12.0, 5)],
            0.0,
        );
        assert_eq!(delta, 0.0);
        assert_eq!(geom.block_row(&bid(4)).unwrap().height, 200.0);
    }

    /// The boundary case the `<=` predicate decides: a row whose bottom edge
    /// lands *exactly* on the viewport top is fully out of sight, so its
    /// resize does shift what the user is looking at and must be
    /// compensated. Flipping this to `<` is a silent one-row anchor drift.
    #[test]
    fn a_row_ending_exactly_at_the_viewport_top_counts_as_above() {
        let mut geom = strip(4);
        let row = geom.block_row(&bid(1)).unwrap();
        let bottom = row.y_offset + row.height; // 24 + 30 = 54
        let delta = apply_measurements(
            &mut geom,
            &[(RowKey::Block(bid(1)), 40.0, 12.0, 5)],
            bottom,
        );
        assert_eq!(delta, 10.0);
    }

    /// Every row in a batch is judged against the same pre-batch offsets —
    /// measuring row 1 must not push row 2 below the viewport top mid-pass.
    #[test]
    fn a_batch_is_judged_against_pre_measure_offsets() {
        let mut geom = strip(4);
        // Rows 1 and 2 both sit above y=120 before anything is measured.
        let viewport_top = 120.0;
        let delta = apply_measurements(
            &mut geom,
            &[
                (RowKey::Block(bid(1)), 60.0, 12.0, 5),
                (RowKey::Block(bid(2)), 60.0, 12.0, 5),
            ],
            viewport_top,
        );
        assert_eq!(delta, 60.0, "both rows were above the viewport pre-measure");
    }

    #[test]
    fn measurements_for_unknown_rows_are_skipped() {
        let mut geom = strip(2);
        let delta = apply_measurements(
            &mut geom,
            &[(RowKey::Block(bid(99)), 500.0, 12.0, 5)],
            0.0,
        );
        assert_eq!(delta, 0.0);
    }

    #[test]
    fn apply_measurements_recomputes_offsets() {
        let mut geom = strip(3);
        let before = geom.content_height;
        apply_measurements(&mut geom, &[(RowKey::Block(bid(1)), 90.0, 12.0, 5)], 0.0);
        assert_eq!(geom.content_height, before + 60.0);
        // Prefix sums moved with it.
        assert_eq!(geom.block_row(&bid(2)).unwrap().y_offset, 24.0 + 90.0 + 12.0);
    }

    #[test]
    fn header_rows_measure_through_the_header_key() {
        let mut geom = strip(2);
        let delta = apply_measurements(
            &mut geom,
            &[(RowKey::Header(bid(1)), 26.0, 4.0, 1)],
            1000.0,
        );
        assert_eq!(delta, 6.0);
        assert_eq!(geom.header_row(&bid(1)).unwrap().height, 26.0);
    }

    // ---- apply_shaped_measurements (the system) ---------------------------

    fn measure_app(following: bool, offset: f32) -> App {
        let mut app = App::new();
        app.init_resource::<EditorEntities>();
        app.init_resource::<Theme>();
        app.init_resource::<ShapedBlockCache>();
        app.insert_resource(ConversationScrollState {
            offset,
            target_offset: offset,
            following,
            visible_height: 300.0,
            ..default()
        });
        app.add_systems(Update, apply_shaped_measurements);
        app
    }

    fn install_geometry(app: &mut App, geom: ConversationGeometry) -> Entity {
        let ent = app.world_mut().spawn(geom).id();
        app.world_mut().resource_mut::<EditorEntities>().main_cell = Some(ent);
        ent
    }

    fn insert_shaped(app: &mut App, id: BlockId, height: f32) {
        app.world_mut()
            .resource_mut::<ShapedBlockCache>()
            .insert_for_test(id, block_of_height(height));
    }

    fn block_of_height(height: f32) -> ShapedBlock {
        ShapedBlock {
            key: ShapeKey {
                content_version: 5,
                wrap_width_bits: 800.0_f32.to_bits(),
                collapsed: false,
                indent_level: 0,
                metrics_epoch: 1,
                baked_theme_epoch: 0,
                abc_raster_scale_bits: 0,
            },
            chunks: Vec::new(),
            height,
            text_height: height,
            x_offset: 0.0,
            y_offset: 0.0,
            glyph_count: 0,
            last_used: 0,
            color: Color::WHITE,
            text_len: 0,
            streaming: false,
            labels: crate::view::surface::labels::BlockLabels::default(),
        }
    }

    #[test]
    fn shaped_heights_land_in_the_geometry_and_shift_the_scroll_offset() {
        let mut app = measure_app(false, 500.0);
        install_geometry(&mut app, strip(4));
        insert_shaped(&mut app, bid(1), 90.0); // +60 above the viewport

        app.update();

        let state = app.world().resource::<ConversationScrollState>();
        assert_eq!(state.offset, 560.0);
        assert_eq!(state.target_offset, 560.0);
    }

    /// **Async pop-in is anchor-compensated.** A backlog row above the
    /// viewport lands its real height a frame or more after the reader
    /// scrolled past it. The compensation is the same one a synchronous
    /// measurement gets — it keys off the height changing, not off who
    /// changed it — but that is worth a test of its own, because "the row was
    /// already measured once" is exactly the assumption that would break it,
    /// and deep-scrolling through a backfilling document is the case where a
    /// drift is most visible.
    #[test]
    fn a_late_async_landing_above_the_viewport_still_shifts_the_offset() {
        let mut app = measure_app(false, 500.0);
        install_geometry(&mut app, strip(4));

        // Frame 1: block 1 has no shaped entry — it draws chrome and the
        // height the geometry estimated, which is what an unshaped band row
        // does on this path.
        app.update();
        let settled = app.world().resource::<ConversationScrollState>().offset;

        // Frame 2: the backlog result lands, 60px taller than the estimate.
        insert_shaped(&mut app, bid(1), 90.0);
        app.update();

        let state = app.world().resource::<ConversationScrollState>();
        assert_eq!(
            state.offset,
            settled + 60.0,
            "a late landing above the viewport must carry the viewport with it",
        );
        assert_eq!(state.target_offset, settled + 60.0);
    }

    /// **A fold above the viewport does not move the text being read.** A
    /// block folding to one line shrinks its row; when that row is above the
    /// viewport, the viewport moves up by the same amount.
    #[test]
    fn a_fold_above_the_viewport_pulls_the_offset_up_by_the_same_amount() {
        let mut app = measure_app(false, 500.0);
        install_geometry(&mut app, strip(4));
        insert_shaped(&mut app, bid(1), 300.0); // the open block, measured
        app.update();
        let open = app.world().resource::<ConversationScrollState>().offset;

        // The block folds; its re-shaped height is one line.
        insert_shaped(&mut app, bid(1), 30.0);
        app.update();

        let state = app.world().resource::<ConversationScrollState>();
        assert_eq!(state.offset, open - 270.0, "the text under the reader must not jump");
        assert_eq!(state.target_offset, open - 270.0);
    }

    /// Follow mode is exempt: it re-clamps to the bottom every frame, and
    /// compensating under it fights that clamp during streaming.
    #[test]
    fn follow_mode_is_exempt_from_anchor_compensation() {
        let mut app = measure_app(true, 500.0);
        install_geometry(&mut app, strip(4));
        insert_shaped(&mut app, bid(1), 90.0);

        app.update();

        let state = app.world().resource::<ConversationScrollState>();
        assert_eq!(state.offset, 500.0, "follow mode must not be anchor-shifted");
    }

    #[test]
    fn content_height_is_mirrored_into_the_scroll_state() {
        let mut app = measure_app(false, 0.0);
        let ent = install_geometry(&mut app, strip(4));
        insert_shaped(&mut app, bid(1), 90.0);

        app.update();

        let geom_height = app
            .world()
            .get::<ConversationGeometry>(ent)
            .unwrap()
            .content_height;
        assert_eq!(
            app.world().resource::<ConversationScrollState>().content_height,
            geom_height,
        );
    }

    /// `new_blocks_added` becomes the reveal-from-the-top anchor that
    /// `smooth_scroll` consumes the same frame — the bookkeeping
    /// `readback_block_heights` used to own.
    #[test]
    fn new_blocks_added_becomes_the_pending_scroll_anchor() {
        let mut app = measure_app(true, 0.0);
        install_geometry(&mut app, strip(4));
        {
            let mut state = app.world_mut().resource_mut::<ConversationScrollState>();
            state.content_height = 1234.0;
            state.new_blocks_added = true;
        }

        app.update();

        let state = app.world().resource::<ConversationScrollState>();
        assert_eq!(state.pending_scroll_anchor, Some(1234.0));
        assert!(!state.new_blocks_added);
    }

    /// The surface path must stamp `new_blocks_added` ITSELF when a new tail
    /// block row appears — it has no separate writer for this field, and
    /// without a stamp the reveal-from-top anchor is dead: a streamed block
    /// taller than the viewport snaps follow mode to its bottom.
    #[test]
    fn a_new_tail_block_row_stamps_the_pending_scroll_anchor() {
        let mut app = measure_app(true, 0.0);
        let ent = install_geometry(&mut app, strip(2));

        // First observation initializes the tail tracker — no stamp.
        app.update();
        assert_eq!(
            app.world()
                .resource::<ConversationScrollState>()
                .pending_scroll_anchor,
            None,
            "cold start must not anchor",
        );
        let pre_growth_height = app
            .world()
            .resource::<ConversationScrollState>()
            .content_height;

        // The document grows a new tail block (same reconcile path the live
        // sync uses).
        {
            let mut geom = app.world_mut().get_mut::<ConversationGeometry>(ent).unwrap();
            let ids: Vec<BlockId> = (1..=3).map(bid).collect();
            geom.reconcile(&ids, |_| Some(seed()), &params(), 2);
            geom.recompute_offsets();
        }
        app.update();

        let state = app.world().resource::<ConversationScrollState>();
        assert_eq!(
            state.pending_scroll_anchor,
            Some(pre_growth_height),
            "a new tail block must anchor the reveal at the pre-growth height",
        );
        assert!(!state.new_blocks_added, "the stamp is consumed same-frame");
    }

    #[test]
    fn switching_to_another_context_does_not_anchor_at_the_previous_height() {
        let mut app = measure_app(true, 0.0);
        let ent = install_geometry(&mut app, strip(2));
        app.update();

        let ctx = ContextId::new();
        let ids = [BlockId::new(ctx, bid(1).principal_id, 1)];
        let mut geom = app.world_mut().get_mut::<ConversationGeometry>(ent).unwrap();
        geom.reconcile(&ids, |_| Some(seed()), &params(), 2);
        geom.recompute_offsets();
        app.update();

        assert_eq!(app.world().resource::<ConversationScrollState>().pending_scroll_anchor, None);
    }

    // ---- shape_visible_blocks (the system) --------------------------------
    //
    // The pass itself had no test before this section: every case above
    // exercises a helper it calls, never the walk, the band math, or the
    // mutation bookkeeping that decides whether the GPU sees a change.

    /// A headless `App` with every resource [`shape_visible_blocks`] reads or
    /// writes, and nothing else. No render plugins — the atlas and the font
    /// map are built by hand the same way `block_render.rs`'s tests do.
    fn shape_app() -> App {
        let mut app = App::new();
        app.init_resource::<EditorEntities>();
        app.init_resource::<Theme>();
        app.init_resource::<ConversationScrollState>();
        app.init_resource::<TextMetrics>();
        app.init_resource::<SurfaceMetricsEpoch>();
        app.init_resource::<SurfaceThemeEpoch>();
        app.init_resource::<BlockContentCache>();
        app.init_resource::<BlockChromeCache>();
        app.init_resource::<ShapedBlockCache>();
        app.init_resource::<HeaderLabelCache>();
        app.init_resource::<LabelRunCache>();
        app.init_resource::<ShapeTasks>();
        app.init_resource::<FontDataMap>();

        let mut images = Assets::<Image>::default();
        let atlas = MsdfAtlas::new(&mut images, 256, 256);
        app.insert_resource(images);
        app.insert_resource(atlas);

        let mut fonts = Assets::<VelloFont>::default();
        let handle = fonts.add(mono());
        app.insert_resource(fonts);
        app.insert_resource(ShapingFonts { mono: handle, ..default() });

        app.add_systems(Update, shape_visible_blocks);
        app
    }

    /// The pane's `ComputedNode`, in **physical** px, at `inverse_scale`
    /// (0.5 = 2x HiDPI). `shape_visible_blocks` must read it through
    /// `logical_content_size`, never raw — see the HiDPI test below.
    fn install_container(app: &mut App, width: f32, height: f32, inverse_scale: f32) -> Entity {
        let ent = app
            .world_mut()
            .spawn(ComputedNode {
                size: Vec2::new(width, height),
                inverse_scale_factor: inverse_scale,
                ..default()
            })
            .id();
        app.world_mut()
            .resource_mut::<EditorEntities>()
            .conversation_container = Some(ent);
        ent
    }

    fn set_scroll(app: &mut App, offset: f32, visible_height: f32) {
        let mut s = app.world_mut().resource_mut::<ConversationScrollState>();
        s.offset = offset;
        s.target_offset = offset;
        s.visible_height = visible_height;
    }

    fn border_inputs(id: BlockId, status: Status, excluded: bool) -> BorderInputs {
        BorderInputs {
            id,
            kind: BlockKind::Text,
            role: Role::User,
            status,
            tool_kind: None,
            tool_call_id: None,
            content_empty: false,
            has_output: false,
            is_error: false,
            collapsed: false,
            excluded,
            error_at: 0,
            drift_kind: None,
            error: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_content(
        app: &mut App,
        id: BlockId,
        text: &str,
        color: Color,
        spans: Vec<SpanBrush>,
        status: Status,
        excluded: bool,
        version: u64,
    ) {
        app.world_mut().resource_mut::<BlockContentCache>().insert_text_for_test(
            id,
            text,
            color,
            spans,
            border_inputs(id, status, excluded),
            version,
        );
    }

    #[test]
    fn shaping_an_empty_document_touches_nothing_and_does_not_panic() {
        let mut app = shape_app();
        install_geometry(&mut app, ConversationGeometry::default());
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);

        app.update();

        assert_eq!(app.world().resource::<ShapedBlockCache>().len(), 0);
    }

    /// The ordinary case: one block, fully in view, gets a real shaping
    /// stamped with the content version it was shaped from.
    #[test]
    fn a_single_in_view_block_gets_shaped_and_cached() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, false, 1);

        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        let block = shaped.get(&bid(1)).expect("an in-view block must be shaped");
        assert_eq!(block.key.content_version, 1);
        assert!(block.glyph_count > 0, "must have shaped real glyphs");
        assert!(block.text_height > 0.0);
    }

    #[test]
    fn a_block_taller_than_the_viewport_is_still_fully_shaped() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 100.0);
        let text = (0..200).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        seed_content(&mut app, bid(1), &text, Color::WHITE, vec![], Status::Done, false, 1);

        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        let block = shaped.get(&bid(1)).expect("must be shaped despite dwarfing the viewport");
        assert!(block.chunks.len() > 1, "premise: 200 lines must chunk");
        assert_eq!(
            block.chunks.last().unwrap().byte_range.end,
            text.len(),
            "the whole block must be shaped, not just what's visible",
        );
    }

    #[test]
    fn only_rows_the_shape_band_actually_covers_get_touched() {
        let mut app = shape_app();
        let geom = strip(12);
        let expected = geom.visible_rows(500.0, 60.0, SHAPE_SLACK_SCREENS * 60.0);
        let block_rows: Vec<(usize, BlockId)> = geom
            .rows()
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r.key {
                RowKey::Block(id) => Some((i, id)),
                RowKey::Header(_) => None,
            })
            .collect();
        install_geometry(&mut app, geom);
        install_container(&mut app, 800.0, 60.0, 1.0);
        set_scroll(&mut app, 500.0, 60.0);
        for (_, id) in &block_rows {
            seed_content(&mut app, *id, "hello", Color::WHITE, vec![], Status::Running, false, 1);
        }

        app.update();

        // Premise: the band must actually exclude something and include
        // something, or every assertion below passes vacuously.
        assert!(block_rows.iter().any(|(i, _)| !expected.contains(i)));
        assert!(block_rows.iter().any(|(i, _)| expected.contains(i)));

        let shaped = app.world().resource::<ShapedBlockCache>();
        for (i, id) in &block_rows {
            let want = expected.contains(i);
            assert_eq!(
                shaped.get(id).is_some(),
                want,
                "row {i} block {id:?}: expected shaped={want}",
            );
        }
    }

    #[test]
    fn a_row_inside_the_shape_band_but_outside_sync_distance_goes_to_the_backlog() {
        bevy::tasks::AsyncComputeTaskPool::get_or_init(bevy::tasks::TaskPool::default);

        let mut app = shape_app();
        install_geometry(&mut app, strip(20));
        install_container(&mut app, 800.0, 200.0, 1.0);
        set_scroll(&mut app, 1000.0, 200.0);
        seed_content(&mut app, bid(19), "hello world", Color::WHITE, vec![], Status::Done, false, 1);

        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        assert!(
            shaped.get(&bid(19)).is_none(),
            "a row outside sync distance must not shape synchronously",
        );

        let expected_key = ShapeKey {
            content_version: 1,
            wrap_width_bits: surface_wrap_width(800.0, 0, Theme::default().indent_width).to_bits(),
            collapsed: false,
            indent_level: 0,
            metrics_epoch: 0,
            baked_theme_epoch: 0,
            abc_raster_scale_bits: 0,
        };
        let tasks = app.world().resource::<ShapeTasks>();
        assert!(
            tasks.is_pending(&bid(19), &expected_key),
            "it must be queued on the backlog instead",
        );
    }

    #[test]
    fn a_padding_only_placement_move_bumps_the_cache_generation() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, false, 1);

        let layout_a = BlockLayout {
            rect_x: 0.0,
            rect_width: 800.0,
            text_x: 0.0,
            text_y: 0.0,
            pad_bottom: 0.0,
            wrap_width: 800.0,
        };
        app.world_mut()
            .resource_mut::<BlockChromeCache>()
            .insert_for_test(bid(1), BlockChrome { style: None, layout: layout_a, decoration: Default::default() });
        app.update();
        let gen1 = app.world().resource::<ShapedBlockCache>().generation();
        assert_eq!(
            app.world().resource::<ShapedBlockCache>().get(&bid(1)).unwrap().y_offset,
            0.0,
        );

        // Same wrap width (same ShapeKey) — only the top padding moved, the
        // way a ToolResult joining the call above it loses padding without
        // its wrap width changing.
        let layout_b = BlockLayout { text_y: 20.0, ..layout_a };
        app.world_mut()
            .resource_mut::<BlockChromeCache>()
            .insert_for_test(bid(1), BlockChrome { style: None, layout: layout_b, decoration: Default::default() });
        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        let gen2 = shaped.generation();
        assert_eq!(shaped.get(&bid(1)).unwrap().y_offset, 20.0, "the new placement must land");
        assert_eq!(
            gen2,
            gen1 + 1,
            "a placement move must bump the generation, or the GPU never re-uploads it",
        );
    }

    #[test]
    fn two_identical_passes_leave_the_cache_generation_untouched() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, false, 1);

        app.update();
        let gen1 = app.world().resource::<ShapedBlockCache>().generation();

        app.update();
        let gen2 = app.world().resource::<ShapedBlockCache>().generation();

        assert_eq!(gen2, gen1, "an unchanged block must not bump the generation every pass");
    }

    #[test]
    fn recoloring_a_span_free_block_through_the_pass_bumps_the_generation() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, false, 1);
        app.update();
        let gen1 = app.world().resource::<ShapedBlockCache>().generation();

        let red = Color::srgb(1.0, 0.0, 0.0);
        seed_content(&mut app, bid(1), "hello there", red, vec![], Status::Done, false, 1);
        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        let block = shaped.get(&bid(1)).unwrap();
        let want = color_to_rgba8(red);
        for chunk in &block.chunks {
            for glyph in chunk.glyphs.iter() {
                assert_eq!(glyph.color, want, "every glyph must repaint to the new color");
            }
        }
        assert_eq!(
            shaped.generation(),
            gen1 + 1,
            "an in-place recolor must bump the generation, or the GPU keeps the old color",
        );
    }

    #[test]
    fn an_exclusion_caption_change_bumps_the_generation() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, false, 1);
        app.update();
        let gen1 = app.world().resource::<ShapedBlockCache>().generation();

        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, true, 1);
        let theme = app.world().resource::<Theme>();
        let style = crate::cell::block_border::compute_border_style(
            &border_inputs(bid(1), Status::Done, true), theme,
            &crate::cell::block_border::BorderContext::default(), false, 20.0,
        );
        assert_eq!(style.as_ref().and_then(|s| s.top_label.as_deref()), Some("excluded"));
        let layout = crate::view::surface::chrome::surface_block_layout(
            800.0, 0, theme.indent_width, theme.block_border_glow_radius, None,
        );
        app.world_mut().resource_mut::<BlockChromeCache>().insert_for_test(
            bid(1), BlockChrome { style, layout, decoration: Default::default() },
        );
        app.update();

        let gen2 = app.world().resource::<ShapedBlockCache>().generation();
        assert!(app.world().resource::<ShapedBlockCache>().get(&bid(1)).unwrap().labels.top.is_some());
        assert_eq!(
            gen2,
            gen1 + 1,
            "a caption change must bump the generation, or the window keeps stale glyphs",
        );
    }

    #[test]
    fn a_spanned_blocks_base_color_change_forces_a_reshape_that_keeps_its_span_colors() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);

        let text = "aaabbb";
        let red = Color::srgb(1.0, 0.0, 0.0);
        let span = SpanBrush { start: 3, end: 6, brush: bevy_color_to_brush(red) };
        seed_content(&mut app, bid(1), text, Color::WHITE, vec![span.clone()], Status::Done, false, 1);
        app.update();

        let white = color_to_rgba8(Color::WHITE);
        let redc = color_to_rgba8(red);
        {
            let shaped = app.world().resource::<ShapedBlockCache>();
            let glyphs: Vec<_> =
                shaped.get(&bid(1)).unwrap().chunks.iter().flat_map(|c| c.glyphs.iter().cloned()).collect();
            assert_eq!(glyphs.len(), 6, "premise: one glyph per letter, no wrapping");
            assert_eq!(glyphs[0].color, white);
            assert_eq!(glyphs[3].color, redc);
        }

        let blue = Color::srgb(0.0, 0.0, 1.0);
        seed_content(&mut app, bid(1), text, blue, vec![span], Status::Done, false, 1);
        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        let glyphs: Vec<_> =
            shaped.get(&bid(1)).unwrap().chunks.iter().flat_map(|c| c.glyphs.iter().cloned()).collect();
        let bluec = color_to_rgba8(blue);
        assert_eq!(glyphs[0].color, bluec, "the new base color must reach the unspanned glyphs");
        assert_eq!(glyphs[3].color, redc, "the span's own color must survive the base-color change");
    }

    #[test]
    fn container_width_is_derived_from_logical_not_physical_pixels() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        // 1600 physical px at 2x scale (inverse_scale_factor 0.5) is 800
        // logical px.
        install_container(&mut app, 1600.0, 600.0, 0.5);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "hello there", Color::WHITE, vec![], Status::Done, false, 1);

        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        let block = shaped.get(&bid(1)).unwrap();
        let expected = surface_wrap_width(800.0, 0, Theme::default().indent_width).to_bits();
        assert_eq!(
            block.key.wrap_width_bits, expected,
            "a 2x-scaled container must wrap at its LOGICAL width (800), not its physical one (1600)",
        );
    }

    #[test]
    fn a_block_the_document_drops_is_evicted_from_the_shaped_cache_next_pass() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(2));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(&mut app, bid(1), "first", Color::WHITE, vec![], Status::Running, false, 1);
        seed_content(&mut app, bid(2), "second", Color::WHITE, vec![], Status::Running, false, 1);
        app.update();
        {
            let shaped = app.world().resource::<ShapedBlockCache>();
            assert!(shaped.get(&bid(1)).is_some());
            assert!(shaped.get(&bid(2)).is_some());
        }

        app.world_mut().resource_mut::<BlockContentCache>().remove_for_test(&bid(2));
        app.update();

        let shaped = app.world().resource::<ShapedBlockCache>();
        assert!(shaped.get(&bid(1)).is_some(), "the still-live block must stay cached");
        assert!(
            shaped.get(&bid(2)).is_none(),
            "a block the document dropped must not linger in the shaped cache",
        );
    }

    #[test]
    fn an_unchanged_block_keeps_its_glyph_allocation_across_passes() {
        let mut app = shape_app();
        install_geometry(&mut app, strip(1));
        install_container(&mut app, 800.0, 600.0, 1.0);
        set_scroll(&mut app, 0.0, 600.0);
        seed_content(
            &mut app,
            bid(1),
            "hello there, this is a block of text",
            Color::WHITE,
            vec![],
            Status::Done,
            false,
            1,
        );

        app.update();
        let before: Vec<Arc<Vec<PositionedGlyph>>> = app
            .world()
            .resource::<ShapedBlockCache>()
            .get(&bid(1))
            .unwrap()
            .chunks
            .iter()
            .map(|c| c.glyphs.clone())
            .collect();

        app.update();
        let after: Vec<Arc<Vec<PositionedGlyph>>> = app
            .world()
            .resource::<ShapedBlockCache>()
            .get(&bid(1))
            .unwrap()
            .chunks
            .iter()
            .map(|c| c.glyphs.clone())
            .collect();

        assert_eq!(before.len(), after.len());
        for (i, (a, b)) in before.iter().zip(after.iter()).enumerate() {
            assert!(Arc::ptr_eq(a, b), "chunk {i} was reshaped even though nothing changed");
        }
    }
}
