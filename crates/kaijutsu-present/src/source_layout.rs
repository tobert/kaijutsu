//! Exact source text laid out into display rows, for an editor viewport.
//!
//! Layout is paint only: it never changes the text. Every offset is a
//! zero-based Unicode scalar (`char`) offset into the whole source, the unit
//! `EditorState.cursor` and `EditorSelection` use. Widths and columns are
//! terminal display cells.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// How to lay out a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOptions {
    /// Cells available to text, with any gutter already taken off. At least 1.
    pub width: usize,
    /// Distance between tab stops, measured from the start of the source line.
    pub tab_width: usize,
    /// Break long lines into continuation rows instead of leaving them long.
    pub wrap: bool,
}

/// One grapheme cluster as painted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cluster {
    /// The source chars this cluster covers.
    pub source: Range<usize>,
    /// First cell, counted from the start of the row.
    pub col: usize,
    /// Cells taken.
    pub width: usize,
    /// What to paint. Never holds a control character: a tab becomes spaces
    /// and any other control character a visible stand-in.
    pub text: String,
}

/// One display row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// One-based source line.
    pub line: usize,
    /// Whether this row continues the source line of the row above.
    pub continuation: bool,
    /// The source chars on this row, without the line's newline.
    pub source: Range<usize>,
    pub clusters: Vec<Cluster>,
}

/// One source line, without its newline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceLine<'a> {
    /// One-based.
    pub number: usize,
    /// Offset of the line's first char.
    pub start: usize,
    pub text: &'a str,
}

/// Where each source line starts, so a caller can lay out only the lines near
/// its viewport. Lines are what `split('\n')` yields: an empty source has one
/// line, and a trailing newline is followed by an empty one.
#[derive(Debug, Clone)]
pub struct SourceLines<'a> {
    lines: Vec<SourceLine<'a>>,
}

impl<'a> SourceLines<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut start = 0;
        let lines = text
            .split('\n')
            .enumerate()
            .map(|(index, text)| {
                let line = SourceLine { number: index + 1, start, text };
                start += text.chars().count() + 1;
                line
            })
            .collect();
        Self { lines }
    }

    /// Number of source lines, at least 1. Also the last line's number.
    pub fn count(&self) -> usize {
        self.lines.len()
    }

    /// The line with this one-based number.
    pub fn get(&self, number: usize) -> Option<SourceLine<'a>> {
        self.lines.get(number.checked_sub(1)?).copied()
    }

    /// The line holding a char offset. A newline belongs to the line it ends,
    /// and an offset past the source is on the last line.
    pub fn at(&self, offset: usize) -> SourceLine<'a> {
        // The first line starts at 0, so at least one line always matches.
        self.lines[self.lines.partition_point(|line| line.start <= offset) - 1]
    }
}

/// Lay out one source line. There is always at least one row, and every char
/// of the line is in exactly one cluster on exactly one row, in order.
///
/// With `wrap` on, a row breaks after whitespace, or between clusters when a
/// token is longer than a row. Whitespace that does not fit moves to the next
/// row with the word it follows. A cluster wider than a whole row is painted
/// narrower: a tab or stand-in is cut to the width, a wide glyph becomes `>`.
///
/// A `width` or `tab_width` of 0 counts as 1.
pub fn layout_line(line: SourceLine<'_>, options: LayoutOptions) -> Vec<Row> {
    let width = options.width.max(1);
    let mut rows = Vec::new();
    let mut row: Vec<Cluster> = Vec::new();
    let mut row_width = 0;
    // Clusters of `row` up to and including its last whitespace.
    let mut breakable = 0;
    let mut offset = line.start;
    let mut line_col = 0;

    for grapheme in line.text.graphemes(true) {
        let (mut text, mut cells) = paint(grapheme, line_col, options.tab_width.max(1));
        // Tab stops follow the full width, so a narrow row does not move them.
        line_col += cells;
        if options.wrap && cells > width {
            if text.is_ascii() {
                text.truncate(width);
                cells = width;
            } else {
                text = ">".to_string();
                cells = 1;
            }
        }
        while options.wrap && row_width + cells > width {
            // `row` cannot be empty here: a cluster alone always fits.
            let rest = row.split_off(if breakable > 0 { breakable } else { row.len() });
            push_row(&mut rows, line.number, offset, std::mem::replace(&mut row, rest));
            breakable = 0;
            row_width = 0;
            for cluster in &mut row {
                cluster.col = row_width;
                row_width += cluster.width;
            }
        }
        let end = offset + grapheme.chars().count();
        row.push(Cluster { source: offset..end, col: row_width, width: cells, text });
        row_width += cells;
        offset = end;
        if grapheme.chars().all(breaks_after) {
            breakable = row.len();
        }
    }
    push_row(&mut rows, line.number, offset, row);
    rows
}

