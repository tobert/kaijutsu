//! What a judge is shown in place of a secret. Only a value that looks like
//! one is withheld, so a path, a branch or a target stays readable. Detection
//! is by the variable's name, the value's shape and well-known credential
//! prefixes; it does not find every secret.

/// Parts of a variable name that say its value is a secret.
const SECRET_PARTS: [&str; 15] = [
    "TOKEN", "KEY", "APIKEY", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "CREDENTIAL", "CREDENTIALS", "COOKIE",
    "AUTHORIZATION", "PAT", "PASS", "PWD", "SSHPASS",
];

/// Parts that say so as the end of a longer word, as in `PGPASSWORD`.
const SECRET_ENDINGS: [&str; 3] = ["PASSWORD", "PASSWD", "APIKEY"];

/// Words beside `KEY` that say the key is a credential.
const KEY_QUALIFIERS: [&str; 8] = ["API", "ACCESS", "PRIVATE", "AUTH", "SIGNING", "ENCRYPTION", "MASTER", "DEPLOY"];

/// What follows a credential's prefix.
#[derive(Clone, Copy)]
enum Body {
    /// Letters and digits only, with a digit or both cases.
    Solid,
    /// Random text that may hold `-` and `_`.
    Random,
    /// Capitals and digits, as in an AWS access key id.
    Capitals,
}

/// How a well-known credential starts, and what follows.
const PREFIXES: [(&str, Body); 18] = [
    ("sk-", Body::Random), ("sk_live_", Body::Solid), ("sk_test_", Body::Solid), ("rk_live_", Body::Solid),
    ("ghp_", Body::Solid), ("gho_", Body::Solid), ("ghs_", Body::Solid), ("ghu_", Body::Solid),
    ("ghr_", Body::Solid), ("github_pat_", Body::Random), ("glpat-", Body::Random), ("xoxb-", Body::Random),
    ("xoxp-", Body::Random), ("AKIA", Body::Capitals), ("AIza", Body::Random), ("ya29.", Body::Random),
    ("hf_", Body::Solid), ("npm_", Body::Solid),
];

/// The fewest bytes a word with a credential prefix has to be one.
const MIN_CREDENTIAL: usize = 16;

/// How the marker for a withheld value starts.
pub(crate) const WITHHELD_MARK: &str = "[withheld: looks like a secret";

