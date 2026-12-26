//! Shared argument parsing helpers for kj commands.

/// Extract a named argument value from argv (e.g., `--name foo`).
///
/// Checks multiple flag variants and returns the value immediately following.
pub fn extract_named_arg(argv: &[String], names: &[&str]) -> Option<String> {
    for (i, arg) in argv.iter().enumerate() {
        if names.contains(&arg.as_str()) {
            return argv.get(i + 1).cloned();
        }
    }
    None
}

/// Remove a named argument and its value from argv in-place.
pub fn strip_named_arg(argv: &mut Vec<String>, names: &[&str]) {
    let mut i = 0;
    while i < argv.len() {
        if names.contains(&argv[i].as_str()) {
            argv.remove(i);
            if i < argv.len() {
                argv.remove(i);
            }
        } else {
            i += 1;
        }
    }
}

/// Options end at `--`. The remaining words are operands, even on replay.
pub fn has_flag(argv: &[String], names: &[&str]) -> bool {
    argv.iter().take_while(|a| *a != "--").any(|a| names.contains(&a.as_str()))
}

/// Remove every occurrence of a **bare** boolean flag from argv in-place.
///
/// Unlike [`strip_named_arg`] this consumes only the flag token itself, never
/// the argument that follows it — so `kj context archive --confirm doomed`
/// keeps `doomed` as a positional.
pub fn strip_flag(argv: &mut Vec<String>, names: &[&str]) {
    let mut operands = false;
    argv.retain(|a| {
        operands |= a == "--";
        operands || !names.contains(&a.as_str())
    });
}

/// Whether the verb `argv` reaches declares its own `--json` flag (the root's
/// is kaish's, and does not count). Walks the clap tree one subcommand token
/// at a time and stops at the first token that is not one.
pub fn verb_declares_json(argv: &[String]) -> bool {
    let mut current = super::kj_command();
    let mut descended = false;
    for token in argv {
        match current.find_subcommand(token.as_str()).cloned() {
            Some(sub) => {
                current = sub;
                descended = true;
            }
            None if token.starts_with('-') && !descended => {}
            None => break,
        }
    }
    descended && current.get_arguments().any(|a| a.get_id().as_str() == "json")
}

/// Extract all instances of a repeatable named argument.
///
/// e.g., `--path /a --path /b` → `vec!["/a", "/b"]`
pub fn extract_all_named_args(argv: &[String], names: &[&str]) -> Vec<String> {
    let mut values = Vec::new();
    for (i, arg) in argv.iter().enumerate() {
        if names.contains(&arg.as_str())
            && let Some(val) = argv.get(i + 1)
        {
            values.push(val.clone());
        }
    }
    values
}

/// Keep `kj context help` and an extra `help` after a complete command as
/// shortcuts. Give clap first choice: a positional, flag value or trailing
/// message that accepts `help` must reach its handler unchanged.
pub fn normalize_trailing_help(argv: &[String]) -> Vec<String> {
    use clap::error::ErrorKind;
    let mut out = argv.to_vec();
    if let Some(last) = out.last_mut()
        && last == "help"
        && argv.len() > 1
        && !argv.iter().any(|word| word == "--")
        && let Err(error) = super::kj_command().try_get_matches_from(argv)
        && matches!(error.kind(), ErrorKind::InvalidSubcommand | ErrorKind::UnknownArgument)
    {
        *last = "--help".into();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[test]
    fn extract_named_arg_found() {
        let argv = vec![s("--name"), s("foo"), s("--other"), s("bar")];
        assert_eq!(extract_named_arg(&argv, &["--name", "-n"]), Some(s("foo")));
    }

    #[test]
    fn extract_named_arg_not_found() {
        let argv = vec![s("--other"), s("bar")];
        assert_eq!(extract_named_arg(&argv, &["--name"]), None);
    }

    #[test]
    fn strip_named_arg_removes() {
        let mut argv = vec![s("fork"), s("--name"), s("foo"), s("--prompt"), s("hi")];
        strip_named_arg(&mut argv, &["--name"]);
        assert_eq!(argv, vec![s("fork"), s("--prompt"), s("hi")]);
    }

    #[test]
    fn has_flag_works() {
        let argv = vec![s("--tree"), s("--verbose")];
        assert!(has_flag(&argv, &["--tree", "-t"]));
        assert!(!has_flag(&argv, &["--quiet"]));
    }

    #[test]
    fn extract_all_named_args_repeatable() {
        let argv = vec![s("--path"), s("/a"), s("--path"), s("/b"), s("other")];
        let vals = extract_all_named_args(&argv, &["--path"]);
        assert_eq!(vals, vec![s("/a"), s("/b")]);
    }

    #[test]
    fn root_flags_stop_at_the_option_terminator() {
        let mut argv = ["context", "archive", "--confirm", "--", "--confirm", "--json"].map(s).to_vec();
        assert!(has_flag(&argv, &["--confirm"]));
        strip_flag(&mut argv, &["--confirm", "--json"]);
        assert_eq!(argv, ["context", "archive", "--", "--confirm", "--json"]);
        assert!(!has_flag(&argv, &["--confirm", "--json"]));
    }

    #[test]
    fn normalize_trailing_help_preserves_operands_and_prose() {
        for words in [
            &["context", "create", "help"][..], &["context", "info", "help"],
            &["context", "retag", "old", "help"], &["context", "archive", "--", "help"],
            &["drift", "push", "--stage", "dest", "please", "help"],
            &["drift", "push", "dest", "--", "please", "help"],
        ] {
            let argv = words.iter().copied().map(s).collect::<Vec<_>>();
            assert_eq!(normalize_trailing_help(&argv), argv);
            assert!(!super::super::effect::is_help_request(&argv), "{words:?}");
        }
    }

    #[test]
    fn only_an_extra_help_word_requests_leaf_help() {
        for words in [
            &["context", "list", "help"][..], &["context", "create", "worker", "help"],
            &["context", "create", "worker", "help", "--confirm"],
        ] {
            let argv = words.iter().copied().map(s).collect::<Vec<_>>();
            assert!(super::super::effect::is_help_request(&argv), "{words:?}");
            assert!(super::super::effect::render_help(&argv).unwrap().contains("Usage"));
        }
    }

    #[test]
    fn normalize_trailing_help_rewrites_bare_subcommand_help() {
        let argv = vec![s("context"), s("help")];
        assert_eq!(
            normalize_trailing_help(&argv),
            vec![s("context"), s("--help")]
        );
    }

    #[test]
    fn normalize_trailing_help_leaves_flag_value_alone() {
        // `--name help` deliberately labels a context "help" — not a help request.
        let argv = vec![s("context"), s("create"), s("--name"), s("help")];
        assert_eq!(normalize_trailing_help(&argv), argv);
        // Short flag form too.
        let argv2 = vec![s("context"), s("create"), s("-n"), s("help")];
        assert_eq!(normalize_trailing_help(&argv2), argv2);
    }

    #[test]
    fn normalize_trailing_help_leaves_nontrailing_positional_alone() {
        // `retag help target` — `help` is the source label, not trailing.
        let argv = vec![s("context"), s("retag"), s("help"), s("target")];
        assert_eq!(normalize_trailing_help(&argv), argv);
    }

    #[test]
    fn normalize_trailing_help_passthrough_when_absent() {
        let argv = vec![s("context"), s("list"), s("--tree")];
        assert_eq!(normalize_trailing_help(&argv), argv);
    }
}
