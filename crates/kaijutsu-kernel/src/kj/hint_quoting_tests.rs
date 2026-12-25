//! Next-step hints the kernel prints follow the quoting rule in
//! `docs/writing.md` ("Commands in examples"): an interpolated id or a
//! `<placeholder>` argument inside a `kj` command is single-quoted, because
//! kaish reads an unquoted hex id with a leading zero as a number and `#` as
//! a comment. This scans the kernel's own source for `kj` commands written in
//! string literals and fails on any such argument that is not quoted.

use std::fs;
use std::path::{Path, PathBuf};

/// Justified exceptions, matched as substrings of the offending source line:
/// gate ask descriptions (`which always asks`) name the gated act in prose and
/// feed the decision key, so they are left as the gate writes them; a clap
/// `long_about` is rendered by clap; a `{:?}` renders its own quotes; the
/// rest is prose naming `kj` itself.
const ALLOWED: &[&str] = &[
    "which always asks",
    "its direct actor",
    "a kj key is at most",
    "create only under a context",
    "Bare `kj play <path|--cas>`",
    "format!(\"kj board {verb}\")",
    "kj cc send {target:?}",
];

/// Words that end a `kj` command in prose ("... kj ledger list must show ...").
const PROSE_STOPS: &[&str] = &["and", "or", "then", "is", "must", "to", "the", "for", "if", "but", "with", "—", "–"];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Lines of non-test code: comments are skipped, and scanning stops at an
/// inline `#[cfg(test)] mod ... {` block.
fn code_lines(text: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed == "#[cfg(test)]"
            && lines.get(i + 1).is_some_and(|next| next.trim_start().starts_with("mod ") && next.contains('{'))
        {
            break;
        }
        if trimmed.starts_with("//") {
            continue;
        }
        out.push((i + 1, *line));
    }
    out
}

/// Placeholder arguments of each `kj` command on the line, as tokens that
/// are neither single-quoted nor flags.
fn unquoted_placeholders(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find("kj ") {
        let before = rest[..at].chars().last();
        let boundary_ok = before.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'));
        let after = &rest[at + 3..];
        // A command wrapped in prose single quotes belongs in backticks.
        if before == Some('\'') && boundary_ok && after.split_whitespace().next().is_some_and(|v| v.chars().all(|c| c.is_alphabetic() || c == '-')) {
            found.push("'kj ...' in prose quotes".to_string());
        }
        rest = after;
        let mut words = after.split_whitespace();
        // A verb followed by a colon is an error label, not a command.
        // The verb itself is skipped: a placeholder there names the command.
        let label = words.next().is_none_or(|verb| verb.ends_with(':'));
        if !boundary_ok || label {
            continue;
        }
        for raw in words {
            if PROSE_STOPS.contains(&raw) || raw.starts_with('(') {
                break;
            }
            // The command ends at a closing quote or backtick, or at the
            // colon of a `kj board add-note: ...` error prefix. An escaped `\"`
            // inside the literal is an argument's double quote, not the end.
            let unescaped = raw.replace("\\\"", "");
            let (token, ends) = match unescaped.find(['"', '`']) {
                Some(cut) => (&unescaped[..cut], true),
                None => (unescaped.as_str(), false),
            };
            if token.ends_with(':') {
                break;
            }
            let bare = token.trim_end_matches([',', '.', ';', ')']);
            let is_placeholder = (bare.starts_with('{') && bare.ends_with('}'))
                || (bare.starts_with('<') && bare.ends_with('>'));
            if is_placeholder {
                found.push(bare.to_string());
            }
            if ends {
                break;
            }
        }
    }
    found
}

#[test]
fn kernel_hints_quote_their_placeholders() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);

    let mut hits = Vec::new();
    for file in files {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        // Test modules and this scanner are not hints.
        if name.ends_with("tests.rs") || name == "test_helpers.rs" || name == "hint_quoting_tests.rs" {
            continue;
        }
        let text = fs::read_to_string(&file).unwrap();
        for (line_no, line) in code_lines(&text) {
            if ALLOWED.iter().any(|allowed| line.contains(allowed)) {
                continue;
            }
            for token in unquoted_placeholders(line) {
                let rel = file.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap_or(&file);
                hits.push(format!("{}:{line_no}: {token}", rel.display()));
            }
        }
    }

    assert!(
        hits.is_empty(),
        "kj hints must single-quote placeholders (docs/writing.md, \"Commands in examples\"); \
         unquoted:\n{}",
        hits.join("\n")
    );
}

#[test]
fn scanner_flags_unquoted_and_passes_quoted() {
    assert_eq!(unquoted_placeholders("format!(\"run `kj ledger allow {id}`\")"), vec!["{id}"]);
    assert_eq!(unquoted_placeholders("\"kj context switch {}\""), vec!["{}"]);
    assert_eq!(unquoted_placeholders("`kj context set <ctx> --supervisor <ctx>`"), vec!["<ctx>", "<ctx>"]);
    assert_eq!(unquoted_placeholders("`kj ledger allow '{id}'`"), Vec::<String>::new());
    assert_eq!(unquoted_placeholders("`kj context set . --supervisor .parent`"), Vec::<String>::new());
    assert_eq!(unquoted_placeholders("\"kj board {verb}: principal\""), Vec::<String>::new());
    assert_eq!(unquoted_placeholders("\"kj cache list: {e}\""), Vec::<String>::new());
    assert_eq!(unquoted_placeholders("\"kj cache add --max-tokens <n>,\""), vec!["<n>"]);
    // Prose single quotes are not a command delimiter.
    assert_eq!(unquoted_placeholders("\"Use 'kj context switch <label>' to join.\""), vec!["'kj ...' in prose quotes"]);
    assert_eq!(unquoted_placeholders("\"Use `kj context switch '<label>'` to join.\""), Vec::<String>::new());
    // An escaped double quote around an argument is not single-quoting.
    assert_eq!(unquoted_placeholders("\"kj binding allow \\\"{label}\\\" {ctx_short}\""), vec!["{label}", "{ctx_short}"]);
    assert_eq!(unquoted_placeholders("\"say \\\"hi\\\" then `kj ledger allow {id}`\""), vec!["{id}"]);
}
