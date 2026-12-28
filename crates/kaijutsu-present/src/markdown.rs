//! Markdown source to styled spans.
//!
//! Uses pulldown-cmark (the same parser as rustdoc) to turn markdown into
//! spans a client paints with its own colors.
//!
//! ```text
//! "**bold** and *italic*"
//!     | pulldown-cmark events
//! [RichSpan { bold: true, text: "bold" },
//!  RichSpan { text: " and " },
//!  RichSpan { italic: true, text: "italic" }]
//! ```
//!
//! Spans carry formatting flags, and [`RichSpan::tone`] collapses those flags
//! into the one [`SpanTone`] a client resolves to a color. The precedence
//! among overlapping flags lives there, so every client paints a bold heading
//! the same way.

use kaijutsu_types::{BlockKind, BlockSnapshot, ContentType, Role};
use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use strum::EnumIter;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The color role a markdown span asks its client's theme for.
///
/// A span can carry several formatting flags at once (a bold heading, inline
/// code inside a list item); [`RichSpan::tone`] applies one precedence order
/// and this enum is its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter)]
pub enum SpanTone {
    /// Any heading level.
    Heading,
    /// Text inside a fenced code block.
    CodeBlock,
    /// Inline `code`.
    Code,
    /// Bold / strong emphasis. A client with no distinct strong color paints
    /// this as the surrounding body text.
    Strong,
    /// Body text.
    Plain,
}

/// A styled text span parsed from markdown.
#[derive(Clone, Debug, PartialEq)]
pub struct RichSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub heading_level: Option<u8>,
    pub code_block: bool,
    /// True for spans belonging to a formatted GFM table so proportional-font
    /// clients (such as Android Compose) paint them in monospace to preserve
    /// column alignment.
    pub table: bool,
}

impl RichSpan {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            bold: false,
            italic: false,
            strikethrough: false,
            code: false,
            heading_level: None,
            code_block: false,
            table: false,
        }
    }

    fn table_plain(text: impl Into<String>) -> Self {
        let mut s = Self::new(text);
        s.table = true;
        s
    }

    /// The span's color role, most specific flag first: heading, then code
    /// block, then inline code, then bold, then body text. Italic carries no
    /// tone of its own — it is a face change, not a color change.
    pub fn tone(&self) -> SpanTone {
        if self.heading_level.is_some() {
            SpanTone::Heading
        } else if self.code_block {
            SpanTone::CodeBlock
        } else if self.code {
            SpanTone::Code
        } else if self.bold {
            SpanTone::Strong
        } else {
            SpanTone::Plain
        }
    }
}

/// Shared markdown detection policy across clients (TUI, Bevy app, Android).
///
/// - Explicitly declared `ContentType::Markdown` is always rendered as markdown.
/// - Plain-typed blocks with no ANSI `style_spans` render as markdown when they
///   carry model prose (`Role::Model` + `BlockKind::Text`) or `BlockKind::Drift`
///   notes.
/// - Plain tool output (`BlockKind::ToolResult`) is never parsed as markdown so
///   raw stdout preserves backticks and asterisks verbatim.
pub fn should_render_markdown(block: &BlockSnapshot) -> bool {
    match block.content_type {
        ContentType::Markdown => true,
        ContentType::Plain if block.style_spans.is_empty() => {
            (block.kind == BlockKind::Text && block.role == Role::Model)
                || block.kind == BlockKind::Drift
        }
        _ => false,
    }
}

/// The Markdown dialect of every view of a text, so the source view and the
/// rendered view agree on what is styled.
pub(crate) const MARKDOWN_OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS);

/// Parse markdown text into a sequence of styled spans without constraining
/// table width.
pub fn parse_to_rich_spans(text: &str) -> Vec<RichSpan> {
    parse_to_rich_spans_with_width(text, None)
}

