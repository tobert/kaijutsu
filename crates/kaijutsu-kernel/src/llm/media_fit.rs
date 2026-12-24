//! Keep the inline media of a request under a provider's request size.
//!
//! Each request carries the whole history, so a context past the limit would
//! fail on every turn. The newest media stays; the rest becomes a marker that
//! names the CAS object.

use std::borrow::Cow;

use crate::llm::{ContentBlock, Message, MessageContent};

/// `messages` with at most `count` media parts and `limit` bytes of base64
/// that `sends` accepts, newest first.
pub(crate) fn fit_newest(messages: &[Message], mut count: usize, limit: usize, sends: impl Fn(&str) -> bool) -> Cow<'_, [Message]> {
    let mut left = limit;
    let mut over = Vec::new();
    for (m, message) in messages.iter().enumerate().rev() {
        let MessageContent::Blocks(blocks) = &message.content else { continue };
        for (b, block) in blocks.iter().enumerate().rev() {
            let ContentBlock::Media { hash, media_type, data_base64: Some(data) } = block else { continue };
            if !sends(media_type) {
                continue;
            }
            if count > 0 && data.len() <= left {
                count -= 1;
                left -= data.len();
            } else {
                over.push((m, b, format!(
                    "[media {hash} ({media_type}) omitted: it does not fit the media one request can hold; attach it again to use it]"
                )));
            }
        }
    }
    if over.is_empty() {
        return Cow::Borrowed(messages);
    }
    let mut fitted = messages.to_vec();
    for (m, b, text) in over {
        if let MessageContent::Blocks(blocks) = &mut fitted[m].content {
            blocks[b] = ContentBlock::Text { text };
        }
    }
    Cow::Owned(fitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Role;

    fn media(hash: &str, media_type: &str, bytes: usize) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::Media {
                hash: hash.into(),
                media_type: media_type.into(),
                data_base64: Some("A".repeat(bytes)),
            }]),
            turn_scoped: false,
        }
    }

    /// Falsified by dropping the newest media, by sending more than the
    /// limit, or by counting media the provider is not sent.
    #[test]
    fn the_oldest_media_past_the_limit_becomes_a_marker() {
        let history = [media("old", "image/png", 8), media("deaf", "audio/wav", 100), media("new", "image/png", 8)];
        let images = |t: &str| t.starts_with("image/");
        assert!(matches!(fit_newest(&history, 2, 16, images), Cow::Borrowed(_)));
        for (count, limit) in [(2, 15), (1, 100)] {
            let fitted = fit_newest(&history, count, limit, images);
            let kept: Vec<bool> = fitted.iter().map(|m| matches!(&m.content, MessageContent::Blocks(b) if matches!(b[0], ContentBlock::Media { .. }))).collect();
            assert_eq!(kept, [false, true, true]);
            assert!(serde_json::to_string(&fitted[0]).unwrap().contains("media old (image/png) omitted"));
        }
    }
}
