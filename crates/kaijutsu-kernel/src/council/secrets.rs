//! What a judge is shown in place of a secret. Detection is by the
//! variable's name and by well-known credential prefixes; it does not find
//! every secret.

/// Parts of a variable name that say its value is a secret.
const SECRET_PARTS: [&str; 15] = [
    "TOKEN", "KEY", "APIKEY", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "CREDENTIAL", "CREDENTIALS", "COOKIE",
    "AUTHORIZATION", "PAT", "PASS", "PWD", "SSHPASS",
];

/// Parts that say so as the end of a longer word, as in `PGPASSWORD`.
const SECRET_ENDINGS: [&str; 3] = ["PASSWORD", "PASSWD", "APIKEY"];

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
    // The shell's working directory, which is not a password.
    if name == "PWD" {
        return false;
    }
    name.split(['_', '-', '.']).any(|part| {
        let part = part.to_ascii_uppercase();
        SECRET_PARTS.contains(&part.as_str()) || SECRET_ENDINGS.iter().any(|ending| part.ends_with(ending))
    })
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

/// What a judge is shown instead of the variable `name`'s whole value, when
/// its name or the value says it is a secret.
pub(crate) fn withheld_value(name: &str, value: &str) -> Option<String> {
    let secret = !value.is_empty() && (names_a_secret(name) || value.split(|c| !credential_byte(c)).any(is_credential));
    secret.then(|| withheld(value))
}

/// The value of the variable `name` as a judge is shown it.
pub(crate) fn shown_value(name: &str, value: &str) -> String {
    withheld_value(name, value).unwrap_or_else(|| mask_text(value))
}

/// `text` with each word that starts like a credential, each literal
/// assigned to a name that says it is a secret, and the material of each
/// private key block withheld. A value that expands or substitutes when it
/// runs stays, so no code is hidden.
pub(crate) fn mask_text(text: &str) -> String {
    withhold_keys(text).0.split_inclusive('\n').map(|line| mask_line(&mask_urls(line))).collect()
}

/// `line` with the password of each URL that carries one withheld.
fn mask_urls(line: &str) -> String {
    let (mut out, mut copied) = (String::with_capacity(line.len()), 0);
    for (at, mark) in line.match_indices("://") {
        let start = at + mark.len();
        if start < copied {
            continue;
        }
        let authority = &line[start..];
        let end = authority.find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '`')).unwrap_or(authority.len());
        let Some((user, _)) = authority[..end].rsplit_once('@') else { continue };
        let Some(colon) = user.find(':') else { continue };
        let password = &user[colon + 1..];
        // One that expands when it runs stays.
        if password.is_empty() || password.starts_with('$') {
            continue;
        }
        out.push_str(&line[copied..start + colon + 1]);
        out.push_str(&withheld(password));
        copied = start + user.len();
    }
    out.push_str(&line[copied..]);
    out
}

/// The variable and value of `line` when it only assigns: nothing in it runs.
fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
    let (name, rest) = line.split_once('=')?;
    let identifier = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !name.is_empty();
    let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''));
    let end = match quote {
        Some(quote) => {
            let close = rest[1..].find(quote)? + 1;
            let inside = &rest[1..close];
            if quote == '"' && (inside.contains("$(") || inside.contains('`') || inside.ends_with('\\')) {
                return None;
            }
            close + 1
        }
        None => {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            if rest[..end].contains([';', '&', '|', '<', '>', '(', ')', '`', '"', '\'', '\\']) {
                return None;
            }
            end
        }
    };
    let after = rest[end..].trim_start();
    (identifier && (after.is_empty() || (after.starts_with('#') && after.len() < rest[end..].len()))).then(|| (name, &rest[..end]))
}

/// A file that holds only assignments, such as `.env`, as its names without
/// their values; a variable `shown` picks keeps its value. `None` when the
/// file holds anything else.
pub(crate) fn names_only(text: &str, shown: impl Fn(&str) -> bool) -> Option<String> {
    let mut out = String::new();
    let mut any = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = assignment(line)?;
        any = true;
        match shown(name) {
            true => out.push_str(&format!("{name}={}\n", mask_text(value))),
            false => out.push_str(&format!("{name}=[value not shown]\n")),
        }
    }
    any.then_some(out)
}

/// [`mask_text`], with the key lines withheld from `what` named in
/// `not_shown`.
pub(crate) fn mask_noting(what: &str, text: &str, not_shown: &mut Vec<String>) -> String {
    let lines = withhold_keys(text).1;
    if lines > 0 {
        let (noun, verb) = if lines == 1 { ("line", "is") } else { ("lines", "are") };
        not_shown.push(format!("{what}: {lines} {noun} of private key material {verb} withheld"));
    }
    mask_text(text)
}

