//! Display-column width: the one place text is measured and cut for a
//! terminal row.
//!
//! Widths count terminal columns, not `char`s: a CJK glyph or an emoji is
//! two columns, a combining mark none. Every surface that fits text to a
//! column goes through here.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The shared cut: to `width` columns, with `…` when anything was lost.
pub(crate) use kaijutsu_present::kaish::ellipsize_cols as ellipsize;

/// The display column width of a string.
pub(crate) fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Display column width of one character.
pub(crate) fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

/// Clip a string to at most `max_cols` display columns, never splitting a
/// 2-column glyph.
pub(crate) fn clip_cols(s: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols + w > max_cols {
            break;
        }
        out.push(ch);
        cols += w;
    }
    out
}

/// Pad with spaces to `width` columns, or [`ellipsize`] when longer.
pub(crate) fn pad(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        ellipsize(s, width)
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_glyphs_count_two_columns() {
        assert_eq!(display_width("漢字"), 4);
        assert_eq!(display_width("ab"), 2);
    }

    #[test]
    fn clip_never_splits_a_wide_glyph() {
        assert_eq!(clip_cols("漢字", 3), "漢");
        assert_eq!(clip_cols("漢字", 4), "漢字");
    }

    #[test]
    fn ellipsize_fits_the_columns_it_is_given() {
        for width in 0..8 {
            let cut = ellipsize("漢字漢字漢字", width);
            assert!(display_width(&cut) <= width, "width {width}: {cut:?}");
        }
        assert_eq!(ellipsize("漢字漢字", 5), "漢字…");
        assert_eq!(ellipsize("short", 10), "short");
    }

    #[test]
    fn pad_fills_to_the_column_count() {
        assert_eq!(display_width(&pad("漢", 5)), 5);
        assert_eq!(display_width(&pad("long text here", 5)), 5);
    }
}
