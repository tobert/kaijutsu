use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::StreamExt;
use kaijutsu_types::kaishd::CommitEvidence;
use kaish_kernel::ast::{Expr, Stmt, StringPart, Value};
use regex::{Regex, RegexSet, RegexSetBuilder};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::Kernel;
use crate::mcp::CallContext;
use crate::vfs::{VfsError, VfsOps};

const MAX_POLICY_BYTES: usize = 16 * 1024;
const MAX_PATTERNS: usize = 64;
const INVALID_POLICY: &str = "nothing was run: invalid commit policy override";
const UNREADABLE_POLICY: &str = "nothing was run: could not read the commit policy override";
const INVALID_EVIDENCE: &str = "nothing was run: invalid commit inspection evidence";
const CANCELED: &str = "nothing was run: commit inspection was canceled";

static CREDENTIALS: LazyLock<RegexSet> = LazyLock::new(|| RegexSet::new([
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
    r"ghp_[A-Za-z0-9]{20,}",
    r"github_pat_[A-Za-z0-9_]{20,}",
    r"sk-ant-[A-Za-z0-9_-]{20,}",
    r"sk-proj-[A-Za-z0-9_-]{20,}",
    r"xox[bpoas]-[A-Za-z0-9-]{10,}",
    r"AKIA[0-9A-Z]{16}",
]).expect("valid built-in credential patterns"));
static TAILSCALE: LazyLock<Regex> = LazyLock::new(||
    Regex::new(r"(?i-u)[a-z0-9_.-]+\.ts\.net\b").expect("valid built-in hostname pattern"));

pub(super) async fn check(
    kernel: &Arc<Kernel>,
    _ctx: &CallContext,
    evidence: &CommitEvidence,
    cancel: &CancellationToken,
) -> Result<[u8; 32], String> {
    evidence.validate().map_err(|_| INVALID_EVIDENCE.to_owned())?;
    let policy = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CANCELED.into()),
        result = Policy::load(kernel) => result?,
    };
    policy.scan(evidence)?;
    if cancel.is_cancelled() {
        return Err(CANCELED.into());
    }
    Ok(policy.stamp)
}

pub(super) async fn stamp(kernel: &Kernel) -> Result<[u8; 32], String> {
    Ok(Policy::load(kernel).await?.stamp)
}

async fn read_override(kernel: &Kernel) -> Result<Option<Vec<u8>>, String> {
    let path = kaijutsu_types::paths::config_path("commit-guard.kai");
    let path = Path::new(&path);
    let vfs = kernel.vfs();
    let before = match vfs.getattr(path).await {
        Ok(attr) => attr,
        Err(err) if err.is_not_found() || matches!(err, VfsError::NoMountPoint(_)) => return Ok(None),
        Err(_) => return Err(UNREADABLE_POLICY.into()),
    };
    if !before.kind.is_file() || before.size > MAX_POLICY_BYTES as u64 {
        return Err(INVALID_POLICY.into());
    }
    let mut source = Vec::with_capacity(before.size as usize);
    let mut stream = vfs.open_read_stream(path);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| UNREADABLE_POLICY.to_owned())?;
        if chunk.len() > MAX_POLICY_BYTES - source.len() {
            return Err(INVALID_POLICY.into());
        }
        source.extend_from_slice(&chunk);
    }
    let after = vfs.getattr(path).await.map_err(|_| UNREADABLE_POLICY.to_owned())?;
    if !after.kind.is_file() || after.size != source.len() as u64
        || before.size != after.size || before.generation != after.generation
    {
        return Err(UNREADABLE_POLICY.into());
    }
    Ok(Some(source))
}

#[derive(Default)]
struct Options {
    internal: RegexSet,
    private: RegexSet,
    deny_emails: RegexSet,
    require_attribution: bool,
}

impl Options {
    fn parse(source: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(source).map_err(|_| INVALID_POLICY.to_owned())?;
        if text.contains('\0') {
            return Err(INVALID_POLICY.into());
        }
        // Parse the documented kaish assignments, but never run a script or
        // import a context's environment. Even interpreter tracing can carry source.
        let program = kaish_kernel::parser::parse(text).map_err(|_| INVALID_POLICY.to_owned())?;
        let mut options = Self::default();
        for stmt in program.statements {
            let assign = match stmt {
                Stmt::Empty => continue,
                Stmt::Assignment(assign) if !assign.local && assign.path.segments.len() == 1 => assign,
                _ => return Err(INVALID_POLICY.into()),
            };
            let value = literal(&assign.value).filter(|s| !s.contains('\0'))
                .ok_or_else(|| INVALID_POLICY.to_owned())?;
            match assign.name() {
                "KJ_COMMIT_INTERNAL_REMOTES" => options.internal = patterns(&value)?,
                "KJ_COMMIT_PRIVATE_PATTERNS" => options.private = patterns(&value)?,
                "KJ_COMMIT_DENY_EMAILS" => options.deny_emails = patterns(&value)?,
                "KJ_COMMIT_REQUIRE_ATTRIBUTION" => options.require_attribution = boolean(&value)?,
                // The legacy knobs are recognized, never applied or shown.
                "KJ_COMMIT_ATTRIBUTION_HINT" => {}
                "KJ_COMMIT_ALLOW_NO_VERIFY" => { boolean(&value)?; }
                _ => return Err(INVALID_POLICY.into()),
            }
        }
        Ok(options)
    }

