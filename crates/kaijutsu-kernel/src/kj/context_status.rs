//! `kj context status`: bounded multi-context status in one read-only call.
//!
//! Returns one compact row per target context: placement (`kernel` or `client`),
//! activity (`running`, `idle`, or `client-driven`), holds, pending and
//! answerable asks, context-window fill, last stop reason, and latest shell
//! receipt. Never prints env vars, transcripts, or command bodies.

use std::collections::{HashMap, HashSet};

use kaijutsu_types::{ContentType, ContextId};
use rusqlite::OptionalExtension;

use crate::kernel_db::{ContextPlacement, KernelDb};

use super::refs::{parse_context_ref, resolve_context_ref};
use super::{KjCaller, KjDispatcher, KjResult};

struct LastOp {
    operation_id: String,
    status: &'static str,
    age_secs: i64,
}

fn latest_operation(db: &KernelDb, context: ContextId, now_ms: i64) -> Result<Option<LastOp>, String> {
    let row: Option<(String, i64, Option<i64>, Option<String>, Option<String>)> = db
        .conn_for_ledger()
        .query_row(
            "SELECT operation_id, created_at, completed_at, ask_id, envelope_json
             FROM shell_operations
             WHERE context_id = ?1
             ORDER BY created_at DESC, operation_id DESC
             LIMIT 1",
            [context.as_bytes().as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| format!("shell operations: {e}"))?;
    let Some((operation_id, created_at, completed_at, ask_id, envelope_json)) = row else {
        return Ok(None);
    };
    let status = if completed_at.is_some() {
        let errored = envelope_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<kaijutsu_types::shell_envelope::ShellEnvelope>(s).ok())
            .is_some_and(|env| env.is_error());
        if errored { "error" } else { "done" }
    } else if ask_id.is_some() {
        "waiting"
    } else {
        "running"
    };
    let stamp = completed_at.unwrap_or(created_at);
    let age_secs = ((now_ms - stamp).max(0)) / 1000;
    Ok(Some(LastOp { operation_id, status, age_secs }))
}

