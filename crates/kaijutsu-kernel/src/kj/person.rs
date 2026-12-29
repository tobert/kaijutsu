//! An agent does not change kaijutsu itself; a person does.
//!
//! [`VERBS`] says for every `kj` verb that writes something whether it changes
//! kaijutsu: its configuration, its standing rules, who judges a seat, or what
//! a seat may do. [`KjDispatcher::hold_for_person`] applies that to the final
//! argv, after the shell has expanded it and piped content is folded in, so
//! the spelling of the command does not matter. A caller who is not a person
//! gets an ask that only a person answers, and the verb runs when the same
//! call is made again after the allow.
//!
//! No gate key, learned rule, uncovered tier or judge answers such an ask.
//! `docs/approval-identity.md` states the rule.

use std::path::Path;

use clap::parser::ValueSource;
use kaijutsu_types::PrincipalId;
use tokio_util::sync::CancellationToken;

use super::{effect, KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{CharacterRow, KernelDb, KernelDbError, KernelDbResult};
use crate::mcp::{Capability, InstanceId};

/// The `tool` an ask raised here records. With `Origin::KjVerb` it marks an
/// ask only a person answers.
pub(crate) const PERSON_TOOL: &str = "kj.person";

#[derive(Clone, Copy, Debug)]
enum Rule {
    /// Ordinary work, or a change of nothing this rule covers. The verb's own
    /// checks are unchanged.
    Open,
    /// Changes kaijutsu.
    Person,
    /// Changes kaijutsu when one of `person` is on the command line. Every
    /// argument of the verb is in one list or the other.
    Flags {
        person: &'static [&'static str],
        /// Read by the test that keeps every argument decided.
        #[cfg_attr(not(test), allow(dead_code))]
        open: &'static [&'static str],
    },
}

