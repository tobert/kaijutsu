//! CLI coverage for `kaijutsu-server rc reseed`'s target-directory
//! resolution (`docs/config-namespace.md`): the real compiled binary against
//! a temporary XDG environment, with no server running.
//!
//! `rc reseed` must resolve the rc tree the same way the server itself
//! would — explicit `--dir` first, then `--mount rc=<dir>`, then
//! `--config-root <dir>/rc`, then the XDG default — never silently falling
//! back to the default while an explicit `--config-root` sits unused.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kaijutsu-server")
}

struct Xdg {
    dir: tempfile::TempDir,
}

impl Xdg {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap() }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `~/.config/kaijutsu/config/rc` under this fixture's XDG config home —
    /// where reseed lands with no `--config-root`, `--mount`, or `--dir`.
    fn default_rc_dir(&self) -> PathBuf {
        self.path().join("xdg-config/kaijutsu/config/rc")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(server_bin())
            .args(args)
            .env("HOME", self.path())
            .env("XDG_CONFIG_HOME", self.path().join("xdg-config"))
            .env("XDG_DATA_HOME", self.path().join("xdg-data"))
            .env("XDG_STATE_HOME", self.path().join("xdg-state"))
            .env("XDG_CACHE_HOME", self.path().join("xdg-cache"))
            .output()
            .expect("run kaijutsu-server")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `--config-root <dir> rc reseed` writes under `<dir>/rc`, resolved the
/// same way the server itself would resolve `/config/rc` from that root —
/// and must NOT also seed the default XDG location, which is the bug this
/// pins: `cmd_rc_reseed` used to ignore the parsed global flags entirely.
#[test]
fn config_root_flag_targets_its_own_rc_tree_not_the_default() {
    let xdg = Xdg::new();
    let custom_root = xdg.path().join("custom");
    let expect_rc = custom_root.join("rc");

    let out = xdg.run(&[
        "--config-root",
        custom_root.to_str().unwrap(),
        "rc",
        "reseed",
    ]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));

    assert!(
        expect_rc.is_dir() && std::fs::read_dir(&expect_rc).unwrap().next().is_some(),
        "reseed must write under {}: {}",
        expect_rc.display(),
        stdout(&out)
    );
    assert!(
        stdout(&out).contains(expect_rc.to_str().unwrap()),
        "reseed must print the directory it actually wrote to: {}",
        stdout(&out)
    );
    assert!(
        !xdg.default_rc_dir().exists(),
        "reseed must not also write the default XDG rc tree when \
         --config-root was given: {}",
        xdg.default_rc_dir().display()
    );
}

/// `--mount /config/rc=<dir> rc reseed` targets that directory too, the same
/// override a running server would honor for the rc tree specifically.
#[test]
fn mount_flag_targets_its_own_rc_tree() {
    let xdg = Xdg::new();
    let mounted = xdg.path().join("mounted-rc");

    let out = xdg.run(&[
        "--mount",
        &format!("/config/rc={}", mounted.display()),
        "rc",
        "reseed",
    ]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));

    assert!(
        mounted.is_dir() && std::fs::read_dir(&mounted).unwrap().next().is_some(),
        "reseed must write under the --mount target {}: {}",
        mounted.display(),
        stdout(&out)
    );
    assert!(
        !xdg.default_rc_dir().exists(),
        "reseed must not also write the default XDG rc tree when \
         --mount rc=<dir> was given: {}",
        xdg.default_rc_dir().display()
    );
}

/// An explicit `--dir` still wins over `--config-root` — the most specific
/// flag beats the more general one, exactly as `docs/config-namespace.md`
/// orders precedence.
#[test]
fn explicit_dir_wins_over_config_root() {
    let xdg = Xdg::new();
    let config_root = xdg.path().join("ignored-root");
    let explicit_dir = xdg.path().join("explicit-rc");

    let out = xdg.run(&[
        "--config-root",
        config_root.to_str().unwrap(),
        "rc",
        "reseed",
        "--dir",
        explicit_dir.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));

    assert!(
        explicit_dir.is_dir() && std::fs::read_dir(&explicit_dir).unwrap().next().is_some(),
        "reseed must write under the explicit --dir {}: {}",
        explicit_dir.display(),
        stdout(&out)
    );
    assert!(
        !config_root.join("rc").exists(),
        "--dir must win over --config-root's derived rc tree: {}",
        config_root.join("rc").display()
    );
}

/// A retired seed still on disk is named by a plain reseed and left alone;
/// `--force` removes it and says so.
#[test]
fn reseed_names_a_retired_seed_and_force_removes_it() {
    let xdg = Xdg::new();
    let dir = xdg.path().join("rc");
    let dir_arg = dir.to_str().unwrap();
    let rel = kaijutsu_kernel::seed_scripts::RETIRED_RC_SEEDS[0];
    let retired = dir.join(rel);
    std::fs::create_dir_all(retired.parent().unwrap()).unwrap();
    std::fs::write(&retired, "kj context set . --env RETIRED=1\n").unwrap();

    let out = xdg.run(&["rc", "reseed", "--dir", dir_arg]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));
    assert!(stdout(&out).contains("retired") && stdout(&out).contains(rel), "{}", stdout(&out));
    assert!(retired.exists(), "a plain reseed leaves a retired seed alone");

    let out = xdg.run(&["rc", "reseed", "--force", "--dir", dir_arg]);
    assert!(out.status.success(), "reseed --force failed: {}", stderr(&out));
    assert!(stdout(&out).contains("removed") && stdout(&out).contains(rel), "{}", stdout(&out));
    assert!(!retired.exists(), "--force removes a retired seed");
}

