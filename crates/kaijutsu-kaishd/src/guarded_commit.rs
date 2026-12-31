use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_types::kaishd::{
    COMMIT_FINGERPRINT_VERSION, CommitEvidence, CommitFingerprint, CommitRequest, Reject,
    RejectReason, RunKaishReply, RunKaishRequest, commit_message,
};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::mounts::Workspace;

mod metadata;
mod snapshot;
mod writer;

#[cfg(test)]
pub(crate) mod fixtures;

// Pin the provider's search paths, not its config contents. Each inspection
// and publication must see changes made by the account owner.
#[derive(Clone)]
pub(crate) struct GitAccount {
    home: PathBuf,
    xdg: Option<PathBuf>,
}

impl GitAccount {
    pub(crate) fn provider() -> Self {
        Self {
            home: std::env::var_os("HOME").unwrap_or_default().into(),
            xdg: std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()).map(PathBuf::from),
        }
    }

    fn checked_home(&self) -> Result<&str, &'static str> {
        fn checked(path: &Path) -> Option<&str> {
            let text = path.to_str()?.trim_end_matches('/');
            (path.is_absolute() && path.file_name().is_some() && !text.chars().any(char::is_control)
                && !path.components().any(|part| part == std::path::Component::ParentDir)
                && path.components().collect::<PathBuf>().as_os_str() == text).then_some(text)
        }
        if self.xdg.as_deref().is_some_and(|path| checked(path).is_none()) {
            return Err("invalid provider account Git config directory");
        }
        checked(&self.home).ok_or("cannot determine the provider account home")
    }
}

struct Repo {
    account: GitAccount,
    cwd: PathBuf,
    root: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
    head_ref: String,
    old: Option<String>,
    author: kaish_tools_git::Identity,
    committer: kaish_tools_git::Identity,
    remotes: String,
}

struct Staged {
    tree: String,
    added: String,
}

struct Candidate {
    repo: Repo,
    tree: String,
    message: String,
}

const DEADLINE_EXPIRED: &str = "guarded commit deadline expired";

pub(crate) async fn inspect(
    workspace: &Workspace,
    req: &CommitRequest,
    account: &GitAccount,
) -> Result<CommitEvidence, String> {
    let (_, evidence) = prepare(workspace, req, account, deadline(req)).await?;
    Ok(evidence)
}

pub(crate) async fn run(
    workspace: Arc<Workspace>,
    req: CommitRequest,
    account: &GitAccount,
    expected: CommitFingerprint,
    cancel: CancellationToken,
) -> RunKaishReply {
    if expected.version != COMMIT_FINGERPRINT_VERSION || expected.digest == [0; 32] {
        return reject("invalid guarded commit proof");
    }
    let deadline = deadline(&req);
    let prepared = tokio::select! {
        biased;
        _ = cancel.cancelled() => return reject("guarded commit was canceled before writing"),
        result = prepare(&workspace, &req, account, deadline) => result,
    };
    let (candidate, evidence) = match prepared {
        Ok(prepared) => prepared,
        Err(reason) => return reject(reason),
    };
    if evidence.fingerprint != expected {
        return reject("guarded commit changed since inspection; inspect it again");
    }
    if cancel.is_cancelled() {
        return reject("guarded commit was canceled before writing");
    }
    if Instant::now() >= deadline {
        return reject(DEADLINE_EXPIRED);
    }
    // The writer must settle its own outcome once it can have changed the ref.
    let mut reply = writer::write(workspace, candidate, cancel, deadline).await;
    if let RunKaishReply::Completed(outcome) = &mut reply {
        // Git's -C applies to this commit only, not to the caller's shell.
        outcome.cwd = req.run.cwd;
    }
    reply
}

fn reject(message: impl Into<String>) -> RunKaishReply {
    RunKaishReply::Rejected(Reject { reason: RejectReason::PolicyDenied, message: message.into() })
}

fn deadline(req: &CommitRequest) -> Instant {
    let ms = match req.run.timeout_ms {
        0 => 60_000,
        ms => ms.min(3_600_000),
    };
    Instant::now() + Duration::from_millis(ms)
}

