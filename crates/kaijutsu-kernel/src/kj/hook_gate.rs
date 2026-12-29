//! Build phase-specific [`GateSpec`] values for hook asks.
//!
//! PreCall asks authorize execution; PostCall/OnError asks bind the captured result
//! and phase without executable authority. Arguments are rendered whole so statement
//! digests do not collide across distinct payloads. Calls to the kernel's own shells
//! are planned to carry `exec_source` and variable bindings.

use approval_ledger::types::{Origin, VarBinding};

use super::gate::{GateSpec, GatedStatement};
use crate::mcp::servers::shell::KernelShell;
use crate::mcp::types::KernelCallParams;

/// Planned command text and statements for a call to one of the kernel's own
/// shells, or `None`. The approval worker runs a stored source in those shells,
/// so another server's call must not store one: its caller retries it instead.
fn shell_source(params: &KernelCallParams) -> Option<(String, Vec<kaish_kernel::PlannedStatement>)> {
    KernelShell::named(params.instance.as_str(), &params.tool)?;
    let command = params.arguments.get("command")?.as_str()?;
    let planned = kaish_kernel::plan_program(command).ok()?;
    Some((command.trim().to_string(), planned))
}

/// Build the gate ask for a PreCall hook firing.
pub(crate) fn build_hook_gate_spec(
    hook_id: &str,
    description: String,
    params: &KernelCallParams,
) -> GateSpec {
    let instance = params.instance.as_str().to_string();
    let tool = params.tool.clone();

    // Canonicalize object keys recursively so equivalent JSON payloads share a statement digest.
    let canonical_args = crate::council::tool_action::canonicalize_json(params.arguments.clone());
    let rendered = format!("{instance}.{tool} {canonical_args}");

    let (exec_source, planned, vars) = match shell_source(params) {
        Some((source, planned)) => {
            let mut vars: Vec<(String, VarBinding)> = Vec::new();
            for ps in &planned {
                for name in &ps.plan.free_variables {
                    if !vars.iter().any(|(n, _)| n == name) {
                        vars.push((name.clone(), VarBinding::Free));
                    }
                }
                for name in &ps.plan.bound_variables {
                    if !vars.iter().any(|(n, _)| n == name) {
                        vars.push((name.clone(), VarBinding::Bound));
                    }
                }
            }
            (Some(source), planned, vars)
        }
        None => (None, Vec::new(), Vec::new()),
    };

    let exec_stdin = exec_source.as_ref().and_then(|_| {
        params.arguments.get("stdin").and_then(serde_json::Value::as_str).map(str::to_owned)
    });
    GateSpec {
        publishes_pair: false, tool_call: None, origin: Origin::Hook,
        instance,
        tool,
        hook_id: Some(hook_id.to_string()),
        description,
        authorized_label: format!("{}.{}", params.instance.as_str(), params.tool),
        statements: vec![GatedStatement {
            rendered,
            statement_kind: "tool_call".into(),
            vars,
            source_index: None,
        }],
        exec_source,
        exec_stdin,
        planned,
    }
}

