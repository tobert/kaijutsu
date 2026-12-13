//! `kj session` — the binding between an external agent session and the
//! context that mirrors it.
//!
//! ```text
//! kj session attach --agent claude-code --session <sid> [--subagent <id> [--type <t>]]
//! kj session list [--agent <a>]
//! kj session show <session-id | context>
//! ```
//!
//! `attach` is idempotent: a live bound context is returned, a dead one is
//! replaced by a fresh context (never resurrected), and no binding creates
//! one. The kernel owns the `agent_sessions` rows, the placement of the new
//! context, and its label. Attaches are serialized on the dispatcher because
//! the create runs the performer's rc lifecycle, which no SQLite lock can
//! span.

use clap::{Parser, Subcommand};
use kaijutsu_types::{ContentType, ContextId, ContextState, now_millis};

use super::context::{ContextConfigArgs, first_free_label};
use super::effect::{Classify, Effect};
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{AgentSessionRow, ContextRow, KernelDb};

#[derive(Parser, Debug)]
#[command(
    name = "session",
    about = "Bind an external agent session to the context that mirrors it.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct SessionArgs {
    #[command(subcommand)]
    command: SessionCommand,
}

#[derive(Subcommand, Debug)]
enum SessionCommand {
    /// Find or create the context that mirrors an agent session. Run it from
    /// the context the new one answers to: a root console, whose person's
    /// MCP hub then becomes the new context's parent, or, with --subagent,
    /// any context. A live bound context is returned as it is; an archived
    /// or concluded one is replaced by a fresh context and reported as
    /// `previous_context`.
    Attach {
        /// The agent host, such as `claude-code`
        #[arg(long)]
        agent: String,
        /// The agent's id for the session
        #[arg(long)]
        session: String,
        /// Bind a subagent of the session instead. The session must already
        /// be bound to a live context, which the subagent's context answers to
        #[arg(long, value_name = "ID")]
        subagent: Option<String>,
        /// The subagent's type, such as `Explore`
        #[arg(long = "type", requires = "subagent", value_name = "TYPE")]
        subagent_type: Option<String>,
        /// The live character that performs a new context. Default: your own
        /// character, or the session's performer for a subagent. A person
        /// must name one
        #[arg(long)]
        character: Option<String>,
        /// Working directory for a new context. A directory the kernel cannot
        /// use is dropped, and the reply says so
        #[arg(long)]
        cwd: Option<String>,
        /// Hostname recorded as a new context's origin
        #[arg(long)]
        host: Option<String>,
    },
    /// List the bound sessions, each with its subagents beneath it.
    List {
        /// Only this agent host
        #[arg(long)]
        agent: Option<String>,
    },
    /// Show one binding, by the agent's session id, its key, or its context.
    Show {
        /// A session id, a key as `list` prints it (`agent/session[/subagent]`),
        /// or a context (label, id, or `.`)
        target: String,
    },
}

impl Classify for SessionArgs {
    fn effect(&self) -> Effect {
        match self.command {
            SessionCommand::Attach { .. } => Effect::Write,
            SessionCommand::List { .. } | SessionCommand::Show { .. } => Effect::Read,
        }
    }
}

/// A context a binding may keep: not archived, not concluded, not staging.
fn is_live(row: &ContextRow) -> bool {
    !row.is_archived() && row.context_state == ContextState::Live && row.concluded_at.is_none()
}

fn state_name(row: &ContextRow) -> &'static str {
    if row.is_archived() { "archived" } else { row.context_state.as_str() }
}

/// The label prefix for an agent host: `cc` for Claude Code.
fn label_prefix(agent: &str) -> &str {
    if agent == "claude-code" { "cc" } else { agent }
}

fn first8(id: &str) -> String {
    id.chars().take(8).collect()
}

