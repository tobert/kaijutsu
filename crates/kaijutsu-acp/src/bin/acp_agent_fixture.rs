//! Scriptable ACP v1 agent fixture for `tests/sidecar_e2e.rs`.
//!
//! Emulates both `Antigravity ACP Server` (`--flavor agy`) and
//! `claude-agent-acp` (`--flavor claude`) over newline-delimited JSON-RPC 2.0.
//!
//! Built only with `--features test-fixtures`.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Agy,
    Claude,
}

struct FixtureArgs {
    flavor: Flavor,
    omit_tier: bool,
    model_ack_mismatch: bool,
    omit_model_option: bool,
    effort_model_drift: Option<String>,
    effort_notify_model: Option<String>,
    effort_selector_id_switch: Option<String>,
    foreign_config_model: Option<String>,
}

struct SharedControl {
    cancelled: AtomicBool,
    condvar: Condvar,
    wait_lock: Mutex<()>,
    next_id: AtomicI64,
    pending_replies: Mutex<HashMap<i64, Sender<Value>>>,
    stdout: Mutex<std::io::Stdout>,
}

impl SharedControl {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            condvar: Condvar::new(),
            wait_lock: Mutex::new(()),
            next_id: AtomicI64::new(1000),
            pending_replies: Mutex::new(HashMap::new()),
            stdout: Mutex::new(std::io::stdout()),
        }
    }

    fn send(&self, msg: &Value) {
        let mut out = self.stdout.lock().expect("stdout lock");
        let _ = writeln!(out, "{msg}");
        let _ = out.flush();
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&self, method: &str, params: Value) -> Option<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.pending_replies.lock().expect("replies").insert(id, tx);
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                self.pending_replies.lock().expect("replies").remove(&id);
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.pending_replies.lock().expect("replies").remove(&id);
                return None;
            }
            match rx.recv_timeout(Duration::from_millis(50).min(remaining)) {
                Ok(val) => return Some(val),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.condvar.notify_all();
    }

    fn reset_cancel(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    fn wait_cancelled(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.wait_lock.lock().expect("wait lock");
        while !self.cancelled.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = self
                .condvar
                .wait_timeout(guard, deadline - now)
                .expect("condvar wait");
            guard = g;
        }
        true
    }
}

struct AgentState {
    flavor: Flavor,
    omit_tier: bool,
    model_ack_mismatch: bool,
    omit_model_option: bool,
    effort_model_drift: Option<String>,
    effort_notify_model: Option<String>,
    effort_selector_id_switch: Option<String>,
    foreign_config_model: Option<String>,
    session_id: String,
    model: String,
    model_selector_id: String,
    model_requests: Vec<String>,
    effort: String,
    mode: String,
    session_meta: Value,
    mcp_servers: Value,
}

impl AgentState {
    fn new(args: FixtureArgs) -> Self {
        let flavor = args.flavor;
        Self {
            flavor,
            omit_tier: args.omit_tier,
            model_ack_mismatch: args.model_ack_mismatch,
            omit_model_option: args.omit_model_option,
            effort_model_drift: args.effort_model_drift,
            effort_notify_model: args.effort_notify_model,
            effort_selector_id_switch: args.effort_selector_id_switch,
            foreign_config_model: args.foreign_config_model,
            session_id: "fixture-session-1".to_string(),
            model: match flavor {
                Flavor::Agy => "gemini-3-pro".to_string(),
                Flavor::Claude => "claude-sonnet".to_string(),
            },
            model_selector_id: "model".to_string(),
            model_requests: Vec::new(),
            effort: "medium".to_string(),
            mode: "default".to_string(),
            session_meta: Value::Null,
            mcp_servers: json!([]),
        }
    }

