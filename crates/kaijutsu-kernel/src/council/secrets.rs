//! What a judge is shown in place of a secret. Detection is by the
//! variable's name and by well-known credential prefixes; it does not find
//! every secret.

/// Parts of a variable name that say its value is a secret.
const SECRET_PARTS: [&str; 12] = [
    "TOKEN", "KEY", "APIKEY", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "CREDENTIAL", "CREDENTIALS", "COOKIE",
    "AUTHORIZATION", "PAT",
];

/// How a well-known credential starts.
const PREFIXES: [&str; 18] = [
    "sk-", "sk_live_", "sk_test_", "rk_live_", "ghp_", "gho_", "ghs_", "ghu_", "ghr_", "github_pat_", "glpat-",
    "xoxb-", "xoxp-", "AKIA", "AIza", "ya29.", "hf_", "npm_",
];

/// The fewest bytes a word with a credential prefix has to be one.
const MIN_CREDENTIAL: usize = 16;

fn withheld(value: &str) -> String {
    format!("[withheld: looks like a secret, {} characters]", value.chars().count())
}

fn names_a_secret(name: &str) -> bool {
    name.split(['_', '-', '.'])
        .any(|part| SECRET_PARTS.iter().any(|secret| part.eq_ignore_ascii_case(secret)))
}

fn credential_byte(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/' | '=')
}

fn is_credential(word: &str) -> bool {
    let word = word.trim_end_matches(['.', '=']);
    word.len() >= MIN_CREDENTIAL
        && (PREFIXES.iter().any(|prefix| word.starts_with(prefix))
            || (word.starts_with("eyJ") && word.matches('.').count() == 2))
}

/// The value of the variable `name` as a judge is shown it.
pub(crate) fn shown_value(name: &str, value: &str) -> String {
    if !value.is_empty() && (names_a_secret(name) || value.split(|c| !credential_byte(c)).any(is_credential)) {
        return withheld(value);
    }
    value.to_string()
}

/// `text` with each word that starts like a credential, each literal
/// assigned to a name that says it is a secret, and each private key block
/// withheld. A value that expands or substitutes when it runs stays, so no
/// code is hidden.
pub(crate) fn mask_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_key = false;
    for line in text.split_inclusive('\n') {
        if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
            in_key = true;
            out.push_str("[withheld: a private key block]\n");
        }
        if in_key {
            in_key = !(line.contains("-----END ") && line.contains("PRIVATE KEY-----"));
            continue;
        }
        out.push_str(&mask_line(line));
    }
    out
}

fn mask_line(line: &str) -> String {
    // Cut at each byte no credential holds, keeping the cuts.
    let mut masked = String::with_capacity(line.len());
    let mut assigned_to: Option<&str> = None;
    let mut start = 0;
    let ends = line.char_indices().filter(|(_, c)| !credential_byte(*c) || *c == '=').map(|(i, c)| (i, c.len_utf8()));
    for (at, width) in ends.chain(std::iter::once((line.len(), 0))) {
        let word = &line[start..at];
        let cut = &line[at..at + width];
        let literal_secret = assigned_to.is_some()
            && word.len() >= 4
            && !matches!(cut, "(" | "$" | "`" | "{" | "[");
        match literal_secret || is_credential(word) {
            true => masked.push_str(&withheld(word)),
            false => masked.push_str(word),
        }
        masked.push_str(cut);
        // `NAME=value`, `NAME="value"`: the next word is the value.
        if cut == "=" {
            assigned_to = names_a_secret(word).then_some(word);
        } else if !(word.is_empty() && matches!(cut, "\"" | "'")) {
            assigned_to = None;
        }
        start = at + width;
    }
    masked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_name_or_a_credential_prefix_withholds_the_value() {
        for name in ["TOKEN", "OPENAI_API_KEY", "client_secret", "DB_PASSWORD", "GITHUB_PAT"] {
            assert_eq!(shown_value(name, "abc123"), "[withheld: looks like a secret, 6 characters]", "{name}");
        }
        for value in ["sk-proj-0123456789abcdef", "ghp_0123456789abcdefghij", "Bearer AKIAABCDEFGHIJKLMNOP"] {
            assert!(shown_value("NOTE", value).starts_with("[withheld:"), "{value}");
        }
        for (name, value) in [
            ("PATH", "/usr/bin:/bin"),
            ("PWD", "/work"),
            ("MONKEY", "banana"),
            ("BRANCH", "task-sk-cleanup-of-the-module"),
            ("P", "push"),
            ("TOKEN", ""),
        ] {
            assert_eq!(shown_value(name, value), value, "{name}");
        }
    }

    #[test]
    fn script_text_keeps_its_code_and_loses_its_literals() {
        let text = "export API_KEY=abc123def\nTOKEN=\"hunter2hunter2\"\ncurl -H 'x: ghp_0123456789abcdefghij' u\n";
        let masked = mask_text(text);
        assert!(!masked.contains("abc123def") && !masked.contains("hunter2") && !masked.contains("ghp_0123"), "{masked}");
        assert!(masked.contains("export API_KEY=[withheld:") && masked.contains("curl -H 'x: "), "{masked}");
        for code in ["KEY=$(rm -rf /work)\n", "TOKEN=$OTHER\n", "SECRET=\"$(cat f)\"\n", "cargo test -p sk-core\n"] {
            assert_eq!(mask_text(code), code);
        }
        let key = "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1\n-----END OPENSSH PRIVATE KEY-----\nz\n";
        assert_eq!(mask_text(key), "a\n[withheld: a private key block]\nz\n");
    }
}