/// `{prefix}-{cwd basename}-{first 8 of the session id}` for a session in a
/// directory. Without one the id was chosen to be read (a script's or kjc's
/// name), so it is kept whole: `{prefix}-{id}`, or `{prefix}` when the id is
/// the agent's own name.
fn session_label(agent: &str, session: &str, cwd: Option<&str>) -> String {
    let prefix = label_prefix(agent);
    let base = cwd
        .and_then(|cwd| std::path::Path::new(cwd).file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    match base {
        Some(base) => format!("{prefix}-{base}-{}", first8(session)),
        None if session == agent => prefix.to_string(),
        None => format!("{prefix}-{session}"),
    }
}

/// `{session label}-{type, else "agent"}-{first 8 of the subagent id}`, or
/// `{session label}-{id}` when the id is the type.
fn subagent_label(session_label: &str, subagent_type: Option<&str>, subagent: &str) -> String {
    let kind = subagent_type.filter(|t| !t.is_empty()).unwrap_or("agent");
    if kind == subagent {
        return format!("{session_label}-{subagent}");
    }
    format!("{session_label}-{kind}-{}", first8(subagent))
}

/// Where a new context goes and who performs it.
struct Placement {
    /// `forked_from` of the new context.
    parent: ContextId,
    /// `--senpai`, when the senpai is not the caller's own context.
    senpai: Option<ContextId>,
    /// The context the new one answers to, for the reply.
    senpai_ctx: ContextId,
    label: String,
    character: String,
}

struct Attached {
    context: ContextId,
    label: String,
    created: bool,
    previous: Option<ContextId>,
    parent: Option<ContextId>,
    senpai: Option<ContextId>,
    cwd_refused: Option<String>,
}

impl Attached {
    fn data(&self) -> serde_json::Value {
        serde_json::json!({
            "context_id": self.context.to_hex(),
            "label": self.label,
            "created": self.created,
            "previous_context": self.previous.map(|c| c.to_hex()),
            "parent": self.parent.map(|c| c.to_hex()),
            "senpai": self.senpai.map(|c| c.to_hex()),
            "cwd_refused": self.cwd_refused,
        })
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_session(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return super::clap_help_for::<SessionArgs>();
        }
        let parsed = match super::try_parse_cached::<SessionArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj session: {e}"));
            }
        };
        match parsed.command {
            SessionCommand::Attach { agent, session, subagent, subagent_type, character, cwd, host } => {
                let _serialized = self.session_attach_lock().lock().await;
                match super::boxed(|| self.session_attach(
                    &agent, &session, subagent.as_deref().unwrap_or(""), subagent_type.as_deref(),
                    character.as_deref(), cwd.as_deref(), host.as_deref(), caller,
                ))
                .await
                {
                    Ok(attached) => attached_result(&agent, &session, &attached),
                    Err(e) => KjResult::Err(format!("kj session attach: {e}")),
                }
            }
            SessionCommand::List { agent } => self.session_list(agent.as_deref()),
            SessionCommand::Show { target } => self.session_show(&target, caller),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn session_attach(
        &self,
        agent: &str,
        session: &str,
        subagent: &str,
        subagent_type: Option<&str>,
        character: Option<&str>,
        cwd: Option<&str>,
        host: Option<&str>,
        caller: &KjCaller,
    ) -> Result<Attached, String> {
        if agent.is_empty() || session.is_empty() {
            return Err("--agent and --session must not be empty".into());
        }
        let caller_ctx = caller.inv.context_id.ok_or("the caller has no current context to place the session under")?;

        let (existing, placement) = {
            let db = self.kernel_db().lock();
            let existing = db.get_agent_session(agent, session, subagent).map_err(|e| e.to_string())?;
            if let Some(row) = &existing
                && let Some(ctx) = db.get_context(row.context_id).map_err(|e| e.to_string())?
                && is_live(&ctx)
            {
                return Ok(Attached {
                    context: row.context_id,
                    label: ctx.label.clone().unwrap_or_else(|| row.context_id.short()),
                    created: false,
                    previous: None,
                    parent: ctx.forked_from,
                    senpai: db.senpai_of(row.context_id).map_err(|e| e.to_string())?,
                    cwd_refused: None,
                });
            }
            let placement = if subagent.is_empty() {
                place_session(&db, agent, session, cwd, character, caller, caller_ctx)?
            } else {
                place_subagent(&db, agent, session, subagent, subagent_type, character, caller, caller_ctx)?
            };
            (existing, placement)
        };

        let result = self
            .context_create(
                Some(&placement.label),
                Some(&placement.parent.to_hex()),
                placement.senpai.map(|s| s.to_hex()).as_deref(),
                &placement.character,
                cwd.is_some(),
                ContextConfigArgs::with_cwd(cwd.map(str::to_owned)),
                caller,
            )
            .await;
        let row = |context| AgentSessionRow {
            agent: agent.to_string(),
            session_id: session.to_string(),
            subagent_id: subagent.to_string(),
            subagent_type: subagent_type.map(str::to_owned),
            context_id: context,
            created_at: now_millis() as i64,
        };
        let KjResult::Ok { data: Some(data), .. } = &result else {
            // A create can commit its context and fail afterwards (rc
            // lifecycle, config). The label was free under the attach lock, so
            // a live context holding it now is the one this create committed:
            // bind it, so a retry attaches instead of minting a second one.
            let db = self.kernel_db().lock();
            let committed = db.find_context_by_label(&placement.label).map_err(|e| e.to_string())?;
            if let Some(ctx) = committed.filter(is_live)
                && existing.as_ref().is_none_or(|old| old.context_id != ctx.context_id)
            {
                db.upsert_agent_session(&row(ctx.context_id)).map_err(|e| {
                    format!("{}; binding the committed context {} also failed: {e}", result.message(), ctx.context_id.short())
                })?;
                return Err(format!("{} (the committed context {} is bound to the session)", result.message(), ctx.context_id.short()));
            }
            return Err(result.message().to_string());
        };
        let context = data["context_id"]
            .as_str()
            .and_then(|id| ContextId::parse(id).ok())
            .ok_or("kj context create returned no context_id")?;
        let cwd_refused = data["cwd_refused"].as_str().map(str::to_owned);

        let db = self.kernel_db().lock();
        db.upsert_agent_session(&row(context))
        .map_err(|e| format!("context '{}' ({}) was created, but binding it failed: {e}", placement.label, context.short()))?;
        if let Some(host) = host.filter(|h| !h.is_empty()) {
            db.set_origin_host(context, Some(host)).map_err(|e| {
                format!("context '{}' ({}) was created and bound, but recording its origin host failed: {e}", placement.label, context.short())
            })?;
        }
        Ok(Attached {
            context,
            label: placement.label,
            created: true,
            previous: existing.map(|row| row.context_id),
            parent: Some(placement.parent),
            senpai: Some(placement.senpai.unwrap_or(placement.senpai_ctx)),
            cwd_refused,
        })
    }

    fn session_list(&self, agent: Option<&str>) -> KjResult {
        let db = self.kernel_db().lock();
        let rows = match db.list_agent_sessions(agent) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj session list: {e}")),
        };
        if rows.is_empty() {
            return KjResult::ok_with_data("no sessions", serde_json::json!([]));
        }
        // A session's row first, then its subagents, in binding order.
        let has_top = |r: &AgentSessionRow| rows.iter().any(|t| t.is_top_level() && t.agent == r.agent && t.session_id == r.session_id);
        let mut order: Vec<&AgentSessionRow> = Vec::with_capacity(rows.len());
        for top in rows.iter().filter(|r| r.is_top_level()) {
            order.push(top);
            order.extend(rows.iter().filter(|r| !r.is_top_level() && r.agent == top.agent && r.session_id == top.session_id));
        }
        order.extend(rows.iter().filter(|r| !r.is_top_level() && !has_top(r)));
        let mut lines = Vec::new();
        let mut data = Vec::new();
        for row in order {
            let (info, line) = binding_info(&db, row);
            lines.push(if row.is_top_level() { line } else { format!("  {line}") });
            data.push(info);
        }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(data))
    }

    fn session_show(&self, target: &str, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        let rows = match db.list_agent_sessions(None) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj session show: {e}")),
        };
        // `agent/session[/subagent]`, the key `kj session list` prints.
        if let Some((agent, rest)) = target.split_once('/') {
            let (session, subagent) = rest.split_once('/').unwrap_or((rest, ""));
            if let Some(row) = rows.iter().find(|r| r.agent == agent && r.session_id == session && r.subagent_id == subagent) {
                return self.render_binding(&db, &rows, row.clone());
            }
            if !rows.iter().any(|r| r.session_id == target) && refs::resolve_context_arg(Some(target), caller, &db).is_err() {
                return KjResult::Err(format!("kj session show: no binding for '{target}'"));
            }
        }
        let by_id: Vec<&AgentSessionRow> = rows.iter().filter(|r| r.session_id == target && r.is_top_level()).collect();
        let row = match by_id.as_slice() {
            [one] => (*one).clone(),
            [] => {
                let Ok(context) = refs::resolve_context_arg(Some(target), caller, &db) else {
                    return KjResult::Err(format!("kj session show: '{target}' is neither a bound session id nor a context"));
                };
                match db.agent_session_of_context(context) {
                    Ok(Some(row)) => row,
                    Ok(None) => return KjResult::Err(format!("kj session show: context {} mirrors no agent session", context.short())),
                    Err(e) => return KjResult::Err(format!("kj session show: {e}")),
                }
            }
            many => {
                let agents: Vec<&str> = many.iter().map(|r| r.agent.as_str()).collect();
                return KjResult::Err(format!(
                    "kj session show: session id '{target}' is bound under several agents ({}); name its context instead",
                    agents.join(", ")
                ));
            }
        };
        self.render_binding(&db, &rows, row)
    }

    /// A binding with, for a top-level session, its subagents' bindings.
    fn render_binding(&self, db: &KernelDb, rows: &[AgentSessionRow], row: AgentSessionRow) -> KjResult {
        let (mut info, mut text) = binding_info(db, &row);
        if row.is_top_level() {
            let mut subagents = Vec::new();
            for child in rows.iter().filter(|r| !r.is_top_level() && r.agent == row.agent && r.session_id == row.session_id) {
                let (child_info, line) = binding_info(db, child);
                text.push_str(&format!("\n  {line}"));
                subagents.push(child_info);
            }
            info["subagents"] = serde_json::Value::Array(subagents);
        }
        KjResult::ok_with_data(text, info)
    }
}

