//! `kj hook` — administer the broker's hook tables directly without passing
//! through `Broker::call_tool` / `evaluate_phase` (for hook self-lockout
//! recovery, matching `kj mcp` and `kj policy`).
//!
//! `add`/`remove` require `Capability::ConfigWrite`; `list`/`show` are ungated.
//! `<match-json>` holds the match filters, priority and hook id;
//! `<action-json>` uses the `HookActionWire` tagged enum.

use clap::{Parser, Subcommand};
use serde::Deserialize;

use crate::mcp::hook_persist::{entry_to_row, parse_phase, phase_to_str};
use crate::mcp::hook_wire::{HookActionWire, build_hook_action, entry_json, validate_action_for_phase};
use crate::mcp::{
    Capability, GlobPattern, HookAction, HookBody, HookEntry, HookId, HookTable, HookTables,
    McpHookPhase, ToolContent,
};
use kaijutsu_types::{ContextId, PrincipalId};

use super::effect::{Classify, Effect};
use super::{clap_help_for, KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "hook",
    about = "Administer the broker's hook tables directly — never routes through hook evaluation",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct HookArgs {
    #[command(subcommand)]
    command: HookCommand,
}

#[derive(Subcommand, Debug)]
enum HookCommand {
    /// List every persisted hook (optionally filtered to one phase).
    List {
        /// pre_call | post_call | on_error | on_notification | list_tools
        #[arg(long)]
        phase: Option<String>,
    },
    /// Show the full detail of one hook entry.
    Show {
        /// Hook id
        hook_id: String,
    },
    /// Remove a hook by id. Idempotent — an unknown id is not an error.
    Remove {
        /// Hook id
        hook_id: String,
    },
    // Concurrent context creates and delete-then-insert races are handled by atomic upsert.
    /// Register a new hook entry.
    Add {
        /// Hook phase (e.g. pre_call, post_call).
        phase: String,
        /// JSON object with optional match filters.
        match_json: String,
        /// JSON action, one of `{"type":"deny","reason":"..."}`, `{"type":"ask","description":"..."}`,
        /// `{"type":"log","level":"info","target":"..."}`, `{"type":"kaish","body":"..."}`,
        /// `{"type":"kaish_path","path":"..."}`,
        /// `{"type":"short_circuit","result_text":"...","is_error":false}`, or
        /// `{"type":"builtin_invoke","name":"tracing_audit"}`. A `kaish` body continues on
        /// exit 0, asks for approval on 3, 124 or a runtime fault, and denies on other exits.
        /// `kaish_path` is read at each fire.
        /// `list_tools` accepts only `deny` and `log`.
        action_json: String,
    },
}

/// The `<match-json>` payload for `kj hook add`. All-optional, `deny_unknown_fields` so a typo'd key fails loud
/// rather than silently matching nothing.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookAddMatch {
    match_instance: Option<String>,
    match_tool: Option<String>,
    match_context: Option<String>,
    match_principal: Option<String>,
    priority: Option<i32>,
    hook_id: Option<String>,
}

