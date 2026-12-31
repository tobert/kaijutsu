//! Classify visible commit calls before they can reach ordinary bound execution.
//! This is not a sandbox for scripts, aliases, or other Git operations.

use kaish_types::plan::{PlannedCommand, PlannedValue};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommitPlan {
    pub(crate) dirs: Vec<String>,
    pub(crate) messages: Vec<String>,
}

const FORM: &str = "nothing was run: use a standalone foreground `git [-C <dir>] commit -m <message>` with literal arguments and no redirects";
const NO_VERIFY: &str = "nothing was run: git commit --no-verify (-n) skips repository hooks; remove that option";

/// Find a commit in kaish's plan (including nested commands), but accept it
/// only when the original statement kind is a bare command.
pub(crate) fn plan_commit(source: &str) -> Result<Option<CommitPlan>, String> {
    let statements = kaish_kernel::plan_program(source)
        .map_err(|_| "nothing was run: shell syntax error".to_string())?;
    planned_commit(&statements)
}

/// The unbound hook uses the same recognition rules as the bound gate. It
/// learns a category, never the provider's evidence or the review itself.
pub(crate) fn hook_class(statements: &[kaish_kernel::PlannedStatement]) -> &'static str {
    match planned_commit(statements) {
        Ok(None) => "other",
        Err(reason) if reason == NO_VERIFY => "no_verify",
        _ => "commit",
    }
}

pub(crate) fn planned_commit(statements: &[kaish_kernel::PlannedStatement]) -> Result<Option<CommitPlan>, String> {
    let mut found = false;
    for cmd in statements.iter().flat_map(|stmt| &stmt.plan.commands) {
        if detects_commit(cmd)? {
            found = true;
        }
    }
    if !found {
        return Ok(None);
    }

    let [stmt] = statements else { return Err(FORM.into()) };
    let plan = &stmt.plan;
    let [cmd] = plan.commands.as_slice() else { return Err(FORM.into()) };
    if plan.statement_kind != "command" || cmd.name != "git" || cmd.background
        || !plan.free_variables.is_empty() || !plan.bound_variables.is_empty()
        || !cmd.redirects.is_empty() || !cmd.heredocs.is_empty()
    {
        return Err(FORM.into());
    }
    let argv = cmd.args.iter().map(PlannedValue::literal_value).collect::<Option<Vec<_>>>()
        .ok_or_else(|| FORM.to_string())?;
    if argv.iter().any(|word| word.contains('\0')) {
        return Err(FORM.into());
    }
    let mut args = argv.as_slice();
    let mut dirs = Vec::new();
    while let ["-C", dir, rest @ ..] = args {
        dirs.push((*dir).to_string());
        args = rest;
    }
    let ["commit", options @ ..] = args else { return Err(FORM.into()) };
    let mut args = options;
    let mut messages = Vec::new();
    while !args.is_empty() {
        match args {
            ["-m" | "--message", message, rest @ ..] => {
                messages.push((*message).to_string());
                args = rest;
            }
            [word, rest @ ..] if word.starts_with("--message=") => {
                messages.push(word["--message=".len()..].to_string());
                args = rest;
            }
            _ => return Err(FORM.into()),
        }
    }
    if messages.is_empty() {
        return Err(FORM.into());
    }
    Ok(Some(CommitPlan { dirs, messages }))
}

fn detects_commit(cmd: &PlannedCommand) -> Result<bool, String> {
    use crate::council::programs::unwrap_command;

    let mut inner = unwrap_command(cmd).and_then(Result::ok);
    while let Some(wrapper) = inner.as_ref() {
        let Some(Ok(next)) = unwrap_command(wrapper) else { break };
        inner = Some(next);
    }
    let cmd = inner.as_ref().unwrap_or(cmd);
    let mut name = basename(&cmd.name);
    let mut args = cmd.args.as_slice();
    // Bound kaishd disables in-place exec. Still recognize what this form asks
    // to run so it cannot be mistaken for an eligible guarded commit.
    if name == "exec" {
        if args.first().and_then(PlannedValue::literal_value) == Some("--") {
            args = &args[1..];
        }
        let Some((program, rest)) = args.split_first() else { return Ok(false) };
        name = program.literal_value().map(basename).unwrap_or_default();
        args = rest;
    }
    if name != "git" {
        return Ok(false);
    }
    let Some(options) = commit_options(args)? else { return Ok(false) };
    if has_no_verify(options) {
        return Err(NO_VERIFY.into());
    }
    Ok(true)
}

