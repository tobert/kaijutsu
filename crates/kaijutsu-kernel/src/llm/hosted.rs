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

/// A hosted tool a backend kind runs, the versioned wire types it takes,
/// and which of a [`HostedToolSpec`]'s options its provider honors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostedOffer {
    pub name: &'static str,
    pub wire_types: &'static [&'static str],
    pub max_uses: bool,
    pub allowed_domains: bool,
    pub blocked_domains: bool,
}

impl HostedOffer {
    const fn every_option(name: &'static str, wire_types: &'static [&'static str]) -> Self {
        Self { name, wire_types, max_uses: true, allowed_domains: true, blocked_domains: true }
    }
}

/// The hosted tools a backend kind runs, in the wire types whose reply
/// blocks the decoder records. `web_search_20260209` filters results with
/// code execution, whose blocks the decoder refuses, so it waits for a live
/// capture (docs/hosted-tools.md, "Open"). Responses filters by allowed
/// domain only and caps calls per response, not per tool; Gemini grounding
/// takes no options.
pub fn offers(kind: BackendKind) -> &'static [HostedOffer] {
    match kind {
        BackendKind::Anthropic => {
            const ANTHROPIC: &[HostedOffer] = &[
                HostedOffer::every_option("web_search", &["web_search_20250305"]),
                HostedOffer::every_option("web_fetch", &["web_fetch_20250910"]),
            ];
            ANTHROPIC
        }
        BackendKind::ChatGpt | BackendKind::OpenAiResponses => &[HostedOffer {
            name: "web_search",
            wire_types: &["web_search"],
            max_uses: false,
            allowed_domains: true,
            blocked_domains: false,
        }],
        BackendKind::Gemini => &[HostedOffer {
            name: "web_search",
            wire_types: &["google_search"],
            max_uses: false,
            allowed_domains: false,
            blocked_domains: false,
        }],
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
    for (option, set, taken) in [
        ("max_uses", tool.max_uses.is_some(), offer.max_uses),
        ("allowed domains", !tool.allowed_domains.is_empty(), offer.allowed_domains),
        ("blocked domains", !tool.blocked_domains.is_empty(), offer.blocked_domains),
    ] {
        if set && !taken {
            return Err(format!("backend {backend} ({}) runs {} without {option}; leave it unset", kind.as_str(), tool.name));
        }
    }
    Ok(())
}

/// Whether `block` is hosted content another dialect than `dialect` wrote.
fn is_foreign(block: &ContentBlock, dialect: &str) -> bool {
    match block {
        ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } => raw.dialect != dialect,
        ContentBlock::CitedText { citations, .. } => citations.dialect != dialect,
        ContentBlock::Effort { .. } => dialect != super::RESPONSES_DIALECT,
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
    if let Some(len) = opts.history_len {
        // A single hosted reply can expand into several messages or disappear.
        opts.history_len = Some(match len {
            0 => 0,
            n if n > last_of.len() => {
                tracing::warn!(history_len = n, messages = last_of.len(), "turn boundary exceeds history, withholding reasoning");
                out.len()
            }
            n => last_of[n - 1].map_or(0, |last| last + 1),
        });
    }
    opts.cache_breakpoints.retain_mut(|target| {
        let CacheTarget::MessageIndex(index, _) = target else { return true };
        match last_of.get(*index) {
            Some(Some(last)) => *index = *last,
            Some(None) => {
                tracing::warn!(index = *index, "a cache breakpoint's message lowered to nothing, with nothing before it; dropped");
                return false;
            }
            None => {}
        }
        true
    });
    Some((opts, out))
}

/// Refuse hosted blocks still in `messages` after lowering, for a builder
/// that cannot send them: one in a user message, which lowering leaves
/// alone, or one the builder's own dialect claims. A builder that read them
/// as nothing would drop them silently.
pub fn refuse_unlowered(messages: &[Message], builder: &str) -> Result<(), crate::LlmError> {
    for (index, message) in messages.iter().enumerate() {
        let MessageContent::Blocks(blocks) = &message.content else { continue };
        if let Some(block) = blocks.iter().find(|b| matches!(b, ContentBlock::HostedCall { .. } | ContentBlock::HostedResult { .. })) {
            let (kind, dialect) = match block {
                ContentBlock::HostedCall { raw, .. } => ("call", &raw.dialect),
                ContentBlock::HostedResult { raw, .. } => ("result", &raw.dialect),
                _ => unreachable!(),
            };
            return Err(crate::LlmError::InvalidRequest(format!(
                "{builder}: message {index} ({:?}) holds a hosted {kind} ({dialect} dialect) it cannot send; \
                 hosted blocks belong inside an assistant reply",
                message.role
            )));
        }
    }
    Ok(())
}

/// [`lower_foreign_hosted`] for a builder that places no cache breakpoints.
pub fn lower_foreign_hosted_messages(messages: &[Message], dialect: &str) -> Option<Vec<Message>> {
    lower_messages(messages, dialect).map(|(out, _)| out)
}

/// The lowered messages and, for each original, the index of the last
/// message it became (`None` when it and everything before it became none).
fn lower_messages(messages: &[Message], dialect: &str) -> Option<(Vec<Message>, Vec<Option<usize>>)> {
    let foreign = |message: &Message| {
        matches!(&message.content, MessageContent::Blocks(blocks) if blocks.iter().any(|b| is_foreign(b, dialect)))
    };
    if !messages.iter().any(foreign) {
        return None;
    }
    let mut out: Vec<Message> = Vec::with_capacity(messages.len() + 2);
    let mut last_of: Vec<Option<usize>> = Vec::with_capacity(messages.len());
    for message in messages {
        match (&message.content, message.role) {
            (MessageContent::Blocks(blocks), Role::Assistant) if foreign(message) => lower_reply(blocks, dialect, &mut out),
            // An effort change is a message of its own.
            (MessageContent::Blocks(blocks), Role::User)
                if foreign(message) && matches!(blocks[..], [ContentBlock::Effort { .. }]) => {}
            _ => out.push(message.clone()),
        }
        last_of.push(out.len().checked_sub(1));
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

    fn spec(name: &str, wire_type: &str) -> HostedToolSpec {
        HostedToolSpec { name: name.into(), wire_type: wire_type.into(), max_uses: None, allowed_domains: Vec::new(), blocked_domains: Vec::new() }
    }

    /// Each backend kind runs its own wire type of `web_search`, and an
    /// option its provider does not take is refused by name.
    ///
    /// Falsified by a kind running another's wire type, or a `max_uses` or
    /// blocked domain list accepted where the provider has none.
    #[test]
    fn each_kind_runs_its_own_search_with_the_options_it_takes() {
        assert!(check_offer(BackendKind::Anthropic, "a", &spec("web_search", "web_search_20250305")).is_ok());
        assert!(check_offer(BackendKind::Gemini, "g", &spec("web_search", "google_search")).is_ok());
        assert!(check_offer(BackendKind::DeepSeek, "d", &spec("web_search", "web_search")).is_err());

        let mut anthropic = spec("web_search", "web_search_20250305");
        anthropic.max_uses = Some(2);
        anthropic.blocked_domains = vec!["example.com".into()];
        assert!(check_offer(BackendKind::Anthropic, "a", &anthropic).is_ok());

        for kind in [BackendKind::ChatGpt, BackendKind::OpenAiResponses] {
            assert!(check_offer(kind, "responses", &spec("web_search", "web_search_20250305")).is_err());
            let mut responses = spec("web_search", "web_search");
            assert!(check_offer(kind, "responses", &responses).is_ok());
            responses.allowed_domains = vec!["docs.example".into()];
            assert!(check_offer(kind, "responses", &responses).is_ok());
            responses.max_uses = Some(2);
            let refused = check_offer(kind, "responses", &responses).unwrap_err();
            assert!(refused.contains("max_uses"), "{refused}");
            let mut blocked = spec("web_search", "web_search");
            blocked.blocked_domains = vec!["blocked.example".into()];
            assert!(check_offer(kind, "responses", &blocked).unwrap_err().contains("blocked"));
        }
        let mut gemini = spec("web_search", "google_search");
        gemini.allowed_domains = vec!["rust-lang.org".into()];
        assert!(check_offer(BackendKind::Gemini, "g", &gemini).unwrap_err().contains("allowed"));
    }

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
        opts.history_len = Some(2);
        opts.cache_breakpoints = vec![
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(1, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(2, CacheTtl::Extended),
        ];
        let (opts, lowered) = lower_foreign_hosted(&opts, &messages, "deepseek").expect("lowered");
        assert_eq!(lowered.len(), 5);
        assert_eq!(opts.history_len, Some(4));
        assert_eq!(opts.cache_breakpoints, [
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(3, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(4, CacheTtl::Extended),
        ]);
    }

    /// A breakpoint on a first message that lowered to nothing (a paused
    /// reply's open call) has nothing to cache and is dropped, not moved
    /// onto the next message.
    ///
    /// Falsified by the breakpoint landing on message 0, which is another.
    #[test]
    fn a_breakpoint_on_a_message_that_vanished_is_dropped() {
        let messages = vec![reply(vec![call("s1")]), Message::user("go on")];
        let mut opts = BuildOpts::new("m", 1);
        opts.history_len = Some(1);
        opts.cache_breakpoints = vec![CacheTarget::MessageIndex(0, CacheTtl::Ephemeral), CacheTarget::MessageIndex(1, CacheTtl::Ephemeral)];
        let (opts, lowered) = lower_foreign_hosted(&opts, &messages, "deepseek").expect("lowered");
        assert_eq!(lowered.len(), 1, "{lowered:?}");
        assert_eq!(opts.history_len, Some(0));
        assert_eq!(opts.cache_breakpoints, [CacheTarget::MessageIndex(0, CacheTtl::Ephemeral)]);
    }
}
