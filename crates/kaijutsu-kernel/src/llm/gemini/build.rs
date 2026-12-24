//! Translate kaijutsu [`Message`] / [`ContentBlock`] into Gemini's
//! [`GenerateContentRequest`].

use std::collections::HashMap;

use serde_json::json;

use super::models::resolve_thinking;
use super::types::{
    Content, FunctionCall, FunctionDeclaration, FunctionResponse, GenerateContentRequest,
    GenerationConfig, InlineData, Part, Tool,
};
use crate::llm::stream::BuildOpts;
use crate::llm::{ContentBlock, LlmResult, Message, MessageContent, Role};

/// Prefix on `BlockSnapshot.signature` / `ContentBlock::*.signature` for
/// opaque `thoughtSignature` tokens produced by Gemini. Prevents cross-provider
/// signature confusion (e.g. Anthropic's `claude/build.rs` drops any
/// signature containing `:`).
pub const GEMINI_SIG_PREFIX: &str = "gemini:";

/// Base64 media in one request. Gemini refuses a request over 20 MB in all;
/// the rest is room for text and tools.
const MAX_INLINE_MEDIA: usize = 16_000_000;

fn own_signature(signature: Option<&str>) -> Option<String> {
    signature
        .and_then(|s| s.strip_prefix(GEMINI_SIG_PREFIX))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Build a native Gemini `GenerateContentRequest` from `opts` and `messages`.
pub fn build_request(opts: &BuildOpts, messages: &[Message]) -> LlmResult<GenerateContentRequest> {
    // Hosted content another dialect wrote arrives as ordinary tool calls
    // (docs/hosted-tools.md); nothing below sees a hosted block.
    let lowered = crate::llm::hosted::lower_foreign_hosted(opts, messages, crate::llm::GEMINI_DIALECT);
    let (opts, messages) = lowered.as_ref().map_or((opts, messages), |(opts, messages)| (opts, messages.as_slice()));
    crate::llm::openai::build::warn_response_shape_dropped(opts, "gemini");
    for msg in messages {
        let MessageContent::Blocks(blocks) = &msg.content else { continue };
        for block in blocks {
            if let ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } = block
                && let Err(error) = serde_json::from_value::<Part>(raw.block.clone())
            {
                return Err(crate::llm::LlmError::InvalidRequest(format!(
                    "a recorded Gemini tool part does not parse ({error}), and leaving it out would change the history its signatures bind"
                )));
            }
        }
    }
    if !opts.cache_breakpoints.is_empty() {
        tracing::debug!(
            count = opts.cache_breakpoints.len(),
            "gemini backend ignores explicit cache_breakpoints"
        );
    }

    let system_instruction = opts
        .system
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(Content::system_instruction);

    let messages = crate::llm::media_fit::fit_newest(messages, usize::MAX, MAX_INLINE_MEDIA, crate::llm::gemini_supports_inline_media);
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut contents: Vec<Content> = Vec::with_capacity(messages.len());

    for msg in messages.iter() {
        let (role, parts) = match msg.role {
            Role::User | Role::System => ("user", translate_user_or_system(&msg.content, &tool_names)),
            Role::Assistant => ("model", translate_assistant(&msg.content, &mut tool_names)),
        };
        if parts.is_empty() {
            continue;
        }
        // Coalesce adjacent same-role turns (e.g., mid-conversation System + User)
        // so `contents` alternates cleanly between `user` and `model`.
        if let Some(last) = contents.last_mut()
            && last.role.as_deref() == Some(role)
        {
            last.parts.extend(parts);
        } else {
            contents.push(Content { role: Some(role.to_string()), parts });
        }
    }

    let mut tools: Vec<Tool> = Vec::new();
    if !opts.tools.is_empty() {
        tools.push(Tool {
            function_declarations: opts
                .tools
                .iter()
                .map(|t| FunctionDeclaration {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters_json_schema: Some(t.input_schema.clone()),
                })
                .collect(),
            google_search: None,
        });
    }
    for tool in &opts.hosted {
        match tool.wire_type.as_str() {
            "google_search" => tools.push(Tool { function_declarations: Vec::new(), google_search: Some(serde_json::json!({})) }),
            other => {
                return Err(crate::llm::LlmError::InvalidRequest(format!(
                    "gemini runs no hosted tool of type {other}; the context's model slot names one its backend does not run"
                )));
            }
        }
    }
    let tool_config = (!opts.hosted.is_empty()).then(|| serde_json::json!({ "includeServerSideToolInvocations": true }));
    let tools = (!tools.is_empty()).then_some(tools);

    let thinking_config = resolve_thinking(opts)?;
    let generation_config = Some(GenerationConfig {
        max_output_tokens: Some(opts.required_max_tokens()?),
        temperature: opts.temperature,
        top_p: opts.top_p,
        thinking_config,
    });

    Ok(GenerateContentRequest {
        system_instruction,
        contents,
        tools,
        tool_config,
        generation_config,
        labels: crate::llm::session::key(opts).map(|context| [("kaijutsu_context".to_string(), context)].into()),
    })
}