/// The shortest base64 line withheld from between key markers when what is
/// between them also holds other text.
const KEY_LINE: usize = 40;

/// The next `-----BEGIN ... PRIVATE KEY-----` in `text` that has its END, as
/// the ranges of what is between them.
fn next_key_body(text: &str, from: usize) -> Option<std::ops::Range<usize>> {
    let mut from = from;
    while let Some(at) = text[from..].find("-----BEGIN ").map(|at| from + at) {
        let label_at = at + "-----BEGIN ".len();
        from = label_at;
        let Some(label) = text[label_at..].find("-----").map(|end| &text[label_at..label_at + end]) else { continue };
        let is_key = (label.ends_with("PRIVATE KEY") || label.ends_with("PRIVATE KEY BLOCK"))
            && label.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ');
        if !is_key {
            continue;
        }
        let body = label_at + label.len() + "-----".len();
        if let Some(end) = text[body..].find(&format!("-----END {label}-----")) {
            return Some(body..body + end);
        }
    }
    None
}

/// Whether `core`, a line between key markers, is base64 and nothing else.
fn is_base64(core: &str) -> bool {
    !core.is_empty() && core.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// An armor header such as `Proc-Type: 4,ENCRYPTED`.
fn is_armor_header(core: &str) -> bool {
    core.split_once(": ").is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-'))
}

/// `body`, the text between two key markers, with its key material replaced,
/// and how many lines of it. Every other line stays. A line break may be
/// written `\n`, as in a key held in a JSON string.
fn withhold_body(body: &str) -> (String, usize) {
    // Each line as what precedes its core, the core, and what follows it.
    let parts: Vec<(&str, &str, &str)> = body
        .split_inclusive('\n')
        .flat_map(|line| line.split_inclusive("\\n"))
        .map(|piece| {
            let edge = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '>' | '|' | '#' | ',' | '\\');
            let text = piece.strip_suffix("\\n").unwrap_or(piece);
            let start = text.len() - text.trim_start_matches(edge).len();
            let core = text[start..].trim_end_matches(edge);
            (&piece[..start], core, &piece[start + core.len()..])
        })
        .collect();
    // A body of nothing but key-shaped lines is a key, short last line and all.
    let pure = parts.iter().all(|(_, core, _)| core.is_empty() || is_base64(core) || is_armor_header(core));
    let key = |core: &str| {
        let word = core.len() < 16 && core.bytes().all(|b| b.is_ascii_lowercase());
        is_base64(core) && !word && (pure || core.len() >= KEY_LINE)
    };
    let (mut out, mut withheld, mut i) = (String::new(), 0, 0);
    while i < parts.len() {
        let (before, core, after) = parts[i];
        if !key(core) {
            out.extend([before, core, after]);
            i += 1;
            continue;
        }
        let mut last = i;
        while parts.get(last + 1).is_some_and(|(_, core, _)| key(core)) {
            last += 1;
        }
        let count = last - i + 1;
        out.push_str(before);
        out.push_str(&format!("[withheld: {count} {} of private key material]", if count == 1 { "line" } else { "lines" }));
        out.push_str(parts[last].2);
        withheld += count;
        i = last + 1;
    }
    (out, withheld)
}

/// `text` with the material of each private key block replaced, and how
/// many lines of it. A BEGIN with no matching END hides nothing.
fn withhold_keys(text: &str) -> (String, usize) {
    let (mut out, mut copied, mut lines) = (String::with_capacity(text.len()), 0, 0);
    while let Some(body) = next_key_body(text, copied) {
        let (masked, withheld) = withhold_body(&text[body.clone()]);
        out.push_str(&text[copied..body.start]);
        out.push_str(&masked);
        lines += withheld;
        copied = body.end;
    }
    out.push_str(&text[copied..]);
    (out, lines)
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
        assert_eq!(
            mask_text(key),
            "a\n-----BEGIN OPENSSH PRIVATE KEY-----\n[withheld: 1 line of private key material]\n-----END OPENSSH PRIVATE KEY-----\nz\n"
        );
        let json = r#"{"k":"-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj\nAoIBAQC7VJTU\n-----END PRIVATE KEY-----\n"}"#;
        let masked = mask_text(json);
        assert!(!masked.contains("MIIEvQ") && !masked.contains("AoIBAQ") && masked.contains(r#"\n-----END PRIVATE KEY-----"#), "{masked}");
        let open = "# -----BEGIN RSA PRIVATE KEY-----\nrm -rf /work\n";
        assert_eq!(mask_text(open), open, "no END hides nothing");
    }
}
