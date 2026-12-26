use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::Duration;

use kaijutsu_types::kaishd::{
    OpStatusState, Profile, RejectReason, RunKaishReply, RunKaishRequest, Termination,
};
use tokio_util::sync::CancellationToken;

use crate::backend::execute_kaish;
use crate::ops::{OpTable, StartOutcome, wait_watch};
use crate::workspace::Workspace;

fn make_req(op_id: &str, cwd: &str, program: &str) -> RunKaishRequest {
    RunKaishRequest {
        op_id: op_id.into(),
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: cwd.into(),
        program: program.into(),
        stdin: None,
        env: Vec::new(),
        timeout_ms: 5_000,
        output_limit_bytes: 65_536,
        read_only: true,
        background: false,
    }
}

fn setup_repo() -> (tempfile::TempDir, Arc<Workspace>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join(".kaishd-sentinel"), "provider-only\n").unwrap();
    fs::write(root.join("src/hello.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

    // Initialize a real minimal git repo using gix-compatible layout or gitdir for kaish-tools-git.
    let status = std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success());
    let status = std::process::Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success());
    let status = std::process::Command::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success());
    let status = std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success());
    let status = std::process::Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success());

    let ws = Arc::new(Workspace::open(root, false).unwrap());
    (dir, ws)
}

#[tokio::test]
async fn confined_kaish_runs_readonly_pipelines_git_info_and_blocks_escapes_and_writes() {
    let (_dir, ws) = setup_repo();

    // 1. Read-only pipelines: pwd, cat, grep, find, jq, stdin, cd subdir && pwd
    let reply = execute_kaish(
        Arc::clone(&ws),
        Profile::ReadOnly,
        make_req("op1", "", "grep -n 'println' src/hello.rs"),
        CancellationToken::new(),
    )
    .await;
    let RunKaishReply::Completed(o) = reply else {
        panic!("expected Completed, got {reply:?}");
    };
    assert_eq!(o.exit_code, 0, "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("println"));
    assert!(o.source_head.is_some());

    // 2. Per-request cwd + cd inside workspace updates returned rel cwd
    let reply = execute_kaish(
        Arc::clone(&ws),
        Profile::ReadOnly,
        make_req("op2", "", "cd src && pwd"),
        CancellationToken::new(),
    )
    .await;
    let RunKaishReply::Completed(o) = reply else {
        panic!("{reply:?}");
    };
    assert_eq!(o.exit_code, 0, "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(o.cwd, "src");
    assert!(String::from_utf8_lossy(&o.stdout).trim().ends_with("/src"));

    // 3. Stdin piping works
    let mut stdin_req = make_req("op3", "", "jq -r '.name'");
    stdin_req.stdin = Some(br#"{"name":"kaishd"}"#.to_vec());
    let RunKaishReply::Completed(o) =
        execute_kaish(Arc::clone(&ws), Profile::ReadOnly, stdin_req, CancellationToken::new()).await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "kaishd");

    // 4. kaish-tools-git works under ExternalExec::Deny (`git info` and `git log`)
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        Profile::ReadOnly,
        make_req("op4", "", "git info"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0, "git info failed: {}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("main"));

    // 5. Path escapes fail closed: cd /, cd /v, cd /dev, cd .., cat /etc/passwd
    for escape in ["cd /", "cd /v", "cd /dev", "cd ..", "cat /etc/passwd"] {
        let RunKaishReply::Completed(o) = execute_kaish(
            Arc::clone(&ws),
            Profile::ReadOnly,
            make_req("escape", "", escape),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Completed with non-zero exit for {escape}");
        };
        assert_ne!(o.exit_code, 0, "escape `{escape}` must fail closed!");
        assert_eq!(o.cwd, "", "escape `{escape}` must not mutate cwd");
    }

    // 6. Symlink outside root fails closed
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), "nope").unwrap();
    symlink(outside.path().join("secret"), ws.root_path().join("link-out")).unwrap();
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        Profile::ReadOnly,
        make_req("sym", "", "cat link-out"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_ne!(o.exit_code, 0, "symlink escape must fail closed");

    // 7. Writes fail closed (both workspace file and /v/blobs)
    for write_cmd in ["echo pwn > pwn.txt", "echo pwn > /v/blobs/pwn.txt"] {
        let RunKaishReply::Completed(o) = execute_kaish(
            Arc::clone(&ws),
            Profile::ReadOnly,
            make_req("write", "", write_cmd),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Completed");
        };
        assert_ne!(o.exit_code, 0, "write `{write_cmd}` must fail closed");
    }
    assert!(!ws.root_path().join("pwn.txt").exists());
}

#[tokio::test]
async fn deny_git_omits_git_tool() {
    let (dir, _) = setup_repo();
    let ws = Arc::new(Workspace::open(dir.path(), true).unwrap());
    let RunKaishReply::Completed(o) = execute_kaish(
        ws,
        Profile::ReadOnly,
        make_req("no-git", "", "git info"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_ne!(o.exit_code, 0);
    assert!(String::from_utf8_lossy(&o.stderr).contains("--deny-git"));
}

#[tokio::test]
async fn op_table_enforces_max_concurrent_ops_and_caches_finished_for_await_op() {
    let (_dir, ws) = setup_repo();
    let table = Arc::new(OpTable::new(
        ws,
        "checkout".into(),
        "g1".into(),
        Profile::ReadOnly,
        1,
        None,
    ));

    // Start a sleep-like op (using kaish's builtin sleep or a slow loop) and saturate concurrency=1.
    let StartOutcome::Running(rx1) = table.start(make_req("op-slow", "", "sleep 0.2; pwd"))
    else {
        panic!("expected op-slow to run");
    };

    // Second concurrent op must fail fast with Rejected(Busy).
    match table.start(make_req("op-busy", "", "pwd")) {
        StartOutcome::Immediate(RunKaishReply::Rejected(rej)) => {
            assert_eq!(rej.reason, RejectReason::Busy);
        }
        _ => panic!("expected immediate Rejected(Busy)"),
    }

    // Even if we drop rx1 (simulating socket bounce!), op-slow finishes and `await_op` recovers it.
    drop(rx1);
    let status = table.await_op("op-slow").await;
    assert_eq!(status.op_id, "op-slow");
    match status.state {
        OpStatusState::Completed(o) => {
            assert_eq!(o.exit_code, 0);
            assert_eq!(o.termination, Termination::Normal);
        }
        other => panic!("expected Completed from await_op, got {other:?}"),
    }

    // Subsequent `query_status` also sees it in the recently-finished cache.
    let statuses = table.query_status(&["op-slow".into(), "op-missing".into()]);
    assert!(matches!(statuses[0].state, OpStatusState::Completed(_)));
    assert!(matches!(statuses[1].state, OpStatusState::Unknown));

    // Cancellation works cleanly.
    let StartOutcome::Running(mut rx_cancel) =
        table.start(make_req("op-cancel", "", "sleep 5"))
    else {
        panic!("expected Running");
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(table.cancel("op-cancel"));
    let Some(RunKaishReply::Completed(o)) = wait_watch(&mut rx_cancel).await else {
        panic!("expected Completed(Canceled)");
    };
    assert_eq!(o.termination, Termination::Canceled);
    assert_eq!(o.exit_code, 130);
}
