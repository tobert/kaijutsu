//! The statements of a shell case: each planned command as kaish planned
//! it, with what the kernel can resolve before anything runs
//! (`docs/approval-identity.md`, "The shell case").
//!
//! [`gather`] reads the facts that need the kernel: the mount table, how
//! each command name resolves, and which named paths exist. [`statements`]
//! is pure: it builds the case's `statements` from the plan and those facts.
//!
//! Resolution never runs anything. A command name resolves the way the
//! context shell resolves it: a tool the submission defines, then a kaijutsu
//! builtin, then a kaish builtin, then a host program on the context's
//! `PATH`, then a kaijutsu tool. Aliases and `.kai` scripts on `PATH` are
//! not resolved. An argument is shown as a path only when it names an
//! existing file or directory; the entry says where the word lands, not
//! that the command reads it as a path. A redirect target is always a path.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use kaish_kernel::PlannedStatement;
use kaish_types::plan::{PlannedCommand, PlannedValue};
use serde::Serialize;

use super::gate::elide;
use super::quote::{one_line, quoted, word};
use super::programs::{MOVERS, resolve, unwrap_command};

/// Statement bytes shown in full before later statements are shortened.
const FULL_BUDGET: usize = 16 * 1024;
/// Statement bytes shown at all; later statements are counted, not shown.
const SHORT_BUDGET: usize = 20 * 1024;
/// Top-level commands shown per statement.
const MAX_COMMANDS: usize = 32;
/// Arguments shown per command.
const MAX_ARGS: usize = 48;
/// Bytes shown of one word, redirect target, or substitution.
const MAX_WORD: usize = 512;
/// Bytes shown of a heredoc body.
const MAX_HEREDOC: usize = 2048;
/// Bytes shown of a statement's rendering.
const MAX_RENDERED: usize = 4096;
/// Bytes shown of a shortened statement's rendering.
const SHORT_RENDERED: usize = 256;
/// Paths [`gather`] checks for existence, per submission.
const MAX_CHECKED: usize = 4096;
/// Bytes shown of each git diff preview (`staged_diff` / `unstaged_diff`) in
/// a shell case.
const MAX_GIT_DIFF: usize = 8 * 1024;

/// Mounts the context shell adds over the kernel mount table, with whether
/// each is read-only, as `EmbeddedKaish` mounts them in a writable shell.
const SHELL_MOUNTS: [(&str, bool); 2] =
    [(kaijutsu_types::paths::DOCS_ROOT, false), (kaijutsu_types::paths::SWAP_ROOT, true)];

/// Why a relative path after a `cd` is not resolved.
const AFTER_CD: &str = "an earlier cd in this submission sets the directory this relative path lands in";

/// What the case says about mount access when every planned command is a
/// builtin or kaijutsu tool (no host, dynamic, or unresolved command).
pub(crate) const MOUNT_ACCESS_BUILTINS: &str =
    "ro mounts refuse writes by kaish builtins and redirects; rw mounts allow them.";

/// What the case says about mount access when a submission includes a host,
/// dynamic, or unresolved command that is not limited by kaijutsu mounts.
pub(crate) const MOUNT_ACCESS: &str = "ro mounts refuse writes by kaish builtins and redirects; \
     rw mounts allow them. A host program is not limited by kaijutsu mounts.";

/// What a command name runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Runs {
    /// A tool an earlier `tool NAME { ... }` in the submission defines.
    Defined,
    /// A tool the context shell registers itself, such as `kj`.
    KaijutsuBuiltin,
    KaishBuiltin,
    /// A host program, with its path.
    Host(String),
    /// No builtin or kaijutsu tool has the name, and the context's loadout
    /// does not let it run host programs.
    HostRefused,
    /// A kaijutsu tool, run in the kernel, with its MCP instance id (e.g. `external.docs`).
    Tool(String),
    /// No builtin, host program, or kaijutsu tool has the name.
    NotFound,
    /// A kaish script file, `NAME.kai` in a `PATH` directory.
    KaishScript(String),
    /// The name expands when the statement runs.
    Dynamic,
    /// The kernel could not read what resolves it; the cause.
    Unresolved(String),
}

impl Runs {
    fn words(&self) -> &'static str {
        match self {
            Self::Defined => "a tool this submission defines",
            Self::KaijutsuBuiltin => "kaijutsu builtin",
            Self::KaishBuiltin => "kaish builtin",
            Self::Host(_) => "host program",
            Self::HostRefused => {
                "not found: no builtin, kaish script or kaijutsu tool has this name as the context stands, and it may not run host programs"
            }
            Self::Tool(_) => "kaijutsu tool",
            Self::NotFound => {
                "not found: no builtin, kaish script, host program or kaijutsu tool has this name on the PATH the context holds"
            }
            Self::KaishScript(_) => "kaish script",
            Self::Dynamic => "known only when it runs",
            Self::Unresolved(_) => "not resolved",
        }
    }
}

/// One configured git remote (`name -> url`), read from `.git/config`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GitRemote {
    pub(crate) name: String,
    pub(crate) url: String,
}

/// Read-only repository context attached to a shell case when a submission
/// plans a `git commit` or `git push`. Read in-process via `kaish-tools-git`
/// (`gix`) and `.git/config` — never spawns host `git` or runs repo hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GitContext {
    /// Repository directory resolved from `cwd` and any literal `git -C <dir>`.
    pub(crate) repo: String,
    /// Current branch name or detached HEAD description, when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) head: Option<String>,
    /// Configured remotes, when any exist.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) remotes: Vec<GitRemote>,
    /// Bounded preview of `git diff --staged --patch`, when committing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) staged_diff: Option<String>,
    /// True when `git commit -a` / `--all` will also stage modified tracked files.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stages_tracked_changes: bool,
    /// Bounded preview of `git diff --patch` when `-a` / `--all` is passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unstaged_diff: Option<String>,
    /// Why repository context was partial or unavailable, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) note: Option<String>,
}

/// What the kernel knows about a submission before it runs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Facts {
    /// The directory relative paths resolve against.
    pub(crate) cwd: String,
    /// Mount points, each with whether it is read-only.
    pub(crate) mounts: Vec<(String, bool)>,
    /// What each command name runs, on the `PATH` the shell starts with.
    pub(crate) names: HashMap<String, Runs>,
    /// What a name runs in a statement whose `PATH` is not that one, by
    /// statement index.
    pub(crate) at: HashMap<(usize, String), Runs>,
    /// The `PATH` in force in each such statement; `None` when it cannot be
    /// known before the run.
    pub(crate) paths: HashMap<usize, Option<String>>,
    /// The checked absolute paths that exist.
    pub(crate) existing: HashSet<String>,
    /// Read-only git context when the submission plans a `git commit` or `git push`.
    pub(crate) git: Option<GitContext>,
    /// The submission's own aliases, each with the command its value starts with.
    pub(crate) aliases: HashMap<String, String>,
    /// The variables the context's shell starts with.
    pub(crate) env: HashMap<String, String>,
    /// Whether the context may run host programs; `None` when not read.
    pub(crate) host_programs: Option<bool>,
    /// The submission names more paths than are checked.
    pub(crate) unchecked_paths: bool,
}

