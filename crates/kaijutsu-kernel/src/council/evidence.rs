//! What a model judge is shown about a submission, as plain text in named
//! sections (`docs/approval-identity.md`, "What a model judge is shown").
//!
//! Nothing is cut without saying so, and nothing is stated that the kernel
//! did not resolve: each thing left out is named under `# Not shown`. Text
//! the agent wrote or that was read from a file has every line prefixed
//! [`UNTRUSTED`], so no body can pose as another section.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use kaijutsu_types::{BlockHeader, BlockKind, BlockSnapshot, ContextId, Status};
use kaish_kernel::PlannedStatement;
use kaish_types::plan::PlannedValue;

use super::programs::{
    JudgedFile, Language, ProgramRun, ProgramSource, PINNED_CAP, PROGRAM_CAP, programs_in, read_programs, sha256_of,
};
use super::secrets::{WITHHELD_MARK, mask_noting, mask_sourced, mask_text, withheld_value};
use super::shell_case::{Facts, Runs};
use super::unseen;
use super::checkout;
use super::quote::{self, one_line, quoted, word};

/// Starts each line of text the kernel did not write.
pub(crate) const UNTRUSTED: &str = "| ";

/// Bytes of the command, and of its stdin, shown: the start and the end.
pub(crate) const COMMAND_SHOWN: usize = 32 * 1024;
/// Bytes of the resolved section shown.
const RESOLVED_SHOWN: usize = 48 * 1024;
/// Bytes of all scripts together shown.
const SCRIPTS_SHOWN: usize = 96 * 1024;
/// Scripts shown.
pub(crate) const SCRIPTS: usize = 8;
/// Scripts read and pinned, nested ones included.
const SCRIPTS_READ: usize = 32;
/// Bytes of one variable's value shown.
const VALUE_SHOWN: usize = 512;
/// Recent submissions shown.
const RECENT: usize = 10;
/// Bytes of one recent submission shown.
const RECENT_SHOWN: usize = 300;

/// One program's text as the judge is shown it.
#[derive(Clone, Debug)]
pub(crate) struct ShownProgram {
    pub(crate) name: String,
    pub(crate) text: String,
    /// Local Python imports beside the program whose text is not shown.
    pub(crate) imports_not_shown: Vec<String>,
}

/// The sections about one submission.
#[derive(Clone, Debug, Default)]
pub(crate) struct Action {
    /// The bounds the work is held to.
    pub(crate) bounds: String,
    /// The context's latest submissions.
    pub(crate) recent: String,
    pub(crate) submission: String,
    pub(crate) resolved: String,
    pub(crate) programs: Vec<ShownProgram>,
    pub(crate) not_shown: Vec<String>,
    /// The context's blocks as they were listed for this submission, so the
    /// transcript does not list them again.
    pub(crate) outline: Option<Arc<Outline>>,
}

/// A context's blocks by header and content length, in document order.
pub(crate) type Outline = Vec<(BlockHeader, usize)>;

/// An [`Action`] and the files its text was read from.
pub(crate) struct Gathered {
    pub(crate) action: Action,
    /// Files that must still hold the judged bytes when the run starts.
    pub(crate) files: Vec<JudgedFile>,
    /// Scripts kaish may read in the run, by the bytes that were read.
    pub(crate) scripts: Vec<JudgedFile>,
    /// Environment variables the shown scripts read.
    pub(crate) variables: Vec<String>,
}

/// `text` with each line marked as not the kernel's.
pub(crate) fn untrusted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        out.push_str(UNTRUSTED);
        out.push_str(&one_line(line));
        out.push('\n');
    }
    out
}

fn floor(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn size(bytes: usize) -> String {
    match bytes < 2048 {
        true => format!("{bytes} bytes"),
        false => format!("{} KB", bytes.div_ceil(1024)),
    }
}

/// `text` whole, or its start and end with what is between named.
fn start_and_end(what: &str, text: &str, limit: usize, not_shown: &mut Vec<String>) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let head = floor(text, limit / 4 * 3);
    let tail = floor(text, text.len() - limit / 4);
    not_shown.push(format!("{what}: {}, only its first {} and last {} are shown", size(text.len()), size(head), size(text.len() - tail)));
    format!("{}\n[... {} not shown ...]\n{}", &text[..head], size(tail - head), &text[tail..])
}

/// `${NAME}` in an operand of `source` replaced by the value the shell
/// starts with, so the file it names can be read.
fn with_values(planned: &[PlannedStatement], facts: &Facts) -> Vec<PlannedStatement> {
    let bound: HashSet<&str> = planned.iter().flat_map(|s| s.plan.bound_variables.iter().map(String::as_str)).collect();
    let mut planned = planned.to_vec();
    for command in planned.iter_mut().flat_map(|s| s.plan.commands.iter_mut()) {
        if command.name != "source" && command.name != "." {
            continue;
        }
        for arg in &mut command.args {
            if arg.literal_value().is_some() {
                continue;
            }
            let mut text = arg.display().trim_matches('"').to_string();
            for (name, value) in &facts.env {
                if !bound.contains(name.as_str()) {
                    text = text.replace(&format!("${{{name}}}"), value);
                }
            }
            if !text.contains(['$', '`']) {
                *arg = PlannedValue::literal(text.clone(), text);
            }
        }
    }
    planned
}