fn format_age(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

impl KjDispatcher {
    pub(super) fn context_status(
        &self,
        contexts: &[String],
        supervisor: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let now_ms = kaijutsu_types::now_millis() as i64;
        let db = self.kernel_db().lock();

        // Gather targets in order, deduplicating resolved context IDs while
        // preserving missing/ambiguous refs as per-row errors.
        let mut targets: Vec<Result<ContextId, (String, String)>> = Vec::new();
        let mut seen: HashSet<ContextId> = HashSet::new();

        if let Some(supervisor_ref) = supervisor {
            let parsed = parse_context_ref(supervisor_ref);
            let resolved = resolve_context_ref(&parsed, caller, &db);
            match resolved {
                Ok(supervisor_id) => match db.list_actors(supervisor_id) {
                    Ok(actors) => {
                        for a in actors {
                            if seen.insert(a.context_id) {
                                targets.push(Ok(a.context_id));
                            }
                        }
                    }
                    Err(e) => targets.push(Err((supervisor_ref.to_string(), e.to_string()))),
                },
                Err(e) => targets.push(Err((supervisor_ref.to_string(), e))),
            }
        }

        if contexts.is_empty() && supervisor.is_none() {
            match caller.inv.context_id {
                Some(id) => {
                    if seen.insert(id) {
                        targets.push(Ok(id));
                    }
                }
                None => targets.push(Err((".".to_string(), "no current context".to_string()))),
            }
        } else {
            for raw in contexts {
                let parsed = parse_context_ref(raw);
                let resolved = resolve_context_ref(&parsed, caller, &db);
                match resolved {
                    Ok(id) => {
                        if seen.insert(id) {
                            targets.push(Ok(id));
                        }
                    }
                    Err(e) => targets.push(Err((raw.clone(), e))),
                }
            }
        }

        // Pull pending asks once for the whole batch and count per context,
        // separating total pending asks from asks this caller can answer.
        let subject = super::ledger::filter_subject(&db, caller);
        let caller_is_root = db
            .get_character(subject)
            .ok()
            .flatten()
            .is_some_and(|c| c.is_live_root());
        let mut pending_by_ctx: HashMap<ContextId, (usize, usize)> = HashMap::new();
        let ask_filter = kaijutsu_types::AskFilter {
            view: kaijutsu_types::AskView::Queue,
            status: None,
            origin: None,
            since_ms: None,
            limit: None,
        };
        match crate::ledger_view::list_asks(&db, &ask_filter) {
            Ok(listing) => {
                for ask in listing.asks {
                    let Some(ctx_id) = ask.context_id else {
                        continue;
                    };
                    let self_authored = ask.performer.as_ref().map(|p| p.id) == Some(subject);
                    let answerable = !self_authored
                        && (caller_is_root
                            || ask.reviewer.as_ref().map(|p| p.id) == Some(subject)
                            || ask.reviewer.is_none()
                            || ask.lineage_root.as_ref().map(|p| p.id) == Some(subject));
                    let entry = pending_by_ctx.entry(ctx_id).or_insert((0, 0));
                    entry.0 += 1;
                    if answerable {
                        entry.1 += 1;
                    }
                }
            }
            Err(e) => return KjResult::Err(format!("kj context status: could not read pending asks: {e}")),
        }

        let mut lines: Vec<String> = Vec::with_capacity(targets.len());
        let mut rows_json: Vec<serde_json::Value> = Vec::with_capacity(targets.len());
        let mut had_error = false;

        for target in targets {
            match target {
                Err((raw, error)) => {
                    had_error = true;
                    lines.push(format!("ERR  '{raw}': {error}"));
                    rows_json.push(serde_json::json!({
                        "ref": raw,
                        "error": error,
                    }));
                }
                Ok(id) => {
                    let row = match db.get_context(id) {
                        Ok(Some(row)) => row,
                        Ok(None) => {
                            had_error = true;
                            let err = format!("context '{}' not found", id.short());
                            lines.push(format!("ERR  '{}': {err}", id.short()));
                            rows_json.push(serde_json::json!({
                                "context_id": id.to_hex(),
                                "error": err,
                            }));
                            continue;
                        }
                        Err(e) => {
                            had_error = true;
                            let err = e.to_string();
                            lines.push(format!("ERR  '{}': {err}", id.short()));
                            rows_json.push(serde_json::json!({
                                "context_id": id.to_hex(),
                                "error": err,
                            }));
                            continue;
                        }
                    };
                    let placement = match db.context_placement(id) {
                        Ok(p) => p,
                        Err(e) => {
                            had_error = true;
                            let err = e.to_string();
                            lines.push(format!("ERR  '{}': {err}", id.short()));
                            rows_json.push(serde_json::json!({
                                "context_id": id.to_hex(),
                                "error": err,
                            }));
                            continue;
                        }
                    };
                    let performer = row.performer.map(|p| db.name_for(p));
                    let state = format!("{:?}", row.context_state).to_lowercase();
                    let held = db.last_turn_was_refused(id).unwrap_or(false);
                    let paused = row.paused_at.is_some();
                    let turn_in_flight = self.kernel().turn_in_flight(id);
                    // A client-driven context runs no kernel turn, so
                    // `turn_in_flight == false` never means idle.
                    let activity = match placement {
                        ContextPlacement::Client => "client-driven",
                        ContextPlacement::Kernel if turn_in_flight => "running",
                        ContextPlacement::Kernel => "idle",
                    };
                    let last_stop = db
                        .last_conversation_turn(id)
                        .ok()
                        .flatten()
                        .and_then(|t| t.stop_reason);
                    let (pending_asks, answerable_asks) = pending_by_ctx.get(&id).copied().unwrap_or((0, 0));

                    let usage = db.get_context_usage(id).ok().flatten();
                    let used_pct = usage.as_ref().and_then(|u| {
                        let bound = crate::model_resolution::context_model(&db, id).ok()?;
                        let window = match bound {
                            crate::model_resolution::ContextModelLookup::Model(m)
                                if m.backend == u.provider && m.model == u.model =>
                            {
                                m.context_window
                            }
                            _ => None,
                        };
                        crate::kernel_db::context_used_pct(u, window)
                    });

                    let last_op = latest_operation(&db, id, now_ms).ok().flatten();

                    let name = row.label.clone().unwrap_or_else(|| id.short());
                    let who = performer.as_deref().unwrap_or("-");
                    let mut flags = Vec::new();
                    if held {
                        flags.push("held");
                    }
                    if paused {
                        flags.push("paused");
                    }
                    let state_display = if flags.is_empty() {
                        format!("{state}/{activity}")
                    } else {
                        format!("{state}/{activity}({})", flags.join(","))
                    };
                    let ask_display = format!("asks={pending_asks}({answerable_asks})");
                    let pct_display = match used_pct {
                        Some(p) => format!("fill={p:.0}%"),
                        None => "fill=-".to_string(),
                    };
                    let stop_display = last_stop.as_deref().unwrap_or("-");
                    let op_display = match &last_op {
                        Some(op) => {
                            let short_op = op.operation_id.get(..8).unwrap_or(&op.operation_id);
                            format!("op={short_op}:{}:{}", op.status, format_age(op.age_secs))
                        }
                        None => "op=-".to_string(),
                    };
                    lines.push(format!(
                        "{}  {name}  ({who})  {state_display}  {ask_display}  {pct_display}  stop={stop_display}  {op_display}",
                        id.short(),
                    ));
                    rows_json.push(serde_json::json!({
                        "context_id": id.to_hex(),
                        "short_id": id.short(),
                        "label": row.label,
                        "performer": performer,
                        "placement": placement.as_str(),
                        "context_state": state,
                        "activity": activity,
                        "turn_in_flight": turn_in_flight,
                        "held": held,
                        "paused": paused,
                        "pending_asks": pending_asks,
                        "answerable_asks": answerable_asks,
                        "context_used_pct": used_pct,
                        "last_stop_reason": last_stop,
                        "last_operation": last_op.map(|op| serde_json::json!({
                            "operation_id": op.operation_id,
                            "status": op.status,
                            "age_secs": op.age_secs,
                        })),
                    }));
                }
            }
        }

        let body = if lines.is_empty() {
            "no contexts".to_string()
        } else {
            lines.join("\n")
        };
        if had_error {
            KjResult::Err(body)
        } else {
            KjResult::Ok {
                message: body,
                content_type: ContentType::Plain,
                ephemeral: false,
                data: Some(serde_json::Value::Array(rows_json)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::{
        perform_with_rc_dir, register_context, test_caller, test_dispatcher_persistent,
    };
    use kaijutsu_types::{BlockId, PrincipalId};

    #[tokio::test]
    async fn status_distinguishes_kernel_and_client_placement_and_reports_missing_refs() {
        let d = test_dispatcher_persistent().await;
        let caller = test_caller();
        let lead = register_context(&d, Some("lead"), None, caller.inv.principal_id);
        perform_with_rc_dir(&d, lead, "supervisor");
        let caller = crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(caller.inv.principal_id, Some(lead), caller.inv.session_id),
        );

        let worker = register_context(&d, Some("worker-a"), Some(lead), caller.inv.principal_id);
        perform_with_rc_dir(&d, worker, "actor");
        let ext = register_context(&d, Some("ext-cli"), Some(lead), caller.inv.principal_id);
        {
            let db = d.kernel_db().lock();
            let char_id = PrincipalId::new();
            db.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: char_id,
                name: "ext-agent".into(),
                root: false,
                rc_dir: Some("claude".into()),
                console_ctx: None,
                root_ctx: None,
                handoff_ctx: None,
                retired_at: None,
                created_at: kaijutsu_types::now_millis() as i64,
                mcp_hub_ctx: None,
            }).unwrap();
            db.write_context_character_client(ext, char_id, Some(lead)).unwrap();
        }
        // Record a running shell operation on worker-a.
        let cmd_id = BlockId::new(worker, caller.inv.principal_id, 1);
        let out_id = BlockId::new(worker, caller.inv.principal_id, 2);
        let receipt = d
            .kernel()
            .shell_operations()
            .register(worker, caller.inv.principal_id, caller.inv.principal_id, cmd_id, out_id, "echo secret", None)
            .unwrap();

        let res = d.dispatch(&["context", "status", "worker-a", "ext-cli"].map(String::from), &caller).await;
        assert!(res.is_ok(), "{}", res.message());
        // Never leak shell command bodies.
        assert!(!res.message().contains("echo secret"), "{}", res.message());
        let crate::kj::KjResult::Ok { data: Some(data), .. } = &res else {
            panic!("expected Ok with data: {res:?}");
        };
        let rows = data.as_array().expect("json array");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["label"], "worker-a");
        assert_eq!(rows[0]["placement"], "kernel");
        assert_eq!(rows[0]["activity"], "idle");
        assert_eq!(rows[0]["last_operation"]["operation_id"], receipt.operation_id);
        assert_eq!(rows[0]["last_operation"]["status"], "running");
        assert_eq!(rows[1]["label"], "ext-cli");
        assert_eq!(rows[1]["placement"], "client");
        assert_eq!(rows[1]["activity"], "client-driven");

        // --supervisor lists both actors in one call.
        let by_supervisor = d.dispatch(&["context", "status", "--supervisor", "."].map(String::from), &caller).await;
        assert!(by_supervisor.is_ok(), "{}", by_supervisor.message());
        let crate::kj::KjResult::Ok { data: Some(data), .. } = &by_supervisor else {
            panic!("expected Ok with data: {by_supervisor:?}");
        };
        let rows = data.as_array().expect("json array");
        assert_eq!(rows.len(), 2);

        // Missing ref reports individually and exits nonzero while keeping valid rows.
        let mixed = d.dispatch(&["context", "status", "worker-a", "no-such-ctx"].map(String::from), &caller).await;
        assert!(!mixed.is_ok(), "missing ref must fail");
        assert!(mixed.message().contains("worker-a"), "{}", mixed.message());
        assert!(mixed.message().contains("no-such-ctx"), "{}", mixed.message());
    }
}
