//! Text bound for a terminal escape sequence.

/// Drop every control character from `text`: C0 (so no `ESC`, `BEL` or
/// newline), `DEL`, and C1 (so no 8-bit `CSI` or `OSC`).
///
/// Text a player or a model supplied (a context label) and the client then
/// writes inside an escape sequence (a window title, a notification) must
/// pass through here: one control byte ends the sequence early, and the rest
/// runs as terminal commands (OSC 52 writes the clipboard).
pub fn terminal_safe(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_bel_newline_and_c1_controls_are_dropped() {
        let hostile = "a\x1b]52;c;ZXZpbA==\x07b\u{9d}52;c;x\u{9c}c\nd\r\x7fe\x1b[2Jf";
        assert_eq!(terminal_safe(hostile), "a]52;c;ZXZpbA==b52;c;xcde[2Jf");
    }

    #[test]
    fn printable_text_passes_unchanged() {
        assert_eq!(terminal_safe("漢字 probe — kaijutsu"), "漢字 probe — kaijutsu");
    }
}
