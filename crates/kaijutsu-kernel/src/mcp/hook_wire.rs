//! The JSON form of a hook action: parsing it, resolving it into a live
//! [`HookAction`], and describing an installed entry. `kj hook` is the caller.

use std::sync::Arc;

use serde::Deserialize;

use super::broker::Broker;
use super::hook_persist::phase_to_str;
use super::hook_table::{AskSpec, HookAction, HookBody, HookEntry, LogSpec, McpHookPhase};
use super::types::ToolContent;

/// Action to take when a hook matches. Executable bodies share the invoking
/// context and identity; list discovery supports only denial and logging.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookActionWire {
    /// Resolve a named builtin hook body from the broker registry.
    BuiltinInvoke { name: String },
    /// Run inline kaish source when this hook fires. Exit 0 continues; exit 3
    /// asks for approval using the last 512 stderr chars. Exit 124 or a
    /// runtime fault also asks for approval; other nonzero exits deny.
    /// Owner cancellation stops evaluation and waits for cleanup without
    /// creating a new ask. Control chars in diagnostics are escaped.
    Kaish { body: String },
    /// Snapshot a stored script when adding the hook. Later edits to that
    /// script do not change installed hooks; re-add the hook to take a new
    /// snapshot. Execution follows the inline kaish exit contract.
    KaishScript { script_id: String },
    /// Read kaish source from this VFS path whenever the hook fires.
    /// Editing the file affects later invocations. The path need not exist
    /// when installing the hook; an unreadable path denies at invocation.
    KaishPath { path: String },
    /// Return a synthetic result in lieu of calling the server.
    ShortCircuit {
        result_text: String,
        is_error: Option<bool>,
    },
    /// Stop the phase and return this reason to the caller.
    Deny { reason: String },
    /// Emit a tracing event at this level without writing a block.
    Log {
        /// Optional tracing target (default: `kaijutsu::hooks`).
        target: Option<String>,
        /// Tracing level: `trace`, `debug`, `info`, `warn`, or `error`.
        level: String,
    },
    /// Ask for approval before continuing this phase. An omitted description
    /// uses the instance and tool name. An unavailable approval service is
    /// reported as a control failure; a rejected answer is reported as a denial.
    Ask { description: Option<String> },
}

/// `ListTools` filters a list, so it cannot run a body, return a call result,
/// or wait for an approval answer per tool. Only `deny` and `log` are accepted.
pub(crate) fn validate_action_for_phase(phase: McpHookPhase, action: &HookActionWire) -> Result<(), String> {
    if phase == McpHookPhase::ListTools {
        match action {
            HookActionWire::BuiltinInvoke { .. }
            | HookActionWire::ShortCircuit { .. }
            | HookActionWire::Kaish { .. }
            | HookActionWire::KaishScript { .. }
            | HookActionWire::KaishPath { .. }
            | HookActionWire::Ask { .. } => {
                return Err(
                    "list_tools is a list-filter phase; only 'deny' and 'log' actions have \
                     coherent semantics there"
                        .to_string(),
                );
            }
            HookActionWire::Deny { .. } | HookActionWire::Log { .. } => {}
        }
    }
    Ok(())
}