    fn config_options(&self) -> Value {
        match self.flavor {
            Flavor::Agy => {
                let mut options = json!([
                    {
                        "id": self.model_selector_id,
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": self.model,
                        "options": [
                            { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": self.effort,
                        "options": [
                            { "value": "low", "name": "Low" },
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" },
                            { "value": "xhigh", "name": "Extra High" }
                        ]
                    },
                    {
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "type": "select",
                        "currentValue": self.mode,
                        "options": [
                            { "value": "default", "name": "Default" },
                            { "value": "acceptEdits", "name": "Accept Edits" },
                            { "value": "auto", "name": "Auto" },
                            { "value": "plan", "name": "Plan" }
                        ]
                    }
                ]);
                if self.omit_model_option
                    && let Some(items) = options.as_array_mut()
                {
                    items.retain(|option| option.get("id").and_then(Value::as_str) != Some("model"));
                }
                options
            }
            Flavor::Claude => json!([
                {
                    "id": "effort",
                    "name": "Effort",
                    "type": "select",
                    "currentValue": self.effort,
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" }
                    ]
                }
            ]),
        }
    }

    fn config_options_with_model(&self, model: &str) -> Value {
        let mut options = self.config_options();
        if let Some(items) = options.as_array_mut() {
            for option in items {
                if option.get("category").and_then(Value::as_str) == Some("model") {
                    option["currentValue"] = json!(model);
                }
            }
        }
        options
    }

    fn state_report(&self, prompt: &str) -> Value {
        json!({
            "flavor": match self.flavor { Flavor::Agy => "agy", Flavor::Claude => "claude" },
            "mode": self.mode,
            "model": self.model,
            "model_requests": self.model_requests,
            "effort": self.effort,
            "meta": self.session_meta,
            "mcpServers": self.mcp_servers,
            "prompt": prompt,
            "env": {
                "GEMINI_API_KEY": std::env::var("GEMINI_API_KEY").ok(),
                "GOOGLE_API_KEY": std::env::var("GOOGLE_API_KEY").ok(),
                "ANTHROPIC_API_KEY": std::env::var("ANTHROPIC_API_KEY").ok(),
            },
            "identity_env": {
                "KAIJUTSU_SIDECAR_CONTEXT": std::env::var("KAIJUTSU_SIDECAR_CONTEXT").ok(),
                "KAIJUTSU_PARENT": std::env::var("KAIJUTSU_PARENT").ok(),
                "KAIJUTSU_AGENT": std::env::var("KAIJUTSU_AGENT").ok(),
                "KAIJUTSU_SESSION": std::env::var("KAIJUTSU_SESSION").ok(),
                "KAIJUTSU_CHARACTER": std::env::var("KAIJUTSU_CHARACTER").ok(),
            }
        })
    }
}

fn parse_args() -> FixtureArgs {
    let mut parsed = FixtureArgs {
        flavor: Flavor::Agy,
        omit_tier: false,
        model_ack_mismatch: false,
        omit_model_option: false,
        effort_model_drift: None,
        effort_notify_model: None,
        effort_selector_id_switch: None,
        foreign_config_model: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--flavor" => {
                if let Some(val) = args.next() {
                    parsed.flavor = match val.as_str() {
                        "agy" => Flavor::Agy,
                        "claude" => Flavor::Claude,
                        other => panic!("unknown --flavor '{other}'"),
                    };
                }
            }
            "--omit-tier" => parsed.omit_tier = true,
            "--model-ack-mismatch" => parsed.model_ack_mismatch = true,
            "--omit-model-option" => parsed.omit_model_option = true,
            "--effort-model-drift" => parsed.effort_model_drift = args.next(),
            "--effort-notify-model" => parsed.effort_notify_model = args.next(),
            "--effort-selector-id-switch" => parsed.effort_selector_id_switch = args.next(),
            "--foreign-config-notify" => parsed.foreign_config_model = args.next(),
            _ => {}
        }
    }
    parsed
}

fn prompt_text(params: &Value) -> String {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn emit_message(ctrl: &SharedControl, session_id: &str, text: &str) {
    ctrl.notify(
        "session/update",
        json!({
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": text }
            }
        }),
    );
}