/// Bind result approval to the observed phase, call, and captured result.
/// It has no executable source, environment pins, or command-family policy.
pub(crate) fn build_result_review_spec(
    hook_id: &str,
    phase: crate::mcp::McpHookPhase,
    description: String,
    params: &KernelCallParams,
    captured: &str,
) -> GateSpec {
    assert!(matches!(phase, crate::mcp::McpHookPhase::PostCall | crate::mcp::McpHookPhase::OnError));
    let label = format!("{phase:?} {}.{}", params.instance, params.tool);
    GateSpec {
        publishes_pair: false, tool_call: None, origin: Origin::HookResult, instance: params.instance.as_str().into(), tool: params.tool.clone(),
        hook_id: Some(hook_id.into()), description, authorized_label: label.clone(),
        statements: vec![GatedStatement {
            rendered: format!("{label} {}\nCaptured result: {captured}", params.arguments),
            statement_kind: "result_review".into(), vars: vec![], source_index: None,
        }],
        exec_source: None, exec_stdin: None, planned: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::types::InstanceId;

    #[test]
    fn result_review_binds_phase_and_captured_result_without_executable_authority() {
        use crate::mcp::McpHookPhase;
        let params = call("shell", serde_json::json!({"command": "echo $TARGET"}));
        let post = build_result_review_spec("review", McpHookPhase::PostCall, "review".into(), &params, "first result");
        let changed = build_result_review_spec("review", McpHookPhase::PostCall, "review".into(), &params, "second result");
        let error = build_result_review_spec("review", McpHookPhase::OnError, "review".into(), &params, "first result");
        let pre = build_hook_gate_spec("review", "review".into(), &params);
        for spec in [&post, &changed, &error] {
            assert_eq!(spec.origin, Origin::HookResult);
            assert!(spec.exec_source.is_none() && spec.exec_stdin.is_none());
            assert!(spec.planned.is_empty());
            assert!(spec.statements.iter().all(|statement| statement.vars.is_empty()));
        }
        let digest = |spec: &GateSpec| crate::kj::gate::statement_digest(spec.origin, &spec.statements[0].rendered);
        assert_ne!(digest(&post), digest(&changed));
        assert_ne!(digest(&post), digest(&error));
        assert_ne!(digest(&post), digest(&pre));
    }

    fn call(tool: &str, arguments: serde_json::Value) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new("builtin.shell"),
            tool: tool.to_string(),
            arguments,
        }
    }

    fn free_names(spec: &GateSpec) -> Vec<String> {
        spec.statements[0]
            .vars
            .iter()
            .filter(|(_, b)| matches!(b, VarBinding::Free))
            .map(|(n, _)| n.clone())
            .collect()
    }

    #[test]
    fn a_shell_write_hook_ask_carries_the_command_as_exec_source() {
        let params = call("shell", serde_json::json!({ "command": " dd if=/dev/zero of=${DEV} \n" }));
        let spec = build_hook_gate_spec("risk-advisory", "d".into(), &params);
        assert_eq!(spec.exec_source.as_deref(), Some("dd if=/dev/zero of=${DEV}"));
        assert_eq!(spec.planned.len(), 1, "the planned statements ride the spec for the env snapshot");
    }

    #[test]
    fn a_shell_hook_ask_captures_separate_stdin() {
        let params = call("shell", serde_json::json!({
            "command": "cat", "stdin": "exact input\n",
        }));
        let spec = build_hook_gate_spec("review", "review input".into(), &params);
        assert_eq!(spec.exec_stdin.as_deref(), Some("exact input\n"));
        assert!(spec.statements[0].rendered.contains("exact input"));
    }

    #[test]
    fn a_shell_write_hook_ask_names_its_free_variables() {
        let params = call(
            "shell",
            serde_json::json!({ "command": "dd if=/dev/zero of=${DEV} && echo \"${FOO}-${DEV}\"" }),
        );
        let spec = build_hook_gate_spec("h", "d".into(), &params);
        assert_eq!(free_names(&spec), vec!["DEV".to_string(), "FOO".to_string()]);
    }

    #[test]
    fn a_non_shell_hook_ask_carries_no_source_and_no_variables() {
        let params = call("edit", serde_json::json!({ "command": "echo ${FOO}", "path": "/x" }));
        let spec = build_hook_gate_spec("h", "d".into(), &params);
        assert_eq!(spec.exec_source, None);
        assert!(spec.planned.is_empty());
        assert!(spec.statements[0].vars.is_empty());
    }

    /// The approval worker runs a stored source in the kernel's own shell, so
    /// only a call to one of those shells stores one: the instance and the tool
    /// must name the same shell.
    #[test]
    fn only_the_kernels_own_shells_store_a_source() {
        let mut wrong = Vec::new();
        for (instance, tool, stores) in [
            ("builtin.shell", "shell", true),
            ("builtin.shell_readonly", "shell_readonly", true),
            ("builtin.shell", "shell_readonly", false),
            ("builtin.shell_readonly", "shell", false),
            ("svc", "shell", false),
            ("svc", "shell_readonly", false),
        ] {
            let params = KernelCallParams {
                instance: InstanceId::new(instance),
                ..call(tool, serde_json::json!({ "command": "cat", "stdin": "input" }))
            };
            let spec = build_hook_gate_spec("h", "d".into(), &params);
            assert!(spec.statements[0].rendered.contains("cat"), "the reviewer still reads the call");
            if (spec.exec_source.is_some(), spec.exec_stdin.is_some()) != (stores, stores) {
                wrong.push(format!("{instance}.{tool} stored {:?}", spec.exec_source));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_unparseable_shell_command_carries_no_source() {
        let params = call("shell", serde_json::json!({ "command": "echo ${" }));
        let spec = build_hook_gate_spec("h", "d".into(), &params);
        assert_eq!(spec.exec_source, None);
        assert!(spec.planned.is_empty());
    }
}
