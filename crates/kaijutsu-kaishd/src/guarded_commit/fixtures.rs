use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix_index::entry::{Flags, Mode, Stat};
use gix_index::hash::{Kind as HashKind, ObjectId};
use gix_object::{Kind, Write};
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

pub(super) fn write_index(git_dir: &Path, entries: &[(&str, ObjectId, Flags, Mode)]) {
    let mut state = gix_index::State::new(HashKind::Sha1);
    for (path, id, flags, mode) in entries {
        state.dangerously_push_entry(Stat::default(), *id, *flags, *mode, (*path).into());
    }
    state.sort_entries();
    gix_index::File::from_state(state, git_dir.join("index")).write(Default::default()).unwrap();
}
