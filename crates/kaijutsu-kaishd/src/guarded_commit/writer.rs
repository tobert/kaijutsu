use std::sync::Arc;
use std::time::Instant;

use gix_object::{Find, FindHeader, Kind, ObjectRef};
use kaijutsu_types::kaishd::{Reject, RejectReason, RunKaishReply, RunOutcome, Termination};
use kaish_kernel::KernelBackend;
use kaish_kernel::tools::{ExecContext, Tool, ToolArgs};
use kaish_tools_git::{GitConfig, GitHooks, HookContext, HookError, HookOutput, Identity, RefTransactionState, RefUpdate, RewritePolicy, RewrittenCommit, Verb};
use kaish_types::Value;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::mounts::Workspace;

use super::{Candidate, metadata};

const UNBORN: &str = "0000000000000000000000000000000000000000";
const MAX_COMMIT_OBJECT_BYTES: u64 = 128 * 1024;

#[derive(Default)]
enum Progress {
    #[default]
    BeforeRef,
    Veto(Veto),
    Prepared(String),
    Committed(String),
}

enum Veto {
    Refused(String),
    Stopped(Termination),
}

struct Guard {
    expected: Candidate,
    cancel: CancellationToken,
    deadline: Instant,
    progress: Mutex<Progress>,
}

fn stopped(cancel: &CancellationToken, deadline: Instant) -> Option<Termination> {
    if cancel.is_cancelled() {
        Some(Termination::Canceled)
    } else if Instant::now() >= deadline {
        Some(Termination::TimedOut)
    } else {
        None
    }
}

impl Guard {
    fn veto(&self, reason: &str) -> HookError {
        *self.progress.lock() = Progress::Veto(Veto::Refused(reason.into()));
        HookError::new(reason)
    }

    fn check_stop(&self) -> Result<(), HookError> {
        if let Some(termination) = stopped(&self.cancel, self.deadline) {
            *self.progress.lock() = Progress::Veto(Veto::Stopped(termination));
            return Err(HookError::new("guarded commit stopped before the ref update"));
        }
        Ok(())
    }

    fn check_context(&self, ctx: &HookContext<'_>) -> Result<(), HookError> {
        self.check_stop()?;
        let repo = &self.expected.repo;
        if ctx.git_dir != repo.git_dir || ctx.worktree != Some(repo.root.as_path()) {
            return Err(self.veto("the commit repository changed"));
        }
        if ctx.no_verify || !ctx.hooks_present.is_empty() {
            return Err(self.veto("guarded commit cannot skip or run native Git hooks"));
        }
        if ctx.tree != Some(self.expected.tree.as_str()) {
            return Err(self.veto("the staged tree changed"));
        }
        Ok(())
    }

    fn check_object(&self, new: &str) -> Result<(), HookError> {
        // The writer synced the object before Prepared. Verify what will be
        // published, not what argv or the repository config said to write.
        let unreadable = || self.veto("could not verify the pending commit object");
        let id = gix_index::hash::ObjectId::from_hex(new.as_bytes()).map_err(|_| unreadable())?;
        let repo = &self.expected.repo;
        let odb = gix_odb::at(repo.common_dir.join("objects")).map_err(|_| unreadable())?;
        let header = odb.try_header(&id).map_err(|_| unreadable())?.ok_or_else(unreadable)?;
        if header.kind != Kind::Commit || header.size > MAX_COMMIT_OBJECT_BYTES {
            return Err(unreadable());
        }
        let mut buf = Vec::new();
        let data = odb.try_find(&id, &mut buf).map_err(|_| unreadable())?.ok_or_else(unreadable)?;
        if data.kind != Kind::Commit || data.data.len() as u64 != header.size
            || gix_object::compute_hash(gix_index::hash::Kind::Sha1, Kind::Commit, data.data)
                .map_err(|_| unreadable())? != id
        {
            return Err(unreadable());
        }
        let ObjectRef::Commit(commit) = data.decode().map_err(|_| unreadable())? else {
            return Err(unreadable());
        };
        if commit.encoding.is_some() || !commit.extra_headers.is_empty() {
            return Err(unreadable());
        }
        let tree: &[u8] = commit.tree.as_ref();
        if tree != self.expected.tree.as_bytes() {
            return Err(self.veto("the staged tree changed"));
        }
        let parents = commit.parents.iter().map(|parent| -> &[u8] { parent.as_ref() });
        if !parents.eq(repo.old.iter().map(String::as_bytes)) {
            return Err(self.veto("the commit target changed"));
        }
        let message: &[u8] = commit.message.as_ref();
        if message != self.expected.message.as_bytes() {
            return Err(self.veto("the commit message changed"));
        }
        let author = commit.author().map_err(|_| unreadable())?;
        let committer = commit.committer().map_err(|_| unreadable())?;
        if !identity_matches(author.name.as_ref(), author.email.as_ref(), &repo.author)
            || !identity_matches(committer.name.as_ref(), committer.email.as_ref(), &repo.committer)
        {
            return Err(self.veto("the commit identity changed"));
        }
        Ok(())
    }
}

