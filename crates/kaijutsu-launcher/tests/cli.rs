use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kaijutsu-launcher-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_bin(args: &[&str], path_env: Option<&Path>, marker: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kaijutsu"));
    command.args(args);
    if let Some(path) = path_env {
        command.env("PATH", path);
    }
    if let Some(marker) = marker {
        command.env("KAIJUTSU_TEST_MARKER", marker);
    }
    command.output().expect("run kaijutsu binary")
}

fn write_sentinel(dir: &Path, name: &str) {
    let script = dir.join(name);
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' {name} >> \"$KAIJUTSU_TEST_MARKER\"\n",
            name = name
        ),
    )
    .expect("write sentinel");
    let mut perms = fs::metadata(&script).expect("sentinel metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("chmod sentinel");
}

#[test]
fn help_and_version_succeed_on_stdout() {
    let help = run_bin(&["--help"], None, None);
    assert!(help.status.success(), "stderr: {}", String::from_utf8_lossy(&help.stderr));
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("kaijutsu [welcome]"));
    assert!(stdout.contains("connect"));
    assert!(stdout.contains("serve"));
    assert!(stdout.contains("kaijutsu kj (--live | --offline)"));
    assert!(stdout.contains("setup"));
    assert!(stdout.contains("doctor"));
    assert!(stdout.contains("adapters are currently unavailable"));

    let kj_help = run_bin(&["kj", "--help"], None, None);
    assert!(kj_help.status.success());
    let kj_stdout = String::from_utf8_lossy(&kj_help.stdout);
    assert!(kj_stdout.contains("--live"));
    assert!(kj_stdout.contains("--offline"));
    assert!(kj_stdout.contains("to a shell"));

    let version = run_bin(&["--version"], None, None);
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("kaijutsu "));
}

#[test]
fn unknown_and_admin_inputs_exit_nonzero_without_running_anything() {
    for argv in [
        vec!["ls"],
        vec!["echo", "pwned"],
        vec!["serv"],
        vec!["serve", "init"],
        vec!["--shell"],
        vec!["kj"],
        vec!["kj", "--live"],
        vec!["kj", "--live", "--offline", "whoami"],
    ] {
        let output = run_bin(&argv, None, None);
        assert_eq!(output.status.code(), Some(2), "argv {argv:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("kaijutsu:"), "argv {argv:?}: {stderr}");
        assert!(stderr.contains("nothing was run"), "argv {argv:?}: {stderr}");
        assert!(output.stdout.is_empty(), "argv {argv:?} wrote to stdout");
    }

    let secret = "secret-token-123";
    let output = run_bin(&[secret], None, None);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(secret), "error echoed untrusted input: {stderr}");
}

#[test]
fn valid_actions_report_explicit_unavailability_nonzero() {
    for argv in [
        vec![],
        vec!["welcome"],
        vec!["connect"],
        vec!["serve"],
        vec!["setup"],
        vec!["doctor"],
        vec!["kj", "--live", "whoami"],
        vec!["kj", "--offline", "--", "embedding", "show"],
    ] {
        let output = run_bin(&argv, None, None);
        assert_eq!(output.status.code(), Some(1), "argv {argv:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unavailable in this launcher build"), "argv {argv:?}: {stderr}");
        assert!(stderr.contains("nothing was run"), "argv {argv:?}: {stderr}");
        assert!(output.stdout.is_empty(), "argv {argv:?} wrote to stdout");
    }
}

#[test]
fn unknown_shell_looking_and_live_kj_inputs_never_spawn_a_shell_or_sibling() {
    let dir = TempDir::new("sentinel");
    let marker = dir.path().join("marker");
    for name in ["sh", "bash", "kaijutsu-server", "kaijutsu-tui", "kjc"] {
        write_sentinel(dir.path(), name);
    }

    let unknown = run_bin(&["sh", "-c", "echo pwned"], Some(dir.path()), Some(&marker));
    assert_eq!(unknown.status.code(), Some(2));
    assert!(!marker.exists(), "unknown input invoked a shell or sibling");

    let shell_word = run_bin(&["echo", "pwned"], Some(dir.path()), Some(&marker));
    assert_eq!(shell_word.status.code(), Some(2));
    assert!(!marker.exists(), "shell-like input invoked a shell or sibling");

    let serve_admin = run_bin(&["serve", "init"], Some(dir.path()), Some(&marker));
    assert_eq!(serve_admin.status.code(), Some(2));
    assert!(!marker.exists(), "serve admin path invoked a process");

    let live_kj = run_bin(&["kj", "--live", "sh", "echo", "pwned"], Some(dir.path()), Some(&marker));
    assert_eq!(live_kj.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&live_kj.stderr);
    assert!(stderr.contains("unavailable in this launcher build"), "{stderr}");
    assert!(!marker.exists(), "live kj sh token invoked a shell or sibling");

    let serve = run_bin(&["serve"], Some(dir.path()), Some(&marker));
    assert_eq!(serve.status.code(), Some(1));
    assert!(!marker.exists(), "serve invoked a sibling process");
}