/// One binding as `.data` and as a line of text.
fn binding_info(db: &KernelDb, row: &AgentSessionRow) -> (serde_json::Value, String) {
    let ctx = db.get_context(row.context_id).ok().flatten();
    let label = ctx.as_ref().and_then(|c| c.label.clone()).unwrap_or_else(|| row.context_id.short());
    let state = ctx.as_ref().map_or("missing", state_name);
    let live = ctx.as_ref().is_some_and(is_live);
    let subagent = (!row.is_top_level()).then(|| row.subagent_id.clone());
    let who = match &subagent {
        None => format!("{}/{}", row.agent, row.session_id),
        Some(id) => format!("{}/{}/{id}", row.agent, row.session_id),
    };
    let info = serde_json::json!({
        "agent": row.agent,
        "session_id": row.session_id,
        "subagent_id": subagent,
        "subagent_type": row.subagent_type,
        "context_id": row.context_id.to_hex(),
        "label": label,
        "state": state,
        "live": live,
        "created_at": row.created_at,
    });
    (info, format!("{who} -> {label} ({}) {state}", row.context_id.short()))
}

fn attached_result(agent: &str, session: &str, a: &Attached) -> KjResult {
    let mut msg = if a.created {
        format!("created context '{}' ({}) for {agent} session {session}", a.label, a.context.short())
    } else {
        format!("attached to context '{}' ({}) for {agent} session {session}", a.label, a.context.short())
    };
    if let Some(previous) = a.previous {
        msg.push_str(&format!("; replaces {}", previous.short()));
    }
    if let Some(refused) = &a.cwd_refused {
        msg.push_str(&format!("\n{refused}; created without it"));
    }
    KjResult::ok_with_data(msg, a.data())
}

