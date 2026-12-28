//! Parse the current turn's request, and find it in a planned program. Neither
//! authorizes nor settles it.

use clap::{ArgGroup, Parser};
use kaish_types::plan::{PlannedCommand, PlannedValue};
use crate::mcp::servers::turn::DoneStatus;

/// The one `gate.toml` key for this command. It is not a `kj` verb, so the
/// key tables name it here.
pub(crate) const POLICY_KEY: &str = "kj yield";

/// Why the gate refuses a yield that would have to wait.
pub(crate) const NOT_ALLOWED: &str = "kj yield does not wait for approval, so nothing was run and no ask was opened. \
     Run it alone, with literal arguments and no redirect. An `ask` or `deny` key for `kj yield` in gate.toml also stops it.";

/// Whether `cmd` calls `kj yield`, however its arguments are written. A word
/// passed to another command or `kj` verb is data, not a call.
pub(crate) fn is_yield(cmd: &PlannedCommand) -> bool {
    cmd.name == "kj"
        && cmd.args.iter().map(PlannedValue::literal_value).find(|arg| !matches!(arg, Some("--confirm" | "--json")))
            == Some(Some("yield"))
}

/// Whether any command of a planned program, nested ones included, calls
/// `kj yield`.
pub(crate) fn in_program(statements: &[kaish_kernel::PlannedStatement]) -> bool {
    statements.iter().flat_map(|statement| &statement.plan.commands).any(is_yield)
}

/// [`in_program`] for source text. Source that does not parse calls nothing.
pub(crate) fn in_source(source: &str) -> bool {
    kaish_kernel::plan_program(source).is_ok_and(|statements| in_program(&statements))
}

/// The arguments after `kj yield` when the call has no redirect, background
/// flag, heredoc, root flag or argument that expands at run time.
fn literal_args(cmd: &PlannedCommand) -> Option<Vec<String>> {
    if !cmd.args.iter().all(|arg| arg.literal_value().is_some()) { return None; }
    let args = super::readonly::resolved_kj_args(cmd)?;
    let (verb, tail) = args.split_first()?;
    (verb == "yield").then(|| tail.to_vec())
}

/// Whether a policy allow may cover this call: its arguments are known before
/// it runs, and they parse or ask for help.
pub(crate) fn allow_may_cover(cmd: &PlannedCommand) -> bool {
    literal_args(cmd).is_some_and(|args| match parse(&args) {
        Ok(_) => true,
        Err(error) => error.kind() == clap::error::ErrorKind::DisplayHelp,
    })
}

/// The arguments of a program that is one literal `kj yield` and nothing else.
/// A plan alone can flatten compound syntax. Require the original command
/// node too, and never interpret expansion or the output of another call.
pub(crate) fn standalone_yield(source: &str) -> Option<Vec<String>> {
    let argv = standalone_kj(source)?;
    let (verb, tail) = argv.split_first()?;
    (verb == "yield").then(|| tail.to_vec())
}

