//! Which blocks are diffs.
//!
//! Every client asks here, so a block that opens in one viewer opens in the
//! others.

use kaijutsu_types::{BlockKind, ContentType};

/// The source to parse when a block can contain a diff.
///
/// A declared diff is its whole text. Markdown opts in only with a leading
/// ```` ```diff ```` fence. Plain text also qualifies when it opens the way a
/// patch does, so a patch quoted below prose stays prose.
pub fn diff_body(kind: BlockKind, content_type: ContentType, text: &str) -> Option<&str> {
    if content_type == ContentType::Diff {
        return Some(text);
    }
    if !matches!(content_type, ContentType::Plain | ContentType::Markdown) {
        return None;
    }
    if text.trim_start().starts_with("```diff") {
        return extract_fenced_block(text, "diff");
    }
    if content_type != ContentType::Plain || !(text.starts_with("diff --git ")
        || text.starts_with("--- ") || text.starts_with(kaijutsu_diff::TRUNCATION_MARKER_PREFIX))
    {
        return None;
    }

    // A shell result can print an exit marker after its last hunk. A line
    // inside a hunk has a prefix, including a space for unchanged text.
    if kind == BlockKind::ToolResult
        && let Some((patch, last)) = text.trim_end_matches(['\r', '\n']).rsplit_once('\n')
        && let Some(code) = last.strip_prefix("[exit ").and_then(|s| s.strip_suffix(']'))
        && code.parse::<i32>().is_ok()
    {
        return Some(patch);
    }
    Some(text)
}

/// Whether `body` parses as a patch that names at least one file.
pub fn is_patch(body: &str) -> bool {
    kaijutsu_diff::parse(body).is_ok_and(|model| !model.files.is_empty())
}

/// How a block earned the viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAs<'a> {
    /// `content_type == Diff` — authoritative; opens even if it won't parse.
    Declared,
    /// Text that sniffed as a diff. Carries the diff body actually found, so a
    /// fenced block is viewed without its fence.
    Sniffed {
        /// The diff body itself.
        inner: &'a str,
    },
}

/// Declared diffs open even when malformed. Inferred diffs must parse.
pub fn openable_diff(kind: BlockKind, content_type: ContentType, text: &str) -> Option<OpenAs<'_>> {
    if content_type == ContentType::Diff {
        return Some(OpenAs::Declared);
    }
    let inner = diff_body(kind, content_type, text)?;
    is_patch(inner).then_some(OpenAs::Sniffed { inner })
}

/// The body of a ```` ```<lang> ```` fence that leads `text`, trimmed. `None`
/// when the fence does not lead, never closes, or holds nothing.
pub fn extract_fenced_block<'a>(text: &'a str, lang: &str) -> Option<&'a str> {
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

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";

    fn plain(text: &str) -> Option<OpenAs<'_>> {
        openable_diff(BlockKind::Text, ContentType::Plain, text)
    }

    #[test]
    fn a_declared_diff_opens_even_when_it_does_not_parse() {
        assert_eq!(
            openable_diff(BlockKind::Text, ContentType::Diff, "not a diff at all\n"),
            Some(OpenAs::Declared)
        );
    }

    #[test]
    fn plain_text_opens_only_when_it_really_is_a_diff() {
        assert_eq!(plain("hello\nworld\n"), None);
        assert_eq!(plain(""), None);
    }

    #[test]
    fn a_leading_diff_fence_is_stripped_before_the_sniff() {
        let text = format!("```diff\n{PATCH}```\n");
        assert_eq!(plain(&text), Some(OpenAs::Sniffed { inner: PATCH.trim() }));
    }

    /// The fence must lead the block, so prose that quotes a diff halfway down
    /// is prose.
    #[test]
    fn a_fence_that_does_not_lead_is_not_stripped() {
        let text = format!("words\n```diff\n{PATCH}```\n");
        assert_eq!(plain(&text), None);
        assert_eq!(extract_fenced_block(&text, "diff"), None);
    }
}
