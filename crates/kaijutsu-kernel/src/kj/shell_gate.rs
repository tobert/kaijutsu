//! Builds a [`crate::kj::gate::GateSpec`] for the `shell_write` gate from kaish source text.
//!
//! Gates are all-or-nothing per submission via `plan_program(source)`. This only sees
//! top-level kaish syntax (not opaque interpreter payloads like `python3 -c`, separate
//! `stdin`, or scripts written and executed later).
//!
//! `Plan::rendered` carries heredoc bodies verbatim. For unquoted heredocs (`literal == false`),
//! [`render_for_review`] appends the free-variable names rather than expanding against current
//! scope, which could go stale before approval runs.

use approval_ledger::types::{Origin, VarBinding};

use super::gate::{GateSpec, GatedStatement};

/// Ledger identity for the writable `shell` tool.
const INSTANCE: &str = "builtin.shell";
const TOOL: &str = "shell";

#[derive(Debug)]
pub(crate) enum ShellGateBuildError {
    /// Source failed to parse in kaish (and could not run anyway).
    Parse(String),
}

impl std::fmt::Display for ShellGateBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(msg) => write!(f, "{msg}"),
        }
    }
}

/// Build the gate ask for one `shell_write` submission.
#[cfg(test)]
pub(crate) fn build_shell_gate_spec(source: &str) -> Result<GateSpec, ShellGateBuildError> {
    build_shell_gate_spec_with_stdin(source, None)
}

/// Build a shell gate spec and retain the separate stdin payload the command
/// will receive if the approval executes it.
pub(crate) fn build_shell_gate_spec_with_stdin(
    source: &str,
    exec_stdin: Option<String>,
) -> Result<GateSpec, ShellGateBuildError> {
    let planned = kaish_kernel::plan_program(source).map_err(|errors| {
        let msg = errors
            .iter()
            .map(|e| e.format(source))
            .collect::<Vec<_>>()
            .join("\n");
        ShellGateBuildError::Parse(format!(
            "shell: source does not parse, so it cannot be gated (and could not run \
             either):\n{msg}"
        ))
    })?;

    let statements: Vec<GatedStatement> = planned
        .iter()
        .map(|ps| GatedStatement {
            rendered: render_for_review(ps),
            statement_kind: ps.plan.statement_kind.clone(),
            vars: ps
                .plan
                .free_variables
                .iter()
                .cloned()
                .map(|v| (v, VarBinding::Free))
                .chain(
                    ps.plan
                        .bound_variables
                        .iter()
                        .cloned()
                        .map(|v| (v, VarBinding::Bound)),
                )
                .collect(),
            source_index: Some(ps.index),
        })
        .collect();

    let label = source.trim().to_string();
    let preview: String = source.chars().take(200).collect();
    let truncated = source.chars().count() > 200;
    let mut description = format!(
        "shell: {} statement(s) — {preview}{}",
        statements.len(),
        if truncated { "…" } else { "" }
    );
    if let Some(stdin) = &exec_stdin {
        description.push_str("\n\nstdin captured for execution:\n");
        description.push_str(stdin);
    }

    Ok(GateSpec {
        publishes_pair: false, tool_call: None, origin: Origin::ShellGate,
        instance: INSTANCE.into(),
        tool: TOOL.into(),
        hook_id: None,
        description,
        authorized_label: label,
        exec_source: Some(source.trim().to_string()),
        exec_stdin,
        statements,
        // Carried so `gate::build_ask` can snapshot free-variable values without re-parsing.
        planned,
    })
}

