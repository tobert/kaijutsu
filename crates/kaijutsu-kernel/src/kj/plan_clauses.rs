//! Cut planned statements into per-command clauses for gate policy scoring.
//!
//! Cuts per command when every arg is `Literal` or `Plain`. Otherwise each
//! command is scored under the whole of `Plan::rendered`.

use kaish_kernel::PlannedStatement;
use kaish_types::plan::PlannedValue;

/// The text each command of `stmt` is scored under, one per command.
pub fn command_clause_texts(stmt: &PlannedStatement) -> Vec<String> {
    let commands = &stmt.plan.commands;
    let every_arg_known = commands.iter().all(|cmd| {
        cmd.args
            .iter()
            .all(|a| matches!(a, PlannedValue::Plain(_) | PlannedValue::Literal { .. }))
    });
    if !every_arg_known {
        return vec![stmt.plan.rendered.clone(); commands.len()];
    }
    commands
        .iter()
        .map(|cmd| {
            let mut clause = String::from(cmd.name.as_str());
            for arg in &cmd.args {
                clause.push(' ');
                clause.push_str(&arg.display());
            }
            clause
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
        planned(source).iter().flat_map(command_clause_texts).collect()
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
    fn a_redirect_is_not_part_of_the_clause() {
        assert_eq!(texts("kj ledger list > /tmp/out"), vec!["kj ledger list".to_string()]);
    }

    #[test]
    fn a_statement_with_no_commands_has_no_clause() {
        assert!(texts("FOO=bar").is_empty());
    }
}