pub(crate) fn standalone_kj(source: &str) -> Option<Vec<String>> {
    let program = kaish_kernel::parser::parse(source).ok()?;
    let [kaish_kernel::ast::Stmt::Command(command)] = program.statements.as_slice() else { return None };
    if command.name != "kj" { return None; }
    let plans = kaish_kernel::plan_program(source).ok()?;
    let [statement] = plans.as_slice() else { return None };
    if !statement.plan.free_variables.is_empty() || !statement.plan.bound_variables.is_empty() { return None; }
    let [cmd] = statement.plan.commands.as_slice() else { return None };
    if !cmd.args.iter().all(|arg| arg.literal_value().is_some()) { return None; }
    super::readonly::resolved_kj_args(cmd)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum YieldIntent {
    Inert { reason: String },
    Wake { since: String, expires_ms: i64 },
    PreparedWake(crate::runtime::selection_wake::Interest),
    Report { status: DoneStatus, feedback: String },
}

#[derive(Debug, Parser)]
#[command(
    name = "yield",
    no_binary_name = true,
    about = "End this model turn. Run kj yield alone in a foreground shell call.",
    after_help = "Choose one mode. Inert keeps responsibility without scheduling a wake. Inert and successful reports (including done) end automatic resumes for this context's current continuation chain, including work started by earlier turns in that chain. Do not go inert if you rely on another automatic wake in the same chain. Jobs still run and receipts remain available. Explicit input can start a new turn. Reports require builtin.turn:done and follow its usual delivery rules. Wake-on requires the effective drive capability and a standing allow for kj drive --if-idle. It does not extend the current continuation. No mode waits for approval.\n\nExamples:\n  kj yield --inert --reason 'Waiting for authorization'\n  kj yield --done --feedback 'Verified the change; all checks passed.'\n  kj yield --wake-on '@replies' --since '<cursor>' --expires 5m",
    group(ArgGroup::new("mode").args(["inert", "done", "blocked", "gave_up", "refused", "wake_on"]).required(true).multiple(false))
)]
pub(crate) struct YieldArgs {
    /// Keep the assignment without reporting completion. Explicit input still works.
    #[arg(long, requires = "reason", conflicts_with = "feedback")]
    inert: bool,
    /// Why you are stopping without handing back the assignment.
    #[arg(long, requires = "inert", value_parser = nonempty)]
    reason: Option<String>,
    /// Report the objective met and verified.
    #[arg(long, requires = "feedback")]
    done: bool,
    /// Report missing authority, input or an external dependency.
    #[arg(long, requires = "feedback")]
    blocked: bool,
    /// Report that you tried but could not complete the assignment.
    #[arg(long, requires = "feedback")]
    gave_up: bool,
    /// Report that the assignment is unsafe or too ambiguous to act on.
    #[arg(long, requires = "feedback")]
    refused: bool,
    /// Outcome, checks and gaps, or what you tried and what is needed next.
    #[arg(long, value_parser = nonempty)]
    feedback: Option<String>,
    /// End this turn and request one wake on a delivered assignment reply. Requires self-drive authority.
    #[arg(long, requires_all = ["since", "expires"], conflicts_with_all = ["feedback", "reason"], value_parser = ["@replies"])]
    wake_on: Option<String>,
    /// Cursor from `kj wait --on '@replies' --timeout 0` in this context.
    #[arg(long, requires = "wake_on", value_parser = nonempty)]
    since: Option<String>,
    /// Wake lifetime, from 1s to 24h (e.g. 5m). The current continuation can end it sooner.
    #[arg(long, requires = "wake_on", value_parser = expiry_ms)]
    expires: Option<i64>,
}

fn expiry_ms(text: &str) -> Result<i64, String> {
    let (n, multiplier) = match text.as_bytes().last() {
        Some(b's') => (&text[..text.len() - 1], 1_000),
        Some(b'm') => (&text[..text.len() - 1], 60_000),
        Some(b'h') => (&text[..text.len() - 1], 3_600_000),
        _ => (text, 1_000),
    };
    n.parse::<i64>().ok().and_then(|n| n.checked_mul(multiplier))
        .filter(|ms| (1_000..=86_400_000).contains(ms))
        .ok_or_else(|| "use a whole number of seconds, minutes or hours from 1s to 24h".into())
}

fn nonempty(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || text.contains('\0') {
        return Err("provide nonblank text without NUL characters".into());
    }
    Ok(text.to_owned())
}