impl Facts {
    /// The mount `path` lands on, by longest prefix, and whether it is
    /// read-only.
    fn mount_of(&self, path: &str) -> Option<(&str, bool)> {
        self.mounts
            .iter()
            .filter(|(point, _)| {
                point == "/" || path == point || path.strip_prefix(point.as_str()).is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|(point, _)| point.len())
            .map(|(point, read_only)| (point.as_str(), *read_only))
    }

    pub(crate) fn runs(&self, name: &str) -> Runs {
        self.names.get(name).cloned().unwrap_or_else(|| Runs::Unresolved("the name was not looked up".into()))
    }

    /// [`runs`](Self::runs) with the `PATH` in force in `statement`.
    pub(crate) fn runs_at(&self, statement: usize, name: &str) -> Runs {
        self.at.get(&(statement, name.to_string())).cloned().unwrap_or_else(|| self.runs(name))
    }
}

/// Every name kaish runs itself: its registered tools, and those its kernel
/// handles without one, such as `source`.
fn kaish_builtins() -> &'static HashSet<String> {
    static NAMES: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut registry = kaish_kernel::ToolRegistry::new();
        kaish_kernel::tools::register_builtins(&mut registry);
        registry.names().into_iter().chain(["source", "."]).map(str::to_string).collect()
    })
}

/// Names the submission defines with a top-level `tool NAME { ... }`.
fn defined_tools(command: &str) -> HashSet<String> {
    let Ok(program) = kaish_kernel::parser::parse(command) else { return HashSet::new() };
    program
        .statements
        .iter()
        .filter_map(|s| match s {
            kaish_kernel::ast::Stmt::ToolDef(def) => Some(def.name.clone()),
            _ => None,
        })
        .collect()
}

/// Every command in the plan, substitutions included.
fn all_commands(planned: &[PlannedStatement]) -> impl Iterator<Item = &PlannedCommand> {
    planned.iter().flat_map(|s| s.plan.commands.iter())
}

/// The literal words of `command` that may name a path: arguments that are
/// not flags, and file redirect targets.
fn path_words(command: &PlannedCommand) -> impl Iterator<Item = &str> {
    let args = command.args.iter().filter_map(PlannedValue::literal_value).filter(|w| !w.starts_with('-'));
    let targets = command.redirects.iter().filter(|r| is_file_redirect(&r.kind)).filter_map(|r| r.target.literal_value());
    args.chain(targets).filter(|w| !w.is_empty() && w.len() <= 4096 && !w.contains('\n'))
}

/// Whether `context` holds `exec`, or why its binding could not be read.
pub(crate) async fn holds_exec(kernel: &crate::Kernel, context: &kaijutsu_types::ContextId) -> Result<bool, String> {
    match kernel.broker().binding_checked(context).await {
        Ok(binding) => Ok(binding.allows(&crate::mcp::Capability::Exec)),
        Err(e) => Err(format!("the context shell's settings could not be read: {e}")),
    }
}

/// The variables a submission is judged with, and compared with again before
/// it runs ([`super::programs::RunCheck::still_holds`]). The shell of a
/// context with `exec` starts no host program itself and so sets no `PATH`;
/// evidence still finds scripts on the kernel's own, unless the context set one.
pub(crate) fn judged_environment(
    kernel: &crate::Kernel,
    inputs: &crate::runtime::context_shell::ContextShellInputs,
    exec: &Result<bool, String>,
) -> HashMap<String, String> {
    let mut env = inputs.environment();
    if matches!(exec, Ok(true))
        && !env.contains_key("PATH")
        && let Some(host_path) = kernel.host_path()
    {
        env.insert("PATH".into(), host_path.to_string());
    }
    env
}

/// Read what the kernel knows about `planned` before it runs, for the
/// context `caller` submits from, with relative paths resolved against
/// `cwd`.
pub(crate) async fn gather(
    kernel: &crate::Kernel,
    caller: &crate::kj::KjCaller,
    context: kaijutsu_types::ContextId,
    command: &str,
    planned: &[PlannedStatement],
    cwd: &str,
) -> Facts {
    use crate::runtime::context_shell::{CONTEXT_SHELL_BUILTINS, ContextShellInputs, ShellCwd};
    use crate::vfs::VfsOps;

    let mut mounts: Vec<(String, bool)> =
        kernel.vfs().list_mounts().await.into_iter().map(|m| (m.path.to_string_lossy().into_owned(), m.read_only)).collect();
    mounts.extend(SHELL_MOUNTS.iter().map(|(point, read_only)| (point.to_string(), *read_only)));

    let shell = ContextShellInputs::load(kernel, context, false, ShellCwd::Context).await;
    let exec = holds_exec(kernel, &context).await;
    let env = shell.as_ref().map(|inputs| judged_environment(kernel, inputs, &exec)).unwrap_or_default();
    let path = env.get("PATH").cloned().unwrap_or_default();
    let defined = defined_tools(command);
    let mut tools: Option<Result<HashMap<String, String>, String>> = None;
    let mut names = HashMap::new();
    let commands: Vec<PlannedCommand> = all_commands(planned).flat_map(and_wrapped).collect();
    for name in commands.iter().map(|c| c.name.as_str()) {
        if names.contains_key(name) {
            continue;
        }
        let builtin = name.strip_prefix("/v/bin/").unwrap_or(name);
        let runs = if name.contains('$') {
            Runs::Dynamic
        } else if defined.contains(name) {
            Runs::Defined
        } else if CONTEXT_SHELL_BUILTINS.contains(&builtin) {
            Runs::KaijutsuBuiltin
        } else if kaish_builtins().contains(builtin) {
            Runs::KaishBuiltin
        } else if let Some(script) = kaish_script(kernel, cwd, &path, name).await {
            Runs::KaishScript(script)
        } else {
            match &exec {
                Err(cause) => Runs::Unresolved(cause.clone()),
                Ok(exec) => {
                    let host = if !exec {
                        None
                    } else if name.contains('/') {
                        let resolved = resolve(cwd, name);
                        kernel.vfs().exists(Path::new(&resolved)).await.then_some(resolved)
                    } else {
                        kaish_kernel::tools::resolve_in_path(name, &path)
                    };
                    match host {
                        Some(found) => Runs::Host(found),
                        None => {
                            if tools.is_none() {
                                tools = Some(visible_tools(kernel, caller, context).await);
                            }
                            match tools.as_ref().expect("listed above") {
                                Err(cause) => Runs::Unresolved(cause.clone()),
                                Ok(tools) => match tools.get(name) {
                                    Some(instance) => Runs::Tool(instance.clone()),
                                    None if *exec || name.contains('/') => Runs::NotFound,
                                    None => Runs::HostRefused,
                                },
                            }
                        }
                    }
                }
            }
        };
        names.insert(name.to_string(), runs);
    }
    let aliases = aliases(planned);
    for (alias, target) in &aliases {
        if let Some(script) = kaish_script(kernel, cwd, &path, target).await {
            names.insert(alias.clone(), Runs::KaishScript(script));
        }
    }

    let mut candidates: Vec<String> = Vec::new();
    for word in all_commands(planned).flat_map(path_words) {
        let path = resolve(cwd, word);
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }
    let unchecked_paths = candidates.len() > MAX_CHECKED;
    candidates.truncate(MAX_CHECKED);
    let mut existing = HashSet::new();
    for path in candidates {
        if kernel.vfs().exists(Path::new(&path)).await {
            existing.insert(path);
        }
    }
    let git = match detect_git_action(planned, cwd) {
        Some(action) => Some(gather_git_context(kernel, &mounts, &action).await),
        None => None,
    };
    let host_programs = exec.ok();
    let mut facts =
        Facts { cwd: cwd.to_string(), mounts, names, existing, git, env, host_programs, unchecked_paths, aliases, ..Facts::default() };
    resolve_on_changed_paths(kernel, planned, &mut facts).await;
    facts
}