async fn prepare(
    workspace: &Workspace,
    req: &CommitRequest,
    account: &GitAccount,
    deadline: Instant,
) -> Result<(Candidate, CommitEvidence), String> {
    if workspace.deny_git {
        return Err("git is disabled on this workspace".into());
    }
    req.validate()?;
    let home = account.checked_home()?;
    let message = commit_message(&req.messages)?;
    let repo = tokio::time::timeout_at(deadline.into(), metadata::resolve(workspace, req, account))
        .await.map_err(|_| DEADLINE_EXPIRED)??;
    if Instant::now() >= deadline {
        return Err(DEADLINE_EXPIRED.into());
    }
    let Staged { tree, added } = snapshot::capture(&repo)?;
    let candidate = Candidate { repo, tree, message };
    let repo = &candidate.repo;
    let evidence = CommitEvidence {
        fingerprint: fingerprint(workspace, req, home, &candidate, &added),
        added,
        message: candidate.message.clone(),
        remotes: repo.remotes.clone(),
        author_email: repo.author.email().into(),
        committer_email: repo.committer.email().into(),
    };
    evidence.validate()?;
    check_evidence_home(&evidence, home)?;
    if Instant::now() >= deadline {
        return Err(DEADLINE_EXPIRED.into());
    }
    Ok((candidate, evidence))
}

fn check_evidence_home(evidence: &CommitEvidence, home: &str) -> Result<(), String> {
    let CommitEvidence { fingerprint: _, added, message, remotes, author_email, committer_email } = evidence;
    if [added, message, remotes, author_email, committer_email].iter().any(|text| text.contains(home)) {
        return Err("provider account home path in guarded commit evidence".into());
    }
    Ok(())
}

fn fingerprint(
    workspace: &Workspace,
    req: &CommitRequest,
    home: &str,
    candidate: &Candidate,
    added: &str,
) -> CommitFingerprint {
    let CommitRequest { run, dirs, messages } = req;
    let RunKaishRequest {
        op_id: _, workspace: label, generation, cwd, program, stdin, env,
        timeout_ms, output_limit_bytes, read_only, background,
    } = run;
    let mut hash = Sha256::new();
    hash.update(b"kaijutsu:kaishd:guarded-commit\0");
    hash.update(COMMIT_FINGERPRINT_VERSION.to_be_bytes());
    for input in [label, generation, cwd, program] {
        hash_bytes(&mut hash, input);
    }
    hash_optional(&mut hash, stdin.as_deref());
    hash.update((env.len() as u64).to_be_bytes());
    for var in env {
        hash_bytes(&mut hash, &var.name);
        hash_bytes(&mut hash, &var.value);
    }
    hash.update(timeout_ms.to_be_bytes());
    hash.update(output_limit_bytes.to_be_bytes());
    hash.update([u8::from(*read_only), u8::from(*background)]);
    for list in [dirs, messages] {
        hash.update((list.len() as u64).to_be_bytes());
        for input in list {
            hash_bytes(&mut hash, input);
        }
    }

    let repo = &candidate.repo;
    for path in [workspace.root_path(), &repo.cwd, &repo.root, &repo.git_dir, &repo.common_dir] {
        hash_bytes(&mut hash, path.as_os_str().as_encoded_bytes());
    }
    hash_bytes(&mut hash, &repo.head_ref);
    hash_optional(&mut hash, repo.old.as_deref());
    for input in [
        candidate.tree.as_str(), candidate.message.as_str(),
        repo.author.name(), repo.author.email(), repo.committer.name(), repo.committer.email(),
        repo.remotes.as_str(), added, home,
    ] {
        hash_bytes(&mut hash, input);
    }
    CommitFingerprint { version: COMMIT_FINGERPRINT_VERSION, digest: hash.finalize().into() }
}

