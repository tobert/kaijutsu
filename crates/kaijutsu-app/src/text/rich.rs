//! Rich content detection and span brush construction for conversation blocks.
//!
//! Supports Markdown, Sparkline, SVG (`usvg`), ABC notation, unified Diff
//! previews, structured `OutputData`, and CAS Media hashes. Detection runs in
//! `detect_rich_content_typed()`.

use bevy::prelude::*;
use peniko::Brush;

use std::sync::Arc;

use kaijutsu_types::{BlockSnapshot, ContentType, OutputData, OutputEntryType, OutputNode};

use super::components::{bevy_color_to_brush, color_to_rgba8 as rgba8};
use kaijutsu_present::markdown::{RichSpan, parse_to_rich_spans};
use super::sparkline::{
    SparklineData, try_parse_sparkline,
};

use kaijutsu_present::format::{OutputLayout, compute_output_layout, format_output_data};

/// Per-span brush mapping: byte range → Brush.
#[derive(Clone, Debug)]
pub struct SpanBrush {
    pub start: usize,
    pub end: usize,
    pub brush: Brush,
}

/// Conversation-only rich content payload for a block.
#[derive(Component)]
pub struct RichContent {
    pub kind: RichContentKind,
}

pub enum RichContentKind {
    Markdown {
        spans: Vec<RichSpan>,
        plain_text: String,
    },
    Sparkline(SparklineData),
    Svg {
        tree: Arc<usvg::Tree>,
        width: f32,
        height: f32,
    },
    Abc {
        tune: Arc<kaijutsu_abc::Tune>,
    },
    /// Collapsed unified diff preview (always present for `ContentType::Diff`,
    /// carrying an error preview when unparseable).
    Diff(Box<super::diff::DiffPreview>),
    Output {
        layout: OutputLayout,
        plain_text: String,
    },
    Media {
        hash: String,
    },
}

/// Builds `SpanBrush` entries from parsed markdown spans and the active theme.
pub fn build_span_brushes(
    spans: &[RichSpan],
    base_color: Color,
    theme: &crate::ui::theme::Theme,
) -> Vec<SpanBrush> {
    let mut result = Vec::with_capacity(spans.len());
    let mut byte_offset = 0usize;

    for span in spans {
        let start = byte_offset;
        let end = start + span.text.len();

        result.push(SpanBrush {
            start,
            end,
            brush: bevy_color_to_brush(theme.span_color(span.tone(), base_color)),
        });

        byte_offset = end;
    }

    result
}

/// Find the brush for a given byte offset in the span mapping.
pub fn brush_at_offset(span_brushes: &[SpanBrush], offset: usize) -> Option<&Brush> {
    // Spans are contiguous and ordered — binary search on start.
    span_brushes
        .iter()
        .find(|sb| offset >= sb.start && offset < sb.end)
        .map(|sb| &sb.brush)
}

/// Map an `OutputEntryType` to a theme color for the name column.
fn entry_type_color(entry_type: OutputEntryType, theme: &crate::ui::theme::Theme) -> Color {
    match entry_type {
        OutputEntryType::Directory => theme.output_directory,
        OutputEntryType::Executable => theme.output_executable,
        OutputEntryType::Symlink => theme.output_symlink,
        OutputEntryType::File | OutputEntryType::Text => theme.block_tool_result,
        // non_exhaustive fallback
        _ => theme.block_tool_result,
    }
}

/// Build `SpanBrush` vec from an `OutputLayout` for per-cell coloring.
///
/// - Header rows → `theme.output_header` for all columns
/// - Data rows: name column (index 0) → `entry_type_color`, others → `theme.block_tool_result`
pub fn build_output_span_brushes(
    layout: &OutputLayout,
    theme: &crate::ui::theme::Theme,
) -> Vec<SpanBrush> {
    let mut result = Vec::new();

    for row in &layout.rows {
        for (col_idx, &(start, end)) in row.col_byte_ranges.iter().enumerate() {
            if start == end {
                continue;
            }
            let color = if row.is_header {
                theme.output_header
            } else if col_idx == 0 {
                entry_type_color(row.entry_type, theme)
            } else {
                theme.block_tool_result
            };
            result.push(SpanBrush {
                start,
                end,
                brush: bevy_color_to_brush(color),
            });
        }
    }

    result
}