/// A literal `NAME=value` whose value kaish takes as it is written.
fn literal_assignment<'a>(word: &'a str, name: &str) -> Option<&'a str> {
    let value = word.strip_prefix(name)?.strip_prefix('=')?;
    value.chars().all(|c| c.is_ascii_alphanumeric() || "_./:@+,%-".contains(c)).then_some(value)
}

/// Whether `statement` may change `PATH`.
pub(super) fn touches_path(statement: &PlannedStatement) -> bool {
    const SETTERS: [&str; 6] = ["export", "unset", "read", "printf", "declare", "readonly"];
    statement.plan.bound_variables.iter().any(|v| v == "PATH")
        || statement.plan.commands.iter().filter(|c| SETTERS.contains(&c.name.as_str())).any(|c| {
            c.args.iter().any(|arg| {
                let word = arg.literal_value().map(str::to_string).unwrap_or_else(|| arg.display());
                word.trim_matches('"') == "PATH" || word.trim_matches('"').starts_with("PATH=")
            })
        })
}

/// The `PATH` in force in `statement`, then after it, when `before` is in
/// force at its start. Only a literal value the statement gives before
/// anything else runs is known; any other change leaves it unknown.
fn path_in(statement: &PlannedStatement, before: &Option<String>) -> (Option<String>, Option<String>) {
    let rendered = statement.plan.rendered.as_str();
    let (exported, assignment) = match rendered.strip_prefix("export ") {
        Some(rest) => (true, rest),
        None => (false, rendered),
    };
    let commands = &statement.plan.commands;
    let binds = statement.plan.bound_variables.iter().any(|v| v == "PATH");
    let (first, rest) = assignment.split_once(' ').map_or((assignment, ""), |(first, rest)| (first, rest));
    if let Some(value) = literal_assignment(first, "PATH") {
        let value = Some(value.to_string());
        // The statement runs nothing after it, so only this and the rest
        // of the submission read it.
        if rest.is_empty() && (exported || (commands.is_empty() && binds)) {
            return (value.clone(), value);
        }
        if let Some(rest) = rest.strip_prefix("&& ") {
            let rest_changes = rest.contains("PATH=") || rest.split_whitespace().any(|w| w == "PATH");
            if !rest_changes {
                return (value.clone(), value);
            }
        } else if !exported && binds && commands.len() == 1 {
            // `PATH=/x command`: for that command alone.
            return (value, before.clone());
        }
    }
    // `export A=1 PATH=/x` as the whole statement.
    if exported
        && let [only] = commands.as_slice()
        && only.args.iter().all(|a| a.literal_value().is_some())
        && rendered.split(' ').count() == only.args.len() + 1
        && let Some(value) = only.args.iter().filter_map(PlannedValue::literal_value).rev().find_map(|w| literal_assignment(w, "PATH"))
    {
        let value = Some(value.to_string());
        return (value.clone(), value);
    }
    match touches_path(statement) {
        true => (None, None),
        false => (before.clone(), before.clone()),
    }
}

