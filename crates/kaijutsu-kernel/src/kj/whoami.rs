//! `kj whoami`: who the caller is, where it is, and whom it answers to.

use clap::Parser;

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

/// Show who you are: your character, the person you act for, your context,
/// its supervisor and lineage root, and the agent session it mirrors.
#[derive(Debug, Parser)]
#[command(name = "whoami", no_binary_name = true)]
pub struct WhoamiArgs {}

impl Classify for WhoamiArgs {
    fn effect(&self) -> Effect {
        Effect::Read
    }
}

impl KjDispatcher {
    pub(crate) fn dispatch_whoami(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if let Err(e) = super::try_parse_cached::<WhoamiArgs, _, _>(argv) {
            if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp) {
                return KjResult::ok_ephemeral(e.to_string(), kaijutsu_types::ContentType::Plain);
            }
            return KjResult::Err(format!("kj whoami: {e}"));
        }
        let db = self.kernel_db().lock();
        let actor = db.name_for(caller.inv.actor_id);
        let principal = db.name_for(caller.inv.principal_id);
        let mut lines = Vec::new();
        let mut data = serde_json::json!({
            "character": {"name": actor, "principal_id": caller.inv.actor_id.to_hex()},
            "requested_by": {"name": principal, "principal_id": caller.inv.principal_id.to_hex()},
            "context": null, "supervisor": null, "lineage_root": null, "agent_session": null,
        });

        let Some(context) = caller.inv.context_id else {
            lines.push(format!("{actor}, in no context"));
            if caller.inv.principal_id != caller.inv.actor_id {
                lines.push(format!("acting for {principal}"));
            }
            return KjResult::ok_with_data(lines.join("\n"), data);
        };
        let row = match db.get_context(context) {
            Ok(Some(row)) => row,
            Ok(None) => return KjResult::Err(format!("kj whoami: context {} has no row", context.short())),
            Err(e) => return KjResult::Err(format!("kj whoami: {e}")),
        };
        let label = row.label.clone();
        // `context_name` already carries the short id.
        lines.push(format!("{actor} in {}", db.context_name(context)));
        let performer = row.performer.map(|p| db.name_for(p));
        data["context"] = serde_json::json!({"context_id": context.to_hex(), "label": label, "performer": performer});
        if caller.inv.principal_id != caller.inv.actor_id {
            lines.push(format!("acting for {principal}"));
        }
        if let Some(performer) = row.performer.filter(|p| *p != caller.inv.actor_id) {
            lines.push(format!("performed by {}", db.name_for(performer)));
        }
        if let Some(supervisor) = row.supervisor_ctx {
            let name = db.context_name(supervisor);
            lines.push(format!("supervisor: {name}"));
            data["supervisor"] = serde_json::json!({"context_id": supervisor.to_hex(), "name": name});
        }
        match db.lineage_root(context) {
            Ok(root) => {
                let name = db.name_for(root);
                lines.push(format!("lineage root: {name}"));
                data["lineage_root"] = serde_json::json!({"name": name, "principal_id": root.to_hex()});
            }
            Err(e) => lines.push(format!("lineage root: none ({e})")),
        }
        match db.agent_session_of_context(context) {
            Ok(Some(session)) => {
                let key = if session.is_top_level() {
                    format!("{}/{}", session.agent, session.session_id)
                } else {
                    format!("{}/{}/{}", session.agent, session.session_id, session.subagent_id)
                };
                lines.push(format!("mirrors: {key}"));
                data["agent_session"] = serde_json::json!({
                    "key": key, "agent": session.agent, "session_id": session.session_id,
                    "subagent_id": (!session.is_top_level()).then_some(session.subagent_id),
                });
            }
            Ok(None) => {}
            Err(e) => return KjResult::Err(format!("kj whoami: {e}")),
        }
        KjResult::ok_with_data(lines.join("\n"), data)
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use crate::kj::{KjCaller, KjResult};

    fn data(result: &KjResult) -> serde_json::Value {
        match result {
            KjResult::Ok { data: Some(data), .. } => data.clone(),
            other => panic!("expected data: {other:?}"),
        }
    }

    /// A session context's whoami names its character, the person it acts
    /// for, its supervisor, and the session it mirrors. Falsified by reporting
    /// the requester as the character, or by dropping the session.
    #[tokio::test]
    async fn whoami_in_a_session_context_names_who_where_and_the_session() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let console = register_root_context(&d);
        {
            let db = d.kernel_db().lock();
            db.assign_stand_in_character(console, amy).unwrap();
            db.set_character_root_ctx(amy, Some(console)).unwrap();
        }
        let at_console = { let base = caller_with_context(console); KjCaller { inv: crate::invocation::Invocation { principal_id: amy, actor_id: amy, ..base.inv.clone() }, ..base } };
        let attached = d
            .dispatch(
                &["session", "attach", "--agent", "claude-code", "--session", "sess-0001-abcd", "--character", "kohai-tester"]
                    .map(String::from),
                &at_console,
            )
            .await;
        let attached = data(&attached);
        let ctx = kaijutsu_types::ContextId::parse(attached["context_id"].as_str().unwrap()).unwrap();
        let performer = d.kernel_db().lock().get_context(ctx).unwrap().unwrap().performer.unwrap();
        let caller = { let base = caller_with_context(ctx); KjCaller { inv: crate::invocation::Invocation { principal_id: amy, actor_id: performer, ..base.inv.clone() }, ..base } };

        let result = d.dispatch(&["whoami".to_string()], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        let who = data(&result);
        assert_eq!(who["character"]["name"], "kohai-tester");
        assert_eq!(who["requested_by"]["principal_id"], amy.to_hex());
        assert_eq!(who["context"]["label"], attached["label"]);
        assert_eq!(who["supervisor"]["context_id"], console.to_hex());
        assert_eq!(who["agent_session"]["key"], "claude-code/sess-0001-abcd");
        let text = result.message();
        let first = text.lines().next().unwrap();
        assert_eq!(first, format!("kohai-tester in {} ({})", attached["label"].as_str().unwrap(), ctx.short()), "the id once");
        assert!(!text.contains("performed by"), "the caller is the performer: {text}");
        assert!(text.contains("mirrors: claude-code/sess-0001-abcd"), "{text}");
        assert_eq!(who["context"]["performer"], "kohai-tester");

        // A person acting in the context directly (kjc) is not its performer.
        let direct = d.dispatch(&["whoami".to_string()], &{ let base = caller_with_context(ctx); KjCaller { inv: crate::invocation::Invocation { principal_id: amy, actor_id: amy, ..base.inv.clone() }, ..base } }).await;
        assert!(direct.message().contains("\nperformed by kohai-tester\n"), "{}", direct.message());
    }

    #[tokio::test]
    async fn whoami_with_no_context_says_so() {
        let d = test_dispatcher().await;
        let console = register_root_context(&d);
        let caller = { let base = caller_with_context(console); KjCaller { inv: crate::invocation::Invocation { context_id: None, ..base.inv.clone() }, ..base } };
        let result = d.dispatch(&["whoami".to_string()], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("in no context"), "{}", result.message());
        assert!(data(&result)["context"].is_null());
    }
}