fn identity_matches(name: &[u8], email: &[u8], expected: &Identity) -> bool {
    name == expected.name().as_bytes() && email == expected.email().as_bytes()
}

impl GitHooks for Guard {
    fn pre_commit(&self, ctx: &HookContext<'_>) -> Result<HookOutput, HookError> {
        self.check_context(ctx)?;
        Ok(HookOutput::none())
    }

    fn commit_msg(&self, ctx: &HookContext<'_>, message: &mut String) -> Result<HookOutput, HookError> {
        self.check_context(ctx)?;
        if *message != self.expected.message {
            return Err(self.veto("the commit message changed"));
        }
        Ok(HookOutput::none())
    }

    fn reference_transaction(
        &self,
        ctx: &HookContext<'_>,
        state: RefTransactionState,
        updates: &[RefUpdate],
    ) -> Result<HookOutput, HookError> {
        match state {
            RefTransactionState::Preparing | RefTransactionState::Prepared => {
                self.check_context(ctx)?;
                let repo = &self.expected.repo;
                // The writer names HEAD in Preparing even when it will move
                // a branch. Prepared names the actual ref, before locking it.
                let name = if state == RefTransactionState::Preparing { "HEAD" } else { repo.head_ref.as_str() };
                let [update] = updates else { return Err(self.veto("the commit target changed")) };
                if update.name != name || update.old != repo.old.as_deref().unwrap_or(UNBORN) {
                    return Err(self.veto("the commit target changed"));
                }
                if state == RefTransactionState::Prepared {
                    metadata::check_hooks(repo).map_err(|reason| self.veto(&reason))?;
                    self.check_object(&update.new)?;
                    self.check_stop()?;
                    // After this callback, the writer locks and checks HEAD
                    // for an attached branch and compares the old ref under
                    // the ref transaction lock.
                    *self.progress.lock() = Progress::Prepared(update.new.clone());
                }
            }
            RefTransactionState::Committed => {
                let mut progress = self.progress.lock();
                if let ([update], Progress::Prepared(id)) = (updates, &*progress)
                    && &update.new == id && update.name == self.expected.repo.head_ref
                {
                    *progress = Progress::Committed(update.new.clone());
                }
            }
            // If Prepared passed but the writer reports an error, do not
            // infer from Aborted alone that no filesystem mutation happened.
            RefTransactionState::Aborted => {}
            _ => return Err(self.veto("unexpected Git ref transaction state")),
        }
        Ok(HookOutput::none())
    }

