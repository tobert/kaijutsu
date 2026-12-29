//! Bridges ACP `session/request_permission` requests to Kaijutsu's approval ledger.

use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome,
};
use kaijutsu_client::ActorHandle;
use kaijutsu_types::{AskStatus, ContextId};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Select the best option ID for an allow or deny outcome by `kind`.
pub fn select_permission_outcome(
    options: &[PermissionOption],
    allow: bool,
) -> RequestPermissionOutcome {
    let preferred = if allow {
        [PermissionOptionKind::AllowOnce, PermissionOptionKind::AllowAlways]
    } else {
        [PermissionOptionKind::RejectOnce, PermissionOptionKind::RejectAlways]
    };
    preferred
        .iter()
        .find_map(|kind| {
            options
                .iter()
                .find(|opt| opt.kind == *kind)
                .map(|opt| RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(opt.option_id.clone())))
        })
        .unwrap_or(RequestPermissionOutcome::Cancelled)
}

/// Evaluate one ACP permission request via `kj session gate-tool` and, if
/// pending, wait on the approval ledger until decided or cancelled.
pub async fn handle_permission_request(
    actor: &ActorHandle,
    context_id: ContextId,
    instance: &str,
    req: &RequestPermissionRequest,
    cancel: CancellationToken,
    shutdown: CancellationToken,
) -> RequestPermissionResponse {
    let tool = req
        .tool_call
        .fields
        .name
        .as_deref()
        .or(req.tool_call.fields.title.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let description = req
        .tool_call
        .fields
        .title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(tool);
    let args_value = req
        .tool_call
        .fields
        .raw_input
        .clone()
        .unwrap_or_else(|| json!({}));
    let args_json = serde_json::to_string(&args_value).unwrap_or_else(|_| "{}".to_string());

    let mut argv = vec![
        "session".to_string(),
        "gate-tool".to_string(),
        "--instance".to_string(),
        instance.to_string(),
        "--tool".to_string(),
        tool.to_string(),
        "--args-json".to_string(),
        args_json,
        "--description".to_string(),
        description.to_string(),
    ];
    append_cycle_flags(&mut argv, req.meta.as_ref());

    let result = match actor.execute_kj_quiet(context_id, argv.clone()).await {
        Ok(res) if res.exit_code == 0 => res,
        Ok(res) => {
            let detail = if res.stderr.trim().is_empty() { &res.stdout } else { &res.stderr };
            tracing::warn!(instance, tool, detail = %detail.trim(), "kj session gate-tool refused; denying");
            return RequestPermissionResponse::new(select_permission_outcome(&req.options, false));
        }
        Err(err) => {
            tracing::warn!(instance, tool, error = %err, "kj session gate-tool failed; denying");
            return RequestPermissionResponse::new(select_permission_outcome(&req.options, false));
        }
    };

    let data = result.data.unwrap_or(Value::Null);
    let verdict = data.get("verdict").and_then(Value::as_str).unwrap_or("unavailable");
    match verdict {
        "allowed" => RequestPermissionResponse::new(select_permission_outcome(&req.options, true)),
        "denied" | "unavailable" => {
            let reason = data.get("reason").and_then(Value::as_str).unwrap_or("");
            tracing::info!(
                instance,
                tool,
                verdict,
                reason,
                "permission gate declined tool call"
            );
            RequestPermissionResponse::new(select_permission_outcome(&req.options, false))
        }
        "pending" => {
            let Some(ask_id) = data.get("ask_id").and_then(Value::as_str) else {
                tracing::warn!(instance, tool, "pending gate-tool verdict had no ask_id; denying");
                return RequestPermissionResponse::new(select_permission_outcome(&req.options, false));
            };
            let decided = wait_for_ask_decision(actor, context_id, ask_id, &req.options, cancel, shutdown).await;
            let outcome = match decided {
                AskDecision::Allowed => {
                    // Re-invoke `gate-tool` so the kernel redeems and consumes
                    // the single-use allow before granting permission.
                    match actor.execute_kj_quiet(context_id, argv).await {
                        Ok(res) if res.exit_code == 0 => {
                            let v = res
                                .data
                                .as_ref()
                                .and_then(|d| d.get("verdict"))
                                .and_then(Value::as_str);
                            if v == Some("allowed") {
                                select_permission_outcome(&req.options, true)
                            } else {
                                tracing::warn!(
                                    instance, tool, ask_id, verdict = ?v,
                                    "one-time allow redemption did not return allowed; denying"
                                );
                                select_permission_outcome(&req.options, false)
                            }
                        }
                        Ok(res) => {
                            tracing::warn!(instance, tool, ask_id, exit = res.exit_code, "one-time allow redemption failed; denying");
                            select_permission_outcome(&req.options, false)
                        }
                        Err(err) => {
                            tracing::warn!(instance, tool, ask_id, error = %err, "one-time allow redemption error; denying");
                            select_permission_outcome(&req.options, false)
                        }
                    }
                }
                AskDecision::Denied => select_permission_outcome(&req.options, false),
                AskDecision::Cancelled => RequestPermissionOutcome::Cancelled,
            };
            RequestPermissionResponse::new(outcome)
        }
        other => {
            tracing::warn!(instance, tool, verdict = other, "unknown gate-tool verdict; denying");
            RequestPermissionResponse::new(select_permission_outcome(&req.options, false))
        }
    }
}

enum AskDecision {
    Allowed,
    Denied,
    Cancelled,
}

async fn wait_for_ask_decision(
    actor: &ActorHandle,
    context_id: ContextId,
    ask_id: &str,
    _options: &[PermissionOption],
    cancel: CancellationToken,
    shutdown: CancellationToken,
) -> AskDecision {
    let mut ledger_rx = actor.ledger();

    // Check immediately in case the ask was decided before we subscribed.
    if let Some(outcome) = check_ask_status(actor, ask_id).await {
        return outcome;
    }

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                abandon_ask(actor, context_id, ask_id).await;
                return AskDecision::Cancelled;
            }
            () = shutdown.cancelled() => {
                abandon_ask(actor, context_id, ask_id).await;
                return AskDecision::Cancelled;
            }
            changed = ledger_rx.changed() => {
                if changed.is_err() {
                    abandon_ask(actor, context_id, ask_id).await;
                    return AskDecision::Cancelled;
                }
                let still_open = ledger_rx.borrow().open.contains_key(ask_id);
                if !still_open
                    && let Some(outcome) = check_ask_status(actor, ask_id).await
                {
                    return outcome;
                }
            }
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                if let Some(outcome) = check_ask_status(actor, ask_id).await {
                    return outcome;
                }
            }
        }
    }
}

