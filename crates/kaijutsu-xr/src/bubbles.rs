//! Thought-bubble whisper & N-choice cards for `kaijutsu-xr`.
//!
//! Keeps bubbles calm by default: zero streaming prose walls. A card holds
//! either a short whisper headline (3–6 words) or an opt-in N-choice prompt
//! and renders straight to SVG for our existing `resvg` + `tiny-skia` upload path.

use std::fmt::Write;

/// Active card floating above a buddy's thought bubbles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BubbleCard {
    pub target: String,
    pub text: String,
    pub options: Vec<String>,
    pub selected: usize,
}

impl BubbleCard {
    pub fn whisper(target: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            text: text.into(),
            options: Vec::new(),
            selected: 0,
        }
    }

    pub fn choices(
        target: impl Into<String>,
        prompt: impl Into<String>,
        options: Vec<String>,
    ) -> Self {
        Self {
            target: target.into(),
            text: prompt.into(),
            options,
            selected: 0,
        }
    }

    pub fn step_selection(&mut self, delta: isize) {
        if self.options.is_empty() {
            return;
        }
        let len = self.options.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }
}

/// Extract the `T:` title line from an ABC tune for a zero-latency score whisper.
pub fn abc_title_whisper(abc: &str) -> Option<String> {
    for line in abc.lines() {
        if let Some(title) = line.strip_prefix("T:") {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                return Some(truncate_chars(trimmed, 38));
            }
        }
    }
    None
}

/// Derive a calm, short whisper (never raw streaming prose or code fences)
/// from arbitrary block text when no explicit `xr-cmd/1` summary was sent.
pub fn extract_whisper(text: &str, max_chars: usize) -> String {
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        let clean = trimmed.trim_start_matches(['#', '-', '*', '>', ' ']).trim();
        if !clean.is_empty() {
            return truncate_chars(clean, max_chars);
        }
    }
    String::new()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a crisp rounded thought-bubble SVG using `Liberation Sans`.
pub fn render_bubble_svg(card: &BubbleCard) -> String {
    let width = 560.0_f32;
    let opt_rows = card.options.len() as f32;
    let height = 98.0 + if opt_rows > 0.0 { 16.0 + opt_rows * 44.0 } else { 0.0 };

    let mut out = String::with_capacity(1024);
    let _ = writeln!(
        out,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width:.0} {height:.0}" width="{width:.0}" height="{height:.0}">"##
    );
    let _ = writeln!(
        out,
        r##"<rect x="4" y="4" width="{:.0}" height="{:.0}" rx="22" ry="22" fill="#171b24" stroke="#7a72a8" stroke-width="3"/>"##,
        width - 8.0,
        height - 8.0
    );
    let _ = writeln!(
        out,
        r##"<text x="28" y="34" font-family="Liberation Sans" font-size="18" font-weight="bold" fill="#9e96d4">{}</text>"##,
        escape_xml(&card.target)
    );
    let _ = writeln!(
        out,
        r##"<text x="28" y="70" font-family="Liberation Sans" font-size="28" fill="#efe9d8">{}</text>"##,
        escape_xml(&truncate_chars(&card.text, 34))
    );
    for (i, opt) in card.options.iter().enumerate() {
        let y = 104.0 + (i as f32) * 44.0;
        let is_sel = i == card.selected;
        let fill = if is_sel { "#3b3563" } else { "#1f2430" };
        let stroke = if is_sel { "#c8bef5" } else { "#3b4254" };
        let text_fill = if is_sel { "#ffffff" } else { "#cfc9ba" };
        let _ = writeln!(
            out,
            r##"<rect x="24" y="{y:.0}" width="{:.0}" height="34" rx="10" ry="10" fill="{fill}" stroke="{stroke}" stroke-width="2"/>"##,
            width - 48.0
        );
        let _ = writeln!(
            out,
            r##"<text x="40" y="{:.0}" font-family="Liberation Sans" font-size="20" fill="{text_fill}">{}. {}</text>"##,
            y + 24.0,
            i + 1,
            escape_xml(&truncate_chars(opt, 36))
        );
    }
    out.push_str("</svg>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_clean_whisper_and_abc_title() {
        assert_eq!(
            abc_title_whisper("X:1\nT: Lantern Arc \nK:G\n").as_deref(),
            Some("Lantern Arc")
        );
        let md = "```rust\nfn x(){}\n```\n\n## Bar 12 groove ready\nmore prose";
        assert_eq!(extract_whisper(md, 40), "Bar 12 groove ready");
    }

    #[test]
    fn renders_escaped_bubble_svg_with_choices() {
        let mut card = BubbleCard::choices(
            "astra",
            "Next <section>?",
            vec!["Build".into(), "Drop".into()],
        );
        card.step_selection(1);
        assert_eq!(card.selected, 1);
        let svg = render_bubble_svg(&card);
        assert!(svg.contains("&lt;section&gt;"));
        assert!(svg.contains("Liberation Sans"));
        assert!(svg.contains("2. Drop"));
    }
}
