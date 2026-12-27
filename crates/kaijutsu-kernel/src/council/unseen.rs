//! What a submission runs that the plan's words do not spell out: program
//! files found by name, programs whose text is not shown, scripts another
//! program may rewrite first, and the environment variables that load code
//! or that a shown script reads (`docs/approval-identity.md`, "What a model
//! judge is shown").
//!
//! Each note is one line, and an ordinary program with nothing unusual about
//! it has none.

use std::path::Path;

use kaish_kernel::PlannedStatement;
use kaish_types::plan::{PlannedCommand, PlannedValue};

use super::programs::{Language, MOVERS, ProgramRun, ProgramSource, SHELLS, resolve};
use super::quote::{self, word};
use super::shell_case::{Facts, Runs, and_wrapped};
use crate::runtime::python_tool::python_argv;

/// Variables that change what a program loads or runs. Each is shown when
/// set, and held to what was judged whether set or not.
pub(crate) const LOADER_VARIABLES: [&str; 38] = [
    "BASH_ENV", "ENV", "BASHOPTS", "SHELLOPTS", "PROMPT_COMMAND", "LD_PRELOAD", "LD_LIBRARY_PATH", "LD_AUDIT",
    "DYLD_INSERT_LIBRARIES", "PYTHONPATH", "PYTHONSTARTUP", "PYTHONHOME", "NODE_OPTIONS", "NODE_PATH", "PERL5OPT",
    "PERL5LIB", "RUBYOPT", "RUBYLIB", "JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "GIT_SSH", "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH", "GIT_EXTERNAL_DIFF", "GIT_ASKPASS", "SSH_ASKPASS", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_COUNT", "GIT_PAGER", "GIT_EDITOR", "GIT_SEQUENCE_EDITOR", "RUSTC_WRAPPER", "RUSTC", "RUSTC_WORKSPACE_WRAPPER", "MAKEFILES", "HOME",
    "GIT_CONFIG_PARAMETERS",
];

/// Variables read by shown scripts that are listed before the rest are only
/// counted.
pub(crate) const READ_LISTED: usize = 32;

/// Names of other set variables listed before the rest are only counted.
pub(crate) const OTHERS_NAMED: usize = 64;

/// Programs that take a file as data and do not run it.
const TAKES_DATA: [&str; 56] = [
    "cargo", "git", "gh", "rustc", "rustfmt", "gcc", "g++", "cc", "clang", "ls", "cat", "cp", "mv", "rm", "mkdir",
    "rmdir", "touch", "ln", "chmod", "chown", "stat", "file", "head", "tail", "wc", "grep", "egrep", "fgrep", "rg",
    "diff", "cmp", "sort", "uniq", "cut", "tr", "sha256sum", "sha1sum", "md5sum", "du", "df", "basename", "dirname",
    "realpath", "readlink", "echo", "printf", "test", "[", "less", "more", "tee", "jq", "curl", "wget", "tar", "zip",
];

/// Programs that only read, so a script is as it was after one of them.
const ONLY_READS: [&str; 24] = [
    "ls", "cat", "head", "tail", "wc", "grep", "egrep", "fgrep", "rg", "diff", "cmp", "stat", "file", "echo",
    "printf", "test", "[", "sha256sum", "md5sum", "du", "df", "jq", "which", "true",
];

/// The git subcommands that change files in a checkout.
const GIT_REWRITES: [&str; 17] = [
    "pull", "checkout", "switch", "reset", "merge", "rebase", "stash", "apply", "restore", "clean", "am",
    "cherry-pick", "revert", "clone", "submodule", "bisect", "worktree",
];

/// Programs that run a file they are not given, with the names they look for
/// in the working directory.
const IMPLICIT: [(&str, &[&str]); 5] = [
    ("make", &["GNUmakefile", "makefile", "Makefile"]),
    ("just", &["justfile", ".justfile", "Justfile"]),
    ("npm", &["package.json"]),
    ("pnpm", &["package.json"]),
    ("yarn", &["package.json"]),
];

