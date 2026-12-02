//! Translation layer between line-based operations and byte offsets.
//!
//! This module bridges the model-friendly line-based interface with
//! the block store's character-based operations.

use super::error::{EditError, Result};

/// Convert a 1-indexed line number to a byte offset in `content`.
///
/// Line `1` is the start of `content` (`0`). Line `line_count + 1` is
/// `content.len()` (the append position after the last line). Line `0` is
/// rejected with `InvalidParams`.
pub fn line_to_byte_offset(content: &str, line: u32) -> Result<usize> {
    if line == 0 {
        return Err(EditError::InvalidParams(
            "line numbers are 1-indexed (got 0)".to_string(),
        ));
    }
    if line == 1 {
        return Ok(0);
    }

    let mut offset = 0;
    let mut current_line = 1;

    for ch in content.chars() {
        if ch == '\n' {
            current_line += 1;
            offset += ch.len_utf8();
            if current_line == line {
                return Ok(offset);
            }
        } else {
            offset += ch.len_utf8();
        }
    }

    // Allow inserting at end (`line_count + 1`, one past the last line).
    let total = line_count(content);
    let max_insert_line = total + 1;

    if line == max_insert_line {
        Ok(content.len())
    } else {
        Err(EditError::line_out_of_range(line, total))
    }
}

/// Get the byte range for a 1-indexed inclusive line range (`start_line..=end_line`).
pub fn line_range_to_byte_range(
    content: &str,
    start_line: u32,
    end_line: u32,
) -> Result<(usize, usize)> {
    if start_line == 0 || end_line == 0 {
        return Err(EditError::InvalidParams(
            "line numbers are 1-indexed (got 0)".to_string(),
        ));
    }
    if end_line < start_line {
        return Err(EditError::InvalidParams(format!(
            "end_line ({end_line}) must be >= start_line ({start_line})"
        )));
    }
    let total = line_count(content);
    if end_line > total {
        return Err(EditError::line_out_of_range(end_line, total));
    }

    let start = line_to_byte_offset(content, start_line)?;
    let end = line_to_byte_offset(content, end_line + 1)?;

    Ok((start, end))
}

/// Convert a byte offset that lies on a char boundary into a CHAR offset —
/// the unit the block text layer actually consumes (`BlockStore::edit_text`
/// bounds-checks against `chars().count()` and `TextContent::edit_text`
/// splices at char positions). Same conversion as `byte_to_char` in
/// `mcp/servers/file.rs` (the June file-tools corruption fix — the prior art
/// for this bug class). Panics on a non-boundary byte offset — line-start
/// offsets always sit on boundaries, so a panic here means the caller fed an
/// offset that didn't come from the line helpers (crash over corruption).
pub fn byte_to_char_offset(content: &str, byte: usize) -> usize {
    content[..byte].chars().count()
}

/// [`line_to_byte_offset`]'s CHAR twin: the offset to hand to
/// `edit_text`/`edit_text_as`. Identical line/bounds semantics — it reuses
/// the byte walk, then projects the (boundary) offset into char units. Use
/// THIS for block text edits; the byte variant is for byte-oriented consumers
/// (string slicing, `replace_range`).
pub fn line_to_char_offset(content: &str, line: u32) -> Result<usize> {
    line_to_byte_offset(content, line).map(|b| byte_to_char_offset(content, b))
}

/// [`line_range_to_byte_range`]'s CHAR twin, for `edit_text`-bound deletes and
/// replaces: `(start, end)` in char units, so `end - start` is a valid
/// char-count `delete` argument.
pub fn line_range_to_char_range(
    content: &str,
    start_line: u32,
    end_line: u32,
) -> Result<(usize, usize)> {
    let (start, end) = line_range_to_byte_range(content, start_line, end_line)?;
    Ok((
        byte_to_char_offset(content, start),
        byte_to_char_offset(content, end),
    ))
}

/// Validate that `expected` matches the text in 1-indexed inclusive range
/// `start_line..=end_line`.
pub fn validate_expected_text(
    content: &str,
    start_line: u32,
    end_line: u32,
    expected: &str,
) -> Result<()> {
    if start_line == 0 || end_line == 0 {
        return Err(EditError::InvalidParams(
            "line numbers are 1-indexed (got 0)".to_string(),
        ));
    }
    if end_line < start_line {
        return Err(EditError::InvalidParams(format!(
            "end_line ({end_line}) must be >= start_line ({start_line})"
        )));
    }
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;

    if end_line > total {
        return Err(EditError::line_out_of_range(end_line, total));
    }

    let actual: String = lines
        .iter()
        .skip((start_line - 1) as usize)
        .take((end_line - start_line + 1) as usize)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");

    let expected_normalized = expected.trim_end_matches('\n');
    let actual_normalized = actual.trim_end_matches('\n');

    if actual_normalized == expected_normalized {
        Ok(())
    } else {
        Err(EditError::content_mismatch(
            expected_normalized,
            actual_normalized,
            start_line,
            end_line,
        ))
    }
}