    fn is_internal(&self, remotes: &str) -> Result<bool, String> {
        let mut all_internal = !remotes.is_empty();
        for row in remotes.split_terminator('\n') {
            let (name, target) = row.split_once('\t').ok_or_else(|| INVALID_EVIDENCE.to_owned())?;
            let url = target.strip_suffix(" (fetch)").or_else(|| target.strip_suffix(" (push)"))
                .ok_or_else(|| INVALID_EVIDENCE.to_owned())?;
            if name.is_empty() || name.chars().any(char::is_whitespace)
                || url.trim().is_empty() || url.trim() != url
                || name.chars().chain(url.chars()).any(char::is_control)
            {
                return Err(INVALID_EVIDENCE.into());
            }
            // A display name or one internal fetch URL cannot exempt a public push.
            all_internal &= self.internal.is_match(url);
        }
        Ok(all_internal)
    }
}

fn literal(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Literal(Value::String(s)) => Some(s.clone()),
        Expr::Interpolated(parts) => {
            let mut value = String::new();
            for part in parts {
                let StringPart::Literal(s) = part else { return None };
                value.push_str(s);
            }
            Some(value)
        }
        _ => None,
    }
}

fn boolean(value: &str) -> Result<bool, String> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(INVALID_POLICY.into()),
    }
}

fn patterns(value: &str) -> Result<RegexSet, String> {
    let patterns: Vec<_> = value.lines().map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .take(MAX_PATTERNS + 1).collect();
    if patterns.len() > MAX_PATTERNS {
        return Err(INVALID_POLICY.into());
    }
    RegexSetBuilder::new(patterns).case_insensitive(true).size_limit(1024 * 1024)
        .build().map_err(|_| INVALID_POLICY.into())
}

struct Policy {
    options: Options,
    home: String,
    stamp: [u8; 32],
}

impl Policy {
    async fn load(kernel: &Kernel) -> Result<Self, String> {
        // Process HOME is host configuration, not a value from the call or provider.
        let home = std::env::var("HOME").ok().filter(|s| {
            let path = Path::new(s);
            path.is_absolute() && path.file_name().is_some() && !s.chars().any(char::is_control)
                && path.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        }).ok_or_else(|| "nothing was run: kernel home is unavailable for commit inspection".to_owned())?;
        let home = Path::new(&home).components().collect::<PathBuf>()
            .into_os_string().into_string()
            .map_err(|_| "nothing was run: kernel home is unavailable for commit inspection".to_owned())?;
        let source = read_override(kernel).await?;
        let options = match &source {
            Some(bytes) => Options::parse(bytes)?,
            None => Options::default(),
        };
        let mut hash = Sha256::new();
        hash.update(b"kaijutsu commit policy v1\0");
        hash.update(home.as_bytes());
        hash.update([0, u8::from(source.is_some())]);
        if let Some(bytes) = source {
            hash.update(bytes);
        }
        Ok(Self { options, home, stamp: hash.finalize().into() })
    }

    fn scan(&self, evidence: &CommitEvidence) -> Result<(), String> {
        let emails = [&evidence.author_email, &evidence.committer_email];
        if emails.iter().any(|email| email.is_empty() || email.chars().any(char::is_whitespace)) {
            return Err(INVALID_EVIDENCE.into());
        }
        let internal = self.options.is_internal(&evidence.remotes)?;
        for (text, location) in [
            (&evidence.added, "staged additions"),
            (&evidence.message, "commit message"),
            (&evidence.remotes, "remote metadata"),
            (&evidence.author_email, "author email"),
            (&evidence.committer_email, "committer email"),
        ] {
            if CREDENTIALS.is_match(text) {
                return Err(format!("nothing was run: potential credential in {location}"));
            }
            if contains_home(text, &self.home) {
                return Err(format!("nothing was run: local home path in {location}"));
            }
        }
        if !internal {
            if [&evidence.added, &evidence.message].iter().any(|text| has_private_hostname(text)) {
                return Err("nothing was run: non-example Tailscale hostname in commit content".into());
            }
            if self.options.private.is_match(&evidence.message)
                || (!self.options.private.is_empty()
                    && evidence.added.lines().any(|line| self.options.private.is_match(line)))
            {
                return Err("nothing was run: commit content matches a private pattern".into());
            }
            if emails.iter().any(|email| self.options.deny_emails.is_match(email)) {
                return Err("nothing was run: commit email is denied by the commit policy".into());
            }
        }
        if self.options.require_attribution && !has_attribution_trailer(&evidence.message) {
            return Err("nothing was run: commit attribution is required; add a Co-Authored-By or Assisted-by trailer".into());
        }
        Ok(())
    }
}

