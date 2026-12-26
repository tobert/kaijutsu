//! Read-only and gate-exempt classification for planned `kj` invocations.
//!
//! [`is_read_only_kj`] requires `cmd.name == "kj"`, no redirects, no background
//! flag, no heredocs, only `Literal`/`Plain` args, and `classify(&args)` ==
//! [`Effect::Read`]. Unexpanded `${VAR}` is safe in `String` value slots (kaish
//! does no word splitting, and clap rejects `${VAR}` in verb/typed slots).
//!
//! [`is_gate_exempt_kj`] additionally exempts any `kj ledger` call under the
//! same structural rules so answering an ask cannot trigger another ask (safe
//! because a context cannot answer its own ask; `docs/approval-identity.md`).

use kaish_types::plan::{PlannedCommand, PlannedValue};

use super::effect::{classify, Effect};

/// Whether `cmd` is a read-only `kj` invocation (no redirects, background, heredocs,
/// non-plain args, and `classify` yields [`Effect::Read`]).
pub(crate) fn is_read_only_kj(cmd: &PlannedCommand) -> bool {
    let Some(args) = resolved_kj_args(cmd) else {
        return false;
    };
    matches!(classify(&args), Ok(Effect::Read))
}

/// Whether `cmd` may skip PreCall hooks: a read-only `kj` call, any `kj ledger`
/// call, or sidecar turn/gate settlement verbs (`kj session settle-turn`,
/// `kj session gate-tool`, `kj session abandon-ask`) passing the structural
/// checks of [`resolved_kj_args`].
pub(crate) fn is_gate_exempt_kj(cmd: &PlannedCommand) -> bool {
    if is_read_only_kj(cmd) {
        return true;
    }
    let Some(mut args) = resolved_kj_args(cmd) else {
        return false;
    };
    // Root flags may precede the verb; classify strips them the same way.
    super::parse::strip_flag(&mut args, &["--confirm", "--json"]);
    let Some(verb) = args.first() else {
        return false;
    };
    let root = super::kj_command();
    let Some(sub) = root.find_subcommand(verb) else {
        return false;
    };
    if sub.get_name() == "ledger" {
        return true;
    }
    sub.get_name() == "session"
        && args
            .get(1)
            .and_then(|s| sub.find_subcommand(s))
            .is_some_and(|s| matches!(s.get_name(), "settle-turn" | "gate-tool" | "abandon-ask"))
}