/// Render a planned statement for review, appending a note for unquoted heredocs.
fn render_for_review(ps: &kaish_kernel::PlannedStatement) -> String {
    let mut out = ps.plan.rendered.clone();
    let mut notes = Vec::new();
    for cmd in &ps.plan.commands {
        for hd in &cmd.heredocs {
            if hd.literal {
                continue;
            }
            let vars = if hd.free_variables.is_empty() {
                "(none by name, but the delimiter is still unquoted, so kaish still runs \
                 substitution before the command reads it)"
                    .to_string()
            } else {
                hd.free_variables.join(", ")
            };
            notes.push(format!(
                "NOTE: the heredoc <<{} on `{}` has an UNQUOTED delimiter. The body shown above \
                 is exactly what was submitted, NOT what the command will read — kaish \
                 substitutes these variables first: {vars}.",
                hd.delimiter, cmd.name
            ));
        }
    }
    if !notes.is_empty() {
        out.push_str("\n\n");
        out.push_str(&notes.join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_statement_submission_builds_one_gated_statement() {
        let spec = build_shell_gate_spec("rm -rf build/").unwrap();
        assert_eq!(spec.statements.len(), 1);
        assert_eq!(spec.statements[0].rendered, "rm -rf build/");
        assert_eq!(spec.statements[0].source_index, Some(0));
        assert_eq!(spec.origin, Origin::ShellGate);
        assert_eq!(spec.tool, TOOL);
        assert_eq!(spec.authorized_label, "rm -rf build/");
    }

    #[test]
    fn separate_stdin_is_captured_for_review_and_execution() {
        let spec = build_shell_gate_spec_with_stdin("cat", Some("review this exact input\n".into())).unwrap();
        assert_eq!(spec.exec_stdin.as_deref(), Some("review this exact input\n"));
        assert!(spec.description.contains("stdin captured for execution:"));
        assert!(spec.description.contains("review this exact input"));
    }

    #[test]
    fn unparseable_source_refuses_before_anything_is_built() {
        let err = build_shell_gate_spec("echo 'unclosed").unwrap_err();
        assert!(matches!(err, ShellGateBuildError::Parse(_)));
    }
    #[test]
    fn source_index_follows_kaish_published_index_across_a_leading_comment() {
        let source = "# a comment\nls\nrm -rf foo\n";
        let spec = build_shell_gate_spec(source).unwrap();
        assert_eq!(spec.statements.len(), 2, "the comment itself plans nothing");

        assert_eq!(spec.statements[0].rendered, "ls");
        assert_eq!(spec.statements[0].source_index, Some(0));
        assert_eq!(spec.statements[1].rendered, "rm -rf foo");
        assert_eq!(spec.statements[1].source_index, Some(1));
    }

    #[test]
    fn multiple_leading_gaps_do_not_shift_the_published_index() {
        let source = "\n# one\n# two\nrm -rf foo\n";
        let spec = build_shell_gate_spec(source).unwrap();
        assert_eq!(spec.statements.len(), 1);
        assert_eq!(
            spec.statements[0].source_index,
            Some(0),
            "kaish 0.16 numbers the returned list, so a leading gap shifts nothing"
        );
    }

    #[test]
    fn a_literal_heredoc_renders_with_no_caveat() {
        let source = "cat <<'EOF'\nhello ${NOT_EXPANDED}\nEOF\n";
        let spec = build_shell_gate_spec(source).unwrap();
        assert_eq!(spec.statements.len(), 1);
        let rendered = &spec.statements[0].rendered;
        assert!(rendered.contains("hello ${NOT_EXPANDED}"), "{rendered}");
        assert!(!rendered.contains("NOTE:"), "a literal heredoc needs no caveat: {rendered}");
    }

    #[test]
    fn a_non_literal_heredoc_is_rendered_honestly_not_as_final_text() {
        let source = "cat <<EOF\nhello ${NAME}, your key is ${SECRET}\nEOF\n";
        let spec = build_shell_gate_spec(source).unwrap();
        assert_eq!(spec.statements.len(), 1);
        let rendered = &spec.statements[0].rendered;

        assert!(rendered.contains("hello ${NAME}, your key is ${SECRET}"), "{rendered}");
        assert!(rendered.contains("NOTE:"), "{rendered}");
        assert!(rendered.contains("UNQUOTED"), "{rendered}");
        assert!(rendered.contains("NAME"), "{rendered}");
        assert!(rendered.contains("SECRET"), "{rendered}");
        assert!(
            !rendered.contains("your key is ${SECRET}\n\nyour key is"),
            "must never show a SUBSTITUTED preview alongside the raw text: {rendered}"
        );
    }

    #[test]
    fn free_and_bound_variables_carry_through_as_ledger_vars() {
        let spec = build_shell_gate_spec("X=1\necho $Y").unwrap();
        assert_eq!(spec.statements.len(), 2);
        assert!(spec.statements[0]
            .vars
            .iter()
            .any(|(n, b)| n == "X" && *b == VarBinding::Bound));
        assert!(spec.statements[1]
            .vars
            .iter()
            .any(|(n, b)| n == "Y" && *b == VarBinding::Free));
    }
}