/// The theme color for a diff line class.
pub(crate) fn diff_line_color(
    class: super::diff::DiffLineClass,
    theme: &crate::ui::theme::Theme,
) -> Color {
    use super::diff::DiffLineClass;
    match class {
        DiffLineClass::Stat => theme.diff_stat,
        DiffLineClass::FileHeader => theme.diff_file_header,
        DiffLineClass::HunkHeader => theme.diff_hunk_header,
        DiffLineClass::Insert => theme.diff_insert_fg,
        DiffLineClass::Delete => theme.diff_delete_fg,
        DiffLineClass::Context => theme.diff_context_fg,
        DiffLineClass::Meta => theme.diff_meta,
        DiffLineClass::Error => theme.diff_error_fg,
    }
}

fn diff_word_color(
    class: super::diff::DiffLineClass,
    theme: &crate::ui::theme::Theme,
) -> Option<Color> {
    use super::diff::DiffLineClass;
    match class {
        DiffLineClass::Insert => Some(theme.diff_insert_word_fg),
        DiffLineClass::Delete => Some(theme.diff_delete_word_fg),
        _ => None,
    }
}

/// Builds contiguous, non-overlapping `SpanBrush` entries for a diff preview.
pub fn build_diff_span_brushes(
    preview: &super::diff::DiffPreview,
    theme: &crate::ui::theme::Theme,
) -> Vec<SpanBrush> {
    let mut out = Vec::with_capacity(preview.lines.len() + 2 * preview.words.len());
    let mut words = preview.words.iter().peekable();

    for line in &preview.lines {
        let line_brush = || bevy_color_to_brush(diff_line_color(line.class, theme));
        let mut at = line.start;
        while let Some(word) = words.peek().filter(|w| w.start < line.end) {
            let (start, end) = (word.start.max(at), word.end.min(line.end));
            let brush = diff_word_color(word.class, theme).map(bevy_color_to_brush);
            words.next();
            let Some(brush) = brush else {
                continue;
            };
            if start >= end {
                continue;
            }
            if start > at {
                out.push(SpanBrush { start: at, end: start, brush: line_brush() });
            }
            out.push(SpanBrush { start, end, brush });
            at = end;
        }
        if at < line.end {
            out.push(SpanBrush { start: at, end: line.end, brush: line_brush() });
        }
    }

    out
}

/// Resolve the diff band colors from the theme, as RGBA8 for the geometry
/// vertex format.
pub fn diff_band_colors(theme: &crate::ui::theme::Theme) -> super::diff::DiffBandColors {
    super::diff::DiffBandColors {
        insert: rgba8(theme.diff_insert_bg),
        delete: rgba8(theme.diff_delete_bg),
        error: rgba8(theme.diff_error_bg),
    }
}


/// The background washes behind *changed words*, resolved from the theme.
///
/// The background half of what `diff_word_color` does for the foreground, and
/// it draws on top of the line band — the two alphas add, which is why the
/// theme's word washes are kept low.
pub fn diff_word_colors(theme: &crate::ui::theme::Theme) -> super::diff::DiffWordColors {
    super::diff::DiffWordColors {
        insert: rgba8(theme.diff_insert_word_bg),
        delete: rgba8(theme.diff_delete_word_bg),
    }
}

/// The minimap's palette, resolved from the theme.
///
/// The density bars reuse the *line band* colors at full strength rather than
/// inventing a second green and a second rose: the strip is a compression of
/// the page, so it should be the same diff in miniature.
pub fn diff_minimap_colors(theme: &crate::ui::theme::Theme) -> super::diff::MinimapColors {
    super::diff::MinimapColors {
        rail: rgba8(theme.diff_minimap_rail),
        insert: rgba8(theme.diff_insert_fg),
        delete: rgba8(theme.diff_delete_fg),
        structure: rgba8(theme.diff_hunk_header),
        viewport: rgba8(theme.diff_minimap_viewport),
        // The same violet the block cursor draws in, so the strip's marker and
        // the cursor on the page are visibly the same thing. `cursor_normal`
        // is already linear RGBA for the shader, so it converts directly.
        cursor: super::msdf::layout_bridge::rgba_unit_to_u8(theme.cursor_normal.to_array()),
    }
}