/// Parse markdown text into a sequence of styled spans, fitting any GFM tables
/// cleanly within `max_width` display columns when provided.
///
/// Walks pulldown-cmark events (with GFM tables, strikethrough, and task lists
/// enabled), tracking a style stack for nesting:
/// - `**bold**` -> RichSpan { bold: true }
/// - `*italic*` -> RichSpan { italic: true }
/// - `~~strike~~` -> RichSpan { strikethrough: true }
/// - `` `code` `` -> RichSpan { code: true }
/// - `# Heading` -> RichSpan { heading_level: Some(1), bold: true }
/// - Fenced code blocks -> RichSpan { code_block: true }
/// - GFM tables -> aligned columns separated by `│` with a `───┼───` header rule
/// - `- [x] item` -> `☑ item` / `☐ item`
/// - `> quoted` -> plain text, `"> "` prefixed onto every line — a marker, not
///   a rendered border, so a paste carries it verbatim
pub fn parse_to_rich_spans_with_width(text: &str, max_width: Option<usize>) -> Vec<RichSpan> {
    let parser = Parser::new_ext(text, MARKDOWN_OPTIONS);
    let mut spans = Vec::new();

    // Style stack: depth counters for nested formatting
    let mut bold_depth: u32 = 0;
    let mut italic_depth: u32 = 0;
    let mut strike_depth: u32 = 0;
    let mut heading_level: Option<u8> = None;
    let mut code_block = false;
    let mut list_depth: u32 = 0;
    let mut item_index: Vec<Option<u64>> = Vec::new(); // None = unordered, Some(n) = ordered
    let mut need_item_prefix = false;
    let mut blockquote_depth: u32 = 0;
    let mut need_quote_prefix = false;
    let mut table: Option<TableBuilder> = None;

    for event in parser {
        match event {
            // -- Tables --
            Event::Start(Tag::Table(alignments)) => {
                if !spans.is_empty() && !ends_with_newlines(&spans, 2) {
                    push_span(&mut spans, "\n");
                }
                table = Some(TableBuilder::new(alignments));
            }
            Event::End(TagEnd::Table) => {
                if let Some(tb) = table.take() {
                    tb.render_into(&mut spans, max_width);
                }
            }
            Event::Start(Tag::TableHead) => {
                if let Some(tb) = table.as_mut() {
                    tb.in_head = true;
                    tb.current_row.clear();
                }
                bold_depth += 1;
            }
            Event::End(TagEnd::TableHead) => {
                bold_depth = bold_depth.saturating_sub(1);
                if let Some(tb) = table.as_mut() {
                    if !tb.current_row.is_empty() {
                        tb.head_row = std::mem::take(&mut tb.current_row);
                    }
                    tb.in_head = false;
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(tb) = table.as_mut() {
                    tb.current_row.clear();
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(tb) = table.as_mut() {
                    let row = std::mem::take(&mut tb.current_row);
                    if tb.in_head {
                        tb.head_row = row;
                    } else {
                        tb.body_rows.push(row);
                    }
                }
            }
            Event::Start(Tag::TableCell) => {
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.clear();
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(tb) = table.as_mut() {
                    let cell = std::mem::take(&mut tb.current_cell);
                    tb.current_row.push(cell);
                }
            }

            // -- Block-level tags --
            Event::Start(Tag::Heading { level, .. }) => {
                heading_level = Some(heading_level_to_u8(level));
                bold_depth += 1; // Headings are bold
            }
            Event::End(TagEnd::Heading(_)) => {
                heading_level = None;
                bold_depth = bold_depth.saturating_sub(1);
                push_span(&mut spans, "\n");
            }

            Event::Start(Tag::Paragraph) => {
                // Add blank line before paragraphs (unless at start)
                if !spans.is_empty() && !ends_with_newlines(&spans, 2) {
                    push_span(&mut spans, "\n");
                }
                if blockquote_depth > 0 {
                    need_quote_prefix = true;
                }
            }
            Event::End(TagEnd::Paragraph) => {
                push_span(&mut spans, "\n");
            }

            Event::Start(Tag::CodeBlock(_)) => {
                code_block = true;
                if !spans.is_empty() && !ends_with_newline(&spans) {
                    push_span(&mut spans, "\n");
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                code_block = false;
            }

            Event::Start(Tag::List(first_item)) => {
                list_depth += 1;
                item_index.push(first_item);
            }
            Event::End(TagEnd::List(_)) => {
                list_depth = list_depth.saturating_sub(1);
                item_index.pop();
            }

            Event::Start(Tag::Item) => {
                need_item_prefix = true;
            }
            Event::End(TagEnd::Item) => {
                // Ensure newline after list item
                if !ends_with_newline(&spans) {
                    push_span(&mut spans, "\n");
                }
                // Increment ordered list counter
                if let Some(Some(n)) = item_index.last_mut() {
                    *n += 1;
                }
            }

            Event::TaskListMarker(checked) => {
                if need_quote_prefix {
                    push_span(&mut spans, "> ");
                    need_quote_prefix = false;
                }
                let indent = "  ".repeat(list_depth.saturating_sub(1) as usize);
                let mark = if checked { "\u{2611} " } else { "\u{2610} " };
                push_span(&mut spans, &format!("{indent}{mark}"));
                need_item_prefix = false;
            }

            // A quoted paragraph gets a `"> "` prefix, the same plain-text
            // marking a list item gets — never a rendered border, so a paste
            // carries the marker verbatim.
            Event::Start(Tag::BlockQuote(_)) => {
                blockquote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                blockquote_depth = blockquote_depth.saturating_sub(1);
            }

            // -- Inline tags --
            Event::Start(Tag::Strong) => bold_depth += 1,
            Event::End(TagEnd::Strong) => bold_depth = bold_depth.saturating_sub(1),

            Event::Start(Tag::Emphasis) => italic_depth += 1,
            Event::End(TagEnd::Emphasis) => italic_depth = italic_depth.saturating_sub(1),

            Event::Start(Tag::Strikethrough) => strike_depth += 1,
            Event::End(TagEnd::Strikethrough) => strike_depth = strike_depth.saturating_sub(1),

            Event::Start(Tag::Link { .. }) | Event::Start(Tag::Image { .. }) => {
                // Just render the link text, skip URL
            }
            Event::End(TagEnd::Link) | Event::End(TagEnd::Image) => {}

            // -- Text content --
            Event::Text(cow) => {
                let content = cow.as_ref();
                if let Some(tb) = table.as_mut() {
                    let mut span = RichSpan::table_plain(content);
                    span.bold = bold_depth > 0;
                    span.italic = italic_depth > 0;
                    span.strikethrough = strike_depth > 0;
                    tb.current_cell.push(span);
                    continue;
                }

                if need_quote_prefix {
                    push_span(&mut spans, "> ");
                    need_quote_prefix = false;
                }
                // Emit list item prefix before first text in an item
                if need_item_prefix {
                    let indent = "  ".repeat(list_depth.saturating_sub(1) as usize);
                    let prefix = match item_index.last() {
                        Some(Some(n)) => format!("{indent}{n}. "),
                        _ => format!("{indent}\u{2022} "),
                    };
                    push_span(&mut spans, &prefix);
                    need_item_prefix = false;
                }

                let mut span = RichSpan::new(content);
                span.bold = bold_depth > 0;
                span.italic = italic_depth > 0;
                span.strikethrough = strike_depth > 0;
                span.heading_level = heading_level;
                span.code_block = code_block;
                spans.push(span);
            }

            Event::Code(cow) => {
                if let Some(tb) = table.as_mut() {
                    let mut span = RichSpan::table_plain(cow.as_ref());
                    span.code = true;
                    span.bold = bold_depth > 0;
                    span.italic = italic_depth > 0;
                    span.strikethrough = strike_depth > 0;
                    tb.current_cell.push(span);
                    continue;
                }
                // Inline code
                if need_quote_prefix {
                    push_span(&mut spans, "> ");
                    need_quote_prefix = false;
                }
                if need_item_prefix {
                    let indent = "  ".repeat(list_depth.saturating_sub(1) as usize);
                    let prefix = match item_index.last() {
                        Some(Some(n)) => format!("{indent}{n}. "),
                        _ => format!("{indent}\u{2022} "),
                    };
                    push_span(&mut spans, &prefix);
                    need_item_prefix = false;
                }

                let mut span = RichSpan::new(cow.as_ref());
                span.code = true;
                span.bold = bold_depth > 0;
                span.italic = italic_depth > 0;
                span.strikethrough = strike_depth > 0;
                spans.push(span);
            }

            Event::SoftBreak | Event::HardBreak => {
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.push(RichSpan::table_plain(" "));
                } else {
                    push_span(
                        &mut spans,
                        if blockquote_depth > 0 { "\n> " } else { "\n" },
                    );
                }
            }
            Event::Rule => push_span(
                &mut spans,
                "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            ),

            // HTML passthrough, footnotes, etc. -- render as plain text
            Event::Html(cow) | Event::InlineHtml(cow) => {
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.push(RichSpan::table_plain(cow.as_ref()));
                } else {
                    push_span(&mut spans, cow.as_ref());
                }
            }

            _ => {}
        }
    }

    spans
}

// -- Table layout --

struct TableBuilder {
    alignments: Vec<Alignment>,
    in_head: bool,
    head_row: Vec<Vec<RichSpan>>,
    body_rows: Vec<Vec<Vec<RichSpan>>>,
    current_row: Vec<Vec<RichSpan>>,
    current_cell: Vec<RichSpan>,
}

impl TableBuilder {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            in_head: false,
            head_row: Vec::new(),
            body_rows: Vec::new(),
            current_row: Vec::new(),
            current_cell: Vec::new(),
        }
    }

    fn render_into(self, out: &mut Vec<RichSpan>, max_width: Option<usize>) {
        let ncols = self
            .alignments
            .len()
            .max(self.head_row.len())
            .max(self.body_rows.iter().map(Vec::len).max().unwrap_or(0));
        if ncols == 0 {
            return;
        }

        let mut col_widths = vec![1usize; ncols];
        let measure_row = |row: &[Vec<RichSpan>], widths: &mut [usize]| {
            for (c, cell) in row.iter().enumerate() {
                let w: usize = cell
                    .iter()
                    .map(|s| UnicodeWidthStr::width(s.text.as_str()))
                    .sum();
                if w > widths[c] {
                    widths[c] = w;
                }
            }
        };
        measure_row(&self.head_row, &mut col_widths);
        for row in &self.body_rows {
            measure_row(row, &mut col_widths);
        }

        // Fit within `max_width` if specified (3 columns per `" │ "` separator).
        if let Some(limit) = max_width {
            let sep_total = 3 * ncols.saturating_sub(1);
            let budget = limit.saturating_sub(sep_total).max(ncols);
            while col_widths.iter().sum::<usize>() > budget {
                let Some((widest_idx, _)) = col_widths
                    .iter()
                    .enumerate()
                    .max_by_key(|&(_, w)| *w)
                else {
                    break;
                };
                if col_widths[widest_idx] <= 1 {
                    break;
                }
                col_widths[widest_idx] -= 1;
            }
        }

        if !self.head_row.is_empty() {
            emit_table_row(out, &self.head_row, &col_widths, &self.alignments);
            // Header separator rule (`───┼───`).
            let rule = col_widths
                .iter()
                .map(|&w| "\u{2500}".repeat(w))
                .collect::<Vec<_>>()
                .join("\u{2500}\u{253C}\u{2500}");
            out.push(RichSpan::table_plain(format!("{rule}\n")));
        }

        for row in &self.body_rows {
            emit_table_row(out, row, &col_widths, &self.alignments);
        }
    }
}