/// Every verb that writes, by its canonical path, with its decision. A test
/// fails when a writing verb is missing. A verb that is missing anyway is
/// treated as [`Rule::Person`].
const VERBS: &[(&str, Rule)] = &[
    ("rc add", Rule::Person),
    ("rc rm", Rule::Person),
    ("config reset", Rule::Person),
    ("hook add", Rule::Person),
    ("hook remove", Rule::Person),
    ("context create", Rule::Flags {
        person: &["guardian"],
        open: &["character", "name", "parent", "supervisor", "execution", "workspace", "cwd_optional", "cwd", "env", "isolated"],
    }),
    ("context set", Rule::Flags {
        // A move by `--supervisor` counts only when it changes a judge or the
        // person at the top.
        person: &["guardian", "no_guardian", "egress_allow", "supervisor"],
        open: &["context", "egress_deny", "cwd", "env"],
    }),
    ("character create", Rule::Flags {
        // A copy takes the template's model, guardian and rc directory.
        person: &["root", "model", "rc_dir", "guardian", "from"],
        open: &["name", "max_tokens"],
    }),
    ("character set", Rule::Flags {
        // A console has no guardian, and `--cas` widens what a character reads.
        person: &["root", "no_root", "rc_dir", "console", "no_console", "guardian", "no_guardian", "cas", "no_cas"],
        open: &["name", "pings", "no_pings"],
    }),
    ("character model set", Rule::Person),
    ("character model unset", Rule::Person),
    ("character model hosted set", Rule::Person),
    ("character model hosted remove", Rule::Person),
    // A slot names the model that judges or distills for a character.
    ("character slot set", Rule::Person),
    ("character slot unset", Rule::Person),
    ("ledger allow", Rule::Flags { person: &["remember"], open: &["request_id", "family", "verbose", "json"] }),
    ("ledger forget", Rule::Person),
    ("binding allow", Rule::Person),
    ("binding refresh", Rule::Person),
    ("backend set", Rule::Person),
    ("backend remove", Rule::Person),
    ("backend model set", Rule::Person),
    ("backend model remove", Rule::Person),
    ("backend login", Rule::Person),
    ("backend logout", Rule::Person),
    ("alias set", Rule::Person),
    ("alias remove", Rule::Person),
    ("embedding set", Rule::Person),
    ("embedding off", Rule::Person),
    ("mcp reload", Rule::Person),
    ("mcp restart", Rule::Person),
    ("mcp login", Rule::Person),
    ("mcp logout", Rule::Person),
    ("policy set", Rule::Person),
    // Work in a context, on boards, between seats and on the instrument.
    ("context switch", Rule::Open),
    ("context scratch", Rule::Open),
    ("context rebind", Rule::Open),
    ("context unset", Rule::Open),
    ("context rename", Rule::Open),
    ("context rotate", Rule::Open),
    ("context archive", Rule::Open),
    ("context conclude", Rule::Open),
    ("context promote", Rule::Open),
    ("context demote", Rule::Open),
    ("context pause", Rule::Open),
    ("context resume", Rule::Open),
    ("context wake-cancel", Rule::Open),
    ("context retag", Rule::Open),
    ("context hydrate", Rule::Open),
    ("context control add", Rule::Open),
    ("context control rm", Rule::Open),
    ("context control clear", Rule::Open),
    ("workspace create", Rule::Open),
    ("workspace add", Rule::Open),
    ("workspace bind", Rule::Open),
    ("workspace remove", Rule::Open),
    ("preset save", Rule::Open),
    ("preset remove", Rule::Open),
    ("preset reseed", Rule::Open),
    ("backend decide", Rule::Open),
    ("decide ask", Rule::Open),
    ("decide compare", Rule::Open),
    ("price set", Rule::Open),
    ("price set-tool", Rule::Open),
    ("price import", Rule::Open),
    ("character retire", Rule::Open),
    ("handoff note", Rule::Open),
    ("handoff signoff", Rule::Open),
    ("cas put", Rule::Open),
    ("cas get", Rule::Open),
    ("block cat", Rule::Open),
    ("block original", Rule::Open),
    ("cas rm", Rule::Open),
    ("cc send", Rule::Open),
    ("ledger deny", Rule::Open),
    ("ledger cancel", Rule::Open),
    ("ledger escalate", Rule::Open),
    ("ledger signal add", Rule::Open),
    ("db backup", Rule::Open),
    ("db checkpoint", Rule::Open),
    ("audio keep", Rule::Open),
    ("audio snapshot", Rule::Open),
    ("audio keep-retry", Rule::Open),
    ("audio keep-cancel", Rule::Open),
    ("audio render", Rule::Open),
    ("midi send note", Rule::Open),
    ("midi send cc", Rule::Open),
    ("midi send pc", Rule::Open),
    ("midi send sysex", Rule::Open),
    ("midi identify", Rule::Open),
    ("midi panic", Rule::Open),
    ("roster status", Rule::Open),
    // `/config` writes by path meet the caller's reach (`vfs::config_writes`).
    ("cp", Rule::Open),
    ("vi open", Rule::Open),
    ("vi keys", Rule::Open),
    ("vi insert", Rule::Open),
    ("vi save", Rule::Open),
    ("vi quit", Rule::Open),
    ("play", Rule::Open),
    ("rc skip", Rule::Open),
    ("swap ack", Rule::Open),
    ("swap discard", Rule::Open),
    ("system quiesce", Rule::Open),
    ("system resume", Rule::Open),
    ("council build", Rule::Open),
    ("gate replay", Rule::Open),
    ("watch add", Rule::Open),
    ("watch rm", Rule::Open),
    ("block reproject", Rule::Open),
    ("block append", Rule::Open),
    ("block status", Rule::Open),
    ("block edit insert", Rule::Open),
    ("block edit delete", Rule::Open),
    ("block edit replace", Rule::Open),
    ("block create", Rule::Open),
    ("board add-note", Rule::Open),
    ("board create", Rule::Open),
    ("board set", Rule::Open),
    ("board post", Rule::Open),
    ("board reply", Rule::Open),
    ("board edit", Rule::Open),
    ("board resolve", Rule::Open),
    ("board reopen", Rule::Open),
    ("board archive", Rule::Open),
    ("board pin", Rule::Open),
    ("board unpin", Rule::Open),
    ("board lock", Rule::Open),
    ("board unlock", Rule::Open),
    ("board hide", Rule::Open),
    ("board unhide", Rule::Open),
    ("board promote", Rule::Open),
    ("actor suspend", Rule::Open),
    ("actor wake", Rule::Open),
    ("actor cancel", Rule::Open),
    ("actor retire", Rule::Open),
    // These two only narrow.
    ("binding revoke", Rule::Open),
    ("binding reset", Rule::Open),
    ("tool load", Rule::Open),
    ("doc create", Rule::Open),
    ("doc delete", Rule::Open),
    ("attach", Rule::Open),
    ("transport attach", Rule::Open),
    ("transport detach", Rule::Open),
    ("transport play", Rule::Open),
    ("transport pause", Rule::Open),
    ("transport stop", Rule::Open),
    ("transport tempo", Rule::Open),
    ("transport ooda", Rule::Open),
    ("transport autostart", Rule::Open),
    ("transport clock", Rule::Open),
    ("transport rotate", Rule::Open),
    ("transport delete", Rule::Open),
    ("transport repeat", Rule::Open),
    ("fork", Rule::Open),
    ("drive", Rule::Open),
    ("ping", Rule::Open),
    ("session attach", Rule::Open),
    // A sidecar's own turn and its tools' asks, in its own context.
    ("session settle-turn", Rule::Open),
    ("session gate-tool", Rule::Open),
    ("session abandon-ask", Rule::Open),
    ("interrupt", Rule::Open),
    ("xr whisper", Rule::Open),
    ("xr choices", Rule::Open),
    ("xr calm", Rule::Open),
    ("xr resume", Rule::Open),
    ("xr toggle-calm", Rule::Open),
    ("xr rec", Rule::Open),
    ("xr dist", Rule::Open),
    ("xr bpm", Rule::Open),
    ("xr bar", Rule::Open),
    ("xr part", Rule::Open),
    ("xr recenter", Rule::Open),
    ("xr react", Rule::Open),
    ("xr quit", Rule::Open),
    ("stage commit", Rule::Open),
    ("stage include", Rule::Open),
    ("stage exclude", Rule::Open),
    ("drift push", Rule::Open),
    ("drift notify", Rule::Open),
    ("drift pull", Rule::Open),
    ("drift merge", Rule::Open),
    ("drift flush", Rule::Open),
    ("drift cancel", Rule::Open),
    ("drift edge rm", Rule::Open),
    ("cache add", Rule::Open),
    ("cache clear", Rule::Open),
    ("shadow describe", Rule::Open),
    ("synth", Rule::Open),
    ("kaish primer", Rule::Open),
];