fn translate_user_or_system(
    content: &MessageContent,
    tool_names: &HashMap<String, String>,
) -> Vec<Part> {
    match content {
        MessageContent::Text(text) => {
            if text.is_empty() { Vec::new() } else { vec![Part::text(text)] }
        }
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|b| build_user_block(b, tool_names))
            .collect(),
    }
}

fn build_user_block(
    block: &ContentBlock,
    tool_names: &HashMap<String, String>,
) -> Option<Part> {
    match block {
        ContentBlock::Text { text } if text.is_empty() => None,
        ContentBlock::Text { text } => Some(Part::text(text)),
        ContentBlock::ToolResult { tool_use_id, content, is_error } => {
            let name = match tool_names.get(tool_use_id) {
                Some(n) => n.clone(),
                None => {
                    tracing::warn!(
                        tool_use_id = %tool_use_id,
                        "ToolResult has no matching ToolUse in conversation; using fallback tool name"
                    );
                    "unknown_tool".to_string()
                }
            };
            let response = if *is_error {
                json!({ "error": content })
            } else {
                json!({ "result": content })
            };
            Some(Part {
                function_response: Some(FunctionResponse {
                    id: Some(tool_use_id.clone()),
                    name,
                    response,
                }),
                ..Default::default()
            })
        }
        // Gemini reads images, waveform audio, and video inline via inlineData.
        // Symbolic MIDI (`audio/midi`) is excluded so Gemini never receives an
        // unsupported `inlineData` MIME and instead sees the standard marker.
        ContentBlock::Media { hash, media_type, data_base64 } => {
            match crate::llm::media_or_marker(
                hash,
                media_type,
                data_base64.as_deref(),
                crate::llm::gemini_supports_inline_media,
                "image, waveform audio, and video only",
            ) {
                Ok(data) => Some(Part {
                    inline_data: Some(InlineData {
                        mime_type: crate::llm::gemini_wire_type(media_type).unwrap_or(media_type).to_string(),
                        data: data.to_string(),
                    }),
                    ..Default::default()
                }),
                Err(marker) => Some(Part::text(marker)),
            }
        }
        ContentBlock::ToolUse { .. } | ContentBlock::Reasoning { .. } => None,
        ContentBlock::CitedText { .. } | ContentBlock::HostedCall { .. } | ContentBlock::HostedResult { .. } | ContentBlock::Effort { .. } => None,
    }
}

fn translate_assistant(
    content: &MessageContent,
    tool_names: &mut HashMap<String, String>,
) -> Vec<Part> {
    match content {
        MessageContent::Text(text) => {
            if text.is_empty() { Vec::new() } else { vec![Part::text(text)] }
        }
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|b| build_assistant_block(b, tool_names))
            .collect(),
    }
}

