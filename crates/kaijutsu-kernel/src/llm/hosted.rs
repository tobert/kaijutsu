//! Hosted tools in a conversation bound for another dialect.
//!
//! A hosted call and its result ride inside the assistant reply that made
//! them, in the provider's own form. Only the dialect that wrote them can
//! replay that form; every other dialect reads the call and result as an
//! ordinary tool call answered by a tool result, and cited text as plain
//! text. See docs/hosted-tools.md.

use std::collections::HashSet;

use super::stream::{BuildOpts, CacheTarget, HostedToolSpec};
use super::{BackendKind, ContentBlock, Message, MessageContent, Role};

/// A hosted tool a backend kind runs, and the versioned wire types it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostedOffer {
    pub name: &'static str,
    pub wire_types: &'static [&'static str],
}

/// The hosted tools a backend kind runs, in the wire types whose reply
/// blocks the decoder records. `web_search_20260209` filters results with
/// code execution, whose blocks the decoder refuses, so it waits for a live
/// capture (docs/hosted-tools.md, "Open").
pub fn offers(kind: BackendKind) -> &'static [HostedOffer] {
    match kind {
        BackendKind::Anthropic => &[
            HostedOffer { name: "web_search", wire_types: &["web_search_20250305"] },
            HostedOffer { name: "web_fetch", wire_types: &["web_fetch_20250910"] },
        ],
        _ => &[],
    }
}

/// Whether a backend of `kind`, named `backend`, runs `tool` with its wire
/// type; the refusal names what it does offer.
pub fn check_offer(kind: BackendKind, backend: &str, tool: &HostedToolSpec) -> Result<(), String> {
    let offered = offers(kind);
    let Some(offer) = offered.iter().find(|offer| offer.name == tool.name) else {
        let names: Vec<&str> = offered.iter().map(|offer| offer.name).collect();
        let runs = if names.is_empty() { "no hosted tools".to_string() } else { names.join(", ") };
        return Err(format!("backend {backend} ({}) does not run the hosted tool {}; it runs {runs}", kind.as_str(), tool.name));
    };
    if !offer.wire_types.contains(&tool.wire_type.as_str()) {
        return Err(format!(
            "backend {backend} runs {} as {}, not {}",
            tool.name,
            offer.wire_types.join(" or "),
            tool.wire_type
        ));
    }
    Ok(())
}

/// Whether `block` is hosted content another dialect than `dialect` wrote.
fn is_foreign(block: &ContentBlock, dialect: &str) -> bool {
    match block {
        ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } => raw.dialect != dialect,
        ContentBlock::CitedText { citations, .. } => citations.dialect != dialect,
        _ => false,
    }
}

/// `messages` as `dialect` reads them, or `None` when nothing in them was
/// written by another dialect (the caller keeps its own `opts` and messages).
///
/// A foreign reply splits at each hosted result: the reply up to the call,
/// with the call as a `ToolUse`; a user message holding the result as a
/// `ToolResult`; then the rest of the reply. A call with no result in the
/// reply (one a paused reply left open) is left out, since providers refuse
/// a call nobody answered. The returned options carry each message-index
/// cache breakpoint onto the last message its original became.
pub fn lower_foreign_hosted(opts: &BuildOpts, messages: &[Message], dialect: &str) -> Option<(BuildOpts, Vec<Message>)> {
    let (out, last_of) = lower_messages(messages, dialect)?;
    let mut opts = opts.clone();
    for target in &mut opts.cache_breakpoints {
        if let CacheTarget::MessageIndex(index, _) = target {
            *index = last_of.get(*index).copied().unwrap_or(*index);
        }
    }
    Some((opts, out))
}

/// [`lower_foreign_hosted`] for a builder that places no cache breakpoints.
pub fn lower_foreign_hosted_messages(messages: &[Message], dialect: &str) -> Option<Vec<Message>> {
    lower_messages(messages, dialect).map(|(out, _)| out)
}

/// The lowered messages and, for each original, the index of the last
/// message it became.
fn lower_messages(messages: &[Message], dialect: &str) -> Option<(Vec<Message>, Vec<usize>)> {
    let foreign = |message: &Message| {
        matches!(&message.content, MessageContent::Blocks(blocks) if blocks.iter().any(|b| is_foreign(b, dialect)))
    };
    if !messages.iter().any(foreign) {
        return None;
    }
    let mut out: Vec<Message> = Vec::with_capacity(messages.len() + 2);
    let mut last_of: Vec<usize> = Vec::with_capacity(messages.len());
    for message in messages {
        match (&message.content, message.role) {
            (MessageContent::Blocks(blocks), Role::Assistant) if foreign(message) => lower_reply(blocks, dialect, &mut out),
            _ => out.push(message.clone()),
        }
        last_of.push(out.len().saturating_sub(1));
    }
    Some((out, last_of))
}