/// Extract plain argv (dropping leading `kj`) if `cmd` is bare `kj` with no redirects,
/// background flag, heredocs, or opaque `PlannedValue` variants.
pub(crate) fn resolved_kj_args(cmd: &PlannedCommand) -> Option<Vec<String>> {
    if cmd.name != "kj" {
        return None;
    }
    if !cmd.redirects.is_empty() {
        return None;
    }
    if cmd.background {
        return None;
    }
    if !cmd.heredocs.is_empty() {
        return None;
    }

    let mut args = Vec::with_capacity(cmd.args.len());
    for arg in &cmd.args {
        match arg {
            PlannedValue::Literal { value, .. } => args.push(value.clone()),
            PlannedValue::Plain(s) => args.push(s.clone()),
            // Fail closed on future PlannedValue variants.
            _ => return None,
        }
    }
    Some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_commands(source: &str) -> Vec<PlannedCommand> {
        let statements = kaish_kernel::ast::plan::plan_program(source)
            .unwrap_or_else(|e| panic!("plan_program({source:?}) failed to parse: {e:?}"));
        assert_eq!(
            statements.len(),
            1,
            "expected exactly one statement in {source:?}, got {}",
            statements.len()
        );
        statements.into_iter().next().unwrap().plan.commands
    }

    fn plan_one(source: &str) -> PlannedCommand {
        let mut commands = plan_commands(source);
        assert_eq!(
            commands.len(),
            1,
            "expected exactly one command in {source:?}, got {}",
            commands.len()
        );
        commands.remove(0)
    }

    #[test]
    fn a_non_kj_command_name_is_never_read_only() {
        let cmd = plan_one("notkj block list");
        assert_eq!(cmd.name, "notkj");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_kj_path_is_not_the_bare_name_kj() {
        let cmd = plan_one("/usr/local/bin/kj block list");
        assert_ne!(cmd.name, "kj");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_redirect_refuses_even_a_read_only_verb() {
        let cmd = plan_one("kj block list > /tmp/x");
        assert!(!cmd.redirects.is_empty(), "test setup: expected a redirect");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn without_the_redirect_the_same_call_is_read_only() {
        let cmd = plan_one("kj block list");
        assert!(cmd.redirects.is_empty());
        assert!(is_read_only_kj(&cmd));
    }

    #[test]
    fn a_backgrounded_call_is_never_read_only() {
        let cmd = plan_one("kj block list &");
        assert!(cmd.background, "test setup: expected a backgrounded command");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_heredoc_is_never_read_only() {
        // Constructed directly with empty redirects to isolate condition 4,
        // since `plan_program` also emits a `<<` redirect for a heredoc.
        let cmd = PlannedCommand::new(
            "kj",
            vec![
                PlannedValue::Plain("block".to_string()),
                PlannedValue::Plain("list".to_string()),
            ],
            vec![],
            false,
        )
        .with_heredocs(vec![kaish_types::plan::PlannedHeredoc::new(
            0,
            "EOF",
            true,
            false,
            PlannedValue::Plain("body\n".to_string()),
            0,
        )]);
        assert!(cmd.redirects.is_empty(), "test setup: no redirect on this command");
        assert!(!cmd.heredocs.is_empty(), "test setup: expected a heredoc");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_real_heredoc_also_carries_a_redirect_and_is_refused_by_condition_2() {
        let cmd = plan_one("kj block list <<'EOF'\nbody\nEOF\n");
        assert!(!cmd.heredocs.is_empty());
        assert!(
            !cmd.redirects.is_empty(),
            "kaish's planner is expected to also emit a `<<` redirect for a heredoc"
        );
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn an_equals_flag_value_is_an_ordinary_argument_and_does_not_refuse_a_read() {
        let cmd = plan_one("kj block list --kind=text");
        assert_eq!(
            cmd.args.last().and_then(PlannedValue::literal_value),
            Some("--kind=text"),
            "test setup: a literal flag value arrives as one joined word"
        );
        assert!(is_read_only_kj(&cmd));
    }

    #[test]
    fn an_unknown_verb_refuses() {
        let cmd = plan_one("kj bogus list");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn an_unknown_subcommand_refuses() {
        let cmd = plan_one("kj block bogus");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_flag_where_the_subcommand_belongs_refuses() {
        let cmd = plan_one("kj block --role user");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_known_read_only_pair_passes() {
        let cmd = plan_one("kj block list");
        assert!(is_read_only_kj(&cmd));
    }

    #[test]
    fn a_known_mutating_pair_refuses() {
        let cmd = plan_one("kj block create --role user --kind text");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_no_subcommand_verb_passes_regardless_of_its_own_flags() {
        let cmd = plan_one("kj search pattern --json");
        assert!(is_read_only_kj(&cmd));
    }

    #[test]
    fn a_backend_model_show_style_read_is_read_only() {
        let cmd = plan_one("kj backend show deepseek");
        assert!(is_read_only_kj(&cmd));
        let cmd = plan_one("kj backend model set deepseek m --max-tokens 1");
        assert!(!is_read_only_kj(&cmd));
    }
    #[test]
    fn a_block_cat_is_read_only_only_without_out() {
        let read = plan_one("kj block cat 019a2f3c");
        assert!(is_read_only_kj(&read));
        let write = plan_one("kj block cat 019a2f3c --out /tmp/x");
        assert!(!is_read_only_kj(&write));
    }

    #[test]
    fn a_cas_get_is_read_only_only_without_out() {
        let read = plan_one("kj cas get sha256-abc");
        assert!(is_read_only_kj(&read));
        let write = plan_one("kj cas get sha256-abc --out /tmp/x");
        assert!(!is_read_only_kj(&write));
    }

    #[test]
    fn a_transport_list_is_read_only() {
        let cmd = plan_one("kj transport list");
        assert!(is_read_only_kj(&cmd));
    }

    #[test]
    fn a_variable_reference_in_verb_position_fails_closed() {
        let cmd = plan_one("kj ${VERB} list");
        assert!(
            cmd.args.first().is_some_and(|a| matches!(
                a, PlannedValue::Plain(s) if s == "${VERB}"
            )),
            "test setup: expected the unexpanded literal ${{VERB}} as the first arg"
        );
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_variable_reference_in_a_string_positional_on_a_read_only_verb_passes() {
        let cmd = plan_one("kj block read ${ID}");
        assert!(is_read_only_kj(&cmd));
    }

    #[test]
    fn a_variable_reference_in_a_typed_flag_fails_closed() {
        let cmd = plan_one("kj wait ${CTX} --timeout ${T}");
        assert!(!is_read_only_kj(&cmd));
    }

    #[test]
    fn a_command_substitution_lands_as_its_own_command_and_never_rides_along() {
        let commands = plan_commands("kj block read $(rm -rf /)");
        assert_eq!(
            commands.len(),
            2,
            "expected the kj call and the substitution as two separate planned commands, got {}",
            commands.len()
        );
        let kj_cmd = commands
            .iter()
            .find(|c| c.name == "kj")
            .expect("a kj command among the planned commands");
        let sub_cmd = commands
            .iter()
            .find(|c| c.name != "kj")
            .expect("the substitution's own command");
        assert_eq!(sub_cmd.name, "rm");
        assert!(
            !is_read_only_kj(sub_cmd),
            "the substitution's own command must never read as read-only kj"
        );
        assert!(is_read_only_kj(kj_cmd));
    }

    #[test]
    fn a_ledger_answer_is_gate_exempt() {
        assert!(is_gate_exempt_kj(&plan_one("kj ledger allow 01a0-abc")));
        assert!(is_gate_exempt_kj(&plan_one("kj ledger deny 01a0-abc")));
        assert!(is_gate_exempt_kj(&plan_one("kj ledger list --status abandoned")));
        assert!(is_gate_exempt_kj(&plan_one("kj block list")));
    }

    #[test]
    fn a_root_flag_before_the_verb_does_not_hide_a_ledger_answer() {
        assert!(is_gate_exempt_kj(&plan_one("kj --json ledger allow 01a0-abc")));
        assert!(is_gate_exempt_kj(&plan_one("kj --confirm ledger deny 01a0-abc")));
        assert!(!is_gate_exempt_kj(&plan_one("kj --json context archive 01a0-abc")));
    }

    #[test]
    fn ledger_list_is_read_only_and_ledger_allow_is_not_but_both_are_exempt() {
        let list = plan_one("kj ledger list");
        assert!(is_read_only_kj(&list));
        assert!(is_gate_exempt_kj(&list));

        let allow = plan_one("kj ledger allow 019a2f3c");
        assert!(!is_read_only_kj(&allow));
        assert!(is_gate_exempt_kj(&allow));
    }

    #[test]
    fn a_ledger_answer_with_a_redirect_or_substitution_is_not_exempt() {
        assert!(!is_gate_exempt_kj(&plan_one("kj ledger allow 01a0 > /tmp/out")));
        assert!(!is_gate_exempt_kj(&plan_one("kj ledger allow 01a0 &")));
        assert!(!is_gate_exempt_kj(&plan_one("kj block create --role user --kind text")));
    }

    #[test]
    fn sidecar_session_verbs_are_gate_exempt_only_without_shell_syntax() {
        assert!(is_gate_exempt_kj(&plan_one("kj session settle-turn --turn-id 019a --stop-reason end-turn")));
        assert!(is_gate_exempt_kj(&plan_one("kj --json session gate-tool --tool Bash --args-json '{}' --description 'run'")));
        assert!(is_gate_exempt_kj(&plan_one("kj session abandon-ask --ask-id ask-1")));
        assert!(is_gate_exempt_kj(&plan_one("kj session claim-turn")));
        assert!(is_gate_exempt_kj(&plan_one("kj session wait-interrupt --turn-id 019a")));

        assert!(!is_gate_exempt_kj(&plan_one("kj session attach --agent agy-acp --session s1")));
        assert!(!is_gate_exempt_kj(&plan_one("kj session settle-turn --turn-id 019a --stop-reason end-turn > /tmp/out")));
        assert!(!is_gate_exempt_kj(&plan_one("kj session gate-tool --tool Bash --args-json '{}' --description 'run' &")));
        assert!(!is_gate_exempt_kj(&plan_one("kj session abandon-ask --ask-id ask-1 <<'EOF'\nbody\nEOF\n")));
    }
}