/// Resolve again each command name in a statement whose `PATH` is not the
/// one the shell starts with.
async fn resolve_on_changed_paths(kernel: &crate::Kernel, planned: &[PlannedStatement], facts: &mut Facts) {
    facts.at.clear();
    facts.paths.clear();
    let start = Some(facts.env.get("PATH").cloned().unwrap_or_default());
    let mut before = start.clone();
    for statement in planned {
        let (path, after) = path_in(statement, &before);
        before = after;
        if path == start {
            continue;
        }
        facts.paths.insert(statement.index, path.clone());
        for command in statement.plan.commands.iter().flat_map(and_wrapped) {
            let name = command.name.clone();
            let target = facts.aliases.get(&name).cloned().unwrap_or_else(|| name.clone());
            let now = facts.names.get(&name).cloned();
            if target.contains('/') || target.contains('$') || matches!(now, Some(Runs::Defined | Runs::KaijutsuBuiltin | Runs::KaishBuiltin | Runs::Dynamic)) {
                continue;
            }
            let runs = match &path {
                None if matches!(now, Some(Runs::Host(_))) => Runs::Unresolved(
                    "the submission changes PATH in a way not known before it runs, so which file this name runs is not settled".into(),
                ),
                None => continue,
                Some(path) => match kaish_script(kernel, &facts.cwd, path, &target).await {
                    Some(script) => Runs::KaishScript(script),
                    None if matches!(now, Some(Runs::Host(_) | Runs::NotFound | Runs::KaishScript(_))) => {
                        match kaish_kernel::tools::resolve_in_path(&target, path).filter(|_| facts.host_programs != Some(false)) {
                            Some(found) => Runs::Host(found),
                            None => Runs::NotFound,
                        }
                    }
                    None => continue,
                },
            };
            facts.at.insert((statement.index, name), runs);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitVerb {
    Commit,
    Push,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitAction {
    verb: GitVerb,
    repo: String,
    stages_tracked_changes: bool,
}

const WRAPPER_COMMANDS: &[&str] = &["sudo", "env", "nice", "timeout", "nohup", "stdbuf", "xargs", "exec"];

fn command_basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn plain_word(value: &PlannedValue) -> String {
    match value {
        PlannedValue::Literal { value, .. } => value.clone(),
        PlannedValue::Plain(raw) => {
            if raw.len() >= 2
                && ((raw.starts_with('\'') && raw.ends_with('\''))
                    || (raw.starts_with('"') && raw.ends_with('"')))
            {
                raw[1..raw.len() - 1].to_string()
            } else {
                raw.clone()
            }
        }
        _ => value.display().to_string(),
    }
}

/// Detect the first `git commit` or `git push` in `planned` (preferring
/// `commit` if both appear in one submission), resolving any literal `-C <dir>`
/// against `cwd`.
fn detect_git_action(planned: &[PlannedStatement], cwd: &str) -> Option<GitAction> {
    let mut found: Option<GitAction> = None;
    for cmd in all_commands(planned) {
        let name = command_basename(&cmd.name);
        let words: Vec<String> = cmd.args.iter().map(plain_word).collect();
        let argv: &[String] = if name == "git" {
            &words
        } else if WRAPPER_COMMANDS.contains(&name) {
            let Some(pos) = words.iter().position(|w| command_basename(w) == "git") else {
                continue;
            };
            &words[pos + 1..]
        } else {
            continue;
        };

        let mut i = 0;
        let mut repo = cwd.to_string();
        let verb = loop {
            if i >= argv.len() {
                break None;
            }
            let w = argv[i].as_str();
            if w == "-C" {
                if let Some(dir) = argv.get(i + 1) {
                    repo = resolve(&repo, dir);
                }
                i += 2;
            } else if let Some(dir) = w.strip_prefix("-C") {
                if !dir.is_empty() {
                    repo = resolve(&repo, dir);
                }
                i += 1;
            } else if matches!(
                w,
                "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env"
            ) {
                i += 2;
            } else if w.starts_with('-') {
                i += 1;
            } else {
                i += 1;
                break match w {
                    "commit" => Some(GitVerb::Commit),
                    "push" => Some(GitVerb::Push),
                    _ => None,
                };
            }
        };

        let Some(verb) = verb else { continue };
        let mut stages_tracked_changes = false;
        if verb == GitVerb::Commit {
            let mut j = i;
            while j < argv.len() {
                let w = argv[j].as_str();
                if w == "--" {
                    break;
                } else if w == "--all" {
                    stages_tracked_changes = true;
                    j += 1;
                } else if matches!(
                    w,
                    "-m" | "--message"
                        | "-F"
                        | "--file"
                        | "-C"
                        | "-c"
                        | "-t"
                        | "-u"
                        | "-S"
                        | "--author"
                        | "--date"
                        | "--cleanup"
                        | "--fixup"
                        | "--squash"
                        | "--reuse-message"
                        | "--reedit-message"
                        | "--template"
                        | "--trailer"
                        | "--pathspec-from-file"
                ) {
                    j += 2;
                } else if w.starts_with('-') && !w.starts_with("--") && w.len() > 1 {
                    let flags = &w[1..];
                    if flags.bytes().all(|b| b.is_ascii_alphabetic()) {
                        if flags.contains('a') {
                            stages_tracked_changes = true;
                        }
                        if flags.ends_with('m') || flags.ends_with('F') {
                            j += 2;
                            continue;
                        }
                    }
                    j += 1;
                } else {
                    j += 1;
                }
            }
        }

        let action = GitAction { verb, repo, stages_tracked_changes };
        if verb == GitVerb::Commit {
            return Some(action);
        }
        if found.is_none() {
            found = Some(action);
        }
    }
    found
}

/// Extract `[remote "<name>"]` URLs from a `.git/config` file.
fn parse_git_config_remotes(config: &str) -> Vec<GitRemote> {
    let mut remotes = Vec::new();
    let mut current: Option<String> = None;
    for raw in config.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let inner = &line[1..line.len() - 1];
            current = inner
                .strip_prefix("remote ")
                .map(str::trim)
                .and_then(|rest| rest.strip_prefix('"')?.strip_suffix('"'))
                .map(str::to_string);
            continue;
        }
        if let Some(name) = &current
            && let Some((key, val)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            let url = val.trim().trim_matches('"').to_string();
            if !url.is_empty() {
                remotes.push(GitRemote { name: name.clone(), url });
            }
        }
    }
    remotes
}

fn read_remotes_from_git_dir(git_dir: &Path) -> Vec<GitRemote> {
    let config_path = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(rel) if !rel.trim().is_empty() => git_dir.join(rel.trim()).join("config"),
        _ => git_dir.join("config"),
    };
    match std::fs::read_to_string(config_path) {
        Ok(text) => parse_git_config_remotes(&text),
        Err(_) => Vec::new(),
    }
}

fn format_head(head: &serde_json::Value) -> Option<String> {
    let branch = head.get("branch").and_then(|v| v.as_str());
    let oid = head.get("oid").and_then(|v| v.as_str());
    let detached = head.get("detached").and_then(|v| v.as_bool()).unwrap_or(false);
    match (branch, oid, detached) {
        (Some(b), Some(_), false) => Some(b.to_string()),
        (Some(b), None, false) => Some(format!("{b} (unborn)")),
        (_, Some(o), true) => Some(format!("detached at {}", &o[..o.len().min(12)])),
        _ => None,
    }
}

/// A shell that can only read the repository at `repo` with `git`, in
/// process. `Ok(None)` when `repo` is not on a local disk.
pub(super) async fn git_reader(
    kernel: &crate::Kernel,
    mounts: &[(String, bool)],
    repo: &str,
) -> Result<Option<kaish_kernel::Kernel>, String> {
    use crate::runtime::read_only_fs::ReadOnlyFs;
    use crate::vfs::VfsOps;

    // Mount the kernel's longest-prefix local mount read-only so `gix`
    // discovery stays within the same mount boundary as the context shell.
    let mount_point = mounts
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|point| {
            *point == "/"
                || repo == *point
                || repo.strip_prefix(*point).is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|p| p.len())
        .unwrap_or("/");
    let real_mount = match kernel.vfs().real_path(Path::new(mount_point)).await {
        Ok(Some(path)) => path,
        Ok(None) => return Ok(None),
        Err(e) => return Err(format!("could not resolve repository mount: {e}")),
    };

    let mut router = kaish_kernel::vfs::VfsRouter::new();
    let ro: std::sync::Arc<dyn kaish_kernel::vfs::Filesystem> =
        std::sync::Arc::new(ReadOnlyFs::new(std::sync::Arc::new(
            kaish_kernel::vfs::LocalFs::new(real_mount),
        )));
    router.mount_arc(mount_point, ro);
    let backend = std::sync::Arc::new(kaish_kernel::LocalBackend::new(std::sync::Arc::new(router)));
    let config = kaish_kernel::KernelConfig::named("shell-case-git")
        .with_cwd(std::path::PathBuf::from(repo))
        .with_allow_unwrapped_commands(false);
    kaish_kernel::Kernel::with_backend(
        backend,
        config,
        |_| {},
        |tools| {
            tools.register(crate::runtime::git_tool::git_tool());
        },
    )
    .map(Some)
    .map_err(|e| format!("could not inspect git repository: {e}"))
}

/// Gather read-only git context (`head`, `remotes`, bounded staged/unstaged
/// diff) in-process via `kaish-tools-git` (`gix`). Never spawns host `git`.
async fn gather_git_context(
    kernel: &crate::Kernel,
    mounts: &[(String, bool)],
    action: &GitAction,
) -> GitContext {
    let mut out = GitContext {
        repo: action.repo.clone(),
        head: None,
        remotes: Vec::new(),
        staged_diff: None,
        stages_tracked_changes: action.stages_tracked_changes,
        unstaged_diff: None,
        note: None,
    };

    let kaish = match git_reader(kernel, mounts, &action.repo).await {
        Ok(Some(kaish)) => kaish,
        Ok(None) => return out,
        Err(why) => {
            out.note = Some(why);
            return out;
        }
    };

    let opts = || kaish_kernel::ExecuteOptions::default();
    let info = match kaish.execute_with_options("git info --json", opts()).await {
        Ok(r) if r.ok() => r.text_out().into_owned(),
        Ok(r) => {
            let err = r.err.trim();
            if !err.is_empty() {
                out.note = Some(clip(err, 256));
            }
            return out;
        }
        Err(e) => {
            out.note = Some(format!("git info failed: {e}"));
            return out;
        }
    };

    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&info) {
        if let Some(root) = parsed.get("repo_root_vfs").and_then(|v| v.as_str()) {
            out.repo = root.to_string();
        }
        if let Some(head) = parsed.get("head") {
            out.head = format_head(head);
        }
        if let Some(git_dir) = parsed.get("git_dir").and_then(|v| v.as_str()) {
            let dir = std::path::PathBuf::from(git_dir);
            if let Ok(remotes) = tokio::task::spawn_blocking(move || read_remotes_from_git_dir(&dir)).await {
                out.remotes = remotes;
            }
        }
    }

    if action.verb == GitVerb::Commit {
        match kaish.execute_with_options("git diff --staged --patch", opts()).await {
            Ok(r) if r.ok() => {
                let text = r.text_out();
                let trimmed = text.trim();
                out.staged_diff = Some(if trimmed.is_empty() {
                    "(no staged changes)".to_string()
                } else {
                    clip(trimmed, MAX_GIT_DIFF)
                });
            }
            Ok(r) if !r.err.trim().is_empty() => {
                out.note = Some(clip(r.err.trim(), 256));
            }
            _ => {}
        }

        if action.stages_tracked_changes
            && let Ok(r) = kaish.execute_with_options("git diff --patch", opts()).await
            && r.ok()
        {
            let text = r.text_out();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.unstaged_diff = Some(clip(trimmed, MAX_GIT_DIFF));
            }
        }
    }

    out
}

