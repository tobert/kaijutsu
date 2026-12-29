//! `kj tool` — a context's bound tools and the ones it has loaded
//! (`docs/tools.md`).
//!
//! ```text
//! kj tool list [-c <ctx>] [--loaded]
//! kj tool search <query> [--limit N]
//! kj tool show <name>
//! kj tool load [-c <ctx>] <name>…
//! ```
//!
//! A load writes one `ToolLoaded` notification block per instance into the
//! target's log, and the request builder offers only loaded tools. Loading
//! never widens the binding: a name outside it is refused, and nothing is
//! written unless every name resolves.

use std::collections::{BTreeSet, HashSet};

use clap::{Parser, Subcommand};
use kaijutsu_types::{ContentType, ContextId};

use crate::mcp::loaded::{LoadedTool, load_payload, loaded_set};
use crate::mcp::tool_rank;
use crate::mcp::{ContextToolBinding, InstanceId, KernelTool};

use super::effect::{Classify, Effect};
use super::refs::resolve_context_arg;
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "tool",
    about = "Find bound tools and load them into a context's requests",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct ToolArgs {
    #[command(subcommand)]
    command: ToolCommand,
}

#[derive(Subcommand, Debug)]
enum ToolCommand {
    /// List the tools the context is bound to; loaded ones are marked.
    #[command(alias = "ls")]
    List {
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// Only the loaded tools.
        #[arg(long)]
        loaded: bool,
    },
    /// Search the current context's bound tools by words that describe the
    /// task, best first. Each hit says whether it is loaded.
    Search {
        /// Words to match against instance, tool, description, and parameters.
        query: String,
        /// Most hits to print (default 10, at most 50). 0 means the default.
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Print a bound tool's full description and input schema without
    /// loading it.
    Show {
        /// A tool's visible name, or <instance>:<tool>.
        name: String,
    },
    /// Load bound tools so the context's next request carries their
    /// definitions. Takes effect at the next model call.
    Load {
        /// Target context: . (default) | .parent | <label> | <hex prefix>.
        /// Another context needs its supervisor's performer or its lineage root.
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// A tool's visible name, <instance>:<tool>, or an instance for all
        /// of its bound tools.
        #[arg(required = true)]
        names: Vec<String>,
    },
}

impl Classify for ToolArgs {
    fn effect(&self) -> Effect {
        match self.command {
            ToolCommand::List { .. } | ToolCommand::Search { .. } | ToolCommand::Show { .. } => Effect::Read,
            ToolCommand::Load { .. } => Effect::Write,
        }
    }
}

/// Resolve `name` against the bound tools: a visible name, then
/// `instance:tool`, then a bare instance for every bound tool on it. An
/// instance that is not registered has no tool list to check, so its
/// `instance:tool` resolves against the binding alone and is `pending`.
fn resolve_name(
    name: &str,
    bound: &[(String, KernelTool)],
    binding: &ContextToolBinding,
    registered: &HashSet<InstanceId>,
) -> Option<(Vec<LoadedTool>, bool)> {
    let key = |kt: &KernelTool| (kt.instance.clone(), kt.name.clone());
    if let Some((_, kt)) = bound.iter().find(|(visible, _)| visible == name) {
        return Some((vec![key(kt)], false));
    }
    if let Some((instance, tool)) = name.split_once(':') {
        if let Some((_, kt)) = bound.iter().find(|(_, kt)| kt.instance.as_str() == instance && kt.name == tool) {
            return Some((vec![key(kt)], false));
        }
        let id = InstanceId::new(instance);
        if !instance.is_empty() && !tool.is_empty() && !registered.contains(&id) && binding.allows_tool(&id, tool) {
            return Some((vec![(id, tool.to_string())], true));
        }
        return None;
    }
    let all: Vec<LoadedTool> = bound.iter().filter(|(_, kt)| kt.instance.as_str() == name).map(|(_, kt)| key(kt)).collect();
    (!all.is_empty()).then_some((all, false))
}

/// The refusal for a name that resolves to nothing `target` is bound to.
fn not_bound(name: &str, target: ContextId, bound: &[(String, KernelTool)]) -> String {
    format!(
        "'{name}' is not bound to {}. Bound instances: {}. \
         `kj tool list` names each tool; `kj binding allow` widens the binding.",
        target.short(),
        bound_instances(bound)
    )
}

/// `builtin.file (3), builtin.shell (1)`: each bound instance and its tool count.
fn bound_instances(bound: &[(String, KernelTool)]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (_, kt) in bound {
        match counts.iter_mut().find(|(i, _)| *i == kt.instance.as_str()) {
            Some((_, n)) => *n += 1,
            None => counts.push((kt.instance.as_str(), 1)),
        }
    }
    if counts.is_empty() {
        return "none".to_string();
    }
    counts.iter().map(|(i, n)| format!("{i} ({n})")).collect::<Vec<_>>().join(", ")
}

/// What a list of names resolved to.
#[derive(Default)]
struct Resolved {
    tools: Vec<LoadedTool>,
    /// The names whose instance is not registered yet.
    pending: Vec<String>,
}

impl KjDispatcher {
    pub(crate) async fn dispatch_tool(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_args::<ToolArgs>("tool", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        match parsed.command {
            ToolCommand::List { context, loaded } => self.tool_list(context.as_deref(), loaded, caller).await,
            ToolCommand::Search { query, limit } => self.tool_search(&query, limit, caller).await,
            ToolCommand::Show { name } => self.tool_show(&name, caller).await,
            ToolCommand::Load { context, names } => self.tool_load(context.as_deref(), &names, caller).await,
        }
    }

    fn tool_target(&self, arg: Option<&str>, caller: &KjCaller) -> Result<ContextId, String> {
        let db = self.kernel_db().lock();
        resolve_context_arg(arg, caller, &db)
    }

    /// The target's bound tools and its loaded set.
    async fn tool_state(
        &self,
        target: ContextId,
        caller: &KjCaller,
    ) -> Result<(Vec<(String, KernelTool)>, BTreeSet<LoadedTool>), String> {
        let bound = self
            .kernel()
            .list_bound_tools(target, caller.inv.principal_id)
            .await
            .map_err(|e| format!("could not read the binding of {}: {e}", target.short()))?;
        let blocks = self
            .block_store()
            .block_snapshots(target)
            .map_err(|e| format!("could not read the log of {}: {e}", target.short()))?;
        Ok((bound, loaded_set(&blocks)))
    }

    async fn tool_list(&self, ctx: Option<&str>, only_loaded: bool, caller: &KjCaller) -> KjResult {
        let target = match self.tool_target(ctx, caller) {
            Ok(t) => t,
            Err(e) => return KjResult::Err(format!("kj tool list: {e}")),
        };
        let (bound, loaded) = match self.tool_state(target, caller).await {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj tool list: {e}")),
        };
        let is_loaded = |kt: &KernelTool| loaded.contains(&(kt.instance.clone(), kt.name.clone()));
        let shown: Vec<&(String, KernelTool)> =
            bound.iter().filter(|(_, kt)| !only_loaded || is_loaded(kt)).collect();
        let loaded_count = bound.iter().filter(|(_, kt)| is_loaded(kt)).count();
        let mut lines = vec![format!(
            "context {}: {} bound, {} loaded",
            target.short(),
            bound.len(),
            loaded_count
        )];
        for (visible, kt) in &shown {
            let mark = if is_loaded(kt) { "loaded" } else { "" };
            lines.push(format!("{mark:<7} {visible}  ({}:{})", kt.instance.as_str(), kt.name));
        }
        let data = serde_json::json!(shown.iter().map(|(visible, _)| visible).collect::<Vec<_>>());
        KjResult::ok_ephemeral_with_data(lines.join("\n"), ContentType::Plain, data)
    }

    async fn tool_search(&self, query: &str, limit: Option<u32>, caller: &KjCaller) -> KjResult {
        let state = match self.tool_target(None, caller) {
            Ok(target) => self.tool_state(target, caller).await,
            Err(e) => Err(e),
        };
        let found = state.and_then(|(bound, loaded)| tool_rank::search(&bound, &loaded, query, limit));
        match found {
            Ok(found) => {
                let names: Vec<&serde_json::Value> = found.hits.iter().map(|hit| &hit["name"]).collect();
                let data = serde_json::json!(names);
                KjResult::ok_ephemeral_with_data(found.text, ContentType::Plain, data)
            }
            Err(e) => KjResult::Err(format!("kj tool search: {e}")),
        }
    }

    async fn tool_show(&self, name: &str, caller: &KjCaller) -> KjResult {
        let target = match self.tool_target(None, caller) {
            Ok(t) => t,
            Err(e) => return KjResult::Err(format!("kj tool show: {e}")),
        };
        let (bound, loaded) = match self.tool_state(target, caller).await {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj tool show: {e}")),
        };
        let resolved = match self.resolve_tool_names(target, &bound, std::slice::from_ref(&name.to_string())).await {
            Ok(resolved) => resolved,
            Err(e) => return KjResult::Err(format!("kj tool show: {e}")),
        };
        if !resolved.pending.is_empty() {
            return KjResult::Err(format!(
                "kj tool show: '{name}' is bound, but its instance is not running, so it has no definition yet"
            ));
        }

        // A server's definitions together can pass the shell's output limit.
        if resolved.tools.len() > 1 {
            return KjResult::Err(format!(
                "kj tool show: '{name}' is an instance with {} bound tools; name one of them. \
                 `kj tool search '<words>'` finds it by task",
                resolved.tools.len()
            ));
        }

        let mut sections = Vec::new();
        let mut data = Vec::new();
        for (visible, kt) in &bound {
            let key = (kt.instance.clone(), kt.name.clone());
            if !resolved.tools.contains(&key) {
                continue;
            }
            let is_loaded = loaded.contains(&key);
            let state = if is_loaded { "loaded" } else { "not loaded" };
            let schema = match serde_json::to_string_pretty(&kt.input_schema) {
                Ok(schema) => schema,
                Err(e) => return KjResult::Err(format!("kj tool show: could not print the schema of '{visible}': {e}")),
            };
            sections.push(format!(
                "{visible}  ({}:{})  {state}\n\n{}\n\ninput schema:\n{schema}",
                kt.instance.as_str(),
                kt.name,
                kt.description.as_deref().unwrap_or("(no description)")
            ));
            data.push(serde_json::json!({
                "name": visible,
                "instance": kt.instance.as_str(),
                "tool": kt.name,
                "loaded": is_loaded,
                "description": kt.description,
                "input_schema": kt.input_schema,
            }));
        }
        KjResult::ok_ephemeral_with_data(sections.join("\n\n"), ContentType::Plain, serde_json::json!(data))
    }

    /// Resolve every one of `names` against `target`'s bound tools, or refuse
    /// the first that names none. `load` and `show` share it.
    async fn resolve_tool_names(
        &self,
        target: ContextId,
        bound: &[(String, KernelTool)],
        names: &[String],
    ) -> Result<Resolved, String> {
        let broker = self.kernel().broker();
        let binding = broker
            .binding_checked(&target)
            .await
            .map_err(|e| format!("could not read the binding of {}: {e}", target.short()))?;
        let registered: HashSet<InstanceId> = broker.instances_snapshot().await.into_keys().collect();
        let mut resolved = Resolved::default();
        for name in names {
            let Some((tools, is_pending)) = resolve_name(name, bound, &binding, &registered) else {
                return Err(not_bound(name, target, bound));
            };
            if is_pending {
                resolved.pending.push(name.clone());
            }
            for tool in tools {
                if !resolved.tools.contains(&tool) {
                    resolved.tools.push(tool);
                }
            }
        }
        Ok(resolved)
    }

    /// A context's performer and its rc lifecycle load into it; a
    /// lifecycle also loads into its actor; any other caller needs the
    /// target's supervisor holder or lineage root, the authority that moves,
    /// rotates, and archives it. An archived context takes no loads.
    fn authorize_tool_load(&self, target: ContextId, caller: &KjCaller) -> Result<(), String> {
        use crate::kernel_db::GovernedAct;
        let row = {
            let db = self.kernel_db().lock();
            db.get_context(target)
                .map_err(|e| format!("could not read context {}: {e}", target.short()))?
                .ok_or_else(|| format!("context {} has no row", target.short()))?
        };
        if row.archived_at.is_some() {
            return Err(format!(
                "context {} is archived; promote it first (`kj context promote '{}'`)",
                target.short(),
                target.short()
            ));
        }
        if caller.inv.context_id == Some(target) && (caller.privileged || row.performer == Some(caller.inv.actor_id)) {
            return Ok(());
        }
        if caller.privileged {
            return self.require_lifecycle_authority(target, caller, GovernedAct::LoadTools);
        }
        self.require_authority(target, caller, GovernedAct::LoadTools).map(|_| ())
    }

    /// Write one `ToolLoaded` block per instance into `target`. Each block is
    /// its own write, so a fault part way leaves the earlier ones recorded.
    pub(super) fn write_loads(
        &self,
        target: ContextId,
        groups: &[(InstanceId, Vec<String>)],
        author: kaijutsu_types::PrincipalId,
    ) -> Result<Vec<String>, String> {
        let mut summaries = Vec::new();
        for (instance, tools) in groups {
            let summary = format!("loaded {}: {}", instance.as_str(), tools.join(", "));
            let payload = load_payload(instance, tools.clone());
            self.block_store()
                .insert_notification_block_as(target, None, &payload, summary.clone(), Some(author))
                .map_err(|e| format!("could not record the load in {}: {e}", target.short()))?;
            summaries.push(summary);
        }
        Ok(summaries)
    }

    /// Carry `source`'s loaded set into the fork `child`: the fork copied
    /// the binding, and the loads ride with it whatever blocks the fork
    /// kept. A load block the fork drops by id (`dropped`) stays dropped.
    pub(crate) fn carry_tool_loads(
        &self,
        source: ContextId,
        child: ContextId,
        dropped: impl Fn(&kaijutsu_types::BlockSnapshot) -> bool,
        author: kaijutsu_types::PrincipalId,
    ) -> Result<(), String> {
        let read = |ctx: ContextId| {
            self.block_store().block_snapshots(ctx).map_err(|e| format!("could not read the log of {}: {e}", ctx.short()))
        };
        let groups = carried_loads(&read(source)?, &read(child)?, dropped);
        self.write_loads(child, &groups, author).map(|_| ())
    }

    async fn tool_load(&self, ctx: Option<&str>, names: &[String], caller: &KjCaller) -> KjResult {
        let target = match self.tool_target(ctx, caller) {
            Ok(t) => t,
            Err(e) => return KjResult::Err(format!("kj tool load: {e}")),
        };
        if let Err(refusal) = self.authorize_tool_load(target, caller) {
            return KjResult::Err(format!("kj tool load: {refusal}"));
        }
        let (bound, loaded) = match self.tool_state(target, caller).await {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj tool load: {e}")),
        };
        // Resolve every name before writing anything.
        let Resolved { tools: wanted, pending } = match self.resolve_tool_names(target, &bound, names).await {
            Ok(resolved) => resolved,
            Err(e) => return KjResult::Err(format!("kj tool load: {e}")),
        };
        let (already, new): (Vec<LoadedTool>, Vec<LoadedTool>) =
            wanted.into_iter().partition(|t| loaded.contains(t));

        let groups = group_by_instance(&new);
        let mut lines = match self.write_loads(target, &groups, caller.inv.principal_id) {
            Ok(lines) => lines,
            Err(e) => return KjResult::Err(format!("kj tool load: {e}")),
        };
        if !pending.is_empty() {
            lines.push(format!(
                "not running yet, so offered once registered: {}",
                pending.join(", ")
            ));
        }
        if !already.is_empty() {
            let mut names: Vec<String> = already.iter().map(|(i, t)| format!("{}:{t}", i.as_str())).collect();
            names.sort();
            lines.push(format!("already loaded: {}", names.join(", ")));
        }
        let data: Vec<String> = new.iter().map(|(i, t)| format!("{}:{t}", i.as_str())).collect();
        KjResult::ok_with_data(lines.join("\n"), serde_json::json!(data))
    }
}

/// `tools` grouped by instance, in the order each instance first appears.
fn group_by_instance(tools: &[LoadedTool]) -> Vec<(InstanceId, Vec<String>)> {
    let mut groups: Vec<(InstanceId, Vec<String>)> = Vec::new();
    for (instance, tool) in tools {
        match groups.iter_mut().find(|(i, _)| i == instance) {
            Some((_, names)) => names.push(tool.clone()),
            None => groups.push((instance.clone(), vec![tool.clone()])),
        }
    }
    groups
}

/// What a fork child must load to match its source: the source's counted
/// loads, less any the fork drops by id and any the child already counts,
/// grouped by instance in source log order.
pub(super) fn carried_loads(
    source: &[kaijutsu_types::BlockSnapshot],
    child: &[kaijutsu_types::BlockSnapshot],
    dropped: impl Fn(&kaijutsu_types::BlockSnapshot) -> bool,
) -> Vec<(InstanceId, Vec<String>)> {
    let have = loaded_set(child);
    let kept: Vec<kaijutsu_types::BlockSnapshot> = source
        .iter()
        .filter(|b| crate::mcp::loaded::is_tool_load(b) && !dropped(b))
        .cloned()
        .collect();
    let mut ordered: Vec<LoadedTool> = Vec::new();
    for block in &kept {
        let counted = loaded_set(std::slice::from_ref(block));
        let Some(n) = block.notification.as_ref() else { continue };
        for tool in &n.tools {
            let key = (InstanceId::new(n.instance.as_str()), tool.clone());
            if counted.contains(&key) && !have.contains(&key) && !ordered.contains(&key) {
                ordered.push(key);
            }
        }
    }
    group_by_instance(&ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{caller_with_context, register_context, test_dispatcher};
    use crate::mcp::{Capability, ContextToolBinding};
    use kaijutsu_types::{DocKind, PrincipalId};
    use crate::kj::test_helpers::argv;

    async fn dispatcher() -> KjDispatcher {
        let d = test_dispatcher().await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel()
            .register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        d
    }

    /// A context bound to `caps` only, with a block document.
    async fn bound_context(d: &KjDispatcher, label: &str, caps: &[Capability]) -> ContextId {
        let ctx = register_context(d, Some(label), None, PrincipalId::system());
        d.block_store().create_document(ctx, DocKind::Conversation, None).expect("create_document");
        let mut binding = ContextToolBinding::new();
        for cap in caps {
            binding.grant(cap.clone());
        }
        d.kernel().broker().set_binding(ctx, binding).await.expect("set binding");
        ctx
    }

    fn file() -> InstanceId {
        InstanceId::new("builtin.file")
    }

    fn loaded(d: &KjDispatcher, ctx: ContextId) -> BTreeSet<LoadedTool> {
        loaded_set(&d.block_store().block_snapshots(ctx).unwrap())
    }

    fn block_count(d: &KjDispatcher, ctx: ContextId) -> usize {
        d.block_store().block_snapshots(ctx).unwrap().len()
    }

    /// A caller performing `ctx`, as its model's shell is, with a host-only
    /// authority ceiling broad enough for the test's bindings.
    async fn performer(d: &KjDispatcher, ctx: ContextId) -> KjCaller {
        use crate::vfs::VfsOps;
        let caller = caller_with_context(ctx);
        let name = format!("tool-performer-{}", caller.inv.actor_id.short());
        let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc"))
            .await
            .expect("resolve /config/rc")
            .expect("/config/rc is host-backed");
        crate::authority_seed::write_authority_file_if_absent(
            &rc_host,
            &name,
            "version = 1\n\n[native]\ngrants = [\"*\", \"facade:*\", \"builtin.turn\", \"builtin.notes\"]\n",
        )
        .expect("seed test performer authority.toml");
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..crate::kj::test_helpers::character_row(caller.inv.actor_id, name)
            })
            .unwrap();
            db.update_performer(ctx, Some(caller.inv.actor_id)).unwrap();
        }
        caller
    }

