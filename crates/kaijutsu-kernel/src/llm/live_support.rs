//! Shared pieces of the `#[ignore]` live provider tests.

use crate::llm::stream::{StreamEvent, UsageExtra};
use crate::llm::ContentBlock;

/// The key in the file named by `var`, or `None` (with a message) when `var`
/// is unset. A set variable that names an unreadable file fails the test.
pub(crate) fn key_from(var: &str) -> Option<String> {
    let Some(path) = std::env::var_os(var).filter(|p| !p.is_empty()) else {
        eprintln!("skipped: {var} is not set");
        return None;
    };
    let key = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{var} names {path:?}, which cannot be read: {e}"));
    Some(key.trim().to_string())
}

pub(crate) fn model_from(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|m| !m.is_empty()).unwrap_or_else(|| default.to_string())
}

/// Fold one stream event into the reply `content`, as the runtime does;
/// `Some((stop_reason, usage))` at `Done`. A stream error or an event out of
/// place fails the test.
pub(crate) fn fold_event(content: &mut Vec<ContentBlock>, event: StreamEvent) -> Option<(Option<String>, Option<UsageExtra>)> {
    match event {
        StreamEvent::ThinkingStart => content.push(ContentBlock::Reasoning { text: String::new(), signature: None }),
        StreamEvent::ThinkingDelta(t) => match content.last_mut() {
            Some(ContentBlock::Reasoning { text, .. }) => text.push_str(&t),
            other => panic!("thinking delta outside thinking: {other:?}"),
        },
        StreamEvent::ThinkingEnd { signature } => match content.last_mut() {
            Some(ContentBlock::Reasoning { signature: open, .. }) => *open = signature,
            other => panic!("thinking end outside thinking: {other:?}"),
        },
        StreamEvent::TextStart => content.push(ContentBlock::Text { text: String::new() }),
        StreamEvent::TextDelta(t) => match content.last_mut() {
            Some(ContentBlock::Text { text } | ContentBlock::CitedText { text, .. }) => text.push_str(&t),
            other => panic!("text delta outside text: {other:?}"),
        },
        StreamEvent::TextCitations(citations) => match content.pop() {
            Some(ContentBlock::Text { text }) => content.push(ContentBlock::CitedText { text, citations }),
            other => panic!("citations outside text: {other:?}"),
        },
        StreamEvent::TextEnd => {}
        StreamEvent::HostedCall { id, name, input, raw } => content.push(ContentBlock::HostedCall { id, name, input, raw }),
        StreamEvent::HostedResult { call_id, name, content: summary, is_error, raw } => {
            println!("hosted {name} result ({}): {summary}", if is_error { "error" } else { "ok" });
            content.push(ContentBlock::HostedResult { call_id, name, content: summary, is_error, raw });
        }
        StreamEvent::Done { stop_reason, extra, .. } => {
            println!("{content:#?}");
            return Some((stop_reason, extra));
        }
        StreamEvent::Error(e) => panic!("live stream error: {e}"),
        other => panic!("unexpected event {other:?}"),
    }
    None
}