/// `command`, then each command it runs as a wrapper.
pub(crate) fn and_wrapped(command: &PlannedCommand) -> Vec<PlannedCommand> {
    let mut out = vec![command.clone()];
    while let Some(Ok(inner)) = out.last().and_then(unwrap_command) {
        out.push(inner);
    }
    out
}

/// The names the submission's own `alias` commands define, each with the
/// command its value starts with.
fn aliases(planned: &[PlannedStatement]) -> HashMap<String, String> {
    all_commands(planned)
        .filter(|command| command.name == "alias")
        .flat_map(|command| command.args.iter())
        .filter_map(|arg| {
            let (name, value) = arg.literal_value().map(str::to_string).unwrap_or_else(|| arg.display()).split_once('=').map(|(n, v)| (n.to_string(), v.to_string()))?;
            let first = value.trim_matches(['\'', '"']).split_whitespace().next()?.to_string();
            Some((name, first))
        })
        .collect()
}

/// The kaish script `name` runs: the first `name.kai` in a directory of
/// `path`, as kaish looks for it before any host program.
async fn kaish_script(kernel: &crate::Kernel, cwd: &str, path: &str, name: &str) -> Option<String> {
    use crate::vfs::VfsOps;
    for dir in path.split(':').filter(|dir| !dir.is_empty()) {
        let candidate = Path::new(dir).join(format!("{name}.kai")).to_string_lossy().into_owned();
        let candidate = resolve(cwd, &candidate);
        if kernel.vfs().exists(Path::new(&candidate)).await {
            return Some(candidate);
        }
    }
    None
}

/// Add the kaish scripts that the commands of `planned`, a script's own
/// text, resolve to.
pub(crate) async fn add_names(kernel: &crate::Kernel, planned: &[PlannedStatement], facts: &mut Facts) {
    use crate::runtime::context_shell::CONTEXT_SHELL_BUILTINS;
    let path = facts.env.get("PATH").cloned().unwrap_or_default();
    facts.names.clear();
    for command in all_commands(planned).flat_map(and_wrapped) {
        let name = command.name.as_str();
        if name.contains('$') || CONTEXT_SHELL_BUILTINS.contains(&name) || kaish_builtins().contains(name) {
            continue;
        }
        if let Some(script) = kaish_script(kernel, &facts.cwd, &path, name).await {
            facts.names.insert(name.to_string(), Runs::KaishScript(script));
        }
    }
    resolve_on_changed_paths(kernel, planned, facts).await;
}

/// The kaijutsu tools the context's commands can call, mapped to each tool's
/// MCP instance id.
async fn visible_tools(
    kernel: &crate::Kernel,
    caller: &crate::kj::KjCaller,
    context: kaijutsu_types::ContextId,
) -> Result<HashMap<String, String>, String> {
    let call = crate::mcp::CallContext::of(
        crate::invocation::Invocation { context_id: Some(context), ..caller.inv.clone() },
        kernel.id(),
    );
    match kernel.broker().list_visible_tools(context, &call).await {
        Ok(tools) => Ok(tools
            .into_iter()
            .map(|(name, kt)| (name, kt.instance.as_str().to_string()))
            .collect()),
        Err(e) => Err(format!("the context's kaijutsu tools could not be listed: {e}")),
    }
}

/// `text` cut to `limit` bytes, with a marker naming what was cut.
pub(crate) fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut cut = limit;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}[... {} more bytes not shown]", &text[..cut], text.len() - cut)
}

fn is_file_redirect(kind: &str) -> bool {
    matches!(kind, ">" | ">>" | "2>" | "&>" | "<")
}

/// One argument: the word the command receives, or the text that expands
/// when the statement runs.
#[derive(Serialize)]
#[serde(untagged)]
enum Word {
    Known(String),
    Unexpanded { unexpanded: String },
}

#[derive(Serialize)]
struct PathView {
    word: String,
    path: String,
    mount: String,
    access: &'static str,
}

#[derive(Serialize)]
struct RedirectView {
    op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    writes: Option<Word>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reads: Option<Word>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exists: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
}

#[derive(Serialize)]
struct HeredocView {
    delimiter: String,
    /// Whether `${...}` and `$(...)` in the body expand before the command
    /// reads it.
    expands: bool,
    body: String,
}

#[derive(Serialize)]
struct SubstitutionView {
    text: String,
    commands: Vec<CommandView>,
}

#[derive(Serialize)]
struct CommandView {
    name: String,
    runs: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<Word>,
    #[serde(skip_serializing_if = "is_zero")]
    args_not_shown: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<PathView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    redirects: Vec<RedirectView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    heredocs: Vec<HeredocView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    substitutions: Vec<SubstitutionView>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    background: bool,
}

/// One statement of the shell case.
#[derive(Serialize)]
pub(crate) struct StatementView {
    index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    rendered: Option<String>,
    kind: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    commands: Vec<CommandView>,
    #[serde(skip_serializing_if = "is_zero")]
    commands_not_shown: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reads_variables: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sets_variables: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl StatementView {
    /// One line for each command: what it runs and what its words land on.
    pub(crate) fn describe(&self, out: &mut String) {
        for command in &self.commands {
            command.describe(1, out);
        }
        let hidden = self.commands_not_shown;
        if hidden > 0 {
            out.push_str(&format!("  statement {}: {hidden} of its commands are not listed\n", self.index));
        }
    }
}

impl CommandView {
    /// A line for each command here or in its substitutions whose later
    /// arguments are not looked up.
    fn left_out(&self, out: &mut Vec<String>) {
        if self.args_not_shown > 0 {
            out.push(format!("{} arguments of {} are not looked up as paths", self.args_not_shown, self.name));
        }
        for command in self.substitutions.iter().flat_map(|s| &s.commands) {
            command.left_out(out);
        }
    }