fn emit_table_row(
    out: &mut Vec<RichSpan>,
    row: &[Vec<RichSpan>],
    col_widths: &[usize],
    alignments: &[Alignment],
) {
    let ncols = col_widths.len();
    let wrapped_cells: Vec<Vec<Vec<RichSpan>>> = (0..ncols)
        .map(|c| {
            let cell = row.get(c).map(Vec::as_slice).unwrap_or(&[]);
            wrap_cell_spans(cell, col_widths[c])
        })
        .collect();
    let row_height = wrapped_cells.iter().map(Vec::len).max().unwrap_or(1).max(1);

    for sub_line in 0..row_height {
        for c in 0..ncols {
            if c > 0 {
                out.push(RichSpan::table_plain(" \u{2502} "));
            }
            let target_w = col_widths[c];
            let align = alignments.get(c).copied().unwrap_or(Alignment::None);
            let spans = wrapped_cells[c]
                .get(sub_line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let used_w: usize = spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.text.as_str()))
                .sum();
            let pad = target_w.saturating_sub(used_w);
            let (pad_left, pad_right) = match align {
                Alignment::Right => (pad, 0),
                Alignment::Center => (pad / 2, pad - pad / 2),
                Alignment::None | Alignment::Left => (0, pad),
            };
            if pad_left > 0 {
                out.push(RichSpan::table_plain(" ".repeat(pad_left)));
            }
            for s in spans {
                out.push(s.clone());
            }
            if pad_right > 0 {
                out.push(RichSpan::table_plain(" ".repeat(pad_right)));
            }
        }
        out.push(RichSpan::table_plain("\n"));
    }
}

