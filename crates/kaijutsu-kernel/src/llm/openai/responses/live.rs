//! `#[ignore]` live tests for the Responses wire. A ChatGPT plan signs in
//! with OAuth; these send the same request body to the platform API with
//! `KJ_LIVE_OPENAI_KEY_FILE` (model `KJ_LIVE_OPENAI_MODEL`, default
//! `gpt-6-luna`) and decode it with the same state machine.

use serde_json::Value;

use super::build::build_request;
use super::stream::StateMachine;
use crate::llm::live_support::{fold_event, key_from, model_from};
use crate::llm::stream::{BuildOpts, HostedToolSpec, UsageExtra};
use crate::llm::{ContentBlock, Message};

const RESPONSES_URL: &str = "https://api.openai.com/v1/responses";

/// Send `body` and fold its stream into a reply.
async fn collect(key: &str, body: &Value) -> (Vec<ContentBlock>, Option<String>, Option<UsageExtra>) {
    let response = reqwest::Client::new()
        .post(RESPONSES_URL)
        .bearer_auth(key)
        .json(body)
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .expect("the request is sent");
    let status = response.status();
    let text = response.text().await.expect("the stream is read");
    assert!(status.is_success(), "{status}: {text}");
    let mut machine = StateMachine::new();
    let mut content = Vec::new();
    let mut events: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .flat_map(|event| machine.step(event))
        .collect();
    events.extend(machine.end_of_stream(None));
    for event in events {
        if let Some((stop, extra)) = fold_event(&mut content, event) {
            return (content, stop, extra);
        }
    }
    panic!("the stream ended without Done: {content:?}");
}

/// A web search reply decodes into a hosted call, its result, cited text,
/// and a billed count; the next request replays the `web_search_call` item
/// and the provider answers from it.
#[tokio::test]
#[ignore = "live: needs KJ_LIVE_OPENAI_KEY_FILE; bills one web search"]
async fn live_responses_web_search_replays() {
    let Some(key) = key_from("KJ_LIVE_OPENAI_KEY_FILE") else { return };
    let mut opts = BuildOpts::new(model_from("KJ_LIVE_OPENAI_MODEL", "gpt-6-luna"), 2048);
    opts.effort = Some("low".into());
    opts.hosted = vec![HostedToolSpec {
        name: "web_search".into(),
        wire_type: "web_search".into(),
        max_uses: None,
        allowed_domains: vec!["blog.rust-lang.org".into()],
        blocked_domains: Vec::new(),
    }];
    let ask = Message::user("Search the web once for the latest stable Rust release. Answer in one sentence with a citation.");
    let (content, stop, extra) = collect(&key, &build_request(&opts, std::slice::from_ref(&ask), "live")).await;
    assert_eq!(stop.as_deref(), Some("completed"), "{content:?}");
    assert!(content.iter().any(|b| matches!(b, ContentBlock::HostedCall { name, .. } if name == "web_search")), "{content:?}");
    assert!(content.iter().any(|b| matches!(b, ContentBlock::HostedResult { is_error: false, content, .. } if content.contains("blog.rust-lang.org"))), "{content:?}");
    assert!(content.iter().any(|b| matches!(b, ContentBlock::CitedText { .. })), "{content:?}");
    let uses = extra.as_ref().map(|e| e.hosted_tool_uses().into_iter().map(|(t, n)| (t.to_string(), n)).collect::<Vec<_>>());
    assert_eq!(uses, Some(vec![("web_search".to_string(), 1)]), "{extra:?}");

    let reply = Message::assistant_reply(content).expect("the reply stands");
    let messages = [ask, reply, Message::user("Thanks. In which month was that release?")];
    let body = build_request(&opts, &messages, "live");
    assert!(body["input"].as_array().unwrap().iter().any(|i| i["type"] == "web_search_call"), "the item is replayed: {body}");
    let (second, stop, _) = collect(&key, &body).await;
    assert_eq!(stop.as_deref(), Some("completed"), "{second:?}");
    assert!(second.iter().any(|b| matches!(b, ContentBlock::Text { text } | ContentBlock::CitedText { text, .. } if !text.trim().is_empty())), "{second:?}");
}

/// The model counts the tones in a generated clip, so the audio reached it.
#[tokio::test]
#[ignore = "live: needs KJ_LIVE_OPENAI_KEY_FILE; bills a few seconds of audio"]
async fn live_responses_hears_a_clip() {
    let Some(key) = key_from("KJ_LIVE_OPENAI_KEY_FILE") else { return };
    let clip = super::audio::tests::tones(3);
    let mut history = vec![super::audio::tests::clip("clip", "audio/wav", &clip)];
    history.push(Message::user("How many separate tones are in the clip? Answer with one digit."));
    let mut opts = BuildOpts::new(model_from("KJ_LIVE_OPENAI_AUDIO_MODEL", "gpt-6.3-astra"), 2048);
    opts.effort = Some("low".into());
    let (content, _, _) = collect(&key, &build_request(&opts, &history, "live")).await;
    let text = format!("{content:?}");
    assert!(text.contains('3'), "{text}");
}