impl KjDispatcher {
    pub(crate) async fn dispatch_hook(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return clap_help_for::<HookArgs>();
        }
        let parsed = match super::try_parse_cached::<HookArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), kaijutsu_types::ContentType::Plain);
                }
                return KjResult::Err(format!("kj hook: {e}"));
            }
        };

        // `add`/`remove` mutate broker-wide hook tables — the same authority
        // tier as `kj mcp reload` (materializing mcp.toml as running
        // processes) and the SQL-native model verbs (`kj backend`/`alias`), so they're gated on the same capability rather than a
        // bespoke one.
        // `list`/`show` are reads. This is `kj`'s OWN loadout check
        // (`require_cap`) — a third enforcement surface, independent of and
        // never routing through the broker's `evaluate_phase`, which is the
        // entire point of this verb existing.
        if matches!(parsed.command, HookCommand::Add { .. } | HookCommand::Remove { .. })
            && let Err(denied) = self.require_cap(caller, Capability::ConfigWrite, "hook")
        {
            return denied;
        }

        match parsed.command {
            HookCommand::List { phase } => self.hook_list(phase.as_deref()).await,
            HookCommand::Show { hook_id } => self.hook_show(&hook_id).await,
            HookCommand::Remove { hook_id } => self.hook_remove(&hook_id).await,
            HookCommand::Add {
                phase,
                match_json,
                action_json,
            } => self.hook_add(&phase, &match_json, &action_json).await,
        }
    }

    async fn hook_list(&self, phase_filter: Option<&str>) -> KjResult {
        let filter = match phase_filter {
            Some(s) => match parse_phase(s) {
                Some(p) => Some(p),
                None => return KjResult::Err(format!("kj hook list: unknown phase '{s}'")),
            },
            None => None,
        };

        let hooks = self.kernel().broker().hooks().read().await;
        let mut rows: Vec<(McpHookPhase, &HookEntry)> = Vec::new();
        for (phase, table) in phase_tables(&hooks) {
            if let Some(f) = filter
                && f != phase
            {
                continue;
            }
            for entry in &table.entries {
                rows.push((phase, entry));
            }
        }

        if rows.is_empty() {
            return KjResult::ok_with_data(
                "(no hooks registered)".to_string(),
                serde_json::Value::Array(Vec::new()),
            );
        }

        let data = serde_json::Value::Array(
            rows.iter()
                .map(|(_, e)| serde_json::Value::String(e.id.0.clone()))
                .collect(),
        );
        let lines: Vec<String> = rows
            .iter()
            .map(|(phase, e)| {
                let j = entry_json(*phase, e, false);
                let action_kind = j["action"]["type"].as_str().unwrap_or("?");
                let inst = j["match_instance"].as_str().unwrap_or("*");
                let tool = j["match_tool"].as_str().unwrap_or("*");
                format!(
                    "  {} [{}] prio={} match={inst}:{tool} action={action_kind}",
                    e.id.0,
                    phase_to_str(*phase),
                    e.priority,
                )
            })
            .collect();
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    async fn hook_show(&self, hook_id: &str) -> KjResult {
        let hooks = self.kernel().broker().hooks().read().await;
        for (phase, table) in phase_tables(&hooks) {
            if let Some(entry) = table.entries.iter().find(|e| e.id.0 == hook_id) {
                let json = entry_json(phase, entry, true);
                let msg = serde_json::to_string_pretty(&json)
                    .unwrap_or_else(|_| format!("hook {hook_id}"));
                return KjResult::ok_with_data(msg, json);
            }
        }
        KjResult::Err(format!("kj hook show: no hook with id '{hook_id}'"))
    }

    async fn hook_remove(&self, hook_id: &str) -> KjResult {
        let broker = self.kernel().broker();
        // Durable delete FIRST: surface a failed write as an error rather than diverging the
        // in-memory mirror from what a restart would rehydrate.
        if let Err(e) = broker.persist_hook_delete(hook_id).await {
            return KjResult::Err(format!(
                "kj hook remove: failed to persist delete of {hook_id}: {e}"
            ));
        }
        let removed = {
            let mut hooks = broker.hooks().write().await;
            let drop_id = |table: &mut HookTable| -> bool {
                let before = table.entries.len();
                table.entries.retain(|e| e.id.0 != hook_id);
                table.entries.len() != before
            };
            let mut any = false;
            any |= drop_id(&mut hooks.pre_call);
            any |= drop_id(&mut hooks.post_call);
            any |= drop_id(&mut hooks.on_error);
            any |= drop_id(&mut hooks.on_notification);
            any |= drop_id(&mut hooks.list_tools);
            any
        };
        let data = serde_json::json!({ "hook_id": hook_id, "removed": removed });
        let msg = if removed {
            format!("hook '{hook_id}' removed")
        } else {
            format!("hook '{hook_id}' not found (nothing to remove)")
        };
        KjResult::ok_with_data(msg, data)
    }

    async fn hook_add(&self, phase_str: &str, match_json: &str, action_json: &str) -> KjResult {
        let phase = match parse_phase(phase_str) {
            Some(p) => p,
            None => return KjResult::Err(format!("kj hook add: unknown phase '{phase_str}'")),
        };
        let m: HookAddMatch = match serde_json::from_str(match_json) {
            Ok(m) => m,
            Err(e) => return KjResult::Err(format!("kj hook add: invalid match JSON: {e}")),
        };
        let action_wire: HookActionWire = match serde_json::from_str(action_json) {
            Ok(a) => a,
            Err(e) => return KjResult::Err(format!("kj hook add: invalid action JSON: {e}")),
        };
        if let Err(e) = validate_action_for_phase(phase, &action_wire) {
            return KjResult::Err(format!("kj hook add: {e}"));
        }

        let match_context = match m.match_context.as_deref().map(ContextId::parse).transpose() {
            Ok(c) => c,
            Err(e) => {
                return KjResult::Err(format!("kj hook add: invalid match_context: {e}"));
            }
        };
        let match_principal = match m
            .match_principal
            .as_deref()
            .map(PrincipalId::parse)
            .transpose()
        {
            Ok(p) => p,
            Err(e) => {
                return KjResult::Err(format!("kj hook add: invalid match_principal: {e}"));
            }
        };

        let broker = self.kernel().broker();
        let action = match build_hook_action(broker, action_wire) {
            Ok(a) => a,
            Err(e) => return KjResult::Err(format!("kj hook add: {e}")),
        };
        let id = m.hook_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let entry = HookEntry {
            id: HookId(id.clone()),
            match_instance: m.match_instance.map(GlobPattern),
            match_tool: m.match_tool.map(GlobPattern),
            match_context,
            match_principal,
            kaish_script_id: None,
            action,
            priority: m.priority.unwrap_or(0),
        };

        // Idempotency on `hook_id`: `hooks.hook_id` is the DB's PRIMARY KEY
        // (`kernel_db.rs`). Hold the in-memory table's write lock across the
        // WHOLE check-decide-persist-mirror sequence below rather than
        // releasing it between the lookup and the write — two concurrent
        // `add`s for the same id (an ordinary event: rc re-runs `kj hook
        // add` on every context create) would otherwise both observe "no
        // existing entry" before either has written, and the second
        // durable write would collide with the first instead of resolving
        // to a no-op or a clean replace.
        let mut hooks_w = broker.hooks().write().await;
        let existing = find_entry_by_id(&hooks_w, &id).map(|(p, e)| (p, e.clone()));
        if let Some((existing_phase, existing_entry)) = &existing
            && *existing_phase == phase
            && hook_entry_equivalent(existing_entry, &entry)
        {
            let data = serde_json::json!({ "hook_id": id, "replaced": false });
            return KjResult::ok_with_data(
                format!(
                    "hook '{id}' already present on phase {phase_str} with the same \
                     shape (no-op)"
                ),
                data,
            );
        }
        let replaced = existing.is_some();

        // Durable store is a single atomic upsert — not a bare INSERT (which
        // errors on a PRIMARY KEY collision), and not a delete followed by an insert
        // (a write that fails midway would lose a row that was already
        // there). Either the whole write lands or nothing changes.
        let row = entry_to_row(phase, &entry);
        if let Err(e) = self.kernel_db().lock().upsert_hook(&row) {
            return KjResult::Err(format!("kj hook add: failed to persist hook {id}: {e}"));
        }

        // Mirror update, still under the same write lock: drop any stale
        // entry for this id from every phase table (it may have lived under
        // a different phase before this replace) and push the fresh one.
        hooks_w.pre_call.entries.retain(|e| e.id.0 != id);
        hooks_w.post_call.entries.retain(|e| e.id.0 != id);
        hooks_w.on_error.entries.retain(|e| e.id.0 != id);
        hooks_w.on_notification.entries.retain(|e| e.id.0 != id);
        hooks_w.list_tools.entries.retain(|e| e.id.0 != id);
        phase_table_mut(&mut hooks_w, phase).entries.push(entry);
        drop(hooks_w);

        let data = serde_json::json!({ "hook_id": id, "replaced": replaced });
        let verb = if replaced { "replaced" } else { "added" };
        KjResult::ok_with_data(format!("hook '{id}' {verb} on phase {phase_str}"), data)
    }
}