/// Wrap a single table cell's styled spans into lines of display width `<= max_w`.
fn wrap_cell_spans(cell: &[RichSpan], max_w: usize) -> Vec<Vec<RichSpan>> {
    if max_w == 0 || cell.is_empty() {
        return vec![Vec::new()];
    }
    let total_w: usize = cell
        .iter()
        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
        .sum();
    if total_w <= max_w {
        return vec![cell.to_vec()];
    }

    // Tokenize into words and spaces while keeping each token's style intact.
    let mut lines: Vec<Vec<RichSpan>> = Vec::new();
    let mut cur_line: Vec<RichSpan> = Vec::new();
    let mut cur_w: usize = 0;

    let push_piece = |line: &mut Vec<RichSpan>, template: &RichSpan, text: &str| {
        if text.is_empty() {
            return;
        }
        if let Some(last) = line.last_mut()
            && last.bold == template.bold
            && last.italic == template.italic
            && last.strikethrough == template.strikethrough
            && last.code == template.code
            && last.table == template.table
        {
            last.text.push_str(text);
        } else {
            let mut s = template.clone();
            s.text = text.to_string();
            line.push(s);
        }
    };

    for span in cell {
        let mut rest = span.text.as_str();
        while !rest.is_empty() {
            // Split off either a run of whitespace or a run of non-whitespace.
            let is_ws = rest.chars().next().is_some_and(char::is_whitespace);
            let split_at = rest
                .char_indices()
                .find(|&(_, ch)| ch.is_whitespace() != is_ws)
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            let token = &rest[..split_at];
            rest = &rest[split_at..];

            if is_ws {
                // Skip leading spaces on wrapped lines; otherwise emit single space if it fits.
                if cur_w > 0 && cur_w + 1 <= max_w {
                    push_piece(&mut cur_line, span, " ");
                    cur_w += 1;
                }
                continue;
            }

            let tok_w = UnicodeWidthStr::width(token);
            if cur_w > 0 && cur_w + tok_w > max_w {
                // Trim trailing space before breaking line.
                if let Some(last) = cur_line.last_mut()
                    && last.text.ends_with(' ')
                {
                    last.text.pop();
                    if last.text.is_empty() {
                        cur_line.pop();
                    }
                }
                lines.push(std::mem::take(&mut cur_line));
                cur_w = 0;
            }

            if tok_w <= max_w {
                push_piece(&mut cur_line, span, token);
                cur_w += tok_w;
            } else {
                // Hard-split an overlong word by display column width.
                let mut chunk = String::new();
                for ch in token.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cur_w + cw > max_w && (!chunk.is_empty() || cur_w > 0) {
                        push_piece(&mut cur_line, span, &chunk);
                        chunk.clear();
                        lines.push(std::mem::take(&mut cur_line));
                        cur_w = 0;
                    }
                    chunk.push(ch);
                    cur_w += cw;
                }
                if !chunk.is_empty() {
                    push_piece(&mut cur_line, span, &chunk);
                }
            }
        }
    }

    if !cur_line.is_empty() || lines.is_empty() {
        if let Some(last) = cur_line.last_mut()
            && last.text.ends_with(' ')
        {
            last.text.pop();
            if last.text.is_empty() {
                cur_line.pop();
            }
        }
        lines.push(cur_line);
    }
    lines
}