async fn check_ask_status(
    actor: &ActorHandle,
    ask_id: &str,
) -> Option<AskDecision> {
    match actor.get_ask(ask_id.to_string()).await {
        Ok(Some(detail)) => match detail.summary.status {
            AskStatus::Pending | AskStatus::Claimed => None,
            AskStatus::Allowed => Some(AskDecision::Allowed),
            AskStatus::Denied | AskStatus::Expired | AskStatus::Abandoned => {
                Some(AskDecision::Denied)
            }
        },
        Ok(None) => Some(AskDecision::Cancelled),
        Err(err) => {
            tracing::warn!(ask_id, error = %err, "failed to read ask status from kernel");
            None
        }
    }
}

/// Extract upstream ask-chain and waiting-turn markers from ACP
/// `session/request_permission` `_meta` and append them as `--ask-chain` /
/// `--visited-turn` flags for `kj session gate-tool`.
pub fn append_cycle_flags(
    argv: &mut Vec<String>,
    meta: Option<&agent_client_protocol::v1::schema::Meta>,
) {
    let Some(meta) = meta else { return };
    fn push_list(argv: &mut Vec<String>, flag: &str, val: Option<&Value>) {
        let Some(items) = val.and_then(Value::as_array) else { return };
        for item in items.iter().filter_map(Value::as_str) {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                argv.push(flag.to_string());
                argv.push(trimmed.to_string());
            }
        }
    }
    if let Some(kj) = meta.get("kaijutsu").and_then(Value::as_object) {
        if let Some(ask_id) = kj.get("askId").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            argv.push("--ask-chain".to_string());
            argv.push(ask_id.to_string());
        }
        push_list(argv, "--ask-chain", kj.get("pendingAskChain"));
        push_list(argv, "--visited-turn", kj.get("visitedWaitingTurns"));
    }
    if let Some(causal) = meta.get("io.kaijutsu.v1.causal").and_then(Value::as_object) {
        push_list(argv, "--ask-chain", causal.get("pending_ask_chain"));
        push_list(argv, "--visited-turn", causal.get("visited_waiting_turns"));
    }
}

async fn abandon_ask(actor: &ActorHandle, context_id: ContextId, ask_id: &str) {
    let argv = vec![
        "session".to_string(),
        "abandon-ask".to_string(),
        "--ask-id".to_string(),
        ask_id.to_string(),
    ];
    if let Err(err) = actor.execute_kj_quiet(context_id, argv).await {
        tracing::warn!(ask_id, error = %err, "failed to abandon ask after cancellation");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(id: &str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption::new(id.to_string(), id, kind)
    }

    #[test]
    fn prefers_once_over_always_and_cancels_when_missing() {
        let options = vec![
            opt("aa", PermissionOptionKind::AllowAlways),
            opt("ao", PermissionOptionKind::AllowOnce),
            opt("ra", PermissionOptionKind::RejectAlways),
            opt("ro", PermissionOptionKind::RejectOnce),
        ];
        match select_permission_outcome(&options, true) {
            RequestPermissionOutcome::Selected(sel) => assert_eq!(sel.option_id.0.as_ref(), "ao"),
            other => panic!("expected Selected(ao), got {other:?}"),
        }
        match select_permission_outcome(&options, false) {
            RequestPermissionOutcome::Selected(sel) => assert_eq!(sel.option_id.0.as_ref(), "ro"),
            other => panic!("expected Selected(ro), got {other:?}"),
        }
        assert!(matches!(
            select_permission_outcome(&[], true),
            RequestPermissionOutcome::Cancelled
        ));
    }

    #[test]
    fn append_cycle_flags_forwards_kaijutsu_and_causal_meta() {
        let mut argv = vec!["session".into(), "gate-tool".into()];
        let meta = json!({
            "kaijutsu": {
                "askId": "ask-1",
                "pendingAskChain": ["ask-0"],
                "visitedWaitingTurns": ["kernel-a:ctx-1"]
            },
            "io.kaijutsu.v1.causal": {
                "pending_ask_chain": ["ask-2"],
                "visited_waiting_turns": ["kernel-b:ctx-2"]
            }
        })
        .as_object()
        .cloned();
        append_cycle_flags(&mut argv, meta.as_ref());
        assert_eq!(
            argv,
            vec![
                "session",
                "gate-tool",
                "--ask-chain",
                "ask-1",
                "--ask-chain",
                "ask-0",
                "--visited-turn",
                "kernel-a:ctx-1",
                "--ask-chain",
                "ask-2",
                "--visited-turn",
                "kernel-b:ctx-2",
            ]
        );
    }
}