/// The row index and cell of a char offset, given the rows of the line that
/// holds it and the options they were laid out with.
///
/// An offset inside a cluster maps to the cluster's first cell. An offset at
/// or past the end of the line is one cell past the last cluster. When a
/// wrapped row is exactly full that cell is off screen, so the cursor takes
/// the first cell of the row's last cluster instead, which is never the middle
/// of a wide glyph or tab: the layout then never depends on the cursor, and a
/// line that just fits does not need a blank row under it. An unwrapped caller
/// must scroll far enough to show the extra cell.
pub fn cell_of(rows: &[Row], offset: usize, options: LayoutOptions) -> (usize, usize) {
    let index = rows.partition_point(|row| row.source.end <= offset);
    if let Some(row) = rows.get(index) {
        let at = row.clusters.partition_point(|cluster| cluster.source.end <= offset);
        return (index, row.clusters.get(at).map_or(0, |cluster| cluster.col));
    }
    let mut col = rows.last().map_or(0, Row::width);
    if options.wrap && col >= options.width.max(1) {
        col = rows.last().and_then(|row| row.clusters.last()).map_or(0, |cluster| cluster.col);
    }
    (rows.len().saturating_sub(1), col)
}

impl Row {
    /// Cells taken by all the clusters.
    pub fn width(&self) -> usize {
        self.clusters.last().map_or(0, |cluster| cluster.col + cluster.width)
    }

    /// The part of the row in `width` cells from cell `left`, with columns
    /// counted from `left`. A cluster cut by either edge becomes spaces over
    /// its visible cells and keeps its source range.
    pub fn clip(&self, left: usize, width: usize) -> Vec<Cluster> {
        let right = left.saturating_add(width);
        let first = self.clusters.partition_point(|cluster| cluster.col + cluster.width <= left);
        self.clusters[first..]
            .iter()
            .take_while(|cluster| cluster.col < right)
            .map(|cluster| {
                let start = cluster.col.max(left);
                let cells = (cluster.col + cluster.width).min(right) - start;
                let text = if cells == cluster.width {
                    cluster.text.clone()
                } else {
                    " ".repeat(cells)
                };
                Cluster { source: cluster.source.clone(), col: start - left, width: cells, text }
            })
            .collect()
    }
}

/// Add a row whose source ends at its last cluster, or is empty at `at`.
fn push_row(rows: &mut Vec<Row>, line: usize, at: usize, clusters: Vec<Cluster>) {
    let source = match (clusters.first(), clusters.last()) {
        (Some(first), Some(last)) => first.source.start..last.source.end,
        _ => at..at,
    };
    rows.push(Row { line, continuation: !rows.is_empty(), source, clusters });
}

/// What to paint for one grapheme at a source-line column, and its cells.
/// Always at least one cell, so every cluster has a place for the cursor.
fn paint(grapheme: &str, line_col: usize, tab_width: usize) -> (String, usize) {
    if grapheme == "\t" {
        let cells = tab_width - line_col % tab_width;
        return (" ".repeat(cells), cells);
    }
    let cells = grapheme.width();
    if cells > 0 && !grapheme.contains(char::is_control) {
        return (grapheme.to_string(), cells);
    }
    // Vim's notation. A zero-width cluster is shown too: painted raw, it would
    // be invisible or join the cell before it.
    let text: String = grapheme
        .chars()
        .map(|ch| match ch {
            '\0'..='\x1f' => format!("^{}", char::from(ch as u8 + b'@')),
            '\x7f' => "^?".to_string(),
            _ => format!("<{:x}>", ch as u32),
        })
        .collect();
    let cells = text.len();
    (text, cells)
}