fn hash_bytes(hash: &mut Sha256, bytes: impl AsRef<[u8]>) {
    let bytes = bytes.as_ref();
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn hash_optional(hash: &mut Sha256, bytes: Option<impl AsRef<[u8]>>) {
    match bytes {
        Some(bytes) => {
            hash.update([1]);
            hash_bytes(hash, bytes);
        }
        None => hash.update([0]),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::fixtures::RepoFixture;
    use super::*;

    fn staged_repo() -> RepoFixture {
        let fixture = RepoFixture::new();
        fixture.stage(&[("note.txt", b"fixture marker\n")]);
        fixture
    }

    async fn inspected(fixture: &RepoFixture, req: &CommitRequest) -> CommitEvidence {
        match inspect(&fixture.workspace, req, &fixture.account).await {
            Ok(evidence) => evidence,
            Err(reason) => panic!("expected inspected commit: {reason}"),
        }
    }

    fn object_paths(dir: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                paths.extend(object_paths(&entry.path()));
            }
            paths.push(entry.path());
        }
        paths.sort_unstable();
        paths
    }

    async fn assert_stale(fixture: &RepoFixture, req: CommitRequest, expected: CommitFingerprint) {
        let head = fixture.root.join(".git/HEAD");
        let index = fixture.root.join(".git/index");
        let objects = fixture.root.join(".git/objects");
        let head_before = fs::read(&head).unwrap();
        let index_before = fs::read(&index).unwrap();
        let objects_before = object_paths(&objects);
        assert!(fixture.repo().old.is_none(), "test starts with an unborn ref");
        let reply = run(Arc::clone(&fixture.workspace), req, &fixture.account, expected, CancellationToken::new()).await;
        assert!(matches!(reply, RunKaishReply::Rejected(_)), "a stale proof must refuse before writing");
        assert_eq!(fs::read(&head).unwrap(), head_before);
        assert_eq!(fs::read(&index).unwrap(), index_before);
        assert_eq!(object_paths(&objects), objects_before, "stale proof wrote objects");
        assert!(fixture.repo().old.is_none(), "stale proof published a commit");
    }

    #[tokio::test]
    async fn checked_commit_uses_normalized_evidence_and_excludes_op_id() {
        let fixture = staged_repo();
        let mut req = fixture.request("\nsummary \t\r\n\n\n# paragraph\n\n");
        fs::create_dir(fixture.root.join("nested")).unwrap();
        req.run.cwd = "nested".into();
        req.dirs.push("..".into());
        req.run.program.insert_str("git ".len(), "-C '..' ");
        let evidence = inspected(&fixture, &req).await;
        assert_eq!(evidence.fingerprint.version, COMMIT_FINGERPRINT_VERSION);
        assert_eq!(evidence.message, "summary\n\n# paragraph\n");
        assert!(evidence.added.lines().eq(["fixture marker"]));
        assert_eq!(evidence.author_email, "writer@example.com");
        assert_eq!(evidence.committer_email, "writer@example.com");
        assert!(fixture.repo().old.is_none(), "inspection published a commit");

        req.run.op_id = "guarded-launch".into();
        assert!(inspected(&fixture, &req).await.fingerprint == evidence.fingerprint);
        let reply = run(
            Arc::clone(&fixture.workspace), req, &fixture.account, evidence.fingerprint, CancellationToken::new(),
        ).await;
        let RunKaishReply::Completed(outcome) = reply else { panic!("checked commit was refused") };
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.cwd, "nested", "git -C must not change the shell cwd");
        assert!(fixture.repo().old.is_some(), "checked commit did not publish its ref");
        for text in [&outcome.stdout, &outcome.stderr] {
            let text = String::from_utf8_lossy(text);
            assert!(!text.contains("# paragraph"));
            assert!(!text.contains(&evidence.author_email));
            assert!(!text.contains(&evidence.committer_email));
        }
    }

    async fn assert_linked_worktree_commit(detached: bool) {
        use gix_index::entry::{Flags, Mode};
        use gix_index::hash::{Kind as HashKind, ObjectId};
        use gix_object::{Find, Kind, ObjectRef, Write};

        let fixture = RepoFixture::new();
        let primary = fixture.root.join("primary");
        let linked = fixture.root.join("linked");
        let common = primary.join(".git");
        let admin = common.join("worktrees/linked");
        const BRANCH: &str = "refs/heads/work/notes";
        let tree_bytes = |blob: ObjectId| {
            let mut tree = b"100644 note.txt\0".to_vec();
            tree.extend_from_slice(blob.as_slice());
            tree
        };
        fixture.stage(&[("primary.txt", b"primary index\n")]);
        let old_blob = gix_odb::at(fixture.root.join(".git/objects")).unwrap()
            .write_buf(Kind::Blob, b"same line\nold line\n").unwrap();
        let old = fixture.seed_tip_with_tree(&tree_bytes(old_blob));
        let primary_tip = fixture.seed_tip();
        assert_ne!(old, primary_tip);
        fs::create_dir(&primary).unwrap();
        fs::rename(fixture.root.join(".git"), &common).unwrap();
        fs::create_dir(&linked).unwrap();
        fs::create_dir_all(&admin).unwrap();
        fs::write(linked.join(".git"), "gitdir: ../primary/.git/worktrees/linked\n").unwrap();
        fs::write(admin.join("gitdir"), "../../../../linked/.git\n").unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        let linked_head = if detached { format!("{old}\n") } else { format!("ref: {BRANCH}\n") };
        fs::write(admin.join("HEAD"), &linked_head).unwrap();
        fs::write(common.join("packed-refs"), format!("# pack-refs with: sorted\n{old} {BRANCH}\n")).unwrap();

        let odb = gix_odb::at(common.join("objects")).unwrap();
        let blob = odb.write_buf(Kind::Blob, b"same line\nreviewed edit\n").unwrap();
        fixtures::write_index(&admin, &[("note.txt", blob, Flags::empty(), Mode::FILE)]);
        let expected_tree = gix_object::compute_hash(HashKind::Sha1, Kind::Tree, &tree_bytes(blob))
            .unwrap().to_string();
        let linked_index = fs::read(admin.join("index")).unwrap();
        let primary_index = fs::read(common.join("index")).unwrap();

        let mut req = fixture.request("Record linked edit");
        req.dirs.push("linked".into());
        req.run.program.insert_str("git ".len(), "-C 'linked' ");
        let evidence = inspected(&fixture, &req).await;
        assert!(evidence.added.lines().eq(["reviewed edit"]));
        assert_eq!(fs::read_to_string(admin.join("HEAD")).unwrap(), linked_head);
        assert!(!common.join(BRANCH).exists(), "inspection unexpectedly wrote a loose ref");
        assert!(!admin.join("logs/HEAD").exists(), "inspection unexpectedly wrote a reflog");
        let reply = run(
            Arc::clone(&fixture.workspace), req, &fixture.account, evidence.fingerprint, CancellationToken::new(),
        ).await;
        let RunKaishReply::Completed(outcome) = reply else { panic!("linked commit was refused: {reply:?}") };
        assert_eq!(outcome.exit_code, 0, "{}", String::from_utf8_lossy(&outcome.stderr));
        let new = outcome.source_head.expect("linked commit did not report its ref");
        assert_ne!(new, old);
        if detached {
            assert_eq!(fs::read_to_string(admin.join("HEAD")).unwrap().trim(), new);
            assert!(!common.join(BRANCH).exists(), "detached commit created a loose branch");
            assert!(fs::read_to_string(common.join("packed-refs")).unwrap().lines()
                .any(|line| line == format!("{old} {BRANCH}")), "detached commit changed a packed branch");
        } else {
            assert_eq!(fs::read_to_string(admin.join("HEAD")).unwrap(), linked_head);
            assert_eq!(fs::read_to_string(common.join(BRANCH)).unwrap().trim(), new);
            let branch_log = fs::read_to_string(common.join("logs").join(BRANCH)).unwrap();
            assert!(branch_log.lines().last().unwrap().starts_with(&format!("{old} {new} ")));
        }
        let head_log = fs::read_to_string(admin.join("logs/HEAD")).unwrap();
        assert!(head_log.lines().last().unwrap().starts_with(&format!("{old} {new} ")));
        assert!(!common.join("logs/HEAD").exists(), "linked commit wrote the primary HEAD reflog");
        assert_eq!(fs::read_to_string(common.join("HEAD")).unwrap(), "ref: refs/heads/main\n");
        assert_eq!(fs::read_to_string(common.join("refs/heads/main")).unwrap().trim(), primary_tip);
        assert_eq!(fs::read(admin.join("index")).unwrap(), linked_index);
        assert_eq!(fs::read(common.join("index")).unwrap(), primary_index);

        let id = ObjectId::from_hex(new.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let object = odb.try_find(&id, &mut buf).unwrap().unwrap().decode().unwrap();
        let ObjectRef::Commit(commit) = object else { panic!("linked ref did not name a commit") };
        let tree: &[u8] = commit.tree.as_ref();
        assert_eq!(tree, expected_tree.as_bytes());
        assert!(commit.parents.iter().map(|parent| -> &[u8] { parent.as_ref() }).eq([old.as_bytes()]));
    }

    #[tokio::test]
    async fn checked_commit_updates_linked_packed_branch() {
        assert_linked_worktree_commit(false).await;
    }

    #[tokio::test]
    async fn checked_commit_updates_linked_detached_head_only() {
        assert_linked_worktree_commit(true).await;
    }

    #[tokio::test]
    async fn changed_staged_tree_refuses_checked_commit() {
        let fixture = staged_repo();
        let req = fixture.request("summary");
        let expected = inspected(&fixture, &req).await.fingerprint;
        fixture.stage(&[("note.txt", b"different staged contents\n")]);
        assert!(inspected(&fixture, &req).await.fingerprint != expected);
        assert_stale(&fixture, req, expected).await;
    }

    #[tokio::test]
    async fn changed_cwd_refuses_checked_commit() {
        let fixture = staged_repo();
        let mut req = fixture.request("summary");
        fs::create_dir(fixture.root.join("nested")).unwrap();
        let expected = inspected(&fixture, &req).await.fingerprint;
        req.run.cwd = "nested".into();
        assert!(inspected(&fixture, &req).await.fingerprint != expected);
        assert_stale(&fixture, req, expected).await;
    }

    #[tokio::test]
    async fn changed_unborn_ref_refuses_checked_commit() {
        let fixture = staged_repo();
        let req = fixture.request("summary");
        let expected = inspected(&fixture, &req).await.fingerprint;
        fs::write(fixture.root.join(".git/HEAD"), b"ref: refs/heads/alternate\n").unwrap();
        assert!(inspected(&fixture, &req).await.fingerprint != expected);
        assert_stale(&fixture, req, expected).await;
    }

    #[tokio::test]
    async fn changed_message_refuses_checked_commit() {
        let fixture = staged_repo();
        let expected = inspected(&fixture, &fixture.request("summary")).await.fingerprint;
        let req = fixture.request("different summary");
        assert!(inspected(&fixture, &req).await.fingerprint != expected);
        assert_stale(&fixture, req, expected).await;
    }

    #[tokio::test]
    async fn account_config_supplies_identity_without_a_repository_user_section() {
        use gix_object::{Find, ObjectRef};

        let fixture = staged_repo();
        fixture.use_account_identity();
        let req = fixture.request("summary");
        let evidence = inspected(&fixture, &req).await;
        assert_eq!(evidence.author_email, "account@example.com");
        assert_eq!(evidence.committer_email, evidence.author_email);
        let reply = run(
            Arc::clone(&fixture.workspace), req, &fixture.account, evidence.fingerprint, CancellationToken::new(),
        ).await;
        let RunKaishReply::Completed(outcome) = reply else { panic!("account commit was refused") };
        assert_eq!(outcome.exit_code, 0);
        let tip = fixture.repo().old.unwrap();
        let id = gix_hash::ObjectId::from_hex(tip.as_bytes()).unwrap();
        let odb = gix_odb::at(fixture.root.join(".git/objects")).unwrap();
        let mut buf = Vec::new();
        let ObjectRef::Commit(commit) = odb.try_find(&id, &mut buf).unwrap().unwrap().decode().unwrap() else {
            panic!("expected a commit");
        };
        for signature in [commit.author().unwrap(), commit.committer().unwrap()] {
            let name: &[u8] = signature.name.as_ref();
            let email: &[u8] = signature.email.as_ref();
            assert_eq!(name, b"Account Writer");
            assert_eq!(email, evidence.author_email.as_bytes());
        }
        let public = format!("{outcome:?}");
        assert!(!public.contains("Account Writer"));
        assert!(!public.contains(&evidence.author_email));
    }

    #[tokio::test]
    async fn account_config_changes_invalidate_the_review_before_any_write() {
        for change in [
            "[user]\n    name = Different Writer\n    email = account@example.com\n",
            "[user]\n    name = Account Writer\n    email = other@example.com\n",
            "[user]\n    name = Account Writer\n    email = account@example.com\n[commit]\n    gpgSign = true\n",
        ] {
            let fixture = staged_repo();
            fixture.use_account_identity();
            let req = fixture.request("summary");
            let expected = inspected(&fixture, &req).await.fingerprint;
            fs::write(fixture.account.home.join(".gitconfig"), change).unwrap();
            assert_stale(&fixture, req, expected).await;
        }
    }

    #[tokio::test]
    async fn account_config_cannot_hide_signing_behind_a_local_identity() {
        let fixture = staged_repo();
        fs::write(fixture.account.home.join(".gitconfig"), "[commit]\n    gpgSign = true\n").unwrap();
        let req = fixture.request("summary");
        let reply = inspect(&fixture.workspace, &req, &fixture.account).await;
        let Err(reason) = reply else { panic!("ignored account signing policy") };
        assert!(reason.contains("sign"), "expected signing refusal: {reason}");
    }

    #[tokio::test]
    async fn local_home_in_added_text_or_message_is_refused_without_echo() {
        let fixture = staged_repo();
        let home = fixture.account.home.to_str().unwrap();
        let private_text = format!("{home}/private.txt");
        for add_to_index in [false, true] {
            let message = if add_to_index {
                fixture.stage(&[("note.txt", private_text.as_bytes())]);
                "summary"
            } else {
                &private_text
            };
            let reply = inspect(&fixture.workspace, &fixture.request(message), &fixture.account).await;
            let Err(reason) = reply else { panic!("local home path was sent as evidence") };
            assert!(reason.contains("home"), "expected local home refusal: {reason}");
            assert!(!reason.contains(home));
            assert!(!reason.contains("private.txt"));
        }
    }

    #[tokio::test]
    async fn local_home_in_remote_is_refused_without_echo() {
        let fixture = staged_repo();
        let config = fixture.root.join(".git/config");
        let original = fs::read_to_string(&config).unwrap();
        let home = fixture.account.home.to_str().unwrap();
        fs::write(&config, format!(
            "{original}\n[remote \"origin\"]\n\turl = https://git.example.ts.net{home}/private.git\n",
        )).unwrap();
        let reply = inspect(&fixture.workspace, &fixture.request("summary"), &fixture.account).await;
        let Err(reason) = reply else { panic!("local home path in remote was sent as evidence") };
        assert!(reason.contains("home"), "expected local home refusal: {reason}");
        assert!(!reason.contains(home));
        assert!(!reason.contains("private.git"));
        assert!(!reason.contains("git.example.ts.net"));
    }

    #[tokio::test]
    async fn missing_account_home_refuses_inspection() {
        let mut fixture = staged_repo();
        fixture.account.home.clear();
        let reply = inspect(&fixture.workspace, &fixture.request("summary"), &fixture.account).await;
        let Err(reason) = reply else { panic!("inspected without a daemon home") };
        assert!(reason.contains("home"), "expected missing home refusal: {reason}");
    }

    #[tokio::test]
    async fn account_config_refuses_relative_search_paths() {
        let mut fixture = staged_repo();
        for path in ["relative", "/work/other/../account", "/work/other\naccount"] {
            fixture.account.xdg = Some(path.into());
            let reply = inspect(&fixture.workspace, &fixture.request("summary"), &fixture.account).await;
            let Err(reason) = reply else { panic!("inspected with an invalid config directory") };
            assert!(reason.contains("config"));
            assert!(!reason.contains(path));
        }
    }
}
