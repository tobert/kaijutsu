//! Adapter field-mapping round-trip.
//!
//! `kaijutsu-mcp hook claude|codex` reshapes source hook JSON into a
//! kaijutsu `HookEvent`. These tests run real source fixtures through the
//! Rust adapters and assert that fields survive.
//!
//! It exists to fail loudly on adapter↔core drift — e.g. a core field rename
//! (`agent_id` → `principal_id`) or a source-field change
//! (`tool_response` → `tool_output`) that would otherwise be dropped silently
//! by serde, mirroring nothing.
//!
//! Requires `jq` on PATH — the adapters depend on it at runtime, so a host
//! that runs them has it.

use std::path::PathBuf;
use kaijutsu_mcp::hook_adapter::HookSource;
use kaijutsu_mcp::hook_types::HookEvent;

/// Run the Claude field-map filter over a fixture, return the parsed HookEvent.
fn map_claude(fixture: &str, kj_event: &str) -> HookEvent {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture_path = manifest.join("tests/fixtures/claude").join(fixture);
    let payload = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("read fixture {}: {e}", fixture_path.display()));
    let native = serde_json::from_str(&payload).expect("parse fixture");
    let event = HookSource::Claude.adapt(native).expect("recognized Claude event");
    assert_eq!(event.event, kj_event);
    event
}

/// Run the Codex field-map filter over a fixture, return the parsed HookEvent.
fn map_codex(fixture: &str, kj_event: &str) -> HookEvent {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture_path = manifest.join("tests/fixtures/codex").join(fixture);
    let payload = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("read fixture {}: {e}", fixture_path.display()));
    let native = serde_json::from_str(&payload).expect("parse fixture");
    let event = HookSource::Codex.adapt(native).expect("recognized Codex event");
    assert_eq!(event.event, kj_event);
    event
}

#[test]
fn post_tool_use_carries_tool_output() {
    // Legacy/fallback shape: some producers emit `.tool_output` as a plain
    // string. The documented Claude Code field is `.tool_response` (see the
    // companion test); the filter must accept both.
    let ev = map_claude("post_tool_use.json", "tool.after");
    assert_eq!(ev.event, "tool.after");
    assert_eq!(ev.source, "claude-code");
    let tool = ev.tool.expect("tool present on tool.after");
    assert_eq!(tool.name, "Bash");
    assert!(
        tool.output.is_some(),
        "tool.output dropped — adapter no longer reads .tool_output fallback"
    );
    assert!(tool.output.unwrap().contains("total 0"));
}

#[test]
fn post_tool_use_carries_tool_response() {
    // Current Claude Code delivers the result under `.tool_response`, often as
    // a JSON object — the filter must map it (stringified when not a string).
    let ev = map_claude("post_tool_use_response.json", "tool.after");
    let tool = ev.tool.expect("tool present on tool.after");
    assert_eq!(tool.name, "Write");
    let output = tool
        .output
        .expect("tool.output dropped — adapter likely ignores .tool_response");
    assert!(
        output.contains("success"),
        "object tool_response not stringified into output: {output}"
    );
}