    fn file_and_shell() -> Vec<Capability> {
        vec![Capability::Instance(file()), Capability::Facade("shell".into())]
    }

    #[tokio::test]
    async fn a_load_writes_one_block_per_instance() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;

        let r = d.dispatch(&argv(&["tool", "load", "read", "shell", "edit"]), &me).await;
        assert!(r.is_ok(), "{}", r.message());
        let want: BTreeSet<LoadedTool> = [
            (file(), "edit".to_string()),
            (file(), "read".to_string()),
            (InstanceId::new("builtin.shell"), "shell".to_string()),
        ]
        .into();
        assert_eq!(loaded(&d, ctx), want);
        let loads: Vec<_> = d.block_store().block_snapshots(ctx).unwrap().into_iter()
            .filter(crate::mcp::loaded::is_tool_load).collect();
        assert_eq!(loads.len(), 2, "one block per instance: {loads:?}");
        assert_eq!(loads[0].content, "loaded builtin.file: read, edit");
        assert_eq!(loads[0].id.principal_id, me.inv.principal_id, "the requester authors the load");
    }

    #[tokio::test]
    async fn an_unbound_name_fails_and_leaves_the_log_unchanged() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        let before = block_count(&d, ctx);

        // `notes` is a real builtin, just not bound here.
        let r = d.dispatch(&argv(&["tool", "load", "read", "notes"]), &me).await;
        assert!(!r.is_ok(), "an unbound name must be refused");
        assert!(r.message().contains("'notes' is not bound"), "{}", r.message());
        assert!(r.message().contains("builtin.file (5)"), "names what is bound: {}", r.message());
        assert_eq!(block_count(&d, ctx), before, "a refused load writes nothing, not even `read`");
    }

    #[tokio::test]
    async fn a_repeat_load_writes_nothing_and_says_so() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        assert!(d.dispatch(&argv(&["tool", "load", "read"]), &me).await.is_ok());
        let before = block_count(&d, ctx);

        let r = d.dispatch(&argv(&["tool", "load", "builtin.file:read"]), &me).await;
        assert!(r.is_ok(), "{}", r.message());
        assert_eq!(block_count(&d, ctx), before);
        assert!(r.message().contains("already loaded: builtin.file:read"), "{}", r.message());
    }

    #[tokio::test]
    async fn a_bare_instance_loads_only_its_bound_tools() {
        let d = dispatcher().await;
        let caps = vec![
            Capability::Tool { instance: file(), tool: "read".into() },
            Capability::Tool { instance: file(), tool: "edit".into() },
        ];
        let ctx = bound_context(&d, "reader", &caps).await;
        let r = d.dispatch(&argv(&["tool", "load", "builtin.file"]), &performer(&d, ctx).await).await;
        assert!(r.is_ok(), "{}", r.message());
        let want: BTreeSet<LoadedTool> = [(file(), "edit".to_string()), (file(), "read".to_string())].into();
        assert_eq!(loaded(&d, ctx), want, "write is not bound, so it is not loaded");
    }

    #[tokio::test]
    async fn list_marks_the_loaded_tools() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        assert!(d.dispatch(&argv(&["tool", "load", "read"]), &me).await.is_ok());

        let r = d.dispatch(&argv(&["tool", "list", "--loaded"]), &me).await;
        let KjResult::Ok { message, data, .. } = &r else { panic!("{r:?}") };
        assert_eq!(data.as_ref().unwrap(), &serde_json::json!(["read"]), "{message}");
        let r = d.dispatch(&argv(&["tool", "list"]), &me).await;
        assert!(r.message().starts_with(&format!("context {}: 10 bound, 1 loaded", ctx.short())), "{}", r.message());
    }

    /// A supervisor's performer loads into its actor, within the actor's binding.
    #[tokio::test]
    async fn a_supervisor_loads_into_its_actor_and_no_further() {
        let d = dispatcher().await;
        let supervisor = bound_context(&d, "senpai", &file_and_shell()).await;
        let actor = bound_context(&d, "kohai", &[Capability::Facade("shell".into())]).await;
        let stranger = bound_context(&d, "stranger", &file_and_shell()).await;
        let supervisor_caller = performer(&d, supervisor).await;
        let actor_caller = performer(&d, actor).await;
        {
            let db = d.kernel_db().lock();
            db.update_performer(supervisor, Some(supervisor_caller.inv.actor_id)).unwrap();
            db.set_context_supervisor(actor, Some(supervisor)).unwrap();
        }

        let r = d.dispatch(&argv(&["tool", "load", "-c", "kohai", "shell"]), &supervisor_caller).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(loaded(&d, actor).contains(&(InstanceId::new("builtin.shell"), "shell".to_string())));
        let load = d.block_store().block_snapshots(actor).unwrap().into_iter()
            .find(crate::mcp::loaded::is_tool_load).unwrap();
        assert_eq!(load.id.principal_id, supervisor_caller.inv.principal_id);

        // The supervisor holds builtin.file; the actor does not.
        let before = block_count(&d, actor);
        let r = d.dispatch(&argv(&["tool", "load", "-c", "kohai", "read"]), &supervisor_caller).await;
        assert!(!r.is_ok() && r.message().contains("not bound"), "{}", r.message());
        assert_eq!(block_count(&d, actor), before);

        let before = block_count(&d, stranger);
        let r = d.dispatch(&argv(&["tool", "load", "-c", "stranger", "shell"]), &supervisor_caller).await;
        assert!(!r.is_ok(), "an unrelated context is refused");
        assert!(r.message().contains("may load tools into it"), "{}", r.message());
        assert_eq!(block_count(&d, stranger), before);

        // An actor cannot load into its supervisor either.
        let r = d.dispatch(&argv(&["tool", "load", "-c", "senpai", "shell"]), &actor_caller).await;
        assert!(!r.is_ok(), "{}", r.message());
    }

    #[tokio::test]
    async fn an_excluded_load_no_longer_counts() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        assert!(d.dispatch(&argv(&["tool", "load", "read"]), &me).await.is_ok());
        let load = d.block_store().block_snapshots(ctx).unwrap().into_iter()
            .find(crate::mcp::loaded::is_tool_load).unwrap();
        let r = d.dispatch(&argv(&["stage", "exclude", &load.id.to_key()]), &me).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(loaded(&d, ctx).is_empty());
    }

    /// A caller joined to a context it does not perform (`kj context switch`)
    /// is not that context's own load: it needs the supervisor rule.
    #[tokio::test]
    async fn joining_a_context_does_not_make_its_loads_your_own() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "victim", &file_and_shell()).await;
        let performer_caller = performer(&d, ctx).await;
        let visitor = caller_with_context(ctx);
        assert_ne!(visitor.inv.actor_id, performer_caller.inv.actor_id);
        let before = block_count(&d, ctx);
        let r = d.dispatch(&argv(&["tool", "load", "read"]), &visitor).await;
        assert!(!r.is_ok(), "{}", r.message());
        assert_eq!(block_count(&d, ctx), before);
    }

    #[tokio::test]
    async fn an_archived_context_takes_no_loads() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "gone", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        d.kernel_db().lock().archive_context(ctx).unwrap();
        let r = d.dispatch(&argv(&["tool", "load", "read"]), &me).await;
        assert!(!r.is_ok() && r.message().contains("is archived"), "{}", r.message());
    }

    /// An instance that is not registered yet (an external server still
    /// starting) loads by `instance:tool` when the binding grants it, and
    /// says so; an ungranted one is still refused.
    #[tokio::test]
    async fn a_granted_tool_on_an_absent_instance_loads_pending() {
        let d = dispatcher().await;
        let desk = InstanceId::new("external.desk");
        let ctx = bound_context(&d, "engineer", &[Capability::Tool { instance: desk.clone(), tool: "status".into() }]).await;
        let me = performer(&d, ctx).await;
        let r = d.dispatch(&argv(&["tool", "load", "external.desk:status"]), &me).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(r.message().contains("not running yet"), "{}", r.message());
        assert!(loaded(&d, ctx).contains(&(desk, "status".to_string())));
        let r = d.dispatch(&argv(&["tool", "load", "external.desk:chair_set"]), &me).await;
        assert!(!r.is_ok(), "an ungranted tool is refused: {}", r.message());
    }

    #[tokio::test]
    async fn search_prints_the_command_that_loads_its_hits() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        assert!(d.dispatch(&argv(&["tool", "load", "edit"]), &me).await.is_ok());
        let before = block_count(&d, ctx);

        let r = d.dispatch(&argv(&["tool", "search", "read a file"]), &me).await;
        let KjResult::Ok { message, data, .. } = &r else { panic!("{r:?}") };
        assert_eq!(data.as_ref().unwrap()[0], "read", "{message}");
        assert!(message.lines().any(|l| l.starts_with("edit  builtin.file  loaded  ")), "{message}");
        assert_eq!(block_count(&d, ctx), before, "a search loads nothing");

        let command = message.lines().last().unwrap();
        let words: Vec<&str> = command
            .strip_prefix("kj ")
            .unwrap_or_else(|| panic!("no load command: {message}"))
            .split(' ')
            .map(|w| w.trim_matches('\''))
            .collect();
        let r = d.dispatch(&argv(&words), &me).await;
        assert!(r.is_ok(), "{command}: {}", r.message());
        assert!(loaded(&d, ctx).contains(&(file(), "read".to_string())));

        let r = d.dispatch(&argv(&["tool", "search", "file", "--limit", "1"]), &me).await;
        let KjResult::Ok { data, .. } = &r else { panic!("{r:?}") };
        assert_eq!(data.as_ref().unwrap().as_array().unwrap().len(), 1);
        assert!(!d.dispatch(&argv(&["tool", "search", "--", "--"]), &me).await.is_ok());
    }

    #[tokio::test]
    async fn search_and_show_reach_only_bound_tools() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        // `builtin.notes` is registered in this kernel and not bound here.
        let r = d.dispatch(&argv(&["tool", "search", "notes"]), &me).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(!r.message().contains("builtin.notes"), "{}", r.message());
        let r = d.dispatch(&argv(&["tool", "show", "notes"]), &me).await;
        assert!(!r.is_ok() && r.message().contains("'notes' is not bound"), "{}", r.message());

        // The same query finds it once it is bound.
        d.kernel().broker().bind(ctx, InstanceId::new("builtin.notes")).await.unwrap();
        let r = d.dispatch(&argv(&["tool", "search", "notes"]), &me).await;
        assert!(r.message().contains("builtin.notes"), "{}", r.message());
    }

    #[tokio::test]
    async fn show_prints_the_schema_and_loads_nothing() {
        let d = dispatcher().await;
        let ctx = bound_context(&d, "worker", &file_and_shell()).await;
        let me = performer(&d, ctx).await;
        let before = block_count(&d, ctx);

        for name in ["read", "builtin.file:read"] {
            let r = d.dispatch(&argv(&["tool", "show", name]), &me).await;
            let KjResult::Ok { message, data, .. } = &r else { panic!("{r:?}") };
            assert!(message.starts_with("read  (builtin.file:read)  not loaded\n\n"), "{message}");
            assert!(message.contains("input schema:\n{") && message.contains("\"properties\""), "{message}");
            assert_eq!(data.as_ref().unwrap().as_array().unwrap().len(), 1);
        }
        let r = d.dispatch(&argv(&["tool", "show", "builtin.file"]), &me).await;
        assert!(!r.is_ok() && r.message().contains("an instance with 5 bound tools"), "{}", r.message());
        assert_eq!(block_count(&d, ctx), before);
        assert!(loaded(&d, ctx).is_empty());
    }

    /// An instance that is not registered yet has no definition to print.
    #[tokio::test]
    async fn show_of_a_pending_tool_says_it_is_not_running() {
        let d = dispatcher().await;
        let desk = InstanceId::new("external.desk");
        let ctx = bound_context(&d, "engineer", &[Capability::Tool { instance: desk, tool: "status".into() }]).await;
        let r = d.dispatch(&argv(&["tool", "show", "external.desk:status"]), &performer(&d, ctx).await).await;
        assert!(!r.is_ok() && r.message().contains("is not running"), "{}", r.message());
    }
}
