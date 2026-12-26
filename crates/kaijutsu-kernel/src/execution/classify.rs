//! AST-based program classification for contexts bound to a remote `kaijutsu-kaishd`.
//!
//! Uses `kaish_kernel::plan_program` (which walks every nested construct including
//! `$(...)` command substitutions) to separate:
//! - standalone kernel-native `kj` programs (dispatched directly through `KjDispatcher`
//!   without mounting host files, refusing redirects/heredocs/`--out` flags),
//! - whole workspace programs (routed remotely via `run_kaish`),
//! - mixed or unsafe programs (rejected before any side effects with a split hint).

use kaish_types::plan::{PlannedCommand, PlannedValue};

/// Where a shell program on a bound execution context must run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramTarget {
    /// One or more standalone literal `kj` calls, each represented as argv after `"kj"`.
    KernelKj(Vec<Vec<String>>),
    /// A whole remote workspace program (zero `kj` commands anywhere in the AST).
    Workspace,
    /// Refused before effects (syntax error, mixed `kj` + workspace, or unsafe `kj` form).
    Refused(String),
}

/// Classify `source` for a context bound to a remote execution provider.
pub fn classify_bound_program(source: &str) -> ProgramTarget {
    let statements = match kaish_kernel::plan_program(source) {
        Ok(stmts) => stmts,
        Err(errors) => {
            let msg = errors
                .iter()
                .map(|e| e.format(source))
                .collect::<Vec<_>>()
                .join("\n");
            return ProgramTarget::Refused(format!(
                "shell syntax error (nothing was run):\n{msg}"
            ));
        }
    };

    classify_planned(&statements)
}

/// Classify already-parsed `PlannedStatement`s for a bound execution context.
pub fn classify_planned(statements: &[kaish_kernel::PlannedStatement]) -> ProgramTarget {
    let all_cmds: Vec<&PlannedCommand> = statements
        .iter()
        .flat_map(|s| s.plan.commands.iter())
        .collect();

    let has_kj = all_cmds.iter().any(|c| c.name == "kj");
    let has_non_kj = all_cmds.iter().any(|c| c.name != "kj");

    if has_kj && has_non_kj {
        return ProgramTarget::Refused(
            "cannot mix kernel `kj` and remote workspace commands in one shell call \
             (including pipes and `$(...)` substitutions); split them into separate shell calls"
                .into(),
        );
    }

    if !has_kj {
        // Pure workspace program (including commandless variable setup or comments).
        return ProgramTarget::Workspace;
    }

    // Pure `kj` program: every statement must be a single standalone literal `kj` call
    // with no redirects, heredocs, background flags, dynamic substitutions, or host-path flags.
    let mut argvs = Vec::with_capacity(statements.len());
    for stmt in statements {
        if stmt.plan.commands.len() != 1 {
            return ProgramTarget::Refused(
                "run each `kj` command as a standalone call on a bound execution context \
                 (no pipelines, assignments, or control flow around `kj`)"
                    .into(),
            );
        }
        let cmd = &stmt.plan.commands[0];
        if !cmd.redirects.is_empty() {
            return ProgramTarget::Refused(
                "redirects on `kj` are refused on a bound context so nothing writes to the kernel host"
                    .into(),
            );
        }
        if !cmd.heredocs.is_empty() {
            return ProgramTarget::Refused(
                "heredocs on `kj` are refused on a bound context".into(),
            );
        }
        if cmd.background {
            return ProgramTarget::Refused(
                "background `kj` commands are refused on a bound context".into(),
            );
        }
        if !cmd.args.iter().all(|a| a.literal_value().is_some()) {
            return ProgramTarget::Refused(
                "dynamic arguments or substitutions on `kj` are refused on a bound context; \
                 pass literal values"
                    .into(),
            );
        }
        let Some(argv) = extract_literal_kj_args(cmd) else {
            return ProgramTarget::Refused(
                "unsupported `kj` invocation on a bound context".into(),
            );
        };
        if let Some(reason) = host_path_kj_refusal(&argv) {
            return ProgramTarget::Refused(reason);
        }
        argvs.push(argv);
    }

    ProgramTarget::KernelKj(argvs)
}

fn extract_literal_kj_args(cmd: &PlannedCommand) -> Option<Vec<String>> {
    if cmd.name != "kj" {
        return None;
    }
    let mut out = Vec::with_capacity(cmd.args.len());
    for arg in &cmd.args {
        match arg {
            PlannedValue::Literal { value, .. } => out.push(value.clone()),
            PlannedValue::Plain(s) => out.push(s.clone()),
            _ => return None,
        }
    }
    Some(out)
}

/// Refuse `kj` flags or subcommands that read from or write to host filesystem paths
/// on the kernel machine when called from a remotely bound context.
fn host_path_kj_refusal(argv: &[String]) -> Option<String> {
    for arg in argv {
        if arg == "--out" || arg.starts_with("--out=") || arg == "-o" {
            return Some(
                "host-path output flags (`--out` / `-o`) on `kj` are refused on a bound context \
                 so nothing writes to the kernel host"
                    .into(),
            );
        }
    }
    // `kj stage file <path>` reads a host path on the kernel.
    let mut non_flag = argv.iter().filter(|a| !a.starts_with('-'));
    if non_flag.next().map(String::as_str) == Some("stage")
        && non_flag.next().map(String::as_str) == Some("file")
    {
        return Some(
            "`kj stage file` reads kernel-host paths and is refused on a bound context".into(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_standalone_kj_workspace_and_mixed_programs() {
        assert_eq!(
            classify_bound_program("kj context info ."),
            ProgramTarget::KernelKj(vec![vec![
                "context".into(),
                "info".into(),
                ".".into()
            ]])
        );
        assert_eq!(
            classify_bound_program("grep -rn 'fn main' src/ | head -n 20"),
            ProgramTarget::Workspace
        );
        assert_eq!(
            classify_bound_program("X=src; find \"$X\" -name '*.rs'"),
            ProgramTarget::Workspace
        );
        assert_eq!(
            classify_bound_program("git info && pwd"),
            ProgramTarget::Workspace
        );

        // Mixed programs — including pipes and nested substitutions — fail closed.
        for mixed in [
            "pwd; kj context list",
            "kj context info . | cat",
            "kj context info $(cat .kaishd-sentinel)",
            "echo $(kj context info .)",
        ] {
            assert!(
                matches!(classify_bound_program(mixed), ProgramTarget::Refused(_)),
                "mixed program must be refused: {mixed}"
            );
        }

        // Kernel-host write barriers on `kj`.
        for unsafe_kj in [
            "kj context info . > /tmp/pwn",
            "kj block cat 'abc#1' --out /tmp/pwn",
            "kj cas get 'deadbeef' --out=/tmp/pwn",
            "kj stage file /etc/passwd",
            "kj context info \"$CTX\"",
        ] {
            assert!(
                matches!(classify_bound_program(unsafe_kj), ProgramTarget::Refused(_)),
                "unsafe kj must be refused: {unsafe_kj}"
            );
        }
    }
}