fn basename(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Find Git's subcommand position, without treating global option values or
/// operands of another subcommand as commands. Skipping a flag here does not
/// mean the guarded form accepts it.
fn commit_options(mut args: &[PlannedValue]) -> Result<Option<&[PlannedValue]>, String> {
    const GLOBAL_VALUES: &[&str] = &["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source"];
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        match arg.literal_value() {
            Some("commit") => return Ok(Some(rest)),
            Some("--version" | "-v" | "--help" | "-h" | "--exec-path" | "--html-path" | "--man-path" | "--info-path") => return Ok(None),
            Some(word) if GLOBAL_VALUES.contains(&word) => {
                let Some((_, rest)) = rest.split_first() else { return Ok(None) };
                args = rest;
            }
            Some(word) if word.starts_with("--list-cmds=") => return Ok(None),
            Some(word) if word.starts_with('-') => {}
            Some(_) => return Ok(None),
            // An attached long option's name is fixed by kaish syntax even
            // when its value is dynamic. Its text is not interpreted as argv.
            None if arg.display().starts_with("--") && arg.display().contains('=') => {}
            None => return Err("nothing was run: pass the Git subcommand literally".into()),
        }
    }
    Ok(None)
}

fn has_no_verify(args: &[PlannedValue]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.literal_value() {
            Some("--") => break,
            Some("--no-verify") => return true,
            Some("--message" | "--file" | "--author" | "--date" | "--cleanup" | "--fixup" | "--squash"
                | "--reuse-message" | "--reedit-message" | "--template" | "--trailer" | "--pathspec-from-file") => {
                args.next();
            }
            Some(word) if word.starts_with('-') && !word.starts_with("--") => {
                let mut flags = word[1..].chars();
                while let Some(flag) = flags.next() {
                    match flag {
                        'n' => return true,
                        'm' | 'F' | 'C' | 'c' | 't' => {
                            if flags.as_str().is_empty() {
                                args.next();
                            }
                            break;
                        }
                        'S' | 'u' => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_a_bare_commit() {
        let plan = plan_commit("git commit -m 'Record staged notes'").unwrap().expect("expected a commit plan");
        assert!(plan.dirs.is_empty());
        assert_eq!(plan.messages, ["Record staged notes"]);
    }

    #[test]
    fn preserves_directory_order_and_literal_message_paragraphs() {
        let source = r#"git -C '/work/team files' -C 'notes/../repo' commit -m "Record player's notes" --message 'Checked "staged notes" at /work/repo.

🦖 ╰(°▽°)╯ 会術 · reviewer + actor
Co-Authored-By: Example Reviewer <reviewer@example.com>' --message='Keep $HOME and $(echo text) literal'"#;
        let plan = plan_commit(source).unwrap().expect("expected a commit plan");
        assert_eq!(plan.dirs, ["/work/team files", "notes/../repo"]);
        assert_eq!(plan.messages, [
            "Record player's notes",
            "Checked \"staged notes\" at /work/repo.\n\n🦖 ╰(°▽°)╯ 会術 · reviewer + actor\nCo-Authored-By: Example Reviewer <reviewer@example.com>",
            "Keep $HOME and $(echo text) literal",
        ]);
    }

    #[test]
    fn names_no_verify_but_does_not_treat_message_text_as_a_flag() {
        for source in [
            "git commit --no-verify -m 'notes'",
            "git commit -m 'notes' -n",
            "git commit -anm 'notes'",
        ] {
            let error = plan_commit(source).unwrap_err();
            assert!(error.contains("--no-verify"), "{source}: {error}");
        }
        let plan = plan_commit("git commit -m '--no-verify'").unwrap().expect("expected a commit plan");
        assert_eq!(plan.messages, ["--no-verify"]);
    }

    #[test]
    fn refuses_other_commit_arguments() {
        for source in [
            "git commit",
            "git commit -m",
            "git commit -a -m 'notes'",
            "git commit --all -m 'notes'",
            "git commit -am 'notes'",
            "git commit -m 'notes' notes.txt",
            "git commit -m 'notes' -- notes.txt",
            "git commit -F -",
            "git commit --file=/work/message.txt",
            "git commit -m 'notes' --edit",
            "git commit --amend --no-edit",
            "git commit -m 'notes' --author 'Example Author <author@example.com>'",
            "git -c core.hooksPath=/work/hooks commit -m 'notes'",
            "git --config-env='core.hooksPath=HOOK_PATH' commit -m 'notes'",
            "git --git-dir /work/repo/.git --work-tree=/work/repo commit -m 'notes'",
            // Quote the whole attached option; kaish can tokenize an unquoted
            // short flag followed immediately by a path as separate arguments.
            "git '-C/work/repo' commit -m 'notes'",
            "git --no-pager commit -m 'notes'",
        ] {
            assert!(plan_commit(source).is_err(), "did not refuse: {source}");
        }
    }

    #[test]
    fn refuses_commit_outside_a_literal_standalone_foreground_call() {
        for source in [
            "/work/bin/git commit -m 'notes'",
            "env GIT_INDEX_FILE=/work/index git commit -m 'notes'",
            "timeout 3 env git commit -m 'notes'",
            "GIT_INDEX_FILE=/work/index git commit -m 'notes'",
            "git -C \"$REPO\" commit -m 'notes'",
            "git commit -m \"$MESSAGE\"",
            "git commit -m $?",
            "git commit -m *.txt",
            "git commit -m \"$(cat /work/message.txt)\"",
            "git commit -m 'notes' < /work/input",
            "git commit -m 'notes' > /work/output",
            "git commit -m 'notes' 2>&1",
            "git commit -m 'notes' <<'MESSAGE'\nnotes\nMESSAGE\n",
            "git commit -m 'notes' &",
            "git status; git commit -m 'notes'",
            "git add notes.txt && git commit -m 'notes'",
            "git commit -m 'notes' | cat",
            "if true; then git commit -m 'notes'; fi",
            "echo $(git commit -m 'notes')",
        ] {
            assert!(plan_commit(source).is_err(), "did not refuse: {source}");
        }
    }

    #[test]
    fn refuses_wrapped_commit_after_timeout_option_terminator() {
        assert_eq!(plan_commit("timeout -- '3' git status"), Ok(None));
        let source = "timeout -- '3' git commit -m 'notes'";
        assert_eq!(plan_commit(source), Err(FORM.into()), "{source}");
    }

    #[test]
    fn refuses_wrapped_commit_after_separate_long_option_values() {
        for wrapper in [
            "timeout --signal 'TERM' '3'",
            "timeout --kill-after '1' '3'",
            "env --chdir '/work/repo'",
            "env --unset 'EXAMPLE_FLAG'",
            "stdbuf --output 'L'",
        ] {
            let source = format!("{wrapper} git commit -m 'notes'");
            assert_eq!(plan_commit(&source), Err(FORM.into()), "{source}");
        }
    }

    #[test]
    fn leaves_wrapped_reads_with_separate_long_option_values_alone() {
        for source in [
            "timeout --signal 'TERM' '3' git log --grep 'commit'",
            "timeout --kill-after '1' '3' git status",
            "env --chdir '/work/repo' git diff -- 'commit'",
            "env --unset 'EXAMPLE_FLAG' git status",
            "stdbuf --output 'L' git log --grep 'commit'",
        ] {
            assert_eq!(plan_commit(source), Ok(None), "{source}");
        }
    }

    #[test]
    fn leaves_other_workspace_commands_alone() {
        for source in [
            "echo 'git commit --no-verify'",
            "echo git commit",
            "echo '$(git commit -m notes)'",
            "env echo git commit",
            "git add -- commit",
            "git log --grep commit",
            "git diff -- commit",
            "git worktree add /work/commit commit",
            "git status --short",
            "git --version",
            "git merge -m commit notes",
            "git -C commit status",
            "git --git-dir /work/repo/.git log --grep=commit",
            "git -c example.label=commit status",
            "git -C \"$REPO\" status",
            "git status && git diff -- commit",
        ] {
            assert_eq!(plan_commit(source), Ok(None), "matched: {source}");
        }
    }
}
