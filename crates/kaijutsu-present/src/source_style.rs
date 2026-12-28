//! Semantic styles for exact source text, as ranges over the source.
//!
//! The text is never rewritten: markers, table pipes and fences stay where
//! they are. Offsets are zero-based Unicode scalar (`char`) offsets, matching
//! `source_layout`.

use std::ops::Range;
use std::path::Path;

use pulldown_cmark::{Event, Options, Parser, Tag};

/// What a stretch of Markdown source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTone {
    /// Level 1 to 6.
    Heading(u8),
    Emphasis,
    Strong,
    Strikethrough,
    /// Inline code, or a code block with its fences.
    Code,
    Link,
    Quote,
}

/// A styled stretch of source. Spans may nest: a later span lies inside or
/// after the ones before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpan {
    pub source: Range<usize>,
    pub tone: SourceTone,
}

/// Styles for Markdown `text`, markers included, ordered as [`SourceSpan`] says.
/// A span stops before any line ends that close its element.
pub fn markdown_source_spans(text: &str) -> Vec<SourceSpan> {
    // The same dialect as `markdown::parse_to_rich_spans_with_width`, so the
    // source view and the rendered view agree on what is styled.
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;

    // Start events arrive in document order, outer element before inner, and
    // carry the range of the whole element. Ranges here are still in bytes.
    let styled: Vec<(Range<usize>, SourceTone)> = Parser::new_ext(text, options)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            let tone = match event {
                Event::Start(Tag::Heading { level, .. }) => SourceTone::Heading(level as u8),
                Event::Start(Tag::Emphasis) => SourceTone::Emphasis,
                Event::Start(Tag::Strong) => SourceTone::Strong,
                Event::Start(Tag::Strikethrough) => SourceTone::Strikethrough,
                Event::Start(Tag::CodeBlock(_)) | Event::Code(_) => SourceTone::Code,
                Event::Start(Tag::Link { .. } | Tag::Image { .. }) => SourceTone::Link,
                Event::Start(Tag::BlockQuote(_)) => SourceTone::Quote,
                _ => return None,
            };
            let end = range.start + text[range.clone()].trim_end_matches(['\r', '\n']).len();
            (end > range.start).then_some((range.start..end, tone))
        })
        .collect();

    // Count chars once, visiting every span boundary in text order.
    let mut bytes: Vec<usize> = styled
        .iter()
        .flat_map(|(range, _)| [range.start, range.end])
        .collect();
    bytes.sort_unstable();
    bytes.dedup();
    let (mut byte, mut count) = (0, 0);
    let chars: Vec<usize> = bytes
        .iter()
        .map(|&next| {
            count += text[byte..next].chars().count();
            byte = next;
            count
        })
        .collect();
    let char_at = |byte: usize| chars[bytes.partition_point(|&b| b < byte)];

    styled
        .into_iter()
        .map(|(range, tone)| SourceSpan {
            source: char_at(range.start)..char_at(range.end),
            tone,
        })
        .collect()
}

/// Whether `path` names a Markdown file: `.md` or `.markdown`, in any case.
pub fn is_markdown_path(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
    })
}

#[cfg(test)]
mod tests {
    use super::SourceTone::*;
    use super::*;

    /// Each span as its tone, char range, and the source text that range selects.
    fn styled(text: &str) -> Vec<(SourceTone, Range<usize>, String)> {
        markdown_source_spans(text)
            .into_iter()
            .map(|span| {
                let len = span.source.len();
                let literal: String = text.chars().skip(span.source.start).take(len).collect();
                assert_eq!(literal.chars().count(), len, "span past the text: {span:?}");
                (span.tone, span.source, literal)
            })
            .collect()
    }

    fn check(text: &str, want: &[(SourceTone, Range<usize>, &str)]) {
        let want: Vec<_> = want
            .iter()
            .map(|(tone, range, literal)| (*tone, range.clone(), literal.to_string()))
            .collect();
        assert_eq!(styled(text), want, "source: {text:?}");
    }

    #[test]
    fn headings_of_several_levels() {
        check(
            "# One\n\n## Two\n###### Six\n",
            &[
                (Heading(1), 0..5, "# One"),
                (Heading(2), 7..13, "## Two"),
                (Heading(6), 14..24, "###### Six"),
            ],
        );
        check("Title\n=====\n", &[(Heading(1), 0..11, "Title\n=====")]);
    }

    #[test]
    fn a_hash_line_inside_a_fence_is_code() {
        check(
            "```sh\n# not a heading\n```\n\nafter\n",
            &[(Code, 0..25, "```sh\n# not a heading\n```")],
        );
    }

    #[test]
    fn an_unclosed_fence_runs_to_the_end() {
        check(
            "a\n\n```\n# x\n**y**\n\n\n",
            &[(Code, 3..16, "```\n# x\n**y**")],
        );
    }

    #[test]
    fn nested_strong_follows_its_heading() {
        check(
            "## a **b *c*** d\n",
            &[
                (Heading(2), 0..16, "## a **b *c*** d"),
                (Strong, 5..14, "**b *c***"),
                (Emphasis, 9..12, "*c*"),
            ],
        );
    }

    #[test]
    fn quote_covers_every_line_marker() {
        check(
            "> one `two`\n> three\n\nout\n",
            &[
                (Quote, 0..19, "> one `two`\n> three"),
                (Code, 6..11, "`two`"),
            ],
        );
    }

    #[test]
    fn links_images_and_strikethrough() {
        check(
            "[t](u) ~~gone~~ ![i](p)",
            &[
                (Link, 0..6, "[t](u)"),
                (Strikethrough, 7..15, "~~gone~~"),
                (Link, 16..23, "![i](p)"),
            ],
        );
    }

    #[test]
    fn styles_inside_table_cells() {
        check("| a |\n|---|\n| **b** |\n", &[(Strong, 14..19, "**b**")]);
    }

    #[test]
    fn offsets_are_chars_after_and_inside_multibyte_text() {
        check(
            "日本語🎵 **太字🎵** and `コード`\n",
            &[(Strong, 5..12, "**太字🎵**"), (Code, 17..22, "`コード`")],
        );
        check("# 会術 🎵\n", &[(Heading(1), 0..6, "# 会術 🎵")]);
    }

    #[test]
    fn crlf_line_ends_count_but_are_not_trailing() {
        check(
            "# 会\r\n\r\n> q\r\n\r\n```\r\nc\r\n```\r\n",
            &[
                (Heading(1), 0..3, "# 会"),
                (Quote, 7..10, "> q"),
                (Code, 14..25, "```\r\nc\r\n```"),
            ],
        );
    }

    #[test]
    fn empty_and_plain_text_have_no_spans() {
        check("", &[]);
        check("\n\n", &[]);
        check("plain words\n", &[]);
    }

    #[test]
    fn markdown_paths() {
        for path in ["a.md", "/work/docs/A.MD", "notes.Markdown", "x.tar.md"] {
            assert!(is_markdown_path(path), "{path}");
        }
        for path in ["a.mdx", "md", "a.md.bak", "/work/md/main.rs", "", "amd"] {
            assert!(!is_markdown_path(path), "{path}");
        }
    }
}