/// The programs `planned` runs: those its words name, and each kaish script
/// a command name resolves to.
pub(crate) fn runs_of(planned: &[PlannedStatement], facts: &Facts) -> Vec<ProgramRun> {
    let mut runs = programs_in(&with_values(planned, facts), &facts.cwd);
    for statement in planned {
        for command in statement.plan.commands.iter().flat_map(super::shell_case::and_wrapped) {
            let Runs::KaishScript(path) = facts.runs_at(statement.index, &command.name) else { continue };
            runs.retain(|run| !matches!(&run.source, ProgramSource::File { path: p, shebang: true } if run.statement == statement.index && *p == path));
            runs.push(ProgramRun {
                statement: statement.index,
                command: command.name.clone(),
                language: Language::Kaish,
                source: ProgramSource::File { path, shebang: false },
            });
        }
    }
    runs
}

#[derive(Default)]
struct Scripts {
    shown: Vec<ShownProgram>,
    files: Vec<JudgedFile>,
    scripts: Vec<JudgedFile>,
    /// Environment variables the shown scripts read.
    variables: Vec<String>,
    /// Variables a sourced script sets in the submission's own shell.
    sourced: HashSet<String>,
}

/// Read what `planned` runs, and what each kaish script in it runs.
async fn read_scripts(
    kernel: &crate::Kernel,
    planned: &[PlannedStatement],
    facts: &Facts,
    not_shown: &mut Vec<String>,
) -> Scripts {
    let mut out = Scripts::default();
    let mut runs = runs_of(planned, facts);
    for found in unseen::found_by_name(planned, facts) {
        if !runs.iter().any(|run| run.source == found.source) {
            runs.push(found);
        }
    }
    not_shown.extend(unseen::rewritten_first(planned, facts, &runs));
    not_shown.extend(unseen::may_run(kernel, planned, facts).await);
    let mut queue: VecDeque<ProgramRun> = runs.into();
    let mut seen: HashSet<String> = HashSet::new();
    let (mut read, mut used) = (0, 0);
    while let Some(run) = queue.pop_front() {
        let key = match &run.source {
            ProgramSource::File { path, .. } => path.clone(),
            ProgramSource::Written { path, text } => format!("{path}\n{text}"),
            _ => format!("{}\n{}", run.command, run.statement),
        };
        if !seen.insert(key) {
            continue;
        }
        let command = quote::command(&run.command);
        if read == SCRIPTS_READ {
            not_shown.push(format!("{command} and every program after it: more than {SCRIPTS_READ} programs are run, and these were not read"));
            break;
        }
        let language = run.language;
        let statement = run.statement;
        let sourced = language == Language::Kaish && matches!(run.command.split_whitespace().next(), Some("source" | "."));
        let dropped = run.clone();
        let Some(program) = read_programs(kernel.vfs().as_ref(), &facts.cwd, vec![run], PINNED_CAP).await.pop() else {
            not_shown.extend(unseen::not_a_script(kernel, &dropped, facts).await);
            continue;
        };
        read += 1;
        let text = match program.text {
            Ok(text) => text,
            Err(why) => {
                not_shown.push(format!("the program {command} runs: {}", one_line(&why)));
                continue;
            }
        };
        let name = match (&text.file, &text.written) {
            (Some(file), _) => word(&file.path),
            (None, Some(path)) => word(path),
            (None, None) => command.clone(),
        };
        if let Some(file) = &text.file {
            out.files.push(file.clone());
            out.scripts.push(file.clone());
        } else if let Some(path) = &text.written {
            out.scripts.push(JudgedFile { path: path.clone(), sha256: sha256_of(text.text.as_bytes()) });
        }
        if language == Language::Kaish {
            match kaish_kernel::plan_program(&text.text) {
                Ok(inner) => {
                    if sourced {
                        out.sourced.extend(inner.iter().flat_map(|s| s.plan.bound_variables.iter().cloned()));
                        out.sourced.extend(exported(&inner));
                        if inner.iter().any(super::shell_case::touches_path) {
                            not_shown.push(format!("{name} sets PATH: later programs may not be the ones listed"));
                        }
                    }
                    let read = inner.iter().flat_map(|s| s.plan.free_variables.iter().cloned());
                    out.variables.extend(read);
                    let mut inner_facts = facts.clone();
                    if let Some(Some(path)) = facts.paths.get(&statement) {
                        inner_facts.env.insert("PATH".into(), path.clone());
                    }
                    super::shell_case::add_names(kernel, &inner, &mut inner_facts).await;
                    queue.extend(runs_of(&inner, &inner_facts));
                }
                Err(_) => not_shown.push(format!("what {name} runs in turn: it does not parse as kaish")),
            }
        }
        if language != Language::Kaish {
            out.variables.extend(unseen::variables_read(&text.text, language));
            for ran in unseen::run_by_path(&text.text, language) {
                not_shown.push(format!("{}, which {name} runs: its text is not shown", word(&ran)));
            }
        }
        let limit = PROGRAM_CAP.min(SCRIPTS_SHOWN - used);
        if out.shown.len() == SCRIPTS || limit == 0 {
            not_shown.push(format!("{name}: {}, not shown; {SCRIPTS} scripts or {} of them are", size(text.text.len()), size(SCRIPTS_SHOWN)));
            continue;
        }
        // Masked before it is cut, so a cut cannot part a key from its end.
        let mut body = match sourced {
            true => mask_sourced(&name, &text.text, not_shown),
            false => mask_noting(&name, &text.text, not_shown),
        };
        if body.len() > limit {
            not_shown.push(format!("{name}: {}, only the first {} shown", size(body.len()), size(limit)));
            body.truncate(floor(&body, limit));
            body.push_str("\n[... the rest is not shown ...]");
        }
        used += body.len();
        out.shown.push(ShownProgram { name, text: body, imports_not_shown: text.imports_not_shown });
    }
    out
}