/// Find a hook entry by id across every phase table — `hook_id` is a
/// single PRIMARY KEY spanning all phases, not scoped per phase, so a
/// caller checking for a collision must search all five the same way
/// `hook_show`/`hook_remove` already do.
fn find_entry_by_id<'a>(
    hooks: &'a HookTables,
    id: &str,
) -> Option<(McpHookPhase, &'a HookEntry)> {
    phase_tables(hooks)
        .into_iter()
        .find_map(|(phase, table)| table.entries.iter().find(|e| e.id.0 == id).map(|e| (phase, e)))
}

/// Whether two entries (assumed to share an id) are the same request in
/// every field that matters to evaluation — match criteria, priority, and
/// action. `kaish_script_id` is provenance metadata, not evaluated
/// behavior, so it is deliberately excluded: re-adding the same inline
/// body from a different (or no) script reference is still the same hook.
fn hook_entry_equivalent(a: &HookEntry, b: &HookEntry) -> bool {
    glob_eq(&a.match_instance, &b.match_instance)
        && glob_eq(&a.match_tool, &b.match_tool)
        && a.match_context == b.match_context
        && a.match_principal == b.match_principal
        && a.priority == b.priority
        && action_equivalent(&a.action, &b.action)
}

fn glob_eq(a: &Option<GlobPattern>, b: &Option<GlobPattern>) -> bool {
    a.as_ref().map(|g| &g.0) == b.as_ref().map(|g| &g.0)
}

/// `HookAction`/`HookBody` derive no `PartialEq` — `HookBody::Builtin`
/// carries an `Arc<dyn Hook>`, which cannot be compared — so this compares
/// the fields that describe a request's SHAPE rather than the trait
/// object's identity. Two `Builtin` actions naming the same registry key
/// are equivalent regardless of which `Arc` the registry happened to hand
/// back.
fn action_equivalent(a: &HookAction, b: &HookAction) -> bool {
    match (a, b) {
        (HookAction::Invoke(HookBody::Builtin { name: n1, .. }), HookAction::Invoke(HookBody::Builtin { name: n2, .. })) => {
            n1 == n2
        }
        (HookAction::Invoke(HookBody::Kaish(s1)), HookAction::Invoke(HookBody::Kaish(s2))) => {
            s1 == s2
        }
        (HookAction::Invoke(HookBody::KaishPath(p1)), HookAction::Invoke(HookBody::KaishPath(p2))) => {
            p1 == p2
        }
        (HookAction::ShortCircuit(r1), HookAction::ShortCircuit(r2)) => {
            r1.is_error == r2.is_error && short_circuit_text(r1) == short_circuit_text(r2)
        }
        (HookAction::Deny(r1), HookAction::Deny(r2)) => r1 == r2,
        (HookAction::Log(l1), HookAction::Log(l2)) => {
            l1.target == l2.target && l1.level == l2.level
        }
        (HookAction::Ask(s1), HookAction::Ask(s2)) => s1.description == s2.description,
        _ => false,
    }
}

