use super::*;
use crate::llm::{ContentBlock, MessageContent};

fn signed(text: &str) -> (String, Option<String>) {
    (text.to_string(), Some("signed".to_string()))
}

/// A reply of `reasoning` then `text`, replayed as the live turn does.
fn replayed_assistant(reasoning: Vec<(String, Option<String>)>, text: &str) -> Option<LlmMessage> {
    let mut content: Vec<ContentBlock> = reasoning
        .into_iter()
        .map(|(text, signature)| ContentBlock::Reasoning { text, signature })
        .collect();
    content.push(ContentBlock::Text { text: text.to_string() });
    LlmMessage::assistant_reply(content)
}

fn blocks(message: &LlmMessage) -> Vec<&ContentBlock> {
    match &message.content {
        MessageContent::Blocks(blocks) => blocks.iter().collect(),
        MessageContent::Text(_) => Vec::new(),
    }
}

/// Text alone replays as the model wrote it.
#[test]
fn text_only_replays_as_an_assistant_message() {
    let message = replayed_assistant(Vec::new(), "half a plan")
        .expect("text can stand as an assistant message");
    assert_eq!(message.as_text(), Some("half a plan"));
}

/// Signed reasoning rides with the text it belongs to.
#[test]
fn signed_reasoning_rides_with_text() {
    let message = replayed_assistant(vec![signed("thinking")], "half a plan")
        .expect("text can stand as an assistant message");
    let blocks = blocks(&message);
    assert!(
        matches!(blocks.first(), Some(ContentBlock::Reasoning { text, .. }) if text == "thinking"),
        "{blocks:?}"
    );
    assert!(
        matches!(blocks.get(1), Some(ContentBlock::Text { text }) if text == "half a plan"),
        "{blocks:?}"
    );
}

/// The benchmark's own shape: the ceiling went entirely to reasoning. A
/// lone Reasoning block is not an assistant turn — the API requires
/// accompanying text or a tool call, and `llm/hydrate.rs`
/// (`flush_assistant`) drops the same shape, so replaying it would send
/// the provider something the next hydration could never reproduce.
#[test]
fn reasoning_without_text_replays_nothing() {
    assert!(replayed_assistant(vec![signed("thinking")], "").is_none());
}

/// Unsigned reasoning is dropped, so it cannot carry an otherwise empty
/// message either.
#[test]
fn unsigned_reasoning_without_text_replays_nothing() {
    assert!(replayed_assistant(vec![("thinking".into(), None)], "").is_none());
}

/// Nothing arrived before the ceiling: no message at all. An assistant
/// message with empty content is refused by the providers.
#[test]
fn an_empty_response_replays_nothing() {
    assert!(replayed_assistant(Vec::new(), "").is_none());
}

/// A signed thinking block with no text cannot carry a message without
/// text.
#[test]
fn signed_but_empty_reasoning_replays_nothing() {
    assert!(replayed_assistant(vec![signed("")], "").is_none());
}

/// Thinking the API withheld or omitted has no text and a signature the
/// next request must send back; the text it rides with keeps it.
#[test]
fn signed_reasoning_with_no_text_rides_with_the_reply() {
    let message = replayed_assistant(vec![signed("")], "the answer")
        .expect("text can stand as an assistant message");
    let blocks = blocks(&message);
    assert!(
        matches!(blocks.first(), Some(ContentBlock::Reasoning { text, signature })
            if text.is_empty() && signature.as_deref() == Some("signed")),
        "{blocks:?}"
    );
}

/// Without a signature there is nothing to verify, so empty reasoning goes.
#[test]
fn unsigned_empty_reasoning_is_dropped_from_the_replay() {
    let message = replayed_assistant(vec![("".into(), None)], "the answer")
        .expect("text can stand as an assistant message");
    assert_eq!(message.as_text(), Some("the answer"));
}

/// Whitespace is not text: it cannot carry a message either.
#[test]
fn whitespace_only_text_replays_nothing() {
    assert!(replayed_assistant(vec![signed("thinking")], "  \n").is_none());
}