pub fn detect_output_content(output: &OutputData) -> Option<RichContent> {
    // rich_json-only OutputData has empty root and no headers; let plain text handle it.
    // Headers-only tables (empty root, Some(headers)) still proceed.
    if output.root.is_empty() && output.headers.is_none() {
        return None;
    }

    if output.as_text().is_some() {
        return None;
    }

    let plain_text = format_output_data(output);
    if plain_text.is_empty() {
        return None;
    }

    let layout = compute_output_layout(output, &plain_text)?;

    Some(RichContent {
        kind: RichContentKind::Output { layout, plain_text },
    })
}

const SVG_MAX_BYTES: usize = 100 * 1024;

/// Height term in fit-to-block scaling; set to GPU limit so scores scale by width.
pub const SVG_MAX_HEIGHT: f32 = 8192.0;

/// Extracts and parses `<svg` or fenced `svg` blocks, returning `None` on
/// invalid markup or non-positive intrinsic size so the caller falls back to text.
fn try_parse_svg(
    text: &str,
    svg_fontdb: Option<&super::SvgFontDb>,
    is_streaming: bool,
) -> Option<(Arc<usvg::Tree>, f32, f32)> {
    let svg_str = if text.trim_start().starts_with("<svg") {
        text.trim()
    } else { extract_fenced_block(text, "svg")? };

    if svg_str.len() > SVG_MAX_BYTES {
        return None;
    }

    let options = match svg_fontdb {
        Some(fdb) => fdb.usvg_options(),
        None => usvg::Options::default(),
    };

    match usvg::Tree::from_str(svg_str, &options) {
        Ok(tree) => {
            let size = tree.size();
            if size.width() <= 0.0 || size.height() <= 0.0 {
                warn!(
                    "SVG parsed but has non-positive intrinsic size ({}x{}) \
                     — rendering as text instead",
                    size.width(),
                    size.height(),
                );
                return None;
            }
            Some((Arc::new(tree), size.width(), size.height()))
        }
        Err(e) => {
            if is_streaming {
                warn!("SVG parse failed (mid-stream, expected until the closing fence lands): {e}");
            } else {
                warn!("SVG parse failed at rest (not mid-stream — likely a real bug): {e}");
            }
            None
        }
    }
}

pub(crate) fn extract_fenced_block<'a>(text: &'a str, lang: &str) -> Option<&'a str> {
    let fence_start = format!("```{}", lang);
    let trimmed = text.trim();
    if !trimmed.starts_with(&fence_start) {
        return None;
    }
    let after_fence = &trimmed[fence_start.len()..];
    let content_start = after_fence.find('\n')? + 1;
    let content = &after_fence[content_start..];
    let end_idx = content.rfind("```")?;
    let inner = content[..end_idx].trim();
    if inner.is_empty() {
        return None;
    }
    Some(inner)
}

/// Per-block fingerprint of every input read by `detect_rich_content_typed` /
/// `detect_output_content` (note: omits `OutputData::rich_json`).
pub fn rich_input_fingerprint(text: &str, block: &BlockSnapshot) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    // Discriminants rather than the values: every one of these is a fieldless
    // enum, and `mem::discriminant` needs no derive on the type to stay
    // correct if a variant is added.
    std::mem::discriminant(&block.content_type).hash(&mut hasher);
    std::mem::discriminant(&block.kind).hash(&mut hasher);
    std::mem::discriminant(&block.role).hash(&mut hasher);
    // `is_streaming` — it only picks which diagnostic a failed SVG parse
    // logs, but Running → Done is exactly when the at-rest complaint should
    // get its chance to fire.
    std::mem::discriminant(&block.status).hash(&mut hasher);
    block.is_error.hash(&mut hasher);
    match block.output {
        None => hasher.write_u8(0),
        Some(ref output) => {
            hasher.write_u8(1);
            output.headers.hash(&mut hasher);
            hash_output_nodes(&output.root, &mut hasher);
        }
    }
    hasher.finish()
}

