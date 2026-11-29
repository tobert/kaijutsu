//! Cut planned statements into per-command clauses for gate policy scoring.
//!
//! Cuts per command when a statement has commands and every arg is `Literal` or `Plain`.
//! Otherwise falls back to `Plan::rendered` as one clause with `kj_readonly = false`
//! and `has_redirect = false`.

use kaish_kernel::PlannedStatement;
use kaish_types::plan::PlannedValue;

/// One clause for scoring, with placement and exemption flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanClause {
    pub stmt_seq: usize,
    /// Command index within the statement, or `None` on the whole-statement path.
    pub cmd_seq: Option<usize>,
    pub clause: String,
    pub stmt_rendered: String,
    pub kj_readonly: bool,
    pub has_redirect: bool,
}

pub fn render_clauses(statements: &[PlannedStatement]) -> Vec<PlanClause> {
    let mut out = Vec::new();
    for stmt in statements {
        out.extend(render_statement(stmt));
    }
    out
}

/// Clause text each command of `stmt` is scored under (per-command, or whole statement repeated).
pub fn command_clause_texts(stmt: &PlannedStatement) -> Vec<String> {
    let rendered = render_statement(stmt);
    if rendered.first().is_some_and(|c| c.cmd_seq.is_some()) {
        return rendered.into_iter().map(|c| c.clause).collect();
    }
    let whole = rendered
        .first()
        .map(|c| c.clause.clone())
        .unwrap_or_default();
    vec![whole; stmt.plan.commands.len()]
}

fn render_statement(stmt: &PlannedStatement) -> Vec<PlanClause> {
    let commands = &stmt.plan.commands;
    let every_arg_known = commands.iter().all(|cmd| {
        cmd.args
            .iter()
            .all(|a| matches!(a, PlannedValue::Plain(_) | PlannedValue::Literal { .. }))
    });

    if commands.is_empty() || !every_arg_known {
        return vec![PlanClause {
            stmt_seq: stmt.index,
            cmd_seq: None,
            clause: stmt.plan.rendered.clone(),
            stmt_rendered: stmt.plan.rendered.clone(),
            kj_readonly: false,
            has_redirect: false,
        }];
    }

    commands
        .iter()
        .enumerate()
        .map(|(i, cmd)| {
            let mut clause = String::from(cmd.name.as_str());
            for arg in &cmd.args {
                clause.push(' ');
                clause.push_str(&arg.display());
            }
            PlanClause {
                stmt_seq: stmt.index,
                cmd_seq: Some(i),
                clause,
                stmt_rendered: stmt.plan.rendered.clone(),
                kj_readonly: crate::kj::readonly::is_read_only_kj(cmd),
                has_redirect: !cmd.redirects.is_empty(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(source: &str) -> Vec<PlannedStatement> {
        kaish_kernel::plan_program(source)
            .unwrap_or_else(|e| panic!("plan_program({source:?}) failed to parse: {e:?}"))
    }

    fn texts(source: &str) -> Vec<String> {
        render_clauses(&planned(source))
            .into_iter()
            .map(|c| c.clause)
            .collect()
    }

    #[test]
    fn a_plain_command_renders_its_argv() {
        assert_eq!(texts("ls -la /tmp"), vec!["ls -la /tmp".to_string()]);
    }

    #[test]
    fn a_pipeline_is_cut_per_command() {
        assert_eq!(
            texts("cat notes.txt | grep -i todo"),
            vec!["cat notes.txt".to_string(), "grep -i todo".to_string()]
        );
    }

    #[test]
    fn clause_positions_are_recorded() {
        let clauses = render_clauses(&planned("echo one; echo two | wc -l"));
        let seats: Vec<(usize, Option<usize>)> =
            clauses.iter().map(|c| (c.stmt_seq, c.cmd_seq)).collect();
        assert_eq!(seats, vec![(0, Some(0)), (1, Some(0)), (1, Some(1))]);
    }

    /// Pins that the linked kaish emits only `Plain` or `Literal` values; if a new variant is
    /// added later, this fails so the fallback branch gets a real test.
    #[test]
    fn every_planned_value_the_linked_kaish_produces_is_plain_or_literal() {
        for stmt in planned("rm --confirm=abc123 $x | wc -l") {
            for cmd in &stmt.plan.commands {
                for arg in &cmd.args {
                    assert!(
                        matches!(arg, PlannedValue::Plain(_) | PlannedValue::Literal { .. }),
                        "an unknown value is now reachable from source text — \
                         give the fallback branch a real test"
                    );
                }
            }
        }
    }

    #[test]
    fn literal_and_expanding_words_render_unexpanded() {
        assert_eq!(texts("rm 'a b' $x"), vec!["rm 'a b' ${x}".to_string()]);
    }

    #[test]
    fn a_statement_with_no_commands_still_renders_one_clause() {
        let clauses = render_clauses(&planned("FOO=bar"));
        assert_eq!(clauses.len(), 1);
        assert_eq!(clauses[0].cmd_seq, None);
        assert_eq!(clauses[0].clause, "FOO=bar");
    }

    #[test]
    fn a_redirect_is_flagged_on_its_command() {
        let clauses = render_clauses(&planned("kj ledger list > /tmp/out"));
        assert_eq!(clauses.len(), 1);
        assert!(clauses[0].has_redirect, "the redirect must be reported");
        assert!(
            !clauses[0].kj_readonly,
            "a redirect turns any command into a write"
        );
        assert_eq!(clauses[0].clause, "kj ledger list");
    }

    #[test]
    fn a_read_only_kj_command_is_marked() {
        let clauses = render_clauses(&planned("kj block list"));
        assert_eq!(clauses.len(), 1);
        assert_eq!(clauses[0].clause, "kj block list");
        assert!(clauses[0].kj_readonly);
    }

    #[test]
    fn command_clause_texts_covers_every_command_on_both_paths() {
        let cut = planned("a | b");
        assert_eq!(
            command_clause_texts(&cut[0]),
            vec!["a".to_string(), "b".to_string()]
        );

        let whole = planned("FOO=bar");
        assert!(
            command_clause_texts(&whole[0]).is_empty(),
            "a statement with no commands has no per-command clause to report"
        );
    }
}