fn handle_request(
    ctrl: &Arc<SharedControl>,
    state: &mut AgentState,
    method: &str,
    params: &Value,
) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => match state.flavor {
            Flavor::Agy => Ok(json!({
                "protocolVersion": 1,
                "agentInfo": { "name": "Antigravity ACP Server", "version": "1.0.0" },
                "agentCapabilities": {
                    "_meta": {
                        "antigravity": {
                            "systemPrompt": { "append": true }
                        }
                    }
                }
            })),
            Flavor::Claude => Ok(json!({
                "protocolVersion": 1,
                "agentInfo": { "name": "claude-agent-acp", "version": "1.0.0" },
                "agentCapabilities": {}
            })),
        },
        "session/new" => {
            state.session_meta = params.get("_meta").cloned().unwrap_or(Value::Null);
            state.mcp_servers = params.get("mcpServers").cloned().unwrap_or_else(|| json!([]));
            let mut resp = json!({
                "sessionId": state.session_id,
                "configOptions": state.config_options(),
            });
            match state.flavor {
                Flavor::Agy => {
                    if !state.omit_tier {
                        resp["_meta"] = json!({
                            "antigravity": {
                                "tier": { "name": "ultra" }
                            }
                        });
                    }
                }
                Flavor::Claude => {
                    resp["modes"] = json!({
                        "currentModeId": state.mode,
                        "availableModes": [
                            { "id": "default", "name": "Default" },
                            { "id": "acceptEdits", "name": "Accept Edits" },
                            { "id": "plan", "name": "Plan" }
                        ]
                    });
                }
            }
            Ok(resp)
        }
        "session/set_config_option" => {
            let config_id = params.get("configId").and_then(Value::as_str).unwrap_or("");
            let value = params.get("value").and_then(Value::as_str).unwrap_or("");
            match config_id {
                "model" => {
                    state.model_requests.push(value.to_string());
                    if !state.model_ack_mismatch {
                        state.model = value.to_string();
                    }
                }
                "thought_level" | "effort" => {
                    state.effort = value.to_string();
                    if let Some(model) = &state.effort_model_drift {
                        state.model = model.clone();
                    }
                    if let Some(model) = state.effort_notify_model.clone() {
                        let options = state.config_options_with_model(&model);
                        ctrl.notify("session/update", json!({
                            "sessionId": state.session_id,
                            "update": {
                                "sessionUpdate": "config_option_update",
                                "configOptions": options,
                            }
                        }));
                    }
                    if let Some(selector) = state.effort_selector_id_switch.clone() {
                        state.model_selector_id = selector;
                    }
                }
                "mode" => state.mode = value.to_string(),
                _ => {}
            }
            Ok(json!({ "configOptions": state.config_options() }))
        }
        "session/set_mode" => {
            let mode_id = params.get("modeId").and_then(Value::as_str).unwrap_or("default");
            state.mode = mode_id.to_string();
            Ok(json!({}))
        }
        "session/prompt" => {
            ctrl.reset_cancel();
            let prompt = prompt_text(params);
            let sid = state.session_id.clone();
            if let Some(model) = state.foreign_config_model.clone() {
                let options = state.config_options_with_model(&model);
                ctrl.notify("session/update", json!({
                    "sessionId": format!("{sid}-child"),
                    "update": {
                        "sessionUpdate": "config_option_update",
                        "configOptions": options,
                    }
                }));
            }

            if prompt.contains("BLOCK_UNTIL_CANCEL") {
                if prompt.contains("WITH_PERMISSION") {
                    let _ = ctrl.request(
                        "session/request_permission",
                        json!({
                            "sessionId": sid,
                            "toolCall": {
                                "toolCallId": "perm-block",
                                "title": "write /work/blocked.txt",
                                "name": "write_file",
                                "rawInput": { "path": "/work/blocked.txt" }
                            },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                                { "optionId": "allow_always", "name": "Allow always", "kind": "allow_always" },
                                { "optionId": "reject_once", "name": "Reject once", "kind": "reject_once" },
                                { "optionId": "reject_always", "name": "Reject always", "kind": "reject_always" }
                            ]
                        }),
                    );
                }
                let _ = ctrl.wait_cancelled(Duration::from_secs(30));
                return Ok(json!({ "stopReason": "cancelled" }));
            }

            if prompt.contains("ASK_PERMISSION") {
                let target = if prompt.contains("DENY_TARGET") {
                    "/work/denied.txt"
                } else {
                    "/work/out.txt"
                };
                let reply = ctrl.request(
                    "session/request_permission",
                    json!({
                        "sessionId": sid,
                        "toolCall": {
                            "toolCallId": "perm-1",
                            "title": format!("write {target}"),
                            "name": "write_file",
                            "rawInput": { "path": target }
                        },
                        "options": [
                            { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                            { "optionId": "allow_always", "name": "Allow always", "kind": "allow_always" },
                            { "optionId": "reject_once", "name": "Reject once", "kind": "reject_once" },
                            { "optionId": "reject_always", "name": "Reject always", "kind": "reject_always" }
                        ]
                    }),
                );
                let outcome = reply
                    .as_ref()
                    .and_then(|msg| msg.pointer("/result/outcome"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "outcome": "cancelled" }));
                emit_message(ctrl, &sid, &format!("PERMISSION_OUTCOME:{outcome}"));
                let stop = if ctrl.cancelled.load(Ordering::SeqCst) {
                    "cancelled"
                } else {
                    "end_turn"
                };
                return Ok(json!({ "stopReason": stop }));
            }

            if prompt.contains("EMIT_FULL_TURN") {
                ctrl.notify(
                    "session/update",
                    json!({
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "type": "text", "text": "planning next step" }
                        }
                    }),
                );
                // Duplicate kaijutsu MCP shell tool call (sidecar must suppress this).
                ctrl.notify(
                    "session/update",
                    json!({
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "dup-shell-1",
                            "title": "mcp__kaijutsu__shell",
                            "name": "mcp__kaijutsu__shell",
                            "kind": "execute",
                            "status": "in_progress",
                            "rawInput": { "command": "kj context status" }
                        }
                    }),
                );
                ctrl.notify(
                    "session/update",
                    json!({
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "dup-shell-1",
                            "status": "completed",
                            "content": [{ "type": "content", "content": { "type": "text", "text": "duplicate shell output" } }]
                        }
                    }),
                );
                // External tool call (sidecar must mirror this).
                ctrl.notify(
                    "session/update",
                    json!({
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "ext-read-1",
                            "title": "read /work/README.md",
                            "name": "read_file",
                            "kind": "read",
                            "status": "in_progress",
                            "rawInput": { "path": "/work/README.md" }
                        }
                    }),
                );
                ctrl.notify(
                    "session/update",
                    json!({
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": "ext-read-1",
                            "status": "completed",
                            "content": [{ "type": "content", "content": { "type": "text", "text": "readme contents" } }]
                        }
                    }),
                );
                let report = state.state_report(&prompt);
                emit_message(ctrl, &sid, &format!("FULL_TURN:{report}"));
                ctrl.notify(
                    "session/update",
                    json!({
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "usage_update",
                            "used": 42000,
                            "size": 1048576,
                            "_meta": {
                                "antigravity": {
                                    "turnUsage": {
                                        "outputTokens": 1200,
                                        "cacheReadTokens": 30000,
                                        "thoughtTokens": 400
                                    }
                                }
                            }
                        }
                    }),
                );
                return Ok(json!({ "stopReason": "end_turn" }));
            }

            if prompt.contains("REPORT_STATE") {
                let report = state.state_report(&prompt);
                emit_message(ctrl, &sid, &format!("STATE:{report}"));
                return Ok(json!({ "stopReason": "end_turn" }));
            }

            if prompt.contains("HOLD_250MS") {
                let _ = ctrl.wait_cancelled(Duration::from_millis(250));
            }

            let report = state.state_report(&prompt);
            emit_message(ctrl, &sid, &format!("ECHO:{report}"));
            Ok(json!({ "stopReason": "end_turn" }))
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    }
}

fn main() {
    let args = parse_args();
    let ctrl = Arc::new(SharedControl::new());
    let (req_tx, req_rx): (Sender<Value>, Receiver<Value>) = channel();

    let worker_ctrl = Arc::clone(&ctrl);
    let worker = std::thread::spawn(move || {
        let mut state = AgentState::new(args);
        while let Ok(msg) = req_rx.recv() {
            let Some(id) = msg.get("id").cloned() else {
                continue;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let reply = match handle_request(&worker_ctrl, &mut state, method, &params) {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err((code, message)) => {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
                }
            };
            worker_ctrl.send(&reply);
        }
    });

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            if method == "session/cancel" {
                ctrl.mark_cancelled();
                continue;
            }
            let _ = req_tx.send(msg);
            continue;
        }
        if let Some(id) = msg.get("id").and_then(Value::as_i64)
            && let Some(tx) = ctrl.pending_replies.lock().expect("replies").remove(&id)
        {
            let _ = tx.send(msg);
        }
    }
    drop(req_tx);
    let _ = worker.join();
}