/// Each verb decided by its arguments, with the ones that are covered.
#[cfg(test)]
pub(super) fn flag_decided_verbs() -> Vec<(&'static str, &'static [&'static str])> {
    VERBS.iter().filter_map(|(path, rule)| match rule {
        Rule::Flags { person, .. } => Some((*path, *person)),
        _ => None,
    }).collect()
}

/// The one edit the catalog keeper makes without a person: what a provider
/// says about a model, on a row that exists and that no guardian runs. Every
/// argument on the command line is in one of these lists, or the call asks.
struct CatalogEdit {
    leaf: &'static str,
    /// Which row is edited.
    row: [&'static str; 2],
    inert: &'static [&'static str],
}

const CATALOG_EDIT: CatalogEdit = CatalogEdit {
    leaf: "backend model set",
    row: ["backend", "model"],
    inert: &["context_window", "max_tokens", "effort", "thinking_budget", "thinking_style"],
};

/// A parsed invocation of a verb this rule covers.
struct Gated {
    leaf: String,
    matches: clap::ArgMatches,
}

impl Gated {
    fn value(&self, id: &str) -> Option<&str> {
        self.matches.try_get_one::<String>(id).ok().flatten().map(String::as_str)
    }

    fn given(&self, id: &str) -> bool {
        self.matches.try_contains_id(id).unwrap_or(false)
            && self.matches.value_source(id) == Some(ValueSource::CommandLine)
    }
}

/// The verb `argv` reaches and its own matches. `Ok(None)` when this rule does
/// not cover it: a read, ordinary work, or a request for help. `Err` when the
/// words reach a covered command tree and do not parse, so nothing runs.
fn gated(argv: &[String]) -> Result<Option<Gated>, clap::Error> {
    use clap::error::ErrorKind;
    let argv = effect::parser_argv(argv);
    let matches = match effect::cached_kj_args_command().try_get_matches_from(&argv) {
        Ok(matches) => matches,
        Err(error) if matches!(
            error.kind(),
            ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                | ErrorKind::DisplayVersion | ErrorKind::MissingSubcommand
        ) => return Ok(None),
        Err(error) => {
            let verb = argv.first().map(|word| super::house::canonical(word)).unwrap_or_default();
            let covered = VERBS.iter().any(|(leaf, rule)| {
                !matches!(rule, Rule::Open) && leaf.split(' ').next() == Some(verb)
            });
            return if covered { Err(error) } else { Ok(None) };
        }
    };
    let mut path = Vec::new();
    let mut leaf = &matches;
    while let Some((name, below)) = leaf.subcommand() {
        path.push(name.to_string());
        leaf = below;
    }
    let gated = Gated { leaf: path.join(" "), matches: leaf.clone() };
    let rule = VERBS.iter().find(|(path, _)| *path == gated.leaf).map(|(_, rule)| *rule);
    let covered = match rule {
        Some(Rule::Open) => false,
        Some(Rule::Person) => true,
        // A create with no flag can still pick an rc directory by its name,
        // which only the run-time check can see.
        Some(Rule::Flags { person, .. }) => gated.leaf == "character create" || person.iter().any(|flag| gated.given(flag)),
        None => !matches!(effect::classify(&argv), Ok(effect::Effect::Read)),
    };
    Ok(covered.then_some(gated))
}

/// Root-console administration verbs refused on `UiKernel.executeKj`
/// (must ride `kaijutsu-console`'s `Console.executeKj` instead), in addition
/// to every verb gated by [`VERBS`] as requiring a person.
fn is_console_admin_leaf(leaf: &str) -> bool {
    matches!(
        leaf,
        "system quiesce"
            | "system resume"
            | "binding allow"
            | "binding revoke"
            | "binding refresh"
            | "mcp reload"
            | "mcp restart"
            | "backend set"
            | "backend remove"
    ) || leaf == "db"
        || leaf.starts_with("db ")
        || leaf == "hook"
        || leaf.starts_with("hook ")
        || leaf == "alias"
        || leaf.starts_with("alias ")
}

/// Returns `Some(leaf)` when `argv` requires the `kaijutsu-console` subsystem
/// (either a `kj::person` verb or a root-console administration verb).
/// Help requests and ordinary reads/writes return `None`.
pub fn requires_console_subsystem(argv: &[String]) -> Option<String> {
    if effect::is_help_request(argv) {
        return None;
    }
    match gated(argv) {
        Ok(Some(g)) => return Some(g.leaf),
        Err(_) => {
            let expanded = effect::parser_argv(argv);
            let verb = expanded
                .first()
                .map(|w| super::house::canonical(w))
                .unwrap_or_default();
            return Some(verb.to_string());
        }
        Ok(None) => {}
    }
    let expanded = effect::parser_argv(argv);
    let matches = match effect::cached_kj_args_command().try_get_matches_from(&expanded) {
        Ok(m) => m,
        Err(_) => {
            let verb = expanded
                .first()
                .map(|w| super::house::canonical(w))
                .unwrap_or_default();
            if matches!(verb, "db" | "hook" | "alias") {
                return Some(verb.to_string());
            }
            return None;
        }
    };
    let mut path = Vec::new();
    let mut leaf = &matches;
    while let Some((name, below)) = leaf.subcommand() {
        path.push(name.to_string());
        leaf = below;
    }
    let leaf = path.join(" ");
    is_console_admin_leaf(&leaf).then_some(leaf)
}

/// Whether `source` plans a `kj` command this rule covers. Words the plan
/// cannot read are not guessed at; the check at run time sees them.
pub(crate) fn plans_a_gated_verb(source: &str) -> bool {
    use kaish_types::plan::PlannedValue;
    let Ok(statements) = kaish_kernel::plan_program(source) else { return false };
    statements.iter().flat_map(|statement| statement.plan.commands.iter())
        .filter(|command| command.name == "kj")
        .any(|command| {
            let words: Vec<String> = command.args.iter()
                .map_while(|arg| match arg {
                    PlannedValue::Literal { value, .. } => Some(value.clone()),
                    _ => None,
                })
                .collect();
            matches!(gated(&words), Ok(Some(_)))
        })
}

/// The arguments of a call that name a context, with the word given.
/// `None` is the context the caller is in.
fn context_words(gated: &Gated) -> Vec<(&'static str, Option<&str>)> {
    let (target, others): (Option<&'static str>, &[&'static str]) = match gated.leaf.as_str() {
        "context set" => (Some("context"), &["supervisor"]),
        "context create" => (Some("parent"), &["supervisor"]),
        "binding allow" | "binding refresh" => (Some("ctx"), &[]),
        "character set" => (None, &["console"]),
        _ => (None, &[]),
    };
    target.map(|arg| (arg, gated.value(arg))).into_iter()
        .chain(others.iter().filter_map(|arg| gated.value(arg).map(|word| (*arg, Some(word)))))
        .collect()
}

