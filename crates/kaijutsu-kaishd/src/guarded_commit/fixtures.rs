use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix_index::entry::{Flags, Mode, Stat};
use gix_index::hash::{Kind as HashKind, ObjectId};
use gix_object::{Find, Kind, ObjectRef, Write, compute_hash};
use kaijutsu_types::kaishd::{CommitRequest, RunKaishRequest};
use kaish_tools_git::{Identity, ReadRepo};

use crate::mounts::Workspace;

use super::{GitAccount, Repo};

const NAME: &str = "Fixture Writer";
const EMAIL: &str = "writer@example.com";

pub(crate) struct RepoFixture {
    _scratch: tempfile::TempDir,
    pub(crate) root: PathBuf,
    pub(crate) workspace: Arc<Workspace>,
    pub(crate) account: GitAccount,
}

impl RepoFixture {
    pub(crate) fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().canonicalize().unwrap();
        let account = GitAccount { home: base.join("account"), xdg: None };
        fs::create_dir(&account.home).unwrap();
        let root = base.join("checkout");
        let git_dir = root.join(".git");
        fs::create_dir_all(git_dir.join("objects")).unwrap();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            git_dir.join("config"),
            format!("[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n[user]\n\tname = {NAME}\n\temail = {EMAIL}\n"),
        )
        .unwrap();
        let workspace = Arc::new(Workspace::open(&root, false).unwrap());
        let fixture = Self { _scratch: scratch, root, workspace, account };
        fixture.stage(&[]);
        fixture
    }

    pub(crate) fn use_account_identity(&self) {
        fs::write(self.root.join(".git/config"), "[core]\n    bare = false\n").unwrap();
        fs::write(self.account.home.join(".gitconfig"), "[user]\n    name = Account Writer\n    email = account@example.com\n").unwrap();
    }

    pub(crate) fn seed_guarded_case(&self) -> GuardedCase {
        let parent = self.seed_tip();
        self.stage(&[(GuardedCase::NOTE, GuardedCase::STAGED)]);
        fs::write(self.root.join(GuardedCase::NOTE), GuardedCase::DIRTY).unwrap();
        fs::write(self.root.join(GuardedCase::UNTRACKED_PATH), GuardedCase::UNTRACKED).unwrap();

        fs::write(self.root.join(".git/config"), "[core]\n    bare = false\n").unwrap();
        let xdg = self.account.xdg.clone().unwrap_or_else(|| self.account.home.join(".config"));
        fs::create_dir_all(xdg.join("git")).unwrap();
        fs::write(xdg.join("git/config"), format!("[user]\n    name = {}\n", GuardedCase::ACCOUNT_NAME)).unwrap();
        self.set_guarded_account_email(GuardedCase::INITIAL_EMAIL);

        GuardedCase { parent, before: git_files(&self.root.join(".git")) }
    }

    pub(crate) fn set_guarded_account_email(&self, email: &str) {
        fs::write(self.account.home.join(".gitconfig"), format!("[user]\n    email = {email}\n")).unwrap();
    }

    // Stage directly into the index, without creating or reading worktree files.
    pub(crate) fn stage(&self, files: &[(&str, &[u8])]) {
        let git_dir = self.root.join(".git");
        let odb = gix_odb::at(git_dir.join("objects")).unwrap();
        let entries: Vec<_> = files
            .iter()
            .map(|(path, bytes)| (*path, odb.write_buf(Kind::Blob, bytes).unwrap(), Flags::empty(), Mode::FILE))
            .collect();
        write_index(&git_dir, &entries);
    }

    pub(crate) fn request(&self, message: &str) -> CommitRequest {
        let word = if message.contains('\'') {
            let escaped = message.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$");
            format!("\"{escaped}\"")
        } else {
            format!("'{message}'")
        };
        CommitRequest {
            run: RunKaishRequest {
                op_id: "10000000100000001000000010000000".into(),
                workspace: "checkout".into(),
                generation: "g1".into(),
                cwd: String::new(),
                program: format!("git commit -m {word}"),
                stdin: None,
                env: Vec::new(),
                timeout_ms: 5_000,
                output_limit_bytes: 65_536,
                read_only: false,
                background: false,
            },
            dirs: Vec::new(),
            messages: vec![message.into()],
        }
    }

    pub(super) fn repo(&self) -> Repo {
        let git_dir = self.root.join(".git");
        let head = fs::read_to_string(git_dir.join("HEAD")).unwrap();
        let old = ReadRepo::discover("fixture", &self.root, &self.root).unwrap().head().unwrap().oid;
        let identity = Identity::new(NAME, EMAIL).unwrap();
        Repo {
            account: self.account.clone(),
            cwd: self.root.clone(),
            root: self.root.clone(),
            git_dir: git_dir.clone(),
            common_dir: git_dir,
            head_ref: head.trim_end().strip_prefix("ref: ").unwrap_or("HEAD").to_string(),
            old,
            author: identity.clone(),
            committer: identity,
            remotes: String::new(),
        }
    }

    pub(crate) fn seed_tip(&self) -> String {
        self.seed_tip_with_tree(&[])
    }

    // `tree` is a raw Git tree object body, independent of the staged index.
    pub(super) fn seed_tip_with_tree(&self, tree: &[u8]) -> String {
        let git_dir = self.root.join(".git");
        let odb = gix_odb::at(git_dir.join("objects")).unwrap();
        let tree = odb.write_buf(Kind::Tree, tree).unwrap();
        let commit = format!("tree {tree}\nauthor {NAME} <{EMAIL}> 1 +0000\ncommitter {NAME} <{EMAIL}> 1 +0000\n\nInitial commit\n");
        let id = odb.write_buf(Kind::Commit, commit.as_bytes()).unwrap().to_string();
        fs::write(git_dir.join("refs/heads/main"), format!("{id}\n")).unwrap();
        id
    }
}