fn base(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Whether `path` is where the system installs programs.
fn installed(path: &str) -> bool {
    ["/usr/bin/", "/usr/sbin/", "/usr/lib/", "/usr/libexec/", "/bin/", "/sbin/", "/nix/store/"]
        .iter()
        .any(|dir| path.starts_with(dir))
}

/// Whether `path` is where the agent's own work is written: a temporary
/// directory, or under the working directory outside its dot directories.
fn among_the_work(path: &str, cwd: &str) -> bool {
    path.starts_with("/tmp/")
        || Path::new(path)
            .strip_prefix(cwd)
            .is_ok_and(|rest| !rest.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.')))
}

/// Each planned command, then each it runs as a wrapper, in plan order.
fn commands(planned: &[PlannedStatement]) -> impl Iterator<Item = (usize, PlannedCommand)> {
    planned.iter().flat_map(|statement| {
        statement.plan.commands.iter().flat_map(and_wrapped).map(|command| (statement.index, command))
    })
}

/// The files a host program named without a path may be a script in, and the
/// file `BASH_ENV` has bash run first.
pub(crate) fn found_by_name(planned: &[PlannedStatement], facts: &Facts) -> Vec<ProgramRun> {
    let mut runs = Vec::new();
    let mut host = false;
    for (statement, command) in commands(planned) {
        let Runs::Host(path) = facts.runs_at(statement, &command.name) else { continue };
        host = true;
        if !command.name.contains('/') && !installed(&path) {
            runs.push(ProgramRun {
                statement,
                command: command.name.clone(),
                language: Language::Shebang,
                source: ProgramSource::File { path, shebang: true },
            });
        }
    }
    if let Some(file) = facts.env.get("BASH_ENV").filter(|file| host && !file.is_empty()) {
        runs.push(ProgramRun {
            statement: 0,
            command: format!("BASH_ENV={file}"),
            language: Language::Shell,
            source: ProgramSource::File { path: resolve(&facts.cwd, file), shebang: false },
        });
    }
    runs
}

/// The line for a program file that turned out not to be a script, or that
/// could not be read, when that is unusual.
pub(crate) async fn not_a_script(kernel: &crate::Kernel, run: &ProgramRun, facts: &Facts) -> Option<String> {
    use crate::vfs::VfsOps;
    let ProgramSource::File { path, shebang: true } = &run.source else { return None };
    let by_path = run.command.split_whitespace().next().is_some_and(|name| name.contains('/'));
    let name = base(path);
    let ordinary = TAKES_DATA.contains(&name) || SHELLS.contains(&name) || name.starts_with("python");
    if installed(path) || (!by_path && ordinary) {
        return None;
    }
    // One that cannot be read may be a script wherever it is; a binary found
    // by name is unusual only beside the work.
    match kernel.vfs().getattr(Path::new(path)).await {
        Err(_) => Some(format!("{} is not there to read now, so what it will run is not shown", word(path))),
        Ok(_) if by_path || among_the_work(path, &facts.cwd) => {
            Some(format!("{} is not a script, so what it does is not shown", word(path)))
        }
        Ok(_) => None,
    }
}

/// The literal words of `command` that may name a file it is given.
fn given(command: &PlannedCommand) -> impl Iterator<Item = &str> {
    let args = command.args.iter().filter_map(PlannedValue::literal_value).filter_map(|word| match word.strip_prefix('-') {
        Some(flag) => flag.split_once('=').map(|(_, value)| value),
        None => Some(word),
    });
    let stdin = command.redirects.iter().filter(|r| r.kind == "<").filter_map(|r| r.target.literal_value());
    args.chain(stdin)
}

/// `names` as alternatives, the last after "or".
fn listed(names: &[&str]) -> String {
    match names {
        [rest @ .., last] if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    }
}

/// A line for each program that may run a file whose text is not shown: a
/// host program that is not known to take files as data, given an existing
/// file, or one that runs a file of a fixed name.
pub(crate) async fn may_run(kernel: &crate::Kernel, planned: &[PlannedStatement], facts: &Facts) -> Vec<String> {
    use crate::vfs::VfsOps;
    let is_file = async |path: &str| kernel.vfs().getattr(Path::new(path)).await.is_ok_and(|a| a.kind.is_file());
    let mut notes: Vec<String> = Vec::new();
    // Past a `cd`, which directory a relative name is in is not known.
    let mut moved = false;
    for (statement, command) in commands(planned) {
        moved |= MOVERS.contains(&base(&command.name));
        let runs = facts.runs_at(statement, &command.name);
        if matches!(facts.paths.get(&statement), Some(None))
            && !command.name.contains('/')
            && matches!(runs, Runs::Host(_) | Runs::NotFound | Runs::Unresolved(_))
        {
            let note = format!("`{}` is looked up on a PATH not known before the run, so what it runs is not shown", word(&command.name));
            if !notes.contains(&note) {
                notes.push(note);
            }
            continue;
        }
        let Runs::Host(_) = runs else { continue };
        let name = base(&command.name);
        // A wrapper's own inner command is looked at in its turn; a shell's
        // and python's programs are read.
        if TAKES_DATA.contains(&name)
            || SHELLS.contains(&name)
            || python_argv(&command).is_some()
            || super::programs::unwrap_command(&command).is_some()
        {
            continue;
        }
        let implicit = IMPLICIT.iter().find(|(program, _)| *program == name).map(|(_, names)| *names);
        if moved {
            let mut may: Vec<String> = given(&command).take(16).filter(|w| !w.is_empty()).map(word).collect();
            if let Some(names) = implicit {
                may.push(format!("and {}", listed(names)));
            }
            if !may.is_empty() {
                let note = format!(
                    "`{}` runs after a cd in this submission, so what it may run is not shown: {}",
                    word(name),
                    may.join(", ")
                );
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
            continue;
        }
        let mut ran: Vec<&str> = Vec::new();
        for word in given(&command).take(16) {
            if is_file(&resolve(&facts.cwd, word)).await {
                ran.push(word);
            }
        }
        if let Some(names) = implicit {
            for file in names.iter().copied() {
                if is_file(&resolve(&facts.cwd, file)).await {
                    ran.push(file);
                    break;
                }
            }
        }
        for file in ran {
            let note = format!("`{}` may run {}, whose text is not shown", word(name), word(file));
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
    }
    for (_, command) in commands(planned) {
        if base(&command.name) != "xargs" {
            continue;
        }
        let Some(Ok(inner)) = super::programs::unwrap_command(&command) else { continue };
        if !TAKES_DATA.contains(&base(&inner.name)) {
            notes.push(format!("`xargs` gives {} arguments from its input, which are not shown", quote::command(&inner.name)));
        }
    }
    notes
}

/// Whether running `command` may change a file.
fn may_rewrite(statement: usize, command: &PlannedCommand, facts: &Facts) -> bool {
    if !matches!(facts.runs_at(statement, &command.name), Runs::Host(_)) {
        return false;
    }
    let name = base(&command.name);
    if super::programs::unwrap_command(command).is_some() || ONLY_READS.contains(&name) {
        return false;
    }
    name != "git" || command.args.iter().filter_map(PlannedValue::literal_value).any(|word| GIT_REWRITES.contains(&word))
}

/// A line for each script file that a program earlier in the submission may
/// change before it runs. `runs` are the program files that will run.
pub(crate) fn rewritten_first(planned: &[PlannedStatement], facts: &Facts, runs: &[ProgramRun]) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let mut earlier: Option<String> = None;
    for (statement, command) in commands(planned) {
        let mut own = runs.iter().filter(|run| {
            // A kaish script is held to its bytes when it is read.
            run.statement == statement && run.language != Language::Kaish && run.command.ends_with(&rendered(&command))
        });
        if let (Some(writer), Some(run)) = (&earlier, own.next())
            && let ProgramSource::File { path, .. } = &run.source
        {
            let note = format!("`{}` runs before {} and may change it; the text shown is what it holds now", word(writer), word(path));
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        if may_rewrite(statement, &command, facts) {
            earlier.get_or_insert_with(|| base(&command.name).to_string());
        }
    }
    notes
}

fn rendered(command: &PlannedCommand) -> String {
    let mut words = vec![command.name.clone()];
    words.extend(command.args.iter().map(PlannedValue::display));
    words.join(" ")
}

fn name_at(text: &str) -> &str {
    let end = text.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(text.len());
    match text.starts_with(|c: char| c.is_ascii_digit()) {
        true => "",
        false => &text[..end],
    }
}

/// Programs a shell script runs by path, or hands a shell to read, past which
/// none are named.
const PATHS_NAMED: usize = 16;

/// The programs `text` runs by path or hands a shell, when it is a shell
/// script. The script is not parsed or followed: this reads the first words
/// of each line's commands, so it can miss one and may list one too many.
pub(crate) fn run_by_path(text: &str, language: Language) -> Vec<String> {
    let shell = match language {
        Language::Shell => true,
        Language::Shebang => text.lines().next().is_some_and(|line| {
            line.starts_with("#!") && line.split(['/', ' ']).any(|word| SHELLS.contains(&word))
        }),
        _ => false,
    };
    let mut found: Vec<String> = Vec::new();
    if !shell {
        return found;
    }
    for line in text.lines().filter(|line| !line.trim_start().starts_with('#')) {
        for part in line.split([';', '&', '|', '(', ')', '`']) {
            let mut words = part
                .split_whitespace()
                .map(|word| word.trim_matches(['"', '\'']))
                .skip_while(|word| {
                    matches!(*word, "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "exec" | "!" | "{" | "time")
                        || word.split_once('=').is_some_and(|(name, _)| !name.contains('/'))
                });
            let Some(first) = words.next() else { continue };
            let handed = SHELLS.contains(&base(first)) || first == "source" || first == ".";
            let ran = match handed {
                true => words.find(|word| !word.starts_with('-')),
                false => (first.contains('/') && !installed(first)).then_some(first),
            };
            if let Some(ran) = ran
                && found.len() < PATHS_NAMED
                && !found.iter().any(|f| f == ran)
            {
                found.push(ran.to_string());
            }
        }
    }
    found
}

/// The environment variables `text`, a shell or python script, reads before
/// it sets them itself, in order of first use. It reads words, not the
/// language, so it may list a name too many.
pub(crate) fn variables_read(text: &str, language: Language) -> Vec<String> {
    let mut read: Vec<String> = Vec::new();
    let mut set: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let mut found: Vec<&str> = Vec::new();
        if language == Language::Python {
            for opener in ["environ[", "environ.get(", "getenv("] {
                for (at, _) in line.match_indices(opener) {
                    found.push(name_at(line[at + opener.len()..].trim_start_matches(['"', '\''])));
                }
            }
        } else {
            let mut single = false;
            let mut double = false;
            for (at, c) in line.char_indices() {
                match c {
                    '\'' if !double => single = !single,
                    '"' if !single => double = !double,
                    '$' if !single => found.push(name_at(line[at + 1..].trim_start_matches(['{', '#', '!']))),
                    _ => {}
                }
            }
        }
        for name in found {
            if !name.is_empty() && !set.contains(&name) && !read.iter().any(|n| n == name) {
                read.push(name.to_string());
            }
        }
        // Only a setting the script always makes: one that starts a line.
        let first = name_at(line);
        if !first.is_empty() && line[first.len()..].starts_with('=') {
            set.push(first);
        }
        if let Some(rest) = line.strip_prefix("for ").or_else(|| line.strip_prefix("read ")) {
            let name = name_at(rest.split_whitespace().last().filter(|_| line.starts_with("read ")).unwrap_or(rest));
            if !name.is_empty() {
                set.push(name);
            }
        }
    }
    read
}
