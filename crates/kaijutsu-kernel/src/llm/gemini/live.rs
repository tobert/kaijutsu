//! `#[ignore]` live test for Gemini search grounding. Set
//! `KJ_LIVE_GEMINI_KEY_FILE` (model `KJ_LIVE_GEMINI_MODEL`, default
//! `gemini-3.5-flash`).

use super::Client;
use crate::llm::live_support::{fold_event, key_from, model_from};
use crate::llm::stream::{BuildOpts, HostedToolSpec, UsageExtra};
use crate::llm::{ContentBlock, Message, ToolDefinition};

async fn collect(client: &Client, opts: BuildOpts, messages: Vec<Message>) -> (Vec<ContentBlock>, Option<String>, Option<UsageExtra>) {
    let mut stream = client.stream(opts, messages).await.expect("the stream opens");
    let mut content = Vec::new();
    while let Some(event) = stream.next_event().await {
        if let Some((stop, extra)) = fold_event(&mut content, event) {
            return (content, stop, extra);
        }
    }
    panic!("the stream ended without Done: {content:?}");
}

/// A grounded search beside a function tool, as a context offers both:
/// the reply decodes into signed tool parts, cited text, and billed
/// queries, and the next request replays the parts and is answered.
#[tokio::test]
#[ignore = "live: needs KJ_LIVE_GEMINI_KEY_FILE; bills one grounded prompt"]
async fn live_gemini_google_search_replays() {
    let Some(key) = key_from("KJ_LIVE_GEMINI_KEY_FILE") else { return };
    let client = Client::new("gemini", key).expect("a client").with_request_timeout(std::time::Duration::from_secs(120));
    let opts = || {
        let mut opts = BuildOpts::new(model_from("KJ_LIVE_GEMINI_MODEL", "gemini-3.5-flash"), 4096);
        opts.tools = vec![ToolDefinition {
            name: "shell".into(),
            description: "Run a shell command".into(),
            input_schema: serde_json::json!({ "type": "object", "properties": { "cmd": { "type": "string" } }, "required": ["cmd"] }),
        }];
        opts.hosted = vec![HostedToolSpec {
            name: "web_search".into(),
            wire_type: "google_search".into(),
            max_uses: None,
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
        }];
        opts
    };
    let ask = Message::user("Search the web once for the latest stable Rust release and answer in one sentence. Do not run any shell command.");
    let (content, stop, extra) = collect(&client, opts(), vec![ask.clone()]).await;
    assert_eq!(stop.as_deref(), Some("end_turn"), "{content:?}");
    assert!(content.iter().any(|b| matches!(b, ContentBlock::HostedCall { name, .. } if name == "web_search")), "{content:?}");
    assert!(content.iter().any(|b| matches!(b, ContentBlock::HostedResult { is_error: false, .. })), "{content:?}");
    assert!(content.iter().any(|b| matches!(b, ContentBlock::CitedText { .. })), "{content:?}");
    let uses = extra.as_ref().map(|e| e.hosted_tool_uses().iter().map(|(t, n)| (t.to_string(), *n)).collect::<Vec<_>>()).unwrap_or_default();
    assert!(matches!(uses.as_slice(), [(tool, n)] if tool == "web_search" && *n >= 1), "{extra:?}");

    let reply = Message::assistant_reply(content).expect("the reply stands");
    let (second, stop, _) = collect(&client, opts(), vec![ask, reply, Message::user("Thanks. In which month was that release?")]).await;
    assert_eq!(stop.as_deref(), Some("end_turn"), "{second:?}");
}