/// Whether a call names a context by a word that can come to mean another one.
fn moves_with_a_label(gated: &Gated) -> bool {
    context_words(gated).iter().any(|(_, word)| {
        word.is_some_and(|word| word != "." && kaijutsu_types::ContextId::parse(word).is_err())
    })
}

/// What `kj character create --from` would copy from `template`, one line each.
fn template_lines(db: &KernelDb, template: &CharacterRow) -> KernelDbResult<Vec<String>> {
    let backend = |id| Ok::<_, KernelDbError>(db.get_backend(id)?.map_or_else(|| "a removed backend".to_string(), |row| row.name));
    let mut lines = vec![
        format!("from: character {} = {}", template.name, template.principal_id.to_hex()),
        format!("  rc directory: {}", template.rc_dir.as_deref().unwrap_or("none")),
    ];
    lines.push(match db.get_character_guardian(template.principal_id)? {
        Some(id) => format!("  guardian: {} = {}", db.get_character(id)?.map_or_else(String::new, |row| row.name), id.to_hex()),
        None => "  guardian: none".to_string(),
    });
    // The rows whole: any of their settings is copied, so any change asks again.
    if let Some(row) = db.get_character_model(template.principal_id)? {
        lines.push(format!("  model: {}/{} {row:?}", backend(row.backend_id)?, row.model));
    }
    for row in db.list_character_slots(template.principal_id)? {
        lines.push(format!("  slot {}: {}/{} {row:?}", row.role, backend(row.backend_id)?, row.model));
    }
    Ok(lines)
}

/// The action word and path of a `hook add` whose body is a file.
fn hook_file(gated: &Gated) -> Option<(String, String)> {
    if gated.leaf != "hook add" {
        return None;
    }
    let action = gated.value("action_json")?;
    let parsed: serde_json::Value = serde_json::from_str(action).ok()?;
    (parsed.get("type")?.as_str()? == "kaish_path")
        .then_some((action.to_string(), parsed.get("path")?.as_str()?.to_string()))
}

/// What [`KjDispatcher::hold_for_person`] decided.
pub(super) enum Hold {
    Run,
    /// A person allowed it, and these words hold what they read.
    RunAs(Vec<String>),
    Held(KjResult),
}

/// The statement an ask records: the final argv, quoted so that it reads back
/// as the same words.
fn rendered(argv: &[String]) -> String {
    let mut argv = argv.to_vec();
    super::parse::strip_flag(&mut argv, &["--confirm", "--json"]);
    let words = argv.iter().map(|word| {
        let plain = !word.is_empty()
            && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
        if plain { word.clone() } else { crate::runtime::structured::kaish_quote(word) }
    });
    std::iter::once("kj".to_string()).chain(words).collect::<Vec<_>>().join(" ")
}

/// Principals a test treats as the catalog keeper.
#[cfg(test)]
pub(super) static TEST_CATALOG_KEEPERS: std::sync::Mutex<Vec<PrincipalId>> = std::sync::Mutex::new(Vec::new());

impl KjDispatcher {
    /// Whether the caller keeps the model catalog. Nobody does yet: this waits
    /// for the capability of the human-only config agent, and is where that
    /// capability is asked for.
    fn is_catalog_keeper(&self, _caller: &KjCaller) -> bool {
        #[cfg(test)]
        if TEST_CATALOG_KEEPERS.lock().unwrap().contains(&_caller.inv.actor_id) {
            return true;
        }
        false
    }

    /// Whether a person is the caller. The rc lifecycle, the kernel itself and
    /// the host's offline `kj` count. A connection holding a key that is not
    /// its principal's `user` key is a bridge or tool, not the person.
    fn person_at_hand(&self, caller: &KjCaller) -> Result<bool, String> {
        let session = caller.inv.session_id;
        if caller.privileged || caller.inv.actor_id == PrincipalId::system() || self.kernel().session_is_host_admin(session) {
            return Ok(true);
        }
        if self.kernel().session_holds_other_key(session) {
            return Ok(false);
        }
        self.kernel_db().lock().is_live_person(caller.inv.actor_id).map_err(|e| e.to_string())
    }

    /// `None` when a builtin tool may do what `kj <argv>` does now. Otherwise
    /// why not: the refusal the verb would give, or that a person has to allow
    /// it first. `tool` names the route, and its ask is its own: an allow of
    /// the tool call does not run the verb, or the reverse.
    pub(crate) async fn hold_tool_for_person(
        &self, tool: &str, argv: Vec<String>, inv: &crate::invocation::Invocation, cancel: CancellationToken,
    ) -> Option<String> {
        let caller = KjCaller { inv: inv.clone(), confirmed: false, privileged: false, cancel };
        match self.hold_for_person(&argv, &caller, Some(tool), false).await {
            Hold::Held(held) => Some(held.message().to_string()),
            Hold::Run | Hold::RunAs(_) => None,
        }
    }