// -- Helpers --

fn heading_level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Push a plain text span (no formatting).
fn push_span(spans: &mut Vec<RichSpan>, text: &str) {
    spans.push(RichSpan::new(text));
}

/// Check if the last span ends with a newline.
fn ends_with_newline(spans: &[RichSpan]) -> bool {
    spans.last().is_some_and(|s| s.text.ends_with('\n'))
}

/// Check if the last span(s) end with N+ consecutive newlines.
fn ends_with_newlines(spans: &[RichSpan], n: usize) -> bool {
    // Collect trailing text from spans
    let mut trailing = String::new();
    for span in spans.iter().rev() {
        trailing = format!("{}{trailing}", span.text);
        if trailing.len() >= n {
            break;
        }
    }
    let newline_count = trailing.chars().rev().take_while(|c| *c == '\n').count();
    newline_count >= n
}

// -- Tests --

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_passthrough() {
        let spans = parse_to_rich_spans("hello world");
        assert_eq!(spans.len(), 2); // text + paragraph end newline
        assert_eq!(spans[0].text, "hello world");
        assert!(!spans[0].bold);
        assert!(!spans[0].italic);
    }

    #[test]
    fn bold_text() {
        let spans = parse_to_rich_spans("**bold**");
        let bold_spans: Vec<_> = spans.iter().filter(|s| s.bold).collect();
        assert_eq!(bold_spans.len(), 1);
        assert_eq!(bold_spans[0].text, "bold");
    }

    #[test]
    fn italic_text() {
        let spans = parse_to_rich_spans("*italic*");
        let italic_spans: Vec<_> = spans.iter().filter(|s| s.italic).collect();
        assert_eq!(italic_spans.len(), 1);
        assert_eq!(italic_spans[0].text, "italic");
    }

    #[test]
    fn inline_code() {
        let spans = parse_to_rich_spans("`code`");
        let code_spans: Vec<_> = spans.iter().filter(|s| s.code).collect();
        assert_eq!(code_spans.len(), 1);
        assert_eq!(code_spans[0].text, "code");
    }

    #[test]
    fn heading() {
        let spans = parse_to_rich_spans("# Title");
        let heading_spans: Vec<_> = spans.iter().filter(|s| s.heading_level.is_some()).collect();
        assert_eq!(heading_spans.len(), 1);
        assert_eq!(heading_spans[0].text, "Title");
        assert_eq!(heading_spans[0].heading_level, Some(1));
        assert!(heading_spans[0].bold);
    }

    #[test]
    fn mixed_formatting() {
        let spans = parse_to_rich_spans("normal **bold** *italic* `code`");
        assert!(spans.iter().any(|s| s.text == "bold" && s.bold));
        assert!(spans.iter().any(|s| s.text == "italic" && s.italic));
        assert!(spans.iter().any(|s| s.text == "code" && s.code));
    }

    #[test]
    fn list_items() {
        let spans = parse_to_rich_spans("- one\n- two\n- three");
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(text.contains("\u{2022} one"));
        assert!(text.contains("\u{2022} two"));
        assert!(text.contains("\u{2022} three"));
    }

    /// A blockquote is plain prefixed text — `"> "` on every line, never a
    /// rendered border — the same treatment a list item's bullet gets.
    #[test]
    fn blockquote_lines_are_prefixed() {
        let spans = parse_to_rich_spans("> a quote\n> spanning two lines");
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(text.contains("> a quote"), "got {text:?}");
        assert!(text.contains("> spanning two lines"), "got {text:?}");
    }

    /// Text after a blockquote returns to being unprefixed.
    #[test]
    fn text_after_a_blockquote_is_not_prefixed() {
        let spans = parse_to_rich_spans("> quoted\n\nplain after");
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(text.contains("> quoted"), "got {text:?}");
        assert!(text.contains("\nplain after"), "got {text:?}");
        assert!(!text.contains("> plain after"), "got {text:?}");
    }

    #[test]
    fn ordered_list() {
        let spans = parse_to_rich_spans("1. first\n2. second\n3. third");
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(text.contains("1. first"));
        assert!(text.contains("2. second"));
        assert!(text.contains("3. third"));
    }

    #[test]
    fn code_block() {
        let spans = parse_to_rich_spans("```\nfn main() {}\n```");
        let code_spans: Vec<_> = spans.iter().filter(|s| s.code_block).collect();
        assert!(!code_spans.is_empty());
        assert!(code_spans.iter().any(|s| s.text.contains("fn main")));
    }

    #[test]
    fn tone_precedence_is_heading_then_code_block_then_code_then_bold() {
        let mut span = RichSpan::new("x");
        assert_eq!(span.tone(), SpanTone::Plain);
        span.italic = true;
        assert_eq!(span.tone(), SpanTone::Plain, "italic is a face, not a color");
        span.bold = true;
        assert_eq!(span.tone(), SpanTone::Strong);
        span.code = true;
        assert_eq!(span.tone(), SpanTone::Code);
        span.code_block = true;
        assert_eq!(span.tone(), SpanTone::CodeBlock);
        span.heading_level = Some(2);
        assert_eq!(span.tone(), SpanTone::Heading);
    }

    /// Headings parse bold, and must still ask for the heading color rather
    /// than the strong one.
    #[test]
    fn parsed_heading_tone_beats_its_own_bold_flag() {
        let spans = parse_to_rich_spans("# Title");
        let heading = spans.iter().find(|s| s.text == "Title").unwrap();
        assert!(heading.bold);
        assert_eq!(heading.tone(), SpanTone::Heading);
    }

    #[test]
    fn parsed_code_block_text_asks_for_the_code_block_tone() {
        let spans = parse_to_rich_spans("```\nfn main() {}\n```");
        let code = spans.iter().find(|s| s.text.contains("fn main")).unwrap();
        assert_eq!(code.tone(), SpanTone::CodeBlock);
    }

    #[test]
    fn gfm_table_renders_aligned_columns_with_header_rule_and_inline_styles() {
        let md = "\
| Crate | Status | Count |
| --- | :---: | ---: |
| `client` | **ok** | 271 |
| notify | green | 5 |
";
        let spans = parse_to_rich_spans(md);
        let full: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(!full.contains("| --- |"), "raw pipe divider must not leak: {full:?}");
        assert!(full.contains("│"), "aligned column divider expected: {full:?}");
        assert!(full.contains("┼"), "header separator rule expected: {full:?}");
        // Inline styles inside cells survive table formatting.
        assert!(spans.iter().any(|s| s.text == "client" && s.code && s.table));
        assert!(spans.iter().any(|s| s.text == "ok" && s.bold && s.table));
        // Every non-empty table line has identical display width.
        let lines: Vec<&str> = full.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 4, "header + divider + 2 body rows: {lines:?}");
        let w0 = UnicodeWidthStr::width(lines[0]);
        for line in &lines {
            assert_eq!(
                UnicodeWidthStr::width(*line),
                w0,
                "every table line must align to equal width: {lines:?}"
            );
        }
    }

    #[test]
    fn wide_gfm_table_wraps_cells_within_max_width() {
        let md = "\
| Component | Description |
| --- | --- |
| kaijutsu-android-core | Thick Rust mobile core wrapping SSH, CapnProto RPC, and presentation |
";
        let spans = parse_to_rich_spans_with_width(md, Some(42));
        let full: String = spans.iter().map(|s| s.text.as_str()).collect();
        let lines: Vec<&str> = full.lines().filter(|l| !l.is_empty()).collect();
        assert!(lines.len() >= 4, "long description should wrap inside its column: {lines:?}");
        for line in &lines {
            let w = UnicodeWidthStr::width(*line);
            assert!(w <= 42, "table line exceeded max_width 42 (got {w}): {line:?}");
        }
    }

    #[test]
    fn task_list_and_strikethrough_render_cleanly() {
        let spans = parse_to_rich_spans("- [x] shipped\n- [ ] ~~old~~ next");
        let full: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(full.contains("☑ shipped"), "got {full:?}");
        assert!(full.contains("☐ "), "got {full:?}");
        assert!(spans.iter().any(|s| s.text == "old" && s.strikethrough));
    }
}
