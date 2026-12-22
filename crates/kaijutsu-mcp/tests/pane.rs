//! `kaijutsu-mcp pane` against a private tmux server. The pane runs `cat` into
//! a file, so each test reads back exactly the bytes that were typed.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use kaijutsu_mcp::pane::{PANES_VAR, WAKE_LINE};

struct Pane {
    dir: PathBuf,
    id: String,
}

impl Pane {
    /// `None`, with a note, on a machine without tmux.
    fn start(tag: &str) -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("skipped: tmux is not installed");
            return None;
        }
        // Short: a Unix socket path has a small limit.
        let dir = std::env::temp_dir().join(format!("kjp-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut pane = Self { dir, id: String::new() };
        std::fs::write(pane.typed_path(), "").unwrap();
        let program = format!("printf 'ready\\n'; exec cat > '{}'", pane.typed_path().display());
        pane.id = pane.tmux(&["new-session", "-d", "-P", "-F", "#{pane_id}", &program]);
        pane.wait(|p| p.text(&["read", &p.id]).contains("ready"));
        Some(pane)
    }

    fn typed_path(&self) -> PathBuf {
        self.dir.join("typed")
    }

    fn typed(&self) -> String {
        std::fs::read_to_string(self.typed_path()).unwrap()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = Command::new("tmux")
            .args(["-f", "/dev/null", "-S"])
            .arg(self.dir.join("s"))
            .args(args)
            .env_remove("TMUX")
            .output()
            .unwrap();
        assert!(out.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn run_with(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_kaijutsu-mcp"))
            .arg("pane")
            .args(args)
            // How a program inside a pane finds its server.
            .env("TMUX", format!("{},0,0", self.dir.join("s").display()))
            .env_remove("TMUX_PANE")
            .env(PANES_VAR, &self.id)
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.run_with(args, &[]).stdout).unwrap()
    }

    fn stamp(&self) -> String {
        let read = self.text(&["read", &self.id]);
        let tail = read.rsplit_once("[stamp ").expect("a read ends with its stamp").1;
        tail.trim_end().trim_end_matches(']').to_string()
    }

    fn wait(&self, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out; typed: {:?}", self.typed());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn sends(&self, args: &[&str], expected: &str) {
        let out = self.run_with(args, &[]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        self.wait(|p| p.typed() == expected);
    }

    fn refuses(&self, args: &[&str], env: &[(&str, &str)], why: &str) {
        let out = self.run_with(args, env);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} must be refused");
        assert!(stderr.contains(why), "{args:?}: {stderr}");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(self.typed(), "", "{args:?} must send nothing");
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let _ = Command::new("tmux").arg("-S").arg(self.dir.join("s")).arg("kill-server").output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn wake_types_only_the_fixed_line() {
    let Some(pane) = Pane::start("wake") else { return };
    pane.sends(&["wake", &pane.id, &pane.stamp()], &format!("{WAKE_LINE}\n"));
}

#[test]
fn enter_types_only_enter() {
    let Some(pane) = Pane::start("enter") else { return };
    pane.sends(&["enter", &pane.id, &pane.stamp()], "\n");
}

/// A dialog that opens after the read must not receive the key.
#[test]
fn a_screen_that_changed_since_the_read_refuses_keys() {
    let Some(pane) = Pane::start("changed") else { return };
    let old = pane.stamp();
    pane.tmux(&["send-keys", "-t", &pane.id, "-l", "draft"]);
    pane.wait(|p| p.stamp() != old);
    pane.refuses(&["enter", &pane.id, &old], &[], "changed since that read");
    pane.refuses(&["wake", &pane.id, &old], &[], "changed since that read");
}

#[test]
fn unlisted_own_and_malformed_panes_are_refused() {
    let Some(pane) = Pane::start("panes") else { return };
    let stamp = pane.stamp();
    let enter = ["enter", pane.id.as_str(), stamp.as_str()];
    pane.refuses(&enter, &[(PANES_VAR, "")], "is not in KJ_WAKE_PANES");
    pane.refuses(&enter, &[("TMUX_PANE", &pane.id)], "own pane");
    pane.refuses(&["enter", "0", &stamp], &[], "not a pane id");
}

#[test]
fn other_text_and_commands_are_refused() {
    let Some(pane) = Pane::start("text") else { return };
    let stamp = pane.stamp();
    pane.refuses(&["wake", &pane.id, &stamp, "extra"], &[], "unexpected argument");
    pane.refuses(&["send", &pane.id, "hello"], &[], "unrecognized subcommand");
    pane.refuses(&["enter", &pane.id], &[], "required");
}

#[test]
fn copy_mode_refuses_keys() {
    let Some(pane) = Pane::start("copy") else { return };
    let stamp = pane.stamp();
    pane.tmux(&["copy-mode", "-t", &pane.id]);
    pane.refuses(&["enter", &pane.id, &stamp], &[], "copy mode");
}
