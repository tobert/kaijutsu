//! Alibaba explicit prefix caching via `cache_control` markers on message text.
//!
//! Alibaba ignores markers on tools and looks back at most 20 content blocks from a marker,
//! so cached requests also mark the trailing message.

use crate::llm::openai::build::should_warn_effort_dropped;
use crate::llm::openai::types::{CacheControl, ContentPart, MessageContent, RequestMessage};
use crate::llm::stream::{CacheTarget, CacheTtl};

/// The most `cache_control` markers one request carries.
const MAX_MARKERS: usize = 4;

/// Mark `messages` from `breakpoints` (plus the tail message when non-empty), up to [`MAX_MARKERS`].
///
/// Markers land on a message's last text part, walking back to an earlier text-bearing message
/// if the target has none (e.g. tool-only assistant turns). Dropped breakpoints warn.
pub fn place(
    messages: &mut [RequestMessage],
    breakpoints: &[CacheTarget],
    has_system: bool,
    has_tools: bool,
    ends: &[usize],
    model: &str,
) {
    if breakpoints.is_empty() || messages.is_empty() {
        return;
    }
    let mut marked: Vec<usize> = Vec::new();
    for bp in breakpoints {
        if bp.ttl() == CacheTtl::Extended && should_warn_effort_dropped("alibaba", model, "cache_ttl", "extended") {
            tracing::warn!(model, target = ?bp, "Alibaba caches for 5 minutes; an extended breakpoint is sent as ephemeral");
        }
        let target = match bp {
            CacheTarget::Tools(_) if !has_tools => {
                tracing::warn!(model, target = ?bp, "cache breakpoint dropped: the request has no tools");
                continue;
            }
            CacheTarget::System(_) if !has_system => {
                tracing::warn!(model, target = ?bp, "cache breakpoint dropped: the request has no system prompt");
                continue;
            }
            CacheTarget::Tools(_) | CacheTarget::System(_) => 0,
            CacheTarget::MessageIndex(i, _) => match ends.get(*i) {
                Some(&end) if end > 0 => end - 1,
                _ => {
                    tracing::warn!(model, target = ?bp, len = ends.len(), "cache breakpoint dropped: index out of range");
                    continue;
                }
            },
        };
        if marked.len() == MAX_MARKERS {
            tracing::warn!(model, target = ?bp, "cache breakpoint dropped: {MAX_MARKERS}-marker cap reached");
            continue;
        }
        mark_from(messages, target, &mut marked, model);
    }
    if marked.len() < MAX_MARKERS {
        mark_from(messages, messages.len() - 1, &mut marked, model);
    }
}

/// Mark the nearest message at or before `from` that has text, unless a
/// message on the way already carries a marker.
fn mark_from(messages: &mut [RequestMessage], from: usize, marked: &mut Vec<usize>, model: &str) {
    for i in (0..=from).rev() {
        if marked.contains(&i) {
            return;
        }
        if mark(&mut messages[i]) {
            marked.push(i);
            return;
        }
    }
    tracing::warn!(model, index = from, "cache breakpoint dropped: no message with text at or before it");
}

/// Put a marker on the last text part of `msg`. A string becomes one text
/// part. False when `msg` has no text.
fn mark(msg: &mut RequestMessage) -> bool {
    match &mut msg.content {
        Some(MessageContent::Text(text)) if !text.is_empty() => {
            let text = std::mem::take(text);
            msg.content =
                Some(MessageContent::Parts(vec![ContentPart::Text { text, cache_control: Some(CacheControl::Ephemeral) }]));
            true
        }
        Some(MessageContent::Parts(parts)) => {
            match parts.iter_mut().rev().find_map(|p| match p {
                ContentPart::Text { cache_control, .. } => Some(cache_control),
                ContentPart::ImageUrl { .. } => None,
            }) {
                Some(cache_control) => {
                    *cache_control = Some(CacheControl::Ephemeral);
                    true
                }
                None => false,
            }
        }
        _ => false,
    }
}