fn has_attribution_trailer(message: &str) -> bool {
    // Read the final run of trailer lines, without requiring a blank line
    // between the first trailer and a preceding Kaijutsu tagline.
    for line in message.trim_end().lines().rev() {
        let Some((key, value)) = line.split_once(':') else { break };
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            break;
        }
        if (key.eq_ignore_ascii_case("Co-Authored-By") || key.eq_ignore_ascii_case("Assisted-by"))
            && !value.trim().is_empty()
        {
            return true;
        }
    }
    false
}

fn contains_home(text: &str, home: &str) -> bool {
    text.match_indices(home).any(|(at, _)| {
        text[at + home.len()..].chars().next().is_none_or(|c| {
            !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.')
        })
    })
}

fn has_private_hostname(text: &str) -> bool {
    const EXAMPLE: &str = ".example.ts.net";
    TAILSCALE.find_iter(text).any(|host| {
        let host = host.as_str();
        !host.len().checked_sub(EXAMPLE.len()).and_then(|at| host.get(at..))
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(EXAMPLE))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::kaishd::CommitFingerprint;
    use kaijutsu_types::paths::CONFIG_ROOT;

    const OVERRIDE: &str = r#"# Only matching destinations qualify as internal.
KJ_COMMIT_INTERNAL_REMOTES="^ssh://git@forge\\.example/restricted/"
KJ_COMMIT_PRIVATE_PATTERNS="^first-marker$
# Ignore comments inside newline-separated pattern lists.
^second\\.marker$"
KJ_COMMIT_DENY_EMAILS="@private\\.example$"
KJ_COMMIT_REQUIRE_ATTRIBUTION="true"
KJ_COMMIT_ATTRIBUTION_HINT='fixture-attribution-hint'
KJ_COMMIT_ALLOW_NO_VERIFY="false"
"#;

    struct Fixture {
        kernel: Arc<Kernel>,
        config: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let kernel = Arc::new(Kernel::new_ephemeral("commit-policy").await);
            let config = tempfile::tempdir().expect("temporary kernel config");
            assert!(kernel.mount(CONFIG_ROOT, crate::vfs::LocalBackend::new(config.path())).await);
            Self { kernel, config }
        }

        fn write(&self, source: impl AsRef<[u8]>) {
            std::fs::write(self.config.path().join("commit-guard.kai"), source)
                .expect("write fixture policy");
        }

        async fn inspect(&self, evidence: &CommitEvidence) -> Result<[u8; 32], String> {
            check(&self.kernel, &CallContext::test(), evidence, &CancellationToken::new()).await
        }
    }

    fn remote(fetch: &str, push: &str) -> String {
        format!("origin\t{fetch} (fetch)\norigin\t{push} (push)\n")
    }

    fn evidence() -> CommitEvidence {
        CommitEvidence {
            fingerprint: CommitFingerprint { version: 1, digest: [1; 32] },
            added: "endpoint = gateway.example.ts.net\nfile = /work/project/readme\n".into(),
            message: "Update fixture\n\nCo-Authored-By: Test Player <player@project.example>\n".into(),
            remotes: remote("https://forge.example/public/repo", "https://forge.example/public/repo"),
            author_email: "author@project.example".into(),
            committer_email: "committer@project.example".into(),
        }
    }

    fn assert_redacted(refusal: &str, category: &str, private: &[&str]) {
        assert!(refusal.contains(category), "expected refusal category {category}");
        assert!(private.iter().all(|value| !refusal.contains(value)), "refusal exposed private input");
    }

    #[tokio::test]
    async fn accepts_clean_evidence_and_stamps_exact_policy_bytes() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let inspected = f.inspect(&evidence()).await.expect("accept clean evidence with literal override");
        assert_eq!(stamp(&f.kernel).await.expect("read fixture policy"), inspected);
        f.write(format!("{OVERRIDE}\n# Edited fixture.\n"));
        assert_ne!(stamp(&f.kernel).await.expect("reread fixture policy"), inspected);
    }

    #[tokio::test]
    async fn refuses_credential_in_middle_of_large_staged_additions() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let marker = format!("{}{}_{}", "gh", "p", "A".repeat(28));
        let pad = "unchanged fixture filler\n".repeat(16_000);
        assert!(pad.len() > 321 * 1024);
        let mut commit = evidence();
        commit.added = format!("{pad}+++ {marker}\n{pad}");
        let reason = f.inspect(&commit).await.expect_err("refuse credential beyond preview");
        assert_redacted(&reason, "credential", &[&marker]);
    }

    #[tokio::test]
    async fn parses_multiline_literals_and_treats_mixed_remotes_as_public() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let mut commit = evidence();
        let internal = "ssh://git@forge.example/restricted/repo";
        let public = "https://forge.example/public/repo";
        for staged in ["first-marker", "SECOND.marker"] {
            commit.added = format!("{staged}\n");
            commit.remotes = remote(internal, public);
            let reason = f.inspect(&commit).await.expect_err("mixed fetch and push must not exempt private content");
            assert_redacted(&reason, "private pattern", &[staged, "second\\.marker", internal, public]);
            commit.remotes = remote(internal, internal);
            assert!(f.inspect(&commit).await.is_ok(), "all destinations are internal");
        }
    }

    #[tokio::test]
    async fn applies_public_email_policy_to_both_identities() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let email = "player@private.example";
        for author in [false, true] {
            let mut commit = evidence();
            if author { commit.author_email = email.into(); } else { commit.committer_email = email.into(); }
            let reason = f.inspect(&commit).await.expect_err("check both commit identities");
            assert_redacted(&reason, "email", &[email, "private.example"]);
        }
    }

    #[tokio::test]
    async fn requires_attribution_without_printing_the_configured_hint() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let mut commit = evidence();
        commit.message = "Update fixture\n".into();
        let reason = f.inspect(&commit).await.expect_err("require attribution");
        assert_redacted(&reason, "attribution", &["fixture-attribution-hint"]);
    }

    #[tokio::test]
    async fn accepts_a_final_attribution_trailer_with_or_without_a_tagline() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let mut commit = evidence();
        for message in [
            "Update fixture\n\nAssisted-by: Test Guide <guide@project.example>\n",
            "Update fixture\n\nDocument the change.\n\n🦖 ╰(°▽°)╯ 会術 · Test Pair\nCo-Authored-By: Test Player <player@project.example>\nCo-Authored-By: Test Guide <guide@project.example>\n",
        ] {
            commit.message = message.into();
            assert!(f.inspect(&commit).await.is_ok(), "accept a final nonempty attribution trailer");
        }
    }

    #[tokio::test]
    async fn rejects_attribution_markers_that_are_not_nonempty_final_trailers() {
        let f = Fixture::new().await;
        f.write(OVERRIDE);
        let mut commit = evidence();
        for (shape, message) in [
            ("body marker", "Update fixture\n\nCo-Authored-By: Test Player <player@project.example>\n\nMore implementation notes.\n"),
            ("bare example", "Update fixture\n\nExample:\nAssisted-by: Test Guide <guide@project.example>\nThis example describes the syntax.\n"),
            ("quoted example", "Update fixture\n\n> Co-Authored-By: Test Player <player@project.example>\n\nMore implementation notes.\n"),
            ("empty marker", "Update fixture\n\nCo-Authored-By:\n"),
        ] {
            commit.message = message.into();
            let reason = f.inspect(&commit).await.expect_err(shape);
            assert_redacted(&reason, "attribution", &["fixture-attribution-hint", "@project.example"]);
        }
    }

    #[tokio::test]
    async fn denies_invalid_override_instead_of_using_defaults() {
        let f = Fixture::new().await;
        for source in [
            &b"KJ_COMMIT_PRIVATE_PATTERNS='[fixture-invalid-pattern'\n"[..],
            b"KJ_COMMIT_REQUIRE_ATTRIBUTION='fixture-invalid-option'\n",
            b"KJ_COMMIT_PRIVATE_PATTERNS=\"$HOME\"\n",
            b"KJ_COMMIT_PRIVATE_PATTERNS=\"$(echo fixture-substitution)\"\n",
            b"KJ_COMMIT_PRIVATE_PATTERNS='fixture-unclosed\n",
            b"KJ_COMMIT_PRIVATE_PATTERNS='\xff'\n",
        ] {
            f.write(source);
            let reason = f.inspect(&evidence()).await.expect_err("deny invalid policy");
            assert_redacted(&reason, "commit policy", &["fixture-", "$HOME"]);
        }
    }
}
