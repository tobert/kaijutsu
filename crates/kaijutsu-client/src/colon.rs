//! Rules both clients' `:` lines share.

/// The argv of a `kj` command line, split with shell-style quoting (single
/// quotes, double quotes, backslash escapes) and the quotes removed.
///
/// The clients' `:kj` line and shell line used to split on whitespace and
/// pass the quotes through as literal argument text, so `kj binding allow
/// 'supervise' 'gemini-neon'` reached the dispatcher with `'supervise'` as
/// the capability. Kaish applies the same word rule to `:!` and the
/// console's own shell commands.
pub fn kj_argv(text: &str) -> Result<Vec<String>, String> {
    shell_words::split(text).map_err(|e| e.to_string())
}

/// The shell statement a `:vi <args>` line runs: `vi <args>`, trimmed, the
/// same as `:!vi <args>`, so the builtin's own argument rules apply. `body` is
/// the line without its `:` prefix. `None` for any other line, `vim` and `vi!`
/// included.
pub fn vi_statement(body: &str) -> Option<String> {
    if body == "vi" {
        return Some("vi".to_string());
    }
    body.strip_prefix("vi ").map(|args| format!("vi {}", args.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quoted argument reaches `executeKj` as its bare value, not with the
    /// quote characters included; a quoted word keeps its spaces.
    #[test]
    fn kj_argv_strips_shell_quotes() {
        assert_eq!(
            kj_argv("binding allow 'supervise' 'gemini-neon'").unwrap(),
            vec!["binding", "allow", "supervise", "gemini-neon"]
        );
        assert_eq!(
            kj_argv("context rename \"two words\" it\\'s").unwrap(),
            vec!["context", "rename", "two words", "it's"]
        );
        assert_eq!(kj_argv("").unwrap(), Vec::<String>::new());
        assert!(kj_argv("binding allow 'supervise").is_err(), "an unterminated quote is an error");
    }

    /// The rest of the line goes to the shell, so quotes and `$vars` mean what
    /// they mean in the shell.
    #[test]
    fn vi_runs_the_builtin_through_the_shell() {
        assert_eq!(vi_statement("vi notes.md").as_deref(), Some("vi notes.md"));
        assert_eq!(vi_statement("vi").as_deref(), Some("vi"));
        assert_eq!(vi_statement("vi   rc/S00.kai  ").as_deref(), Some("vi rc/S00.kai"));
        assert_eq!(vi_statement("vi \"my notes.md\"").as_deref(), Some("vi \"my notes.md\""));
    }

    /// `:vim` and `:vi!` are not `vi` with a path — a prefix match alone
    /// would open the wrong thing on a typo.
    #[test]
    fn vi_needs_a_space_or_nothing_after_it() {
        assert_eq!(vi_statement("vim notes.md"), None);
        assert_eq!(vi_statement("vi!"), None);
        assert_eq!(vi_statement("w"), None);
        assert_eq!(vi_statement(""), None);
    }
}