/// Whether a row may end after this char. No-break spaces are whitespace to
/// `char::is_whitespace`, but exist to prevent the break.
fn breaks_after(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\u{a0}' | '\u{2007}' | '\u{202f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAMILY: &str = "👨\u{200d}👩\u{200d}👧";

    fn wrapped(width: usize) -> LayoutOptions {
        LayoutOptions { width, tab_width: 4, wrap: true }
    }

    fn long(width: usize) -> LayoutOptions {
        LayoutOptions { wrap: false, ..wrapped(width) }
    }

    fn lay(text: &str, options: LayoutOptions) -> Vec<Row> {
        layout_line(SourceLine { number: 1, start: 0, text }, options)
    }

    fn painted(clusters: &[Cluster]) -> String {
        clusters.iter().map(|cluster| cluster.text.as_str()).collect()
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|row| painted(&row.clusters)).collect()
    }

    #[test]
    fn lines_know_their_starts_in_chars() {
        let lines = SourceLines::new("é漢\n\nab\n");
        let all: Vec<_> = (1..=lines.count()).map(|n| lines.get(n).unwrap()).collect();
        assert_eq!(
            all,
            [
                SourceLine { number: 1, start: 0, text: "é漢" },
                SourceLine { number: 2, start: 3, text: "" },
                SourceLine { number: 3, start: 4, text: "ab" },
                SourceLine { number: 4, start: 7, text: "" },
            ]
        );
        assert_eq!(lines.get(0), None);
        assert_eq!(lines.get(5), None);
        assert_eq!(SourceLines::new("").count(), 1);
    }

    #[test]
    fn an_offset_finds_its_line_and_a_newline_belongs_to_the_line_it_ends() {
        let lines = SourceLines::new("é漢\n\nab\n");
        let found: Vec<_> = [0, 2, 3, 4, 6, 7, 99].map(|offset| lines.at(offset).number).into();
        assert_eq!(found, [1, 1, 2, 3, 3, 4, 4]);
    }

    #[test]
    fn rows_carry_whole_source_offsets_and_the_line_number() {
        let rows = layout_line(SourceLine { number: 7, start: 100, text: "ab cd" }, wrapped(3));
        let seen: Vec<_> =
            rows.iter().map(|row| (row.line, row.continuation, row.source.clone())).collect();
        assert_eq!(seen, [(7, false, 100..103), (7, true, 103..105)]);
        assert_eq!(cell_of(&rows, 104, wrapped(3)), (1, 1));
    }

    #[test]
    fn an_empty_line_is_one_empty_row_with_a_cursor_cell() {
        for options in [wrapped(5), wrapped(1), long(5)] {
            let rows = layout_line(SourceLine { number: 2, start: 9, text: "" }, options);
            assert_eq!(
                rows,
                [Row { line: 2, continuation: false, source: 9..9, clusters: vec![] }]
            );
            assert_eq!(cell_of(&rows, 9, options), (0, 0));
        }
    }

    #[test]
    fn tabs_reach_the_next_stop_and_the_cursor_follows() {
        let rows = lay("\ta\t漢\tb", long(80));
        assert_eq!(texts(&rows), ["    a   漢  b"]);
        let cols: Vec<_> = (0..=6).map(|offset| cell_of(&rows, offset, long(80)).1).collect();
        assert_eq!(cols, [0, 4, 5, 8, 10, 12, 13]);
    }

    #[test]
    fn a_wrapped_tab_measures_from_the_line_not_the_row() {
        // The tab is at row column 1 both times, but at line column 7, then 6.
        let rows = lay("aaaaa b\tc", wrapped(6));
        assert_eq!(texts(&rows), ["aaaaa ", "b c"]);
        assert_eq!(rows[1].clusters[1].width, 1);
        let rows = lay("aaaa b\tc", wrapped(5));
        assert_eq!(texts(&rows), ["aaaa ", "b  c"]);
    }

    #[test]
    fn a_tab_wider_than_the_row_fills_it() {
        let options = LayoutOptions { width: 3, tab_width: 8, wrap: true };
        let rows = lay("\t\tx", options);
        assert_eq!(texts(&rows), ["   ", "   ", "x"]);
    }

    #[test]
    fn zero_width_and_zero_tab_width_count_as_one() {
        let options = LayoutOptions { width: 0, tab_width: 0, wrap: true };
        let rows = lay("a\tb", options);
        assert_eq!(texts(&rows), ["a", " ", "b"]);
        assert_eq!(cell_of(&rows, 3, options), (2, 0));
    }

    #[test]
    fn control_and_zero_width_clusters_get_visible_stand_ins() {
        let rows = lay("\u{1}\r\u{7f}\u{85}\u{200b}", long(80));
        assert_eq!(texts(&rows), ["^A^M^?<85><200b>"]);
        // The mark follows a control character, so it has no base to join.
        assert_eq!(texts(&lay("\t\u{301}", long(80))), ["    <301>"]);
    }

    #[test]
    fn an_offset_inside_a_cluster_maps_to_its_first_cell() {
        let text = format!("e\u{301}{FAMILY}x");
        let rows = lay(&text, long(80));
        let widths: Vec<_> = rows[0].clusters.iter().map(|cluster| cluster.width).collect();
        assert_eq!(widths, [1, 2, 1]);
        let cols: Vec<_> = (0..=8).map(|offset| cell_of(&rows, offset, long(80)).1).collect();
        assert_eq!(cols, [0, 0, 1, 1, 1, 1, 1, 3, 4]);
    }

    #[test]
    fn wide_glyphs_take_two_cells_and_never_straddle_rows() {
        let rows = lay("漢字か", wrapped(5));
        assert_eq!(texts(&rows), ["漢字", "か"]);
        assert_eq!(cell_of(&rows, 1, wrapped(5)), (0, 2));
        assert_eq!(cell_of(&rows, 2, wrapped(5)), (1, 0));
        assert_eq!(cell_of(&rows, 3, wrapped(5)), (1, 2));
    }

    #[test]
    fn a_glyph_wider_than_the_row_gets_a_one_cell_stand_in() {
        assert_eq!(texts(&lay("a漢b", wrapped(1))), ["a", ">", "b"]);
        assert_eq!(texts(&lay("\u{1}", wrapped(1))), ["^"]);
        assert_eq!(texts(&lay("漢", long(1))), ["漢"]);
    }

    #[test]
    fn rows_break_after_whitespace_and_keep_it() {
        assert_eq!(texts(&lay("one two  three", wrapped(6))), ["one ", "two  ", "three"]);
        assert_eq!(texts(&lay("ab   ", wrapped(3))), ["ab ", "  "]);
        // No break: a no-break space holds its words together.
        assert_eq!(texts(&lay("a b\u{a0}c", wrapped(4))), ["a ", "b\u{a0}c"]);
    }

    #[test]
    fn an_overlong_token_breaks_between_clusters() {
        assert_eq!(texts(&lay("a bcdefgh ij", wrapped(4))), ["a ", "bcde", "fgh ", "ij"]);
    }

    #[test]
    fn an_exactly_full_row_does_not_wrap_and_holds_the_end_cursor() {
        let rows = lay("abcd", wrapped(4));
        assert_eq!(texts(&rows), ["abcd"]);
        assert_eq!(cell_of(&rows, 3, wrapped(4)), (0, 3));
        assert_eq!(cell_of(&rows, 4, wrapped(4)), (0, 3));
        assert_eq!(cell_of(&rows, 4, wrapped(5)), (0, 4));
        assert_eq!(cell_of(&rows, 4, long(4)), (0, 4));
        assert_eq!(cell_of(&rows, 99, long(4)), (0, 4));
    }

    /// The cursor cell is never the second half of what ends the row.
    #[test]
    fn the_end_cursor_on_a_full_row_takes_the_whole_last_cluster() {
        for (text, width, col) in [
            ("ab漢", 4, 2),
            ("ab\t", 4, 2),
            ("ab\u{1}", 4, 2),
            ("\t", 3, 0),
            ("漢", 1, 0),
        ] {
            let rows = lay(text, wrapped(width));
            assert_eq!(rows.len(), 1, "{text:?}");
            let end = text.chars().count();
            assert_eq!(cell_of(&rows, end, wrapped(width)), (0, col), "{text:?}");
        }
    }

    #[test]
    fn unwrapped_rows_stay_whole() {
        let rows = lay("one two three", long(4));
        assert_eq!(texts(&rows), ["one two three"]);
    }

    #[test]
    fn a_clip_pads_the_wide_clusters_it_cuts() {
        let rows = lay("a漢b字c", long(4));
        let row = &rows[0];
        let clip = row.clip(2, 3);
        assert_eq!(painted(&clip), " b ");
        let cells: Vec<_> =
            clip.iter().map(|c| (c.source.clone(), c.col, c.width)).collect();
        assert_eq!(cells, [(1..2, 0, 1), (2..3, 1, 1), (3..4, 2, 1)]);
        assert_eq!(painted(&row.clip(0, 4)), "a漢b");
        assert_eq!(painted(&row.clip(5, 10)), " c");
        assert_eq!(painted(&row.clip(7, 4)), "");
        assert_eq!(painted(&row.clip(0, 0)), "");
        // Both edges of one cluster.
        assert_eq!(painted(&lay("\t", long(4))[0].clip(1, 2)), "  ");
    }

    const SAMPLES: [&str; 9] = [
        "",
        "plain words, then   runs of space   ",
        "\tindented\t\tand\ttabbed\t",
        "漢字かな交じり文 with ascii 漢",
        "e\u{301}e\u{301} \u{301} a\u{200b}b \u{feff}",
        "👨\u{200d}👩\u{200d}👧👍🏽🇯🇵 🇯 ❤\u{fe0f}x",
        "\u{1}\u{1b}[31m\u{7f}\u{85}\u{9f}\r",
        "averyveryverylongtokenwithoutanybreaks x",
        "한국어 \u{1161} नमस्ते क्षि \u{a0}\u{3000}\u{2028}",
    ];

    #[test]
    fn rows_partition_the_source_and_fit() {
        let text = SAMPLES.join("\n");
        let lines = SourceLines::new(&text);
        assert_eq!(lines.count(), SAMPLES.len());
        for line in (1..=lines.count()).map(|number| lines.get(number).unwrap()) {
            let end = line.start + line.text.chars().count();
            for options in (1..=20).flat_map(|width| [wrapped(width), long(width)]) {
                let rows = layout_line(line, options);
                let case = format!("{:?} {options:?}", line.text);
                assert!(!rows.is_empty(), "{case}");
                let mut offset = line.start;
                for (index, row) in rows.iter().enumerate() {
                    assert_eq!(row.continuation, index > 0, "{case}");
                    assert_eq!(row.source.start, offset, "{case}");
                    let mut col = 0;
                    for cluster in &row.clusters {
                        assert_eq!(cluster.source.start, offset, "{case}");
                        assert!(cluster.source.end > offset, "{case}");
                        assert_eq!(cluster.col, col, "{case}");
                        assert!(cluster.width > 0, "{case}");
                        assert_eq!(cluster.text.width(), cluster.width, "{case}");
                        assert!(!cluster.text.contains(char::is_control), "{case}");
                        for inside in cluster.source.clone() {
                            assert_eq!(cell_of(&rows, inside, options), (index, col), "{case}");
                        }
                        offset = cluster.source.end;
                        col += cluster.width;
                    }
                    assert_eq!(row.source.end, offset, "{case}");
                    assert!(!options.wrap || col <= options.width, "{case}");
                    for left in 0..=col {
                        let clip = row.clip(left, options.width);
                        let cells: usize = clip.iter().map(|c| c.text.width()).sum();
                        assert_eq!(cells, options.width.min(col - left), "{case} left {left}");
                    }
                }
                assert_eq!(offset, end, "{case}");
                let (row, col) = cell_of(&rows, end, options);
                assert_eq!(row, rows.len() - 1, "{case}");
                assert!(!options.wrap || col < options.width, "{case}");
            }
        }
    }
}