fn build_assistant_block(
    block: &ContentBlock,
    tool_names: &mut HashMap<String, String>,
) -> Option<Part> {
    match block {
        ContentBlock::Reasoning { text, signature } => {
            let sig = own_signature(signature.as_deref())?;
            // An empty one is the signature Gemini sent after its text, on an
            // empty text part that was not a thought.
            if text.is_empty() {
                return Some(Part { text: Some(String::new()), thought_signature: Some(sig), ..Default::default() });
            }
            Some(Part::thought(text, Some(sig)))
        }
        ContentBlock::Text { text } | ContentBlock::CitedText { text, .. } if text.is_empty() => None,
        ContentBlock::Text { text } | ContentBlock::CitedText { text, .. } => Some(Part::text(text)),
        ContentBlock::ToolUse { id, name, input, signature } => {
            tool_names.insert(id.clone(), name.clone());
            Some(Part {
                function_call: Some(FunctionCall {
                    id: Some(id.clone()),
                    name: name.clone(),
                    args: input.clone(),
                }),
                thought_signature: own_signature(signature.as_deref()),
                ..Default::default()
            })
        }
        ContentBlock::ToolResult { .. } | ContentBlock::Media { .. } | ContentBlock::Effort { .. } => None,
        // Lowering left only this dialect's own: each part goes back as
        // written, with its signature.
        // `build_request` refused any that does not parse.
        ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } => serde_json::from_value::<Part>(raw.block.clone()).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolDefinition;

    /// Hosted search: the request offers `googleSearch` beside the function
    /// tools and includes server-side invocations; a reply this dialect
    /// wrote replays its signed tool parts as written, then its text; a
    /// reply Claude wrote reads as an ordinary call and response.
    ///
    /// Falsified by a missing tool or tool config, a part or signature
    /// changed or dropped, or a Claude block reaching the request.
    #[test]
    fn hosted_search_is_offered_replayed_and_lowered() {
        use crate::llm::{ProviderRaw, ANTHROPIC_DIALECT, GEMINI_DIALECT};
        let mut opts = BuildOpts::new("gemini-3.5-flash", 1024);
        opts.tools = vec![ToolDefinition { name: "ls".into(), description: "list".into(), input_schema: serde_json::json!({ "type": "object" }) }];
        opts.hosted = vec![crate::llm::stream::HostedToolSpec {
            name: "web_search".into(),
            wire_type: "google_search".into(),
            max_uses: None,
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
        }];
        let call_part = serde_json::json!({ "toolCall": { "toolType": "GOOGLE_SEARCH_WEB", "args": { "queries": ["rust"] }, "id": "call_1" }, "thoughtSignature": "cSig" });
        let response_part = serde_json::json!({ "toolResponse": { "toolType": "GOOGLE_SEARCH_WEB", "response": {}, "id": "call_1" }, "thoughtSignature": "rSig" });
        let own = Message::assistant_reply(vec![
            ContentBlock::HostedCall { id: "call_1".into(), name: "web_search".into(), input: serde_json::json!({ "queries": ["rust"] }),
                raw: ProviderRaw { dialect: GEMINI_DIALECT.into(), block: call_part.clone() } },
            ContentBlock::HostedResult { call_id: "call_1".into(), name: "web_search".into(), content: "searched: rust".into(), is_error: false,
                raw: ProviderRaw { dialect: GEMINI_DIALECT.into(), block: response_part.clone() } },
            ContentBlock::CitedText { text: "Rust 1.100".into(), citations: ProviderRaw { dialect: GEMINI_DIALECT.into(), block: serde_json::json!({}) } },
        ]).unwrap();
        let claude = Message::assistant_reply(vec![
            ContentBlock::HostedCall { id: "srvtoolu_1".into(), name: "web_search".into(), input: serde_json::json!({ "query": "q" }),
                raw: ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block: serde_json::json!({ "type": "server_tool_use" }) } },
            ContentBlock::HostedResult { call_id: "srvtoolu_1".into(), name: "web_search".into(), content: "A <https://a>".into(), is_error: false,
                raw: ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block: serde_json::json!({ "type": "web_search_tool_result" }) } },
            ContentBlock::Text { text: "done".into() },
        ]).unwrap();
        let req = build_request(&opts, &[Message::user("q"), own, Message::user("again"), claude, Message::user("more")]).unwrap();
        let body = serde_json::to_value(&req).unwrap();

        assert_eq!(body["tools"][1], serde_json::json!({ "googleSearch": {} }), "{body}");
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "ls");
        assert_eq!(body["toolConfig"], serde_json::json!({ "includeServerSideToolInvocations": true }));
        let model = &body["contents"][1];
        assert_eq!(model["role"], "model");
        assert_eq!(model["parts"][0], call_part, "{model}");
        assert_eq!(model["parts"][1], response_part, "{model}");
        assert_eq!(model["parts"][2]["text"], "Rust 1.100");
        let text = body.to_string();
        assert!(text.contains("srvtoolu_1") && text.contains("A <https://a>") && !text.contains("server_tool_use"), "{body}");
    }

    #[test]
    fn correlates_tool_result_name_and_preserves_thought_signature() {
        let mut opts = BuildOpts::new("gemini-3-pro", 4096);
        opts.system = Some("You are helpful.".into());
        opts.tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];

        let messages = vec![
            Message::user("Read Cargo.toml"),
            Message::with_reasoning_text_and_tool_uses(
                vec![("I should read it.".into(), Some("gemini:sig-think-1".into()))],
                None,
                vec![ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    input: json!({"path": "Cargo.toml"}),
                    signature: Some("gemini:sig-call-1".into()),
                }],
            ),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "[package]".into(),
                is_error: false,
            }]),
        ];

        let req = build_request(&opts, &messages).unwrap();
        assert_eq!(
            req.system_instruction.as_ref().unwrap().parts[0].text.as_deref(),
            Some("You are helpful.")
        );
        assert_eq!(req.contents.len(), 3);
        let model_parts = &req.contents[1].parts;
        assert_eq!(model_parts.len(), 2);
        assert_eq!(model_parts[0].thought, Some(true));
        assert_eq!(model_parts[0].thought_signature.as_deref(), Some("sig-think-1"));
        assert_eq!(model_parts[1].function_call.as_ref().unwrap().name, "read_file");
        assert_eq!(model_parts[1].thought_signature.as_deref(), Some("sig-call-1"));

        let resp = req.contents[2].parts[0].function_response.as_ref().unwrap();
        assert_eq!(resp.name, "read_file");
        assert_eq!(resp.id.as_deref(), Some("call_1"));
        assert_eq!(resp.response, json!({"result": "[package]"}));
    }

    /// An empty signed block after text is Gemini's trailing signature: it
    /// goes back as an empty text part carrying it, not as a thought.
    ///
    /// Falsified by the signature dropped, or the part marked `thought`.
    #[test]
    fn a_trailing_signature_replays_as_an_empty_signed_text_part() {
        let opts = BuildOpts::new("gemini-3-flash", 2048);
        let messages = vec![
            Message::user("hi"),
            Message::assistant_reply(vec![
                ContentBlock::Text { text: "Hello.".into() },
                ContentBlock::Reasoning { text: String::new(), signature: Some("gemini:tSig".into()) },
            ]).unwrap(),
        ];
        let req = build_request(&opts, &messages).unwrap();
        let parts = &req.contents[1].parts;
        let wire = serde_json::to_value(parts).unwrap();
        assert_eq!(wire, json!([{ "text": "Hello." }, { "text": "", "thoughtSignature": "tSig" }]), "{wire}");
    }

    #[test]
    fn drops_foreign_signatures_from_reasoning_and_tool_use() {
        let opts = BuildOpts::new("gemini-3-flash", 2048);
        let messages = vec![Message::with_reasoning_text_and_tool_uses(
            vec![("claude thought".into(), Some("anthropic-base64-sig".into()))],
            Some("calling tool".into()),
            vec![ContentBlock::ToolUse {
                id: "t1".into(),
                name: "ls".into(),
                input: json!({}),
                signature: Some("foreign-sig".into()),
            }],
        )];

        let req = build_request(&opts, &messages).unwrap();
        let parts = &req.contents[0].parts;
        // Foreign reasoning dropped; text + functionCall kept without foreign signature.
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].text.as_deref(), Some("calling tool"));
        assert!(parts[1].function_call.is_some());
        assert_eq!(parts[1].thought_signature, None);
    }

    #[test]
    fn folds_mid_conversation_system_into_user_turn() {
        let opts = BuildOpts::new("gemini-2.5-flash", 1024);
        let messages = vec![
            Message::system("kernel note"),
            Message::user("hello"),
        ];
        let req = build_request(&opts, &messages).unwrap();
        assert_eq!(req.contents.len(), 1);
        assert_eq!(req.contents[0].role.as_deref(), Some("user"));
        assert_eq!(req.contents[0].parts.len(), 2);
    }

    #[test]
    fn sends_image_audio_video_inline_and_marks_unsupported_media() {
        let opts = BuildOpts::new("gemini-2.5-flash", 1024);
        let messages = vec![Message {
            role: crate::llm::Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Media {
                    hash: "h_img".into(),
                    media_type: "image/png".into(),
                    data_base64: Some("QUJD".into()),
                },
                ContentBlock::Media {
                    hash: "h_aud".into(),
                    media_type: "audio/wav".into(),
                    data_base64: Some("REVG".into()),
                },
                ContentBlock::Media {
                    hash: "h_vid".into(),
                    media_type: "video/mp4".into(),
                    data_base64: Some("R0hJ".into()),
                },
                ContentBlock::Media {
                    hash: "h_mid".into(),
                    media_type: "audio/midi".into(),
                    data_base64: Some("TVRoZA==".into()),
                },
                ContentBlock::Media {
                    hash: "h_pdf".into(),
                    media_type: "application/pdf".into(),
                    data_base64: Some("SktM".into()),
                },
            ]),
            turn_scoped: false,
        }];
        let req = build_request(&opts, &messages).unwrap();
        let parts = &req.contents[0].parts;
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].inline_data.as_ref().unwrap().mime_type, "image/png");
        assert_eq!(parts[1].inline_data.as_ref().unwrap().mime_type, "audio/wav");
        assert_eq!(parts[2].inline_data.as_ref().unwrap().mime_type, "video/mp4");
        assert_eq!(crate::llm::gemini_wire_type("audio/mp4"), Some("audio/m4a"), "M4A under the name Gemini takes");
        for refused in ["image/avif", "image/gif", "audio/x-midi"] {
            assert_eq!(crate::llm::gemini_wire_type(refused), None);
        }
        assert!(parts[3].inline_data.is_none(), "audio/midi must emit marker, not inlineData");
        assert!(parts[3].text.as_deref().unwrap().contains("audio/midi"));
        assert!(parts[4].inline_data.is_none());
        assert!(parts[4].text.as_deref().unwrap().contains("image, waveform audio, and video only"));
    }
}
