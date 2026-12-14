//! Native Claude Code, Codex, and Antigravity hook protocol adapters.
//!
//! Source hooks carry the hosting conversation in `session_id` (or
//! `conversationId` for Antigravity). Keep that separate from
//! `agent_id`/`subagent_id`, which identify a principal inside the hosting
//! session and become [`HookEvent::principal_id`].

use serde_json::{Map, Value};

use crate::hook_types::{FileInfo, HookEvent, HookResponse, ToolInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookSource {
    Claude,
    Codex,
    Antigravity,
}

impl HookSource {
    pub fn adapt(self, native: Value) -> Option<HookEvent> {
        let object = native.as_object()?;
        if self == Self::Antigravity {
            return adapt_antigravity(object);
        }
        let event = map_event(self, string(object, "hook_event_name")?)?;
        let tool = string(object, "tool_name").map(|name| ToolInfo {
            name: name.to_string(),
            input: object.get("tool_input").cloned().unwrap_or(Value::Null),
            output: value_as_text(object.get("tool_response").or_else(|| object.get("tool_output"))),
            error: owned_string(object, "error"),
            duration_ms: object.get("duration_ms").and_then(Value::as_u64),
        });

        Some(HookEvent {
            event: event.to_string(),
            source: match self {
                Self::Claude => "claude-code",
                Self::Codex => "codex",
                Self::Antigravity => "antigravity",
            }
            .to_string(),
            session_id: owned_string(object, "session_id"),
            timestamp: if self == Self::Codex { owned_string(object, "timestamp") } else { None },
            cwd: owned_string(object, "cwd"),
            model: owned_string(object, "model"),
            transcript_path: owned_string(object, "transcript_path"),
            tool,
            file: if self == Self::Codex {
                object.get("file").and_then(|v| serde_json::from_value::<FileInfo>(v.clone()).ok())
            } else { None },
            prompt: owned_string(object, "prompt"),
            // Stop and SubagentStop carry the reply as `last_assistant_message`.
            response: owned_string(object, "last_assistant_message").or_else(|| owned_string(object, "response")),
            reason: owned_string(object, "reason"),
            principal_id: match self {
                Self::Claude => owned_string(object, "agent_id"),
                Self::Codex => owned_string(object, "agent_id")
                    .or_else(|| owned_string(object, "subagent_id"))
                    .or_else(|| owned_string(object, "principal_id")),
                Self::Antigravity => None,
            },
            agent_type: match self {
                Self::Claude => owned_string(object, "agent_type"),
                Self::Codex => owned_string(object, "agent_type")
                    .or_else(|| owned_string(object, "subagent_type")),
                Self::Antigravity => None,
            },
            trigger: if self == Self::Codex { owned_string(object, "trigger") } else { None },
        })
    }

    /// The source a normalized [`HookEvent::source`] names.
    pub fn from_event_source(source: &str) -> Option<Self> {
        match source {
            "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }

    /// Whether [`Self::response`] can hand a reply's context to the model on
    /// the normalized `event`. Drift is taken only where it can be delivered.
    pub fn carries_context(self, event: &str) -> bool {
        match self {
            Self::Antigravity => antigravity_accepts_context(event),
            Self::Claude | Self::Codex => matches!(
                event,
                "tool.before" | "tool.after" | "tool.error" | "prompt.submit" | "session.start"
            ),
        }
    }

    /// The native stdout for `response`, or `None` to print nothing.
    ///
    /// Context goes only to events that feed it to the model beside work
    /// already in flight. On `Stop` and `SubagentStop` the host treats
    /// `additionalContext` as feedback and keeps the turn going, so a mirror
    /// error there starts another turn whose own end fires the hook again.
    pub fn response(self, native_event: &str, response: &HookResponse) -> Option<String> {
        if self == Self::Antigravity {
            if !antigravity_accepts_context(antigravity_event(native_event)?) {
                return None;
            }
            // Antigravity parses hook stdout strictly with protojson: unknown
            // keys like `additionalContext` fail open and drop the injection.
            return response.context.as_ref().and_then(|context| {
                serde_json::to_string(&serde_json::json!({
                    "injectSteps": [{
                        "systemMessage": {
                            "systemMessage": context,
                        }
                    }],
                }))
                .ok()
            });
        }
        if !matches!(
            native_event,
            "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "UserPromptSubmit" | "SessionStart"
        ) {
            return None;
        }
        response.context.as_ref().and_then(|context| serde_json::to_string(&serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": native_event,
                "additionalContext": context,
            }
        })).ok())
    }
}

/// Use the same name for normalizing a request and formatting its reply.
pub fn antigravity_event_name(object: &Map<String, Value>) -> Option<&str> {
    string(object, "hookEventName")
        .or_else(|| string(object, "hook_event_name"))
        .or_else(|| string(object, "event"))
}