pub(crate) struct GuardedCase {
    parent: String,
    before: BTreeMap<PathBuf, Option<Vec<u8>>>,
}

impl GuardedCase {
    pub(crate) const INITIAL_EMAIL: &str = "initial@example.com";
    const ACCOUNT_NAME: &str = "Fixture Account Writer";
    const NOTE: &str = "note.txt";
    const STAGED: &[u8] = b"staged fixture note\n";
    const DIRTY: &[u8] = b"unstaged fixture note\n";
    const UNTRACKED_PATH: &str = "scratch.txt";
    const UNTRACKED: &[u8] = b"untracked fixture note\n";

    pub(crate) fn assert_unchanged(&self, fixture: &RepoFixture) {
        assert!(git_files(&fixture.root.join(".git")) == self.before,
            "the guarded call changed the repository before approval or on refusal");
        self.assert_worktree(fixture);
    }

    // Read the published object rather than trusting the receipt or the guard's snapshot.
    pub(crate) fn assert_published(&self, fixture: &RepoFixture, email: &str, message: &str) -> String {
        let git = fixture.root.join(".git");
        assert_eq!(fs::read(git.join("HEAD")).unwrap(), b"ref: refs/heads/main\n");
        let reference = fs::read_to_string(git.join("refs/heads/main")).unwrap();
        let tip = reference.strip_suffix('\n').expect("expected a loose branch ref");
        let oid = ObjectId::from_hex(tip.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let odb = gix_odb::at(git.join("objects")).unwrap();
        let data = odb.try_find(&oid, &mut buf).unwrap().unwrap();
        let ObjectRef::Commit(commit) = data.decode().unwrap() else { panic!("expected a commit object") };
        assert_eq!(commit.parents().map(|id| id.to_string()).collect::<Vec<_>>(), [self.parent.as_str()]);
        let actual_message: &[u8] = commit.message.as_ref();
        assert_eq!(actual_message, message.as_bytes());
        for signature in [commit.author().unwrap(), commit.committer().unwrap()] {
            let name: &[u8] = signature.name.as_ref();
            let address: &[u8] = signature.email.as_ref();
            assert_eq!(name, Self::ACCOUNT_NAME.as_bytes());
            assert_eq!(address, email.as_bytes());
        }

        let tree_id = commit.tree();
        let blob_id = compute_hash(HashKind::Sha1, Kind::Blob, Self::STAGED).unwrap();
        let mut expected_tree = format!("100644 {}\0", Self::NOTE).into_bytes();
        expected_tree.extend_from_slice(blob_id.as_slice());
        let mut tree_buf = Vec::new();
        let tree = odb.try_find(&tree_id, &mut tree_buf).unwrap().unwrap();
        assert_eq!(tree.kind, Kind::Tree);
        assert_eq!(tree.data, expected_tree.as_slice());
        assert_eq!(tree_id, compute_hash(HashKind::Sha1, Kind::Tree, &expected_tree).unwrap());
        let mut blob_buf = Vec::new();
        let blob = odb.try_find(&blob_id, &mut blob_buf).unwrap().unwrap();
        assert_eq!(blob.kind, Kind::Blob);
        assert_eq!(blob.data, Self::STAGED);
        self.assert_worktree(fixture);
        tip.into()
    }

    fn assert_worktree(&self, fixture: &RepoFixture) {
        assert_eq!(fs::read(fixture.root.join(Self::NOTE)).unwrap(), Self::DIRTY);
        assert_eq!(fs::read(fixture.root.join(Self::UNTRACKED_PATH)).unwrap(), Self::UNTRACKED);
    }
}

fn git_files(git: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn collect(git: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = path.strip_prefix(git).unwrap().to_path_buf();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                files.insert(name, None);
                collect(git, &path, files);
            } else {
                assert!(kind.is_file(), "unexpected entry in the fixture Git directory");
                files.insert(name, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut files = BTreeMap::new();
    collect(git, git, &mut files);
    files
}

pub(super) fn write_index(git_dir: &Path, entries: &[(&str, ObjectId, Flags, Mode)]) {
    let mut state = gix_index::State::new(HashKind::Sha1);
    for (path, id, flags, mode) in entries {
        state.dangerously_push_entry(Stat::default(), *id, *flags, *mode, (*path).into());
    }
    state.sort_entries();
    gix_index::File::from_state(state, git_dir.join("index")).write(Default::default()).unwrap();
}