/// Resolve a `HookActionWire` into a live action and, for `kaish_script`, the
/// script id recorded on the entry. The script body is read now, so the hook
/// keeps that snapshot.
pub(crate) async fn build_hook_action(
    broker: &Arc<Broker>,
    action: HookActionWire,
) -> Result<(HookAction, Option<String>), String> {
    Ok(match action {
        HookActionWire::BuiltinInvoke { name } => {
            let hook = broker
                .builtin_hooks()
                .build(&name)
                .ok_or_else(|| format!("unknown builtin hook '{name}'"))?;
            (HookAction::Invoke(HookBody::Builtin { name, hook }), None)
        }
        HookActionWire::Kaish { body } => (HookAction::Invoke(HookBody::Kaish(body)), None),
        HookActionWire::KaishScript { script_id } => {
            let body = broker.get_hook_script_body(&script_id).await.ok_or_else(|| {
                format!(
                    "hook script '{script_id}' not found; no stored script has that id"
                )
            })?;
            (HookAction::Invoke(HookBody::Kaish(body)), Some(script_id))
        }
        HookActionWire::KaishPath { path } => {
            (HookAction::Invoke(HookBody::KaishPath(path)), None)
        }
        HookActionWire::ShortCircuit { result_text, is_error } => (
            HookAction::ShortCircuit(crate::mcp::KernelToolResult {
                is_error: is_error.unwrap_or(false),
                content: vec![ToolContent::Text(result_text)],
                structured: None,
            }),
            None,
        ),
        HookActionWire::Deny { reason } => (HookAction::Deny(reason), None),
        HookActionWire::Log { target, level } => {
            let level = parse_tracing_level(&level)?;
            (
                HookAction::Log(LogSpec {
                    target: target.unwrap_or_else(|| "kaijutsu::hooks".to_string()),
                    level,
                }),
                None,
            )
        }
        HookActionWire::Ask { description } => (HookAction::Ask(AskSpec { description }), None),
    })
}

fn parse_tracing_level(s: &str) -> Result<tracing::Level, String> {
    match s.to_ascii_lowercase().as_str() {
        "trace" => Ok(tracing::Level::TRACE),
        "debug" => Ok(tracing::Level::DEBUG),
        "info" => Ok(tracing::Level::INFO),
        "warn" | "warning" => Ok(tracing::Level::WARN),
        "error" => Ok(tracing::Level::ERROR),
        other => Err(format!("unknown tracing level: {other:?}")),
    }
}

fn level_to_str(level: tracing::Level) -> &'static str {
    match level {
        tracing::Level::TRACE => "trace",
        tracing::Level::DEBUG => "debug",
        tracing::Level::INFO => "info",
        tracing::Level::WARN => "warn",
        tracing::Level::ERROR => "error",
    }
}

/// JSON summary of one entry. `full=false` (list rows) redacts large
/// bodies and reasons; `full=true` (`kj hook show`) returns everything.
pub(crate) fn entry_json(phase: McpHookPhase, entry: &HookEntry, full: bool) -> serde_json::Value {
    let action_json = match &entry.action {
        HookAction::Invoke(HookBody::Builtin { name, .. }) => {
            serde_json::json!({ "type": "builtin_invoke", "name": name })
        }
        HookAction::Invoke(HookBody::Kaish(body)) => {
            let preview: String = if full {
                body.clone()
            } else {
                body.chars().take(64).collect()
            };
            serde_json::json!({ "type": "kaish", "body": preview })
        }
        HookAction::Invoke(HookBody::KaishPath(path)) => {
            serde_json::json!({ "type": "kaish_path", "path": path })
        }
        HookAction::ShortCircuit(r) if full => serde_json::json!({
            "type": "short_circuit",
            "is_error": r.is_error,
            "result_text": r.content.iter().find_map(|c| match c {
                ToolContent::Text(s) => Some(s.clone()),
                _ => None,
            }),
        }),
        HookAction::ShortCircuit(r) => serde_json::json!({
            "type": "short_circuit",
            "is_error": r.is_error,
        }),
        HookAction::Deny(reason) if full => serde_json::json!({
            "type": "deny",
            "reason": reason,
        }),
        HookAction::Deny(_) => serde_json::json!({ "type": "deny" }),
        HookAction::Log(spec) => serde_json::json!({
            "type": "log",
            "target": spec.target,
            "level": level_to_str(spec.level),
        }),
        HookAction::Ask(spec) => serde_json::json!({
            "type": "ask",
            "description": spec.description,
        }),
    };
    serde_json::json!({
        "hook_id": entry.id.0,
        "phase": phase_to_str(phase),
        "priority": entry.priority,
        "match_instance": entry.match_instance.as_ref().map(|g| g.0.clone()),
        "match_tool": entry.match_tool.as_ref().map(|g| g.0.clone()),
        "match_context": entry.match_context.map(|c| c.to_string()),
        "match_principal": entry.match_principal.map(|p| p.to_string()),
        "kaish_script_id": entry.kaish_script_id,
        "action": action_json,
    })
}