    fn describe(&self, depth: usize, out: &mut String) {
        let pad = "  ".repeat(depth);
        let line = |text: &str| word(text);
        out.push_str(&format!("{pad}{}: {}", line(&self.name), self.runs));
        for detail in [&self.program, &self.instance].into_iter().flatten() {
            out.push_str(&format!(" ({})", line(detail)));
        }
        if let Some(note) = &self.note {
            out.push_str(&format!(" ({})", one_line(note)));
        }
        if self.background {
            out.push_str(", in the background");
        }
        out.push('\n');
        for path in &self.paths {
            out.push_str(&format!("{pad}  path {} is {} (mount {}, {})\n", line(&path.word), line(&path.path), line(&path.mount), path.access));
        }
        for redirect in &self.redirects {
            let target = match redirect.writes.as_ref().or(redirect.reads.as_ref()) {
                Some(Word::Known(path)) => line(path),
                Some(Word::Unexpanded { unexpanded }) => format!("{} (known when it runs)", line(unexpanded)),
                None => continue,
            };
            out.push_str(&format!("{pad}  redirect {} {target}", redirect.op));
            if let (Some(mount), Some(access)) = (&redirect.mount, redirect.access) {
                out.push_str(&format!(" (mount {}, {access})", line(mount)));
            }
            match redirect.exists {
                Some(true) => out.push_str(", which exists"),
                Some(false) => out.push_str(", which does not exist"),
                None => {}
            }
            if let Some(note) = redirect.note {
                out.push_str(&format!(": {note}"));
            }
            out.push('\n');
        }
        for substitution in &self.substitutions {
            for command in &substitution.commands {
                command.describe(depth + 1, out);
            }
        }
    }
}

/// Lines naming commands with arguments not looked up, before the rest are
/// only counted.
const LEFT_OUT_NAMED: usize = 8;

impl Statements {
    /// What [`StatementView::describe`] leaves out, each as a line for the
    /// judge.
    pub(crate) fn left_out(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.not_shown > 0 {
            out.push(format!("{} statements of the submission are not resolved", self.not_shown));
        }
        for view in &self.shown {
            if view.commands_not_shown > 0 {
                out.push(format!("{} commands of statement {} are not listed", view.commands_not_shown, view.index));
            }
        }
        let mut arguments = Vec::new();
        for command in self.shown.iter().flat_map(|view| &view.commands) {
            command.left_out(&mut arguments);
        }
        let rest = arguments.len().saturating_sub(LEFT_OUT_NAMED);
        out.extend(arguments.into_iter().take(LEFT_OUT_NAMED));
        if rest > 0 {
            out.push(format!("later arguments of {rest} more commands are not looked up as paths"));
        }
        out
    }
}

/// The statements as the case shows them, and how many it leaves out.
pub(crate) struct Statements {
    pub(crate) shown: Vec<StatementView>,
    pub(crate) not_shown: usize,
    /// Whether any statement names a mount.
    pub(crate) names_a_mount: bool,
    /// Whether any planned command resolves to a host program, dynamic name,
    /// or unresolved command (not limited by kaijutsu mounts).
    pub(crate) has_host_or_dynamic: bool,
}

/// A command and the commands its substitutions run, in plan order.
struct Node<'a> {
    /// The command's position in its statement's plan.
    index: usize,
    command: &'a PlannedCommand,
    substitutions: Vec<(String, Vec<Node<'a>>)>,
}

/// The `$(...)` texts of `command`'s arguments and file redirect targets,
/// in the order kaish plans their commands.
fn substitution_texts(command: &PlannedCommand) -> Vec<&str> {
    let args = command.args.iter();
    let targets = command.redirects.iter().filter(|r| r.kind != "<<").map(|r| &r.target);
    args.chain(targets)
        .filter_map(|v| match v {
            PlannedValue::Plain(text) if text.contains("$(") => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// The commands the substitutions in `text` run, as kaish plans them;
/// `None` when the text does not plan as one word.
fn substitution_commands(text: &str) -> Option<Vec<PlannedCommand>> {
    let planned = kaish_kernel::plan_program(&format!("echo {text}")).ok()?;
    let [statement] = planned.as_slice() else { return None };
    let (carrier, inner) = statement.plan.commands.split_first()?;
    (carrier.name == "echo").then(|| inner.to_vec())
}

/// Group `flat`, one statement's planned commands, under the substitutions
/// that run them. kaish plans a command's substitution commands right after
/// it; a command whose substitutions do not plan to the commands that
/// follow it keeps them as its siblings.
fn nest(flat: &[PlannedCommand], offset: usize) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < flat.len() {
        let command = &flat[i];
        let mut next = i + 1;
        let mut substitutions = Vec::new();
        for text in substitution_texts(command) {
            let inner = substitution_commands(text);
            let end = next + inner.as_ref().map_or(0, Vec::len);
            let matches = inner.as_ref().is_some_and(|inner| {
                end <= flat.len() && flat[next..end].iter().zip(inner).all(|(a, b)| a.name == b.name && a.args == b.args)
            });
            if !matches {
                substitutions.clear();
                next = i + 1;
                break;
            }
            if end > next {
                substitutions.push((text.to_string(), nest(&flat[next..end], offset + next)));
            }
            next = end;
        }
        out.push(Node { index: offset + i, command, substitutions });
        i = next;
    }
    out
}

struct Builder<'a> {
    facts: &'a Facts,
    judged: &'a [&'a str],
    names_a_mount: bool,
    /// The index of the statement being shown.
    statement: usize,
}

impl Builder<'_> {
    fn elide(&self, text: &str) -> String {
        elide(text, self.judged)
    }

    fn word(&self, value: &PlannedValue) -> Word {
        match value.literal_value() {
            Some(word) => Word::Known(clip(&self.elide(word), MAX_WORD)),
            None => Word::Unexpanded { unexpanded: clip(&self.elide(&value.display()), MAX_WORD) },
        }
    }

    fn access(&mut self, path: &str) -> Option<(String, &'static str)> {
        let (point, read_only) = self.facts.mount_of(path)?;
        self.names_a_mount = true;
        Some((point.to_string(), if read_only { "ro" } else { "rw" }))
    }

    /// `word` as a path, when it names an existing file or directory.
    fn path(&mut self, word: &str, moved: bool) -> Option<PathView> {
        if word.starts_with('-') || (moved && !word.starts_with('/')) || self.elide(word) != word {
            return None;
        }
        let path = resolve(&self.facts.cwd, word);
        if !self.facts.existing.contains(&path) {
            return None;
        }
        let (mount, access) = self.access(&path)?;
        Some(PathView { word: clip(word, MAX_WORD), path: clip(&path, MAX_WORD), mount, access })
    }