/// Apply a CHARACTER-offset splice to `content`, returning the resulting
/// text without touching any store. `pos` and `delete` are char counts, the
/// same units `edit_text`/`edit_text_as` take; `pos + delete` is clamped to
/// `content`'s length the way `TextContent::edit_text` clamps it
/// (`blocks/content.rs`). Lets a caller (`block_edit`'s batch simulation)
/// fold a sequence of line-based operations into one final string before any
/// operation commits.
pub fn splice_chars(content: &str, pos: usize, insert: &str, delete: usize) -> String {
    let char_to_byte = |idx: usize| -> usize {
        content
            .char_indices()
            .nth(idx)
            .map(|(b, _)| b)
            .unwrap_or(content.len())
    };
    let byte_start = char_to_byte(pos);
    let byte_end = char_to_byte(pos + delete);
    let mut result =
        String::with_capacity(content.len() - (byte_end - byte_start) + insert.len());
    result.push_str(&content[..byte_start]);
    result.push_str(insert);
    result.push_str(&content[byte_end..]);
    result
}

/// Count the number of lines in content.
pub fn line_count(content: &str) -> u32 {
    if content.is_empty() {
        0
    } else {
        content.lines().count() as u32
    }
}

/// Extract lines with 1-indexed line numbers for display.
///
/// Returns content formatted like:
/// ```text
///      1→ first line
///      2→ second line
/// ```
pub fn content_with_line_numbers(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let width = lines.len().to_string().len().max(4);

    lines
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{:>width$}→ {}", i + 1, line, width = width))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract a 1-indexed inclusive range of lines (`start..=end`) with 1-indexed
/// line numbers. Returns empty text when `start == 0`, `end < start`, or
/// `start` exceeds the block's line count.
pub fn extract_lines_with_numbers(content: &str, start: u32, end: u32) -> String {
    if start == 0 || end < start {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() || (start as usize) > lines.len() {
        return String::new();
    }
    let width = lines.len().to_string().len().max(4);
    let end_clamped = (end as usize).min(lines.len());
    let start_idx = (start - 1) as usize;

    lines
        .iter()
        .enumerate()
        .skip(start_idx)
        .take(end_clamped - start_idx)
        .map(|(i, line)| format!("{:>width$}→ {}", i + 1, line, width = width))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_line_to_byte_offset_rejects_zero() {
        let err = line_to_byte_offset("hello", 0).unwrap_err();
        assert!(err.to_string().contains("1-indexed"), "got: {err}");
    }

    #[test]
    fn test_line_to_byte_offset_empty() {
        assert_eq!(line_to_byte_offset("", 1), Ok(0));
        assert!(line_to_byte_offset("", 2).is_err());
    }

    #[test]
    fn test_line_to_byte_offset_single_line() {
        let content = "hello";
        assert_eq!(line_to_byte_offset(content, 1), Ok(0));
        // Line 2 is one past the last line (append position)
        assert_eq!(line_to_byte_offset(content, 2), Ok(5));
    }

    #[test]
    fn test_line_to_byte_offset_multiple_lines() {
        let content = "hello\nworld\n";
        assert_eq!(line_to_byte_offset(content, 1), Ok(0)); // Start of "hello"
        assert_eq!(line_to_byte_offset(content, 2), Ok(6)); // Start of "world"
        assert_eq!(line_to_byte_offset(content, 3), Ok(12)); // After final newline
    }

    #[test]
    fn test_line_to_byte_offset_utf8() {
        let content = "héllo\nwörld\n";
        assert_eq!(line_to_byte_offset(content, 1), Ok(0));
        // "héllo\n" = h(1) + é(2) + l(1) + l(1) + o(1) + \n(1) = 7 bytes
        assert_eq!(line_to_byte_offset(content, 2), Ok(7));
    }

    #[test]
    fn test_line_to_byte_offset_out_of_range() {
        let content = "one\ntwo\n";
        let result = line_to_byte_offset(content, 10);
        assert!(result.is_err());
    }

    #[test]
    fn test_line_range_to_byte_range() {
        let content = "line1\nline2\nline3\n";

        // 1-indexed inclusive range for line 2 only
        let (start, end) = line_range_to_byte_range(content, 2, 2).unwrap();
        assert_eq!(start, 6); // Start of line2
        assert_eq!(end, 12); // Start of line3
        assert_eq!(&content[start..end], "line2\n");

        // 1-indexed inclusive range for lines 2..=3
        let (start, end) = line_range_to_byte_range(content, 2, 3).unwrap();
        assert_eq!(&content[start..end], "line2\nline3\n");
    }

    #[test]
    fn test_line_to_char_offset_diverges_from_bytes_on_multibyte() {
        // "改善 → done\n" = 16 bytes but 10 chars; the two units MUST differ
        // here or the fixture proves nothing.
        let content = "改善 → done\nsecond";
        let byte = line_to_byte_offset(content, 2).unwrap();
        let ch = line_to_char_offset(content, 2).unwrap();
        assert_eq!(byte, 16);
        assert_eq!(ch, 10);
        assert!(byte > ch, "fixture must exercise multibyte divergence");
        // The char offset addresses the start of "second" in char units.
        assert_eq!(content.chars().skip(ch).collect::<String>(), "second");
    }

    #[test]
    fn test_line_range_to_char_range_multibyte() {
        let content = "改善 → done\nDELETE ME\nkeep";
        let (start, end) = line_range_to_char_range(content, 2, 2).unwrap();
        assert_eq!((start, end), (10, 20)); // "DELETE ME\n" = 10 chars
        let sliced: String = content.chars().skip(start).take(end - start).collect();
        assert_eq!(sliced, "DELETE ME\n");
    }

    #[test]
    fn test_char_helpers_match_byte_helpers_on_ascii() {
        // Pure-ASCII content: char and byte units coincide — the char twins
        // must not drift from the byte originals there.
        let content = "line1\nline2\nline3\n";
        for line in 1..=4 {
            assert_eq!(
                line_to_char_offset(content, line).unwrap(),
                line_to_byte_offset(content, line).unwrap(),
                "line {line}"
            );
        }
        assert_eq!(
            line_range_to_char_range(content, 2, 2).unwrap(),
            line_range_to_byte_range(content, 2, 2).unwrap(),
        );
    }

    #[test]
    fn test_line_to_char_offset_out_of_range_still_errors() {
        // The char twin inherits the byte helper's bounds semantics.
        assert!(line_to_char_offset("one\ntwo\n", 10).is_err());
        assert!(line_to_char_offset("one\ntwo\n", 0).is_err());
    }

    #[test]
    fn test_validate_expected_text_match() {
        let content = "line1\nline2\nline3\n";

        // Check line 2 (1-indexed inclusive)
        let result = validate_expected_text(content, 2, 2, "line2");
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_expected_text_mismatch() {
        let content = "line1\nline2\nline3\n";

        let result = validate_expected_text(content, 2, 2, "wrong");
        assert!(result.is_err());

        if let Err(EditError::ContentMismatch {
            expected, actual, ..
        }) = result
        {
            assert_eq!(expected, "wrong");
            assert_eq!(actual, "line2");
        } else {
            panic!("Expected ContentMismatch error");
        }
    }

    #[test]
    fn test_validate_expected_text_multiline() {
        let content = "one\ntwo\nthree\nfour\n";

        // Check lines 2..=3 (1-indexed inclusive)
        let result = validate_expected_text(content, 2, 3, "two\nthree");
        assert!(result.is_ok());
    }

    #[test]
    fn test_splice_chars_insert() {
        assert_eq!(splice_chars("ab", 1, "X", 0), "aXb");
    }

    #[test]
    fn test_splice_chars_delete() {
        assert_eq!(splice_chars("abcd", 1, "", 2), "ad");
    }

    #[test]
    fn test_splice_chars_replace() {
        assert_eq!(splice_chars("abcd", 1, "XY", 2), "aXYd");
    }

    #[test]
    fn test_splice_chars_multibyte_char_units_not_bytes() {
        // "改善" is 2 chars / 6 bytes; a byte-indexed splice at pos=1 would
        // land mid-character. The char-indexed splice must not.
        let content = "改善end";
        let result = splice_chars(content, 1, "X", 0);
        assert_eq!(result, "改X善end");
    }

    #[test]
    fn test_splice_chars_pos_past_end_clamps() {
        assert_eq!(splice_chars("ab", 5, "X", 0), "abX");
    }

    #[test]
    fn test_line_count() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("hello"), 1);
        assert_eq!(line_count("hello\n"), 1);
        assert_eq!(line_count("hello\nworld"), 2);
        assert_eq!(line_count("hello\nworld\n"), 2);
    }

    #[test]
    fn test_content_with_line_numbers() {
        let content = "fn main() {\n    println!(\"Hi\");\n}";
        let numbered = content_with_line_numbers(content);
        assert!(numbered.contains("   1→ fn main() {"));
        assert!(numbered.contains("   2→     println!(\"Hi\");"));
        assert!(numbered.contains("   3→ }"));
    }

    #[test]
    fn test_extract_lines_with_numbers() {
        let content = "a\nb\nc\nd\ne\n";
        let extracted = extract_lines_with_numbers(content, 2, 3);
        assert!(extracted.contains("2→ b"));
        assert!(extracted.contains("3→ c"));
        assert!(!extracted.contains("1→"));
        assert!(!extracted.contains("4→"));
    }
}
