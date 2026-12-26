//! How text the agent may have written appears inside the kernel's own
//! sections of a judge's evidence: quoted, on one line, and never able to
//! start another (`docs/approval-identity.md`, "What a model judge is
//! shown").

use std::fmt::Write;

/// Bytes of a command shown where the kernel names it.
const COMMAND_NAMED: usize = 160;

/// Whether `c` breaks or reorders a line, or cannot be seen.
fn unprintable(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn escape(c: char, out: &mut String) {
    match c {
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        _ => {
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        }
    }
}

/// `text` with each character that could end or disguise a line escaped. A
/// tab stays.
pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match unprintable(c) && c != '\t' {
            true => escape(c, &mut out),
            false => out.push(c),
        }
    }
    out
}

/// `text` between quotes, so it cannot be read as the kernel's words.
pub(crate) fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\t' => out.push_str("\\t"),
            _ if unprintable(c) => escape(c, &mut out),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A name or path: bare when it can only be read as one, else quoted.
pub(crate) fn word(text: &str) -> String {
    let plain = !text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || "/._-+:@%,=~".contains(c));
    match plain {
        true => text.to_string(),
        false => quoted(text),
    }
}

/// A command as the kernel names it: quoted, and cut short when long.
pub(crate) fn command(text: &str) -> String {
    let text = &super::secrets::mask_text(text);
    if text.len() <= COMMAND_NAMED {
        return quoted(text);
    }
    let mut end = COMMAND_NAMED;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [shortened]", quoted(&text[..end]))
}