fn short_circuit_text(result: &crate::mcp::KernelToolResult) -> Option<&str> {
    result.content.iter().find_map(|c| match c {
        ToolContent::Text(s) => Some(s.as_str()),
        _ => None,
    })
}

fn phase_tables(hooks: &HookTables) -> [(McpHookPhase, &HookTable); 5] {
    [
        (McpHookPhase::PreCall, &hooks.pre_call),
        (McpHookPhase::PostCall, &hooks.post_call),
        (McpHookPhase::OnError, &hooks.on_error),
        (McpHookPhase::OnNotification, &hooks.on_notification),
        (McpHookPhase::ListTools, &hooks.list_tools),
    ]
}

fn phase_table_mut(hooks: &mut HookTables, phase: McpHookPhase) -> &mut HookTable {
    match phase {
        McpHookPhase::PreCall => &mut hooks.pre_call,
        McpHookPhase::PostCall => &mut hooks.post_call,
        McpHookPhase::OnError => &mut hooks.on_error,
        McpHookPhase::OnNotification => &mut hooks.on_notification,
        McpHookPhase::ListTools => &mut hooks.list_tools,
    }
}

// Verb class: kj/effect.rs
impl Classify for HookArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for HookCommand {
    fn effect(&self) -> Effect {
        match self {
            HookCommand::List { .. } | HookCommand::Show { .. } => Effect::Read,
            // `remove` mutates the broker's hook tables but does not test
            // `caller.confirmed` — idempotent, no latch — so it classifies
            // Write despite the TOML's "data-critical" severity rung.
            HookCommand::Remove { .. } | HookCommand::Add { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::kj::test_helpers;
    use crate::mcp::context::CallContext;
    use crate::mcp::types::KernelCallParams;
    use crate::mcp::InstanceId;
    use kaijutsu_types::RefusalKind;
    use tokio_util::sync::CancellationToken;

    fn s(x: &str) -> String {
        x.to_string()
    }

    async fn dispatcher_with_builtin_servers() -> Arc<crate::kj::KjDispatcher> {
        let d = Arc::new(test_helpers::test_dispatcher().await);
        let store = d.block_store().clone();
        let file_cache = d.kernel().file_cache().clone();
        d.kernel()
            .register_builtin_mcp_servers(store, file_cache, None, d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        d
    }

    fn list_call() -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new("builtin.block"),
            tool: "block_list".into(),
            arguments: serde_json::json!({}),
        }
    }

    /// `kj hook remove` recovers from a `PreCall Deny("*")` self-lockout without
    /// entering `Broker::call_tool`/`evaluate_phase`.
    #[tokio::test]
    async fn hook_remove_recovers_from_self_lockout() {
        let d = dispatcher_with_builtin_servers().await;
        let caller = test_helpers::test_caller(); // privileged: bypasses require_cap,
        // mirroring the rc lifecycle's trusted control plane — the same
        // bypass `require_cap`'s doc says a recovery path may rely on.

        // A real kernel refuses an unbound `CallContext` before hook
        // evaluation, so bind the instance the call targets.
        let mcp_ctx = test_helpers::register_context(
            &d,
            None,
            None,
            kaijutsu_types::PrincipalId::system(),
        );
        d.kernel()
            .broker()
            .set_binding(
                mcp_ctx,
                crate::mcp::ContextToolBinding::with_instances(vec![InstanceId::new(
                    "builtin.block",
                )]),
            )
            .await.unwrap();
        let call_ctx = CallContext::new(
            kaijutsu_types::PrincipalId::new(),
            mcp_ctx,
            kaijutsu_types::SessionId::new(),
            d.kernel_id(),
        );

        let added = d
            .dispatch_hook(
                &[
                    s("add"),
                    s("pre_call"),
                    s(r#"{"match_instance":"*","hook_id":"lockout"}"#),
                    s(r#"{"type":"deny","reason":"locked out"}"#),
                ],
                &caller,
            )
            .await;
        assert!(added.is_ok(), "{added:?}");

        let err = d
            .kernel()
            .broker()
            .call_tool(list_call(), &call_ctx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.is_refusal_from(RefusalKind::Denied, "lockout"),
            "expected the broker path to be locked out before recovery, got {err:?}",
        );

        let result = d
            .dispatch_hook(&[s("remove"), s("lockout")], &caller)
            .await;
        assert!(result.is_ok(), "kj hook remove failed: {result:?}");

        let ok = d
            .kernel()
            .broker()
            .call_tool(list_call(), &call_ctx, CancellationToken::new())
            .await;
        assert!(ok.is_ok(), "the broker path should be recovered, got {ok:?}");
    }

    /// `*` does not imply `config-write`, so a context holding only `*` cannot
    /// add or remove hooks.
    #[tokio::test]
    async fn star_binding_without_config_write_cannot_add_or_remove() {
        let d = dispatcher_with_builtin_servers().await;
        let ctx = test_helpers::register_context(&d, None, None, kaijutsu_types::PrincipalId::system());
        d.kernel()
            .broker()
            .set_binding(
                ctx,
                crate::mcp::ContextToolBinding {
                    all_instances: true,
                    all_facades: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let caller = test_helpers::performer_caller(&d, ctx);
        let seeded = d
            .dispatch_hook(
                &[s("add"), s("pre_call"), s(r#"{"hook_id":"guard"}"#), s(r#"{"type":"deny","reason":"no"}"#)],
                &test_helpers::test_caller(),
            )
            .await;
        assert!(seeded.is_ok(), "{seeded:?}");

        for argv in [
            vec![s("add"), s("pre_call"), s("{}"), s(r#"{"type":"log","level":"info"}"#)],
            vec![s("remove"), s("guard")],
        ] {
            let result = d.dispatch_hook(&argv, &caller).await;
            assert!(
                matches!(&result, KjResult::Err(m) if m.contains("config-write")),
                "{argv:?}: {result:?}"
            );
        }
        let hooks = d.kernel().broker().hooks().read().await;
        assert_eq!(hooks.pre_call.entries.len(), 1);
        assert_eq!(hooks.pre_call.entries[0].id.0, "guard");
    }

    async fn add(d: &crate::kj::KjDispatcher, phase: &str, id: &str, action: &str) -> KjResult {
        d.dispatch_hook(
            &[s("add"), s(phase), format!(r#"{{"hook_id":"{id}"}}"#), s(action)],
            &test_helpers::test_caller(),
        )
        .await
    }

    async fn show(d: &crate::kj::KjDispatcher, id: &str) -> serde_json::Value {
        match d.dispatch_hook(&[s("show"), s(id)], &test_helpers::test_caller()).await {
            KjResult::Ok { data: Some(data), .. } => data,
            other => panic!("show {id}: {other:?}"),
        }
    }

    #[tokio::test]
    async fn add_rejects_an_unknown_builtin() {
        let d = test_helpers::test_dispatcher().await;
        let result = add(&d, "pre_call", "bad", r#"{"type":"builtin_invoke","name":"nope"}"#).await;
        assert!(matches!(&result, KjResult::Err(m) if m.contains("unknown builtin hook 'nope'")), "{result:?}");
        assert!(d.kernel().broker().hooks().read().await.pre_call.entries.is_empty());
    }

    #[tokio::test]
    async fn list_tools_accepts_only_deny_and_log() {
        let d = test_helpers::test_dispatcher().await;
        for action in [
            r#"{"type":"builtin_invoke","name":"tracing_audit"}"#,
            r#"{"type":"short_circuit","result_text":"nope"}"#,
            r#"{"type":"kaish","body":"true"}"#,
            r#"{"type":"kaish_path","path":"/config/x.kai"}"#,
            r#"{"type":"ask"}"#,
        ] {
            let result = add(&d, "list_tools", "refused", action).await;
            assert!(matches!(&result, KjResult::Err(m) if m.contains("list-filter")), "{action}: {result:?}");
        }
        for (id, action) in [
            ("deny", r#"{"type":"deny","reason":"hidden"}"#),
            ("log", r#"{"type":"log","level":"warn"}"#),
        ] {
            let result = add(&d, "list_tools", id, action).await;
            assert!(result.is_ok(), "{action}: {result:?}");
        }
        assert_eq!(d.kernel().broker().hooks().read().await.list_tools.entries.len(), 2);
    }

    /// `show` returns the detail `list` leaves out, and `list --phase` filters.
    #[tokio::test]
    async fn show_returns_body_detail_and_list_filters_by_phase() {
        let d = test_helpers::test_dispatcher().await;
        let body = format!("echo {}", "x".repeat(100));
        let kaish = serde_json::json!({ "type": "kaish", "body": body }).to_string();
        assert!(add(&d, "pre_call", "body", &kaish).await.is_ok());
        assert!(add(&d, "post_call", "ask", r#"{"type":"ask","description":"check"}"#).await.is_ok());

        assert_eq!(show(&d, "body").await["action"]["body"], body.as_str());
        assert_eq!(show(&d, "ask").await["action"]["description"], "check");

        let list = d
            .dispatch_hook(&[s("list"), s("--phase"), s("post_call")], &test_helpers::test_caller())
            .await;
        let KjResult::Ok { data, .. } = &list else {
            panic!("expected Ok, got {list:?}");
        };
        assert_eq!(data.as_ref().unwrap(), &serde_json::json!(["ask"]));
    }

    #[tokio::test]
    async fn add_writes_the_row() {
        let d = test_helpers::test_dispatcher().await;
        let result = d
            .dispatch_hook(
                &[s("add"), s("pre_call"), s(r#"{"hook_id":"h1","match_tool":"file_*"}"#), s(r#"{"type":"log","level":"info"}"#)],
                &test_helpers::test_caller(),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
        let rows = d.kernel_db().lock().load_all_hooks().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].hook_id.as_str(), rows[0].phase.as_str()), ("h1", "pre_call"));
        assert_eq!((rows[0].match_tool.as_deref(), rows[0].action_kind.as_str()), (Some("file_*"), "log"));
    }

    /// A durable write that fails leaves the live table as it was, both for a
    /// new hook and for a replacement.
    #[tokio::test]
    async fn a_failed_add_leaves_the_live_table_alone() {
        let d = test_helpers::test_dispatcher().await;
        assert!(add(&d, "pre_call", "guard", r#"{"type":"deny","reason":"v1"}"#).await.is_ok());
        d.kernel_db()
            .lock()
            .conn_for_ledger()
            .execute_batch(
                "CREATE TRIGGER no_hook_insert BEFORE INSERT ON hooks BEGIN SELECT RAISE(ABORT, 'simulated'); END; \
                 CREATE TRIGGER no_hook_update BEFORE UPDATE ON hooks BEGIN SELECT RAISE(ABORT, 'simulated'); END",
            )
            .unwrap();

        for (id, action) in [("new", r#"{"type":"deny","reason":"new"}"#), ("guard", r#"{"type":"deny","reason":"v2"}"#)] {
            let result = add(&d, "pre_call", id, action).await;
            assert!(matches!(&result, KjResult::Err(m) if m.contains("failed to persist")), "{id}: {result:?}");
        }

        let hooks = d.kernel().broker().hooks().read().await;
        assert_eq!(hooks.pre_call.entries.len(), 1);
        assert!(matches!(&hooks.pre_call.entries[0].action, HookAction::Deny(r) if r == "v1"));
    }

    /// `kj hook add` takes no `kaish_script` action, and nothing is installed.
    #[tokio::test]
    async fn add_refuses_a_stored_script_reference() {
        let d = test_helpers::test_dispatcher().await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel_db()
            .lock()
            .insert_hook_script(&crate::kernel_db::HookScriptRow {
                script_id: "snap".into(),
                body: "echo one".into(),
                description: None,
                created_at: 0,
                created_by: kaijutsu_types::PrincipalId::system(),
                updated_at: 0,
            })
            .unwrap();

        let added = add(&d, "pre_call", "from-script", r#"{"type":"kaish_script","script_id":"snap"}"#).await;
        assert!(matches!(&added, KjResult::Err(m) if m.contains("unknown variant `kaish_script`")), "{added:?}");
        assert!(d.kernel_db().lock().load_all_hooks().unwrap().is_empty());
    }

    /// A stored row that names the script it was copied from loads with its own
    /// body, shows the script id, and runs.
    #[tokio::test]
    async fn a_stored_script_hook_loads_and_runs() {
        let d = dispatcher_with_builtin_servers().await;
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d.kernel_db()
            .lock()
            .upsert_hook(&crate::kernel_db::HookRow {
                hook_id: "from-script".into(),
                phase: "pre_call".into(),
                priority: 0,
                match_instance: None,
                match_tool: None,
                match_context: None,
                match_principal: None,
                action_kind: "kaish_invoke".into(),
                action_builtin_name: None,
                action_kaish_body: Some("exit 1".into()),
                action_kaish_script_id: Some("snap".into()),
                action_kaish_path: None,
                action_result_text: None,
                action_is_error: None,
                action_deny_reason: None,
                action_log_target: None,
                action_log_level: None,
                action_ask_description: None,
            })
            .unwrap();
        d.kernel().broker().set_db(d.kernel_db().clone()).await;

        let entry = show(&d, "from-script").await;
        assert_eq!(entry["action"]["body"], "exit 1");
        assert_eq!(entry["kaish_script_id"], "snap");

        let ctx = test_helpers::register_context(&d, None, None, kaijutsu_types::PrincipalId::system());
        d.kernel()
            .broker()
            .set_binding(ctx, crate::mcp::ContextToolBinding::with_instances(vec![InstanceId::new("builtin.block")]))
            .await
            .unwrap();
        let call_ctx = CallContext::new(
            kaijutsu_types::PrincipalId::new(),
            ctx,
            kaijutsu_types::SessionId::new(),
            d.kernel_id(),
        );
        let refused = d
            .kernel()
            .broker()
            .call_tool(list_call(), &call_ctx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(refused.is_refusal_from(RefusalKind::Denied, "from-script"), "{refused:?}");
    }

    #[tokio::test]
    async fn add_list_show_remove_round_trip() {
        let d = test_helpers::test_dispatcher().await;
        let caller = test_helpers::test_caller();

        let add = d
            .dispatch_hook(
                &[
                    s("add"),
                    s("pre_call"),
                    s(r#"{"match_tool":"*","hook_id":"my-log"}"#),
                    s(r#"{"type":"log","level":"info","target":"kaijutsu::hooks::audit"}"#),
                ],
                &caller,
            )
            .await;
        let KjResult::Ok { data, .. } = &add else {
            panic!("expected Ok, got {add:?}");
        };
        assert_eq!(data.as_ref().unwrap()["hook_id"], "my-log");

        let list = d.dispatch_hook(&[s("list")], &caller).await;
        let KjResult::Ok { data, .. } = &list else {
            panic!("expected Ok, got {list:?}");
        };
        assert_eq!(
            data.as_ref().unwrap(),
            &serde_json::json!(["my-log"]),
            "list data must be an array of full hook ids"
        );

        let show = d.dispatch_hook(&[s("show"), s("my-log")], &caller).await;
        let KjResult::Ok { data, .. } = &show else {
            panic!("expected Ok, got {show:?}");
        };
        let obj = data.as_ref().unwrap();
        assert_eq!(obj["hook_id"], "my-log");
        assert_eq!(obj["action"]["type"], "log");
        assert_eq!(obj["action"]["level"], "info");

        let remove = d.dispatch_hook(&[s("remove"), s("my-log")], &caller).await;
        let KjResult::Ok { data, .. } = &remove else {
            panic!("expected Ok, got {remove:?}");
        };
        assert_eq!(data.as_ref().unwrap()["removed"], true);

        // Idempotent second remove.
        let again = d.dispatch_hook(&[s("remove"), s("my-log")], &caller).await;
        let KjResult::Ok { data, .. } = &again else {
            panic!("expected Ok (idempotent), got {again:?}");
        };
        assert_eq!(data.as_ref().unwrap()["removed"], false);
    }

    /// `kj hook add` with a stable id is idempotent on identical match+action.
    #[tokio::test]
    async fn add_with_same_id_and_shape_is_a_noop() {
        let d = test_helpers::test_dispatcher().await;
        let caller = test_helpers::test_caller();

        let match_json = r#"{"match_tool":"shell_write","hook_id":"stable-guard"}"#;
        let action_json = r#"{"type":"deny","reason":"no"}"#;

        let first = d
            .dispatch_hook(&[s("add"), s("pre_call"), s(match_json), s(action_json)], &caller)
            .await;
        let KjResult::Ok { data, .. } = &first else {
            panic!("expected Ok, got {first:?}");
        };
        assert_eq!(data.as_ref().unwrap()["replaced"], false);

        // Re-add: same phase, same match, same action. Must succeed as a
        // no-op, not error on the DB's PRIMARY KEY(hook_id).
        let second = d
            .dispatch_hook(&[s("add"), s("pre_call"), s(match_json), s(action_json)], &caller)
            .await;
        let KjResult::Ok { data, .. } = &second else {
            panic!("second add with identical shape must succeed as a no-op, got {second:?}");
        };
        assert_eq!(data.as_ref().unwrap()["replaced"], false);
        assert_eq!(data.as_ref().unwrap()["hook_id"], "stable-guard");

        // Exactly one entry, not two.
        let hooks = d.kernel().broker().hooks().read().await;
        let count = hooks
            .pre_call
            .entries
            .iter()
            .filter(|e| e.id.0 == "stable-guard")
            .count();
        assert_eq!(count, 1, "a no-op re-add must not duplicate the entry");
    }

    /// Same id, different action: REPLACES the entry (durable delete +
    /// fresh insert) rather than erroring or leaving two entries.
    #[tokio::test]
    async fn add_with_same_id_and_different_action_replaces() {
        let d = test_helpers::test_dispatcher().await;
        let caller = test_helpers::test_caller();

        let match_json = r#"{"match_tool":"shell_write","hook_id":"stable-guard"}"#;

        let first = d
            .dispatch_hook(
                &[
                    s("add"),
                    s("pre_call"),
                    s(match_json),
                    s(r#"{"type":"deny","reason":"v1"}"#),
                ],
                &caller,
            )
            .await;
        assert!(first.is_ok(), "{first:?}");

        let second = d
            .dispatch_hook(
                &[
                    s("add"),
                    s("pre_call"),
                    s(match_json),
                    s(r#"{"type":"deny","reason":"v2"}"#),
                ],
                &caller,
            )
            .await;
        let KjResult::Ok { data, .. } = &second else {
            panic!("expected Ok, got {second:?}");
        };
        assert_eq!(data.as_ref().unwrap()["replaced"], true);

        let hooks = d.kernel().broker().hooks().read().await;
        let matches: Vec<_> = hooks
            .pre_call
            .entries
            .iter()
            .filter(|e| e.id.0 == "stable-guard")
            .collect();
        assert_eq!(matches.len(), 1, "replace must not leave a duplicate");
        assert!(
            matches!(&matches[0].action, HookAction::Deny(r) if r == "v2"),
            "replace must land the NEW action, got {:?}",
            matches[0].action
        );
    }

    /// Two concurrent `kj hook add` calls for the SAME id must not race:
    /// no PRIMARY KEY collision surfaced as a spurious error, and exactly
    /// one entry survives — in both the durable table and the mirror.
    /// Falsifies the bug this fix closes: before holding the mirror's
    /// write lock across the whole check-decide-persist sequence, both
    /// tasks could observe "id absent" before either had written, and the
    /// second durable write collided with the first's `hooks.hook_id`
    /// PRIMARY KEY.
    #[tokio::test]
    async fn concurrent_add_same_id_does_not_race() {
        let d = Arc::new(test_helpers::test_dispatcher().await);
        let caller = test_helpers::test_caller();
        let match_json = r#"{"match_tool":"shell_write","hook_id":"racey-guard"}"#.to_string();

        let (d1, caller1, match_json1) = (d.clone(), caller.clone(), match_json.clone());
        let t1 = tokio::spawn(async move {
            d1.dispatch_hook(
                &[s("add"), s("pre_call"), match_json1, s(r#"{"type":"deny","reason":"v1"}"#)],
                &caller1,
            )
            .await
        });

        let (d2, caller2, match_json2) = (d.clone(), caller.clone(), match_json.clone());
        let t2 = tokio::spawn(async move {
            d2.dispatch_hook(
                &[s("add"), s("pre_call"), match_json2, s(r#"{"type":"deny","reason":"v2"}"#)],
                &caller2,
            )
            .await
        });

        let (r1, r2) = tokio::join!(t1, t2);
        let r1 = r1.expect("task 1 panicked");
        let r2 = r2.expect("task 2 panicked");
        assert!(r1.is_ok(), "concurrent add (task 1) must not error, got {r1:?}");
        assert!(r2.is_ok(), "concurrent add (task 2) must not error, got {r2:?}");

        let hooks = d.kernel().broker().hooks().read().await;
        let mirror_matches = hooks
            .pre_call
            .entries
            .iter()
            .filter(|e| e.id.0 == "racey-guard")
            .count();
        drop(hooks);
        assert_eq!(
            mirror_matches, 1,
            "concurrent adds of the same id must not duplicate the mirror entry"
        );

        let rows = d.kernel_db().lock().load_all_hooks().unwrap();
        let db_matches = rows.iter().filter(|r| r.hook_id == "racey-guard").count();
        assert_eq!(
            db_matches, 1,
            "concurrent adds of the same id must not duplicate the durable row"
        );
    }

    #[tokio::test]
    async fn add_and_remove_denied_without_config_write_capability() {
        let d = test_helpers::test_dispatcher().await;
        let caller = test_helpers::caller_with_context(kaijutsu_types::ContextId::new());

        let add = d
            .dispatch_hook(
                &[
                    s("add"),
                    s("pre_call"),
                    s("{}"),
                    s(r#"{"type":"log","level":"info"}"#),
                ],
                &caller,
            )
            .await;
        assert!(matches!(add, KjResult::Err(_)), "{add:?}");

        let remove = d.dispatch_hook(&[s("remove"), s("whatever")], &caller).await;
        assert!(matches!(remove, KjResult::Err(_)), "{remove:?}");
    }

    #[tokio::test]
    async fn list_and_show_are_ungated_for_a_non_privileged_caller() {
        let d = test_helpers::test_dispatcher().await;
        let caller = test_helpers::caller_with_context(kaijutsu_types::ContextId::new());

        let list = d.dispatch_hook(&[s("list")], &caller).await;
        assert!(list.is_ok(), "{list:?}");

        let show = d.dispatch_hook(&[s("show"), s("no-such-id")], &caller).await;
        // Ungated, but the id doesn't exist — Err is the right shape, just
        // not the capability-denial flavor of Err. Distinguish by message.
        assert!(
            matches!(&show, KjResult::Err(m) if m.contains("no hook with id")),
            "{show:?}"
        );
    }

    /// End-to-end test for `assets/defaults/rc/lib/create/S45-shell-guard.kai`
    /// via the `create` rc lifecycle.
    #[tokio::test]
    async fn s45_shell_guard_installs_via_the_real_create_lifecycle() {
        let d = std::sync::Arc::new(test_helpers::test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = kaijutsu_types::PrincipalId::new();
        let ctx = test_helpers::register_context(&d, Some("guard-install-e2e"), None, principal);
        test_helpers::perform_with_rc_dir(&d, ctx, "actor");

        let caller = KjCaller::new(crate::invocation::Invocation::new(principal, Some(ctx), kaijutsu_types::SessionId::new()));
        let admission = d.kernel().admit_context(ctx).expect("admit create lifecycle");
        crate::rc::run(
            &d,
            crate::rc::RcInvocation::new(
                "create",
                &admission,
                &tokio_util::sync::CancellationToken::new(),
            ),
            &caller,
        )
            .await
            .expect("create lifecycle must not hard-fail");

        let hooks = d.kernel().broker().hooks().read().await;
        let installed = hooks
            .pre_call
            .entries
            .iter()
            .find(|e| e.id.0 == "shell-escape-guard");
        assert!(
            installed.is_some(),
            "S45-shell-guard.kai's create lifecycle must install the pre_call hook, got: {:?}",
            hooks.pre_call.entries.iter().map(|e| &e.id.0).collect::<Vec<_>>()
        );
        // S45 installs a `KaishPath` action so the guard script is read fresh
        // on every fire.
        match &installed.unwrap().action {
            HookAction::Invoke(HookBody::KaishPath(path)) => {
                assert_eq!(path, "/config/rc/lib/hooks/shell-guard.kai");
            }
            other => panic!("installed action must be a kaish_path, got {other:?}"),
        }
    }
}