/// Pass only arguments after `kj yield`. Render `DisplayHelp` as help, never an intent.
pub(crate) fn parse(argv: &[String]) -> Result<YieldIntent, clap::Error> {
    let args = super::try_parse_cached::<YieldArgs, _, _>(argv)?;
    if args.wake_on.is_some() {
        return Ok(YieldIntent::Wake { since: args.since.expect("clap requires since"),
            expires_ms: args.expires.expect("clap requires expiry") });
    }
    let report = |status, feedback| Ok(YieldIntent::Report { status, feedback });
    match (args.inert, args.done, args.blocked, args.gave_up, args.refused, args.reason, args.feedback) {
        (true, false, false, false, false, Some(reason), None) => Ok(YieldIntent::Inert { reason }),
        (false, true, false, false, false, None, Some(text)) => report(DoneStatus::Done, text),
        (false, false, true, false, false, None, Some(text)) => report(DoneStatus::Blocked, text),
        (false, false, false, true, false, None, Some(text)) => report(DoneStatus::GaveUp, text),
        (false, false, false, false, true, None, Some(text)) => report(DoneStatus::Refused, text),
        _ => Err(clap::Error::raw(clap::error::ErrorKind::ArgumentConflict,
            "choose --inert with --reason or one report status with --feedback")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(args: &[&str]) -> Result<YieldIntent, clap::Error> {
        parse(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn inert_keeps_a_reason_but_does_not_report() {
        assert_eq!(intent(&["--reason", "  waiting for review  ", "--inert"]).unwrap(),
            YieldIntent::Inert { reason: "waiting for review".into() });
    }

    #[test]
    fn report_uses_the_done_status_and_trims_only_the_edges() {
        for (flag, name) in [("--done", "done"), ("--blocked", "blocked"),
            ("--gave-up", "gave_up"), ("--refused", "refused")] {
            let YieldIntent::Report { status, feedback } = intent(&[flag, "--feedback", "  first\nsecond  "]).unwrap()
                else { panic!("expected a report for {flag}") };
            assert_eq!(status.as_str(), name);
            assert_eq!(feedback, "first\nsecond");
        }
    }

    #[test]
    fn malformed_mixed_and_unsupported_requests_produce_no_intent() {
        for args in [
            &[][..], &["--inert"], &["--reason", "why"], &["--inert", "--reason", " \t"],
            &["--done"], &["--done", "--feedback"], &["--feedback", "x"],
            &["--blocked", "--feedback="], &["--done", "--feedback", "\n\u{2003}"],
            &["--done", "--feedback", "a\0b"], &["--gave_up", "--feedback", "x"],
            &["--done", "--blocked", "--feedback", "x"], &["--done", "--done", "--feedback", "x"],
            &["--inert", "--reason", "x", "--done", "--feedback", "y"],
            &["--inert", "--reason", "x", "--feedback", "y"],
            &["--refused", "--feedback", "x", "--reason", "y"],
            &["--done", "--feedback", "x", "--feedback", "y"],
            &["--inert", "--reason", "x", "extra"], &["--operation", "op"],
            &["--from", "worker"], &["--topic", "board", "--after", "2"],
            &["--inert", "--reason", "x", "--timeout", "60"],
            &["--done", "--feedback", "x", "--next", "later"],
            &["--inert", "--reason", "x", "--context", "other"],
        ] {
            assert!(intent(args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn reply_wake_requires_a_cursor_and_bounded_expiry() {
        assert_eq!(intent(&["--wake-on", "@replies", "--since", "token", "--expires", "5m"]).unwrap(),
            YieldIntent::Wake { since: "token".into(), expires_ms: 300_000 });
        for args in [
            &["--wake-on", "@replies", "--expires", "5m"][..],
            &["--wake-on", "@replies", "--since", "token"],
            &["--wake-on", "@actors", "--since", "token", "--expires", "5m"],
            &["--wake-on", "@replies", "--since", "token", "--expires", "0"],
            &["--wake-on", "@replies", "--since", "token", "--expires", "25h"],
            &["--wake-on", "@replies", "--since", "token", "--expires", "5m", "--reason", "wait"],
            &["--wake-on", "@replies", "--since", "token", "--expires", "5m", "--inert", "--reason", "wait"],
        ] {
            assert!(intent(args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn a_yield_is_found_wherever_it_runs_but_not_where_it_is_data() {
        for source in ["kj yield --inert --reason wait", "kj --json yield --done --feedback x", "kj --confirm yield",
            "kj yield --done --feedback x | cat", "kj yield --done --feedback x > /tmp/out", "kj yield --inert --reason wait &",
            "echo $(kj yield --done --feedback x)", "if true; then kj yield --inert --reason wait; fi",
            "kj yield --inert --reason $reason", "echo ready; kj yield --inert --reason wait", "kj 'yield' --help"] {
            assert!(in_source(source), "missed {source}");
        }
        for source in ["echo 'kj yield --done'", "echo kj yield", "kj ping yield", "kj block list --grep yield",
            "grep yield notes.txt", "echo 'unclosed"] {
            assert!(!in_source(source), "matched {source}");
        }
    }

    #[test]
    fn only_a_literal_bare_call_stands_alone() {
        assert_eq!(standalone_yield("kj yield --inert --reason 'a b'").unwrap(), ["--inert", "--reason", "a b"]);
        for source in ["kj --json yield --inert --reason wait", "kj yield --inert --reason $?", "kj yield --inert --reason $((1 + 2))",
            "kj yield --inert --reason *.md", "WHY=x kj yield --inert --reason wait", "kj yield --inert --reason wait 2>&1"] {
            assert!(in_source(source), "{source}");
            assert_eq!(standalone_yield(source), None, "{source}");
        }
    }

    #[test]
    fn help_describes_only_supported_modes_without_staging() {
        let error = intent(&["--help"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = error.to_string();
        for flag in ["--inert", "--reason", "--done", "--blocked", "--gave-up", "--refused", "--feedback", "--wake-on", "--since", "--expires"] {
            assert!(text.contains(flag), "{text}");
        }
        for flag in ["--operation", "--from", "--topic", "--timeout", "--pace", "--next"] {
            assert!(!text.lines().any(|line| line.trim_start().starts_with(flag)), "{text}");
        }
    }
}