pub(crate) fn antigravity_accepts_context(event: &str) -> bool {
    matches!(event, "prompt.submit" | "session.start")
}

fn antigravity_event(raw_event: &str) -> Option<&'static str> {
    Some(match raw_event {
        "SessionStart" => "session.start",
        "SessionEnd" => "session.end",
        "PreToolUse" => "tool.before",
        "PostToolUse" => "tool.after",
        "PostToolUseFailure" => "tool.error",
        "PreInvocation" => "prompt.submit",
        "PostInvocation" | "Stop" => "agent.stop",
        _ => return None,
    })
}

fn adapt_antigravity(object: &Map<String, Value>) -> Option<HookEvent> {
    let event = antigravity_event(antigravity_event_name(object)?)?;
    let cwd = owned_non_empty(object, "cwd").or_else(|| {
        object
            .get("workspacePaths")
            .and_then(Value::as_array)
            .and_then(|paths| paths.iter().find_map(|p| p.as_str().filter(|s| !s.is_empty())))
            .map(String::from)
    });

    let tool_call = object.get("toolCall").and_then(Value::as_object);
    let tool = tool_call
        .and_then(|tc| non_empty_string(tc, "name"))
        .or_else(|| non_empty_string(object, "toolName"))
        .or_else(|| non_empty_string(object, "tool_name"))
        .map(|name| ToolInfo {
            name: name.to_string(),
            input: tool_call
                .and_then(|tc| tc.get("args"))
                .filter(|v| !v.is_null())
                .or_else(|| object.get("toolInput").filter(|v| !v.is_null()))
                .or_else(|| object.get("tool_input"))
                .cloned()
                .unwrap_or(Value::Null),
            output: value_as_text(
                object
                    .get("toolOutput")
                    .or_else(|| object.get("toolResponse"))
                    .or_else(|| object.get("tool_output"))
                    .or_else(|| object.get("tool_response")),
            ),
            error: owned_non_empty(object, "error"),
            duration_ms: u64_field(object, "durationMs")
                .or_else(|| u64_field(object, "duration_ms")),
        });

    // PreInvocation fires before every model call in a turn (invocationNum 0, 1, ...),
    // and lastUserInput is part of the common payload on every hook. Mirror the user
    // prompt only at turn start so follow-up calls still deliver drift without duplicating it.
    let is_followup_invocation = u64_field(object, "invocationNum").is_some_and(|n| n > 0);
    let prompt = if event == "prompt.submit" {
        if is_followup_invocation {
            None
        } else {
            owned_non_empty(object, "prompt")
                .or_else(|| owned_non_empty(object, "lastUserInput"))
        }
    } else {
        owned_non_empty(object, "prompt")
    };

    Some(HookEvent {
        event: event.to_string(),
        source: "antigravity".to_string(),
        session_id: owned_non_empty(object, "conversationId")
            .or_else(|| owned_non_empty(object, "session_id")),
        timestamp: owned_non_empty(object, "timestamp"),
        cwd,
        model: owned_non_empty(object, "modelName")
            .or_else(|| owned_non_empty(object, "model")),
        transcript_path: owned_non_empty(object, "transcriptPath")
            .or_else(|| owned_non_empty(object, "transcript_path")),
        tool,
        file: None,
        prompt,
        response: owned_non_empty(object, "response"),
        reason: owned_non_empty(object, "reason")
            .or_else(|| owned_non_empty(object, "terminationReason")),
        principal_id: owned_non_empty(object, "agentId")
            .or_else(|| owned_non_empty(object, "agent_id")),
        agent_type: owned_non_empty(object, "agentType")
            .or_else(|| owned_non_empty(object, "agent_type")),
        trigger: owned_non_empty(object, "trigger"),
    })
}

fn map_event(source: HookSource, event: &str) -> Option<&'static str> {
    Some(match event {
        "PreToolUse" if source == HookSource::Claude => "tool.before",
        "PostToolUse" => "tool.after",
        "PostToolUseFailure" if source == HookSource::Claude => "tool.error",
        "UserPromptSubmit" => "prompt.submit",
        "Stop" => "agent.stop",
        "SessionStart" => "session.start",
        "SessionEnd" => "session.end",
        "SubagentStart" => "subagent.start",
        "SubagentStop" => "subagent.stop",
        "PreCompact" | "PostCompact" => "agent.compact",
        _ => return None,
    })
}

fn string<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn owned_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    string(object, key).map(String::from)
}

fn non_empty_string<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    string(object, key).filter(|s| !s.is_empty())
}

fn owned_non_empty(object: &Map<String, Value>, key: &str) -> Option<String> {
    non_empty_string(object, key).map(String::from)
}

fn u64_field(object: &Map<String, Value>, key: &str) -> Option<u64> {
    match object.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn value_as_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => serde_json::to_string(other).ok(),
    }
}