    /// `None` when `argv` may run now. Otherwise the answer the caller gets:
    /// the verb's own refusal, or that a person has to allow this call first.
    pub(super) async fn hold_for_person(
        &self, argv: &[String], caller: &KjCaller, tool: Option<&str>, person_allowed: bool,
    ) -> Hold {
        let gated = match gated(argv) {
            Ok(Some(gated)) => gated,
            Ok(None) => return Hold::Run,
            Err(error) => {
                return match self.person_at_hand(caller) {
                    Ok(true) => Hold::Run,
                    Ok(false) if person_allowed => Hold::Run,
                    Ok(false) => Hold::Held(KjResult::Err(format!("kj: {error}"))),
                    Err(error) => Hold::Held(KjResult::Err(format!("kj: could not read who is calling: {error}"))),
                };
            }
        };
        let name = format!("kj {}", gated.leaf);
        match self.person_at_hand(caller) {
            Ok(true) => return Hold::Run,
            Ok(false) => {}
            Err(error) => return Hold::Held(KjResult::Err(format!("{name}: could not read who is calling: {error}"))),
        }
        let file = hook_file(&gated);
        // A person who allowed the command text saw a path, not the file; a
        // label, not the context it names when the command runs; a template,
        // not what it holds; and an ask id, not what a rule would be learned
        // from.
        if person_allowed && file.is_none() && !moves_with_a_label(&gated) && !gated.given("from") && gated.leaf != "ledger allow" {
            return Hold::Run;
        }
        match self.refusal_before_the_ask(&gated, argv, caller).await {
            Ok(Before::Ask) => {}
            Ok(Before::Run) => return Hold::Run,
            Err(refusal) => return Hold::Held(refusal),
        }
        // What the ask shows is what runs: a body named by path is read now and
        // installed as text.
        let mut run_as = None;
        // An allow is matched against these, so it holds for the ids it showed.
        let mut shown = match self.named(&gated, caller) {
            Ok(lines) => lines,
            Err(refusal) => return Hold::Held(refusal),
        };
        if let Some((action, path)) = file {
            let body = match self.kernel().broker().read_kaish_hook_body(&path).await {
                Ok(body) => body,
                Err(error) => return Hold::Held(KjResult::Err(format!("{name}: could not read {path}: {error}"))),
            };
            let mut pinned = argv.to_vec();
            if let Some(word) = pinned.iter_mut().rev().find(|word| **word == action) {
                *word = serde_json::json!({ "type": "kaish", "body": body }).to_string();
            }
            run_as = Some(pinned);
            shown.push(format!("The text of {path}, which is what the hook will run:\n{body}"));
        }
        if matches!(gated.leaf.as_str(), "mcp reload" | "mcp restart" | "mcp login") {
            match crate::mcp::external_registry::pending_changes(self.kernel(), gated.value("name")).await {
                Ok(changes) => shown.push(changes),
                Err(error) => return Hold::Held(KjResult::Err(format!("{name}: {error}"))),
            }
        }
        let shown = (!shown.is_empty()).then(|| shown.join("\n"));
        match self.ask_a_person(&gated, argv, caller, tool, shown.as_deref()).await {
            Some(held) => Hold::Held(held),
            None => run_as.map_or(Hold::Run, Hold::RunAs),
        }
    }

    /// Whether `gated` is [`CATALOG_EDIT`]'s edit.
    async fn is_catalog_edit(&self, gated: &Gated) -> Result<bool, KjResult> {
        if gated.leaf != CATALOG_EDIT.leaf {
            return Ok(false);
        }
        // The verb's arguments, not the matched ids: those include clap's
        // groups.
        let mut command = effect::cached_kj_args_command();
        for word in CATALOG_EDIT.leaf.split(' ') {
            let Some(below) = command.find_subcommand(word) else { return Ok(false) };
            command = below.clone();
        }
        let only_inert = command.get_arguments().map(|arg| arg.get_id().as_str()).all(|id| {
            !gated.given(id) || CATALOG_EDIT.row.contains(&id) || CATALOG_EDIT.inert.contains(&id)
        });
        let [backend, model] = CATALOG_EDIT.row.map(|arg| gated.value(arg));
        let (true, Some(backend), Some(model)) = (only_inert, backend, model) else { return Ok(false) };
        // Unreadable policy names nobody, so nothing is known to be unjudged.
        let Ok(config) = super::gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await else {
            return Ok(false);
        };
        self.row_exists_and_judges_nothing(&config, backend, model)
            .map_err(|e| KjResult::Err(format!("kj {}: {e}", gated.leaf)))
    }

