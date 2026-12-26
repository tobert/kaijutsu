//! `vt100`-backed terminal grid snapshot for floating `kaijutsu-tui` panes.
//!
//! Feeds future `cosmic-text` GPU texture uploads without tying the XR client
//! to a specific terminal emulator or re-implementing TUI's flat UI in 3D.

/// Minimal styled grid snapshot extracted from a `vt100::Screen`.
pub struct TermSlot {
    parser: vt100::Parser,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermCell {
    pub contents: String,
    pub fg: vt100::Color,
    pub bg: vt100::Color,
    pub bold: bool,
    pub inverse: bool,
}

impl TermSlot {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, 0),
        }
    }

    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.screen_mut().set_size(rows, cols);
    }

    pub fn size(&self) -> (u16, u16) {
        self.parser.screen().size()
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    pub fn row_text(&self, row: u16) -> String {
        let screen = self.parser.screen();
        let (_, cols) = screen.size();
        let mut out = String::new();
        for col in 0..cols {
            if let Some(cell) = screen.cell(row, col)
                && !cell.is_wide_continuation()
            {
                let text = cell.contents();
                if text.is_empty() {
                    out.push(' ');
                } else {
                    out.push_str(text);
                }
            }
        }
        out.trim_end().to_string()
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<TermCell> {
        let cell = self.parser.screen().cell(row, col)?;
        Some(TermCell {
            contents: cell.contents().to_string(),
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            inverse: cell.inverse(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ansi_text_and_bold_attribute() {
        let mut slot = TermSlot::new(4, 40);
        slot.process(b"\x1b[1mkaijutsu-tui\x1b[0m ok");
        assert_eq!(slot.row_text(0), "kaijutsu-tui ok");
        assert!(slot.cell(0, 0).unwrap().bold);
        assert!(!slot.cell(0, 13).unwrap().bold);
    }
}