#[test]
fn claude_native_adapter_emits_single_line_json() {
    // The hook socket listener reads exactly ONE line per event. The filter
    // alone can't prove the script sends compact JSON, so run the real
    // adapter in dry-run mode and assert its stdout is a single parseable
    // line. Guards the native adapter's compact serialization.
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = manifest.join("tests/fixtures/claude/post_tool_use_response.json");
    let payload = std::fs::read(&fixture).expect("read fixture");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
        .args(["hook", "claude", "--dry-run"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(&payload)?;
            child.wait_with_output()
        })
        .expect("run native Claude adapter");

    assert!(
        out.status.success(),
        "native Claude adapter failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let trimmed = stdout.trim();
    assert!(
        !trimmed.is_empty() && !trimmed.contains('\n'),
        "adapter output is not a single line (listener reads one line per \
         event):\n{stdout}"
    );
    let ev: HookEvent = serde_json::from_str(trimmed).expect("parse adapter output");
    assert_eq!(ev.event, "tool.after");
    assert!(ev.tool.and_then(|t| t.output).is_some());
}

#[test]
fn post_tool_use_failure_carries_error() {
    let ev = map_claude("post_tool_use_failure.json", "tool.error");
    let tool = ev.tool.expect("tool present on tool.error");
    assert_eq!(tool.name, "Bash");
    assert_eq!(tool.error.as_deref(), Some("Command exited with code 1"));
}

#[test]
fn subagent_stop_carries_principal_id() {
    // Core renamed agent_id → principal_id; the adapter must emit the new key.
    let ev = map_claude("subagent_stop.json", "subagent.stop");
    assert_eq!(
        ev.principal_id.as_deref(),
        Some("agent-7f2654d6"),
        "principal_id dropped — adapter likely still emits the `agent_id` key"
    );
    assert_eq!(ev.agent_type.as_deref(), Some("Explore"));
}

#[test]
fn subagent_stop_carries_the_last_assistant_message() {
    let ev = map_claude("subagent_stop.json", "subagent.stop");
    assert_eq!(ev.response.as_deref(), Some("Found three call sites."));
}

#[test]
fn stop_carries_the_last_assistant_message_as_the_response() {
    let ev = map_claude("stop.json", "agent.stop");
    assert_eq!(
        ev.response.as_deref(),
        Some("The adapter now maps the reply."),
        "Stop's last_assistant_message dropped — the mirror would write no Model block"
    );
}

#[test]
fn session_end_carries_its_reason_and_its_own_session_id() {
    let ev = map_claude("session_end_clear.json", "session.end");
    assert_eq!(ev.reason.as_deref(), Some("clear"));
    assert_eq!(ev.session_id.as_deref(), Some("a1b2c3d4-0000-0000-0000-000000000007"));
}

#[test]
fn user_prompt_submit_carries_prompt() {
    let ev = map_claude("user_prompt_submit.json", "prompt.submit");
    assert_eq!(ev.prompt.as_deref(), Some("refactor the hook adapter"));
}

#[test]
fn session_start_carries_model_and_cwd() {
    let ev = map_claude("session_start.json", "session.start");
    assert_eq!(ev.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(ev.cwd.as_deref(), Some("/home/user/src/demo"));
    assert_eq!(ev.session_id.as_deref(), Some("a1b2c3d4-0000-0000-0000-000000000005"));
}

#[test]
fn codex_post_tool_use_carries_tool_response() {
    let ev = map_codex("post_tool_use.json", "tool.after");
    assert_eq!(ev.event, "tool.after");
    assert_eq!(ev.source, "codex");
    assert_eq!(ev.session_id.as_deref(), Some("codex-thread-0001"));
    let tool = ev.tool.expect("tool present on Codex tool.after");
    assert_eq!(tool.name, "shell");
    let output = tool.output.expect("Codex tool_response was dropped");
    assert!(output.contains("stdout"));
    assert_eq!(tool.duration_ms, Some(27));
}

#[test]
fn codex_stop_carries_last_assistant_message() {
    let ev = map_codex("stop.json", "agent.stop");
    assert_eq!(ev.source, "codex");
    assert_eq!(
        ev.response.as_deref(),
        Some("The adapter is implemented and tested.")
    );
}

#[test]
fn codex_subagent_stop_carries_identity() {
    let ev = map_codex("subagent_stop.json", "subagent.stop");
    assert_eq!(ev.principal_id.as_deref(), Some("subagent-0007"));
    assert_eq!(ev.agent_type.as_deref(), Some("explorer"));
}

#[test]
fn codex_compaction_carries_trigger() {
    let pre = map_codex("pre_compact.json", "agent.compact");
    assert_eq!(pre.trigger.as_deref(), Some("auto"));
    let post = map_codex("post_compact.json", "agent.compact");
    assert_eq!(post.trigger.as_deref(), Some("manual"));
}

#[test]
fn codex_lifecycle_fields_survive() {
    let start = map_codex("session_start.json", "session.start");
    assert_eq!(start.model.as_deref(), Some("gpt-5-codex"));
    assert_eq!(start.cwd.as_deref(), Some("/home/user/src/demo"));
    assert_eq!(start.transcript_path.as_deref(), Some(
        "/home/user/.codex/sessions/2026/08/14/codex-thread-0001.jsonl"
    ));

    let prompt = map_codex("user_prompt_submit.json", "prompt.submit");
    assert_eq!(prompt.prompt.as_deref(), Some("refactor the hook adapter"));

    let end = map_codex("session_end.json", "session.end");
    assert_eq!(end.reason.as_deref(), Some("exit"));
}

#[test]
fn codex_native_adapter_emits_single_line_json() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = manifest.join("tests/fixtures/codex/post_tool_use.json");
    let payload = std::fs::read(&fixture).expect("read fixture");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
        .args(["hook", "codex", "--dry-run"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(&payload)?;
            child.wait_with_output()
        })
        .expect("run native Codex adapter");

    assert!(
        out.status.success(),
        "native Codex adapter failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let trimmed = stdout.trim();
    assert!(!trimmed.is_empty() && !trimmed.contains('\n'));
    let ev: HookEvent = serde_json::from_str(trimmed).expect("parse adapter output");
    assert_eq!(ev.source, "codex");
    assert_eq!(ev.event, "tool.after");
}

/// A hook context on an event that ends a turn becomes feedback the host
/// acts on: Claude Code started another turn for each Stop hook that carried
/// a mirror error, and the new turn's Stop fired the hook again
/// (docs/issues.md, "A stopped kernel makes the Claude Code Stop hook
/// re-invoke the session"). Context goes only to events that feed it to the
/// model alongside work already in flight.
#[test]
fn hook_context_reaches_only_events_that_take_additional_context() {
    use kaijutsu_mcp::hook_types::HookResponse;
    let response = HookResponse::allow_with_context("kaijutsu-mcp mirror error: connection refused");
    for source in [HookSource::Claude, HookSource::Codex] {
        for event in ["Stop", "SubagentStop", "SessionEnd", "PreCompact", "PostCompact"] {
            assert_eq!(
                source.response(event, &response),
                None,
                "{source:?} {event} must print nothing: context there can start another turn"
            );
        }
        for event in ["PreToolUse", "PostToolUse", "UserPromptSubmit", "SessionStart"] {
            assert!(
                source.response(event, &response).is_some(),
                "{source:?} {event} takes additionalContext and should still carry it"
            );
        }
    }
}

/// The listener takes drift only when `carries_context` says the reply will
/// reach the model; `response` decides what is printed. If they disagree,
/// drift is taken and then dropped.
#[test]
fn drift_eligibility_matches_what_the_host_prints() {
    use kaijutsu_mcp::hook_types::HookResponse;
    let response = HookResponse::allow_with_context("[Drift from 0123abcd]: check the score");
    let names = [
        "PreToolUse", "PostToolUse", "PostToolUseFailure", "UserPromptSubmit", "SessionStart",
        "SessionEnd", "Stop", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact",
        "PreInvocation", "PostInvocation",
    ];
    for (source, expected) in [(HookSource::Claude, 11), (HookSource::Codex, 9), (HookSource::Antigravity, 8)] {
        let mut adapted = 0;
        for name in names {
            let native = match source {
                HookSource::Antigravity => serde_json::json!({"conversationId": "c", "hookEventName": name}),
                _ => serde_json::json!({"session_id": "s", "hook_event_name": name}),
            };
            let Some(event) = source.adapt(native) else { continue };
            adapted += 1;
            assert_eq!(HookSource::from_event_source(&event.source), Some(source), "{name}");
            assert_eq!(
                source.carries_context(&event.event),
                source.response(name, &response).is_some(),
                "{source:?} {name} ({})",
                event.event
            );
        }
        assert_eq!(adapted, expected, "{source:?} adapted a different set of events");
    }
}

#[test]
fn antigravity_adapts_camel_case_events() {
    let pre = HookSource::Antigravity
        .adapt(serde_json::json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-1234",
            "workspacePaths": ["/home/user/src/kaijutsu", "/tmp/other"],
            "transcriptPath": "/tmp/transcript.jsonl",
            "toolName": "run_command",
            "toolInput": { "CommandLine": "cargo test" }
        }))
        .expect("PreToolUse adapted");
    assert_eq!(pre.event, "tool.before");
    assert_eq!(pre.source, "antigravity");
    assert_eq!(pre.session_id.as_deref(), Some("conv-1234"));
    assert_eq!(pre.cwd.as_deref(), Some("/home/user/src/kaijutsu"));
    assert_eq!(pre.transcript_path.as_deref(), Some("/tmp/transcript.jsonl"));
    let pre_tool = pre.tool.expect("tool present");
    assert_eq!(pre_tool.name, "run_command");
    assert_eq!(pre_tool.input["CommandLine"], "cargo test");

    let post = HookSource::Antigravity
        .adapt(serde_json::json!({
            "hookEventName": "PostToolUse",
            "conversationId": "conv-1234",
            "toolName": "run_command",
            "toolInput": { "CommandLine": "echo hi" },
            "toolOutput": "hi\n",
            "durationMs": 42
        }))
        .expect("PostToolUse adapted");
    assert_eq!(post.event, "tool.after");
    let post_tool = post.tool.expect("tool present");
    assert_eq!(post_tool.output.as_deref(), Some("hi\n"));
    assert_eq!(post_tool.duration_ms, Some(42));

    let start = HookSource::Antigravity
        .adapt(serde_json::json!({
            "hookEventName": "SessionStart",
            "conversationId": "conv-1234",
            "workspacePaths": ["/home/user/src/kaijutsu"],
            "model": "gemini-3-pro"
        }))
        .expect("SessionStart adapted");
    assert_eq!(start.event, "session.start");
    assert_eq!(start.model.as_deref(), Some("gemini-3-pro"));

    let prompt = HookSource::Antigravity
        .adapt(serde_json::json!({
            "hookEventName": "PreInvocation",
            "conversationId": "conv-1234",
            "prompt": "check the build"
        }))
        .expect("PreInvocation adapted");
    assert_eq!(prompt.event, "prompt.submit");
    assert_eq!(prompt.prompt.as_deref(), Some("check the build"));

    let stop = HookSource::Antigravity
        .adapt(serde_json::json!({
            "hookEventName": "Stop",
            "conversationId": "conv-1234",
            "response": "all green"
        }))
        .expect("Stop adapted");
    assert_eq!(stop.event, "agent.stop");
    assert_eq!(stop.response.as_deref(), Some("all green"));
}