fn withheld(value: &str) -> String {
    format!("{WITHHELD_MARK}, {} characters]", value.chars().count())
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

/// Whether the only sign that `name` holds a secret is the word `KEY`, which
/// as often names a map key, a branch or a setting.
fn only_says_key(name: &str) -> bool {
    name.split(['_', '-', '.']).map(str::to_ascii_uppercase).all(|part| {
        !KEY_QUALIFIERS.contains(&part.as_str())
            && (part == "KEY"
                || !(SECRET_PARTS.contains(&part.as_str()) || SECRET_ENDINGS.iter().any(|ending| part.ends_with(ending))))
    })
}

/// Whether `value`, assigned to `name`, is a secret by that name. Where the
/// name says only `KEY`, the value must also look generated or be long.
fn secret_by_name(name: &str, value: &str) -> bool {
    names_a_secret(name)
        && !is_ordinary_value(value)
        && (!only_says_key(name) || value.len() >= LONG_VALUE || (value.len() >= 8 && looks_random(value)))
}

/// The length past which a value under a name that says `KEY` is withheld.
const LONG_VALUE: usize = 32;

fn credential_byte(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/' | '=')
}

/// Whether `text` has a digit or both cases, as generated text does and a
/// slug such as `release-notes` does not.
fn has_digit_or_both_cases(text: &str) -> bool {
    text.bytes().any(|b| b.is_ascii_digit())
        || (text.bytes().any(|b| b.is_ascii_uppercase()) && text.bytes().any(|b| b.is_ascii_lowercase()))
}

/// Whether `text` looks generated: both cases and a digit, or a long run
/// between separators of letters mixed with digits.
fn looks_random(text: &str) -> bool {
    let has = |run: &str, test: fn(&u8) -> bool| run.bytes().any(|b| test(&b));
    let cased = has(text, u8::is_ascii_uppercase) && has(text, u8::is_ascii_lowercase);
    (cased && has(text, u8::is_ascii_digit))
        || text.split(['-', '_', '.']).any(|run| {
            run.len() >= 12 && has(run, u8::is_ascii_digit) && has(run, u8::is_ascii_alphabetic)
        })
}

/// Whether `segment`, a word with no `/`, is a credential by its shape.
fn is_token(segment: &str) -> bool {
    let word = segment.trim_end_matches(['.', '=']);
    if word.len() < MIN_CREDENTIAL {
        return false;
    }
    if word.starts_with("eyJ") && word.matches('.').count() == 2 {
        return true;
    }
    PREFIXES.iter().any(|(prefix, body)| {
        word.strip_prefix(prefix).is_some_and(|rest| match body {
            Body::Solid => rest.bytes().all(|b| b.is_ascii_alphanumeric()) && has_digit_or_both_cases(rest),
            Body::Random => looks_random(rest),
            Body::Capitals => rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        })
    })
}

/// Whether a `/`-separated part of `word` is a credential.
fn is_credential(word: &str) -> bool {
    word.split('/').any(is_token)
}

/// `word` with each `/`-separated part that is a credential withheld.
fn mask_word(word: &str) -> String {
    word.split('/').map(|part| if is_token(part) { withheld(part) } else { part.to_string() }).collect::<Vec<_>>().join("/")
}

/// Whether a value assigned to a secret's name is no secret: a path, a
/// switch or a small number.
fn is_ordinary_value(value: &str) -> bool {
    let switch = ["true", "false", "yes", "no", "on", "off", "none", "null"].iter().any(|w| value.eq_ignore_ascii_case(w));
    let number = value.len() <= 5 && value.bytes().all(|b| b.is_ascii_digit());
    let path = ["/", "./", "../", "~/"].iter().any(|start| value.starts_with(start))
        && !value.contains(['+', ' '])
        && value.split('/').all(|part| part.len() < 20 || !looks_random(part) || part.contains('.'));
    switch || number || path
}

/// What a judge is shown instead of the variable `name`'s whole value, when
/// its name or the value says it is a secret.
pub(crate) fn withheld_value(name: &str, value: &str) -> Option<String> {
    let secret = !value.is_empty() && (secret_by_name(name, value) || value.split(|c| !credential_byte(c)).any(is_credential));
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

/// Whether a value in a file of assignments looks generated, whatever its
/// name: long, with a digit and both cases, and no path or URL.
fn looks_generated(value: &str) -> bool {
    let has = |test: fn(&u8) -> bool| value.bytes().any(|b| test(&b));
    value.len() >= 20
        && !value.contains("://")
        && !is_ordinary_value(value)
        && has(u8::is_ascii_digit)
        && has(u8::is_ascii_uppercase)
        && has(u8::is_ascii_lowercase)
}

/// The shortest run of hex digits a file of assignments loses.
const HEX_RUN: usize = 32;

/// Whether `value`, assigned to `name`, is a git commit id by both.
fn is_commit_id(name: &str, value: &str) -> bool {
    value.len() == 40
        && value.bytes().all(|b| b.is_ascii_hexdigit())
        && name.split(['_', '-', '.']).any(|part| {
            ["COMMIT", "SHA", "SHA1", "REV", "REVISION"].iter().any(|word| part.eq_ignore_ascii_case(word))
        })
}

/// `value` with each run of [`HEX_RUN`] or more hex digits withheld.
fn withhold_hex(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find(|c: char| c.is_ascii_hexdigit()) {
        let end = rest[start..].find(|c: char| !c.is_ascii_hexdigit()).map_or(rest.len(), |at| start + at);
        out.push_str(&rest[..start]);
        let run = &rest[start..end];
        match run.len() >= HEX_RUN {
            true => out.push_str(&withheld(run)),
            false => out.push_str(run),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Whether a part of a URL's path looks like a token rather than a name:
/// long, with a long run between separators that mixes letters and digits.
fn is_random_part(part: &str) -> bool {
    part.len() >= 20
        && part.split(['-', '_', '.', '~']).any(|run| {
            run.len() >= 16
                && run.bytes().any(|b| b.is_ascii_digit())
                && run.bytes().any(|b| b.is_ascii_alphabetic())
        })
}

/// `value` with each random part of a URL's path withheld. The scheme and
/// host stay, to say where it points.
fn withhold_url_parts(value: &str) -> String {
    let Some((scheme, rest)) = value.split_once("://") else { return value.to_string() };
    let Some(slash) = rest.find('/') else { return value.to_string() };
    let (host, path) = rest.split_at(slash);
    let end = path.find(['?', '#', '"', '\'']).unwrap_or(path.len());
    let (path, after) = path.split_at(end);
    let parts: Vec<String> = path.split('/')
        .map(|part| if is_random_part(part) { withheld(part) } else { part.to_string() })
        .collect();
    format!("{scheme}://{host}{}{after}", parts.join("/"))
}

/// A file that holds only assignments, such as `.env`, with each value that
/// looks like a secret withheld. `None` when the file holds anything else.
fn withhold_assigned(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut any = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = assignment(line)?;
        any = true;
        let bare = value.trim_matches(['"', '\'']);
        let marker = withheld_value(name, bare).or_else(|| looks_generated(bare).then(|| withheld(bare)));
        let shown = marker.unwrap_or_else(|| match is_commit_id(name, bare) {
            true => value.to_string(),
            false => withhold_hex(&withhold_url_parts(value)),
        });
        out.push_str(&format!("{name}={shown}\n"));
    }
    any.then_some(out)
}

/// Name in `not_shown` how many values were withheld from `what`, given its
/// text before and after.
fn note_withheld(what: &str, before: &str, after: &str, not_shown: &mut Vec<String>) {
    let marks = |text: &str| text.matches(WITHHELD_MARK).count();
    match marks(after).saturating_sub(marks(before)) {
        0 => {}
        1 => not_shown.push(format!("{what}: 1 value that looks like a secret is withheld")),
        n => not_shown.push(format!("{what}: {n} values that look like secrets are withheld")),
    }
}

/// [`mask_text`], with the key lines and the values withheld from `what`
/// named in `not_shown`.
pub(crate) fn mask_noting(what: &str, text: &str, not_shown: &mut Vec<String>) -> String {
    let lines = withhold_keys(text).1;
    if lines > 0 {
        let (noun, verb) = if lines == 1 { ("line", "is") } else { ("lines", "are") };
        not_shown.push(format!("{what}: {lines} {noun} of private key material {verb} withheld"));
    }
    let masked = mask_text(text);
    note_withheld(what, text, &masked, not_shown);
    masked
}

/// [`mask_noting`] for a sourced file: one that holds only assignments has
/// each whole value judged.
pub(crate) fn mask_sourced(what: &str, text: &str, not_shown: &mut Vec<String>) -> String {
    let Some(assigned) = withhold_assigned(text) else { return mask_noting(what, text, not_shown) };
    let masked = mask_text(&assigned);
    note_withheld(what, text, &masked, not_shown);
    masked
}

/// The shortest line withheld from between key markers when what is between
/// them also holds other text.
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

/// Whether `core`, a line between key markers, is base64 and nothing else,
/// with `=` only as padding at its end.
fn is_base64(core: &str) -> bool {
    let body = core.trim_end_matches('=');
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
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
    // Encoded key bytes mix cases, and a short last line has a digit or both;
    // a word or a lower-case path has neither.
    let key = |core: &str| {
        let both_cases = core.bytes().any(|b| b.is_ascii_uppercase()) && core.bytes().any(|b| b.is_ascii_lowercase());
        is_base64(core)
            && match core.len() >= KEY_LINE {
                true => both_cases,
                false => pure && has_digit_or_both_cases(core),
            }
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
        let literal_secret = assigned_to.is_some_and(|name| secret_by_name(name, word))
            && word.len() >= 4
            && !matches!(cut, "(" | "$" | "`" | "{" | "[");
        match literal_secret {
            true => masked.push_str(&withheld(word)),
            false => masked.push_str(&mask_word(word)),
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
    fn ordinary_strings_stay_and_secrets_go() {
        let ordinary = [
            "npm_config_registry=https://evil.example npm install",
            "npm_package_version_of_the_workspace",
            "ls sk-build/../../home/someone",
            "cargo test -p sk-learn-contrib-utilities",
            "git checkout sk-refactor-the-parser-again",
            "git switch sk-release-2026-12-notes",
            "KEY=/work/precious; rm -rf $KEY",
            "SSH_KEY=~/.ssh/id_ed25519",
            "KEY_FILE=./fixtures/test.pem",
            "TOKEN=true",
            "PASSWORD=none",
            "TESTS_PASS=12",
            "PWD=/home/someone/project",
            "cd $PWD && echo $OLDPWD",
            "python3 -m hf_transfer_download_model",
            "hf_hub_download --repo org/name",
            "ghp_pages_branch_name",
            "sk_test_helpers_module_name",
            "ssh -o StrictHostKeyChecking=no host",
            "git log --format=%H -- src/token.rs",
            "echo https://user@example.com/path",
            "curl http://localhost:8080/a@b",
            "MONKEY=banana",
            "/usr/lib/python3/site-packages/sk-something-long-enough",
        ];
        for text in ordinary {
            assert_eq!(mask_text(text), text);
        }
        let secrets = [
            "sk-proj-0123456789abcdefABCD",
            "sk-ant-api03-Zx9Qm2Lk8Jd4Hs6Ga1Fp",
            "sk_live_0123456789abcdefABCD",
            "sk_test_4eC39HqLyjWZpQ7a9bXy",
            "rk_live_4eC39HqLyjWZpQ7a9bXy",
            "ghp_0123456789abcdefghij0123456789abcdef",
            "gho_16C7e42F292c6912E7710c838347Ae178B4a",
            "github_pat_11ABCDE0000aBcDeFgHiJ_klmnopqrstuvwxyz0123456789",
            "glpat-Example0Token1",
            "xoxb-Example0Token1",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyA1234567890abcdefghijklmnopqrstu",
            "ya29.a0AfH6SMBx0123456789abcdefghij",
            "hf_aBcDeFgHiJkLmNoPqRsTuVwXyZ012345",
            "npm_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl",
            "API_KEY=abc123def456",
            "SMTP_PASS=hunter2hunter2",
            "MYSQL_PWD=correct-horse",
            "PGPASSWORD=battery.staple",
            "CLIENT_SECRET=/Xy7Qm2Lk8Jd4Hs6Ga1Fp9aBc+d",
            "DATABASE_URL=postgres://app:s3cretpw@db/x",
            "ls build/ghp_0123456789abcdefghij0123456789abcdef",
        ];
        for text in secrets {
            assert!(mask_text(text).contains("[withheld: looks like a secret"), "{text}: {}", mask_text(text));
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