/// Structural hash of an `OutputData` node tree — everything
/// `compute_output_layout` colors by, including the entry types that never
/// reach the formatted text.
fn hash_output_nodes<H: std::hash::Hasher>(nodes: &[OutputNode], hasher: &mut H) {
    use std::hash::Hash;
    hasher.write_usize(nodes.len());
    for node in nodes {
        node.name.hash(hasher);
        std::mem::discriminant(&node.entry_type).hash(hasher);
        node.text.hash(hasher);
        node.cells.hash(hasher);
        hash_output_nodes(&node.children, hasher);
    }
}

/// Detects rich content using `content_type` if declared, otherwise heuristics
/// (sparkline, SVG, ```diff fence, markdown).
pub fn detect_rich_content_typed(
    text: &str,
    content_type: ContentType,
    svg_fontdb: Option<&super::SvgFontDb>,
    is_streaming: bool,
) -> Option<RichContent> {
    match content_type {
        ContentType::Svg => {
            if let Some((tree, width, height)) =
                try_parse_svg(text, svg_fontdb, is_streaming)
            {
                return Some(RichContent {
                    kind: RichContentKind::Svg {
                        tree,
                        width,
                        height,
                    },
                });
            }
        }
        ContentType::Markdown => {
            let spans = parse_to_rich_spans(text);
            let plain_text: String = spans.iter().map(|s| s.text.as_str()).collect();
            return Some(RichContent {
                kind: RichContentKind::Markdown { spans, plain_text },
            });
        }
        ContentType::Abc => {
            let result = kaijutsu_abc::parse(text);
            // TODO(multi-tune): RichContent::Abc currently holds only the first Tune.
            let tune = result
                .value
                .into_iter()
                .next()
                .unwrap_or_default();
            return Some(RichContent {
                kind: RichContentKind::Abc {
                    tune: Arc::new(tune),
                },
            });
        }
        ContentType::Media => {
            let hash = text.trim().to_string();
            if hash.len() == 32 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(RichContent {
                    kind: RichContentKind::Media { hash },
                });
            }
        }
        ContentType::Plain => {}
        ContentType::Diff => {
            // Always returns Diff (with an error preview if invalid) rather than
            // falling through to indistinguishable plain text.
            return Some(RichContent {
                kind: RichContentKind::Diff(Box::new(crate::text::diff::build_diff_preview(
                    text,
                    ContentType::Diff,
                ))),
            });
        }
    }
    if let Some(data) = try_parse_sparkline(text) {
        return Some(RichContent {
            kind: RichContentKind::Sparkline(data),
        });
    }

    if let Some((tree, width, height)) = try_parse_svg(text, svg_fontdb, is_streaming) {
        return Some(RichContent {
            kind: RichContentKind::Svg {
                tree,
                width,
                height,
            },
        });
    }

    // Must precede markdown fallback so ```diff fences aren't consumed as code blocks.
    if let Some(inner) = extract_fenced_block(text, "diff")
        && let Some(preview) = crate::text::diff::try_build_diff_preview(inner, ContentType::Plain)
    {
        return Some(RichContent {
            kind: RichContentKind::Diff(Box::new(preview)),
        });
    }

    let spans = parse_to_rich_spans(text);

    let has_formatting = spans
        .iter()
        .any(|s| s.bold || s.italic || s.code || s.code_block || s.heading_level.is_some());

    if !has_formatting {
        return None;
    }

    let plain_text: String = spans.iter().map(|s| s.text.as_str()).collect();

    Some(RichContent {
        kind: RichContentKind::Markdown { spans, plain_text },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── rich_input_fingerprint (the re-parse gate) ──────────────────────────

    fn text_block() -> BlockSnapshot {
        use kaijutsu_types::{BlockId, BlockKind, ContextId, PrincipalId};
        kaijutsu_types::BlockSnapshotBuilder::new(
            BlockId::new(ContextId::new(), PrincipalId::new(), 0),
            BlockKind::Text,
        )
        .content("# heading\n\nbody\n")
        .build()
    }

    #[test]
    fn fingerprint_is_stable_for_an_untouched_block() {
        let block = text_block();
        let text = block.content.clone();
        assert_eq!(
            rich_input_fingerprint(&text, &block),
            rich_input_fingerprint(&text, &block),
            "identical inputs must fingerprint identically or nothing is ever reused"
        );
    }

    #[test]
    fn fingerprint_moves_when_the_text_grows() {
        let block = text_block();
        let before = rich_input_fingerprint(&block.content, &block);
        let after = rich_input_fingerprint(&format!("{} more", block.content), &block);
        assert_ne!(before, after, "a streaming block must keep re-parsing");
    }

    #[test]
    fn fingerprint_moves_when_the_declared_content_type_changes() {
        // Content and content_type are separate LWW registers — a retype with
        // untouched text is a legitimate state, and it changes the answer.
        let mut block = text_block();
        let text = block.content.clone();
        let before = rich_input_fingerprint(&text, &block);
        block.content_type = ContentType::Diff;
        assert_ne!(before, rich_input_fingerprint(&text, &block));
    }

    #[test]
    fn fingerprint_moves_when_the_block_stops_streaming() {
        let mut block = text_block();
        let text = block.content.clone();
        block.status = kaijutsu_types::Status::Running;
        let streaming = rich_input_fingerprint(&text, &block);
        block.status = kaijutsu_types::Status::Done;
        assert_ne!(
            streaming,
            rich_input_fingerprint(&text, &block),
            "Running → Done is when the at-rest SVG diagnostic gets its chance to fire"
        );
    }

    #[test]
    fn fingerprint_moves_when_only_an_output_entry_type_changes() {
        let mut block = text_block();
        let text = block.content.clone();
        let node = |t| vec![OutputNode::new("thing").with_entry_type(t)];

        block.output = Some(OutputData::nodes(node(OutputEntryType::File)));
        let as_file = rich_input_fingerprint(&text, &block);

        block.output = Some(OutputData::nodes(node(OutputEntryType::Directory)));
        assert_ne!(
            as_file,
            rich_input_fingerprint(&text, &block),
            "an entry-type recolor is invisible in the formatted text — the \
             fingerprint has to see it"
        );
    }

    #[test]
    fn rich_json_only_output_falls_back_to_text_path() {
        let output = OutputData::new().with_rich_json(serde_json::json!(["x"]));
        assert!(output.root.is_empty(), "test premise: no node tree");

        assert!(
            detect_output_content(&output).is_none(),
            "rich_json-only OutputData must yield the text path (None), not a blank structured view"
        );
    }

    #[test]
    fn headers_only_output_is_not_dropped_by_the_empty_root_guard() {
        let output = OutputData::new().with_headers(vec!["A".to_string()]);
        assert!(output.root.is_empty(), "test premise: no rows");
        assert!(output.headers.is_some(), "test premise: has columns");

        assert!(
            detect_output_content(&output).is_some(),
            "headers-only OutputData must proceed past the empty-root guard \
             and render as a (header-only) table, not fall back to plain text"
        );
    }

    #[test]
    fn try_parse_svg_rejects_non_positive_intrinsic_size() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0">
            <rect width="10" height="10" fill="red"/>
        </svg>"#;
        assert!(
            try_parse_svg(svg, None, false).is_none(),
            "a zero-intrinsic-size SVG must be rejected, not carried into a \
             Svg RichContent that then renders as a silently blank block"
        );
    }

    #[test]
    fn zero_size_svg_never_becomes_svg_rich_content() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0">
            <rect width="10" height="10" fill="red"/>
        </svg>"#;
        let result = detect_rich_content_typed(svg, ContentType::Svg, None, false);
        if let Some(rich) = result {
            assert!(
                !matches!(rich.kind, RichContentKind::Svg { .. }),
                "a zero-size SVG must not be classified as RichContentKind::Svg"
            );
        }
    }

    fn diff_preview(rich: Option<RichContent>) -> Option<Box<crate::text::diff::DiffPreview>> {
        match rich?.kind {
            RichContentKind::Diff(p) => Some(p),
            _ => None,
        }
    }

    #[test]
    fn declared_diff_content_becomes_a_diff_preview() {
        let text = kaijutsu_diff::fixtures::read("canonical/single_file_modify.diff");
        let preview = diff_preview(detect_rich_content_typed(
            &text,
            ContentType::Diff,
            None,
            false,
        ))
        .expect("declared Diff must produce RichContentKind::Diff");
        assert!(!preview.is_error);
        assert_eq!(preview.stat.files_changed, 1);
    }

    #[test]
    fn declared_diff_that_does_not_parse_still_renders_as_a_diff_error() {
        let preview = diff_preview(detect_rich_content_typed(
            "I am not a diff.\n",
            ContentType::Diff,
            None,
            false,
        ))
        .expect("a declared Diff must never fall through to the text path");
        assert!(preview.is_error, "must be the visible error treatment");
    }

    #[test]
    fn declared_diff_is_never_empty_even_for_empty_content() {
        assert!(
            detect_rich_content_typed("", ContentType::Diff, None, false).is_some(),
            "an empty declared-Diff block must still render something"
        );
    }

    #[test]
    fn a_fenced_diff_block_is_sniffed_from_plain_content() {
        let body = kaijutsu_diff::fixtures::read("canonical/single_file_modify.diff");
        let fenced = format!("```diff\n{body}```\n");
        let preview = diff_preview(detect_rich_content_typed(
            &fenced,
            ContentType::Plain,
            None,
            false,
        ))
        .expect("a ```diff fence must sniff as a diff");
        assert!(!preview.is_error);
    }

    #[test]
    fn a_fenced_block_that_is_not_a_diff_falls_through() {
        let fenced = "```diff\nnot actually a diff\n```\n";
        let rich = detect_rich_content_typed(fenced, ContentType::Plain, None, false);
        assert!(
            diff_preview(rich).is_none(),
            "a non-diff ```diff fence must not become a diff preview"
        );
    }

    fn word_diff_preview() -> crate::text::diff::DiffPreview {
        crate::text::diff::build_diff_preview(
            "--- a/f\n+++ b/f\n@@ -1 +1 @@\n-the quick brown fox\n+the quick red fox\n",
            ContentType::Diff,
        )
    }

    #[test]
    fn diff_span_brushes_tile_the_text_without_overlapping() {
        let theme = crate::ui::theme::Theme::default();
        let p = word_diff_preview();
        let spans = build_diff_span_brushes(&p, &theme);
        assert!(!p.words.is_empty(), "test premise: the fixture refines");

        let mut at = 0usize;
        for span in &spans {
            assert_eq!(span.start, at, "gap or overlap at {}", span.start);
            assert!(span.end > span.start);
            at = span.end;
        }
        assert_eq!(at, p.plain_text.len(), "spans must cover the whole text");
    }

    #[test]
    fn a_changed_word_is_brushed_apart_from_its_line() {
        let theme = crate::ui::theme::Theme::default();
        let p = word_diff_preview();
        let spans = build_diff_span_brushes(&p, &theme);

        let colored = |needle: &str| -> Brush {
            let at = p.plain_text.find(needle).expect("needle in the preview");
            let span = spans
                .iter()
                .find(|s| at >= s.start && at < s.end)
                .expect("every byte is covered");
            span.brush.clone()
        };

        assert_eq!(colored("brown"), bevy_color_to_brush(theme.diff_delete_word_fg));
        assert_eq!(colored("red fox"), bevy_color_to_brush(theme.diff_insert_word_fg));
        // The unchanged head of the inserted line stays the line color.
        let insert_line = p
            .lines
            .iter()
            .find(|l| l.class == crate::text::diff::DiffLineClass::Insert)
            .unwrap();
        let head = spans
            .iter()
            .find(|s| s.start == insert_line.start)
            .expect("the line starts a span");
        assert_eq!(head.brush, bevy_color_to_brush(theme.diff_insert_fg));
    }
}