    fn redirect(&mut self, op: &str, target: &PlannedValue, moved: bool) -> RedirectView {
        let mut view = RedirectView {
            op: op.to_string(),
            writes: None,
            reads: None,
            text: None,
            exists: None,
            mount: None,
            access: None,
            note: None,
        };
        if !is_file_redirect(op) {
            if op == "<<<" {
                view.text = Some(clip(&self.elide(&target.display()), MAX_WORD));
            }
            return view;
        }
        let shown = match target.literal_value() {
            Some(word) if moved && !word.starts_with('/') => {
                view.note = Some(AFTER_CD);
                Word::Known(clip(word, MAX_WORD))
            }
            Some(word) => {
                let path = resolve(&self.facts.cwd, word);
                view.exists = Some(self.facts.existing.contains(&path));
                if let Some((mount, access)) = self.access(&path) {
                    view.mount = Some(mount);
                    view.access = Some(access);
                }
                Word::Known(clip(&path, MAX_WORD))
            }
            None => self.word(target),
        };
        if op == "<" {
            view.reads = Some(shown);
        } else {
            view.writes = Some(shown);
        }
        view
    }

    fn command(&mut self, node: &Node<'_>, moved: &[bool]) -> CommandView {
        let command = node.command;
        let moved_here = moved[node.index];
        let runs = self.facts.runs_at(self.statement, &command.name);
        let relative_after_cd = moved_here && !command.name.starts_with('/') && command.name.contains('/');
        let (program, instance, note) = match &runs {
            Runs::Host(_) if relative_after_cd => (None, None, Some(AFTER_CD.to_string())),
            Runs::Host(path) => (Some(path.clone()), None, None),
            Runs::Tool(inst) => (None, Some(inst.clone()), None),
            Runs::Unresolved(cause) => (None, None, Some(cause.clone())),
            Runs::KaishScript(path) => (
                None,
                None,
                Some(match self.facts.aliases.get(&command.name) {
                    Some(target) => format!("an alias this submission defines for {}: {}", quoted(target), word(path)),
                    None => word(path),
                }),
            ),
            _ => (None, None, None),
        };
        let args: Vec<Word> = command.args.iter().take(MAX_ARGS).map(|a| self.word(a)).collect();
        let paths: Vec<PathView> = command
            .args
            .iter()
            .take(MAX_ARGS)
            .filter_map(PlannedValue::literal_value)
            .filter_map(|w| self.path(w, moved_here))
            .collect();
        let redirects =
            command.redirects.iter().filter(|r| r.kind != "<<").map(|r| self.redirect(&r.kind, &r.target, moved_here)).collect();
        let heredocs = command
            .heredocs
            .iter()
            .map(|h| HeredocView {
                delimiter: h.delimiter.clone(),
                expands: !h.literal,
                body: clip(&self.elide(&h.body.display()), MAX_HEREDOC),
            })
            .collect();
        let substitutions = node
            .substitutions
            .iter()
            .map(|(text, inner)| SubstitutionView {
                text: clip(&self.elide(text), MAX_WORD),
                commands: inner.iter().map(|n| self.command(n, moved)).collect(),
            })
            .collect();
        CommandView {
            name: clip(&command.name, MAX_WORD),
            runs: runs.words(),
            program,
            instance,
            note,
            args,
            args_not_shown: command.args.len().saturating_sub(MAX_ARGS),
            paths,
            redirects,
            heredocs,
            substitutions,
            background: command.background,
        }
    }
}

/// The case's statements, in plan order. Each of `judged` is shown as
/// `<program judged separately>`. A statement's `rendered` is left out when it is
/// the whole submission, `command`. Statements past [`FULL_BUDGET`] bytes
/// show only their kind and a short rendering, and statements past
/// [`SHORT_BUDGET`] are counted in `not_shown`.
pub(crate) fn statements(command: &str, planned: &[PlannedStatement], facts: &Facts, judged: &[&str]) -> Statements {
    let has_host_or_dynamic = planned.iter().any(|s| {
        s.plan.commands.iter().any(|c| matches!(facts.runs_at(s.index, &c.name), Runs::Host(_) | Runs::Dynamic | Runs::Unresolved(_)))
    });
    let mut builder = Builder { facts, judged, names_a_mount: false, statement: 0 };
    let mut shown = Vec::new();
    let mut not_shown = 0;
    let mut used = 0;
    let mut moved = false;
    for statement in planned {
        let flat = &statement.plan.commands;
        // `moved_before[i]`: a command before command `i` changes the
        // working directory.
        let mut moved_before = Vec::with_capacity(flat.len());
        for c in flat {
            moved_before.push(moved);
            moved |= MOVERS.contains(&c.name.rsplit('/').next().unwrap_or(&c.name));
        }
        if used >= SHORT_BUDGET {
            not_shown += 1;
            continue;
        }
        let rendered = builder.elide(&statement.plan.rendered);
        let whole = planned.len() == 1 && rendered.trim() == builder.elide(command).trim();
        let nodes = nest(flat, 0);
        builder.statement = statement.index;
        let mounts_before = builder.names_a_mount;
        let full = StatementView {
            index: statement.index,
            rendered: (!whole).then(|| clip(&rendered, MAX_RENDERED)),
            kind: statement.plan.statement_kind.clone(),
            commands: nodes.iter().take(MAX_COMMANDS).map(|n| builder.command(n, &moved_before)).collect(),
            commands_not_shown: nodes.len().saturating_sub(MAX_COMMANDS),
            reads_variables: statement.plan.free_variables.clone(),
            sets_variables: statement.plan.bound_variables.clone(),
        };
        let size = serde_json::to_string(&full).map(|s| s.len()).unwrap_or(usize::MAX);
        if used + size <= FULL_BUDGET {
            used += size;
            shown.push(full);
            continue;
        }
        builder.names_a_mount = mounts_before;
        let short = StatementView {
            index: statement.index,
            rendered: Some(clip(&rendered, SHORT_RENDERED)),
            kind: statement.plan.statement_kind.clone(),
            commands: Vec::new(),
            commands_not_shown: nodes.len(),
            reads_variables: Vec::new(),
            sets_variables: Vec::new(),
        };
        used += serde_json::to_string(&short).map(|s| s.len()).unwrap_or(SHORT_BUDGET);
        shown.push(short);
    }
    Statements { shown, not_shown, names_a_mount: builder.names_a_mount, has_host_or_dynamic }
}