/// A retired directory is named with the files in it that may be the
/// player's; `--force` moves it aside, says where, and deletes nothing.
#[test]
fn reseed_force_moves_a_retired_directory_aside_and_says_where() {
    let xdg = Xdg::new();
    let dir = xdg.path().join("rc");
    let dir_arg = dir.to_str().unwrap();
    std::fs::create_dir_all(dir.join("shell/create")).unwrap();
    std::fs::write(dir.join("shell/create/S60-mine.kai"), "mine\n").unwrap();

    let out = xdg.run(&["rc", "reseed", "--dir", dir_arg]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));
    assert!(stdout(&out).contains("shell/create/S60-mine.kai") && stdout(&out).contains("may be yours"), "{}", stdout(&out));
    assert!(dir.join("shell/create/S60-mine.kai").exists());

    let out = xdg.run(&["rc", "reseed", "--force", "--dir", dir_arg]);
    assert!(out.status.success(), "reseed --force failed: {}", stderr(&out));
    assert!(stdout(&out).contains("shell/ -> shell.retired-"), "{}", stdout(&out));
    assert!(!dir.join("shell").exists());
    let moved: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("shell.retired-")).collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(std::fs::read_to_string(moved[0].join("create/S60-mine.kai")).unwrap(), "mine\n");
}

/// A retired directory that is a symlink is named with its target. A plain
/// reseed says what `--force` will do and moves nothing; `--force` says
/// what it did, moves the link, and leaves the target where it is.
/// Falsified by printing the same line for both runs.
#[test]
fn reseed_says_what_force_does_to_a_retired_symlink() {
    let xdg = Xdg::new();
    let dir = xdg.path().join("rc");
    let dir_arg = dir.to_str().unwrap();
    let target = xdg.path().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&target, dir.join("shell")).unwrap();

    let out = xdg.run(&["rc", "reseed", "--dir", dir_arg]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));
    assert!(stdout(&out).contains("--force moves the link aside and leaves its target where it is"), "{}", stdout(&out));
    assert!(std::fs::symlink_metadata(dir.join("shell")).unwrap().file_type().is_symlink(), "a plain reseed moves nothing");

    let out = xdg.run(&["rc", "reseed", "--force", "--dir", dir_arg]);
    assert!(out.status.success(), "reseed --force failed: {}", stderr(&out));
    assert!(stdout(&out).contains("--force moved the link and left its target where it is"), "{}", stdout(&out));
    assert!(std::fs::symlink_metadata(dir.join("shell")).is_err(), "--force moved the link");
    assert!(target.is_dir(), "the target stays where it is");
}

/// A kernel.db under the fixture's data home holding one character on `coder`
/// (retired or not), and a `coder/` directory in the default rc tree.
fn coder_fixture(xdg: &Xdg, retired: bool) {
    use kaijutsu_kernel::kernel_db::{CharacterRow, KernelDb};
    use kaijutsu_types::PrincipalId;
    let data = xdg.path().join("xdg-data/kaijutsu/kernel");
    std::fs::create_dir_all(&data).unwrap();
    let db = KernelDb::open(data.join("kernel.db")).unwrap();
    db.insert_character(&CharacterRow {
        rc_dir: Some("coder".into()),
        console_ctx: None,
        mcp_hub_ctx: None,
        principal_id: PrincipalId::new(),
        name: "kohai-on-coder".into(),
        created_at: 0,
        retired_at: retired.then_some(1),
        handoff_ctx: None,
        root_ctx: None,
        root: false,
    })
    .unwrap();
    drop(db);
    let coder = xdg.default_rc_dir().join("coder");
    std::fs::create_dir_all(&coder).unwrap();
    std::fs::write(coder.join("mine.kai"), "x").unwrap();
}

/// `--force` without `--dir` refuses while a live character runs a retired
/// directory, names the character, and leaves the tree as it was.
#[test]
fn force_refuses_a_retired_directory_a_character_runs() {
    let xdg = Xdg::new();
    coder_fixture(&xdg, false);
    let out = xdg.run(&["rc", "reseed", "--force"]);
    assert!(!out.status.success(), "must refuse: {}", stdout(&out));
    assert!(stderr(&out).contains("kohai-on-coder") && stderr(&out).contains("coder/"), "{}", stderr(&out));
    let rc = xdg.default_rc_dir();
    assert!(rc.join("coder/mine.kai").is_file(), "coder/ stays where it is");
    let entries: Vec<_> = std::fs::read_dir(&rc).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(entries.len(), 1, "nothing was seeded or moved: {entries:?}");
}

/// A retired character names nothing: the reseed moves `coder/` aside.
#[test]
fn force_proceeds_when_only_a_retired_character_runs_the_directory() {
    let xdg = Xdg::new();
    coder_fixture(&xdg, true);
    let out = xdg.run(&["rc", "reseed", "--force"]);
    assert!(out.status.success(), "reseed failed: {}", stderr(&out));
    assert!(!xdg.default_rc_dir().join("coder").exists(), "coder/ moved aside");
}

/// `rc reseed --diff` with no `--dir` resolves the default rc tree and, with
/// nothing installed, creates nothing anywhere under the home it runs in.
#[test]
fn diff_of_the_default_tree_creates_nothing() {
    let xdg = Xdg::new();
    let out = xdg.run(&["rc", "reseed", "--diff"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("does not exist"), "{}", stdout(&out));
    assert!(!stdout(&out).contains("+++ "), "a missing root prints a count, not every file: {}", stdout(&out));
    let created: Vec<_> = std::fs::read_dir(xdg.path()).unwrap().map(|e| e.unwrap().path()).collect();
    assert!(created.is_empty(), "--diff created {created:?}");
}