    fn post_commit(&self, _: &HookContext<'_>, _: &str) -> HookOutput { HookOutput::none() }

    fn post_checkout(&self, _: &HookContext<'_>, _: &str, _: &str, _: bool) -> HookOutput { HookOutput::none() }

    fn post_rewrite(&self, _: &HookContext<'_>, _: &str, _: &[RewrittenCommit]) -> HookOutput { HookOutput::none() }
}

fn rejected(reason: impl Into<String>) -> RunKaishReply {
    RunKaishReply::Rejected(Reject { reason: RejectReason::PolicyDenied, message: reason.into() })
}

fn completed(start: Instant, termination: Termination, exit_code: i32, stdout: String, stderr: &str, source_head: Option<String>) -> RunKaishReply {
    RunKaishReply::Completed(RunOutcome {
        exit_code,
        termination,
        stdout: stdout.into_bytes(),
        stderr: stderr.as_bytes().to_vec(),
        data_json: None,
        content_type: None,
        cwd: String::new(),
        truncated: false,
        duration_us: start.elapsed().as_micros() as u64,
        source_head,
    })
}

fn stopped_reply(start: Instant, termination: Termination) -> RunKaishReply {
    let (code, message) = match termination {
        Termination::Canceled => (130, "guarded commit canceled before the ref update\n"),
        _ => (124, "guarded commit timed out before the ref update\n"),
    };
    completed(start, termination, code, String::new(), message, None)
}

pub(super) async fn write(
    workspace: Arc<Workspace>,
    candidate: Candidate,
    cancel: CancellationToken,
    deadline: Instant,
) -> RunKaishReply {
    let start = Instant::now();
    if let Some(termination) = stopped(&cancel, deadline) {
        return stopped_reply(start, termination);
    }
    let repo = &candidate.repo;
    let backend = Arc::new(workspace.backend(false));
    if workspace.deny_git || [&repo.cwd, &repo.root, &repo.git_dir, &repo.common_dir].iter().any(|path| {
        !path.starts_with(workspace.root_path()) || backend.resolve_real_path(path).as_ref() != Some(*path)
    }) {
        return rejected("the commit repository is unavailable in the workspace");
    }
    for path in [&repo.git_dir, &repo.common_dir] {
        if !backend.path_access(path).await.is_ok_and(|access| access.writable) {
            return rejected("the commit repository is not writable in the workspace");
        }
    }
    if let Err(reason) = metadata::check_hooks(repo) {
        return rejected(reason);
    }

    let mut ctx = ExecContext::with_backend(backend);
    ctx.set_cwd(repo.cwd.clone());
    ctx.allow_unwrapped_commands = false;
    ctx.allow_in_place_exec = false;
    let mut config = GitConfig::read_only().with_commit_profile()
        .with_identity(repo.author.clone(), repo.committer.clone())
        .with_rewrite_policy(RewritePolicy::Refuse);
    for verb in Verb::known().filter(|verb| *verb != Verb::Commit) {
        config = config.without_verb(verb);
    }
    let mut args = ToolArgs::new();
    args.words = Some(vec![Value::String("commit".into()), Value::String(format!("--message={}", candidate.message))]);
    let guard = Arc::new(Guard { expected: candidate, cancel, deadline, progress: Mutex::new(Progress::BeforeRef) });
    let Ok(tool) = kaish_tools_git::tool(config.with_hooks(guard.clone())) else {
        return rejected("guarded commit writer is unavailable");
    };
    if let Some(termination) = stopped(&guard.cancel, deadline) {
        return stopped_reply(start, termination);
    }

    // Call this one tool directly. No registry, shell parsing, supplied
    // environment, PATH lookup, or native subprocess participates.
    let result = tool.execute(args, &mut ctx).await;
    let progress = std::mem::take(&mut *guard.progress.lock());
    match progress {
        Progress::Committed(id) => {
            let short = &id[..7];
            let (code, stderr) = if result.ok() { (0, "") } else {
                (1, "the ref was updated, but Git did not finish cleanly; inspect the repository before another commit\n")
            };
            completed(start, Termination::Normal, code, format!("guarded commit {short}\n"), stderr, Some(id))
        }
        Progress::Prepared(_) => completed(start, Termination::Normal, 1, String::new(),
            "the ref update could not be confirmed; inspect the repository before another commit\n", None),
        Progress::Veto(Veto::Refused(reason)) => rejected(reason),
        Progress::Veto(Veto::Stopped(termination)) => stopped_reply(start, termination),
        Progress::BeforeRef if result.ok() => completed(start, Termination::Normal, 1, String::new(),
            "Git did not report the ref update; inspect the repository before another commit\n", None),
        Progress::BeforeRef => rejected("Git refused the guarded commit before updating the ref"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use gix_object::{Find, Kind, ObjectRef, compute_hash};

    use super::*;
    use crate::guarded_commit::fixtures::RepoFixture;

    const PATH: &str = "fixture.txt";
    const FIRST: &[u8] = b"staged fixture\n";
    const NEXT: &[u8] = b"updated fixture\n";
    const MESSAGE: &str = "-fixture subject\n\nA second paragraph.\n";

    fn candidate(fixture: &RepoFixture, content: &[u8]) -> Candidate {
        // Construct the expected single-entry tree without consulting the snapshot code.
        let hash = gix_index::hash::Kind::Sha1;
        let blob = compute_hash(hash, Kind::Blob, content).unwrap();
        let mut tree = b"100644 fixture.txt\0".to_vec();
        tree.extend_from_slice(blob.as_slice());
        Candidate {
            repo: fixture.repo(),
            tree: compute_hash(hash, Kind::Tree, &tree).unwrap().to_string(),
            message: MESSAGE.into(),
        }
    }

    async fn attempt(fixture: &RepoFixture, candidate: Candidate) -> RunKaishReply {
        write(
            Arc::clone(&fixture.workspace),
            candidate,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
        )
        .await
    }

    #[tokio::test]
    async fn writes_the_reviewed_tree_message_and_identities_to_main() {
        let fixture = RepoFixture::new();
        let mut old = None;
        for content in [FIRST, NEXT] {
            fixture.stage(&[(PATH, content)]);
            fs::write(fixture.root.join(PATH), b"unstaged fixture\n").unwrap();
            let candidate = candidate(&fixture, content);
            assert_eq!(candidate.repo.old, old);
            let tree = candidate.tree.clone();
            let author = candidate.repo.author.clone();
            let committer = candidate.repo.committer.clone();
            let index_path = fixture.root.join(".git/index");
            let index = fs::read(&index_path).unwrap();
            let reply = attempt(&fixture, candidate).await;
            let RunKaishReply::Completed(outcome) = reply else {
                panic!("expected a guarded commit, got {reply:?}");
            };
            assert_eq!(outcome.exit_code, 0, "{outcome:?}");
            let git_dir = fixture.root.join(".git");
            assert_eq!(fs::read_to_string(git_dir.join("HEAD")).unwrap(), "ref: refs/heads/main\n");
            let tip = fs::read_to_string(git_dir.join("refs/heads/main")).unwrap();
            let oid = gix_index::hash::ObjectId::from_hex(tip.trim_end().as_bytes()).unwrap();
            let odb = gix_odb::at(git_dir.join("objects")).unwrap();
            let mut buf = Vec::new();
            let data = odb.try_find(&oid, &mut buf).unwrap().unwrap();
            let ObjectRef::Commit(commit) = data.decode().unwrap() else {
                panic!("branch tip must be a commit");
            };
            assert_eq!(commit.tree().to_string(), tree);
            let parents: Vec<_> = commit.parents().map(|id| id.to_string()).collect();
            assert_eq!(parents.as_slice(), old.as_slice());
            let message: &[u8] = commit.message.as_ref();
            assert_eq!(message, MESSAGE.as_bytes());
            for (signature, identity) in [(commit.author().unwrap(), author.clone()), (commit.committer().unwrap(), committer.clone())] {
                let name: &[u8] = signature.name.as_ref();
                let email: &[u8] = signature.email.as_ref();
                assert_eq!(name, identity.name().as_bytes());
                assert_eq!(email, identity.email().as_bytes());
            }
            assert_eq!(fs::read(index_path).unwrap(), index);
            assert_eq!(fs::read(fixture.root.join(PATH)).unwrap(), b"unstaged fixture\n");
            let public = format!("{outcome:?}");
            assert!(!public.contains("fixture subject"));
            assert!(!public.contains(author.email()));
            assert!(!public.contains(committer.email()));
            old = Some(oid.to_string());
        }
    }

    #[tokio::test]
    async fn summary_failure_reports_the_ref_that_was_updated() {
        let fixture = RepoFixture::new();
        let git_dir = fixture.root.join(".git");
        let missing = compute_hash(gix_index::hash::Kind::Sha1, Kind::Blob, b"absent fixture blob\n").unwrap();
        // The parent tree can be read before the move. Only the shortstat
        // calculation after Committed tries to read the replaced old blob.
        let mut old_tree = b"100644 fixture.txt\0".to_vec();
        old_tree.extend_from_slice(missing.as_slice());
        let old = fixture.seed_tip_with_tree(&old_tree);
        fixture.stage(&[(PATH, NEXT)]);
        let candidate = candidate(&fixture, NEXT);
        assert_eq!(candidate.repo.old.as_deref(), Some(old.as_str()));
        let tree = candidate.tree.clone();
        let email = candidate.repo.author.email().to_string();
        let index = fs::read(git_dir.join("index")).unwrap();
        let reply = attempt(&fixture, candidate).await;
        let RunKaishReply::Completed(outcome) = reply else {
            panic!("expected completion with the updated ref, got {reply:?}");
        };
        let tip = fs::read_to_string(git_dir.join("refs/heads/main")).unwrap();
        let tip = tip.trim_end();
        assert_ne!(tip, old);
        assert_eq!(outcome.source_head.as_deref(), Some(tip));
        assert_eq!(outcome.termination, Termination::Normal);
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.stdout, format!("guarded commit {}\n", &tip[..7]).into_bytes());
        assert_eq!(outcome.stderr, b"the ref was updated, but Git did not finish cleanly; inspect the repository before another commit\n");
        assert!(outcome.data_json.is_none());
        let public = format!("{}{}", String::from_utf8_lossy(&outcome.stdout), String::from_utf8_lossy(&outcome.stderr));
        assert!(!public.contains("fixture subject"));
        assert!(!public.contains(&email));
        assert!(!public.contains(fixture.root.to_str().unwrap()));
        assert!(!public.contains(&missing.to_string()));
        assert_eq!(fs::read_to_string(git_dir.join("HEAD")).unwrap(), "ref: refs/heads/main\n");
        assert_eq!(fs::read(git_dir.join("index")).unwrap(), index);
        assert!(!git_dir.join("HEAD.lock").exists());

        let id = gix_index::hash::ObjectId::from_hex(tip.as_bytes()).unwrap();
        let odb = gix_odb::at(git_dir.join("objects")).unwrap();
        let mut buf = Vec::new();
        assert!(odb.try_find(&missing, &mut buf).unwrap().is_none());
        let ObjectRef::Commit(commit) = odb.try_find(&id, &mut buf).unwrap().unwrap().decode().unwrap() else {
            panic!("updated branch must name the commit");
        };
        assert_eq!(commit.tree().to_string(), tree);
        assert!(commit.parents().map(|id| id.to_string()).eq([old]));
    }

    async fn assert_stale(fixture: &RepoFixture, candidate: Candidate, expected: &str) {
        let git_dir = fixture.root.join(".git");
        let head = fs::read(git_dir.join("HEAD")).unwrap();
        let index = fs::read(git_dir.join("index")).unwrap();
        let reply = attempt(fixture, candidate).await;
        let RunKaishReply::Rejected(reject) = reply else {
            panic!("stale commit was not rejected: {reply:?}");
        };
        assert_eq!(reject.reason, RejectReason::PolicyDenied);
        assert!(reject.message.contains(expected), "{reject:?}");
        assert_eq!(fs::read(git_dir.join("HEAD")).unwrap(), head);
        assert_eq!(fs::read(git_dir.join("index")).unwrap(), index);
        assert!(!git_dir.join("refs/heads/main").exists());
        assert!(!git_dir.join("refs/heads/next").exists());
        assert!(!git_dir.join("logs/HEAD").exists());
        assert!(!git_dir.join("index.lock").exists());
        assert!(!git_dir.join("HEAD.lock").exists());
    }

    #[tokio::test]
    async fn a_changed_staged_tree_is_not_published() {
        let fixture = RepoFixture::new();
        fixture.stage(&[(PATH, FIRST)]);
        let candidate = candidate(&fixture, FIRST);
        fixture.stage(&[(PATH, NEXT)]);
        assert_stale(&fixture, candidate, "staged tree changed").await;
    }

    #[tokio::test]
    async fn a_changed_unborn_target_is_not_published() {
        let fixture = RepoFixture::new();
        fixture.stage(&[(PATH, FIRST)]);
        let candidate = candidate(&fixture, FIRST);
        fs::write(fixture.root.join(".git/HEAD"), "ref: refs/heads/next\n").unwrap();
        assert_stale(&fixture, candidate, "commit target changed").await;
    }
}