#[test]
fn antigravity_aliases_use_the_same_event_for_mirroring_and_reply() {
    use kaijutsu_mcp::hook_adapter::antigravity_event_name;
    use kaijutsu_mcp::hook_types::HookResponse;
    let source = HookSource::Antigravity;
    let response = HookResponse::allow_with_context("check the score");
    for (native, expected, eligible) in [
        (serde_json::json!({"event": "PreInvocation"}), "prompt.submit", true),
        (serde_json::json!({"event": "Stop"}), "agent.stop", false),
        (serde_json::json!({"hook_event_name": "SessionStart", "event": "Stop"}), "session.start", true),
        (serde_json::json!({"hookEventName": "PostInvocation", "hook_event_name": "PreToolUse"}), "agent.stop", false),
    ] {
        let name = antigravity_event_name(native.as_object().unwrap()).unwrap();
        assert_eq!(source.response(name, &response).is_some(), eligible);
        assert_eq!(source.adapt(native).unwrap().event, expected);
    }
}

#[test]
fn antigravity_response_formats_additional_context_only_on_safe_events() {
    use kaijutsu_mcp::hook_types::HookResponse;
    let response = HookResponse::allow_with_context("drift: check main");

    for event in ["PreToolUse", "PostToolUse", "PreInvocation", "SessionStart"] {
        let out = HookSource::Antigravity
            .response(event, &response)
            .unwrap_or_else(|| panic!("expected response for {event}"));
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(parsed["additionalContext"], "drift: check main");
    }

    for event in ["Stop", "PostInvocation", "SessionEnd", "PostToolUseFailure"] {
        assert_eq!(
            HookSource::Antigravity.response(event, &response),
            None,
            "{event} must not emit additionalContext"
        );
    }

    let empty = HookResponse::allow();
    assert_eq!(HookSource::Antigravity.response("PreToolUse", &empty), None);
}

#[test]
fn agy_cli_alias_adapts_single_line_json() {
    let payload = serde_json::json!({
        "hookEventName": "PreInvocation",
        "conversationId": "conv-9999",
        "workspacePaths": ["/tmp/work"],
        "prompt": "hello from agy"
    })
    .to_string();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
        .args(["hook", "agy", "--dry-run"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(payload.as_bytes())?;
            child.wait_with_output()
        })
        .expect("run native Antigravity adapter via agy alias");

    assert!(
        out.status.success(),
        "agy hook dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let ev: HookEvent = serde_json::from_str(stdout.trim()).expect("parse HookEvent");
    assert_eq!(ev.source, "antigravity");
    assert_eq!(ev.event, "prompt.submit");
    assert_eq!(ev.session_id.as_deref(), Some("conv-9999"));
    assert_eq!(ev.cwd.as_deref(), Some("/tmp/work"));
    assert_eq!(ev.prompt.as_deref(), Some("hello from agy"));
}