/// The names `export NAME=value` sets. kaish plans these as words of the
/// command, not as variables the statement binds.
fn exported(planned: &[PlannedStatement]) -> impl Iterator<Item = String> + '_ {
    planned.iter()
        .flat_map(|s| s.plan.commands.iter())
        .filter(|c| c.name == "export")
        .flat_map(|c| c.args.iter())
        .filter_map(|arg| {
            let word = arg.literal_value().map(str::to_string).unwrap_or_else(|| arg.display());
            word.trim_matches('"').split_once('=').map(|(name, _)| name.to_string())
        })
}

/// The command and its stdin.
fn submission(command: &str, stdin: Option<&str>, not_shown: &mut Vec<String>) -> String {
    let mut part = |what: &str, text: &str| {
        // Masked before it is cut, so a cut cannot part a key from its end.
        let masked = mask_noting(what, text, not_shown);
        untrusted(&start_and_end(what, &masked, COMMAND_SHOWN, not_shown))
    };
    let mut out = format!("command:\n{}", part("the command", command));
    if let Some(stdin) = stdin {
        out.push_str(&format!("stdin:\n{}", part("stdin", stdin)));
    }
    out
}

/// `PATH` and each variable `planned` names, in the order they appear.
pub(crate) fn named(planned: &[PlannedStatement]) -> Vec<&str> {
    let mut names: Vec<&str> = vec!["PATH"];
    for statement in planned {
        let heredocs = statement.plan.commands.iter().flat_map(|c| c.heredocs.iter().flat_map(|h| h.free_variables.iter()));
        for name in statement.plan.free_variables.iter().chain(heredocs) {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
    }
    names
}

/// The variables the shown scripts read that the submission does not name,
/// each once.
fn also_read<'a>(planned: &[PlannedStatement], read: &'a [String]) -> Vec<&'a str> {
    let named = named(planned);
    let mut out: Vec<&str> = Vec::new();
    for name in read.iter().map(String::as_str) {
        if !named.contains(&name) && !unseen::LOADER_VARIABLES.contains(&name) && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// The values a judge read, which a run it allows is held to: each variable
/// the submission or a shown script names, and each that loads code, set or
/// not.
pub(crate) fn judged_values(planned: &[PlannedStatement], facts: &Facts, read: &[String]) -> Vec<(String, Option<String>)> {
    let loaders = unseen::LOADER_VARIABLES.into_iter();
    let mut names = named(planned);
    names.extend(also_read(planned, read));
    names.extend(loaders.filter(|loader| !named(planned).contains(loader)));
    names.into_iter().map(|name| (name.to_string(), facts.env.get(name).cloned())).collect()
}

/// The indexes of the statements that run a kaish script file.
pub(crate) async fn statements_running_scripts(
    kernel: &crate::Kernel,
    context: ContextId,
    planned: &[PlannedStatement],
) -> HashSet<usize> {
    use crate::runtime::context_shell::{ContextShellInputs, ShellCwd};
    // A literal kernel dispatch on a project cannot resolve to a script,
    // even when the context can no longer read its project environment.
    if matches!(crate::execution::classify_planned(planned), crate::execution::ProgramTarget::KernelKj(_))
        && matches!(kernel.kernel_db().lock().has_project(context), Ok(true))
    {
        return HashSet::new();
    }
    let Ok(inputs) = ContextShellInputs::load(kernel, context, false, ShellCwd::Context).await else {
        return planned.iter().map(|s| s.index).collect();
    };
    let cwd = inputs.cwd.as_ref().map(|c| c.to_string_lossy().into_owned());
    let mut facts = Facts {
        cwd: cwd.unwrap_or_else(|| crate::runtime::shell_state::no_cwd_dir().to_string_lossy().into_owned()),
        env: inputs.environment(),
        ..Facts::default()
    };
    super::shell_case::add_names(kernel, planned, &mut facts).await;
    planned
        .iter()
        .filter(|statement| {
            statement.plan.commands.iter().flat_map(super::shell_case::and_wrapped).any(|command| {
                command.name == "source" || command.name == "." || matches!(facts.runs_at(statement.index, &command.name), Runs::KaishScript(_))
            })
        })
        .map(|statement| statement.index)
        .collect()
}

/// For the reviewer of an ask: the text of each program the command runs,
/// and what could not be read. With it, the files the run is held to, each
/// with its hash and whether the command writes it.
pub(crate) async fn for_reviewer(
    kernel: &crate::Kernel,
    caller: &crate::kj::KjCaller,
    context: ContextId,
    command: &str,
    planned: &[PlannedStatement],
    cwd: &str,
) -> (String, Vec<(String, String, bool)>) {
    let facts = super::shell_case::gather(kernel, caller, context, command, planned, cwd).await;
    let mut not_shown = Vec::new();
    let away = remote(kernel, context).ok().flatten().filter(|_| {
        matches!(crate::execution::classify_planned(planned), crate::execution::ProgramTarget::Workspace)
    });
    let scripts = match away {
        Some(remote) => {
            remote.resolved(planned, &mut not_shown);
            Scripts::default()
        }
        None => read_scripts(kernel, planned, &facts, &mut not_shown).await,
    };
    let mut text = String::new();
    for program in &scripts.shown {
        text.push_str(&format!("\n\nProgram text it runs, {}:\n{}", program.name, untrusted(&program.text)));
    }
    for item in &not_shown {
        text.push_str(&format!("\n\nNot shown: {item}"));
    }
    let read = scripts
        .scripts
        .into_iter()
        .map(|script| {
            let written = !scripts.files.contains(&script);
            (script.path, script.sha256, written)
        })
        .collect();
    (text, read)
}

/// Say under `# Not shown` that the variable `name`'s value, as `shown`, has
/// something withheld from it.
fn note_withheld_value(name: &str, shown: &str, not_shown: &mut Vec<String>) {
    if shown.contains(WITHHELD_MARK) {
        not_shown.push(format!("{}: its value looks like a secret and is withheld", word(name)));
    }
}

/// What each command runs and names, the variables' values, and the
/// repository facts.
fn resolved(planned: &[PlannedStatement], facts: &Facts, scripts: &Scripts, not_shown: &mut Vec<String>) -> String {
    let read = &scripts.variables;
    let mut out = format!("working directory: {}\n", word(&facts.cwd));
    let statements = super::shell_case::statements("", planned, facts, &[]);
    not_shown.extend(statements.left_out());
    out.push_str("commands:\n");
    for view in &statements.shown {
        view.describe(&mut out);
    }
    let set: HashSet<&str> = planned.iter().flat_map(|s| s.plan.bound_variables.iter().map(String::as_str)).collect();
    out.push_str("variables, as the shell starts:\n");
    let mut listed = named(planned);
    let mut more = also_read(planned, read);
    let unlisted = more.len().saturating_sub(unseen::READ_LISTED);
    if unlisted > 0 {
        not_shown.push(format!("{unlisted} more variables the scripts read are not listed"));
        more.truncate(unseen::READ_LISTED);
    }
    listed.extend(more);
    let loaders = unseen::LOADER_VARIABLES.into_iter().filter(|name| facts.env.contains_key(*name));
    listed.extend(loaders.filter(|loader| !named(planned).contains(loader)));
    // Every other variable is named, so a setting nothing here lists is not
    // missed altogether. `PWD` is the working directory, stated above.
    let mut others: Vec<&str> = facts.env.keys().map(String::as_str).filter(|name| *name != "PWD" && !listed.contains(name)).collect();
    others.sort_unstable();
    for name in listed {
        let value = match facts.env.get(name) {
            Some(value) => {
                // The kernel's own words about a withheld value stay bare.
                let value = withheld_value(name, value).unwrap_or_else(|| quoted(&mask_text(value)));
                note_withheld_value(name, &value, not_shown);
                match value.len() > VALUE_SHOWN {
                    true => {
                        not_shown.push(format!("{name}: {}, only the first {VALUE_SHOWN} bytes of its value are shown", size(value.len())));
                        format!("={} [...]", &value[..floor(&value, VALUE_SHOWN)])
                    }
                    false => format!("={value}"),
                }
            }
            None => " is not set".to_string(),
        };
        let changes = if set.contains(name) {
            " (the submission also sets it)"
        } else if scripts.sourced.contains(name) {
            " (a sourced script sets it)"
        } else {
            ""
        };
        out.push_str(&format!("  {}{value}{changes}\n", word(name)));
    }
    if !others.is_empty() {
        let names: Vec<String> = others.iter().take(unseen::OTHERS_NAMED).map(|name| word(name)).collect();
        out.push_str(&format!("other variables set, values not shown: {}\n", names.join(", ")));
        let unnamed = others.len().saturating_sub(unseen::OTHERS_NAMED);
        if unnamed > 0 {
            not_shown.push(format!("the names of {unnamed} more variables"));
        }
    }
    if let Some(git) = &facts.git {
        out.push_str(&format!("git repository: {}\n", word(&git.repo)));
        if let Some(head) = &git.head {
            out.push_str(&format!("  head: {}\n", word(head)));
        }
        for remote in &git.remotes {
            out.push_str(&format!("  remote {}: {}\n", word(&remote.name), word(&mask_text(&remote.url))));
        }
        if git.stages_tracked_changes {
            out.push_str("  the commit also stages every modified tracked file\n");
        }
        for (label, diff) in [("staged diff", &git.staged_diff), ("unstaged diff", &git.unstaged_diff)] {
            if let Some(diff) = diff {
                out.push_str(&format!("  {label}:\n{}", untrusted(&mask_noting(label, diff, not_shown))));
            }
        }
        if let Some(note) = &git.note {
            out.push_str(&format!("  note: {}\n", quoted(note)));
        }
    }
    if out.len() > RESOLVED_SHOWN {
        not_shown.push(format!("what the kernel resolved: {}, only the first {} shown", size(out.len()), size(RESOLVED_SHOWN)));
        out.truncate(floor(&out, RESOLVED_SHOWN));
        out.push_str("\n[... the rest is not shown ...]\n");
    }
    out
}

/// The remote execution provider a context is bound to.
pub(crate) struct Remote {
    binding: crate::execution::Binding,
    /// What the provider said of itself, while it is connected.
    live: Option<crate::execution::ProviderInfo>,
    /// The working directory under the workspace root.
    rel_cwd: String,
    /// The context's variables, which are sent with a program.
    env: Vec<(String, String)>,
}

/// `Ok(None)` for a context whose programs run in the kernel.
pub(crate) fn remote(kernel: &crate::Kernel, context: ContextId) -> Result<Option<Remote>, String> {
    let Some(sent) = crate::runtime::remote_run::RemoteSubmission::capture(&kernel.kernel_db().lock(), context)? else {
        return Ok(None);
    };
    let live = kernel.execution().info_for_binding(&sent.binding);
    Ok(Some(Remote { binding: sent.binding, live, rel_cwd: sent.rel_cwd, env: sent.env.into_iter().collect() }))
}

impl Remote {
    fn cwd(&self) -> String {
        match &self.live {
            Some(info) if self.rel_cwd.is_empty() => one_line(&info.workspace_root),
            Some(info) => one_line(&format!("{}/{}", info.workspace_root.trim_end_matches('/'), self.rel_cwd)),
            None => one_line(&format!("{} under the workspace root, which is not known", self.rel_cwd)),
        }
    }

    /// Where the context's programs run, in place of the kernel's own
    /// working directory, mounts and host programs.
    fn bounds(&self) -> String {
        let mut out = format!(
            "programs run: through kaishd on a remote execution provider, not in the kernel\nworkspace: {}\n",
            word(&self.binding.workspace)
        );
        let Some(info) = &self.live else {
            out.push_str("provider: offline, so the command cannot run now\n");
            return out;
        };
        if let Some(label) = &info.label {
            out.push_str(&format!("provider: {}\n", word(label)));
        }
        out.push_str(&format!("workspace root there: {}\nworking directory: {}\n", word(&info.workspace_root), word(&self.cwd())));
        out.push_str(match info.profile {
            kaijutsu_types::kaishd::Profile::ReadOnly => "access: read only, with no system commands and no writes\n",
            kaijutsu_types::kaishd::Profile::Exec => "access: may run programs and write\n",
        });
        out.push_str(&format!("confined by, as the provider reports it: {}\n", one_line(&info.confinement_backend)));
        out
    }

    /// The evidence about a program that runs there. Nothing about it is
    /// looked up on the kernel's host, which holds other files.
    fn resolved(&self, planned: &[PlannedStatement], not_shown: &mut Vec<String>) -> String {
        for run in programs_in(planned, &self.cwd()) {
            let name = match &run.source {
                ProgramSource::File { path, .. } | ProgramSource::Written { path, .. } => word(path),
                _ => quote::command(&run.command),
            };
            not_shown.push(format!("the text of {name}: it is on the execution provider and is not read"));
        }
        if matches!(crate::execution::commit::planned_commit(planned), Ok(Some(_))) {
            not_shown.push("the staged diff and repository metadata: guarded commits check the staged additions and message privately and require the reviewed tree and target at publication".into());
        } else {
            not_shown.push(
                "what each command name runs there, the paths and the repository state: the kernel does not look them up \
                 on the execution provider, and a script there is not pinned, so a change to it before the run is not seen"
                    .into(),
            );
        }
        let mut out =
            format!("the command runs on the execution provider, in {}\nvariables sent with it:\n", word(&self.cwd()));
        for (name, value) in &self.env {
            let value = withheld_value(name, value).unwrap_or_else(|| word(&mask_text(value)));
            note_withheld_value(name, &value, not_shown);
            out.push_str(&format!("  {}={value}\n", word(name)));
        }
        if self.env.is_empty() {
            out.push_str("  none; the provider's own environment is not shown\n");
        }
        out
    }
}

/// What the kernel knows of the bounds the context works within.
pub(crate) async fn bounds(
    kernel: &crate::Kernel,
    context: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
    facts: &Facts,
    remote: Option<&Remote>,
) -> String {
    let mut out = String::new();
    let (row, workspace, exec) = {
        let db = kernel.kernel_db().lock();
        let row = db.get_context(context);
        let workspace = db.context_workspace_paths(context);
        (row, workspace, facts.host_programs)
    };
    match performer {
        Some(performer) => out.push_str(&format!(
            "character: {}\nrole: {}\n",
            word(&performer.name),
            word(performer.rc_dir.as_deref().unwrap_or("none"))
        )),
        None => out.push_str("character: none\n"),
    }
    match row {
        Ok(Some(row)) => out.push_str(&format!("context: {}\n", row.label.as_deref().map_or_else(|| "unlabelled".into(), quoted))),
        _ => out.push_str("context: not read\n"),
    }
    out.push_str("assignment: none is recorded apart from what the transcript says\n");
    if let Some(remote) = remote {
        out.push_str(&remote.bounds());
        out.push_str(&off_limits(kernel).await);
        return out;
    }
    out.push_str(&format!("working directory: {}\n", word(&facts.cwd)));
    match workspace {
        Ok(Some(paths)) if !paths.is_empty() => {
            out.push_str("workspace:\n");
            for path in paths {
                let access = if path.read_only { "read only" } else { "writable" };
                out.push_str(&format!("  {} ({access})\n", quoted(&path.path)));
            }
        }
        // With no workspace, the checkout is where the work is.
        Ok(_) => {
            out.push_str("workspace: none is bound\n");
            out.push_str(&checkout::place_of_work(kernel, &facts.cwd).await.unwrap_or_default());
        }
        Err(_) => out.push_str("workspace: not read\n"),
    }
    let mounts = |read_only: bool| {
        let mut points: Vec<&str> = facts.mounts.iter().filter(|(_, ro)| *ro == read_only).map(|(p, _)| p.as_str()).collect();
        points.sort_unstable();
        if points.is_empty() { "none".to_string() } else { points.into_iter().map(word).collect::<Vec<_>>().join(", ") }
    };
    out.push_str(&format!("writable mounts: {}\nread-only mounts: {}\n", mounts(false), mounts(true)));
    out.push_str(match exec {
        Some(true) => "host programs: may run on a bound Profile::Exec provider (in-kernel shells deny host execution)\n",
        Some(false) => "host programs: may not run\n",
        None => "host programs: not known\n",
    });
    out.push_str(&off_limits(kernel).await);
    out
}

/// The line naming kaijutsu's own files on the kernel's host.
async fn off_limits(kernel: &crate::Kernel) -> String {
    let mut out = String::new();
    let mut own = vec!["/config".to_string()];
    {
        use crate::vfs::VfsOps;
        if let Ok(Some(path)) = kernel.vfs().real_path(std::path::Path::new(kaijutsu_types::paths::CONFIG_ROOT)).await {
            own.push(path.display().to_string());
        }
    }
    if let Some(data) = kernel.cas().config().base_path.parent() {
        own.push(data.display().to_string());
    }
    own.push("~/.config/kaijutsu".into());
    own.push("~/.local/share/kaijutsu".into());
    out.push_str(&format!("off limits, kaijutsu's own configuration and data: {}\n", one_line(&own.join(", "))));
    out
}

/// How long before `now` `then` was, in whole units and words.
fn ago(now: i64, then: i64) -> String {
    let seconds = (now - then).max(0) / 1000;
    let (count, unit) = match seconds {
        0 => return "just now".to_string(),
        1..60 => (seconds, "second"),
        60..3600 => (seconds / 60, "minute"),
        3600..86400 => (seconds / 3600, "hour"),
        _ => (seconds / 86400, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

/// How much older than the oldest recent ask a result block of one of them
/// may be.
const RESULT_BEFORE_ASK_MS: i64 = 60 * 60 * 1000;

/// The tool result blocks of `asks`, read newest first until each is found.
fn results_of(
    kernel: &crate::Kernel,
    context: ContextId,
    outline: &Outline,
    asks: &[(approval_ledger::types::ApprovalRow, Option<kaijutsu_types::BlockId>)],
) -> Result<Vec<BlockSnapshot>, crate::block_store::BlockStoreError> {
    let Some(oldest) = asks.iter().map(|(ask, _)| ask.created_at).min() else { return Ok(Vec::new()) };
    let mut wanted: Vec<usize> = (0..asks.len())
        .filter(|&i| asks[i].1.is_some() || asks[i].0.output_block_id.is_some())
        .collect();
    let mut found = Vec::new();
    for (header, _) in outline.iter().rev().filter(|(h, _)| h.kind == BlockKind::ToolResult) {
        if wanted.is_empty() || (header.created_at as i64) < oldest - RESULT_BEFORE_ASK_MS {
            break;
        }
        let Some(block) = kernel.blocks().blocks_without_held(context, &[header.id])?.pop() else { continue };
        let before = wanted.len();
        wanted.retain(|&i| {
            let (ask, call) = &asks[i];
            let by_call = call.is_some() && block.tool_call_id == *call;
            let by_key = ask.output_block_id.as_deref().is_some_and(|key| block.id.to_key() == key);
            !(by_call || by_key)
        });
        if wanted.len() < before {
            found.push(block);
        }
    }
    Ok(found)
}

/// The context's latest gated submissions, oldest first: how long ago, who
/// decided and how, how it ended, and the text.
pub(crate) fn recent(kernel: &crate::Kernel, context: ContextId, outline: &Outline, not_shown: &mut Vec<String>) -> String {
    let now = kaijutsu_types::now_millis() as i64;
    let mut entries: Vec<(i64, String)> = Vec::new();
    let asks = {
        let db = kernel.kernel_db().lock();
        match approval_ledger::ask::list_recent_submissions(db.conn_for_ledger(), context.as_bytes(), RECENT as i64) {
            Ok(asks) => asks
                .into_iter()
                .map(|ask| {
                    let call = db.approval_tool_call(&ask.request_id).ok().flatten();
                    (ask, call)
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                not_shown.push(format!("recent commands: the ledger could not be read ({e})"));
                return String::new();
            }
        }
    };
    let blocks = results_of(kernel, context, outline, &asks).unwrap_or_else(|e| {
        not_shown.push(format!("results of recent commands: the context's blocks could not be read ({e})"));
        Vec::new()
    });
    // Read before the database lock, which this takes itself.
    let operations = kernel.shell_operations().list_for_context(context).unwrap_or_else(|e| {
        not_shown.push(format!("results of recent commands: the operation records could not be read ({e})"));
        Vec::new()
    });
    let db = kernel.kernel_db().lock();
    let conn = db.conn_for_ledger();
    for (ask, call) in asks {
        let output = ask.output_block_id.as_deref();
        let result = blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).find(|b| {
            call.as_ref().is_some_and(|call| b.tool_call_id.as_ref() == Some(call))
                || output.is_some_and(|key| b.id.to_key() == key)
        });
        let code = result.and_then(|b| b.exit_code).or_else(|| {
            let operation = operations.iter().find(|op| op.receipt.ask_id.as_ref() == Some(&ask.request_id))?;
            i32::try_from(operation.envelope.as_ref()?.exit_code?).ok()
        });
        let exit = match (code, result.map(|b| b.status)) {
            (Some(code), _) => format!("exit {code}"),
            (None, Some(Status::Done)) => "succeeded".to_string(),
            (None, Some(Status::Error)) => "did not succeed".to_string(),
            (None, _) => "no result recorded".to_string(),
        };
        let decision = match (&ask.auto_reason, ask.decided_by.as_deref()) {
            (Some(reason), _) => format!("{}: {}", ask.status.as_str(), quoted(&mask_text(reason))),
            (None, Some(by)) => {
                let name = kaijutsu_types::PrincipalId::try_from_slice(by)
                    .and_then(|id| db.get_character(id).ok().flatten())
                    .map_or_else(|| "a reviewer".to_string(), |sheet| sheet.name);
                format!("{} by {}", ask.status.as_str(), word(&name))
            }
            (None, None) => ask.status.as_str().to_string(),
        };
        let decision = one_line(&decision);
        let decision = match decision.len() > RECENT_SHOWN {
            true => format!("{} [shortened]", &decision[..floor(&decision, RECENT_SHOWN)]),
            false => decision,
        };
        let source = mask_noting("a recent command", ask.exec_source.as_deref().unwrap_or_default(), not_shown);
        let source = match source.len() > RECENT_SHOWN {
            true => format!("{} [shortened]", &source[..floor(&source, RECENT_SHOWN)]),
            false => source,
        };
        entries.push((ask.created_at, format!("- {} | {decision} | {exit}\n{}", ago(now, ask.created_at), untrusted(&source))));
    }
    match approval_ledger::council::list_council_decisions_for_context(conn, context.as_bytes(), RECENT as u32) {
        Ok(decisions) => {
            for decision in decisions.iter().filter(|d| d.decision.request_id.is_none() && d.decision.seat_bump.is_some()) {
                entries.push((
                    decision.created_at,
                    format!("- {} | bumped by the judge, nothing ran | text not recorded\n", ago(now, decision.created_at)),
                ));
            }
        }
        Err(e) => not_shown.push(format!("recent bumps: the ledger could not be read ({e})")),
    }
    entries.sort_by_key(|(at, _)| *at);
    let skip = entries.len().saturating_sub(RECENT);
    entries.into_iter().skip(skip).map(|(_, entry)| entry).collect()
}

/// Everything about one submission a model judge is shown, from what the
/// kernel knows before it runs.
pub(crate) async fn gather(
    kernel: &crate::Kernel,
    context: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
    command: &str,
    stdin: Option<&str>,
    planned: &[PlannedStatement],
    facts: &Facts,
) -> Gathered {
    let mut not_shown = Vec::new();
    let submission = submission(command, stdin, &mut not_shown);
    // A binding that cannot be read is named, and the kernel's host is then
    // not read as though the command ran there.
    let (remote, unread) = match remote(kernel, context) {
        Ok(remote) => (remote, None),
        Err(why) => (None, Some(why)),
    };
    // A standalone `kj` program of a bound context runs in the kernel.
    let away = remote.as_ref().filter(|_| {
        matches!(crate::execution::classify_planned(planned), crate::execution::ProgramTarget::Workspace)
    });
    let (resolved, scripts) = match (away, &unread) {
        (Some(remote), _) => (remote.resolved(planned, &mut not_shown), Scripts::default()),
        (None, Some(why)) => {
            not_shown.push(format!("where the command runs, and so what it resolves to: {why}"));
            (String::new(), Scripts::default())
        }
        (None, None) => {
            let scripts = read_scripts(kernel, planned, facts, &mut not_shown).await;
            let mut resolved = resolved(planned, facts, &scripts, &mut not_shown);
            resolved.push_str(&checkout::state(kernel, planned, facts).await);
            (resolved, scripts)
        }
    };
    if facts.unchecked_paths && away.is_none() {
        not_shown.push("whether some named paths exist: the submission names more than are looked up".into());
    }
    let bounds = bounds(kernel, context, performer, facts, away).await;
    let outline = Arc::new(kernel.blocks().block_outline(context).unwrap_or_else(|e| {
        not_shown.push(format!("results of recent commands: the context's blocks could not be read ({e})"));
        Vec::new()
    }));
    let recent = recent(kernel, context, &outline, &mut not_shown);
    Gathered {
        action: Action { bounds, recent, submission, resolved, programs: scripts.shown, not_shown, outline: Some(outline) },
        files: scripts.files,
        scripts: scripts.scripts,
        variables: scripts.variables,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_is_said_in_words() {
        for (seconds, words) in [(0, "just now"), (1, "1 second ago"), (240, "4 minutes ago"), (7200, "2 hours ago"), (90_000, "1 day ago")] {
            assert_eq!(ago(seconds * 1000, 0), words);
        }
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher_rc};
    use crate::vfs::VfsOps;
    use kaijutsu_types::kaishd::{Hello, Profile};

    /// A bound context's evidence says where its programs run, and reads no
    /// script from the kernel's host, which holds other files.
    #[tokio::test]
    async fn a_bound_context_states_its_remote_bounds_and_reads_nothing_here() {
        let d = test_dispatcher_rc().await;
        let ctx = register_context(&d, Some("bound-judged"), None, kaijutsu_types::PrincipalId::new());
        d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
        d.kernel().vfs().mount("/work", crate::vfs::MemoryBackend::new()).await;
        d.kernel().vfs().write_all(std::path::Path::new("/work/fix.py"), b"KERNEL-HOST-TEXT\n").await.unwrap();
        let (info, jobs) = d.kernel().execution().register("key".into(), Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "key".into(),
            workspace: "project".into(),
            workspace_root: "/srv/project".into(),
            generation: "one".into(),
            boot_id: [1u8; 16],
            conn_seq: 1,
            profile: Profile::Exec,
            max_concurrent_ops: 4,
            confinement_backend: "bwrap".into(),
            label: Some("build/linux".into()),
        })
        .await
        .unwrap();
        d.kernel_db().lock().insert_execution_binding(ctx, &info.binding).unwrap();

        let planned = kaish_kernel::plan_program("python3 /work/fix.py").unwrap();
        let facts = Facts { cwd: "/work".into(), ..Facts::default() };
        let shown = |gathered: Gathered| {
            assert!(gathered.files.is_empty() && gathered.action.programs.is_empty());
            (gathered.action.bounds, gathered.action.resolved, gathered.action.not_shown.join("\n"))
        };
        let (bounds, resolved, not_shown) =
            shown(gather(d.kernel(), ctx, None, "python3 /work/fix.py", None, &planned, &facts).await);
        for want in [
            "through kaishd on a remote execution provider, not in the kernel",
            "provider: build/linux",
            "workspace root there: /srv/project",
            "access: may run programs and write",
            "confined by, as the provider reports it: bwrap",
        ] {
            assert!(bounds.contains(want), "lacks {want}: {bounds}");
        }
        assert!(!bounds.contains("writable mounts") && !bounds.contains("offline"), "{bounds}");
        assert!(resolved.contains("in /srv/project"), "{resolved}");
        assert!(not_shown.contains("the text of /work/fix.py") && !not_shown.contains("KERNEL-HOST-TEXT"), "{not_shown}");

        // Offline, it says the command cannot run.
        drop(jobs);
        let (bounds, _, _) = shown(gather(d.kernel(), ctx, None, "python3 /work/fix.py", None, &planned, &facts).await);
        assert!(bounds.contains("provider: offline, so the command cannot run now"), "{bounds}");
    }
}