    /// Whether `backend`/`model` has a row and no guardian or judge runs it.
    fn row_exists_and_judges_nothing(
        &self, config: &super::gate_policy::GateConfig, backend: &str, model: &str,
    ) -> crate::kernel_db::KernelDbResult<bool> {
        let db = self.kernel_db().lock();
        let Some(backend) = db.get_backend_by_name(backend)? else { return Ok(false) };
        if !db.list_backend_models(backend.backend_id)?.iter().any(|row| row.model_id == model) {
            return Ok(false);
        }
        let mut bound = Vec::new();
        for context in db.list_active_contexts()? {
            bound.extend(db.get_context_guardian(context.context_id)?);
        }
        let named = config.referenced_guardian_characters();
        for sheet in db.list_characters(false)? {
            let judges = matches!(sheet.rc_dir.as_deref(), Some("guardian" | "judge"))
                || bound.contains(&sheet.principal_id)
                || named.iter().any(|(_, name)| *name == sheet.name)
                || !db.list_characters_using_guardian(sheet.principal_id)?.is_empty();
            if !judges {
                continue;
            }
            let runs_it = db.get_character_model(sheet.principal_id)?
                .is_some_and(|row| row.backend_id == backend.backend_id && row.model == model)
                || db.list_character_slots(sheet.principal_id)?
                    .iter().any(|row| row.backend_id == backend.backend_id && row.model == model);
            if runs_it {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The contexts and characters a call names, one line each with the id the
    /// word means now. An omitted target is the context the caller is in.
    fn named(&self, gated: &Gated, caller: &KjCaller) -> Result<Vec<String>, KjResult> {
        let name = format!("kj {}", gated.leaf);
        let db = self.kernel_db().lock();
        let mut lines = Vec::new();
        for (arg, word) in context_words(gated) {
            let id = super::refs::resolve_context_arg(word, caller, &db)
                .map_err(|e| KjResult::Err(format!("{name}: {e}")))?;
            lines.push(format!("{arg}: context {} = {}", db.context_name(id), id.to_hex()));
        }
        let characters: &[&str] = match gated.leaf.as_str() {
            "context create" => &["character", "guardian"],
            "context set" | "character create" => &["guardian"],
            "character set" => &["name", "guardian"],
            leaf if leaf.starts_with("character ") => &["character"],
            _ => &[],
        };
        for arg in characters {
            let Some(word) = gated.value(arg) else { continue };
            // A name with no character yet is left to the verb.
            if let Some(sheet) = db.get_character_by_name(word).map_err(|e| KjResult::Err(format!("{name}: {e}")))? {
                lines.push(format!("{arg}: character {word} = {}", sheet.principal_id.to_hex()));
            }
        }
        if gated.leaf == "character create" && let Some(query) = gated.value("from") {
            let template = super::character::resolve_template(&db, query)
                .map_err(|e| KjResult::Err(format!("{name}: --from: {e}")))?;
            lines.extend(template_lines(&db, &template).map_err(|e| KjResult::Err(format!("{name}: --from: {e}")))?);
        }
        Ok(lines)
    }

    /// The verb's own checks, in the order the handler makes them, so that a
    /// call it would refuse is refused and not asked about. [`Before::Run`]
    /// leaves the call to the handler: it refuses the caller itself, or a
    /// person already wrote this write down as a grant.
    async fn refusal_before_the_ask(&self, gated: &Gated, argv: &[String], caller: &KjCaller) -> Result<Before, KjResult> {
        let cap = |capability: Capability, verb: &str| self.require_cap(caller, capability, verb);
        let live_person = || {
            self.kernel_db().lock().is_live_person(caller.inv.actor_id)
                .map_err(|e| KjResult::Err(format!("kj {}: {e}", gated.leaf)))
        };
        // `catalog` opens these verbs for reading; a write is refused, and not
        // asked about. `kj backend` has one write it does open.
        if let Some(verb @ ("rc" | "config" | "character")) = gated.leaf.split(' ').next() {
            self.require_non_catalog_entry(caller, verb)?;
        }
        match gated.leaf.as_str() {
            "rc add" | "rc rm" => {
                // A path the verb would refuse writes nothing.
                let Some(path) = gated.value("path").filter(|path| crate::rc::parse_rc_path(path).is_ok()) else {
                    return Ok(Before::Run);
                };
                if !live_person()? && self.config_writes(caller)
                    .check(self.kernel().vfs(), Path::new(path), crate::vfs::Reach::Follow).await.is_ok()
                {
                    return Ok(Before::Run);
                }
            }
            "config reset" => {
                let Some(Ok(path)) = gated.value("path").map(super::config::config_canonical) else {
                    return Ok(Before::Run);
                };
                self.config_writes(caller)
                    .check(self.kernel().vfs(), Path::new(&path), crate::vfs::Reach::Follow).await
                    .map_err(|e| KjResult::Err(format!("kj config reset: {e}")))?;
                if !live_person()? {
                    return Ok(Before::Run);
                }
            }
            "hook add" | "hook remove" => cap(Capability::ConfigWrite, "hook")?,
            "backend set" | "backend remove" | "backend model set" | "backend model remove"
            | "backend login" | "backend logout" => {
                self.backend_write_refusal(&argv[1..], caller).await?;
                if self.is_catalog_keeper(caller) && self.is_catalog_edit(gated).await? {
                    return Ok(Before::Run);
                }
            }
            "alias set" | "alias remove" => cap(Capability::ConfigWrite, "alias")?,
            "embedding set" | "embedding off" => cap(Capability::ConfigWrite, "embedding")?,
            "mcp reload" | "mcp restart" => cap(Capability::ConfigWrite, "mcp reload")?,
            "mcp login" => cap(Capability::ConfigWrite, "mcp login")?,
            "mcp logout" => cap(Capability::ConfigWrite, "mcp logout")?,
            "policy set" => cap(
                Capability::Tool { instance: InstanceId::new("builtin.policy"), tool: "policy_set".to_string() },
                "policy set",
            )?,
            "character set" => {
                cap(Capability::ConfigWrite, "character")?;
                // The handler refuses these whole calls to a non-person. They
                // are refused here, so no flag beside them is excused.
                if !live_person()? {
                    if gated.given("cas") || gated.given("no_cas") {
                        return Err(KjResult::Err(
                            "kj character set: only a person turns a character's CAS reads on or off; nothing changed".to_string(),
                        ));
                    }
                    let name = gated.value("name").unwrap_or_default();
                    let sheet = self.kernel_db().lock().get_character_by_name(name)
                        .map_err(|e| KjResult::Err(format!("kj character set: {e}")))?;
                    if gated.given("no_root")
                        && let Some(sheet) = sheet.filter(|sheet| sheet.root)
                    {
                        let why = self.kernel_db().lock().demote_refusal(&sheet, caller.inv.actor_id)
                            .map_err(|e| KjResult::Err(format!("kj character set: {e}")))?;
                        return Err(KjResult::Err(match why {
                            Some(why) => format!("kj character set: refused — {why}"),
                            None => format!("kj character set: only a person takes the root flag from {name}; nothing changed"),
                        }));
                    }
                }
            }
            "character create" => {
                cap(Capability::ConfigWrite, "character")?;
                if !["root", "model", "rc_dir", "guardian", "from"].iter().any(|flag| gated.given(flag)) {
                    // The directory defaults to the name, so that name picks
                    // it as `--rc` would. An existing character is returned
                    // unchanged, and a name with no directory is refused.
                    let name = gated.value("name").unwrap_or_default();
                    let exists = self.kernel_db().lock().get_character_by_name(name)
                        .map_err(|e| KjResult::Err(format!("kj character create: {e}")))?.is_some();
                    if exists || self.check_rc_dir(name, false).await.is_err() {
                        return Ok(Before::Run);
                    }
                }
            }
            leaf if leaf.starts_with("character ") => cap(Capability::ConfigWrite, "character")?,
            "context create" | "context set" => return self.context_refusal(argv, caller).await,
            "binding allow" => {
                let Some(capability) = gated.value("cap") else { return Ok(Before::Run) };
                self.binding_allow_refusal(capability, gated.value("ctx"), caller).await?;
            }
            "binding refresh" => {
                // Only a live root refreshes; the handler says so.
                if !live_person()? {
                    return Ok(Before::Run);
                }
            }
            "ledger allow" => {
                // Only the ask's reviewer answers it.
                let Some(request) = gated.value("request_id") else { return Ok(Before::Run) };
                let row = self.kernel_db().lock().get_approval(request)
                    .map_err(|e| KjResult::Err(format!("kj ledger: {e}")))?;
                let answerable = row.is_some_and(|row| {
                    row.status == approval_ledger::types::ApprovalStatus::Pending
                        && row.reviewer_id.as_deref() == Some(caller.inv.actor_id.as_bytes().as_slice())
                });
                if !answerable {
                    return Ok(Before::Run);
                }
            }
            "ledger forget" => {
                // Only the rule's maker forgets it.
                let Some(rule) = gated.value("rule_id") else { return Ok(Before::Run) };
                let made_by = {
                    let db = self.kernel_db().lock();
                    let conn = db.conn_for_ledger();
                    let read = |e| KjResult::Err(format!("kj ledger forget: {e}"));
                    match approval_ledger::rules::get_rule(conn, rule).map_err(read)? {
                        Some(row) => row.created_by,
                        None => approval_ledger::rules::get_family_rule(conn, rule).map_err(read)?.and_then(|row| row.created_by),
                    }
                };
                if made_by.as_deref() != Some(caller.inv.actor_id.as_bytes().as_slice()) {
                    return Ok(Before::Run);
                }
            }
            _ => {}
        }
        Ok(Before::Ask)
    }

    async fn ask_a_person(
        &self, gated: &Gated, argv: &[String], caller: &KjCaller, tool: Option<&str>, shown: Option<&str>,
    ) -> Option<KjResult> {
        let name = tool.map_or_else(|| format!("kj {}", gated.leaf), str::to_string);
        let mut call = match tool {
            Some(tool) => format!("{tool}: {}", rendered(argv)),
            None => rendered(argv),
        };
        // In the recorded statement, so an allow holds for this text only.
        if let Some(shown) = shown {
            call.push_str("\n\n");
            call.push_str(shown);
        }
        let mut description = format!(
            "change kaijutsu itself, which only a person allows. An allow lets this exact call run \
             once, when it is made again.\n\n{call}"
        );
        // An ask id alone does not say what a rule would be learned from.
        if gated.leaf == "ledger allow"
            && let Some(request) = gated.value("request_id")
        {
            let held = {
                let db = self.kernel_db().lock();
                approval_ledger::ask::load_ask_statements(db.conn_for_ledger(), request)
            };
            match held {
                Ok(held) => {
                    description.push_str("\n\nThe ask it remembers:");
                    for statement in held {
                        description.push('\n');
                        description.push_str(&statement.statement.rendered);
                    }
                }
                Err(e) => return Some(KjResult::Err(format!("{name}: could not read ask {request}: {e}"))),
            }
        }
        let spec = super::gate::GateSpec {
            publishes_pair: false,
            tool_call: None,
            origin: approval_ledger::types::Origin::KjVerb,
            instance: "builtin.kj".into(),
            tool: PERSON_TOOL.into(),
            hook_id: None,
            description,
            authorized_label: name.clone(),
            statements: vec![super::gate::GatedStatement {
                rendered: call,
                statement_kind: "kj_verb".into(),
                // A free variable keeps the ledger from learning a standing allow.
                vars: vec![("ARGS".into(), approval_ledger::types::VarBinding::Free)],
                source_index: None,
            }],
            exec_source: None,
            exec_stdin: None,
            planned: Vec::new(),
        };
        let outcome = Box::pin(super::gate::run_gate(
            self.kernel(), caller, spec, self.kernel().ledger_flows(), &super::gate_policy::no_config(),
        )).await;
        if outcome.allowed() {
            return None;
        }
        let headline = match outcome.verdict {
            super::gate::GateVerdict::Pending => "waiting for a person",
            _ => "a person's approval is needed and was not given",
        };
        Some(KjResult::Err(format!("{name}: {headline} [{}]: {}", outcome.ask_description(), outcome.reason)))
    }
}

pub(super) enum Before {
    Ask,
    Run,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::kj::reflect::{clause_argv, reflect_leaves, synthesize_clause};

    /// A new verb that writes, or a new argument on a verb decided by its
    /// arguments, fails here until [`VERBS`] says whether it changes kaijutsu.
    #[test]
    fn every_writing_verb_has_a_decision() {
        let mut writing = BTreeSet::new();
        for leaf in reflect_leaves() {
            let clause = synthesize_clause(&leaf);
            let argv = clause_argv(&clause);
            let mut command = effect::cached_kj_args_command();
            for word in leaf.path.split(' ') {
                command = command.find_subcommand(word).unwrap().clone();
            }
            let path = leaf.path.clone();
            // A flag can turn a read into a write (`--out`).
            let writes_with_a_flag = command.get_arguments().filter_map(|arg| arg.get_long().map(|long| (arg, long))).any(|(arg, long)| {
                let mut argv = argv.clone();
                argv.push(format!("--{long}"));
                if arg.get_action().takes_values() {
                    argv.push(crate::kj::reflect::placeholder_for(arg));
                }
                matches!(effect::classify(&argv), Ok(effect::Effect::Write | effect::Effect::Destroy))
            });
            if effect::classify(&argv).unwrap() == effect::Effect::Read && !writes_with_a_flag {
                continue;
            }
            if let Some((_, Rule::Flags { person, open })) = VERBS.iter().find(|(listed, _)| *listed == path) {
                let declared: BTreeSet<&str> = person.iter().chain(open.iter()).copied().collect();
                let actual: BTreeSet<&str> = command.get_arguments()
                    .map(|arg| arg.get_id().as_str()).filter(|id| *id != "help").collect();
                assert_eq!(declared, actual, "`kj {path}`: every argument is decided");
            }
            writing.insert(path);
        }
        let listed: BTreeSet<String> = VERBS.iter().map(|(path, _)| path.to_string()).collect();
        assert_eq!(listed.len(), VERBS.len(), "a verb is listed once");
        let undecided: Vec<_> = writing.difference(&listed).collect();
        assert!(undecided.is_empty(), "say in VERBS whether these change kaijutsu: {undecided:?}");
        // `synth` and `kaish` write or not by their argument, so a synthesized
        // clause reads as either.
        let gone: Vec<_> = listed.difference(&writing)
            .filter(|path| !matches!(path.as_str(), "synth" | "kaish primer")).collect();
        assert!(gone.is_empty(), "VERBS names verbs that do not write: {gone:?}");
    }

    /// An argument that is covered on one verb, on a verb listed as open, is
    /// either a new way to the same change or an exception to record here.
    #[test]
    fn an_open_verb_takes_no_covered_argument_unrecorded() {
        let covered: BTreeSet<&str> = VERBS.iter()
            .filter_map(|(_, rule)| match rule {
                Rule::Flags { person, .. } => Some(person.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect();
        let mut found = BTreeSet::new();
        for (path, _) in VERBS.iter().filter(|(_, rule)| matches!(rule, Rule::Open)) {
            let mut command = effect::cached_kj_args_command();
            for word in path.split(' ') {
                command = command.find_subcommand(word).unwrap_or_else(|| panic!("no verb `kj {path}`")).clone();
            }
            for arg in command.get_arguments().map(|arg| arg.get_id().as_str()) {
                if covered.contains(arg) {
                    found.insert((path.to_string(), arg.to_string()));
                }
            }
        }
        let excepted: BTreeSet<(String, String)> = OPEN_EXCEPTIONS.iter()
            .map(|(path, arg)| (path.to_string(), arg.to_string())).collect();
        assert_eq!(found, excepted, "decide the new argument in VERBS, or record why it is open");
    }

    /// Open verbs that take an argument named like a covered one.
    const OPEN_EXCEPTIONS: &[(&str, &str)] = &[
        // When a price takes effect.
        ("price set", "from"),
        ("price set-tool", "from"),
        // The label on a sidecar's own usage report.
        ("session settle-turn", "model"),
        // Names the model or judge that one call asks; nothing is bound.
        ("backend decide", "model"),
        ("decide ask", "model"),
        ("gate replay", "guardian"),
        ("gate replay", "model"),
        // Names the model a price is recorded for.
        ("price set", "model"),
        // A standing deny only narrows.
        ("ledger deny", "remember"),
        // A stored object to play, not a character's CAS reads.
        ("play", "cas"),
    ];

    #[test]
    fn a_covered_verb_is_found_by_any_of_its_names_and_help_is_not_covered() {
        let covers = |line: &str| matches!(gated(&clause_argv(line)), Ok(Some(_)));
        for line in ["kj rc remove /config/rc/a/create/S00-x.kai", "kj ctx set . --guardian g", "kj backend rm b"] {
            assert!(covers(line), "{line}");
        }
        for line in ["kj rc add --help", "kj rc help", "kj rc list", "kj context set . --cwd /tmp", "kj context create me"] {
            assert!(!covers(line), "{line}");
        }
    }
}