/// `base` when no live context holds it, else the first free `base-2`, `-3`, ...
fn free_label(db: &KernelDb, base: &str) -> Result<String, String> {
    first_free_label(db, base).map_err(|e| e.to_string())
}

/// The performer for a new context: `--character` (live, not a person), else
/// the caller's own character, which must not be a person either.
fn performer_name(db: &KernelDb, named: Option<&str>, caller: &KjCaller) -> Result<String, String> {
    if let Some(name) = named {
        let sheet = db
            .get_character_by_name(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no character named '{name}'; `kj character list` names the live ones"))?;
        if sheet.retired_at.is_some() {
            return Err(format!("character '{name}' is retired; choose a live character with `kj character list`"));
        }
        if sheet.root {
            return Err(format!(
                "{name} is a person (a root character), and a context a person performs runs no model; \
                 name a non-root character with --character"
            ));
        }
        return Ok(sheet.name);
    }
    let sheet = db
        .get_character(caller.inv.actor_id)
        .map_err(|e| e.to_string())?
        .ok_or("the caller has no character sheet; name the performer with --character")?;
    if sheet.root {
        return Err(format!(
            "{} is a person (a root character), and a context a person performs runs no model; \
             name the character that performs this session's context with --character <name>",
            sheet.name
        ));
    }
    Ok(sheet.name)
}

/// The MCP hub of the person whose root console `console` is, when their
/// sheet names one and it is live.
fn live_hub_of_console(db: &KernelDb, console: ContextId) -> Result<Option<ContextId>, String> {
    if !db.is_root_console(console).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let Some(person) = db.get_context(console).map_err(|e| e.to_string())?.and_then(|row| row.performer) else {
        return Ok(None);
    };
    let Some(hub) = db.get_character(person).map_err(|e| e.to_string())?.and_then(|sheet| sheet.mcp_hub_ctx) else {
        return Ok(None);
    };
    Ok(db.get_context(hub).map_err(|e| e.to_string())?.filter(is_live).map(|_| hub))
}

fn place_session(
    db: &KernelDb,
    agent: &str,
    session: &str,
    cwd: Option<&str>,
    character: Option<&str>,
    caller: &KjCaller,
    caller_ctx: ContextId,
) -> Result<Placement, String> {
    let character = performer_name(db, character, caller)?;
    let parent = live_hub_of_console(db, caller_ctx)?.unwrap_or(caller_ctx);
    let label = free_label(db, &session_label(agent, session, cwd))?;
    Ok(Placement { parent, senpai: None, senpai_ctx: caller_ctx, label, character })
}

#[allow(clippy::too_many_arguments)]
fn place_subagent(
    db: &KernelDb,
    agent: &str,
    session: &str,
    subagent: &str,
    subagent_type: Option<&str>,
    character: Option<&str>,
    caller: &KjCaller,
    caller_ctx: ContextId,
) -> Result<Placement, String> {
    let no_session = || {
        format!("{agent} session {session} has no live context; run `kj session attach --agent '{agent}' --session '{session}'` first")
    };
    let bound = db.get_agent_session(agent, session, "").map_err(|e| e.to_string())?.ok_or_else(no_session)?;
    let parent_row = db
        .get_context(bound.context_id)
        .map_err(|e| e.to_string())?
        .filter(is_live)
        .ok_or_else(no_session)?;
    let parent = parent_row.context_id;
    let character = match (character, parent_row.performer) {
        (None, Some(performer)) => db
            .get_character(performer)
            .map_err(|e| e.to_string())?
            .ok_or("the session's performer has no character sheet")?
            .name,
        _ => performer_name(db, character, caller)?,
    };
    let parent_label = parent_row.label.clone().unwrap_or_else(|| parent.short());
    let label = free_label(db, &subagent_label(&parent_label, subagent_type, subagent))?;
    let senpai = (caller_ctx != parent).then_some(parent);
    Ok(Placement { parent, senpai, senpai_ctx: parent, label, character })
}

#[cfg(test)]
mod tests {
    use kaijutsu_types::{ContextId, PrincipalId};

    use super::{session_label, subagent_label};
    use crate::kj::test_helpers::*;
    use crate::kj::{KjCaller, KjDispatcher, KjResult};

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    /// amy's root console (performed by amy, her `root_ctx`) and a caller who
    /// is amy there.
    fn console(d: &KjDispatcher) -> (ContextId, KjCaller) {
        let amy = test_reviewer_principal();
        let console = register_root_context(d);
        {
            let db = d.kernel_db().lock();
            db.assign_stand_in_character(console, amy).unwrap();
            db.set_character_root_ctx(amy, Some(console)).unwrap();
        }
        let base = caller_with_context(console);
        let caller = KjCaller { inv: crate::invocation::Invocation { principal_id: amy, actor_id: amy, ..base.inv.clone() }, ..base };
        (console, caller)
    }

    /// An MCP hub for amy's sheet.
    fn hub(d: &KjDispatcher) -> ContextId {
        let amy = test_reviewer_principal();
        let hub = register_context(d, Some("mcp/amy"), None, amy);
        d.kernel_db().lock().set_character_mcp_hub_ctx(amy, Some(hub)).unwrap();
        hub
    }

    fn data(result: &KjResult) -> serde_json::Value {
        match result {
            KjResult::Ok { data: Some(data), .. } => data.clone(),
            other => panic!("expected data: {other:?}"),
        }
    }

    fn id(value: &serde_json::Value) -> ContextId {
        ContextId::parse(value.as_str().unwrap_or_else(|| panic!("not an id: {value}"))).unwrap()
    }

    async fn attach(d: &KjDispatcher, caller: &KjCaller, extra: &[&str]) -> KjResult {
        let mut parts = vec!["session", "attach", "--agent", "claude-code", "--session", "sess-0001-abcd"];
        parts.extend_from_slice(extra);
        d.dispatch(&argv(&parts), caller).await
    }

    /// Archive or conclude through the verb, so the drift router follows.
    async fn end(d: &KjDispatcher, caller: &KjCaller, verb: &str, ctx: ContextId) {
        let caller = KjCaller { confirmed: true, ..caller.clone() };
        let result = d.dispatch(&argv(&["context", verb, &ctx.to_hex()]), &caller).await;
        assert!(result.is_ok(), "{}", result.message());
    }

    async fn attach_ok(d: &KjDispatcher, caller: &KjCaller, extra: &[&str]) -> serde_json::Value {
        let result = attach(d, caller, extra).await;
        assert!(result.is_ok(), "{}", result.message());
        data(&result)
    }

    const AS: &[&str] = &["--character", "kohai-tester"];

    #[tokio::test]
    async fn attach_creates_a_context_and_binds_it() {
        let d = test_dispatcher().await;
        let (console, caller) = console(&d);
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(reply["created"], true);
        assert_eq!(reply["label"], "cc-sess-0001-abcd");
        assert!(reply["previous_context"].is_null());
        let ctx = id(&reply["context_id"]);
        assert_eq!(id(&reply["parent"]), console);
        assert_eq!(id(&reply["senpai"]), console);
        let db = d.kernel_db().lock();
        let row = db.get_agent_session("claude-code", "sess-0001-abcd", "").unwrap().unwrap();
        assert_eq!(row.context_id, ctx);
        assert_eq!(db.senpai_of(ctx).unwrap(), Some(console));
        let performer = db.get_context(ctx).unwrap().unwrap().performer.unwrap();
        assert_eq!(db.get_character(performer).unwrap().unwrap().name, "kohai-tester");
    }

    /// Falsified by creating on every attach, or by reading liveness from the row alone.
    #[tokio::test]
    async fn attach_again_returns_the_live_context() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let first = attach_ok(&d, &caller, AS).await;
        let again = attach_ok(&d, &caller, AS).await;
        assert_eq!(again["created"], false);
        assert_eq!(again["context_id"], first["context_id"]);
        assert_eq!(again["label"], first["label"]);
        assert_eq!(again["parent"], first["parent"]);
        assert_eq!(again["senpai"], first["senpai"]);
        assert!(again["previous_context"].is_null());
        assert_eq!(d.kernel_db().lock().list_agent_sessions(None).unwrap().len(), 1);
    }

    /// Falsified by returning an archived or concluded context, or by
    /// leaving the row pointing at it.
    #[tokio::test]
    async fn a_dead_binding_is_replaced_never_resurrected() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let first = attach_ok(&d, &caller, AS).await;
        let first_id = id(&first["context_id"]);

        end(&d, &caller, "archive", first_id).await;
        let second = attach_ok(&d, &caller, AS).await;
        assert_eq!(second["created"], true);
        assert_eq!(id(&second["previous_context"]), first_id);
        let second_id = id(&second["context_id"]);
        assert_ne!(second_id, first_id);
        assert_eq!(second["label"], first["label"], "an archived context frees its label");

        end(&d, &caller, "conclude", second_id).await;
        let third = attach_ok(&d, &caller, AS).await;
        assert_eq!(third["created"], true);
        assert_eq!(id(&third["previous_context"]), second_id);
        assert_eq!(third["label"], "cc-sess-0001-abcd-2", "a concluded context keeps its label");
        let db = d.kernel_db().lock();
        assert_eq!(db.get_agent_session("claude-code", "sess-0001-abcd", "").unwrap().unwrap().context_id, id(&third["context_id"]));
        assert_eq!(db.list_agent_sessions(None).unwrap().len(), 1);
    }

    /// A create that commits its context and then fails (here a cancelled rc
    /// lifecycle) still binds it. Falsified by binding only on success: the
    /// retry then mints a second context for the same session.
    #[tokio::test]
    async fn a_create_that_fails_after_commit_still_binds() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let cancelled = KjCaller { cancel: tokio_util::sync::CancellationToken::new(), ..caller.clone() };
        cancelled.cancel.cancel();
        let failed = attach(&d, &cancelled, AS).await;
        assert!(!failed.is_ok(), "the cancelled create reports its failure");
        assert!(failed.message().contains("bound"), "the failure says the context is bound: {}", failed.message());
        let bound = d.kernel_db().lock().get_agent_session("claude-code", "sess-0001-abcd", "").unwrap();
        let bound = bound.expect("the committed context is bound").context_id;

        let retry = attach_ok(&d, &caller, AS).await;
        assert_eq!(retry["created"], false);
        assert_eq!(id(&retry["context_id"]), bound);
    }

    /// Falsified by dropping the dispatcher lock: the second create then
    /// finds the label taken, or both see no binding.
    #[tokio::test]
    async fn two_concurrent_attaches_make_one_context() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let (a, b) = tokio::join!(attach(&d, &caller, AS), attach(&d, &caller, AS));
        assert!(a.is_ok(), "{}", a.message());
        assert!(b.is_ok(), "{}", b.message());
        let (a, b) = (data(&a), data(&b));
        assert_eq!(a["context_id"], b["context_id"]);
        assert_eq!([&a, &b].iter().filter(|r| r["created"] == true).count(), 1);
        assert_eq!(d.kernel_db().lock().list_agent_sessions(None).unwrap().len(), 1);
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().iter().filter(|c| c.label.as_deref().is_some_and(|l| l.starts_with("cc-"))).count(), 1);
    }

    /// From a root console whose sheet names a live hub the hub is the
    /// parent and the console the senpai.
    ///
    /// Falsified by reading the parent from the caller's context only.
    #[tokio::test]
    async fn a_session_from_a_root_console_lands_under_the_hub() {
        let d = test_dispatcher().await;
        let (console, caller) = console(&d);
        let hub = hub(&d);
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(id(&reply["parent"]), hub);
        assert_eq!(id(&reply["senpai"]), console);
        let ctx = id(&reply["context_id"]);
        let db = d.kernel_db().lock();
        assert_eq!(db.get_context(ctx).unwrap().unwrap().forked_from, Some(hub));
        assert_eq!(db.senpai_of(ctx).unwrap(), Some(console));
    }

    /// A hub that is archived is not placed under; the console is the parent.
    #[tokio::test]
    async fn a_dead_hub_is_not_placed_under() {
        let d = test_dispatcher().await;
        let (console, caller) = console(&d);
        let hub = hub(&d);
        end(&d, &caller, "conclude", hub).await;
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(id(&reply["parent"]), console);
    }

    /// A caller that is not a root console is both parent and senpai.
    #[tokio::test]
    async fn a_session_from_another_context_hangs_under_that_context() {
        let d = test_dispatcher().await;
        let (_, amy) = console(&d);
        let _ = hub(&d);
        let seat = attach_ok(&d, &amy, &["--character", "kohai-tester"]).await;
        let seat = id(&seat["context_id"]);
        let performer = d.kernel_db().lock().get_context(seat).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(seat);
        let caller = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let reply = d
            .dispatch(&argv(&["session", "attach", "--agent", "codex", "--session", "other-1", "--character", "kohai-tester"]), &caller)
            .await;
        assert!(reply.is_ok(), "{}", reply.message());
        let reply = data(&reply);
        assert_eq!(id(&reply["parent"]), seat);
        assert_eq!(id(&reply["senpai"]), seat);
        assert_eq!(reply["label"], "codex-other-1");
    }

    /// Falsified by letting a subagent attach with no session, or by
    /// accepting an archived one.
    #[tokio::test]
    async fn a_subagent_needs_a_live_session() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let refused = attach(&d, &caller, &["--subagent", "agent-1", "--type", "Explore"]).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains("has no live context"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty());

        let session = attach_ok(&d, &caller, AS).await;
        end(&d, &caller, "archive", id(&session["context_id"])).await;
        let refused = attach(&d, &caller, &["--subagent", "agent-1"]).await;
        assert!(!refused.is_ok() && refused.message().contains("has no live context"), "{}", refused.message());
    }

    /// The child answers to the session's context, run from that context or
    /// from the console, and performs as the session does.
    #[tokio::test]
    async fn a_subagent_hangs_under_its_session() {
        let d = test_dispatcher().await;
        let (console, amy) = console(&d);
        let _ = hub(&d);
        let session = attach_ok(&d, &amy, AS).await;
        let session_ctx = id(&session["context_id"]);
        let performer = d.kernel_db().lock().get_context(session_ctx).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(session_ctx);
        let own = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };

        let from_own = attach_ok(&d, &own, &["--subagent", "agent-aaaa-1111", "--type", "Explore"]).await;
        assert_eq!(from_own["created"], true);
        assert_eq!(id(&from_own["parent"]), session_ctx);
        assert_eq!(id(&from_own["senpai"]), session_ctx);
        assert_eq!(from_own["label"], "cc-sess-0001-abcd-Explore-agent-aa");
        let child = id(&from_own["context_id"]);
        {
            let db = d.kernel_db().lock();
            assert_eq!(db.senpai_of(child).unwrap(), Some(session_ctx));
            assert_eq!(db.get_context(child).unwrap().unwrap().performer, Some(performer));
            let row = db.get_agent_session("claude-code", "sess-0001-abcd", "agent-aaaa-1111").unwrap().unwrap();
            assert_eq!((row.context_id, row.subagent_type.as_deref()), (child, Some("Explore")));
        }

        let again = attach_ok(&d, &own, &["--subagent", "agent-aaaa-1111"]).await;
        assert_eq!((again["created"].as_bool(), &again["context_id"]), (Some(false), &from_own["context_id"]));

        let from_console = attach_ok(&d, &amy, &["--subagent", "agent-bbbb-2222"]).await;
        assert_eq!(id(&from_console["parent"]), session_ctx);
        assert_eq!(id(&from_console["senpai"]), session_ctx, "the console is not the senpai of a subagent");
        assert_eq!(from_console["label"], "cc-sess-0001-abcd-agent-agent-bb");
        assert_ne!(console, session_ctx);
    }

    #[tokio::test]
    async fn a_person_must_name_the_performer() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let refused = attach(&d, &caller, &[]).await;
        assert!(!refused.is_ok() && refused.message().contains("--character"), "{}", refused.message());
        let person = attach(&d, &caller, &["--character", "amy"]).await;
        assert!(!person.is_ok() && person.message().contains("person"), "{}", person.message());
        let unknown = attach(&d, &caller, &["--character", "nobody-at-all"]).await;
        assert!(!unknown.is_ok() && unknown.message().contains("no character named"), "{}", unknown.message());
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty());
    }

    /// `session attach` creates through `context_create`, so a seat without
    /// `operator` cannot reach a banto that way; a live root character can.
    #[tokio::test]
    async fn attach_follows_the_senpai_create_rule() {
        let d = test_dispatcher().await;
        let (console, amy) = console(&d);
        let mut sheet = |name: &str| crate::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: kaijutsu_types::PrincipalId::new(), name: name.into(), created_at: 1, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false };
        d.kernel_db().lock().insert_character(&sheet("some-banto")).unwrap();
        let mut senpai = crate::mcp::ContextToolBinding::new();
        senpai.grant(crate::mcp::Capability::Senpai);
        let lead = register_context(&d, Some("lead"), Some(console), test_reviewer_principal());
        d.kernel_db().lock().upsert_context_binding(lead, &senpai).unwrap();
        let mut seat = caller_with_context(lead);
        seat.inv.actor_id = kaijutsu_types::PrincipalId::new();
        seat.inv.principal_id = kaijutsu_types::PrincipalId::new();
        crate::kj::test_helpers::give_character(&d, &seat);
        let refused = attach(&d, &seat, &["--character", "some-banto"]).await;
        assert!(!refused.is_ok() && refused.message().contains("only kohai"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty());
        let _ = &mut sheet;

        d.kernel_db().lock().upsert_context_binding(console, &senpai).unwrap();
        let root = attach(&d, &amy, &["--character", "some-banto"]).await;
        assert!(!root.message().contains("only kohai"), "a live root is not narrowed: {}", root.message());
    }

    /// A non-root caller performs the new context itself.
    #[tokio::test]
    async fn a_character_caller_performs_by_default() {
        let d = test_dispatcher().await;
        let (_, amy) = console(&d);
        let seat = attach_ok(&d, &amy, AS).await;
        let seat = id(&seat["context_id"]);
        let performer = d.kernel_db().lock().get_context(seat).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(seat);
        let caller = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let reply = attach_ok_agent(&d, &caller, "codex").await;
        let child = id(&reply["context_id"]);
        assert_eq!(d.kernel_db().lock().get_context(child).unwrap().unwrap().performer, Some(performer));
    }

    async fn attach_ok_agent(d: &KjDispatcher, caller: &KjCaller, agent: &str) -> serde_json::Value {
        let result = d.dispatch(&argv(&["session", "attach", "--agent", agent, "--session", "x-1"]), caller).await;
        assert!(result.is_ok(), "{}", result.message());
        data(&result)
    }

    /// Falsified by using the label as is when a live context holds it.
    #[tokio::test]
    async fn a_label_a_live_context_holds_takes_a_suffix() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        register_context(&d, Some("cc-sess-0001-abcd"), None, PrincipalId::new());
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(reply["label"], "cc-sess-0001-abcd-2");
        register_context(&d, Some("cc-sess-0001-zzzz"), None, PrincipalId::new());
        register_context(&d, Some("cc-sess-0001-zzzz-2"), None, PrincipalId::new());
        let other = d
            .dispatch(&argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-0001-zzzz", "--character", "kohai-tester"]), &caller)
            .await;
        assert_eq!(data(&other)["label"], "cc-sess-0001-zzzz-3");
    }

    /// A directory the kernel refuses is dropped, the context still made,
    /// and the label still takes the directory's name.
    #[tokio::test]
    async fn a_refused_cwd_creates_without_it_and_says_so() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let result = attach(&d, &caller, &["--character", "kohai-tester", "--cwd", "/no/such/place/proj"]).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("created without it"), "{}", result.message());
        let reply = data(&result);
        assert!(reply["cwd_refused"].as_str().is_some_and(|r| r.contains("--cwd")), "{reply}");
        assert_eq!(reply["label"], "cc-proj-sess-000");
    }

    #[tokio::test]
    async fn host_is_stamped_on_creation_only() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let reply = attach_ok(&d, &caller, &["--character", "kohai-tester", "--host", "zorak"]).await;
        let ctx = id(&reply["context_id"]);
        assert_eq!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().origin_host.as_deref(), Some("zorak"));
        attach_ok(&d, &caller, &["--character", "kohai-tester", "--host", "elsewhere"]).await;
        assert_eq!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().origin_host.as_deref(), Some("zorak"));
    }

    /// A session is an MCP session by its binding, a subagent's child too;
    /// a context merely under the hub is not.
    ///
    /// Falsified by reading `forked_from` against the hub pointer again.
    #[tokio::test]
    async fn a_bound_context_is_an_mcp_session_top_level_or_child() {
        let d = test_dispatcher().await;
        let (_, amy) = console(&d);
        let hub = hub(&d);
        let session = id(&attach_ok(&d, &amy, AS).await["context_id"]);
        let performer = d.kernel_db().lock().get_context(session).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(session);
        let own = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let child = id(&attach_ok(&d, &own, &["--subagent", "agent-1"]).await["context_id"]);
        let stray = register_context(&d, Some("under-the-hub"), Some(hub), PrincipalId::new());
        let db = d.kernel_db().lock();
        assert!(db.is_mcp_session(session).unwrap());
        assert!(db.is_mcp_session(child).unwrap(), "a subagent's context is a session's too");
        assert!(!db.is_mcp_session(stray).unwrap(), "a child of the hub that no binding names");
        assert!(db.context_facts(child).unwrap().is_mcp_session);
    }

    #[tokio::test]
    async fn list_and_show_report_bindings_with_their_state() {
        let d = test_dispatcher().await;
        let (_, amy) = console(&d);
        let session = attach_ok(&d, &amy, AS).await;
        let session_ctx = id(&session["context_id"]);
        let performer = d.kernel_db().lock().get_context(session_ctx).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(session_ctx);
        let own = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let child = attach_ok(&d, &own, &["--subagent", "agent-1", "--type", "Plan"]).await;
        end(&d, &amy, "archive", id(&child["context_id"])).await;

        let listed = d.dispatch(&argv(&["session", "list"]), &amy).await;
        assert!(listed.is_ok(), "{}", listed.message());
        let rows = data(&listed);
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0]["subagent_id"].is_null() && rows[0]["live"] == true);
        assert_eq!((rows[1]["subagent_id"].as_str(), rows[1]["live"].as_bool(), rows[1]["state"].as_str()), (Some("agent-1"), Some(false), Some("archived")));
        let lines: Vec<&str> = listed.message().lines().collect();
        assert!(!lines[0].starts_with(' ') && lines[1].starts_with("  "), "{}", listed.message());
        let none = d.dispatch(&argv(&["session", "list", "--agent", "codex"]), &amy).await;
        assert_eq!(data(&none), serde_json::json!([]));

        let by_session = data(&d.dispatch(&argv(&["session", "show", "sess-0001-abcd"]), &amy).await);
        // The keys `list` prints are accepted as they are.
        let by_key = data(&d.dispatch(&argv(&["session", "show", "claude-code/sess-0001-abcd"]), &amy).await);
        assert_eq!(by_key["context_id"], session["context_id"]);
        let child_key = d.dispatch(&argv(&["session", "show", "claude-code/sess-0001-abcd/agent-1"]), &amy).await;
        assert!(child_key.is_ok(), "{}", child_key.message());
        assert_eq!(data(&child_key)["context_id"], child["context_id"]);
        let unknown = d.dispatch(&argv(&["session", "show", "claude-code/sess-0001-abcd/agent-nope"]), &amy).await;
        assert!(unknown.message().contains("no binding"), "{}", unknown.message());
        assert_eq!(by_session["context_id"], session["context_id"]);
        assert_eq!(by_session["subagents"].as_array().unwrap().len(), 1);
        let by_context = data(&d.dispatch(&argv(&["session", "show", &id(&child["context_id"]).to_hex()]), &amy).await);
        assert_eq!(by_context["subagent_id"], "agent-1");
        let missing = d.dispatch(&argv(&["session", "show", "nothing-here"]), &amy).await;
        assert!(!missing.is_ok());
    }

    #[test]
    fn labels_follow_the_agent_and_directory() {
        assert_eq!(session_label("claude-code", "12345678-aaaa", Some("/home/a/proj")), "cc-proj-12345678");
        // Without a directory the id is a name someone chose (a script, kjc),
        // so it is kept whole, and a session named for its agent is just the agent.
        assert_eq!(session_label("codex", "ab", None), "codex-ab");
        assert_eq!(session_label("kjc", "deploy-tonight", None), "kjc-deploy-tonight");
        assert_eq!(session_label("kjc", "kjc", None), "kjc");
        assert_eq!(subagent_label("cc-proj-1", Some("Explore"), "zzzzzzzzzz"), "cc-proj-1-Explore-zzzzzzzz");
        assert_eq!(subagent_label("cc-proj-1", None, "z"), "cc-proj-1-agent-z");
        // A child whose id is its type (the bridge's one `misc` child) is not named twice.
        assert_eq!(subagent_label("cc-proj-1", Some("misc"), "misc"), "cc-proj-1-misc");
    }

    #[test]
    fn session_verbs_classify_by_effect() {
        use crate::kj::effect::{Effect, classify};
        let effect = |parts: &[&str]| classify(&argv(parts)).unwrap();
        assert_eq!(effect(&["session", "attach", "--agent", "a", "--session", "s"]), Effect::Write);
        assert_eq!(effect(&["session", "list"]), Effect::Read);
        assert_eq!(effect(&["session", "show", "x"]), Effect::Read);
    }

    #[tokio::test]
    async fn help_names_every_flag() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let top = d.dispatch(&argv(&["session", "--help"]), &caller).await;
        for verb in ["attach", "list", "show"] {
            assert!(top.message().contains(verb), "{verb}: {}", top.message());
        }
        let attach = d.dispatch(&argv(&["session", "attach", "--help"]), &caller).await;
        for flag in ["--agent", "--session", "--subagent", "--type", "--character", "--cwd", "--host"] {
            assert!(attach.message().contains(flag), "{flag}: {}", attach.message());
        }
    }
}