fn lower_reply(blocks: &[ContentBlock], dialect: &str, out: &mut Vec<Message>) {
    let answered: HashSet<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::HostedResult { call_id, raw, .. } if raw.dialect != dialect => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    let mut called: HashSet<&str> = HashSet::new();
    let mut segment: Vec<ContentBlock> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::CitedText { text, citations } if citations.dialect != dialect => {
                segment.push(ContentBlock::Text { text: text.clone() });
            }
            ContentBlock::HostedCall { id, name, input, raw } if raw.dialect != dialect => {
                if answered.contains(id.as_str()) {
                    called.insert(id);
                    segment.push(ContentBlock::ToolUse { id: id.clone(), name: name.clone(), input: input.clone(), signature: None });
                } else {
                    tracing::debug!(call = %id, tool = %name, "leaving out a hosted call with no result in its reply");
                }
            }
            ContentBlock::HostedResult { call_id, name, content, is_error, raw } if raw.dialect != dialect => {
                if !called.contains(call_id.as_str()) {
                    tracing::warn!(call = %call_id, tool = %name, "leaving out a hosted result with no call before it");
                    continue;
                }
                out.extend(Message::assistant_reply(std::mem::take(&mut segment)));
                out.push(Message::tool_results(vec![ContentBlock::ToolResult {
                    tool_use_id: call_id.clone(),
                    content: content.clone(),
                    is_error: *is_error,
                }]));
            }
            other => segment.push(other.clone()),
        }
    }
    out.extend(Message::assistant_reply(segment));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::stream::CacheTtl;
    use crate::llm::{ANTHROPIC_DIALECT, ProviderRaw};
    use serde_json::json;

    fn raw(block: serde_json::Value) -> ProviderRaw {
        ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block }
    }

    fn call(id: &str) -> ContentBlock {
        ContentBlock::HostedCall {
            id: id.into(),
            name: "web_search".into(),
            input: json!({ "query": "rust" }),
            raw: raw(json!({ "type": "server_tool_use", "id": id })),
        }
    }

    fn result(id: &str) -> ContentBlock {
        ContentBlock::HostedResult {
            call_id: id.into(),
            name: "web_search".into(),
            content: "Rust <https://rust-lang.org>".into(),
            is_error: false,
            raw: raw(json!({ "type": "web_search_tool_result", "tool_use_id": id })),
        }
    }

    fn reply(blocks: Vec<ContentBlock>) -> Message {
        Message { role: Role::Assistant, content: MessageContent::Blocks(blocks), turn_scoped: false }
    }

    fn shape(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|m| {
                let blocks = match &m.content {
                    MessageContent::Text(t) => vec![format!("text:{t}")],
                    MessageContent::Blocks(bs) => bs
                        .iter()
                        .map(|b| match b {
                            ContentBlock::Text { text } => format!("text:{text}"),
                            ContentBlock::ToolUse { id, .. } => format!("call:{id}"),
                            ContentBlock::ToolResult { tool_use_id, content, .. } => format!("result:{tool_use_id}:{content}"),
                            ContentBlock::Reasoning { text, .. } => format!("reasoning:{text}"),
                            other => format!("{other:?}"),
                        })
                        .collect(),
                };
                format!("{:?}[{}]", m.role, blocks.join(","))
            })
            .collect()
    }

    /// The dialect that wrote the blocks keeps them: nothing to lower.
    #[test]
    fn its_own_dialect_keeps_the_reply() {
        let messages = vec![Message::user("find it"), reply(vec![call("s1"), result("s1")])];
        assert!(lower_foreign_hosted(&BuildOpts::new("m", 1), &messages, ANTHROPIC_DIALECT).is_none());
    }

    /// Another dialect reads text, call, result, cited text as a call, its
    /// answer, and the rest of the reply, in order.
    ///
    /// Falsified by a hosted block left in place, a result outside a user
    /// message, cited text that keeps its citations, or a reordered reply.
    #[test]
    fn another_dialect_reads_a_call_and_its_answer() {
        let cited = ContentBlock::CitedText { text: "It is a language.".into(), citations: raw(json!([{ "url": "u" }])) };
        let messages = vec![
            Message::user("find it"),
            reply(vec![
                ContentBlock::Reasoning { text: "plan".into(), signature: Some("sig".into()) },
                ContentBlock::Text { text: "Searching.".into() },
                call("s1"),
                result("s1"),
                cited,
            ]),
            Message::user("thanks"),
        ];
        let (_, lowered) = lower_foreign_hosted(&BuildOpts::new("m", 1), &messages, "deepseek").expect("lowered");
        assert_eq!(shape(&lowered), [
            "User[text:find it]",
            "Assistant[reasoning:plan,text:Searching.,call:s1]",
            "User[result:s1:Rust <https://rust-lang.org>]",
            "Assistant[text:It is a language.]",
            "User[text:thanks]",
        ]);
    }

    /// A call the reply left open (a paused reply) is left out, and a reply
    /// with nothing else to stand on goes with it.
    #[test]
    fn an_open_call_is_left_out() {
        let messages = vec![Message::user("find it"), reply(vec![ContentBlock::Text { text: "Searching.".into() }, call("s1")])];
        let (_, lowered) = lower_foreign_hosted(&BuildOpts::new("m", 1), &messages, "deepseek").expect("lowered");
        assert_eq!(shape(&lowered), ["User[text:find it]", "Assistant[text:Searching.]"]);
    }

    /// DeepSeek takes a Claude search reply as an ordinary call and its
    /// answer, with thinking on (its V4 reasoning echo applies to the new
    /// tool-call turn) and no `web_search` tool offered, and answers from
    /// the result.
    #[tokio::test]
    #[ignore = "live: needs KJ_LIVE_DEEPSEEK_KEY_FILE"]
    async fn live_deepseek_reads_a_claude_search() {
        let Some(path) = std::env::var_os("KJ_LIVE_DEEPSEEK_KEY_FILE").filter(|p| !p.is_empty()) else {
            eprintln!("skipped: KJ_LIVE_DEEPSEEK_KEY_FILE is not set");
            return;
        };
        let key = std::fs::read_to_string(&path).expect("the key file reads").trim().to_string();
        let model = std::env::var("KJ_LIVE_DEEPSEEK_MODEL").ok().filter(|m| !m.is_empty()).unwrap_or_else(|| "deepseek-flash".into());
        let provider = crate::llm::Provider::DeepSeek(
            crate::llm::deepseek::Client::new(key).with_request_timeout(std::time::Duration::from_secs(120)),
        );
        let messages = vec![
            Message::user("What is the latest stable Rust release?"),
            reply(vec![
                ContentBlock::Text { text: "Searching.".into() },
                call("srvtoolu_1"),
                ContentBlock::HostedResult {
                    call_id: "srvtoolu_1".into(),
                    name: "web_search".into(),
                    content: "Announcing Rust 1.99.0 <https://blog.rust-lang.org/2026/11/27/Rust-1.99.0/> (5 days ago)".into(),
                    is_error: false,
                    raw: raw(json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1" })),
                },
                ContentBlock::CitedText { text: "Rust 1.99.0 is the latest stable release.".into(), citations: raw(json!([])) },
            ]),
            Message::user("Reply with only that version number."),
        ];
        let reply = provider
            .prompt_messages(BuildOpts::new(&model, 1024).with_effort("high"), messages)
            .await
            .unwrap_or_else(|e| panic!("DeepSeek refused the lowered history: {e:?}"));
        println!("{reply:?}");
        assert!(reply.text.contains("1.99"), "{reply:?}");
    }

    /// A message-index breakpoint moves to the last message its original
    /// became, so it caches the same history.
    #[test]
    fn breakpoints_follow_the_split() {
        let messages = vec![
            Message::user("find it"),
            reply(vec![call("s1"), result("s1"), ContentBlock::Text { text: "Found.".into() }]),
            Message::user("thanks"),
        ];
        let mut opts = BuildOpts::new("m", 1);
        opts.cache_breakpoints = vec![
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(1, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(2, CacheTtl::Extended),
        ];
        let (opts, lowered) = lower_foreign_hosted(&opts, &messages, "deepseek").expect("lowered");
        assert_eq!(lowered.len(), 5);
        assert_eq!(opts.cache_breakpoints, [
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(3, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(4, CacheTtl::Extended),
        ]);
    }
}