impl Facts {
    /// Facts the kernel is not asked for, for tests and the council seat's
    /// worked examples: `mounts` as `(point, read_only)`, `hosts` as host
    /// program names with their paths, and `existing` absolute paths. Every
    /// other command name resolves as a context shell resolves it with no
    /// kaijutsu tools: a builtin, or nothing.
    pub(crate) fn offline(
        cwd: &str,
        mounts: &[(&str, bool)],
        hosts: &[(&str, &str)],
        existing: &[&str],
        planned: &[PlannedStatement],
    ) -> Self {
        use crate::runtime::context_shell::CONTEXT_SHELL_BUILTINS;
        let names = all_commands(planned)
            .map(|c| {
                let name = c.name.as_str();
                let runs = if name.contains('$') {
                    Runs::Dynamic
                } else {
                    match hosts.iter().find(|(n, _)| *n == name) {
                        Some((_, path)) => Runs::Host(path.to_string()),
                        None if CONTEXT_SHELL_BUILTINS.contains(&name) => Runs::KaijutsuBuiltin,
                        None if kaish_builtins().contains(name) => Runs::KaishBuiltin,
                        None => Runs::NotFound,
                    }
                };
                (name.to_string(), runs)
            })
            .collect();
        Facts {
            cwd: cwd.to_string(),
            mounts: mounts.iter().map(|(p, ro)| (p.to_string(), *ro)).collect(),
            names,
            existing: existing.iter().map(|p| p.to_string()).collect(),
            git: None,
            aliases: HashMap::new(),
            env: HashMap::new(),
            host_programs: None,
            unchecked_paths: false,
            ..Facts::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kaijutsu_tool_surfaces_its_mcp_instance_in_case_state() {
        let cmd = "DocsMcp_get_document_info doc123 | jq -c .";
        let planned = kaish_kernel::plan_program(cmd).unwrap();
        let mut facts = Facts::offline("/work", &[("/", true)], &[("jq", "/usr/bin/jq")], &[], &planned);
        facts.names.insert(
            "DocsMcp_get_document_info".into(),
            Runs::Tool("external.docs".into()),
        );
        let built = statements(cmd, &planned, &facts, &[]);
        let json = serde_json::to_value(&built.shown).unwrap();
        let cmds = json[0]["commands"].as_array().unwrap();
        assert_eq!(cmds[0]["name"], "DocsMcp_get_document_info");
        assert_eq!(cmds[0]["runs"], "kaijutsu tool");
        assert_eq!(cmds[0]["instance"], "external.docs");
        assert!(cmds[0].get("program").is_none());
        assert_eq!(cmds[1]["name"], "jq");
        assert_eq!(cmds[1]["runs"], "host program");
        assert!(cmds[1].get("instance").is_none());
    }

    #[test]
    fn git_action_detection_parses_commit_push_flags_and_repo_dir() {
        let plan = |cmd: &str| kaish_kernel::plan_program(cmd).unwrap();
        assert_eq!(detect_git_action(&plan("git status"), "/work"), None);
        assert_eq!(
            detect_git_action(&plan("git commit -m 'hello'"), "/work"),
            Some(GitAction { verb: GitVerb::Commit, repo: "/work".into(), stages_tracked_changes: false }),
        );
        assert_eq!(
            detect_git_action(&plan("git -C sub commit -am 'hello'"), "/work"),
            Some(GitAction { verb: GitVerb::Commit, repo: "/work/sub".into(), stages_tracked_changes: true }),
        );
        assert_eq!(
            detect_git_action(&plan("env git push origin main"), "/work"),
            Some(GitAction { verb: GitVerb::Push, repo: "/work".into(), stages_tracked_changes: false }),
        );
    }

    #[test]
    fn parse_git_config_remotes_reads_origin_and_upstream() {
        let cfg = r#"
[core]
	bare = false
[remote "origin"]
	url = git@github.com:player/kaijutsu.git
	fetch = +refs/heads/*:refs/remotes/origin/*
[remote "upstream"]
	url = https://github.com/org/repo.git
"#;
        assert_eq!(
            parse_git_config_remotes(cfg),
            vec![
                GitRemote { name: "origin".into(), url: "git@github.com:player/kaijutsu.git".into() },
                GitRemote { name: "upstream".into(), url: "https://github.com/org/repo.git".into() },
            ]
        );
    }

    /// `gather` attaches read-only `git` context (head, remotes, staged diff,
    /// and unstaged diff for `-a`) when a submission plans `git commit` or
    /// `git push`, and omits it for unrelated commands.
    #[tokio::test]
    async fn gather_populates_git_context_for_commit_and_omits_it_for_non_git() {
        let kernel = std::sync::Arc::new(crate::Kernel::new_ephemeral("shell-case-git-test").await);
        let repo = tempfile::tempdir().unwrap();
        let git_run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        git_run(&["init", "-b", "feat/check"]);
        git_run(&["config", "user.name", "Player"]);
        git_run(&["config", "user.email", "player@example.com"]);
        git_run(&["remote", "add", "origin", "git@github.com:player/public-repo.git"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        git_run(&["add", "a.txt"]);
        git_run(&["commit", "-m", "initial"]);

        std::fs::write(repo.path().join("staged.txt"), "staged-sentinel-line\n").unwrap();
        git_run(&["add", "staged.txt"]);
        std::fs::write(repo.path().join("a.txt"), "one\nunstaged-sentinel-line\n").unwrap();

        let mount_path = "/work/repo";
        kernel
            .mount(mount_path, crate::vfs::backends::LocalBackend::new(repo.path()))
            .await;

        let ctx_id = kaijutsu_types::ContextId::new();
        let caller = crate::kj::KjCaller::new(crate::invocation::Invocation::new(
            kaijutsu_types::PrincipalId::new(),
            Some(ctx_id),
            kaijutsu_types::SessionId::new(),
        ));

        let non_git = kaish_kernel::plan_program("echo hi").unwrap();
        let facts = gather(&kernel, &caller, ctx_id, "echo hi", &non_git, mount_path).await;
        assert!(facts.git.is_none(), "non-git command must carry no git context");

        let commit = kaish_kernel::plan_program("git commit -m 'add staged'").unwrap();
        let facts = gather(&kernel, &caller, ctx_id, "git commit -m 'add staged'", &commit, mount_path).await;
        let git = facts.git.as_ref().expect("git commit must populate git context");
        assert_eq!(git.head.as_deref(), Some("feat/check"));
        assert_eq!(
            git.remotes,
            vec![GitRemote { name: "origin".into(), url: "git@github.com:player/public-repo.git".into() }]
        );
        assert!(
            git.staged_diff.as_deref().is_some_and(|d| d.contains("staged-sentinel-line")),
            "staged diff should show staged addition: {git:?}"
        );
        assert!(!git.stages_tracked_changes);
        assert!(git.unstaged_diff.is_none());

        let commit_all = kaish_kernel::plan_program("git commit -am 'all'").unwrap();
        let facts_all = gather(&kernel, &caller, ctx_id, "git commit -am 'all'", &commit_all, mount_path).await;
        let git_all = facts_all.git.as_ref().expect("git commit -am must populate git context");
        assert!(git_all.stages_tracked_changes);
        assert!(
            git_all.unstaged_diff.as_deref().is_some_and(|d| d.contains("unstaged-sentinel-line")),
            "commit -a must show unstaged tracked changes: {git_all:?}"
        );

        // `case_state` serializes `git` into the guardian's JSON action payload.
        let sub = super::super::gate::Submission {
            command: "git commit -m 'add staged'",
            planned: &commit,
            character: Some("kohai"),
            cwd: Some(mount_path),
            stdin: None,
            facts: &facts,
        };
        let state = super::super::gate::case_state(&sub, &[], &[]);
        assert_eq!(state["git"]["head"], "feat/check");
        assert_eq!(state["git"]["remotes"][0]["url"], "git@github.com:player/public-repo.git");
    }
}
